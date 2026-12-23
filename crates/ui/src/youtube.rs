//! External `yt-dlp` integration for importing YouTube videos as local wallpapers.
//!
//! Security & repository policy invariants:
//! - `yt-dlp` is strictly external — never bundled, committed, or auto-downloaded.
//! - Every invocation uses a direct `Command` argv array (no shell), `CREATE_NO_WINDOW`,
//!   `--` separator, `--ignore-config`, `--no-plugin-dirs`, `--no-exec`, `--no-playlist`,
//!   `--use-extractors youtube`, `--no-cookies`, and cleared Python environment variables.
//! - Every spawned process is assigned to an `WorkerJob` (`KILL_ON_JOB_CLOSE`) so
//!   PyInstaller's child Python process never outlives cancellation, timeout, or app exit.
//! - Raw user URLs are discarded after extracting the 11-character video ID.

use std::fs;
use std::io::{BufRead, BufReader, Cursor, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use frame_scene::{
    STREAM_MANIFEST_FILE, STREAM_MANIFEST_SCHEMA_VERSION, StreamManifest, YouTubeQuality,
    find_external_ffmpeg, find_external_ytdlp, parse_and_validate_youtube_url,
};
use image::codecs::jpeg::JpegEncoder;
use serde::Serialize;
use serde_json::Value;

use crate::process::{BackgroundCommand, WorkerJob};
use crate::sources::{download_youtube_thumbnail_bytes, external_downloads_dir};

const VERSION_TIMEOUT: Duration = Duration::from_secs(8);
const PROBE_TIMEOUT: Duration = Duration::from_secs(25);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(600);
const MAX_METADATA_BYTES: usize = 8 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 64 * 1024;
const MAX_DOWNLOAD_FILESIZE_ARG: &str = "500M";
const PROGRESS_PREFIX: &str = "frame-yt-prog:";
const PROGRESS_TEMPLATE: &str = "download:frame-yt-prog:%(progress.downloaded_bytes)s|%(progress.total_bytes)s|%(progress.total_bytes_estimate)s|%(progress._percent_str)s|%(progress._speed_str)s|%(progress._eta_str)s";

/// Availability status of external CLI tools (`yt-dlp` required, `ffmpeg` optional).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct YouTubeToolStatus {
    /// `true` when an external `yt-dlp` binary was found safely.
    pub ytdlp_installed: bool,
    /// Reported `yt-dlp --version` string (if installed and runnable).
    pub ytdlp_version: Option<String>,
    /// Resolved path to the external `yt-dlp` binary.
    pub ytdlp_path: Option<String>,
    /// `true` when an external `ffmpeg` binary is available for merging high-res video+audio.
    pub ffmpeg_installed: bool,
    /// `true` when `libmpv-2.dll` is available (required for zero-disk Direct Stream playback).
    pub libmpv_available: bool,
}

/// Preview metadata fetched for a validated YouTube video URL.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct YouTubePreview {
    /// Validated 11-character case-sensitive YouTube video ID.
    pub video_id: String,
    /// Canonical `https://www.youtube.com/watch?v=<id>` URL.
    pub canonical_url: String,
    /// Video title (sanitized single-line display string).
    pub title: String,
    /// Channel / uploader name.
    pub channel: String,
    /// Duration in seconds (`None` for livestreams or unknown).
    pub duration_secs: Option<u64>,
    /// `true` if YouTube reports this video as an active livestream.
    pub is_live: bool,
    /// Safe thumbnail URL reconstructed strictly from the validated ID.
    pub thumbnail_url: String,
    /// Highest vertical video resolution reported (`0` if unknown).
    pub max_height: u32,
    /// `true` if this video is already downloaded in `%LOCALAPPDATA%\frame-rust\downloads\`.
    pub has_existing: bool,
}

/// Live progress update pushed to the WebView2 UI during a YouTube download.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct YouTubeDownloadProgress {
    /// Validated YouTube video ID.
    pub video_id: String,
    /// Stage identifier: `"probing"`, `"downloading"`, `"merging"`, `"saving"`.
    pub stage: String,
    /// Completion percentage (`0..=100`).
    pub percent: u8,
    /// Bytes downloaded so far.
    pub downloaded_bytes: u64,
    /// Total expected bytes (`0` if unknown).
    pub total_bytes: u64,
    /// Formatted speed string from `yt-dlp` (if available).
    pub speed: String,
    /// Formatted ETA string from `yt-dlp` (if available).
    pub eta: String,
    /// Concise status text for display.
    pub message: String,
}

