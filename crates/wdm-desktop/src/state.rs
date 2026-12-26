use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use chrono::Local;
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager, Runtime};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use tokio_util::sync::CancellationToken;

use wdm_core::engine::prober::{file_name_from_url, sanitize_file_name};
use wdm_core::engine::{
    resume, DownloadEngine, DownloadRecord, DownloadStore, MediaResolver, SpeedLimiter,
};
use wdm_core::ipc::ExternalDownloadRequest;
use wdm_core::models::{
    AppSettings, DownloadMetadata, DownloadProgress, DownloadStatus, ScheduleTrigger,
};

pub struct AppState {
    pub settings: Mutex<AppSettings>,
    pub store: DownloadStore,
    pub records: Mutex<Vec<DownloadRecord>>,
    pub speed_limiter: Arc<SpeedLimiter>,
    pub active_engines: Mutex<HashMap<String, Arc<DownloadEngine>>>,
    pub cancellations: Mutex<HashMap<String, CancellationToken>>,
    pub is_first_hide: AtomicBool,
    pub shutdown_pending: AtomicBool,
    /// Failed downloads waiting for an automatic retry: id -> (attempts so far, time of the last failure).
    pub retries: Mutex<HashMap<String, (u32, Instant)>>,
    pub pipe_stop_tx: Mutex<Option<tokio::sync::watch::Sender<bool>>>,
    file_cleanup: Mutex<FileCleanup>,
}

/// A paused or deleted download still writes its last checkpoint for a moment. Its files can only be
/// deleted after that, otherwise they are locked or come back.
#[derive(Default)]
struct FileCleanup {
    running: HashMap<String, u32>,
    delete_when_stopped: HashSet<String>,
}

impl FileCleanup {
    fn started(&mut self, id: &str) {
        *self.running.entry(id.into()).or_default() += 1;
    }

    /// True when the files of this download are to be deleted now.
    fn stopped(&mut self, id: &str) -> bool {
        if let Some(n) = self.running.get_mut(id) {
            *n -= 1;
            if *n > 0 {
                return false;
            }
        }
        self.running.remove(id);
        self.delete_when_stopped.remove(id)
    }

    /// True when nothing writes any more and the caller can delete the files itself.
    fn request(&mut self, id: &str) -> bool {
        if self.running.contains_key(id) {
            self.delete_when_stopped.insert(id.into());
            return false;
        }
        true
    }
}

/// Deletes the files of a download the user removed. Only a finished download owns the file at its target path.
fn delete_files(target_file_path: &str, url: &str, finished: bool) {
    if finished {
        if Path::new(target_file_path).is_file() {
            let _ = std::fs::remove_file(target_file_path);
        }
    } else {
        resume::delete_unfinished(target_file_path, url);
        // A video's partial files all sit in a folder WDM made for this address
        if MediaResolver::is_youtube_url(url) {
            if let Some(dir) = Path::new(target_file_path).parent() {
                let _ = std::fs::remove_dir_all(MediaResolver::staging_dir(dir, url));
            }
        }
    }
}

/// Video pages go through the bundled yt-dlp instead of the engine.
async fn download_media<R: Runtime>(
    app: &AppHandle<R>,
    id: &str,
    url: &str,
    dest_dir: Option<&Path>,
    ct: &CancellationToken,
    metadata: Arc<Mutex<Option<DownloadMetadata>>>,
) -> wdm_core::Result<()> {
    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    let stop = ct.clone();
    let watcher = tauri::async_runtime::spawn(async move {
        stop.cancelled().await;
        let _ = cancel_tx.send(true);
    });
    let (h_progress, id_progress) = (app.clone(), id.to_string());
    let (h_status, id_status) = (app.clone(), id.to_string());
    let (h_meta, id_meta) = (app.clone(), id.to_string());
    let ct_meta = ct.clone();
    let result = MediaResolver::download_video(
        url,
        dest_dir,
        move |prog| {
            let _ = h_progress.emit(
                "download-progress",
                json!({ "id": id_progress, "progress": progress_json(&prog) }),
            );
        },
        move |status| {
            // The task itself reports how the download ended
            if status == DownloadStatus::Downloading {
                emit_status(&h_status, &id_status, status.as_str(), None);
            }
        },
        move |meta| {
            if !ct_meta.is_cancelled() {
                adopt_target(&h_meta, &id_meta, &meta);
            }
            *lock(&metadata) = Some(meta);
        },
        cancel_rx,
    )
    .await;
    watcher.abort();
    result
}

