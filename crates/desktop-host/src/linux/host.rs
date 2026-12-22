//! Wayland desktop host: one Wayland wallpaper window per monitor plus event reconciliation.
//!
//! [`WaylandHost::new`] checks that the shell backend (the GNOME extension) is present **before**
//! any Wayland window exists, because an unadopted wallpaper toplevel would show up as an
//! ordinary application window. It then creates one [`WallpaperWindow`] per output and waits for
//! each first configure. [`WaylandHost::poll_events`] dispatches Wayland events, diffs the
//! outputs against the host's own output-derived monitor cache (never against `window.monitor()`),
//! maps the extension's cursor reports to snapshots, and reports `quit_requested` when a toplevel
//! was closed or the connection died. [`WaylandHost::wait_for_events`] waits in short sleeps with
//! non-blocking reads, never blocking on the shared socket, so it cannot starve the Vulkan
//! presenter that reads the same `wl_display`.
//! Pause states come from `windows.rs` and `power.rs`, clicks from `pointer.rs`.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::os::fd::BorrowedFd;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use wayland_client::{Connection, EventQueue};

use super::backend::{BackendKind, ShellBackend, create_backend, select_backend};
use super::gnome::{StageMonitor, apply_primary, cursor_snapshot_from_signal, stage_monitors};
use super::kwin::KwinWindows;
use super::monitor::monitors_from_state;
use super::power::PowerMonitor;
use super::wallpaper::WallpaperWindow;
use super::wayland::{self, WaylandState};
use super::windows::{WindowReport, pause_signals};
use super::{DesktopEmbedTarget, DesktopHierarchySnapshot, EmbeddingMode, NativeWindowHandle};
use crate::{
    CursorSnapshot, DesktopHostConfig, DesktopHostError, HostFrameEvents, MonitorInfo,
    MonitorTopologyDiff, PauseReason, Result, evaluate_app_rule_mute, evaluate_pause_states,
};

/// How long startup (and window re-creation) waits for the first Wayland configure of each window.
const CONFIGURE_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest sleep between non-blocking socket checks in [`WaylandHost::wait_for_events`].
const EVENT_WAIT_SLICE: Duration = Duration::from_millis(8);

/// Multi-monitor Wayland desktop host owning one wallpaper window per monitor.
pub struct WaylandHost {
    config: DesktopHostConfig,
    target: DesktopEmbedTarget,
    windows: Vec<WallpaperWindow>,
    /// Windows of removed monitors, kept alive until the next [`Self::poll_events`] so the
    /// caller can drop its renderer surfaces first.
    retired: Vec<WallpaperWindow>,
    /// Monitors as last derived from the live outputs (the topology-diff baseline).
    monitors_cache: Vec<MonitorInfo>,
    /// Layer surfaces closed by the compositor are retired until their output disappears.
    closed_outputs: HashSet<isize>,
    /// The extension's monitor order paired with `monitors_cache`, for cursor reports.
    stage: Vec<Option<StageMonitor>>,
    last_cursor: Option<CursorSnapshot>,
    last_cursor_report: Option<(i32, i32, i32)>,
    pause_states: Arc<HashMap<String, PauseReason>>,
    app_rule_mute: bool,
    power: PowerMonitor,
    /// Window list of KWin, which has no protocol for it.
    kwin: Option<KwinWindows>,
    /// Whether the windows receive the pointer.
    accepts_input: Cell<bool>,
    connection_dead: bool,
    backend: Box<dyn ShellBackend>,
    // The Wayland objects come last so they are dropped after the windows.
    queue: EventQueue<WaylandState>,
    state: WaylandState,
    conn: Connection,
}

impl WaylandHost {
    /// Connects to the compositor, selects and verifies the shell backend, and creates one
    /// wallpaper window per monitor (or only `config.target_monitor`).
    ///
    /// `start_hidden` is accepted: Linux windows are not mapped until the renderer presents.
    /// `span_all_monitors` is not supported yet.
    ///
    /// # Errors
    ///
    /// `Unsupported("span mode")`, `Unsupported("this Wayland compositor")`, `GnomeExtensionMissing`
    /// (before any window is created), `Wayland(..)` for connection problems and
    /// `NoMonitorsFound` when no (matching) output exists.
    pub fn new(config: DesktopHostConfig) -> Result<Self> {
        Self::new_with(config, default_backend)
    }