/// Input parameters for importing a YouTube video wallpaper.
#[derive(Debug, Clone)]
pub struct YouTubeDownloadRequest {
    /// User-pasted YouTube URL (validated and replaced with canonical URL).
    pub url: String,
    /// Target maximum quality tier (`720p`, `1080p`, `1440p`, `4K`).
    pub quality: YouTubeQuality,
    /// Download with audio (`false` by default for silent wallpapers).
    pub include_audio: bool,
    /// Immediately apply on the desktop after import finishes.
    pub apply: bool,
}

/// Final outcome emitted by a background YouTube download worker thread.
#[derive(Debug)]
pub struct YouTubeDownloadOutcome {
    /// Validated video ID (empty if URL validation failed).
    pub video_id: String,
    /// Video title used in success toast / active wallpaper label.
    pub title: String,
    /// Whether the UI requested immediate desktop apply.
    pub apply: bool,
    /// `true` if audio was requested without `ffmpeg`, falling back to a single pre-muxed stream.
    pub audio_fallback_used: bool,
    /// Resulting wallpaper directory path on disk, or a user-facing error message.
    pub result: Result<PathBuf, String>,
}

/// Friendly error message shown whenever `yt-dlp` is not installed externally.
#[must_use]
pub fn missing_ytdlp_message() -> &'static str {
    if cfg!(target_os = "linux") {
        "yt-dlp is not installed. Install it with your package manager or pipx, or set FRAME_YTDLP_PATH, then click Recheck."
    } else {
        "yt-dlp is not installed. Install it externally (for example: `winget install yt-dlp.yt-dlp`), or set FRAME_YTDLP_PATH, then click Recheck."
    }
}

/// Probes whether external `yt-dlp`, optional `ffmpeg`, and `libmpv-2.dll` are available.
#[must_use]
pub fn check_ytdlp_status() -> YouTubeToolStatus {
    let ffmpeg_installed = find_external_ffmpeg().is_some();
    let libmpv_available = probe_libmpv_available();
    let Some(ytdlp_path) = find_external_ytdlp() else {
        return YouTubeToolStatus {
            ytdlp_installed: false,
            ytdlp_version: None,
            ytdlp_path: None,
            ffmpeg_installed,
            libmpv_available,
        };
    };

    let mut cmd = base_ytdlp_command(&ytdlp_path, None);
    cmd.arg("--ignore-config").arg("--version");
    let version = run_command_captured(cmd, VERSION_TIMEOUT, None, MAX_STDERR_BYTES)
        .ok()
        .and_then(|(code, out, _)| {
            if code == 0 {
                let v = String::from_utf8_lossy(&out).trim().to_string();
                (!v.is_empty()).then(|| sanitize_text(&v, 64))
            } else {
                None
            }
        });

    YouTubeToolStatus {
        ytdlp_installed: true,
        ytdlp_version: version,
        ytdlp_path: Some(ytdlp_path.to_string_lossy().into_owned()),
        ffmpeg_installed,
        libmpv_available,
    }
}

/// Checks `libmpv-2.dll` availability via `frame-tools probe-libmpv` so `frame-ui` never
/// duplicates DLL search paths.
fn probe_libmpv_available() -> bool {
    let worker = crate::supervisor::resolve_worker_executable();
    if !worker.is_file() {
        return false;
    }
    let mut cmd = Command::new(worker);
    cmd.in_background()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .arg("probe-libmpv");
    run_command_captured(cmd, Duration::from_secs(5), None, 4096)
        .is_ok_and(|(code, _, _)| code == 0)
}

