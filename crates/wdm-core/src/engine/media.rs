use regex::Regex;
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

use crate::engine::prober::{numbered, sanitize_file_name};
use crate::error::{Error, Result};
use crate::models::{DownloadMetadata, DownloadProgress, DownloadStatus};

const TITLE_PREFIX: &str = "WDMTITLE:";
const FILE_PREFIX: &str = "WDMFILE:";

static YOUTUBE_REGEX: OnceLock<Regex> = OnceLock::new();
static PROGRESS_REGEX: OnceLock<Regex> = OnceLock::new();

fn youtube_regex() -> &'static Regex {
    YOUTUBE_REGEX.get_or_init(|| {
        Regex::new(
            r"(?i)^(?:https?://)?(?:www\.|m\.)?(?:youtube\.com/(?:watch\?(?:[^#]*&)?v=|shorts/|embed/)|youtu\.be/)[a-zA-Z0-9_-]{11}",
        )
        .expect("valid regex")
    })
}

fn progress_regex() -> &'static Regex {
    PROGRESS_REGEX.get_or_init(|| {
        Regex::new(
            r"\[download\]\s+([\d.]+)%\s+of\s+~?\s*([\d.]+[A-Za-z]+)(?:\s+at\s+([\d.]+[A-Za-z]+/s))?(?:\s+ETA\s+(\d+(?::\d+){1,2}))?",
        )
        .expect("valid regex")
    })
}

pub struct MediaResolver;

impl MediaResolver {
    pub fn is_youtube_url(url: &str) -> bool {
        let trimmed = url.trim();
        if trimmed.is_empty() {
            return false;
        }
        youtube_regex().is_match(trimmed)
    }

    /// yt-dlp writes into a folder of its own, so it can never take an existing file of the same
    /// name for this video. The finished file then moves to a free name in the folder above.
    /// The folder is the same for the same address, so a paused download carries on.
    pub fn staging_dir(target_dir: &Path, video_url: &str) -> PathBuf {
        let digest = hex::encode(Sha256::digest(video_url.trim().as_bytes()));
        target_dir.join(format!(".wdm-video-{}", &digest[..12]))
    }

    pub fn find_resolver_executable() -> Option<PathBuf> {
        Self::find_on_path_or_beside("yt-dlp.exe", None)
    }

