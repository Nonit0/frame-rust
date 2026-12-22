//! X11 desktop host: one wallpaper window per monitor, kept at the bottom of the desktop layer.

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use x11rb::connection::{Connection, RequestConnection as _};
use x11rb::protocol::Event;
use x11rb::protocol::dpms::{self, ConnectionExt as _};
use x11rb::protocol::randr::{self, ConnectionExt as _};
use x11rb::protocol::xinput::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, EventMask, KeyButMask, StackMode,
    Window,
};
use x11rb::rust_connection::RustConnection;

use super::pause::sample_windows;
use super::window::{HelperWindow, RenderConnection, WALLPAPER_CLASS, X11Window, server_time};
use super::{Atoms, connect, monitors, read_atoms, read_u32s, x11_err};
use crate::linux::pointer::{left_pressed, set_left_held};
use crate::linux::power::PowerMonitor;
use crate::linux::{
    DesktopEmbedTarget, DesktopHierarchySnapshot, EmbeddingMode, NativeWindowHandle,
    WallpaperWindow,
};
use crate::{
    CursorSnapshot, DesktopHostConfig, DesktopHostError, HostFrameEvents, MonitorInfo,
    MonitorTopologyDiff, PauseReason, PixelRect, Result, evaluate_app_rule_mute,
    evaluate_pause_states, project_cursor_to_monitors,
};

/// Depth of windows with an alpha channel.
const ARGB_DEPTH: u8 = 32;

/// How long after a display change window positions are checked: window managers move windows
/// around while they adapt.
const SETTLE_TIME: Duration = Duration::from_secs(3);
/// Minimum time between restacking attempts, so that two programs that both insist on being lowest
/// cannot fight at full speed.
const STACK_INTERVAL: Duration = Duration::from_secs(1);
/// Longest wait for the window manager to manage or restack the wallpapers.
const STACK_TIMEOUT: Duration = Duration::from_secs(2);
/// Name of the single window in span mode, as on Windows.
const SPAN_DEVICE: &str = "SPAN_ALL";

/// Multi-monitor X11 desktop host owning one wallpaper window per monitor.
pub(crate) struct X11Host {
    config: DesktopHostConfig,
    target: DesktopEmbedTarget,
    windows: Vec<WallpaperWindow>,
    /// Windows of removed monitors, kept until the next poll so their surfaces drop first.
    retired: Vec<WallpaperWindow>,
    monitors: Vec<MonitorInfo>,
    pause_states: Arc<HashMap<String, PauseReason>>,
    app_rule_mute: bool,
    power: PowerMonitor,
    last_cursor: Option<CursorSnapshot>,
    /// Whether windows are still transparent, waiting for their first frame.
    concealed: Cell<bool>,
    polls: u32,
    dead: bool,
    displays_changed: bool,
    settle_until: Option<Instant>,
    check_stacking: bool,
    last_stacked: Option<Instant>,
    button_events: Cell<(u32, u32)>,
    dpms: bool,
    /// The last window seen under the pointer and whether it is part of the desktop.
    under_pointer: (Window, bool),
    atoms: Atoms,
    screen: usize,
    root: Window,
    render: Rc<RenderConnection>,
    conn: Rc<RustConnection>,
}