/// Saves a zero-disk direct-stream YouTube entry (`stream.json` + `project.json` + `preview.jpg`)
/// for either a long regular video (e.g. 4h/12h) OR a livestream.
pub fn save_youtube_stream_wallpaper(
    req: &YouTubeDownloadRequest,
    cancel: &Arc<AtomicBool>,
) -> YouTubeDownloadOutcome {
    let parsed = match parse_and_validate_youtube_url(&req.url) {
        Ok(p) => p,
        Err(err) => {
            return YouTubeDownloadOutcome {
                video_id: String::new(),
                title: String::new(),
                apply: req.apply,
                audio_fallback_used: false,
                result: Err(err),
            };
        }
    };

    let vid = parsed.video_id.clone();
    let mut title_out = format!("YouTube ({vid})");

    let res = (|| -> Result<PathBuf, String> {
        if !probe_libmpv_available() {
            return Err(
                "Direct YouTube streaming requires libmpv-2.dll (not found). Use a release build with libmpv-2.dll, or click Download & Save for smaller videos."
                    .to_string(),
            );
        }
        let ytdlp_path =
            find_external_ytdlp().ok_or_else(|| missing_ytdlp_message().to_string())?;
        let meta_json = fetch_metadata_json(&ytdlp_path, &parsed.canonical_url, Some(cancel))?;
        let preview = parse_youtube_preview_json(&meta_json, &vid, &parsed.canonical_url, false)?;
        title_out = preview.title.clone();

        let target_dir = external_downloads_dir().join(&parsed.folder_slug);
        fs::create_dir_all(&target_dir)
            .map_err(|e| format!("Failed to create stream folder: {e}"))?;

        let manifest = StreamManifest {
            schema_version: STREAM_MANIFEST_SCHEMA_VERSION,
            provider: "youtube".to_string(),
            video_id: vid.clone(),
            source_url: parsed.canonical_url.clone(),
            quality: req.quality.label().to_string(),
            include_audio: req.include_audio,
            is_live: preview.is_live,
            title: preview.title.clone(),
            channel: preview.channel.clone(),
        };
        manifest.save_to_dir(&target_dir)?;

        let preview_name = save_sanitized_thumbnail(&target_dir, &vid).ok();

        let mut tags = vec!["YouTube".to_string(), "Stream".to_string()];
        if preview.is_live {
            tags.push("Live".to_string());
        }
        let mut desc_parts = Vec::new();
        if !preview.channel.is_empty() {
            desc_parts.push(format!("Channel: {}", preview.channel));
        }
        desc_parts.push(if preview.is_live {
            format!("Live stream · {}", req.quality.label())
        } else {
            format!("Direct stream (0 disk) · {}", req.quality.label())
        });
        if !req.include_audio {
            desc_parts.push("Silent (video-only)".to_string());
        }
        desc_parts.push(format!("Source: {}", parsed.canonical_url));

        let project_json = serde_json::json!({
            "title": preview.title,
            "type": "video",
            "file": STREAM_MANIFEST_FILE,
            "preview": preview_name,
            "description": desc_parts.join(" · "),
            "contentrating": "Everyone",
            "tags": tags,
            "workshopid": parsed.folder_slug,
        });
        let pretty = serde_json::to_string_pretty(&project_json)
            .map_err(|e| format!("Failed to encode project.json: {e}"))?;
        let tmp_proj = target_dir.join("project.json.tmp");
        fs::write(&tmp_proj, pretty).map_err(|e| format!("Failed to write project.json: {e}"))?;
        fs::rename(&tmp_proj, target_dir.join("project.json"))
            .map_err(|e| format!("Failed to save project.json: {e}"))?;

        Ok(target_dir)
    })();

    YouTubeDownloadOutcome {
        video_id: vid,
        title: title_out,
        apply: req.apply,
        audio_fallback_used: false,
        result: res,
    }
}