    pub fn find_on_path_or_beside(
        exe_name: &str,
        beside_executable: Option<&Path>,
    ) -> Option<PathBuf> {
        let mut candidates = Vec::new();

        if let Ok(current_exe) = std::env::current_exe() {
            if let Some(dir) = current_exe.parent() {
                candidates.push(dir.join(exe_name));
            }
        }

        if let Some(beside) = beside_executable {
            if let Some(dir) = beside.parent() {
                candidates.push(dir.join(exe_name));
            }
        }

        if let Some(path_var) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path_var) {
                candidates.push(dir.join(exe_name));
            }
        }

        candidates.into_iter().find(|p| p.is_file())
    }

    pub async fn download_video<P, S, M>(
        video_url: &str,
        destination_dir: Option<&Path>,
        mut on_progress: P,
        mut on_status_changed: S,
        mut on_metadata_loaded: M,
        mut cancel_rx: tokio::sync::watch::Receiver<bool>,
    ) -> Result<()>
    where
        P: FnMut(DownloadProgress) + Send + 'static,
        S: FnMut(DownloadStatus) + Send + 'static,
        M: FnMut(DownloadMetadata) + Send + 'static,
    {
        let resolver = Self::find_resolver_executable().ok_or_else(|| {
            Error::NonRetryable(
                "The video resolver (yt-dlp.exe) was not found next to WDM or on PATH.".into(),
            )
        })?;

        on_status_changed(DownloadStatus::Connecting);

        let target_dir = match destination_dir {
            Some(d) => d.to_path_buf(),
            None => {
                let user_profile = std::env::var_os("USERPROFILE")
                    .or_else(|| std::env::var_os("HOME"))
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("."));
                user_profile.join("Downloads")
            }
        };

        let staging = Self::staging_dir(&target_dir, video_url);
        tokio::fs::create_dir_all(&staging)
            .await
            .map_err(Error::Io)?;

        let has_ffmpeg = Self::find_on_path_or_beside("ffmpeg.exe", Some(&resolver)).is_some();
        let mut cmd = Command::new(&resolver);

        if has_ffmpeg {
            cmd.args(["--merge-output-format", "mp4"]);
        } else {
            cmd.args(["-f", "b[ext=mp4]/b"]);
        }

        let out_template = staging
            .join("%(title)s.%(ext)s")
            .to_string_lossy()
            .into_owned();

        cmd.args([
            "--encoding",
            "utf-8",
            "--no-warnings",
            "--no-playlist",
            "--newline",
            "--progress",
            "--no-simulate",
            "--print",
            &format!("before_dl:{TITLE_PREFIX}%(title)s"),
            "--print",
            &format!("after_move:{FILE_PREFIX}%(filepath)s"),
            "-o",
            &out_template,
            "--",
            video_url,
        ]);

        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW); // the desktop app has no console to share
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());

        cmd.kill_on_drop(true);

        let mut child = cmd.spawn().map_err(Error::Io)?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| Error::NonRetryable("Failed to open stdout".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| Error::NonRetryable("Failed to open stderr".into()))?;

        let mut reader = BufReader::new(stdout).lines();
        let mut err_reader = BufReader::new(stderr).lines();

        let mut meta = DownloadMetadata {
            url: video_url.to_string(),
            file_name: "YouTube video".into(),
            supports_ranges: false,
            status: DownloadStatus::Connecting,
            ..Default::default()
        };

        let mut error_tail: VecDeque<String> = VecDeque::with_capacity(10);
        let mut final_path: Option<String> = None;
        let mut metadata_published = false;

        loop {
            tokio::select! {
                line_res = reader.next_line() => {
                    match line_res {
                        Ok(Some(line)) => {
                            if let Some(stripped) = line.strip_prefix(TITLE_PREFIX) {
                                let title = sanitize_file_name(stripped.trim());
                                meta.file_name = title.clone();
                                meta.target_file_path = target_dir.join(&title).to_string_lossy().into_owned();
                                continue;
                            }

                            if let Some(stripped) = line.strip_prefix(FILE_PREFIX) {
                                final_path = Some(stripped.trim().to_string());
                                continue;
                            }

                            if let Some(caps) = progress_regex().captures(&line) {
                                if !metadata_published {
                                    metadata_published = true;
                                    meta.status = DownloadStatus::Downloading;
                                    on_status_changed(DownloadStatus::Downloading);
                                    on_metadata_loaded(meta.clone());
                                }

                                let pct: f64 = caps.get(1).and_then(|m| m.as_str().parse().ok()).unwrap_or(0.0);
                                let speed_str = caps.get(3).map(|m| m.as_str()).unwrap_or("");
                                let eta_str = caps.get(4).map(|m| m.as_str()).unwrap_or("");

                                let speed_bytes = parse_speed_bps(speed_str);
                                let eta_dur = parse_eta_duration(eta_str);

                                let total = caps.get(2).map_or(0.0, |m| parse_speed_bps(m.as_str()));
                                let prog = DownloadProgress {
                                    total_bytes: if total > 0.0 { total as i64 } else { -1 },
                                    downloaded_bytes: (total * pct / 100.0) as i64,
                                    speed_bytes_per_second: speed_bytes,
                                    estimated_seconds_remaining: eta_dur.map(|d| d.as_secs_f64()),
                                    status: DownloadStatus::Downloading,
                                    ..Default::default()
                                };
                                on_progress(prog);
                            }
                        }
                        Ok(None) => break,
                        Err(e) => {
                            let _ = child.kill().await;
                            return Err(Error::Io(e));
                        }
                    }
                }
                err_line_res = err_reader.next_line() => {
                    if let Ok(Some(err_line)) = err_line_res {
                        let trimmed = err_line.trim().to_string();
                        if !trimmed.is_empty() {
                            if error_tail.len() >= 8 {
                                error_tail.pop_front();
                            }
                            error_tail.push_back(trimmed);
                        }
                    }
                }
                _ = cancel_rx.changed() => {
                    kill_tree(&mut child).await;
                    on_status_changed(DownloadStatus::Paused);
                    return Err(Error::Canceled);
                }
            }
        }

        let status = child.wait().await.map_err(Error::Io)?;
        if !status.success() {
            let msg = if error_tail.is_empty() {
                format!("yt-dlp exited with status {status}")
            } else {
                error_tail.into_iter().collect::<Vec<_>>().join(" ")
            };
            return Err(Error::NonRetryable(msg));
        }

        if let Some(fp) = final_path {
            let downloaded = PathBuf::from(&fp);
            let saved = move_to_free_name(&downloaded, &target_dir).unwrap_or(downloaded);
            meta.total_bytes = std::fs::metadata(&saved).map_or(-1, |m| m.len() as i64);
            if let Some(name) = saved.file_name() {
                meta.file_name = name.to_string_lossy().into_owned();
            }
            meta.target_file_path = saved.to_string_lossy().into_owned();
            let _ = std::fs::remove_dir(&staging); // only goes when empty
        } else {
            // Nothing reported: point at our own folder, never at a file this download may not own
            meta.target_file_path = staging.to_string_lossy().into_owned();
        }
        meta.status = DownloadStatus::Completed;
        on_status_changed(DownloadStatus::Completed);
        on_metadata_loaded(meta);

        Ok(())
    }
}

