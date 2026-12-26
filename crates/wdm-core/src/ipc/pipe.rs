use std::time::Duration;
use tracing::warn;

use crate::ipc::ExternalDownloadRequest;

const MAX_MESSAGE_BYTES: usize = 1024 * 1024;

pub fn default_pipe_name() -> String {
    let user = std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "DefaultUser".into());
    format!(r"\\.\pipe\WDM.Ipc.{user}")
}

pub fn normalize_pipe_name(name: Option<&str>) -> String {
    match name {
        Some(n) if n.starts_with(r"\\.\pipe\") => n.to_string(),
        Some(n) => format!(r"\\.\pipe\{n}"),
        None => default_pipe_name(),
    }
}

pub struct WdmPipe;

#[cfg(windows)]
mod windows_impl {
    use super::*;
    use std::io;
    use std::os::windows::io::AsRawHandle;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::windows::named_pipe::{
        ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
    };

    /// Creates a pipe that only the current user can open. `first` refuses a name that already exists, so
    /// another program cannot have created the pipe earlier to receive our requests.
    fn create_server(path: &str, first: bool) -> io::Result<NamedPipeServer> {
        let mut security = security::OwnerOnly::new()?;
        // SAFETY: the pointer is a valid SECURITY_ATTRIBUTES that outlives the call
        unsafe {
            ServerOptions::new()
                .first_pipe_instance(first)
                .reject_remote_clients(true)
                .create_with_security_attributes_raw(path, security.as_mut_ptr())
        }
    }

    /// Creates a pipe instance, trying again until it works; `None` when asked to stop.
    async fn create_server_or_stop(
        path: &str,
        first: bool,
        stop_rx: &mut tokio::sync::watch::Receiver<bool>,
    ) -> Option<NamedPipeServer> {
        while !*stop_rx.borrow() {
            match create_server(path, first) {
                Ok(server) => return Some(server),
                Err(e) => warn!("Failed to create named pipe server instance: {e}"),
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(100)) => {},
                res = stop_rx.changed() => if res.is_err() { return None },
            }
        }
        None
    }

    async fn connect_client(path: &str, timeout_dur: Duration) -> io::Result<NamedPipeClient> {
        let start = tokio::time::Instant::now();
        loop {
            match ClientOptions::new().open(path) {
                Ok(client) => {
                    // Requests can carry login cookies: hand them only to a pipe this user created
                    return if security::is_owned_by_current_user(client.as_raw_handle())? {
                        Ok(client)
                    } else {
                        Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            "the pipe belongs to another user",
                        ))
                    };
                }
                Err(err) => {
                    if start.elapsed() >= timeout_dur {
                        return Err(err);
                    }
                    tokio::time::sleep(Duration::from_millis(30)).await;
                }
            }
        }
    }

    impl WdmPipe {
        /// Sends a request to the running instance. Returns false if none is listening.
        pub async fn try_send(
            request: &ExternalDownloadRequest,
            timeout_dur: Duration,
            pipe_name: Option<&str>,
        ) -> bool {
            let path = normalize_pipe_name(pipe_name);
            let send_op = async {
                let mut client = connect_client(&path, timeout_dur).await?;
                let payload = serde_json::to_vec(request)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                client.write_all(&payload).await?;
                client.flush().await?;
                Ok::<(), io::Error>(())
            };

            matches!(tokio::time::timeout(timeout_dur, send_op).await, Ok(Ok(())))
        }

        /// True if a running WDM is listening. Connects and hangs up without sending anything.
        /// Retries once: between two clients the listener briefly has no free pipe instance.
        pub async fn is_listening(timeout_dur: Duration, pipe_name: Option<&str>) -> bool {
            let path = normalize_pipe_name(pipe_name);
            for attempt in 0..2 {
                if let Ok(Ok(_client)) =
                    tokio::time::timeout(timeout_dur, connect_client(&path, timeout_dur)).await
                {
                    return true;
                }
                if attempt == 0 {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
            }
            false
        }

        /// Accepts requests until `stop_rx` triggers, invoking `on_request` for each valid request.
        pub async fn listen<F>(
            on_request: F,
            mut stop_rx: tokio::sync::watch::Receiver<bool>,
            read_timeout: Option<Duration>,
            pipe_name: Option<&str>,
        ) where
            F: Fn(ExternalDownloadRequest) + Send + Sync + 'static,
        {
            let path = normalize_pipe_name(pipe_name);
            let client_timeout = read_timeout.unwrap_or(Duration::from_secs(5));

            let Some(mut listening) = create_server_or_stop(&path, true, &mut stop_rx).await else {
                return;
            };

            while !*stop_rx.borrow() {
                // Wait for client connection or stop
                let connected = tokio::select! {
                    res = listening.connect() => res,
                    res = stop_rx.changed() => {
                        if res.is_err() {
                            return;
                        }
                        continue;
                    }
                };

                // The next instance exists before this one is let go, so the name is never free for others
                let Some(next) = create_server_or_stop(&path, false, &mut stop_rx).await else {
                    return;
                };
                let mut server = std::mem::replace(&mut listening, next);
                if let Err(e) = connected {
                    warn!("Error waiting for pipe connection: {e}");
                    continue;
                }

                // Read client payload with client_timeout
                let mut buffer = Vec::new();
                let mut chunk = [0u8; 8192];
                let mut read_failed = false;

                let read_fut = async {
                    loop {
                        let n = server.read(&mut chunk).await?;
                        if n == 0 {
                            break;
                        }
                        buffer.extend_from_slice(&chunk[..n]);
                        if buffer.len() > MAX_MESSAGE_BYTES {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "IPC message too large",
                            ));
                        }
                    }
                    Ok::<(), io::Error>(())
                };

                if tokio::time::timeout(client_timeout, read_fut)
                    .await
                    .is_err()
                {
                    read_failed = true;
                }

                if read_failed || buffer.is_empty() {
                    continue;
                }

                if let Ok(mut req) = serde_json::from_slice::<ExternalDownloadRequest>(&buffer) {
                    let mut filtered: Vec<String> = Vec::new();
                    for url in req.urls {
                        if ExternalDownloadRequest::is_http_url(&url) && !filtered.contains(&url) {
                            filtered.push(url);
                        }
                    }
                    req.urls = filtered;
                    if !req.is_empty() || req.activate_only {
                        on_request(req);
                    }
                }
            }
        }
    }
}