/// Fetches metadata preview for a validated YouTube URL using external `yt-dlp`.
pub fn probe_youtube_url(
    raw_url: &str,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<YouTubePreview, String> {
    let parsed = parse_and_validate_youtube_url(raw_url)?;
    let ytdlp_path = find_external_ytdlp().ok_or_else(|| missing_ytdlp_message().to_string())?;
    let json = fetch_metadata_json(&ytdlp_path, &parsed.canonical_url, cancel)?;
    let existing_dir = external_downloads_dir().join(&parsed.folder_slug);
    let has_existing = existing_dir.join("project.json").is_file();
    parse_youtube_preview_json(&json, &parsed.video_id, &parsed.canonical_url, has_existing)
}

/// Downloads a YouTube video using external `yt-dlp` into
/// `%LOCALAPPDATA%\frame-rust\downloads\yt-<id_lower>-<hash8>\`, generates a clean `preview.jpg`
/// and Wallpaper Engine–compatible `project.json`, and returns the wallpaper folder path.
pub fn download_youtube_wallpaper_with_progress<F>(
    req: &YouTubeDownloadRequest,
    cancel: &Arc<AtomicBool>,
    mut on_progress: F,
) -> YouTubeDownloadOutcome
where
    F: FnMut(YouTubeDownloadProgress),
{
    let parsed = match parse_and_validate_youtube_url(&req.url) {
        Ok(p) => p,
        Err(err) => {
            return YouTubeDownloadOutcome {
                video_id: String::new(),
                title: String::new(),
                apply: req.apply,
                audio_fallback_used: false,
                result: Err(err),
            };
        }
    };

    let vid = parsed.video_id.clone();
    let mut title_out = format!("YouTube ({vid})");
    let mut audio_fallback_used = false;

    let res = (|| -> Result<PathBuf, String> {
        if cancel.load(Ordering::Acquire) {
            return Err("Download cancelled.".to_string());
        }

        let ytdlp_path =
            find_external_ytdlp().ok_or_else(|| missing_ytdlp_message().to_string())?;
        let ffmpeg_path = find_external_ffmpeg();

        on_progress(YouTubeDownloadProgress {
            video_id: vid.clone(),
            stage: "probing".to_string(),
            percent: 0,
            downloaded_bytes: 0,
            total_bytes: 0,
            speed: String::new(),
            eta: String::new(),
            message: "Fetching video info…".to_string(),
        });

        let meta_json = fetch_metadata_json(&ytdlp_path, &parsed.canonical_url, Some(cancel))?;
        let preview = parse_youtube_preview_json(&meta_json, &vid, &parsed.canonical_url, false)?;
        if preview.is_live {
            return Err(
                "Livestreams cannot be downloaded as a local file. Paste a regular YouTube video URL."
                    .to_string(),
            );
        }
        title_out = preview.title.clone();

        let target_dir = external_downloads_dir().join(&parsed.folder_slug);
        let stage_dir = target_dir.join(format!("tmp-{}", std::process::id()));
        if stage_dir.exists() {
            let _ = fs::remove_dir_all(&stage_dir);
        }
        fs::create_dir_all(&stage_dir)
            .map_err(|e| format!("Failed to create download folder: {e}"))?;

        let cleanup_stage = |d: &Path| {
            let _ = fs::remove_dir_all(d);
        };

        let (format_sel, fb) = req
            .quality
            .ytdlp_format_selector(req.include_audio, ffmpeg_path.is_some());
        audio_fallback_used = fb;

        let mut cmd = base_ytdlp_command(&ytdlp_path, Some(&stage_dir));
        append_hardened_ytdlp_flags(&mut cmd);
        cmd.arg("-f")
            .arg(&format_sel)
            .arg("--max-filesize")
            .arg(MAX_DOWNLOAD_FILESIZE_ARG)
            .arg("--no-part")
            .arg("--newline")
            .arg("--progress")
            .arg("--progress-template")
            .arg(PROGRESS_TEMPLATE)
            .arg("-o")
            .arg("media.%(ext)s");

        if req.include_audio
            && let Some(ref ff) = ffmpeg_path
        {
            // Omit forced `--merge-output-format mp4` so VP9/AV1+Opus fallbacks merge safely
            // into a compatible container (mkv/webm) instead of failing in older ffmpeg builds.
            cmd.arg("--ffmpeg-location").arg(ff);
        }

        cmd.arg("--").arg(&parsed.canonical_url);

        on_progress(YouTubeDownloadProgress {
            video_id: vid.clone(),
            stage: "downloading".to_string(),
            percent: 0,
            downloaded_bytes: 0,
            total_bytes: 0,
            speed: String::new(),
            eta: String::new(),
            message: format!("Downloading ({})…", req.quality.label()),
        });

        let dl_result = run_ytdlp_download(cmd, cancel, &vid, &mut on_progress);
        if let Err(err) = dl_result {
            cleanup_stage(&stage_dir);
            return Err(err);
        }

        on_progress(YouTubeDownloadProgress {
            video_id: vid.clone(),
            stage: "saving".to_string(),
            percent: 100,
            downloaded_bytes: 0,
            total_bytes: 0,
            speed: String::new(),
            eta: String::new(),
            message: "Saving wallpaper & thumbnail…".to_string(),
        });

        let downloaded_media = find_downloaded_media_file(&stage_dir).ok_or_else(|| {
            cleanup_stage(&stage_dir);
            "yt-dlp finished, but no video file was produced (it may exceed the 500 MB safety cap)."
                .to_string()
        })?;
        let ext = downloaded_media
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .filter(|e| matches!(e.as_str(), "mp4" | "webm" | "mkv" | "mov" | "m4v"))
            .unwrap_or_else(|| "mp4".to_string());
        let media_filename = format!("wallpaper.{ext}");
        let final_media_path = target_dir.join(&media_filename);

        // Replace atomically first; only remove stale `wallpaper.*` of other extensions AFTER
        // the new media file is safely in place. Surface a clear message if the active worker
        // currently holds an open Windows file lock on the existing wallpaper.
        if let Err(err) = fs::rename(&downloaded_media, &final_media_path) {
            if final_media_path.exists() {
                let backup = target_dir.join(format!("wallpaper.{ext}.bak"));
                let _ = fs::remove_file(&backup);
                if fs::rename(&final_media_path, &backup).is_ok() {
                    if let Err(err2) = fs::rename(&downloaded_media, &final_media_path) {
                        let _ = fs::rename(&backup, &final_media_path);
                        cleanup_stage(&stage_dir);
                        return Err(format!(
                            "Failed to replace existing video (it may be playing right now — stop it and retry): {err2}"
                        ));
                    }
                    let _ = fs::remove_file(&backup);
                } else {
                    cleanup_stage(&stage_dir);
                    return Err(format!(
                        "Existing video is currently in use (stop the active wallpaper and retry): {err}"
                    ));
                }
            } else {
                cleanup_stage(&stage_dir);
                return Err(format!("Failed to finalize downloaded video: {err}"));
            }
        }
        if let Ok(entries) = fs::read_dir(&target_dir) {
            let keep_name = media_filename.to_ascii_lowercase();
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().to_ascii_lowercase();
                if name.starts_with("wallpaper.") && name != keep_name && e.path().is_file() {
                    let _ = fs::remove_file(e.path());
                }
            }
        }
        cleanup_stage(&stage_dir);

        // Remove `stream.json` if switching an existing stream entry to a local download.
        let _ = fs::remove_file(target_dir.join(STREAM_MANIFEST_FILE));
        // Fetch thumbnail strictly from i.ytimg.com and re-encode via `image` crate.
        let preview_name = save_sanitized_thumbnail(&target_dir, &vid).ok();

        let mut desc_parts = Vec::new();
        if !preview.channel.is_empty() {
            desc_parts.push(format!("Channel: {}", preview.channel));
        }
        desc_parts.push(format!("Quality: {}", req.quality.label()));
        if !req.include_audio {
            desc_parts.push("Silent (video-only)".to_string());
        } else if audio_fallback_used {
            desc_parts.push("Audio (pre-muxed fallback; install ffmpeg for HD audio)".to_string());
        }
        desc_parts.push(format!("Source: {}", parsed.canonical_url));

        let project_json = serde_json::json!({
            "title": preview.title,
            "type": "video",
            "file": media_filename,
            "preview": preview_name,
            "description": desc_parts.join(" · "),
            "contentrating": "Everyone",
            "tags": ["YouTube"],
            "workshopid": parsed.folder_slug,
        });
        let pretty = serde_json::to_string_pretty(&project_json)
            .map_err(|e| format!("Failed to encode project.json: {e}"))?;
        let tmp_proj = target_dir.join("project.json.tmp");
        fs::write(&tmp_proj, pretty).map_err(|e| format!("Failed to write project.json: {e}"))?;
        fs::rename(&tmp_proj, target_dir.join("project.json"))
            .map_err(|e| format!("Failed to save project.json: {e}"))?;

        Ok(target_dir)
    })();

    YouTubeDownloadOutcome {
        video_id: vid,
        title: title_out,
        apply: req.apply,
        audio_fallback_used,
        result: res,
    }
}

