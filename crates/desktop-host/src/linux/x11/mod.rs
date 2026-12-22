//! X11 wallpaper backend for desktops such as Cinnamon, MATE and XFCE, and plain window managers.
//!
//! Each wallpaper is an ordinary managed window of type `_NET_WM_WINDOW_TYPE_DESKTOP`. The file
//! manager that draws desktop icons (`nemo-desktop` on Cinnamon) owns another window of that type,
//! with a transparent background, so the wallpaper is kept at the bottom of the desktop layer and
//! shows through behind the icons. It has an empty input region: clicks reach the icon window or
//! the root window as if the wallpaper was not there.
//!
//! - `window.rs`: the per-monitor window and its raw handles for Vulkan and EGL.
//! - `host.rs`: monitors, stacking, cursor and events.
//! - `pause.rs`: what the other windows are doing (full screen, maximized, active program).
//! - `power.rs`: battery, power saver and lock screen.

mod host;
mod pause;
mod power;
mod window;

use x11rb::connection::Connection;
use x11rb::protocol::randr::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, Window};
use x11rb::rust_connection::RustConnection;

pub(crate) use host::X11Host;
pub use host::poll_left_mouse_button;
pub(crate) use window::X11Window;

use crate::{DEFAULT_DPI, DesktopHostError, MonitorInfo, PixelRect, Result};

x11rb::atom_manager! {
    /// Atoms the X11 backend uses.
    pub(crate) Atoms: AtomsCookie {
        UTF8_STRING,
        WM_DELETE_WINDOW,
        WM_PROTOCOLS,
        _GTK_WORKAREAS_D0,
        _MOTIF_WM_HINTS,
        _NET_ACTIVE_WINDOW,
        _NET_CLIENT_LIST_STACKING,
        _NET_CURRENT_DESKTOP,
        _NET_SHOWING_DESKTOP,
        _NET_SUPPORTING_WM_CHECK,
        _NET_WM_BYPASS_COMPOSITOR,
        _NET_WM_DESKTOP,
        _NET_WM_NAME,
        _NET_WM_PID,
        _NET_WM_STATE,
        _NET_WM_STATE_FULLSCREEN,
        _NET_WM_STATE_HIDDEN,
        _NET_WM_STATE_MAXIMIZED_HORZ,
        _NET_WM_STATE_MAXIMIZED_VERT,
        _NET_WM_STATE_SKIP_PAGER,
        _NET_WM_STATE_SKIP_TASKBAR,
        _NET_WM_STATE_STICKY,
        _NET_WM_USER_TIME,
        _NET_WM_WINDOW_OPACITY,
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_DESKTOP,
        _NET_WM_WINDOW_TYPE_DOCK,
        _NET_WM_WINDOW_TYPE_UTILITY,
        _NET_WORKAREA,
    }
}

/// Wraps any X11 error with the step that failed.
fn x11_err(what: &str, err: impl std::fmt::Display) -> DesktopHostError {
    DesktopHostError::X11(format!("{what}: {err}"))
}

/// Opens the host's own X11 connection to `$DISPLAY`.
fn connect() -> Result<(RustConnection, usize)> {
    x11rb::connect(None).map_err(|err| x11_err("cannot connect to the X server", err))
}

/// Reads a property made of 32-bit values; a missing property is an empty list.
fn read_u32s(
    conn: &impl Connection,
    window: Window,
    property: u32,
    kind: impl Into<u32>,
) -> Vec<u32> {
    conn.get_property(false, window, property, kind, 0, 4096)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .and_then(|reply| reply.value32().map(Iterator::collect))
        .unwrap_or_default()
}

/// Reads a list-of-atoms property.
fn read_atoms(conn: &impl Connection, window: Window, property: u32) -> Vec<u32> {
    read_u32s(conn, window, property, AtomEnum::ATOM)
}

/// Enumerates the monitors of the running X11 session.
pub(crate) fn enumerate_monitors() -> Result<Vec<MonitorInfo>> {
    let (conn, screen) = connect()?;
    let atoms = Atoms::new(&conn)
        .map_err(|err| x11_err("intern atoms", err))?
        .reply()
        .map_err(|err| x11_err("intern atoms", err))?;
    let root = conn.setup().roots[screen].root;
    monitors(&conn, root, &atoms)
}