    /// Like [`Self::new`] with an injectable backend check, which runs before the Wayland
    /// connection is opened and therefore before any window exists.
    pub(crate) fn new_with(
        config: DesktopHostConfig,
        presence: impl FnOnce() -> Result<Box<dyn ShellBackend>>,
    ) -> Result<Self> {
        if config.span_all_monitors {
            return Err(DesktopHostError::Unsupported("span mode"));
        }
        let backend = presence()?;
        let (conn, mut queue, mut state) = wayland::connect()?;

        let layout = layout_or_empty(backend.as_ref());
        let mut monitors = monitors_from_state(&state);
        apply_primary(&mut monitors, &layout);
        let monitors = filter_target(monitors, config.target_monitor.as_deref());
        if monitors.is_empty() {
            return Err(DesktopHostError::NoMonitorsFound);
        }

        let qh = queue.handle();
        let mut windows = Vec::with_capacity(monitors.len());
        for monitor in &monitors {
            windows.push(WallpaperWindow::create_wayland(
                &mut state,
                &qh,
                &conn,
                monitor.clone(),
                backend.kind(),
            )?);
        }
        wait_configured(&conn, &mut queue, &mut state, &windows, false)?;
        for window in &mut windows {
            window.sync();
        }

        let kind = backend.kind();
        let target = DesktopEmbedTarget {
            mode: embedding_mode(kind),
            parent_hwnd: NativeWindowHandle(std::ptr::null_mut()),
            insert_after_hwnd: None,
            snapshot: DesktopHierarchySnapshot::new(describe(kind)),
        };
        let kwin = needs_kwin_script(kind, &state)
            .then(KwinWindows::start)
            .and_then(|started| {
                started
                    .inspect_err(|err| {
                        tracing::warn!(error = %err, "wallpapers will not pause behind windows");
                    })
                    .ok()
            });
        let mut host = Self {
            config,
            target,
            windows,
            retired: Vec::new(),
            stage: stage_monitors(&layout, &monitors),
            pause_states: Arc::new(active_pause_states(&monitors)),
            monitors_cache: monitors,
            closed_outputs: HashSet::new(),
            last_cursor: None,
            last_cursor_report: None,
            app_rule_mute: false,
            power: PowerMonitor::start(),
            kwin,
            accepts_input: Cell::new(false),
            connection_dead: false,
            backend,
            queue,
            state,
            conn,
        };
        if host.config.enable_raw_mouse_input {
            host.accept_input();
        }
        host.sample_pause();
        Ok(host)
    }

    /// Returns the slice of active per-monitor wallpaper windows.
    #[must_use]
    pub fn windows(&self) -> &[WallpaperWindow] {
        &self.windows
    }

    /// No-op on Linux: windows are not mapped until the renderer presents their first frame.
    pub fn reveal_windows(&self) {}

    /// Returns the active embedding target metadata.
    #[must_use]
    pub const fn embed_target(&self) -> &DesktopEmbedTarget {
        &self.target
    }

    /// Returns the per-monitor pause states.
    #[must_use]
    pub fn pause_states(&self) -> &HashMap<String, PauseReason> {
        &self.pause_states
    }

    /// Returns the last cursor snapshot, if any.
    #[must_use]
    pub const fn last_cursor(&self) -> Option<&CursorSnapshot> {
        self.last_cursor.as_ref()
    }

    /// Refreshes the cursor from the extension's latest report and returns the snapshot.
    pub fn sample_cursor_now(&mut self) -> Option<&CursorSnapshot> {
        self.refresh_cursor();
        self.last_cursor.as_ref()
    }

    /// Lets the wallpaper windows receive the pointer while nothing covers them.
    pub fn enable_raw_mouse_input_now(&self) -> Result<()> {
        self.accept_input();
        Ok(())
    }

    /// Returns the primary-button `(presses, releases)` on the wallpaper since the last call.
    #[must_use]
    pub fn take_raw_left_button_events(&self) -> (u32, u32) {
        self.state.pointer.take_buttons()
    }

    fn accept_input(&self) {
        self.accepts_input.set(true);
        for window in self.windows.iter().filter_map(WallpaperWindow::as_wayland) {
            window.accept_input();
        }
    }

    /// Lists the windows from whichever source this compositor has, or none.
    fn covering_windows(&self) -> Vec<WindowReport> {
        if self.state.has_toplevels() {
            self.state.toplevels.report(self.state.output_state())
        } else if let Some(kwin) = &self.kwin {
            kwin.report()
        } else {
            self.backend.windows().unwrap_or_default()
        }
    }

    fn sample_pause(&mut self) {
        let policy = &self.config.pause_policy;
        let mut signals = pause_signals(&self.covering_windows(), &self.monitors_cache);
        signals.session_locked = self.power.locked();
        signals.on_battery_power = self.power.on_battery();
        signals.battery_saver_active = self.power.battery_saver();
        self.app_rule_mute = evaluate_app_rule_mute(&signals, policy);
        let states: HashMap<String, PauseReason> =
            evaluate_pause_states(&self.monitors_cache, &signals, policy)
                .into_iter()
                .collect();
        if states != *self.pause_states {
            tracing::debug!(?states, "pause states changed");
            self.pause_states = Arc::new(states);
        }
    }