/// Gives the row the name and path the download really uses, and tells the window.
fn adopt_target<R: Runtime>(app: &AppHandle<R>, id: &str, meta: &DownloadMetadata) {
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    {
        let mut recs = lock(&state.records);
        let Some(r) = recs.iter_mut().find(|r| r.id == id) else {
            return;
        };
        r.file_name = meta.file_name.clone();
        r.target_file_path = meta.target_file_path.clone();
        r.total_bytes = meta.total_bytes;
        state.store.save(&recs);
    }
    let _ = app.emit("downloads-changed", ());
}

/// A poisoned lock only means another thread panicked mid-update; the data is still the best we have.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// ---- pure helpers (unit-tested below) ---------------------------------------------------------

/// File name and full path a request downloads to. A name supplied by the browser or the command
/// line is sanitised, so it cannot move the download out of the chosen folder.
pub fn resolve_target(
    dir: Option<&str>,
    default_dir: &str,
    url: &str,
    file_name: Option<&str>,
) -> (String, String) {
    let name = file_name
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(sanitize_file_name)
        .or_else(|| file_name_from_url(url))
        .unwrap_or_else(|| "download.dat".into());
    let dir = dir
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .unwrap_or(default_dir);
    let path = PathBuf::from(dir)
        .join(&name)
        .to_string_lossy()
        .into_owned();
    (name, path)
}

/// A download that was running when WDM stopped has no engine behind it any more: show it as paused.
pub fn reset_interrupted(records: &mut [DownloadRecord]) {
    for r in records
        .iter_mut()
        .filter(|r| matches!(r.status.as_str(), "Connecting" | "Downloading"))
    {
        r.status = "Paused".into();
    }
}

pub const MAX_AUTO_RETRIES: u32 = 5;
pub const RETRY_AFTER: Duration = Duration::from_secs(30);

/// Network and disk hiccups are worth another try; a wrong checksum, a refused request or a bad argument is not.
pub fn is_retryable(e: &wdm_core::Error) -> bool {
    matches!(e, wdm_core::Error::Http(_) | wdm_core::Error::Io(_))
}

/// An unfinished download of the same address, which a new request reuses instead of adding a row.
pub fn find_unfinished(records: &[DownloadRecord], url: &str) -> Option<usize> {
    records
        .iter()
        .position(|r| r.status != "Completed" && r.url.eq_ignore_ascii_case(url))
}

/// True when nothing is running or waiting: every row is finished, paused or failed.
pub fn queue_drained(records: &[DownloadRecord], active: usize) -> bool {
    active == 0
        && !records
            .iter()
            .any(|r| matches!(r.status.as_str(), "Queued" | "Connecting" | "Downloading"))
}

/// Progress as the UI reads it: the status as a name (the engine's own serde form is the legacy number)
/// and per-segment state, speed and byte counts that the on-disk checkpoint format leaves out.
pub fn progress_json(prog: &DownloadProgress) -> Value {
    let segments: Vec<Value> = prog
        .segments
        .iter()
        .map(|s| {
            json!({
                "SegmentId": s.segment_id,
                "StartOffset": s.start_offset,
                "CurrentOffset": s.current_offset,
                "EndOffset": s.end_offset,
                "State": segment_state_name(s),
                "SpeedBytesPerSecond": s.speed_bytes_per_second,
                "DownloadedBytes": s.downloaded_bytes(),
                "TotalBytes": s.total_bytes(),
            })
        })
        .collect();

    json!({
        "TotalBytes": prog.total_bytes,
        "DownloadedBytes": prog.downloaded_bytes,
        "SpeedBytesPerSecond": prog.speed_bytes_per_second,
        "EstimatedSecondsRemaining": prog.estimated_seconds_remaining,
        "Segments": segments,
        "Status": prog.status.as_str(),
    })
}

fn segment_state_name(s: &wdm_core::models::DownloadSegment) -> &'static str {
    use wdm_core::models::SegmentState::*;
    if s.is_completed() {
        return "Completed";
    }
    match s.state {
        Idle => "Idle",
        Connecting => "Connecting",
        Downloading => "Downloading",
        Completed => "Completed",
        Error => "Error",
    }
}