/// Lists the active monitors through RandR 1.5, primary first and then by name.
///
/// `handle` is the monitor's name atom: it identifies the connector for the whole X session.
fn monitors(conn: &impl Connection, root: Window, atoms: &Atoms) -> Result<Vec<MonitorInfo>> {
    let reply = conn
        .randr_get_monitors(root, true)
        .map_err(|err| x11_err("RandR monitors", err))?
        .reply()
        .map_err(|err| x11_err("RandR monitors", err))?;
    let work_areas = work_areas(conn, root, atoms);
    let mut out = Vec::with_capacity(reply.monitors.len());
    for monitor in &reply.monitors {
        let name = conn
            .get_atom_name(monitor.name)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| String::from_utf8_lossy(&reply.name).into_owned())
            .unwrap_or_else(|| format!("monitor-{}", monitor.name));
        if let Some(info) = monitor_info(name, monitor, &work_areas) {
            out.push(info);
        }
    }
    out.sort_by(|a, b| {
        b.is_primary
            .cmp(&a.is_primary)
            .then_with(|| a.device_name.cmp(&b.device_name))
    });
    Ok(out)
}

fn monitor_info(
    device_name: String,
    monitor: &randr::MonitorInfo,
    work_areas: &[PixelRect],
) -> Option<MonitorInfo> {
    if monitor.width == 0 || monitor.height == 0 {
        return None;
    }
    let (left, top) = (i32::from(monitor.x), i32::from(monitor.y));
    let bounds = PixelRect::new(
        left,
        top,
        left + i32::from(monitor.width),
        top + i32::from(monitor.height),
    );
    Some(MonitorInfo {
        device_name,
        handle: monitor.name as isize,
        bounds,
        work_area: work_areas
            .iter()
            .find_map(|area| intersect(bounds, *area))
            .unwrap_or(bounds),
        dpi_x: DEFAULT_DPI,
        dpi_y: DEFAULT_DPI,
        is_primary: monitor.primary,
    })
}

/// Per-monitor work areas where the window manager publishes them (Muffin, Mutter), else the
/// single `_NET_WORKAREA` of the first desktop.
fn work_areas(conn: &impl Connection, root: Window, atoms: &Atoms) -> Vec<PixelRect> {
    let mut values = read_u32s(conn, root, atoms._GTK_WORKAREAS_D0, AtomEnum::CARDINAL);
    if values.is_empty() {
        values = read_u32s(conn, root, atoms._NET_WORKAREA, AtomEnum::CARDINAL);
        values.truncate(4);
    }
    values
        .chunks_exact(4)
        .map(|v| {
            let [x, y, w, h] = [v[0] as i32, v[1] as i32, v[2] as i32, v[3] as i32];
            PixelRect::new(x, y, x + w, y + h)
        })
        .collect()
}

/// Returns the overlap of two rectangles, or `None` when they do not touch.
fn intersect(a: PixelRect, b: PixelRect) -> Option<PixelRect> {
    let rect = PixelRect::new(
        a.left.max(b.left),
        a.top.max(b.top),
        a.right.min(b.right),
        a.bottom.min(b.bottom),
    );
    (rect.width() > 0 && rect.height() > 0).then_some(rect)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw_monitor(x: i16, width: u16, primary: bool) -> randr::MonitorInfo {
        randr::MonitorInfo {
            name: 77,
            primary,
            x,
            width,
            height: 1080,
            ..randr::MonitorInfo::default()
        }
    }

    #[test]
    fn monitors_get_the_work_area_that_overlaps_them() {
        let areas = [
            PixelRect::new(0, 0, 1920, 1030),
            PixelRect::new(1920, 0, 3840, 1080),
        ];
        let first = monitor_info("eDP-1".into(), &raw_monitor(0, 1920, true), &areas).unwrap();
        assert_eq!(first.work_area.bottom, 1030);
        assert!(first.is_primary);
        let second =
            monitor_info("HDMI-1".into(), &raw_monitor(1920, 1920, false), &areas).unwrap();
        assert_eq!(second.work_area, second.bounds);
        assert_eq!(second.handle, 77);
    }

    #[test]
    fn empty_monitors_are_skipped() {
        assert!(monitor_info("x".into(), &raw_monitor(0, 0, false), &[]).is_none());
    }

    #[test]
    fn touching_edges_do_not_intersect() {
        let a = PixelRect::new(0, 0, 100, 100);
        assert_eq!(intersect(a, PixelRect::new(100, 0, 200, 100)), None);
        assert_eq!(
            intersect(a, PixelRect::new(50, 50, 200, 200)),
            Some(PixelRect::new(50, 50, 100, 100))
        );
    }
}
