//! Live background wallpaper worker supervisor backed by a Win32 RAII Job Object
//! (or parent-death signals on Linux).
//!
//! Supports both single all-displays playback (`"default"`) and **independent per-monitor**
//! workers (`\\.\DISPLAY1`, `\\.\DISPLAY2`, ...) so multi-monitor users can run different
//! Scene, Video, Web, or Application wallpapers on each display simultaneously with 100%
//! crash isolation and zero leaked processes.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use frame_scene::{AppSettings, StreamTelemetry};
use serde::Serialize;

use crate::i18n::{tr_fmt, tr_or};
use crate::process::{
    BackgroundCommand, ReadyEvent, WORKER_EXE_NAME, WorkerJob, process_memory_bytes,
};
use crate::static_wallpaper::StaticWallpaperSyncer;

/// Generous upper bound before retiring an un-signaled previous worker (prevents premature
/// desktop blanks on heavy scenes while still guarding against hung workers, #86).
const RETIRING_WORKER_MAX_WAIT: Duration = Duration::from_secs(60);

/// Serializable playback status pushed to the desktop UI.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SupervisorStatus {
    /// `"running"`, `"paused"`, `"stopped"`, or `"error"`.
    pub state: String,
    /// Primary active wallpaper path (or first running monitor's wallpaper).
    pub active_path: Option<String>,
    /// Human-readable title of the active wallpaper(s).
    pub active_title: Option<String>,
    /// Number of active independent wallpaper workers.
    pub worker_count: usize,
    /// Primary active worker PID when running.
    pub pid: Option<u32>,
    /// Total live Working Set RAM across all running wallpaper workers in MiB.
    pub memory_mb: Option<f32>,
    /// `true` when any active worker is running the built-in Now Playing / Music wallpaper.
    pub music_active: bool,
    /// Live network & playback telemetry from the active stream worker (if streaming).
    pub stream_telemetry: Option<StreamTelemetry>,
    /// Total stream bytes downloaded across the entire `frame-rust` app session.
    pub session_network_bytes: u64,
    /// Whether playback is manually paused.
    pub paused: bool,
    /// Whether global audio is muted.
    pub muted: bool,
    /// Most recent launch or exit diagnostic, if any.
    pub last_error: Option<String>,
}

type SharedTelemetry = Arc<Mutex<Option<StreamTelemetry>>>;

struct WorkerSlot {
    monitor_key: String,
    wallpaper_path: PathBuf,
    title: String,
    child: Option<Child>,
    telemetry: SharedTelemetry,
    ready_event: Option<ReadyEvent>,
    ready_signaled: bool,
    announce_ready: bool,
}

struct RetiringWorker {
    child: Child,
    monitor_key: String,
    wallpaper_path: PathBuf,
    title: String,
    telemetry: SharedTelemetry,
    started_at: Instant,
}

/// Crashes older than this no longer count against restarting a wallpaper.
const CRASH_MEMORY: Duration = Duration::from_secs(10 * 60);
/// Wait before each restart after a crash. After the last one the wallpaper stays stopped.
const RESTART_DELAYS: [Duration; 3] = [
    Duration::from_secs(2),
    Duration::from_secs(10),
    Duration::from_secs(30),
];

/// Crashes of the wallpaper of one monitor.
#[derive(Default)]
struct CrashLog {
    times: Vec<Instant>,
    restart_at: Option<Instant>,
}

impl CrashLog {
    /// Notes a crash and says whether the wallpaper will be started again.
    fn note(&mut self, now: Instant) -> bool {
        self.times
            .retain(|time| now.duration_since(*time) < CRASH_MEMORY);
        self.restart_at = RESTART_DELAYS
            .get(self.times.len())
            .map(|delay| now + *delay);
        self.times.push(now);
        self.restart_at.is_some()
    }

    /// Whether it is time to start the wallpaper again. Only says so once.
    fn take_due(&mut self, now: Instant) -> bool {
        let due = self.restart_at.is_some_and(|at| now >= at);
        if due {
            self.restart_at = None;
        }
        due
    }
}

/// Manages one or more isolated background wallpaper worker processes (all-displays or per-monitor).
pub struct WallpaperSupervisor {
    worker_exe: PathBuf,
    job: Option<WorkerJob>,
    workers: BTreeMap<String, WorkerSlot>,
    retiring: Vec<RetiringWorker>,
    ready_titles: Vec<String>,
    completed_network_bytes: u64,
    next_event_seq: u64,
    paused: bool,
    last_error: Option<String>,
    static_syncer: StaticWallpaperSyncer,
    crashes: BTreeMap<String, CrashLog>,
}

impl WallpaperSupervisor {
    /// Creates a new supervisor resolving the sibling `frame-tools.exe` worker binary.
    #[must_use]
    pub fn new() -> Self {
        let worker_exe = resolve_worker_executable();
        // On Linux each worker dies with this process by itself (see `BackgroundCommand`).
        let job = if cfg!(windows) {
            WorkerJob::new_kill_on_close().ok()
        } else {
            None
        };
        Self {
            worker_exe,
            job,
            workers: BTreeMap::new(),
            retiring: Vec::new(),
            ready_titles: Vec::new(),
            completed_network_bytes: 0,
            next_event_seq: 1,
            paused: false,
            last_error: None,
            static_syncer: StaticWallpaperSyncer::new(),
            crashes: BTreeMap::new(),
        }
    }