/// Access control for the pipe: owned by, and open to, the current user only.
#[cfg(windows)]
mod security {
    use std::ffi::c_void;
    use std::io;
    use std::os::windows::io::RawHandle;

    use windows::core::{HSTRING, PWSTR};
    use windows::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL};
    use windows::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        GetSecurityInfo, SDDL_REVISION_1, SE_KERNEL_OBJECT,
    };
    use windows::Win32::Security::{
        EqualSid, GetTokenInformation, TokenUser, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
        PSID, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    /// The TOKEN_USER of this process, in a buffer aligned for it.
    struct CurrentUser(Vec<u64>);

    impl CurrentUser {
        fn get() -> io::Result<Self> {
            // SAFETY: plain Win32 calls; the buffer has the size Windows asked for
            unsafe {
                let mut token = HANDLE::default();
                OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?;
                let mut size = 0u32;
                let _ = GetTokenInformation(token, TokenUser, None, 0, &mut size);
                let mut buffer = vec![0u64; (size as usize).div_ceil(8).max(1)];
                let result = GetTokenInformation(
                    token,
                    TokenUser,
                    Some(buffer.as_mut_ptr().cast()),
                    size,
                    &mut size,
                );
                let _ = CloseHandle(token);
                result?;
                Ok(Self(buffer))
            }
        }

        fn sid(&self) -> PSID {
            // SAFETY: the buffer was filled as a TOKEN_USER by Windows
            unsafe { (*self.0.as_ptr().cast::<TOKEN_USER>()).User.Sid }
        }

        fn sid_string(&self) -> io::Result<String> {
            // SAFETY: the SID is valid while self lives; the string is freed after copying
            unsafe {
                let mut text = PWSTR::null();
                ConvertSidToStringSidW(self.sid(), &mut text)?;
                let result = text.to_string().map_err(io::Error::other);
                LocalFree(HLOCAL(text.0.cast()));
                result
            }
        }
    }

    pub struct OwnerOnly {
        attributes: SECURITY_ATTRIBUTES,
        descriptor: PSECURITY_DESCRIPTOR,
    }

    impl OwnerOnly {
        pub fn new() -> io::Result<Self> {
            let sid = CurrentUser::get()?.sid_string()?;
            // Owner, and one entry that grants the owner everything; nobody else is listed
            let sddl = HSTRING::from(format!("O:{sid}D:P(A;;GA;;;{sid})"));
            let mut descriptor = PSECURITY_DESCRIPTOR::default();
            // SAFETY: Windows allocates the descriptor; it is freed in drop
            unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    &sddl,
                    SDDL_REVISION_1,
                    &mut descriptor,
                    None,
                )?;
            }
            Ok(Self {
                attributes: SECURITY_ATTRIBUTES {
                    nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                    lpSecurityDescriptor: descriptor.0,
                    bInheritHandle: false.into(),
                },
                descriptor,
            })
        }

        pub fn as_mut_ptr(&mut self) -> *mut c_void {
            std::ptr::addr_of_mut!(self.attributes).cast()
        }
    }

    impl Drop for OwnerOnly {
        fn drop(&mut self) {
            // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW
            unsafe { LocalFree(HLOCAL(self.descriptor.0)) };
        }
    }

    pub fn is_owned_by_current_user(handle: RawHandle) -> io::Result<bool> {
        let user = CurrentUser::get()?;
        // SAFETY: the handle is open; the owner points into the descriptor, which is freed afterwards
        unsafe {
            let mut owner = PSID::default();
            let mut descriptor = PSECURITY_DESCRIPTOR::default();
            GetSecurityInfo(
                HANDLE(handle),
                SE_KERNEL_OBJECT,
                OWNER_SECURITY_INFORMATION,
                Some(&mut owner),
                None,
                None,
                None,
                Some(&mut descriptor),
            )
            .ok()?;
            let same = !owner.is_invalid() && EqualSid(owner, user.sid()).is_ok();
            LocalFree(HLOCAL(descriptor.0));
            Ok(same)
        }
    }
}