// ---- state ------------------------------------------------------------------------------------

impl AppState {
    pub fn new() -> Self {
        Self::with(AppSettings::load(), DownloadStore::new(None))
    }

    fn with(settings: AppSettings, store: DownloadStore) -> Self {
        let mut records = store.load();
        reset_interrupted(&mut records);
        let limit_bps = if settings.is_speed_limiter_enabled {
            settings.default_speed_limit_kb as i64 * 1024
        } else {
            0
        };
        let speed_limiter = Arc::new(SpeedLimiter::new(limit_bps));

        Self {
            settings: Mutex::new(settings),
            store,
            records: Mutex::new(records),
            speed_limiter,
            active_engines: Mutex::new(HashMap::new()),
            cancellations: Mutex::new(HashMap::new()),
            is_first_hide: AtomicBool::new(true),
            shutdown_pending: AtomicBool::new(false),
            retries: Mutex::new(HashMap::new()),
            pipe_stop_tx: Mutex::new(None),
            file_cleanup: Mutex::new(FileCleanup::default()),
        }
    }

    pub fn get_downloads(&self) -> Vec<DownloadRecord> {
        lock(&self.records).clone()
    }

    pub fn get_settings(&self) -> AppSettings {
        lock(&self.settings).clone()
    }

    /// True when `path` is the target of a listed download: the only files the UI may open.
    pub fn is_listed_path(&self, path: &str) -> bool {
        let want = Path::new(path);
        lock(&self.records)
            .iter()
            .any(|r| Path::new(&r.target_file_path) == want)
    }

    pub fn save_settings(&self, new_settings: AppSettings) {
        let mut s = new_settings;
        s.normalize();
        let _ = s.save();

        if s.is_speed_limiter_enabled {
            self.speed_limiter
                .set_max_bytes_per_second(s.default_speed_limit_kb as i64 * 1024);
        } else {
            self.speed_limiter.set_max_bytes_per_second(0);
        }

        *lock(&self.settings) = s;
    }

    pub fn add_download<R: Runtime>(
        &self,
        request: ExternalDownloadRequest,
        app_handle: &AppHandle<R>,
    ) -> Result<DownloadRecord, String> {
        let Some(url) = request.urls.first().cloned() else {
            return Err("No URL provided".into());
        };
        let settings = self.get_settings();

        // Same address already listed and unfinished: reuse that row (resumes it unless queue-only)
        let existing = {
            let recs = lock(&self.records);
            find_unfinished(&recs, &url).map(|i| recs[i].clone())
        };
        if let Some(record) = existing {
            if !request.queue_only {
                let _ = self.start_download(&record.id, app_handle);
            }
            return Ok(record);
        }

        let single = request.urls.len() == 1;
        let (file_name, target_path) = resolve_target(
            request.destination_directory.as_deref(),
            &settings.default_download_directory,
            &url,
            if single {
                request.file_name.as_deref()
            } else {
                None
            },
        );

        let busy =
            lock(&self.active_engines).len() >= settings.max_concurrent_downloads.max(1) as usize;
        let queued = request.queue_only || busy;

        let record = DownloadRecord {
            id: uuid::Uuid::new_v4().simple().to_string(),
            url,
            file_name,
            target_file_path: target_path,
            status: if queued {
                "Queued".into()
            } else {
                "Connecting".into()
            },
            options: Some(request.to_options()),
            ..Default::default()
        };

        {
            let mut recs = lock(&self.records);
            recs.insert(0, record.clone());
            self.store.save(&recs);
        }

        if !queued {
            let _ = self.start_download(&record.id, app_handle);
        }

        Ok(record)
    }