    /// Waits up to `timeout_ms` for Wayland events, returning early once events are queued.
    ///
    /// Returns immediately when events are already queued. Arrived data is read into the queue
    /// and dispatched by the next [`Self::poll_events`].
    ///
    /// The wait never blocks on the shared socket. The Vulkan WSI (Mesa) reads the same
    /// `wl_display` from its own threads to receive presentation feedback and buffer releases, and
    /// a host thread that polls the socket and then takes a read guard contends with them: the
    /// swapchain's acquire then times out about once per second and the frame rate collapses.
    /// So the wait sleeps in short slices and, after each one, only does a non-blocking read.
    pub fn wait_for_events(&self, timeout_ms: u32) {
        if let Err(err) = self.conn.flush() {
            tracing::warn!(error = %err, "flushing the Wayland connection failed");
        }
        let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
        loop {
            // Errors resurface in the next dispatch, which reports them as `quit_requested`.
            let _ = wait_and_read(&self.conn, &self.queue, Some(Duration::ZERO));
            // `prepare_read` fails exactly when events are already queued for the host.
            if self.queue.prepare_read().is_none() {
                return;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return;
            }
            std::thread::sleep(remaining.min(EVENT_WAIT_SLICE));
        }
    }

    /// Dispatches pending Wayland events, reconciles monitors, and reads the cursor.
    ///
    /// **Removed-window contract:** a window whose monitor appears in `topology_diff.removed`
    /// stays alive (it only leaves [`Self::windows`]) until the *next* `poll_events` call, so the
    /// caller can drop its `wgpu::Surface` for that window before the Wayland surface is
    /// destroyed.
    ///
    /// Every window is [`WallpaperWindow::sync`]ed after dispatch, so `win.monitor()` always
    /// reflects the configured physical size. A window whose configured physical size changed
    /// (a new compositor configure or preferred scale, not necessarily an output change) is
    /// reported in `topology_diff.updated` with its synced [`MonitorInfo`], so renderers can
    /// resize; the host's output-derived monitor cache is not affected. Pause states are
    /// evaluated again when `check_pause_now` is set or the monitors changed.
    ///
    /// # Errors
    ///
    /// Window creation for a newly connected output can fail; a dead connection is reported as
    /// `quit_requested` instead.
    pub fn poll_events(&mut self, check_pause_now: bool) -> Result<HostFrameEvents> {
        // Windows retired by the previous poll: the caller has had a full frame to drop them.
        self.retired.clear();
        if !self.connection_dead
            && let Err(err) = pump(
                &self.conn,
                &mut self.queue,
                &mut self.state,
                Some(Duration::ZERO),
            )
        {
            tracing::warn!(error = %err, "the Wayland connection failed; requesting quit");
            self.connection_dead = true;
        }
        let sizes_before: Vec<(String, (u32, u32))> = self
            .windows
            .iter()
            .map(|w| (w.monitor().device_name.clone(), monitor_size(w.monitor())))
            .collect();
        for window in &mut self.windows {
            window.sync();
        }
        let resized = resized_monitors(
            &sizes_before,
            self.windows.iter().map(WallpaperWindow::monitor),
        );

        let mut out = HostFrameEvents::default();
        let outputs_changed = self.state.take_outputs_dirty();
        let layout_changed = self.backend.take_layout_changed();
        let layer_closed = self.backend.kind() == BackendKind::WlrLayerShell
            && self.windows.iter().any(WallpaperWindow::close_requested);
        if !self.connection_dead && (outputs_changed || layout_changed || layer_closed) {
            out.topology_diff = self.reconcile(layout_changed)?;
        }
        // Waiting for a new layer surface can dispatch close events for other
        // outputs. Retire those windows before exposing them to the renderer.
        if self.backend.kind() == BackendKind::WlrLayerShell && !self.connection_dead {
            self.retire_closed_layers(&mut out.topology_diff);
        }
        merge_resized(&mut out.topology_diff, resized);
        if check_pause_now || !out.topology_diff.is_empty() {
            self.sample_pause();
        }
        out.cursor = self.refresh_cursor();
        out.pause_states = Arc::clone(&self.pause_states);
        out.app_rule_mute = self.app_rule_mute;
        out.quit_requested = quit_requested(
            self.windows.iter().map(WallpaperWindow::close_requested),
            self.connection_dead,
        );
        Ok(out)
    }

