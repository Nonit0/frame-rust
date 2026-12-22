//! Reads what other programs' windows are doing, through the EWMH properties of the window
//! manager, and turns it into [`PauseSignals`].

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, Window};

use super::{Atoms, read_atoms, read_u32s};
use crate::{MonitorInfo, PauseSignals, PixelRect};

/// `_NET_WM_DESKTOP` value of windows shown on every workspace.
const ALL_DESKTOPS: u32 = 0xFFFF_FFFF;

/// The state of one application window that matters for pausing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct WindowState {
    maximized: bool,
    fullscreen: bool,
    hidden: bool,
    /// Desktop icons, wallpapers and panels are part of the shell, not applications.
    shell: bool,
}

fn window_state(conn: &impl Connection, window: Window, atoms: &Atoms) -> WindowState {
    let states = read_atoms(conn, window, atoms._NET_WM_STATE);
    let types = read_atoms(conn, window, atoms._NET_WM_WINDOW_TYPE);
    state_from_atoms(&states, &types, atoms)
}

fn state_from_atoms(states: &[u32], types: &[u32], atoms: &Atoms) -> WindowState {
    let has = |atom| states.contains(&atom);
    WindowState {
        maximized: has(atoms._NET_WM_STATE_MAXIMIZED_HORZ)
            && has(atoms._NET_WM_STATE_MAXIMIZED_VERT),
        fullscreen: has(atoms._NET_WM_STATE_FULLSCREEN),
        hidden: has(atoms._NET_WM_STATE_HIDDEN),
        shell: types.contains(&atoms._NET_WM_WINDOW_TYPE_DESKTOP)
            || types.contains(&atoms._NET_WM_WINDOW_TYPE_DOCK),
    }
}

/// Returns the window's rectangle in root coordinates.
fn window_rect(conn: &impl Connection, root: Window, window: Window) -> Option<PixelRect> {
    let size = conn.get_geometry(window).ok()?;
    let origin = conn.translate_coordinates(window, root, 0, 0).ok()?;
    let (size, origin) = (size.reply().ok()?, origin.reply().ok()?);
    let (left, top) = (i32::from(origin.dst_x), i32::from(origin.dst_y));
    Some(PixelRect::new(
        left,
        top,
        left + i32::from(size.width),
        top + i32::from(size.height),
    ))
}

/// Finds the monitor under the middle of `rect`, else the first one it touches.
fn monitor_of(rect: PixelRect, monitors: &[MonitorInfo]) -> Option<&MonitorInfo> {
    let x = i32::midpoint(rect.left, rect.right);
    let y = i32::midpoint(rect.top, rect.bottom);
    monitors
        .iter()
        .find(|m| m.bounds.contains_point(x, y))
        .or_else(|| {
            monitors
                .iter()
                .find(|m| super::intersect(m.bounds, rect).is_some())
        })
}

/// Lowercase name of the executable behind `window`, matched against the per-application rules.
fn executable_name(conn: &impl Connection, window: Window, atoms: &Atoms) -> Option<String> {
    let pid = *read_u32s(conn, window, atoms._NET_WM_PID, AtomEnum::CARDINAL).first()?;
    let path = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    let name = path.file_name()?.to_str()?;
    // The kernel appends this when the program was updated while running.
    Some(name.trim_end_matches(" (deleted)").to_ascii_lowercase())
}

/// Samples the windows of the current workspace. Power and lock state are left inactive.
pub(super) fn sample_windows(
    conn: &impl Connection,
    root: Window,
    atoms: &Atoms,
    monitors: &[MonitorInfo],
) -> PauseSignals {
    let mut signals = PauseSignals {
        session_locked: false,
        battery_saver_active: false,
        on_battery_power: false,
        exclusive_fullscreen: false,
        foreground_window: None,
        foreground_exe: None,
        maximized_monitors: Vec::new(),
    };
    let cardinal = |property| {
        read_u32s(conn, root, property, AtomEnum::CARDINAL)
            .first()
            .copied()
    };
    // "Show desktop" hides every window without changing their own states.
    if cardinal(atoms._NET_SHOWING_DESKTOP) == Some(1) {
        return signals;
    }
    let workspace = cardinal(atoms._NET_CURRENT_DESKTOP);
    let active = read_u32s(conn, root, atoms._NET_ACTIVE_WINDOW, AtomEnum::WINDOW)
        .first()
        .copied()
        .filter(|window| *window != 0);

    if let Some(window) = active {
        let state = window_state(conn, window, atoms);
        if !state.shell && !state.hidden {
            signals.foreground_window = window_rect(conn, root, window)
                .and_then(|rect| monitor_of(rect, monitors).map(|m| (m.handle, rect)));
            signals.foreground_exe = executable_name(conn, window, atoms);
        }
    }

    for window in read_u32s(
        conn,
        root,
        atoms._NET_CLIENT_LIST_STACKING,
        AtomEnum::WINDOW,
    ) {
        let state = window_state(conn, window, atoms);
        if state.shell || state.hidden || !(state.maximized || state.fullscreen) {
            continue;
        }
        let on = read_u32s(conn, window, atoms._NET_WM_DESKTOP, AtomEnum::CARDINAL)
            .first()
            .copied();
        if !on_workspace(on, workspace) {
            continue;
        }
        if let Some(monitor) =
            window_rect(conn, root, window).and_then(|rect| monitor_of(rect, monitors))
            && !signals.maximized_monitors.contains(&monitor.handle)
        {
            signals.maximized_monitors.push(monitor.handle);
        }
    }
    signals
}