fn base_ytdlp_command(ytdlp_path: &Path, work_dir: Option<&Path>) -> Command {
    let mut cmd = Command::new(ytdlp_path);
    cmd.in_background()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_remove("PYTHONPATH")
        .env_remove("PYTHONHOME")
        .env_remove("PYTHONSTARTUP");
    if let Some(dir) = work_dir {
        cmd.current_dir(dir);
    } else {
        cmd.current_dir(std::env::temp_dir());
    }
    cmd
}

fn append_hardened_ytdlp_flags(cmd: &mut Command) {
    cmd.args([
        "--ignore-config",
        "--no-plugin-dirs",
        "--no-exec",
        "--no-playlist",
        "--use-extractors",
        "youtube",
        "--no-cookies",
        "--no-cache-dir",
        "--no-warnings",
        "--socket-timeout",
        "15",
        "--retries",
        "2",
    ]);
}

fn fetch_metadata_json(
    ytdlp_path: &Path,
    canonical_url: &str,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<Value, String> {
    let mut cmd = base_ytdlp_command(ytdlp_path, None);
    append_hardened_ytdlp_flags(&mut cmd);
    cmd.args(["--dump-single-json", "--skip-download", "--"])
        .arg(canonical_url);

    let (code, stdout, stderr) =
        run_command_captured(cmd, PROBE_TIMEOUT, cancel, MAX_METADATA_BYTES)?;
    if code != 0 {
        return Err(summarize_ytdlp_error(&String::from_utf8_lossy(&stderr)));
    }
    serde_json::from_slice(&stdout).map_err(|e| format!("Failed to read yt-dlp metadata: {e}"))
}

fn run_command_captured(
    mut cmd: Command,
    timeout: Duration,
    cancel: Option<&Arc<AtomicBool>>,
    max_stdout: usize,
) -> Result<(i32, Vec<u8>, Vec<u8>), String> {
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to start yt-dlp: {e}"))?;
    let job = match WorkerJob::new_kill_on_close() {
        Ok(j) => {
            j.assign(&child);
            Some(j)
        }
        Err(err) => {
            tracing::warn!("failed to create yt-dlp job object: {err}");
            None
        }
    };

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let out_handle = thread::spawn(move || read_capped(stdout_pipe, max_stdout));
    let err_handle = thread::spawn(move || read_capped(stderr_pipe, MAX_STDERR_BYTES));

    let started = Instant::now();
    let exit_code = loop {
        if let Some(c) = cancel
            && c.load(Ordering::Acquire)
        {
            let _ = child.kill();
            // Drop job BEFORE joining pipe readers so KILL_ON_JOB_CLOSE terminates any
            // PyInstaller child Python / ffmpeg processes holding stdout/stderr open.
            drop(job);
            let _ = child.wait();
            let _ = out_handle.join();
            let _ = err_handle.join();
            return Err("Cancelled.".to_string());
        }
        if started.elapsed() >= timeout {
            let _ = child.kill();
            drop(job);
            let _ = child.wait();
            let _ = out_handle.join();
            let _ = err_handle.join();
            return Err("yt-dlp timed out. Check your connection and retry.".to_string());
        }
        match child.try_wait() {
            Ok(Some(status)) => break status.code().unwrap_or(-1),
            Ok(None) => thread::sleep(Duration::from_millis(40)),
            Err(e) => {
                let _ = child.kill();
                drop(job);
                let _ = child.wait();
                return Err(format!("Failed waiting for yt-dlp: {e}"));
            }
        }
    };

    drop(job);
    let stdout = out_handle.join().unwrap_or_default();
    let stderr = err_handle.join().unwrap_or_default();
    Ok((exit_code, stdout, stderr))
}

fn run_ytdlp_download<F>(
    mut cmd: Command,
    cancel: &Arc<AtomicBool>,
    video_id: &str,
    on_progress: &mut F,
) -> Result<(), String>
where
    F: FnMut(YouTubeDownloadProgress),
{
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to start yt-dlp: {e}"))?;
    let job = match WorkerJob::new_kill_on_close() {
        Ok(j) => {
            j.assign(&child);
            Some(j)
        }
        Err(err) => {
            tracing::warn!("failed to create yt-dlp job object: {err}");
            None
        }
    };

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let (tx, rx) = mpsc::channel::<YouTubeDownloadProgress>();
    let vid = video_id.to_string();

    let out_handle = thread::spawn(move || {
        if let Some(out) = stdout_pipe {
            let reader = BufReader::new(out);
            for line in reader.lines().map_while(Result::ok) {
                if let Some(prog) = parse_progress_line(&line, &vid) {
                    let _ = tx.send(prog);
                } else if line.contains("[Merger]") {
                    let _ = tx.send(YouTubeDownloadProgress {
                        video_id: vid.clone(),
                        stage: "merging".to_string(),
                        percent: 99,
                        downloaded_bytes: 0,
                        total_bytes: 0,
                        speed: String::new(),
                        eta: String::new(),
                        message: "Merging video & audio…".to_string(),
                    });
                }
            }
        }
    });
    let err_handle = thread::spawn(move || read_capped(stderr_pipe, MAX_STDERR_BYTES));

    let started = Instant::now();
    let exit_code = loop {
        while let Ok(p) = rx.try_recv() {
            on_progress(p);
        }
        if cancel.load(Ordering::Acquire) {
            let _ = child.kill();
            // Drop job BEFORE joining pipe readers so KILL_ON_JOB_CLOSE terminates any
            // PyInstaller child Python / ffmpeg processes holding stdout/stderr open.
            drop(job);
            let _ = child.wait();
            let _ = out_handle.join();
            let _ = err_handle.join();
            return Err("Download cancelled.".to_string());
        }
        if started.elapsed() >= DOWNLOAD_TIMEOUT {
            let _ = child.kill();
            drop(job);
            let _ = child.wait();
            let _ = out_handle.join();
            let _ = err_handle.join();
            return Err("Download timed out.".to_string());
        }
        match child.try_wait() {
            Ok(Some(status)) => break status.code().unwrap_or(-1),
            Ok(None) => thread::sleep(Duration::from_millis(50)),
            Err(e) => {
                let _ = child.kill();
                drop(job);
                let _ = child.wait();
                return Err(format!("Failed waiting for yt-dlp: {e}"));
            }
        }
    };

    drop(job);
    let _ = out_handle.join();
    while let Ok(p) = rx.try_recv() {
        on_progress(p);
    }
    let stderr = err_handle.join().unwrap_or_default();
    if exit_code != 0 {
        return Err(summarize_ytdlp_error(&String::from_utf8_lossy(&stderr)));
    }
    Ok(())
}

fn read_capped<R: Read>(pipe: Option<R>, cap: usize) -> Vec<u8> {
    let Some(mut reader) = pipe else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(4096.min(cap));
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let remaining = cap.saturating_sub(out.len());
                if remaining > 0 {
                    out.extend_from_slice(&buf[..n.min(remaining)]);
                }
            }
        }
    }
    out
}