    /// Returns the resolved path of the background worker executable.
    #[must_use]
    pub fn worker_executable(&self) -> &Path {
        &self.worker_exe
    }

    /// Launches (or replaces) the wallpaper on `monitor_key` (`"default"` for all monitors, or a
    /// specific Windows display device name like `\\.\DISPLAY1`).
    pub fn apply_on_monitor(
        &mut self,
        monitor_key: &str,
        wallpaper_path: PathBuf,
        title: Option<String>,
        settings: &AppSettings,
    ) -> Result<(), String> {
        let key = if monitor_key.trim().is_empty() {
            "default".to_string()
        } else {
            monitor_key.trim().to_string()
        };

        let resolved_title = title.unwrap_or_else(|| {
            wallpaper_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_else(|| tr_or(&settings.language, "common.wallpaper", "Wallpaper"))
                .to_string()
        });

        self.paused = false;
        self.last_error = None;

        // Collect previously active slots so they can stay visible on the desktop while the
        // new worker initializes, then retire cleanly the instant frame 1 signals readiness.
        // Exception (#91): libmpv (`vo=gpu-next`, `d3d11-flip=yes`) can freeze on NVIDIA when two
        // video workers overlap on the same monitor HWND and the older one is abruptly killed.
        // For video/stream switches we terminate displaced workers cleanly *before* spawning.
        let mut displaced_slots: Vec<WorkerSlot> = Vec::new();
        let mut flushed_bytes: u64 = 0;
        if key == "default" {
            for (_, slot) in std::mem::take(&mut self.workers) {
                flushed_bytes = flushed_bytes.saturating_add(take_slot_bytes(&slot.telemetry));
                if slot.child.is_some() {
                    displaced_slots.push(slot);
                }
            }
        } else {
            if let Some(old_default) = self.workers.remove("default") {
                flushed_bytes =
                    flushed_bytes.saturating_add(take_slot_bytes(&old_default.telemetry));
                if old_default.child.is_some() {
                    displaced_slots.push(old_default);
                }
            }
            if let Some(old_slot) = self.workers.remove(&key) {
                flushed_bytes = flushed_bytes.saturating_add(take_slot_bytes(&old_slot.telemetry));
                if old_slot.child.is_some() {
                    displaced_slots.push(old_slot);
                }
            }
        }
        self.completed_network_bytes = self.completed_network_bytes.saturating_add(flushed_bytes);

        // The freeze is in the Windows graphics stack; elsewhere the old worker stays for a gapless
        // change.
        let avoid_overlap = cfg!(windows)
            && (is_mpv_video_wallpaper(&wallpaper_path)
                || displaced_slots
                    .iter()
                    .any(|s| is_mpv_video_wallpaper(&s.wallpaper_path)));

        if avoid_overlap {
            // Stop any displaced or already-retiring overlapping workers before spawning libmpv
            // so its D3D11 flip swapchain initializes on a completely clean monitor surface (#91).
            self.terminate_retiring_children(&key);
            for mut old in displaced_slots.drain(..) {
                terminate_slot(&mut old);
            }
        }

        // Always attach a ready-event so we know the exact moment frame 1 is presented (#86).
        let seq = self.next_event_seq;
        self.next_event_seq = self.next_event_seq.wrapping_add(1);
        let ready_event = ReadyEvent::create(&format!("ready-{}-{seq}", std::process::id()));
        let event_arg = ready_event.as_ref().map(ReadyEvent::name);

        let (child, telemetry) =
            match self.spawn_worker_process(&key, &wallpaper_path, settings, event_arg) {
                Ok(pair) => pair,
                Err(err) => {
                    // Restore displaced slots if spawn failed immediately so the user keeps their
                    // previous live wallpaper instead of a blank screen (#86).
                    for old in displaced_slots {
                        self.workers.insert(old.monitor_key.clone(), old);
                    }
                    return Err(err);
                }
            };

        // Keep at most the latest displaced worker(s) overlapping on this display; kill any older
        // stale retiring ones, but leave other displays' hand-offs running.
        self.terminate_retiring_children(&key);
        if !displaced_slots.is_empty() {
            let now = Instant::now();
            for mut old in displaced_slots {
                if let Some(c) = old.child.take() {
                    self.retiring.push(RetiringWorker {
                        child: c,
                        monitor_key: key.clone(),
                        wallpaper_path: old.wallpaper_path,
                        title: old.title,
                        telemetry: old.telemetry,
                        started_at: now,
                    });
                }
            }
        }

        let sync_key = key.clone();
        let sync_path = wallpaper_path.clone();
        let ready_signaled = ready_event.is_none();
        self.workers.insert(
            key.clone(),
            WorkerSlot {
                monitor_key: key,
                wallpaper_path,
                title: resolved_title,
                child: Some(child),
                telemetry,
                ready_event,
                ready_signaled,
                announce_ready: true,
            },
        );
        if settings.sync_windows_wallpaper || settings.sync_windows_lockscreen {
            let update_lockscreen = sync_key == "default"
                || self.workers.len() == 1
                || is_primary_monitor_key(&sync_key);
            self.static_syncer.schedule_apply(
                &sync_key,
                sync_path,
                self.worker_exe.clone(),
                settings,
                update_lockscreen,
            );
        }
        Ok(())
    }