    /// Re-reads outputs and the extension layout, creates windows for added monitors, drops
    /// windows of removed ones, and refreshes updated ones in place.
    fn reconcile(&mut self, layout_changed: bool) -> Result<MonitorTopologyDiff> {
        let layout = layout_or_empty(self.backend.as_ref());
        let mut current = monitors_from_state(&self.state);
        apply_primary(&mut current, &layout);
        if self.backend.kind() == BackendKind::WlrLayerShell {
            // A close can precede registry removal. Retire just that output, and do
            // not recreate a surface the compositor closed while its global is live.
            exclude_closed_outputs(
                &mut self.closed_outputs,
                self.windows
                    .iter()
                    .filter(|w| w.close_requested())
                    .map(|w| w.monitor().handle),
                &mut current,
            );
            // A layer role is bound to a wl_output, not just a connector name.
            // Give renderers one poll to drop resources before replacing its surface.
            if defer_replaced_outputs(&self.monitors_cache, &mut current) {
                self.state.defer_outputs();
            }
        }
        let (current, diff) = topology_diff(
            &self.monitors_cache,
            current,
            self.config.target_monitor.as_deref(),
        );

        if !diff.is_empty() {
            tracing::info!(
                added = diff.added.len(),
                updated = diff.updated.len(),
                removed = diff.removed.len(),
                "reconciling monitor topology change"
            );
            let windows = std::mem::take(&mut self.windows);
            let (kept, retired) =
                split_removed(windows, &diff.removed, |w| w.monitor().device_name.as_str());
            self.windows = kept;
            self.retired.extend(retired);
            for updated in &diff.updated {
                if let Some(window) = self
                    .windows
                    .iter_mut()
                    .find(|w| w.monitor().device_name == updated.device_name)
                {
                    window.update_monitor(updated.clone());
                }
            }
            let first_new = self.windows.len();
            let qh = self.queue.handle();
            for added in &diff.added {
                self.windows.push(WallpaperWindow::create_wayland(
                    &mut self.state,
                    &qh,
                    &self.conn,
                    added.clone(),
                    self.backend.kind(),
                )?);
            }
            wait_configured(
                &self.conn,
                &mut self.queue,
                &mut self.state,
                &self.windows[first_new..],
                self.backend.kind() == BackendKind::WlrLayerShell,
            )?;
            for window in &mut self.windows {
                window.sync();
            }
            if self.accepts_input.get() {
                self.accept_input();
            }
            self.pause_states = Arc::new(active_pause_states(&current));
        }
        if !diff.is_empty() || layout_changed {
            self.stage = stage_monitors(&layout, &current);
            self.last_cursor_report = None;
        }
        self.monitors_cache = current;
        Ok(diff)
    }

    /// Retires any layers closed while waiting for new surfaces to configure.
    fn retire_closed_layers(&mut self, diff: &mut MonitorTopologyDiff) {
        let closed: Vec<_> = self
            .windows
            .iter()
            .filter(|w| w.close_requested())
            .map(|w| (w.monitor().device_name.clone(), w.monitor().handle))
            .collect();
        if closed.is_empty() {
            return;
        }
        let names: Vec<_> = closed.iter().map(|(name, _)| name.clone()).collect();
        self.closed_outputs
            .extend(closed.iter().map(|(_, handle)| *handle));
        let (kept, retired) = split_removed(std::mem::take(&mut self.windows), &names, |w| {
            w.monitor().device_name.as_str()
        });
        self.windows = kept;
        self.retired.extend(retired);
        self.monitors_cache
            .retain(|monitor| !names.contains(&monitor.device_name));
        self.pause_states = Arc::new(active_pause_states(&self.monitors_cache));
        for name in names {
            let newly_added = diff.added.iter().any(|monitor| monitor.device_name == name);
            diff.added.retain(|monitor| monitor.device_name != name);
            diff.updated.retain(|monitor| monitor.device_name != name);
            if !newly_added && !diff.removed.contains(&name) {
                diff.removed.push(name);
            }
        }
        self.state.defer_outputs();
    }

    /// Projects the backend's latest cursor report; returns the snapshot only when it changed.
    fn refresh_cursor(&mut self) -> Option<CursorSnapshot> {
        let Some(report) = self.backend.latest_cursor() else {
            return self.refresh_cursor_from_surface();
        };
        if self.last_cursor_report == Some(report) {
            return None;
        }
        self.last_cursor_report = Some(report);
        let snapshot = cursor_snapshot_from_signal(report.0, report.1, report.2, &self.stage)?;
        self.last_cursor = Some(snapshot.clone());
        Some(snapshot)
    }

    /// Reads the pointer from the wallpaper surface under it. Over other windows the last position
    /// stays, marked as not over the desktop.
    fn refresh_cursor_from_surface(&mut self) -> Option<CursorSnapshot> {
        let snapshot = match self.state.pointer.over() {
            Some((surface, x, y)) => {
                let window = self
                    .windows
                    .iter()
                    .filter_map(WallpaperWindow::as_wayland)
                    .find(|window| window.owns_surface(surface))?;
                surface_cursor(window.monitor(), window.logical_size(), (*x, *y))
            }
            None => CursorSnapshot {
                over_desktop: false,
                ..self.last_cursor.clone()?
            },
        };
        if self.last_cursor.as_ref() == Some(&snapshot) {
            return None;
        }
        self.last_cursor = Some(snapshot.clone());
        Some(snapshot)
    }
}