fn find_downloaded_media_file(dir: &Path) -> Option<PathBuf> {
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if name.starts_with("media.")
            && !name.ends_with(".part")
            && !name.ends_with(".ytdl")
            && !name.ends_with(".temp")
        {
            return Some(path);
        }
    }
    None
}

fn save_sanitized_thumbnail(target_dir: &Path, video_id: &str) -> Result<String, String> {
    let raw = download_youtube_thumbnail_bytes(video_id)?;
    let decoded =
        image::load_from_memory(&raw).map_err(|e| format!("Failed to decode thumbnail: {e}"))?;
    let resized = if decoded.width() > 640 || decoded.height() > 360 {
        decoded.thumbnail(640, 360).to_rgb8()
    } else {
        decoded.to_rgb8()
    };
    let mut out = Vec::with_capacity(32 * 1024);
    let mut enc = JpegEncoder::new_with_quality(Cursor::new(&mut out), 86);
    enc.encode_image(&resized)
        .map_err(|e| format!("Failed to encode thumbnail: {e}"))?;
    let tmp = target_dir.join("preview.jpg.tmp");
    fs::write(&tmp, &out).map_err(|e| format!("Failed writing preview.jpg: {e}"))?;
    fs::rename(&tmp, target_dir.join("preview.jpg"))
        .map_err(|e| format!("Failed saving preview.jpg: {e}"))?;
    Ok("preview.jpg".to_string())
}