    /// Synchronizes all currently active wallpapers to the static Windows desktop wallpaper
    /// and/or lock screen (used when the user enables sync while wallpapers are already running).
    pub fn sync_active_static_wallpapers(
        &self,
        settings: &AppSettings,
        sync_desktop: bool,
        sync_lockscreen: bool,
    ) {
        if !sync_desktop && !sync_lockscreen {
            return;
        }
        let mut effective = settings.clone();
        effective.sync_windows_wallpaper = sync_desktop;
        effective.sync_windows_lockscreen = sync_lockscreen;

        let mut lockscreen_scheduled = false;
        let primary_key = primary_monitor_key();
        for (mon_key, slot) in &self.workers {
            let wants_lock = sync_lockscreen
                && !lockscreen_scheduled
                && (mon_key == "default"
                    || self.workers.len() == 1
                    || primary_key
                        .as_deref()
                        .is_some_and(|pk| pk.eq_ignore_ascii_case(mon_key)));
            if wants_lock {
                lockscreen_scheduled = true;
            }
            self.static_syncer.schedule_apply(
                mon_key,
                slot.wallpaper_path.clone(),
                self.worker_exe.clone(),
                &effective,
                wants_lock,
            );
        }
        // Fallback if none of the active per-monitor keys matched the primary display.
        if sync_lockscreen
            && !lockscreen_scheduled
            && let Some((mon_key, slot)) = self.workers.iter().next()
        {
            effective.sync_windows_wallpaper = false;
            self.static_syncer.schedule_apply(
                mon_key,
                slot.wallpaper_path.clone(),
                self.worker_exe.clone(),
                &effective,
                true,
            );
        }
    }

    /// Restores the backed-up original Windows static desktop wallpaper asynchronously.
    pub fn restore_static_desktop(&self) {
        self.static_syncer.schedule_restore_desktop();
    }

    /// Restores the backed-up original Windows lock screen image asynchronously.
    pub fn restore_static_lockscreen(&self) {
        self.static_syncer.schedule_restore_lockscreen();
    }

    /// Launches a wallpaper across all displays (`"default"`).
    pub fn apply(
        &mut self,
        wallpaper_path: PathBuf,
        title: Option<String>,
        settings: &AppSettings,
    ) -> Result<(), String> {
        self.apply_on_monitor("default", wallpaper_path, title, settings)
    }

    /// Stops all active wallpaper workers and clears assignments.
    pub fn stop(&mut self) {
        self.terminate_all_children();
        self.workers.clear();
        self.paused = false;
        self.last_error = None;
    }

    /// Pauses or resumes all active wallpapers (stopping workers while paused for guaranteed 0% GPU).
    pub fn set_paused(&mut self, paused: bool, settings: &AppSettings) -> Result<(), String> {
        if self.paused == paused {
            return Ok(());
        }
        self.paused = paused;
        if paused {
            self.terminate_all_children();
            Ok(())
        } else {
            self.last_error = None;
            let keys: Vec<String> = self.workers.keys().cloned().collect();
            for key in keys {
                let path = self.workers[&key].wallpaper_path.clone();
                let (child, telemetry) = self.spawn_worker_process(&key, &path, settings, None)?;
                if let Some(slot) = self.workers.get_mut(&key) {
                    slot.child = Some(child);
                    slot.telemetry = telemetry;
                    slot.ready_event = None;
                    slot.ready_signaled = true;
                    slot.announce_ready = false;
                }
            }
            Ok(())
        }
    }