impl X11Host {
    pub(crate) fn new(config: DesktopHostConfig) -> Result<Self> {
        let (conn, screen) = connect()?;
        let conn = Rc::new(conn);
        let atoms = Atoms::new(&*conn)
            .map_err(|err| x11_err("intern atoms", err))?
            .reply()
            .map_err(|err| x11_err("intern atoms", err))?;
        let root = conn.setup().roots[screen].root;
        let monitors = selected_monitors(monitors(&*conn, root, &atoms)?, &config);
        if monitors.is_empty() {
            return Err(DesktopHostError::NoMonitorsFound);
        }
        // Follow stacking and work-area properties on the root window, and display changes.
        conn.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )
        .map_err(|err| x11_err("watch the root window", err))?;
        conn.randr_select_input(
            root,
            randr::NotifyMask::SCREEN_CHANGE
                | randr::NotifyMask::CRTC_CHANGE
                | randr::NotifyMask::OUTPUT_CHANGE,
        )
        .map_err(|err| x11_err("watch display changes", err))?;
        let dpms = conn
            .extension_information(dpms::X11_EXTENSION_NAME)
            .ok()
            .flatten()
            .is_some();
        let render = RenderConnection::open()?;
        let mut windows = Vec::with_capacity(monitors.len());
        for monitor in &monitors {
            windows.push(WallpaperWindow::from_x11(X11Window::create(
                &conn,
                &render,
                screen,
                &atoms,
                monitor.clone(),
            )?));
        }
        let mut host = Self {
            config,
            target: DesktopEmbedTarget {
                mode: EmbeddingMode::X11Desktop,
                parent_hwnd: NativeWindowHandle(std::ptr::null_mut()),
                insert_after_hwnd: None,
                snapshot: DesktopHierarchySnapshot::new("X11 desktop window"),
            },
            windows,
            retired: Vec::new(),
            pause_states: Arc::new(HashMap::new()),
            app_rule_mute: false,
            power: PowerMonitor::start(),
            monitors,
            last_cursor: None,
            concealed: Cell::new(true),
            polls: 0,
            dead: false,
            displays_changed: false,
            settle_until: Some(Instant::now() + SETTLE_TIME),
            check_stacking: false,
            last_stacked: None,
            button_events: Cell::new((0, 0)),
            dpms,
            under_pointer: (x11rb::NONE, true),
            atoms,
            screen,
            root,
            render,
            conn,
        };
        if host.config.enable_raw_mouse_input
            && let Err(err) = host.enable_raw_mouse_input_now()
        {
            tracing::warn!(error = %err, "the wallpaper will not receive clicks");
        }
        host.restack();
        host.sample_pause();
        Ok(host)
    }

    pub(crate) fn windows(&self) -> &[WallpaperWindow] {
        &self.windows
    }

    /// Makes the windows visible now that they have a frame.
    pub(crate) fn reveal_windows(&self) {
        self.concealed.set(false);
        for window in self.x11_windows() {
            window.reveal(&self.atoms);
        }
    }

    pub(crate) const fn embed_target(&self) -> &DesktopEmbedTarget {
        &self.target
    }

    pub(crate) fn pause_states(&self) -> &HashMap<String, PauseReason> {
        &self.pause_states
    }

    pub(crate) const fn last_cursor(&self) -> Option<&CursorSnapshot> {
        self.last_cursor.as_ref()
    }

    /// Queries the pointer and returns its position on the wallpaper's monitors.
    pub(crate) fn sample_cursor_now(&mut self) -> Option<&CursorSnapshot> {
        self.refresh_cursor();
        self.last_cursor.as_ref()
    }

    /// Selects raw XInput 2 button events: they arrive even though another window has the click.
    pub(crate) fn enable_raw_mouse_input_now(&self) -> Result<()> {
        self.conn
            .xinput_xi_query_version(2, 2)
            .map_err(|err| x11_err("XInput 2", err))?
            .reply()
            .map_err(|err| x11_err("XInput 2", err))?;
        self.conn
            .xinput_xi_select_events(
                self.root,
                &[xinput::EventMask {
                    deviceid: xinput::Device::ALL_MASTER.into(),
                    mask: vec![
                        xinput::XIEventMask::RAW_BUTTON_PRESS
                            | xinput::XIEventMask::RAW_BUTTON_RELEASE,
                    ],
                }],
            )
            .map_err(|err| x11_err("select raw buttons", err))?
            .check()
            .map_err(|err| x11_err("select raw buttons", err))
    }

    pub(crate) fn take_raw_left_button_events(&self) -> (u32, u32) {
        self.button_events.take()
    }

    /// Sleeps until the X server sends something or `timeout_ms` passes.
    pub(crate) fn wait_for_events(&self, timeout_ms: u32) {
        let _ = self.conn.flush();
        let timeout = Timespec {
            tv_sec: i64::from(timeout_ms / 1000),
            tv_nsec: i64::from(timeout_ms % 1000) * 1_000_000,
        };
        let mut fds = [PollFd::new(self.conn.stream(), PollFlags::IN)];
        let _ = poll(&mut fds, Some(&timeout));
    }

    pub(crate) fn poll_events(&mut self, check_pause_now: bool) -> Result<HostFrameEvents> {
        self.retired.clear();
        // Callers without `start_hidden` never call `reveal_windows`. They draw between polls, so
        // by the second one there is something to show.
        self.polls = self.polls.saturating_add(1);
        if self.polls == 2 && !self.config.start_hidden {
            self.reveal_windows();
        }
        self.drain_events();

        let mut out = HostFrameEvents::default();
        if self.dead {
            out.quit_requested = true;
            out.pause_states = Arc::clone(&self.pause_states);
            return Ok(out);
        }
        if std::mem::take(&mut self.displays_changed) {
            self.settle_until = Some(Instant::now() + SETTLE_TIME);
            out.topology_diff = self.reconcile_monitors()?;
        }
        self.settle();
        self.keep_stacking();
        if check_pause_now || !out.topology_diff.is_empty() {
            self.sample_pause();
        }
        if self.config.enable_raw_mouse_input {
            let before = self.last_cursor.clone();
            self.refresh_cursor();
            if self.last_cursor != before {
                out.cursor.clone_from(&self.last_cursor);
            }
        }
        out.pause_states = Arc::clone(&self.pause_states);
        out.app_rule_mute = self.app_rule_mute;
        // The wallpaper window was destroyed from outside: there is nothing left to draw on.
        out.quit_requested = self.dead;
        Ok(out)
    }

    fn x11_windows(&self) -> impl Iterator<Item = &X11Window> {
        self.windows.iter().filter_map(WallpaperWindow::as_x11)
    }

    fn drain_events(&mut self) {
        loop {
            match self.conn.poll_for_event() {
                Ok(Some(event)) => self.handle_event(&event),
                Ok(None) => return,
                Err(err) => {
                    tracing::warn!(error = %err, "the X11 connection failed; requesting quit");
                    self.dead = true;
                    return;
                }
            }
        }
    }

    fn handle_event(&mut self, event: &Event) {
        match event {
            Event::RandrScreenChangeNotify(_) | Event::RandrNotify(_) => {
                self.displays_changed = true;
            }
            Event::PropertyNotify(ev) if ev.atom == self.atoms._NET_CLIENT_LIST_STACKING => {
                self.check_stacking = true;
            }
            Event::DestroyNotify(ev) if self.x11_windows().any(|w| w.id() == ev.window) => {
                self.dead = true;
            }
            Event::XinputRawButtonPress(ev) if ev.detail == 1 => {
                let (down, up) = self.button_events.get();
                self.button_events.set((down + 1, up));
                left_pressed();
            }
            Event::XinputRawButtonRelease(ev) if ev.detail == 1 => {
                let (down, up) = self.button_events.get();
                self.button_events.set((down, up + 1));
                set_left_held(false);
            }
            _ => {}
        }
    }

    /// Re-reads the monitors and creates, moves or retires windows to match.
    fn reconcile_monitors(&mut self) -> Result<MonitorTopologyDiff> {
        let all = match monitors(&*self.conn, self.root, &self.atoms) {
            Ok(all) => all,
            Err(err) => {
                tracing::warn!(error = %err, "could not re-read the monitors");
                return Ok(MonitorTopologyDiff::default());
            }
        };
        let current = selected_monitors(all, &self.config);
        // Every output is briefly off while a laptop switches displays; keep the old windows.
        if current.is_empty() {
            return Ok(MonitorTopologyDiff::default());
        }
        let diff = MonitorTopologyDiff::compute(&self.monitors, &current);
        let windows = std::mem::take(&mut self.windows);
        let (retired, kept) = windows
            .into_iter()
            .partition(|w| diff.removed.contains(&w.monitor().device_name));
        self.windows = kept;
        self.retired = retired;
        for updated in &diff.updated {
            let window = self
                .windows
                .iter_mut()
                .find(|w| w.monitor().device_name == updated.device_name);
            if let Some(window) = window.and_then(WallpaperWindow::as_x11_mut) {
                window.set_monitor(updated.clone());
            }
        }
        for added in &diff.added {
            let window = X11Window::create(
                &self.conn,
                &self.render,
                self.screen,
                &self.atoms,
                added.clone(),
            )?;
            self.windows.push(WallpaperWindow::from_x11(window));
        }
        if !diff.added.is_empty() {
            self.restack();
            if !self.concealed.get() {
                self.reveal_windows();
            }
        }
        if !diff.updated.is_empty() {
            self.wait_until_placed();
        }
        if !diff.is_empty() {
            tracing::info!(
                added = diff.added.len(),
                updated = diff.updated.len(),
                removed = diff.removed.len(),
                "monitors changed"
            );
        }
        self.monitors = current;
        Ok(diff)
    }

    /// Waits briefly for resized windows: a swapchain must match the window it presents to.
    fn wait_until_placed(&self) {
        let deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < deadline && !self.x11_windows().all(|w| w.is_in_place(self.root)) {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Puts back windows the window manager moved while it adapted to a display change.
    fn settle(&mut self) {
        let Some(until) = self.settle_until else {
            return;
        };
        for window in self.x11_windows() {
            if !window.is_in_place(self.root) {
                window.place();
            }
        }
        if Instant::now() >= until {
            self.settle_until = None;
        }
    }

    /// Puts the wallpapers back in their place when the stacking order changed.
    fn keep_stacking(&mut self) {
        if !self.check_stacking
            || self
                .last_stacked
                .is_some_and(|at| at.elapsed() < STACK_INTERVAL)
        {
            return;
        }
        self.check_stacking = false;
        if self.is_misplaced(&self.stacking()) {
            self.restack();
            self.last_stacked = Some(Instant::now());
        }
    }

    /// Puts the wallpapers below the desktop icons and waits until that is on screen.
    ///
    /// A desktop window without transparency (Caja, xfdesktop, Plasma) would hide them, so they go
    /// above it and cover its icons.
    fn restack(&self) {
        let managed = self.wait_for_stacking(|host, stacking| {
            host.x11_windows().all(|w| stacking.contains(&w.id()))
        });
        let time = server_time();
        let mode = if self
            .stacking()
            .iter()
            .any(|id| self.desktop_window(*id) == Some(Desktop::Opaque))
        {
            StackMode::ABOVE
        } else {
            StackMode::BELOW
        };
        for window in self.x11_windows() {
            window.restack(&self.atoms, time, mode);
        }
        // Without a window manager the X server has already restacked them.
        if !managed {
            return;
        }
        if !self.wait_for_stacking(|host, stacking| !host.is_misplaced(stacking)) {
            tracing::warn!(
                "the window manager did not put the wallpaper in its place behind the windows"
            );
            return;
        }
        // Muffin only copies the order of desktop windows to the screen while it has at least one
        // ordinary window; with an empty workspace the wallpaper would stay drawn over the icons.
        // An invisible window that exists for a moment makes it do so, and the order then stays.
        let stacking = self.stacking();
        if stacking.iter().any(|id| self.desktop_window(*id).is_some())
            && !stacking.iter().any(|id| !self.is_desktop_type(*id))
        {
            self.nudge_compositor();
        }
    }

    /// Shows and removes an invisible ordinary window (see [`Self::restack`]).
    fn nudge_compositor(&self) {
        let helper = match HelperWindow::map(&self.conn, self.screen, &self.atoms) {
            Ok(helper) => helper,
            Err(err) => {
                tracing::warn!(error = %err, "could not refresh the desktop stacking order");
                return;
            }
        };
        if self.wait_for_stacking(|_, stacking| stacking.contains(&helper.id())) {
            // The property changes before the compositor redraws; give it a few frames.
            std::thread::sleep(Duration::from_millis(80));
        }
    }

    /// Polls the managed windows, bottom to top, until `done` or [`STACK_TIMEOUT`].
    fn wait_for_stacking(&self, done: impl Fn(&Self, &[Window]) -> bool) -> bool {
        // Only an EWMH window manager maintains the list.
        if read_u32s(
            &*self.conn,
            self.root,
            self.atoms._NET_SUPPORTING_WM_CHECK,
            AtomEnum::WINDOW,
        )
        .is_empty()
        {
            return false;
        }
        let deadline = Instant::now() + STACK_TIMEOUT;
        loop {
            if done(self, &self.stacking()) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn stacking(&self) -> Vec<Window> {
        read_u32s(
            &*self.conn,
            self.root,
            self.atoms._NET_CLIENT_LIST_STACKING,
            AtomEnum::WINDOW,
        )
    }

    /// Whether a wallpaper is on the wrong side of a desktop window. `false` while a wallpaper is
    /// not managed yet.
    fn is_misplaced(&self, stacking: &[Window]) -> bool {
        let ours: Vec<Window> = self.x11_windows().map(X11Window::id).collect();
        ours.iter().all(|id| stacking.contains(id))
            && is_out_of_order(
                &ours,
                stacking.iter().map(|id| {
                    let desktop = (!ours.contains(id)).then(|| self.desktop_window(*id));
                    (*id, desktop.flatten())
                }),
            )
    }

    /// The kind of `window` when it is a desktop window of another program (and not another
    /// wallpaper, which may overlap this one for a moment while wallpapers are switched).
    fn desktop_window(&self, window: Window) -> Option<Desktop> {
        if !self.is_desktop_type(window) || self.is_wallpaper(window) {
            return None;
        }
        let geometry = self
            .conn
            .get_geometry(window)
            .ok()?
            .reply_unchecked()
            .ok()??;
        Some(if geometry.depth == ARGB_DEPTH {
            Desktop::Transparent
        } else {
            Desktop::Opaque
        })
    }

    fn is_desktop_type(&self, window: Window) -> bool {
        read_atoms(&*self.conn, window, self.atoms._NET_WM_WINDOW_TYPE)
            .contains(&self.atoms._NET_WM_WINDOW_TYPE_DESKTOP)
    }

    fn is_wallpaper(&self, window: Window) -> bool {
        x11rb::properties::WmClass::get(&*self.conn, window)
            .ok()
            .and_then(|cookie| cookie.reply_unchecked().ok().flatten())
            .is_some_and(|class| class.class() == WALLPAPER_CLASS.as_bytes())
    }

    fn sample_pause(&mut self) {
        let policy = &self.config.pause_policy;
        let mut signals = sample_windows(&*self.conn, self.root, &self.atoms, &self.monitors);
        signals.session_locked = self.power.locked() || self.display_asleep();
        signals.on_battery_power = self.power.on_battery();
        signals.battery_saver_active = self.power.battery_saver();
        self.app_rule_mute = evaluate_app_rule_mute(&signals, policy);
        let states: HashMap<String, PauseReason> =
            evaluate_pause_states(&self.monitors, &signals, policy)
                .into_iter()
                .collect();
        if states != *self.pause_states {
            tracing::debug!(?states, "pause states changed");
            self.pause_states = Arc::new(states);
        }
    }

    /// Whether the screen was switched off to save power, which counts as locked.
    fn display_asleep(&self) -> bool {
        self.dpms
            && self
                .conn
                .dpms_info()
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .is_some_and(|info| info.state && info.power_level != dpms::DPMSMode::ON)
    }

    fn refresh_cursor(&mut self) {
        let Some(pointer) = self
            .conn
            .query_pointer(self.root)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
        else {
            return;
        };
        set_left_held(pointer.mask.contains(KeyButMask::BUTTON1));
        if self.under_pointer.0 != pointer.child {
            self.under_pointer = (pointer.child, self.is_desktop_surface(pointer.child));
        }
        self.last_cursor = project_cursor_to_monitors(
            i32::from(pointer.root_x),
            i32::from(pointer.root_y),
            self.under_pointer.1,
            &self.monitors,
        );
    }

    /// Whether a direct child of the root window lets the wallpaper be seen: nothing at all, the
    /// icon window, a wallpaper, or the window manager's invisible guard window.
    fn is_desktop_surface(&self, child: Window) -> bool {
        if child == x11rb::NONE || self.is_desktop_type(child) {
            return true;
        }
        // Xfwm and Openbox put even desktop windows, wallpapers included, inside a frame.
        let framed = self
            .conn
            .query_tree(child)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .is_some_and(|tree| tree.children.iter().any(|id| self.is_desktop_type(*id)));
        if framed {
            return true;
        }
        let name = self
            .conn
            .get_property(false, child, self.atoms._NET_WM_NAME, AtomEnum::ANY, 0, 64)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| reply.value)
            .unwrap_or_default();
        String::from_utf8_lossy(&name).contains("guard window")
    }
}

impl Drop for X11Host {
    fn drop(&mut self) {
        self.windows.clear();
        self.retired.clear();
        let _ = self.conn.flush();
    }
}

/// Applies `target_monitor` and `span_all_monitors` to the connected monitors.
fn selected_monitors(all: Vec<MonitorInfo>, config: &DesktopHostConfig) -> Vec<MonitorInfo> {
    if let Some(target) = &config.target_monitor {
        return all
            .into_iter()
            .filter(|m| m.device_name.eq_ignore_ascii_case(target))
            .collect();
    }
    match (config.span_all_monitors, all.first()) {
        (true, Some(first)) if all.len() > 1 => {
            let bounds = all.iter().fold(first.bounds, |acc, m| {
                PixelRect::new(
                    acc.left.min(m.bounds.left),
                    acc.top.min(m.bounds.top),
                    acc.right.max(m.bounds.right),
                    acc.bottom.max(m.bounds.bottom),
                )
            });
            vec![MonitorInfo {
                device_name: SPAN_DEVICE.to_owned(),
                bounds,
                work_area: bounds,
                ..first.clone()
            }]
        }
        _ => all,
    }
}

/// A desktop window of another program, by whether the wallpaper shows through it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Desktop {
    Transparent,
    Opaque,
}

/// Whether one of `ours` is above a transparent desktop window or below an opaque one, in a
/// bottom to top `stacking`.
fn is_out_of_order(
    ours: &[Window],
    stacking: impl IntoIterator<Item = (Window, Option<Desktop>)>,
) -> bool {
    let mut seen_icons = false;
    let mut seen_ours = false;
    for (window, desktop) in stacking {
        let is_ours = ours.contains(&window);
        if (is_ours && seen_icons) || (desktop == Some(Desktop::Opaque) && seen_ours) {
            return true;
        }
        seen_ours |= is_ours;
        seen_icons |= desktop == Some(Desktop::Transparent);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor(name: &str, left: i32, primary: bool) -> MonitorInfo {
        let bounds = PixelRect::new(left, 0, left + 1920, 1080);
        MonitorInfo {
            device_name: name.to_owned(),
            handle: left as isize,
            bounds,
            work_area: bounds,
            dpi_x: 96,
            dpi_y: 96,
            is_primary: primary,
        }
    }

    #[test]
    fn wallpapers_belong_below_transparent_and_above_opaque_desktops() {
        let stack = |desktop: Window, kind: Desktop, order: [Window; 3]| {
            order.map(|id| (id, (id == desktop).then_some(kind)))
        };
        let icons = Desktop::Transparent;
        assert!(is_out_of_order(&[2], stack(1, icons, [1, 2, 9])));
        assert!(!is_out_of_order(&[2], stack(1, icons, [2, 1, 9])));
        assert!(is_out_of_order(&[2, 3], stack(1, icons, [2, 1, 3])));
        assert!(!is_out_of_order(&[2], stack(7, icons, [9, 2, 8])));
        assert!(is_out_of_order(&[2], stack(1, Desktop::Opaque, [2, 1, 9])));
        assert!(!is_out_of_order(&[2], stack(1, Desktop::Opaque, [1, 2, 9])));
    }

    #[test]
    fn span_mode_covers_every_monitor_with_one_window() {
        let all = vec![monitor("A", 0, true), monitor("B", -1920, false)];
        let config = DesktopHostConfig {
            span_all_monitors: true,
            ..DesktopHostConfig::default()
        };
        let span = selected_monitors(all.clone(), &config);
        assert_eq!(span.len(), 1);
        assert_eq!(span[0].device_name, SPAN_DEVICE);
        assert_eq!(span[0].bounds, PixelRect::new(-1920, 0, 1920, 1080));
        // One monitor needs no spanning and keeps its name.
        assert_eq!(selected_monitors(all[..1].to_vec(), &config), all[..1]);
    }

    #[test]
    fn a_target_monitor_wins_over_span_mode() {
        let config = DesktopHostConfig {
            span_all_monitors: true,
            target_monitor: Some("b".into()),
            ..DesktopHostConfig::default()
        };
        let all = vec![monitor("A", 0, true), monitor("B", 1920, false)];
        assert_eq!(selected_monitors(all, &config)[0].device_name, "B");
    }
}