impl Drop for WaylandHost {
    /// Destroys the windows (live and retired) first, then flushes so the compositor sees the
    /// teardown.
    fn drop(&mut self) {
        self.windows.clear();
        self.retired.clear();
        let _ = self.conn.flush();
    }
}

/// KWin announces its windows to scripts only.
fn needs_kwin_script(kind: BackendKind, state: &WaylandState) -> bool {
    kind == BackendKind::WlrLayerShell
        && !state.has_toplevels()
        && super::layer_shell::desktop_is_kde()
}

/// Converts a logical position on the wallpaper of `monitor` into a [`CursorSnapshot`].
fn surface_cursor(monitor: &MonitorInfo, logical: (u32, u32), at: (f64, f64)) -> CursorSnapshot {
    let axis = |at: f64, extent: u32| (at / f64::from(extent.max(1))).clamp(0.0, 1.0) as f32;
    let normalized = (axis(at.0, logical.0), axis(at.1, logical.1));
    let local = |norm: f32, physical: u32| {
        (norm * physical as f32)
            .round()
            .min(physical.saturating_sub(1) as f32) as i32
    };
    let local_px = (
        local(normalized.0, monitor.bounds.width()),
        local(normalized.1, monitor.bounds.height()),
    );
    CursorSnapshot {
        monitor_device: monitor.device_name.clone(),
        screen_xy: (
            monitor.bounds.left + local_px.0,
            monitor.bounds.top + local_px.1,
        ),
        local_px,
        normalized_xy: normalized,
        over_desktop: true,
    }
}

/// Selects and connects the backend for the running desktop.
fn default_backend() -> Result<Box<dyn ShellBackend>> {
    let (_conn, _queue, state) = wayland::connect()?;
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").ok();
    let kind = select_backend(state.has_layer_shell(), desktop.as_deref())?;
    create_backend(kind)
}

/// Maps the selected backend to the public embedding strategy.
fn embedding_mode(kind: BackendKind) -> EmbeddingMode {
    match kind {
        BackendKind::GnomeShell => EmbeddingMode::GnomeShellExtension,
        BackendKind::WlrLayerShell => EmbeddingMode::WlrLayerShell,
    }
}

/// Human-readable backend name for [`DesktopHierarchySnapshot`].
fn describe(kind: BackendKind) -> &'static str {
    match kind {
        BackendKind::GnomeShell => "GNOME Shell extension",
        BackendKind::WlrLayerShell => "wlr-layer-shell",
    }
}

/// Reads the extension's layout, falling back to an empty one (cursor reports then map to
/// nothing) when the call fails.
fn layout_or_empty(backend: &dyn ShellBackend) -> Vec<super::backend::BackendMonitor> {
    backend.monitor_layout().unwrap_or_else(|err| {
        tracing::warn!(error = %err, "could not read the shell extension's monitor layout");
        Vec::new()
    })
}

/// Keeps only the monitor named `target` (connector, case-insensitive) when one is set.
fn filter_target(mut monitors: Vec<MonitorInfo>, target: Option<&str>) -> Vec<MonitorInfo> {
    if let Some(target) = target {
        monitors.retain(|m| m.device_name.eq_ignore_ascii_case(target));
    }
    monitors
}

/// Excludes closed layer surfaces until their output global disappears, even if close
/// and registry removal are delivered in separate polls.
fn exclude_closed_outputs(
    closed: &mut HashSet<isize>,
    newly_closed: impl IntoIterator<Item = isize>,
    current: &mut Vec<MonitorInfo>,
) {
    closed.extend(newly_closed);
    closed.retain(|handle| current.iter().any(|monitor| monitor.handle == *handle));
    current.retain(|monitor| !closed.contains(&monitor.handle));
}

/// Defers outputs whose connector survived but whose Wayland global was replaced.
fn defer_replaced_outputs(previous: &[MonitorInfo], current: &mut Vec<MonitorInfo>) -> bool {
    let count = current.len();
    current.retain(|monitor| {
        !previous
            .iter()
            .any(|old| old.device_name == monitor.device_name && old.handle != monitor.handle)
    });
    current.len() != count
}

/// Filters `current` to the target monitor and diffs it against `previous`, returning both the
/// filtered list (the next baseline) and the diff.
fn topology_diff(
    previous: &[MonitorInfo],
    current: Vec<MonitorInfo>,
    target: Option<&str>,
) -> (Vec<MonitorInfo>, MonitorTopologyDiff) {
    let current = filter_target(current, target);
    let diff = MonitorTopologyDiff::compute(previous, &current);
    (current, diff)
}

/// Splits `items` into those to keep and those whose name (per `name`) is in `removed`,
/// preserving order within each group.
fn split_removed<T>(
    items: Vec<T>,
    removed: &[String],
    name: impl Fn(&T) -> &str,
) -> (Vec<T>, Vec<T>) {
    items
        .into_iter()
        .partition(|item| !removed.iter().any(|r| r == name(item)))
}