    pub fn start_download<R: Runtime>(
        &self,
        id: &str,
        app_handle: &AppHandle<R>,
    ) -> Result<(), String> {
        let record = lock(&self.records).iter().find(|r| r.id == id).cloned();
        let Some(record) = record else {
            return Err(format!("Download '{id}' not found"));
        };
        if record.status == "Completed" {
            return Ok(());
        }

        let ct = CancellationToken::new();
        let engine = {
            // One lock for the check and the insert: two quick starts must not both run
            let mut engines = lock(&self.active_engines);
            if engines.contains_key(id) {
                return Ok(());
            }
            let settings = self.get_settings();
            let limit_bps = if settings.is_speed_limiter_enabled {
                settings.default_speed_limit_kb as i64 * 1024
            } else {
                0
            };
            let engine = DownloadEngine::new(None, limit_bps, Some(self.speed_limiter.clone()))
                .map_err(|e| e.to_string())?;
            engine.set_enable_dynamic_split(settings.enable_dynamic_middle_split);
            engine.set_network_timeout_seconds(settings.network_timeout_seconds.max(1) as u32);
            engines.insert(id.to_string(), engine.clone());
            lock(&self.cancellations).insert(id.to_string(), ct.clone());
            engine
        };

        {
            let mut recs = lock(&self.records);
            if let Some(r) = recs.iter_mut().find(|r| r.id == id) {
                r.status = "Connecting".into();
            }
            self.store.save(&recs);
        }
        emit_status(app_handle, id, "Connecting", None);

        // Callbacks of a download that was paused or restarted meanwhile must not touch the row
        let (h, cb_id, cb_ct) = (app_handle.clone(), id.to_string(), ct.clone());
        engine.set_on_progress(move |prog| {
            if !cb_ct.is_cancelled() {
                let _ = h.emit(
                    "download-progress",
                    json!({ "id": cb_id, "progress": progress_json(&prog) }),
                );
            }
        });
        let (h, cb_id, cb_ct) = (app_handle.clone(), id.to_string(), ct.clone());
        engine.set_on_status(move |status| {
            if !cb_ct.is_cancelled() {
                emit_status(&h, &cb_id, status.as_str(), None);
            }
        });

        // From here on the row points at the file this download owns, not at an older one of the same name
        let (h, cb_id, cb_ct) = (app_handle.clone(), id.to_string(), ct.clone());
        engine.set_on_target(move |meta| {
            if !cb_ct.is_cancelled() {
                adopt_target(&h, &cb_id, &meta);
            }
        });

        let settings = self.get_settings();
        let mut options = record.options.clone().unwrap_or_default();
        if options
            .user_agent
            .as_deref()
            .map_or(true, |u| u.trim().is_empty())
        {
            options.user_agent = Some(settings.user_agent.clone());
        }
        let connections = options
            .connections
            .unwrap_or(settings.default_connections)
            .clamp(1, 32);
        let url = record.url.clone();
        let dest_dir = Path::new(&record.target_file_path)
            .parent()
            .map(Path::to_path_buf);
        let (app, id_task, task_ct) = (app_handle.clone(), id.to_string(), ct.clone());

        lock(&self.file_cleanup).started(id);
        tauri::async_runtime::spawn(async move {
            let media_metadata = Arc::new(Mutex::new(None));
            let is_media = MediaResolver::is_youtube_url(&url);
            let res = if is_media {
                let slot = media_metadata.clone();
                download_media(&app, &id_task, &url, dest_dir.as_deref(), &ct, slot).await
            } else {
                engine
                    .start(&url, dest_dir.as_deref(), connections, ct, Some(options))
                    .await
            };
            let metadata = engine.metadata().or_else(|| lock(&media_metadata).clone());
            let finished =
                res.is_ok() && (is_media || engine.status() == DownloadStatus::Completed);
            // Pause and delete cancel the token first: they already own the row and the maps
            let superseded = task_ct.is_cancelled();

            let retryable = res.as_ref().err().is_some_and(is_retryable);
            let (status, message) = match res {
                Ok(()) => ("Completed", None),
                Err(wdm_core::Error::Canceled) => ("Paused", None),
                Err(e) => ("Error", Some(e.to_string())),
            };

            let Some(state) = app.try_state::<AppState>() else {
                return;
            };
            if lock(&state.file_cleanup).stopped(&id_task) {
                if let Some(meta) = &metadata {
                    delete_files(&meta.target_file_path, &url, finished);
                }
            }
            if !superseded {
                let mut retries = lock(&state.retries);
                if retryable {
                    let attempts = retries.get(&id_task).map_or(0, |r| r.0) + 1;
                    retries.insert(id_task.clone(), (attempts, Instant::now()));
                } else {
                    retries.remove(&id_task);
                }
            }
            if !superseded {
                lock(&state.active_engines).remove(&id_task);
                lock(&state.cancellations).remove(&id_task);
            }

            {
                let mut recs = lock(&state.records);
                if let Some(r) = recs.iter_mut().find(|r| r.id == id_task) {
                    if let Some(meta) = metadata.clone() {
                        r.file_name = meta.file_name;
                        r.target_file_path = meta.target_file_path;
                        r.total_bytes = meta.total_bytes;
                        if status == "Completed" && !superseded {
                            r.downloaded_bytes = meta.total_bytes;
                        }
                    }
                    if !superseded {
                        r.status = status.into();
                        if status == "Completed" {
                            r.completed_at = Some(Local::now().fixed_offset());
                        }
                    }
                }
                state.store.save(&recs);
            }

            if superseded {
                return;
            }
            emit_status(&app, &id_task, status, message.as_deref());

            if status == "Completed" {
                if state.get_settings().auto_open_file_on_complete {
                    if let Some(meta) = &metadata {
                        let _ = open::that(&meta.target_file_path);
                    }
                }
                state.process_queue(&app);
                state.shutdown_if_finished(&app);
            } else {
                state.process_queue(&app);
            }
        });

        Ok(())
    }