/// Parses a structured `--progress-template` stdout line into [`YouTubeDownloadProgress`].
#[must_use]
pub fn parse_progress_line(line: &str, video_id: &str) -> Option<YouTubeDownloadProgress> {
    let payload = line.trim().strip_prefix(PROGRESS_PREFIX)?;
    let mut parts = payload.splitn(6, '|');
    let downloaded = parse_opt_u64(parts.next()?).unwrap_or(0);
    let total_exact = parse_opt_u64(parts.next().unwrap_or(""));
    let total_est = parse_opt_u64(parts.next().unwrap_or(""));
    let total = total_exact.or(total_est).unwrap_or(0);
    let pct_str = parts
        .next()
        .unwrap_or("")
        .trim()
        .trim_end_matches('%')
        .trim();
    let speed = clean_metric(parts.next().unwrap_or(""));
    let eta = clean_metric(parts.next().unwrap_or(""));

    let pct = if let Ok(f) = pct_str.parse::<f64>() {
        f.clamp(0.0, 99.0).round() as u8
    } else if total > 0 {
        downloaded
            .saturating_mul(100)
            .checked_div(total)
            .map_or(0, |p| p.min(99) as u8)
    } else {
        0
    };

    Some(YouTubeDownloadProgress {
        video_id: video_id.to_string(),
        stage: "downloading".to_string(),
        percent: pct,
        downloaded_bytes: downloaded,
        total_bytes: total,
        speed,
        eta,
        message: "Downloading video…".to_string(),
    })
}

fn parse_opt_u64(raw: &str) -> Option<u64> {
    let t = raw.trim();
    if t.is_empty() || t == "NA" || t == "None" {
        return None;
    }
    t.parse::<u64>()
        .ok()
        .or_else(|| t.parse::<f64>().ok().map(|f| f.max(0.0) as u64))
}

fn clean_metric(raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() || t == "NA" || t == "Unknown" || t == "None" {
        String::new()
    } else {
        sanitize_text(t, 32)
    }
}