/// Moves a finished file into `target_dir` without overwriting: `name.ext`, `name (1).ext`, …
fn move_to_free_name(file: &Path, target_dir: &Path) -> std::io::Result<PathBuf> {
    let name = file
        .file_name()
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    let stem = file
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ext = file
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();

    let mut counter = 0u32;
    loop {
        let candidate = if counter == 0 {
            target_dir.join(name)
        } else {
            numbered(target_dir, &stem, &ext, counter)
        };
        // Claim the name first: `rename` would silently replace a file that is already there
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(placeholder) => {
                drop(placeholder);
                return match std::fs::rename(file, &candidate) {
                    Ok(()) => Ok(candidate),
                    Err(e) => {
                        let _ = std::fs::remove_file(&candidate);
                        Err(e)
                    }
                };
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => counter += 1,
            Err(e) => return Err(e),
        }
    }
}

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// yt-dlp.exe runs the real program as a child of its own, and that one starts ffmpeg: stop them all.
async fn kill_tree(child: &mut tokio::process::Child) {
    #[cfg(windows)]
    if let Some(pid) = child.id() {
        let _ = Command::new("taskkill")
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
    let _ = child.kill().await;
}

fn parse_speed_bps(s: &str) -> f64 {
    let trimmed = s.trim_end_matches("/s").trim();
    if trimmed.is_empty() {
        return 0.0;
    }
    if let Some(val) = trimmed
        .strip_suffix("KiB")
        .or_else(|| trimmed.strip_suffix("K"))
    {
        val.parse::<f64>().unwrap_or(0.0) * 1024.0
    } else if let Some(val) = trimmed
        .strip_suffix("MiB")
        .or_else(|| trimmed.strip_suffix("M"))
    {
        val.parse::<f64>().unwrap_or(0.0) * 1024.0 * 1024.0
    } else if let Some(val) = trimmed
        .strip_suffix("GiB")
        .or_else(|| trimmed.strip_suffix("G"))
    {
        val.parse::<f64>().unwrap_or(0.0) * 1024.0 * 1024.0 * 1024.0
    } else if let Some(val) = trimmed.strip_suffix("B") {
        val.parse::<f64>().unwrap_or(0.0)
    } else {
        trimmed.parse::<f64>().unwrap_or(0.0)
    }
}

fn parse_eta_duration(s: &str) -> Option<Duration> {
    let parts: Vec<&str> = s.split(':').collect();
    match parts.len() {
        2 => {
            let m: u64 = parts[0].parse().ok()?;
            let sec: u64 = parts[1].parse().ok()?;
            Some(Duration::from_secs(m * 60 + sec))
        }
        3 => {
            let h: u64 = parts[0].parse().ok()?;
            let m: u64 = parts[1].parse().ok()?;
            let sec: u64 = parts[2].parse().ok()?;
            Some(Duration::from_secs(h * 3600 + m * 60 + sec))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_youtube_url() {
        assert!(MediaResolver::is_youtube_url(
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
        ));
        assert!(MediaResolver::is_youtube_url(
            "https://youtu.be/dQw4w9WgXcQ"
        ));
        assert!(MediaResolver::is_youtube_url(
            "https://youtube.com/shorts/dQw4w9WgXcQ"
        ));
        assert!(!MediaResolver::is_youtube_url(
            "https://example.com/video.mp4"
        ));
    }

    #[test]
    fn finished_video_never_replaces_a_file_of_the_same_name() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("clip.mp4"), b"mine").unwrap();
        let staging = MediaResolver::staging_dir(dir.path(), "https://youtu.be/dQw4w9WgXcQ");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(staging.join("clip.mp4"), b"new video").unwrap();

        let saved = move_to_free_name(&staging.join("clip.mp4"), dir.path()).unwrap();

        assert_eq!(saved, dir.path().join("clip (1).mp4"));
        assert_eq!(std::fs::read(dir.path().join("clip.mp4")).unwrap(), b"mine");
        assert_eq!(std::fs::read(saved).unwrap(), b"new video");
        assert!(!staging.join("clip.mp4").exists());
    }

    #[test]
    fn staging_folder_is_stable_per_address() {
        let dir = Path::new("downloads");
        let a = MediaResolver::staging_dir(dir, "https://youtu.be/dQw4w9WgXcQ");
        assert_eq!(
            a,
            MediaResolver::staging_dir(dir, " https://youtu.be/dQw4w9WgXcQ ")
        );
        assert_ne!(
            a,
            MediaResolver::staging_dir(dir, "https://youtu.be/aaaaaaaaaaa")
        );
    }
}