    /// A start the user asked for: the automatic retry budget begins again.
    pub fn start_download_by_user<R: Runtime>(
        &self,
        id: &str,
        app_handle: &AppHandle<R>,
    ) -> Result<(), String> {
        lock(&self.retries).remove(id);
        self.start_download(id, app_handle)
    }

    /// Restarts failed downloads that are due, at most `MAX_AUTO_RETRIES` times each.
    pub fn retry_failed<R: Runtime>(&self, app_handle: &AppHandle<R>) {
        let due: Vec<String> = {
            let recs = lock(&self.records);
            lock(&self.retries)
                .iter()
                .filter(|(id, (n, at))| {
                    *n <= MAX_AUTO_RETRIES
                        && at.elapsed() >= RETRY_AFTER
                        && recs.iter().any(|r| &r.id == *id && r.status == "Error")
                })
                .map(|(id, _)| id.clone())
                .collect()
        };
        for id in due {
            let _ = self.start_download(&id, app_handle);
        }
    }

    pub fn pause_download<R: Runtime>(
        &self,
        id: &str,
        app_handle: &AppHandle<R>,
    ) -> Result<(), String> {
        // Cancel the token first so the engine's own last callbacks are ignored
        if let Some(ct) = lock(&self.cancellations).remove(id) {
            ct.cancel();
        }
        if let Some(engine) = lock(&self.active_engines).remove(id) {
            engine.pause();
        }

        lock(&self.retries).remove(id);
        let mut recs = lock(&self.records);
        if let Some(r) = recs
            .iter_mut()
            .find(|r| r.id == id)
            .filter(|r| r.status != "Completed")
        {
            r.status = "Paused".into();
            emit_status(app_handle, id, "Paused", None);
        }
        self.store.save(&recs);
        Ok(())
    }

    pub fn delete_download<R: Runtime>(
        &self,
        id: &str,
        delete_file: bool,
        app_handle: &AppHandle<R>,
    ) -> Result<(), String> {
        let _ = self.pause_download(id, app_handle);

        let mut recs = lock(&self.records);
        if let Some(record) = recs.iter().find(|r| r.id == id).cloned() {
            if delete_file && lock(&self.file_cleanup).request(id) {
                let finished = record.status == "Completed";
                delete_files(&record.target_file_path, &record.url, finished);
            }
        }
        recs.retain(|r| r.id != id);
        self.store.save(&recs);
        Ok(())
    }

    pub fn pause_all<R: Runtime>(&self, app_handle: &AppHandle<R>) {
        let active_ids: Vec<String> = lock(&self.active_engines).keys().cloned().collect();
        for id in active_ids {
            let _ = self.pause_download(&id, app_handle);
        }
    }