    /// Stops a single per-monitor worker if active (used when rescoping the default display).
    pub fn stop_monitor(&mut self, monitor_key: &str) {
        self.terminate_retiring_children(monitor_key);
        if let Some(mut slot) = self.workers.remove(monitor_key) {
            self.completed_network_bytes = self
                .completed_network_bytes
                .saturating_add(take_slot_bytes(&slot.telemetry));
            if let Some(mut child) = slot.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    /// Restarts all active wallpaper workers using zero-gap overlap hotswap so updated
    /// properties or settings take effect with zero desktop flash.
    pub fn reload(&mut self, settings: &AppSettings) -> Result<(), String> {
        self.reload_matching(|_| true, settings)
    }

    /// Restarts only active workers whose wallpaper path matches `predicate`.
    pub fn reload_matching<F>(&mut self, predicate: F, settings: &AppSettings) -> Result<(), String>
    where
        F: Fn(&Path) -> bool,
    {
        if self.workers.is_empty() || self.paused {
            return Ok(());
        }
        let targets: Vec<(String, PathBuf, String)> = self
            .workers
            .iter()
            .filter(|(_, s)| predicate(&s.wallpaper_path))
            .map(|(k, s)| (k.clone(), s.wallpaper_path.clone(), s.title.clone()))
            .collect();
        if targets.is_empty() {
            return Ok(());
        }
        self.last_error = None;
        for (key, path, title) in targets {
            self.apply_on_monitor(&key, path, Some(title), settings)?;
        }
        Ok(())
    }

    /// Restarts only the workers showing `normalized_key`, leaving other monitors untouched.
    pub fn reload_wallpaper(
        &mut self,
        normalized_key: &str,
        settings: &AppSettings,
    ) -> Result<(), String> {
        if self.paused {
            return Ok(());
        }
        let targets: Vec<(String, PathBuf, String)> = self
            .workers
            .iter()
            .filter(|(_, s)| {
                frame_scene::normalize_wallpaper_key(&s.wallpaper_path) == normalized_key
            })
            .map(|(k, s)| (k.clone(), s.wallpaper_path.clone(), s.title.clone()))
            .collect();
        for (key, path, title) in targets {
            self.apply_on_monitor(&key, path, Some(title), settings)?;
        }
        Ok(())
    }

    /// Returns the primary active wallpaper path, if any.
    #[must_use]
    pub fn active_path(&self) -> Option<&Path> {
        self.workers
            .get("default")
            .or_else(|| self.workers.values().next())
            .map(|s| s.wallpaper_path.as_path())
    }

    /// Returns `true` if `path` is currently assigned to any running or paused worker.
    #[must_use]
    pub fn has_active_path(&self, normalized_key: &str) -> bool {
        self.workers
            .values()
            .any(|s| frame_scene::normalize_wallpaper_key(&s.wallpaper_path) == normalized_key)
    }

    /// Returns whether manual pause is enabled.
    #[must_use]
    pub fn is_paused(&self) -> bool {
        self.paused
    }

    /// Returns `true` while an active worker has reported live streaming telemetry.
    #[must_use]
    pub fn has_stream_telemetry(&self) -> bool {
        self.workers
            .values()
            .any(|s| s.child.is_some() && s.telemetry.lock().ok().is_some_and(|g| g.is_some()))
    }

    /// Returns `true` while an overlap-hotswap transition still has a previous worker waiting to retire.
    #[must_use]
    pub fn has_retiring(&self) -> bool {
        !self.retiring.is_empty()
    }

    /// Returns `true` while any active worker has not yet signaled frame-1 readiness.
    #[must_use]
    pub fn has_pending_ready(&self) -> bool {
        self.workers
            .values()
            .any(|s| s.child.is_some() && !s.ready_signaled)
    }

    /// Drains titles of workers that finished presenting frame 1 since the last check (#86).
    pub fn take_ready_titles(&mut self) -> Vec<String> {
        std::mem::take(&mut self.ready_titles)
    }

    /// Polls liveness and frame-1 readiness of all active worker children, retiring overlap-hotswap
    /// workers once their replacement signals readiness (or restoring a displaced worker if the
    /// replacement crashes before frame 1, #86). Returns `true` if any state changed.
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        let mut failed_before_ready: Vec<String> = Vec::new();
        for (mon_key, slot) in &mut self.workers {
            let Some(child) = slot.child.as_mut() else {
                continue;
            };
            if !slot.ready_signaled
                && slot
                    .ready_event
                    .as_ref()
                    .is_some_and(ReadyEvent::is_signaled)
            {
                slot.ready_signaled = true;
                slot.ready_event = None;
                if slot.announce_ready {
                    slot.announce_ready = false;
                    self.ready_titles.push(slot.title.clone());
                }
                changed = true;
            }
            match child.try_wait() {
                Ok(Some(exit)) => {
                    slot.child = None;
                    slot.ready_event = None;
                    self.completed_network_bytes = self
                        .completed_network_bytes
                        .saturating_add(take_slot_bytes(&slot.telemetry));
                    if !exit.success() {
                        let detail = read_last_worker_error_line();
                        let msg = detail.unwrap_or_else(|| {
                            format!("Worker ({}) exited with status {exit}", slot.monitor_key)
                        });
                        tracing::error!(
                            monitor = %slot.monitor_key,
                            wallpaper = %slot.wallpaper_path.display(),
                            "wallpaper worker failed: {msg}"
                        );
                        // One that never started is not a crash, unless it is starting again.
                        let restarts = (slot.ready_signaled || self.crashes.contains_key(mon_key))
                            && self
                                .crashes
                                .entry(mon_key.clone())
                                .or_default()
                                .note(Instant::now());
                        if !restarts {
                            self.crashes.remove(mon_key);
                            self.last_error = Some(msg);
                        }
                        if !slot.ready_signaled {
                            failed_before_ready.push(mon_key.clone());
                        }
                    }
                    changed = true;
                }
                Ok(None) => {}
                Err(e) => {
                    slot.child = None;
                    slot.ready_event = None;
                    self.last_error = Some(format!("Failed to poll worker process: {e}"));
                    if !slot.ready_signaled {
                        failed_before_ready.push(mon_key.clone());
                    }
                    changed = true;
                }
            }
        }
        // Roll back to the still-running previous worker if the replacement crashed before frame 1.
        for key in failed_before_ready {
            if let Some(pos) = self.retiring.iter().position(|r| r.monitor_key == key) {
                let mut prev = self.retiring.swap_remove(pos);
                let alive = matches!(prev.child.try_wait(), Ok(None));
                if alive {
                    tracing::warn!(
                        monitor = %key,
                        restored = %prev.title,
                        "replacement worker failed before frame 1; restoring previous wallpaper worker"
                    );
                    self.workers.insert(
                        key.clone(),
                        WorkerSlot {
                            monitor_key: key,
                            wallpaper_path: prev.wallpaper_path,
                            title: prev.title,
                            child: Some(prev.child),
                            telemetry: prev.telemetry,
                            ready_event: None,
                            ready_signaled: true,
                            announce_ready: false,
                        },
                    );
                }
            }
        }
        self.poll_retiring();
        changed
    }

    /// Starts again the wallpapers that crashed, after a wait.
    pub fn restart_crashed(&mut self, settings: &AppSettings) {
        if self.paused {
            return;
        }
        let now = Instant::now();
        let due: Vec<String> = self
            .crashes
            .iter_mut()
            .filter_map(|(key, log)| log.take_due(now).then(|| key.clone()))
            .collect();
        for key in due {
            let Some(slot) = self.workers.get(&key).filter(|slot| slot.child.is_none()) else {
                continue;
            };
            let (path, title) = (slot.wallpaper_path.clone(), slot.title.clone());
            tracing::warn!(monitor = %key, wallpaper = %path.display(), "restarting after a crash");
            if let Err(err) = self.apply_on_monitor(&key, path, Some(title), settings) {
                tracing::error!(monitor = %key, %err, "failed to restart the wallpaper");
                self.last_error = Some(err);
            } else if let Some(slot) = self.workers.get_mut(&key) {
                slot.announce_ready = false;
            }
        }
    }

    fn poll_retiring(&mut self) {
        if self.retiring.is_empty() {
            return;
        }
        let mut idx = 0;
        while idx < self.retiring.len() {
            let r = &mut self.retiring[idx];
            let slot = self.workers.get(&r.monitor_key);
            let replacement_gone = slot.is_none_or(|s| s.child.is_none());
            let ready = slot.is_some_and(|s| {
                s.ready_signaled || s.ready_event.as_ref().is_some_and(ReadyEvent::is_signaled)
            });
            let timed_out = r.started_at.elapsed() >= RETIRING_WORKER_MAX_WAIT;
            let already_exited = matches!(r.child.try_wait(), Ok(Some(_)) | Err(_));
            if already_exited || ready || replacement_gone || timed_out {
                let mut retired = self.retiring.swap_remove(idx);
                if !already_exited {
                    let _ = retired.child.kill();
                    let _ = retired.child.wait();
                }
            } else {
                idx += 1;
            }
        }
    }

    /// Queries total live Working Set memory across all running workers in MiB.
    #[must_use]
    pub fn worker_memory_mb(&self) -> Option<f32> {
        let mut total_bytes: usize = 0;
        let mut any = false;
        for slot in self.workers.values() {
            let Some(child) = slot.child.as_ref() else {
                continue;
            };
            if let Some(bytes) = process_memory_bytes(child) {
                total_bytes = total_bytes.saturating_add(bytes);
                any = true;
            }
        }
        any.then(|| (total_bytes as f32) / (1024.0 * 1024.0))
    }

    /// Builds a serializable snapshot of the supervisor state for the UI.
    #[must_use]
    pub fn status(&self, settings: &AppSettings) -> SupervisorStatus {
        let running_count = self.workers.values().filter(|s| s.child.is_some()).count();
        let state = if self.paused && !self.workers.is_empty() {
            "paused"
        } else if running_count > 0 {
            "running"
        } else if self.last_error.is_some() {
            "error"
        } else {
            "stopped"
        };

        let first = self
            .workers
            .get("default")
            .or_else(|| self.workers.values().next());
        let active_title = if self.workers.len() > 1 {
            let count = self.workers.len().to_string();
            Some(tr_fmt(
                &settings.language,
                "status.displaysActive",
                "{count} displays active",
                &[("count", count.as_str())],
            ))
        } else {
            first.map(|s| s.title.clone())
        };

        let (stream_telemetry, active_bytes) = self.aggregate_stream_telemetry();
        let music_active = self
            .workers
            .values()
            .any(|s| s.child.is_some() && frame_scene::is_music_wallpaper_dir(&s.wallpaper_path));

        SupervisorStatus {
            state: state.to_string(),
            active_path: first.map(|s| s.wallpaper_path.to_string_lossy().into_owned()),
            active_title,
            worker_count: running_count,
            pid: first.and_then(|s| s.child.as_ref().map(Child::id)),
            memory_mb: self.worker_memory_mb(),
            music_active,
            stream_telemetry,
            session_network_bytes: self.completed_network_bytes.saturating_add(active_bytes),
            paused: self.paused,
            muted: settings.muted,
            last_error: self.last_error.clone(),
        }
    }

    fn aggregate_stream_telemetry(&self) -> (Option<StreamTelemetry>, u64) {
        let mut active_bytes: u64 = 0;
        let mut primary: Option<StreamTelemetry> = None;
        for (key, slot) in &self.workers {
            let Ok(guard) = slot.telemetry.lock() else {
                continue;
            };
            let Some(ref tel) = *guard else {
                continue;
            };
            active_bytes = active_bytes.saturating_add(tel.session_bytes);
            if key == "default" || primary.is_none() {
                primary = Some(tel.clone());
            } else if let Some(ref mut acc) = primary {
                acc.speed_bps = acc.speed_bps.saturating_add(tel.speed_bps);
                acc.peak_speed_bps = acc.peak_speed_bps.max(tel.peak_speed_bps);
                acc.session_bytes = acc.session_bytes.saturating_add(tel.session_bytes);
            }
        }
        (primary, active_bytes)
    }

    fn spawn_worker_process(
        &mut self,
        monitor_key: &str,
        wallpaper_path: &Path,
        settings: &AppSettings,
        ready_event_name: Option<&str>,
    ) -> Result<(Child, SharedTelemetry), String> {
        if !self.worker_exe.is_file() {
            let msg = format!(
                "Wallpaper worker `{}` not found. Build workspace with `cargo build --release -p frame-tools -p frame-ui`.",
                self.worker_exe.display()
            );
            self.last_error = Some(msg.clone());
            return Err(msg);
        }

        let (effective_volume, effective_muted) = settings.effective_audio_for_path(wallpaper_path);
        let mut cmd = Command::new(&self.worker_exe);
        cmd.arg("run-wallpaper")
            .arg(wallpaper_path)
            .arg("--no-tray")
            .arg("--fps")
            .arg(settings.target_fps.to_string())
            .arg("--volume")
            .arg(effective_volume.to_string());
        if monitor_key != "default" {
            cmd.arg("--monitor").arg(monitor_key);
        } else if settings.display_mode.eq_ignore_ascii_case("span")
            && crate::process::can_span_monitors()
        {
            cmd.arg("--span");
        }
        if let Some(ev_name) = ready_event_name {
            cmd.arg("--ready-event").arg(ev_name);
        }
        if effective_muted {
            cmd.arg("--mute");
        } else {
            cmd.arg("--unmute");
        }
        if settings.high_perf_gpu {
            cmd.arg("--high-perf");
        }
        if let Some(we_assets) = &settings.we_assets_override {
            cmd.arg("--we-assets").arg(we_assets);
        }
        if frame_scene::is_music_wallpaper_dir(wallpaper_path) {
            cmd.arg("--source")
                .arg(&settings.music.source_filter)
                .arg(if settings.music.visualizer_enabled {
                    "--visualizer"
                } else {
                    "--no-visualizer"
                })
                .arg("--viz-style")
                .arg(&settings.music.visualizer_style)
                .arg("--backdrop")
                .arg(&settings.music.backdrop_style);
            if !settings.music.show_album_art {
                cmd.arg("--no-art");
            }
            if !settings.music.show_track_info {
                cmd.arg("--no-info");
            }
            if !settings.music.show_progress {
                cmd.arg("--no-progress");
            }
            if settings.music.exclude_browsers {
                cmd.arg("--exclude-browsers");
            }
            if !settings.music.show_controls {
                cmd.arg("--no-controls");
            }
        }
        let stderr_stdio = open_worker_stderr_log()
            .map(Stdio::from)
            .unwrap_or_else(Stdio::null);
        // Spawn at normal CPU priority so initial `.tex` decoding and DX12 shader setup finish
        // as fast as possible; the worker drops itself to `BELOW_NORMAL_PRIORITY_CLASS` once
        // frame 1 has presented. Stream workers emit `frame-net:{json}` telemetry on stdout.
        let is_stream = frame_scene::is_stream_wallpaper_dir(wallpaper_path)
            || wallpaper_path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case(frame_scene::STREAM_MANIFEST_FILE));
        cmd.stdin(Stdio::null())
            .stdout(if is_stream {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stderr(stderr_stdio)
            .in_background();

        let mut child = cmd.spawn().map_err(|e| {
            let msg = format!("Failed to launch wallpaper worker: {e}");
            self.last_error = Some(msg.clone());
            msg
        })?;
        let telemetry: SharedTelemetry = Arc::new(Mutex::new(None));
        if is_stream && let Some(stdout) = child.stdout.take() {
            let sink = Arc::clone(&telemetry);
            thread::spawn(move || {
                let reader = BufReader::new(stdout);
                for line in reader.lines().map_while(Result::ok) {
                    if let Some(tel) = StreamTelemetry::parse_line(&line)
                        && let Ok(mut guard) = sink.lock()
                    {
                        *guard = Some(tel);
                    }
                }
            });
        }
        if let Some(job) = &self.job {
            job.assign(&child);
        }
        Ok((child, telemetry))
    }

    /// Kills retiring workers that overlap `monitor_key` (`"default"` overlaps every display).
    fn terminate_retiring_children(&mut self, monitor_key: &str) {
        for mut r in self.retiring.extract_if(.., |r| {
            monitor_key == "default" || r.monitor_key == "default" || r.monitor_key == monitor_key
        }) {
            let _ = r.child.kill();
            let _ = r.child.wait();
        }
    }

    fn terminate_all_children(&mut self) {
        self.terminate_retiring_children("default");
        let mut flushed: u64 = 0;
        for slot in self.workers.values_mut() {
            flushed = flushed.saturating_add(take_slot_bytes(&slot.telemetry));
            terminate_slot(slot);
        }
        self.completed_network_bytes = self.completed_network_bytes.saturating_add(flushed);
    }
}

fn take_slot_bytes(telemetry: &SharedTelemetry) -> u64 {
    telemetry
        .lock()
        .ok()
        .and_then(|mut g| g.take().map(|t| t.session_bytes))
        .unwrap_or(0)
}

fn primary_monitor_key() -> Option<String> {
    frame_desktop_host::enumerate_monitors()
        .ok()?
        .into_iter()
        .find(|m| m.is_primary)
        .map(|m| m.device_name)
}

fn is_primary_monitor_key(monitor_key: &str) -> bool {
    primary_monitor_key().is_some_and(|pk| pk.eq_ignore_ascii_case(monitor_key))
}

fn worker_stderr_log_path() -> PathBuf {
    crate::logs_dir().join("worker-last.log")
}

fn open_worker_stderr_log() -> Option<std::fs::File> {
    let dir = crate::logs_dir();
    let _ = std::fs::create_dir_all(&dir);
    std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(worker_stderr_log_path())
        .ok()
}

fn read_last_worker_error_line() -> Option<String> {
    let text = std::fs::read_to_string(worker_stderr_log_path()).ok()?;
    text.lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(|line| {
            let trimmed = line.strip_prefix("Error:").unwrap_or(line).trim();
            shorten_error_line(trimmed)
        })
}

/// Cuts an error line longer than 160 bytes to at most 157, never inside a character.
fn shorten_error_line(line: &str) -> String {
    if line.len() <= 160 {
        return line.to_string();
    }
    let end = (0..=157).rfind(|&i| line.is_char_boundary(i)).unwrap_or(0);
    format!("{}…", &line[..end])
}

fn terminate_slot(slot: &mut WorkerSlot) {
    slot.ready_event = None;
    if let Some(mut child) = slot.child.take() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Returns `true` when `path` resolves to a `libmpv` video or stream wallpaper (excluding static
/// images and GIFs handled by the built-in media view). Used to avoid overlapping two concurrent
/// `libmpv` `d3d11-flip` swapchains on the same monitor HWND (#91).
fn is_mpv_video_wallpaper(path: &Path) -> bool {
    fn is_video_ext(p: &Path) -> bool {
        p.extension().and_then(|e| e.to_str()).is_some_and(|e| {
            matches!(
                e.to_ascii_lowercase().as_str(),
                "mp4" | "mkv" | "webm" | "mov" | "avi" | "m4v" | "wmv"
            )
        })
    }

    if frame_scene::is_stream_wallpaper_dir(path)
        || path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case(frame_scene::STREAM_MANIFEST_FILE))
    {
        return true;
    }
    if path.is_file() {
        return is_video_ext(path);
    }
    if path.is_dir() {
        if let Some(proj) = frame_scene::WallpaperProject::load_or_infer_from_dir(path) {
            if proj.wallpaper_type() == frame_scene::WallpaperType::Video {
                return proj
                    .resolve_entry_path(path)
                    .map(|p| is_video_ext(&p))
                    .unwrap_or(true);
            }
            return false;
        }
        return std::fs::read_dir(path)
            .ok()
            .is_some_and(|rd| rd.flatten().any(|e| is_video_ext(&e.path())));
    }
    is_video_ext(path)
}

impl Default for WallpaperSupervisor {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for WallpaperSupervisor {
    fn drop(&mut self) {
        self.terminate_all_children();
    }
}

/// Resolves `frame-tools.exe` beside the current executable (with workspace target fallbacks).
#[must_use]
pub fn resolve_worker_executable() -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let nested = dir.join("bin").join(WORKER_EXE_NAME);
        if nested.is_file() {
            return nested;
        }
        let sibling = dir.join(WORKER_EXE_NAME);
        if sibling.is_file() {
            return sibling;
        }
        // Handle `target/<profile>/deps/` and `target/<profile>/build/<crate>/<hash>/out/` test binaries.
        for ancestor in dir.ancestors().skip(1).take(5) {
            let candidate = ancestor.join(WORKER_EXE_NAME);
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    #[cfg(debug_assertions)]
    {
        let debug = Path::new("target/debug").join(WORKER_EXE_NAME);
        if debug.is_file() {
            return debug;
        }
    }
    let release = Path::new("target/release").join(WORKER_EXE_NAME);
    if release.is_file() {
        return release;
    }
    Path::new("target/debug").join(WORKER_EXE_NAME)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_error_lines_are_cut_at_a_character_boundary() {
        assert_eq!(shorten_error_line("short"), "short");
        let ascii = "a".repeat(200);
        assert_eq!(shorten_error_line(&ascii), format!("{}…", &ascii[..157]));
        // Byte 157 falls inside the two-byte letter.
        let cyrillic = "ы".repeat(100);
        assert_eq!(
            shorten_error_line(&cyrillic),
            format!("{}…", "ы".repeat(78))
        );
    }

    #[test]
    fn a_wallpaper_that_keeps_crashing_is_left_stopped() {
        let start = Instant::now();
        let mut log = CrashLog::default();
        assert!(log.note(start));
        assert!(!log.take_due(start + Duration::from_secs(1)));
        assert!(log.take_due(start + Duration::from_secs(2)));
        assert!(!log.take_due(start + Duration::from_secs(3)));
        assert!(log.note(start + Duration::from_secs(4)));
        assert!(log.note(start + Duration::from_secs(20)));
        assert!(!log.note(start + Duration::from_secs(60)));
        // Long after, it gets another chance.
        assert!(log.note(start + CRASH_MEMORY * 2));
    }

    #[test]
    fn supervisor_initializes_job_object_and_reports_stopped_status() {
        let sup = WallpaperSupervisor::new();
        let settings = AppSettings::default();
        let st = sup.status(&settings);
        assert_eq!(st.state, "stopped");
        assert_eq!(st.worker_count, 0);
        assert!(st.pid.is_none());
        assert!(!st.paused);
    }

    fn idle_child() -> Child {
        let mut command = if cfg!(windows) {
            let mut ping = Command::new("ping");
            ping.args(["-n", "60", "127.0.0.1"]);
            ping
        } else {
            let mut sleep = Command::new("sleep");
            sleep.arg("60");
            sleep
        };
        command
            .stdout(Stdio::null())
            .in_background()
            .spawn()
            .expect("spawn idle child")
    }

    /// Supervisor with a replacement running and an old worker retiring on each of `keys`.
    fn supervisor_mid_handoff(keys: &[&str]) -> WallpaperSupervisor {
        let mut sup = WallpaperSupervisor::new();
        for key in keys {
            let name = format!("test-{}-{key}-{:p}", std::process::id(), &sup);
            sup.workers.insert(
                key.to_string(),
                WorkerSlot {
                    monitor_key: key.to_string(),
                    wallpaper_path: PathBuf::new(),
                    title: format!("New {key}"),
                    child: Some(idle_child()),
                    telemetry: Arc::new(Mutex::new(None)),
                    ready_event: ReadyEvent::create(&name),
                    ready_signaled: false,
                    announce_ready: true,
                },
            );
            sup.retiring.push(RetiringWorker {
                child: idle_child(),
                monitor_key: key.to_string(),
                wallpaper_path: PathBuf::from(format!("old-{key}")),
                title: format!("Old {key}"),
                telemetry: Arc::new(Mutex::new(None)),
                started_at: Instant::now(),
            });
        }
        sup
    }

    fn retiring_keys(sup: &WallpaperSupervisor) -> Vec<&str> {
        sup.retiring
            .iter()
            .map(|r| r.monitor_key.as_str())
            .collect()
    }

    #[test]
    fn ready_signal_retires_only_its_own_display_and_reports_ready_title() {
        let mut sup = supervisor_mid_handoff(&["D1", "D2"]);
        assert!(!sup.poll());
        assert_eq!(retiring_keys(&sup), ["D1", "D2"]);
        assert!(sup.take_ready_titles().is_empty());

        let event = sup.workers["D1"].ready_event.as_ref().expect("event");
        frame_desktop_host::signal_named_event(event.name());
        assert!(sup.poll());
        assert_eq!(retiring_keys(&sup), ["D2"]);
        assert_eq!(sup.take_ready_titles(), ["New D1"]);
    }

    #[test]
    fn stale_retiring_cleanup_is_scoped_to_the_display() {
        let mut sup = supervisor_mid_handoff(&["D1", "D2"]);
        sup.terminate_retiring_children("D2");
        assert_eq!(retiring_keys(&sup), ["D1"]);
        sup.terminate_retiring_children("default");
        assert!(sup.retiring.is_empty());
    }

    #[test]
    fn retiring_worker_stays_alive_past_12s_while_replacement_is_still_loading() {
        let mut sup = supervisor_mid_handoff(&["D1"]);
        sup.retiring[0].started_at = Instant::now() - Duration::from_secs(20);
        sup.poll_retiring();
        assert_eq!(
            retiring_keys(&sup),
            ["D1"],
            "retiring worker must not be killed at 20s while replacement is still alive"
        );
    }

    #[test]
    fn mpv_video_detection_identifies_video_files_and_excludes_images() {
        assert!(is_mpv_video_wallpaper(Path::new("clip.mp4")));
        assert!(is_mpv_video_wallpaper(Path::new("loop.WEBM")));
        assert!(is_mpv_video_wallpaper(Path::new("movie.mkv")));
        assert!(!is_mpv_video_wallpaper(Path::new("photo.png")));
        assert!(!is_mpv_video_wallpaper(Path::new("anim.gif")));
        assert!(!is_mpv_video_wallpaper(Path::new("scene.pkg")));
    }
}