#[cfg(not(windows))]
mod non_windows_impl {
    use super::*;

    impl WdmPipe {
        pub async fn try_send(
            _req: &ExternalDownloadRequest,
            _t: Duration,
            _n: Option<&str>,
        ) -> bool {
            false
        }
        pub async fn is_listening(_t: Duration, _n: Option<&str>) -> bool {
            false
        }
        pub async fn listen<F>(
            _f: F,
            _s: tokio::sync::watch::Receiver<bool>,
            _r: Option<Duration>,
            _p: Option<&str>,
        ) {
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A program that took the pipe name first must not get WDM's requests by WDM joining its pipe.
    #[cfg(windows)]
    #[tokio::test]
    async fn listener_does_not_join_a_pipe_that_already_exists() {
        let name = format!(r"\\.\pipe\WDM.TestPipe.{}", uuid::Uuid::new_v4());
        let squatter = tokio::net::windows::named_pipe::ServerOptions::new()
            .create(&name)
            .unwrap();
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let listener_name = name.clone();
        let listener = tokio::spawn(async move {
            WdmPipe::listen(|_| {}, stop_rx, None, Some(&listener_name)).await;
        });

        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!listener.is_finished());
        drop(squatter);

        // Once the name is free the listener takes over by itself
        assert!(WdmPipe::is_listening(Duration::from_secs(2), Some(&name)).await);
        stop_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(2), listener)
            .await
            .expect("listener stops")
            .unwrap();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn several_requests_in_a_row_arrive() {
        let name = format!(r"\\.\pipe\WDM.TestPipe.{}", uuid::Uuid::new_v4());
        let (_stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let listener_name = name.clone();
        tokio::spawn(async move {
            let on_request = move |req: ExternalDownloadRequest| {
                let _ = tx.send(req.urls[0].clone());
            };
            WdmPipe::listen(on_request, stop_rx, None, Some(&listener_name)).await;
        });

        for i in 0..5 {
            let request = ExternalDownloadRequest {
                urls: vec![format!("https://example.com/{i}")],
                ..Default::default()
            };
            assert!(WdmPipe::try_send(&request, Duration::from_secs(3), Some(&name)).await);
        }
        for i in 0..5 {
            let url = tokio::time::timeout(Duration::from_secs(3), rx.recv()).await;
            assert_eq!(url.unwrap().unwrap(), format!("https://example.com/{i}"));
        }
    }

    #[tokio::test]
    async fn test_pipe_send_and_receive() {
        let test_pipe_name = format!(r"\\.\pipe\WDM.TestPipe.{}", uuid::Uuid::new_v4());
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let (received_tx, mut received_rx) = tokio::sync::mpsc::channel(1);

        let pipe_name_clone = test_pipe_name.clone();
        tokio::spawn(async move {
            WdmPipe::listen(
                move |req| {
                    let _ = received_tx.try_send(req);
                },
                stop_rx,
                Some(Duration::from_secs(2)),
                Some(&pipe_name_clone),
            )
            .await;
        });

        // Give the listener a moment to start
        tokio::time::sleep(Duration::from_millis(100)).await;

        assert!(WdmPipe::is_listening(Duration::from_secs(2), Some(&test_pipe_name)).await);

        let req = ExternalDownloadRequest {
            urls: vec!["https://example.com/test.zip".into()],
            silent: true,
            ..Default::default()
        };

        let sent = WdmPipe::try_send(&req, Duration::from_secs(3), Some(&test_pipe_name)).await;
        assert!(sent);

        let received = tokio::time::timeout(Duration::from_secs(3), received_rx.recv())
            .await
            .expect("timeout")
            .expect("should receive");

        assert_eq!(received.urls, vec!["https://example.com/test.zip"]);
        assert!(received.silent);

        let _ = stop_tx.send(true);
    }
}