    /// Waits until stopped downloads have saved their progress, so that leaving the app cuts nothing off.
    pub fn wait_until_stopped(&self, at_most: Duration) {
        let start = Instant::now();
        while !lock(&self.file_cleanup).running.is_empty() && start.elapsed() < at_most {
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Queues every unfinished download and starts as many as the concurrency limit allows.
    pub fn start_all<R: Runtime>(&self, app_handle: &AppHandle<R>) {
        {
            let active: Vec<String> = lock(&self.active_engines).keys().cloned().collect();
            let mut recs = lock(&self.records);
            for r in recs
                .iter_mut()
                .filter(|r| r.status != "Completed" && !active.contains(&r.id))
            {
                r.status = "Queued".into();
                emit_status(app_handle, &r.id, "Queued", None);
            }
            self.store.save(&recs);
        }
        self.process_queue(app_handle);
    }

    pub fn process_queue<R: Runtime>(&self, app_handle: &AppHandle<R>) {
        let max_concurrent = self.get_settings().max_concurrent_downloads.max(1) as usize;
        let active_count = lock(&self.active_engines).len();
        if active_count >= max_concurrent {
            return;
        }

        let queued_ids: Vec<String> = lock(&self.records)
            .iter()
            .rev() // oldest first
            .filter(|r| r.status == "Queued")
            .take(max_concurrent - active_count)
            .map(|r| r.id.clone())
            .collect();

        for id in queued_ids {
            let _ = self.start_download(&id, app_handle);
        }
    }

    /// With "shut down when finished" set, powers off once nothing is left to run. Windows shows its own
    /// 60 second countdown; the dialog lets the user abort it.
    fn shutdown_if_finished<R: Runtime>(&self, app_handle: &AppHandle<R>) {
        if !self.get_settings().scheduler_shutdown_on_complete {
            return;
        }
        if !queue_drained(&lock(&self.records), lock(&self.active_engines).len()) {
            return;
        }
        if self.shutdown_pending.swap(true, Ordering::SeqCst) {
            return;
        }

        #[cfg(windows)]
        {
            let started = std::process::Command::new("shutdown")
                .args(["/s", "/t", "60", "/c", "WDM: all downloads completed"])
                .spawn();
            if started.is_err() {
                self.shutdown_pending.store(false, Ordering::SeqCst);
                return;
            }
            let app = app_handle.clone();
            tauri::async_runtime::spawn_blocking(move || {
                let keep_going = app
                    .dialog()
                    .message("All downloads are complete. Windows will shut down in 60 seconds.\n\nClick Cancel to abort the shutdown.")
                    .title("WDM - Shutdown")
                    .kind(MessageDialogKind::Warning)
                    .buttons(MessageDialogButtons::OkCancelCustom("OK".into(), "Cancel".into()))
                    .blocking_show();
                if !keep_going {
                    let _ = std::process::Command::new("shutdown").arg("/a").spawn();
                }
                if let Some(state) = app.try_state::<AppState>() {
                    state.shutdown_pending.store(false, Ordering::SeqCst);
                }
            });
        }
        #[cfg(not(windows))]
        {
            let _ = app_handle;
            self.shutdown_pending.store(false, Ordering::SeqCst);
        }
    }

    pub fn check_scheduler<R: Runtime>(
        &self,
        previous_time: chrono::DateTime<Local>,
        now: chrono::DateTime<Local>,
        app_handle: &AppHandle<R>,
    ) {
        let settings = self.get_settings();
        if !settings.scheduler_enabled {
            return;
        }

        if ScheduleTrigger::crossed(previous_time, now, &settings.scheduler_start_time, None) {
            self.start_all(app_handle);
        }

        if settings.scheduler_stop_queue_at_end_time
            && ScheduleTrigger::crossed(previous_time, now, &settings.scheduler_stop_time, None)
        {
            self.pause_all(app_handle);
        }
    }
}

fn emit_status<R: Runtime>(app: &AppHandle<R>, id: &str, status: &str, message: Option<&str>) {
    let _ = app.emit(
        "download-status",
        json!({ "id": id, "status": status, "message": message }),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use wdm_core::models::{DownloadSegment, SegmentState};

    fn rec(url: &str, status: &str) -> DownloadRecord {
        DownloadRecord {
            url: url.into(),
            status: status.into(),
            ..Default::default()
        }
    }

    #[test]
    fn target_name_cannot_leave_the_folder() {
        let (name, path) = resolve_target(
            Some("C:\\Dl"),
            "C:\\Default",
            "https://e.com/a.zip",
            Some("..\\..\\evil.exe"),
        );
        assert_eq!(name, "....evil.exe");
        assert_eq!(Path::new(&path).parent(), Some(Path::new("C:\\Dl")));
    }

    #[test]
    fn target_falls_back_to_url_name_and_default_folder() {
        let (name, path) = resolve_target(
            None,
            "C:\\Default",
            "https://e.com/dir/My%20File.zip?x=1",
            None,
        );
        assert_eq!(name, "My File.zip");
        assert_eq!(Path::new(&path), Path::new("C:\\Default\\My File.zip"));

        let (name, _) = resolve_target(Some("  "), "C:\\Default", "https://e.com/", Some("  "));
        assert_eq!(name, "download.dat");
    }

    #[test]
    fn interrupted_downloads_load_as_paused() {
        let mut v = vec![
            rec("a", "Downloading"),
            rec("b", "Connecting"),
            rec("c", "Queued"),
            rec("d", "Completed"),
            rec("e", "Error"),
        ];
        reset_interrupted(&mut v);
        let s: Vec<_> = v.iter().map(|r| r.status.as_str()).collect();
        assert_eq!(s, ["Paused", "Paused", "Queued", "Completed", "Error"]);
    }

    #[test]
    fn duplicate_url_reuses_only_unfinished_rows() {
        let v = vec![
            rec("https://e.com/A.zip", "Completed"),
            rec("https://e.com/A.zip", "Paused"),
        ];
        assert_eq!(find_unfinished(&v, "https://E.com/a.zip"), Some(1));
        assert_eq!(find_unfinished(&v[..1], "https://e.com/A.zip"), None);
    }

    #[test]
    fn only_network_and_disk_errors_are_retried() {
        use wdm_core::Error;
        assert!(is_retryable(&Error::Http("reset".into())));
        assert!(is_retryable(&Error::Io(std::io::Error::other("disk"))));
        assert!(!is_retryable(&Error::NonRetryable("404".into())));
        assert!(!is_retryable(&Error::ChecksumMismatch {
            expected: "a".into(),
            actual: "b".into(),
            kept_file: "f".into()
        }));
        assert!(!is_retryable(&Error::Canceled));
    }

    #[test]
    fn queue_is_drained_only_when_nothing_runs_or_waits() {
        assert!(queue_drained(
            &[rec("a", "Completed"), rec("b", "Paused"), rec("c", "Error")],
            0
        ));
        assert!(!queue_drained(&[rec("a", "Queued")], 0));
        assert!(!queue_drained(&[rec("a", "Completed")], 1));
        assert!(!queue_drained(&[rec("a", "Downloading")], 0));
    }

    #[test]
    fn progress_json_uses_names_and_carries_segment_details() {
        let mut seg = DownloadSegment::new(3, 100, 199);
        seg.current_offset = 150;
        seg.state = SegmentState::Downloading;
        seg.speed_bytes_per_second = 2048.0;
        let prog = DownloadProgress {
            total_bytes: 100,
            downloaded_bytes: 50,
            status: DownloadStatus::Downloading,
            segments: vec![seg],
            ..Default::default()
        };
        let v = progress_json(&prog);
        assert_eq!(v["Status"], "Downloading");
        let s = &v["Segments"][0];
        assert_eq!(s["State"], "Downloading");
        assert_eq!(s["DownloadedBytes"], 50);
        assert_eq!(s["TotalBytes"], 100);
        assert_eq!(s["SpeedBytesPerSecond"], 2048.0);
        assert_eq!(s["SegmentId"], 3);
    }

    // ---- deleting a download together with its file ----

    use std::io::{Read, Write};

    /// Answers every request with `status` and then a body that never ends, so a download keeps running.
    fn serve(status: &'static str) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}/report.bin", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for mut client in listener.incoming().flatten() {
                std::thread::spawn(move || {
                    let mut request = [0u8; 4096];
                    let _ = client.read(&mut request);
                    let _ = write!(
                        client,
                        "HTTP/1.1 {status}\r\nContent-Length: 1000000\r\n\r\n"
                    );
                    while status.starts_with("200") && client.write_all(&[7u8; 100]).is_ok() {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                });
            }
        });
        address
    }

    /// A folder that already holds the user's own `report.bin`, and an app whose downloads go there.
    fn app_with_existing_file() -> (tempfile::TempDir, tauri::App<tauri::test::MockRuntime>) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("dl")).unwrap();
        std::fs::write(dir.path().join("dl").join("report.bin"), "mine").unwrap();
        let settings = AppSettings {
            default_download_directory: dir.path().join("dl").to_string_lossy().into_owned(),
            ..Default::default()
        };
        let store = DownloadStore::new(Some(dir.path().join("downloads.json")));
        let app = tauri::test::mock_app();
        app.manage(AppState::with(settings, store));
        (dir, app)
    }

    fn files(dir: &tempfile::TempDir) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(dir.path().join("dl"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let start = Instant::now();
        while !done() {
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "timed out: {what}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn add(app: &tauri::App<tauri::test::MockRuntime>, url: String, queue_only: bool) -> String {
        let request = ExternalDownloadRequest {
            urls: vec![url],
            queue_only,
            ..Default::default()
        };
        app.state::<AppState>()
            .add_download(request, app.handle())
            .unwrap()
            .id
    }

    fn assert_only_my_file_is_left(dir: &tempfile::TempDir) {
        wait_for("partial files are gone", || files(dir) == ["report.bin"]);
        std::thread::sleep(Duration::from_millis(300)); // nothing may come back either
        assert_eq!(files(dir), ["report.bin"]);
        let mine = std::fs::read_to_string(dir.path().join("dl").join("report.bin")).unwrap();
        assert_eq!(mine, "mine");
    }

    #[test]
    fn deleting_a_running_download_keeps_an_older_file_of_the_same_name() {
        let (dir, app) = app_with_existing_file();
        let id = add(&app, serve("200 OK"), false);
        wait_for("the download runs", || {
            files(&dir).contains(&"report (1).bin.wdm-state".into())
        });

        let state = app.state::<AppState>();
        state.delete_download(&id, true, app.handle()).unwrap();

        assert_only_my_file_is_left(&dir);
        assert!(state.get_downloads().is_empty());
    }

    #[test]
    fn deleting_a_paused_download_removes_only_its_partial_files() {
        let (dir, app) = app_with_existing_file();
        let id = add(&app, serve("200 OK"), false);
        wait_for("the download runs", || {
            files(&dir).contains(&"report (1).bin.wdm-state".into())
        });
        let state = app.state::<AppState>();
        state.pause_download(&id, app.handle()).unwrap();
        std::thread::sleep(Duration::from_millis(500));

        state.delete_download(&id, true, app.handle()).unwrap();

        assert_only_my_file_is_left(&dir);
    }

    #[test]
    fn deleting_a_queued_or_failed_download_keeps_an_older_file_of_the_same_name() {
        let (dir, app) = app_with_existing_file();
        let state = app.state::<AppState>();
        let queued = add(&app, serve("200 OK"), true);
        state.delete_download(&queued, true, app.handle()).unwrap();
        assert_only_my_file_is_left(&dir);

        let failed = add(&app, serve("404 Not Found"), false);
        wait_for("the download fails", || {
            state.get_downloads().iter().any(|r| r.status == "Error")
        });
        state.delete_download(&failed, true, app.handle()).unwrap();
        assert_only_my_file_is_left(&dir);
    }

    #[test]
    fn deleting_a_finished_download_removes_its_file() {
        let (dir, app) = app_with_existing_file();
        let own = dir.path().join("dl").join("report (1).bin");
        std::fs::write(&own, "downloaded").unwrap();
        let state = app.state::<AppState>();
        let mut record = rec("https://e.com/report.bin", "Completed");
        record.target_file_path = own.to_string_lossy().into_owned();
        let id = record.id.clone();
        lock(&state.records).push(record);

        state.delete_download(&id, true, app.handle()).unwrap();

        assert_only_my_file_is_left(&dir);
    }

    #[test]
    fn deleting_an_unfinished_video_removes_only_its_own_folder() {
        let dir = tempfile::tempdir().unwrap();
        let url = "https://youtu.be/dQw4w9WgXcQ";
        let target = dir.path().join("clip");
        std::fs::write(&target, b"mine").unwrap();
        let staging = MediaResolver::staging_dir(dir.path(), url);
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(staging.join("clip.mp4.part"), b"partial").unwrap();

        delete_files(&target.to_string_lossy(), url, false);

        assert!(!staging.exists());
        assert_eq!(std::fs::read(&target).unwrap(), b"mine");
    }
}