/// Whether a window on workspace `window` is visible while `current` is shown.
fn on_workspace(window: Option<u32>, current: Option<u32>) -> bool {
    match (window, current) {
        (Some(ALL_DESKTOPS) | None, _) | (_, None) => true,
        (Some(window), Some(current)) => window == current,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn atoms() -> Atoms {
        Atoms {
            UTF8_STRING: 1,
            WM_DELETE_WINDOW: 2,
            WM_PROTOCOLS: 3,
            _GTK_WORKAREAS_D0: 4,
            _MOTIF_WM_HINTS: 5,
            _NET_ACTIVE_WINDOW: 6,
            _NET_CLIENT_LIST_STACKING: 7,
            _NET_CURRENT_DESKTOP: 8,
            _NET_SHOWING_DESKTOP: 9,
            _NET_WM_BYPASS_COMPOSITOR: 10,
            _NET_WM_DESKTOP: 11,
            _NET_WM_NAME: 12,
            _NET_WM_PID: 13,
            _NET_WM_STATE: 14,
            _NET_WM_STATE_FULLSCREEN: 15,
            _NET_WM_STATE_HIDDEN: 16,
            _NET_WM_STATE_MAXIMIZED_HORZ: 17,
            _NET_WM_STATE_MAXIMIZED_VERT: 18,
            _NET_WM_STATE_SKIP_PAGER: 19,
            _NET_WM_STATE_SKIP_TASKBAR: 20,
            _NET_WM_STATE_STICKY: 21,
            _NET_WM_USER_TIME: 22,
            _NET_WM_WINDOW_OPACITY: 23,
            _NET_WM_WINDOW_TYPE: 24,
            _NET_WM_WINDOW_TYPE_DESKTOP: 25,
            _NET_WM_WINDOW_TYPE_DOCK: 26,
            _NET_WORKAREA: 27,
            _NET_SUPPORTING_WM_CHECK: 28,
            _NET_WM_WINDOW_TYPE_UTILITY: 29,
        }
    }

    #[test]
    fn a_window_is_maximized_only_in_both_directions() {
        let atoms = atoms();
        let state = |states: &[u32]| state_from_atoms(states, &[], &atoms);
        assert!(!state(&[atoms._NET_WM_STATE_MAXIMIZED_HORZ]).maximized);
        assert!(
            state(&[
                atoms._NET_WM_STATE_MAXIMIZED_VERT,
                atoms._NET_WM_STATE_MAXIMIZED_HORZ
            ])
            .maximized
        );
        assert!(state(&[atoms._NET_WM_STATE_HIDDEN]).hidden);
        assert!(state_from_atoms(&[], &[atoms._NET_WM_WINDOW_TYPE_DESKTOP], &atoms).shell);
        assert!(state_from_atoms(&[], &[atoms._NET_WM_WINDOW_TYPE_DOCK], &atoms).shell);
    }

    #[test]
    fn windows_of_other_workspaces_do_not_count() {
        assert!(on_workspace(Some(0), Some(0)));
        assert!(!on_workspace(Some(1), Some(0)));
        assert!(on_workspace(Some(ALL_DESKTOPS), Some(0)));
        assert!(on_workspace(None, Some(0)));
        assert!(on_workspace(Some(1), None));
    }

    #[test]
    fn a_window_belongs_to_the_monitor_under_its_middle() {
        let monitor = |name: &str, left: i32| MonitorInfo {
            device_name: name.into(),
            handle: left as isize,
            bounds: PixelRect::new(left, 0, left + 1920, 1080),
            work_area: PixelRect::new(left, 0, left + 1920, 1080),
            dpi_x: 96,
            dpi_y: 96,
            is_primary: left == 0,
        };
        let monitors = [monitor("A", 0), monitor("B", 1920)];
        let name = |rect| monitor_of(rect, &monitors).map(|m| m.device_name.clone());
        assert_eq!(
            name(PixelRect::new(1900, 0, 3840, 1080)).as_deref(),
            Some("B")
        );
        assert_eq!(
            name(PixelRect::new(-1000, 10, 200, 20)).as_deref(),
            Some("A")
        );
        assert_eq!(name(PixelRect::new(9000, 0, 9100, 50)), None);
    }
}