/// Returns a monitor's physical size in pixels.
fn monitor_size(monitor: &MonitorInfo) -> (u32, u32) {
    (monitor.bounds.width(), monitor.bounds.height())
}

/// Returns the monitors (from `after`) whose physical size differs from the `before` snapshot of
/// the same connector. Monitors without a `before` entry are new and not reported.
fn resized_monitors<'a>(
    before: &[(String, (u32, u32))],
    after: impl IntoIterator<Item = &'a MonitorInfo>,
) -> Vec<MonitorInfo> {
    after
        .into_iter()
        .filter(|monitor| {
            before
                .iter()
                .find(|(name, _)| *name == monitor.device_name)
                .is_some_and(|(_, size)| *size != monitor_size(monitor))
        })
        .cloned()
        .collect()
}

/// Adds `resized` monitors to `diff.updated` unless the diff already mentions their connector.
fn merge_resized(diff: &mut MonitorTopologyDiff, resized: Vec<MonitorInfo>) {
    for monitor in resized {
        let known = |name: &String| *name == monitor.device_name;
        let mentioned = diff.removed.iter().any(known)
            || diff
                .added
                .iter()
                .chain(&diff.updated)
                .any(|m| m.device_name == monitor.device_name);
        if !mentioned {
            diff.updated.push(monitor);
        }
    }
}

/// Builds the constant pause map: every monitor is active.
fn active_pause_states(monitors: &[MonitorInfo]) -> HashMap<String, PauseReason> {
    monitors
        .iter()
        .map(|m| (m.device_name.clone(), PauseReason::Active))
        .collect()
}

/// Returns `true` when any toplevel asked to close or the connection is gone.
fn quit_requested(close_flags: impl IntoIterator<Item = bool>, connection_dead: bool) -> bool {
    connection_dead || close_flags.into_iter().any(|closed| closed)
}

/// Polls `fd` for readability; `None` waits forever. Interruptions count as "not ready".
fn wait_readable(fd: BorrowedFd<'_>, timeout: Option<Duration>) -> bool {
    let timespec = timeout.map(|d| Timespec {
        tv_sec: i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
        tv_nsec: d.subsec_nanos().into(),
    });
    let mut fds = [PollFd::new(&fd, PollFlags::IN)];
    matches!(poll(&mut fds, timespec.as_ref()), Ok(n) if n > 0)
}

/// Waits up to `timeout` for socket data and reads it into the queue (no handlers run).
///
/// Returns at once when events are already queued. The socket is polled **before** taking the
/// read guard, so a thread blocked here never holds up other threads reading the shared
/// `wl_display` (the Vulkan WSI does).
fn wait_and_read(
    conn: &Connection,
    queue: &EventQueue<WaylandState>,
    timeout: Option<Duration>,
) -> std::result::Result<(), wayland_client::backend::WaylandError> {
    if queue.prepare_read().is_none() {
        return Ok(());
    }
    if !wait_readable(conn.backend().poll_fd(), timeout) {
        return Ok(());
    }
    let Some(guard) = queue.prepare_read() else {
        return Ok(());
    };
    match guard.read() {
        Ok(_) => Ok(()),
        Err(wayland_client::backend::WaylandError::Io(err))
            if err.kind() == std::io::ErrorKind::WouldBlock =>
        {
            Ok(())
        }
        Err(err) => Err(err),
    }
}

/// Dispatches pending events, then waits up to `timeout` for more and dispatches those.
fn pump(
    conn: &Connection,
    queue: &mut EventQueue<WaylandState>,
    state: &mut WaylandState,
    timeout: Option<Duration>,
) -> Result<()> {
    let wayland_err = |what: &str, err: &dyn std::fmt::Display| {
        DesktopHostError::Wayland(format!("{what}: {err}"))
    };
    queue
        .dispatch_pending(state)
        .map_err(|err| wayland_err("dispatch failed", &err))?;
    match conn.flush() {
        Ok(()) => {}
        Err(wayland_client::backend::WaylandError::Io(err))
            if err.kind() == std::io::ErrorKind::WouldBlock => {}
        Err(err) => return Err(wayland_err("flush failed", &err)),
    }
    wait_and_read(conn, queue, timeout).map_err(|err| wayland_err("read failed", &err))?;
    queue
        .dispatch_pending(state)
        .map_err(|err| wayland_err("dispatch failed", &err))?;
    Ok(())
}