/// Parses `yt-dlp --dump-single-json` output into a safe [`YouTubePreview`].
pub fn parse_youtube_preview_json(
    root: &Value,
    video_id: &str,
    canonical_url: &str,
    has_existing: bool,
) -> Result<YouTubePreview, String> {
    let title = root
        .get("title")
        .and_then(Value::as_str)
        .map(|s| sanitize_text(s, 180))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("YouTube ({video_id})"));
    let channel = root
        .get("channel")
        .or_else(|| root.get("uploader"))
        .and_then(Value::as_str)
        .map(|s| sanitize_text(s, 120))
        .unwrap_or_default();
    let duration_secs = root
        .get("duration")
        .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f.max(0.0) as u64)));
    let is_live = root
        .get("is_live")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut max_height = root
        .get("height")
        .and_then(Value::as_u64)
        .map_or(0, |h| h.min(u64::from(u32::MAX)) as u32);
    if let Some(formats) = root.get("formats").and_then(Value::as_array) {
        for f in formats {
            if let Some(h) = f.get("height").and_then(Value::as_u64) {
                let h32 = h.min(u64::from(u32::MAX)) as u32;
                if h32 > max_height {
                    max_height = h32;
                }
            }
        }
    }

    Ok(YouTubePreview {
        video_id: video_id.to_string(),
        canonical_url: canonical_url.to_string(),
        title,
        channel,
        duration_secs,
        is_live,
        thumbnail_url: format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg"),
        max_height,
        has_existing,
    })
}

fn summarize_ytdlp_error(stderr: &str) -> String {
    let last_err = stderr
        .lines()
        .map(str::trim)
        .rfind(|l| l.starts_with("ERROR:"))
        .or_else(|| stderr.lines().map(str::trim).rfind(|l| !l.is_empty()))
        .unwrap_or("");
    let low = last_err.to_ascii_lowercase();
    if low.contains("private video") {
        return "This video is private and cannot be imported.".to_string();
    }
    if low.contains("video unavailable") || low.contains("removed") {
        return "This YouTube video is unavailable or has been removed.".to_string();
    }
    if low.contains("confirm your age") {
        return "Age-restricted videos require sign-in and are not supported.".to_string();
    }
    if low.contains("sign in to confirm") || low.contains("bot") {
        return "YouTube requested bot verification. Try again later or update your external yt-dlp."
            .to_string();
    }
    if last_err.is_empty() {
        return "yt-dlp failed. Make sure yt-dlp is up to date and the URL is accessible."
            .to_string();
    }
    sanitize_text(last_err.trim_start_matches("ERROR:").trim(), 220)
}

fn sanitize_text(raw: &str, max_chars: usize) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        let mut out: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_structured_ytdlp_progress_line() {
        let line = "frame-yt-prog:5242880|10485760|NA| 50.0%| 2.45MiB/s|00:02";
        let p = parse_progress_line(line, "dQw4w9WgXcQ").expect("progress parsed");
        assert_eq!(p.percent, 50);
        assert_eq!(p.downloaded_bytes, 5_242_880);
        assert_eq!(p.total_bytes, 10_485_760);
        assert_eq!(p.speed, "2.45MiB/s");
        assert_eq!(p.eta, "00:02");
        assert!(parse_progress_line("random log line", "dQw4w9WgXcQ").is_none());
    }

    #[test]
    fn parses_preview_metadata_and_sanitizes_control_chars() {
        let json = serde_json::json!({
            "title": "Rainy Night\nLoop\t4K",
            "channel": "Ambient Studio",
            "duration": 180.4,
            "is_live": false,
            "formats": [
                { "height": 720 },
                { "height": 2160 }
            ]
        });
        let p = parse_youtube_preview_json(
            &json,
            "dQw4w9WgXcQ",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            true,
        )
        .expect("preview parsed");
        assert_eq!(p.title, "Rainy Night Loop 4K");
        assert_eq!(p.channel, "Ambient Studio");
        assert_eq!(p.duration_secs, Some(180));
        assert!(!p.is_live);
        assert_eq!(p.max_height, 2160);
        assert!(p.has_existing);
        assert_eq!(
            p.thumbnail_url,
            "https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg"
        );
    }

    #[test]
    fn summarizes_common_ytdlp_errors() {
        assert!(summarize_ytdlp_error("ERROR: Private video").contains("private"));
        assert!(
            summarize_ytdlp_error("ERROR: Sign in to confirm you're not a bot")
                .contains("bot verification")
        );
        assert!(summarize_ytdlp_error("ERROR: Video unavailable").contains("unavailable"));
        assert!(
            summarize_ytdlp_error("ERROR: [youtube] x: Sign in to confirm your age. This video")
                .contains("Age-restricted")
        );
    }
}