/// Dispatches until every window in `windows` has acked its first configure.
fn wait_configured(
    conn: &Connection,
    queue: &mut EventQueue<WaylandState>,
    state: &mut WaylandState,
    windows: &[WallpaperWindow],
    allow_closed: bool,
) -> Result<()> {
    let deadline = Instant::now() + CONFIGURE_TIMEOUT;
    loop {
        if !allow_closed && windows.iter().any(WallpaperWindow::close_requested) {
            return Err(DesktopHostError::Wayland(
                "wallpaper surface closed during configuration".to_owned(),
            ));
        }
        if windows
            .iter()
            .all(|window| window.is_configured() || (allow_closed && window.close_requested()))
        {
            return Ok(());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(DesktopHostError::Wayland(
                "timed out waiting for the first Wayland configure".to_owned(),
            ));
        }
        pump(conn, queue, state, Some(remaining))?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DesktopHostError, PixelRect};

    #[test]
    fn missing_extension_stops_the_host_before_any_wayland_work() {
        let presence_ran = std::cell::Cell::new(false);
        let result = WaylandHost::new_with(DesktopHostConfig::default(), || {
            presence_ran.set(true);
            Err(DesktopHostError::GnomeExtensionMissing)
        });
        assert!(presence_ran.get());
        assert!(matches!(
            result,
            Err(DesktopHostError::GnomeExtensionMissing)
        ));
    }

    #[test]
    fn span_mode_is_rejected_without_touching_anything() {
        let config = DesktopHostConfig {
            span_all_monitors: true,
            ..DesktopHostConfig::default()
        };
        let result = WaylandHost::new_with(config, || panic!("presence must not run"));
        assert!(matches!(
            result,
            Err(DesktopHostError::Unsupported("span mode"))
        ));
    }

    #[test]
    fn quit_is_requested_by_a_close_or_a_dead_connection() {
        assert!(!quit_requested([false, false], false));
        assert!(quit_requested([false, true], false));
        assert!(quit_requested([], true));
        assert!(!quit_requested([], false));
    }

    fn monitor(name: &str, left: i32, right: i32) -> MonitorInfo {
        let bounds = PixelRect::new(left, 0, right, 1080);
        MonitorInfo {
            device_name: name.to_owned(),
            handle: 0,
            bounds,
            work_area: bounds,
            dpi_x: 96,
            dpi_y: 96,
            is_primary: false,
        }
    }

    #[test]
    fn topology_diff_reports_added_and_removed_connectors() {
        let previous = [monitor("DP-1", 0, 1920), monitor("DP-2", 1920, 3840)];
        let current = [monitor("DP-1", 0, 1920), monitor("HDMI-1", 1920, 3840)];
        let (kept, diff) = topology_diff(&previous, current.to_vec(), None);
        assert_eq!(kept.len(), 2);
        let added: Vec<&str> = diff.added.iter().map(|m| m.device_name.as_str()).collect();
        assert_eq!(added, ["HDMI-1"]);
        assert_eq!(diff.removed, ["DP-2"]);
        assert!(diff.updated.is_empty());
    }

    #[test]
    fn topology_diff_only_follows_the_target_monitor() {
        let previous = [monitor("DP-1", 0, 1920)];
        let current = [monitor("DP-1", 0, 2560), monitor("DP-2", 2560, 4480)];
        let (kept, diff) = topology_diff(&previous, current.to_vec(), Some("dp-1"));
        assert_eq!(kept.len(), 1);
        assert!(diff.added.is_empty());
        assert_eq!(diff.updated.len(), 1);
        assert_eq!(diff.updated[0].device_name, "DP-1");
    }

    #[test]
    fn close_before_global_remove_retires_only_the_closed_output() {
        let mut first = monitor("DP-1", 0, 1920);
        first.handle = 1;
        let mut second = monitor("DP-2", 1920, 3840);
        second.handle = 2;
        let previous = vec![first.clone(), second.clone()];
        let mut closed = HashSet::new();
        let mut current = previous.clone();
        exclude_closed_outputs(&mut closed, [first.handle], &mut current);
        let (baseline, diff) = topology_diff(&previous, current, None);
        assert_eq!(diff.removed, ["DP-1"]);
        assert_eq!(baseline, [second.clone()]);

        let mut still_advertised = previous;
        exclude_closed_outputs(&mut closed, [], &mut still_advertised);
        assert_eq!(still_advertised, baseline);

        let mut removed = vec![second.clone()];
        exclude_closed_outputs(&mut closed, [], &mut removed);
        assert!(closed.is_empty());

        first.handle = 3;
        let mut reconnected = vec![first.clone(), second];
        exclude_closed_outputs(&mut closed, [], &mut reconnected);
        let (_, diff) = topology_diff(&baseline, reconnected, None);
        assert_eq!(diff.added, [first]);
    }

    #[test]
    fn replaced_layer_output_is_removed_before_it_is_added_again() {
        let previous = [monitor("DP-1", 0, 1920), monitor("DP-2", 1920, 3840)];
        let mut replacement = previous[0].clone();
        replacement.handle = 42;
        let current = vec![replacement.clone(), previous[1].clone()];
        let mut first_poll = current.clone();
        assert!(defer_replaced_outputs(&previous, &mut first_poll));
        let (baseline, diff) = topology_diff(&previous, first_poll, None);
        assert_eq!(diff.removed, ["DP-1"]);
        assert!(diff.added.is_empty());
        let mut next_poll = current;
        assert!(!defer_replaced_outputs(&baseline, &mut next_poll));
        let (_, diff) = topology_diff(&baseline, next_poll, None);
        assert_eq!(diff.added, [replacement]);
        assert!(diff.removed.is_empty());
    }

    #[test]
    fn removed_connectors_are_split_out_for_retirement() {
        let windows = vec!["DP-1", "DP-2", "HDMI-1"];
        let (kept, retired) =
            split_removed(windows, &["DP-2".to_owned(), "Gone-9".to_owned()], |w| w);
        assert_eq!(kept, ["DP-1", "HDMI-1"]);
        assert_eq!(retired, ["DP-2"]);
        let (kept, retired) = split_removed(vec!["DP-1"], &[], |w| w);
        assert_eq!((kept.len(), retired.len()), (1, 0));
    }

    #[test]
    fn window_size_changes_are_reported_as_updates() {
        let before = [
            ("DP-1".to_owned(), (1920, 1080)),
            ("DP-2".to_owned(), (1280, 720)),
        ];
        let after = [monitor("DP-1", 0, 1920), monitor("DP-2", 1920, 3200 + 640)];
        let resized = resized_monitors(&before, &after);
        let names: Vec<&str> = resized.iter().map(|m| m.device_name.as_str()).collect();
        assert_eq!(names, ["DP-2"]);
        // A connector without a before-entry is new and never reported here.
        assert!(resized_monitors(&[], &after).is_empty());
    }

    #[test]
    fn resized_windows_merge_into_the_diff_once() {
        let mut diff = MonitorTopologyDiff {
            updated: vec![monitor("DP-1", 0, 1920)],
            removed: vec!["DP-3".to_owned()],
            ..MonitorTopologyDiff::default()
        };
        merge_resized(
            &mut diff,
            vec![
                monitor("DP-1", 0, 1920),
                monitor("DP-2", 1920, 3840),
                monitor("DP-3", 0, 1920),
            ],
        );
        let names: Vec<&str> = diff
            .updated
            .iter()
            .map(|m| m.device_name.as_str())
            .collect();
        assert_eq!(names, ["DP-1", "DP-2"]);
    }

    #[test]
    fn pause_states_are_active_for_every_monitor() {
        let states = active_pause_states(&[monitor("DP-1", 0, 1920), monitor("DP-2", 1920, 3840)]);
        assert_eq!(states.len(), 2);
        assert!(states.values().all(|reason| *reason == PauseReason::Active));
    }

    /// Protocol smoke test, without attaching a renderer or mapping the wallpaper.
    #[test]
    #[ignore = "needs a running wlr-layer-shell compositor (WAYLAND_DISPLAY)"]
    fn layer_shell_host_configures_target_and_restarts() {
        let monitors = crate::enumerate_monitors().expect("enumerate outputs");
        assert!(!monitors.is_empty(), "no outputs");
        for monitor in &monitors {
            let config = DesktopHostConfig {
                target_monitor: Some(monitor.device_name.clone()),
                ..DesktopHostConfig::default()
            };
            for _ in 0..2 {
                let mut host = WaylandHost::new(config.clone()).expect("host");
                assert_eq!(host.embed_target().mode, EmbeddingMode::WlrLayerShell);
                assert_eq!(host.windows().len(), 1);
                let window = &host.windows()[0];
                assert_eq!(window.monitor().device_name, monitor.device_name);
                assert!(window.is_configured());
                assert!(!window.close_requested());
                let (width, height) = window.physical_size();
                assert!(width > 0 && height > 0);
                assert!(!host.poll_events(false).expect("poll").quit_requested);
            }
        }
    }

    /// Manual check against a live compositor with a mock D-Bus service; see the task 18 report.
    #[test]
    #[ignore = "needs a Wayland compositor and the D-Bus extension (or a mock) on the session bus"]
    fn host_starts_and_polls_against_live_compositor() {
        let mut host = WaylandHost::new(DesktopHostConfig::default()).expect("host");
        println!("windows: {}", host.windows().len());
        for window in host.windows() {
            println!(
                "{:?} physical {:?}",
                window.monitor().device_name,
                window.local_rect()
            );
        }
        println!(
            "mode {:?}, {}",
            host.embed_target().mode,
            host.embed_target().snapshot
        );
        let started = std::time::Instant::now();
        host.wait_for_events(300);
        println!("waited {:?}", started.elapsed());
        let events = host.poll_events(true).expect("poll");
        println!(
            "quit {} diff_empty {} pause_states {:?} cursor {:?}",
            events.quit_requested,
            events.topology_diff.is_empty(),
            events.pause_states,
            events.cursor
        );
        println!("sampled cursor: {:?}", host.sample_cursor_now());
        assert!(!events.quit_requested);
    }
}
