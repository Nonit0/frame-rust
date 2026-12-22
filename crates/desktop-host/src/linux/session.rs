//! Display server selection and the public [`DesktopHost`] that forwards to its implementation.

use std::collections::HashMap;

use super::host::WaylandHost;
use super::x11::X11Host;
use super::{DesktopEmbedTarget, WallpaperWindow, monitor, x11};
use crate::{CursorSnapshot, DesktopHostConfig, HostFrameEvents, MonitorInfo, PauseReason, Result};

/// The display server wallpapers are drawn on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DisplayServer {
    Wayland,
    X11,
}

/// Chooses the display server: Wayland when its socket is named (an XWayland `DISPLAY` is
/// usually set there too), X11 when only `DISPLAY` is, and Wayland otherwise so that its
/// connection error explains the missing session.
fn select_server(wayland_display: Option<&str>, display: Option<&str>) -> DisplayServer {
    let set = |value: Option<&str>| value.is_some_and(|v| !v.is_empty());
    if !set(wayland_display) && set(display) {
        DisplayServer::X11
    } else {
        DisplayServer::Wayland
    }
}

fn current_server() -> DisplayServer {
    select_server(
        std::env::var("WAYLAND_DISPLAY").ok().as_deref(),
        std::env::var("DISPLAY").ok().as_deref(),
    )
}

/// Enumerates the monitors of the running session.
///
/// # Errors
///
/// Connection errors of the display server.
pub fn enumerate_monitors() -> Result<Vec<MonitorInfo>> {
    match current_server() {
        DisplayServer::Wayland => monitor::enumerate_monitors(),
        DisplayServer::X11 => x11::enumerate_monitors(),
    }
}

enum Host {
    Wayland(Box<WaylandHost>),
    X11(Box<X11Host>),
}

/// Multi-monitor desktop host owning one wallpaper window per monitor.
pub struct DesktopHost(Host);

/// Forwards a call to whichever host is inside.
macro_rules! forward {
    ($self:expr, $host:ident => $body:expr) => {
        match $self {
            Host::Wayland($host) => $body,
            Host::X11($host) => $body,
        }
    };
}

impl DesktopHost {
    /// Creates one wallpaper window per monitor (or only `config.target_monitor`) on the running
    /// Wayland or X11 session.
    ///
    /// # Errors
    ///
    /// Connection errors, missing backends and `NoMonitorsFound`.
    pub fn new(config: DesktopHostConfig) -> Result<Self> {
        match current_server() {
            DisplayServer::Wayland => {
                WaylandHost::new(config).map(|h| Self(Host::Wayland(h.into())))
            }
            DisplayServer::X11 => X11Host::new(config).map(|h| Self(Host::X11(h.into()))),
        }
    }

    /// Returns the slice of active per-monitor wallpaper windows.
    #[must_use]
    pub fn windows(&self) -> &[WallpaperWindow] {
        forward!(&self.0, host => host.windows())
    }

    /// Shows windows created with `start_hidden` after their first frame was presented.
    pub fn reveal_windows(&self) {
        forward!(&self.0, host => host.reveal_windows());
    }

    /// Returns the active embedding target metadata.
    #[must_use]
    pub fn embed_target(&self) -> &DesktopEmbedTarget {
        forward!(&self.0, host => host.embed_target())
    }

    /// Returns the per-monitor pause states.
    #[must_use]
    pub fn pause_states(&self) -> &HashMap<String, PauseReason> {
        forward!(&self.0, host => host.pause_states())
    }

    /// Returns the last cursor snapshot, if any.
    #[must_use]
    pub fn last_cursor(&self) -> Option<&CursorSnapshot> {
        forward!(&self.0, host => host.last_cursor())
    }

    /// Samples the cursor now and returns the snapshot.
    pub fn sample_cursor_now(&mut self) -> Option<&CursorSnapshot> {
        forward!(&mut self.0, host => host.sample_cursor_now())
    }

    /// Starts receiving global button presses, for wallpapers that react to clicks.
    ///
    /// # Errors
    ///
    /// The X11 request can fail; Wayland has nothing to register.
    pub fn enable_raw_mouse_input_now(&self) -> Result<()> {
        forward!(&self.0, host => host.enable_raw_mouse_input_now())
    }

    /// Returns the primary-button `(presses, releases)` seen since the last call.
    #[must_use]
    pub fn take_raw_left_button_events(&self) -> (u32, u32) {
        forward!(&self.0, host => host.take_raw_left_button_events())
    }

    /// Waits up to `timeout_ms` for display server events.
    pub fn wait_for_events(&self, timeout_ms: u32) {
        forward!(&self.0, host => host.wait_for_events(timeout_ms));
    }

    /// Dispatches pending events and reconciles monitors, pause states and the cursor.
    ///
    /// A window whose monitor appears in `topology_diff.removed` stays alive until the next call,
    /// so the caller can drop its renderer surface first.
    ///
    /// # Errors
    ///
    /// Creating the window of a newly connected monitor can fail; a dead connection is reported
    /// as `quit_requested` instead.
    pub fn poll_events(&mut self, check_pause_now: bool) -> Result<HostFrameEvents> {
        forward!(&mut self.0, host => host.poll_events(check_pause_now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wayland_wins_unless_only_x11_is_available() {
        for (wayland, x11, expected) in [
            (Some("wayland-0"), Some(":0"), DisplayServer::Wayland),
            (Some("wayland-0"), None, DisplayServer::Wayland),
            (None, Some(":0"), DisplayServer::X11),
            (Some(""), Some(":0"), DisplayServer::X11),
            (None, None, DisplayServer::Wayland),
        ] {
            assert_eq!(select_server(wayland, x11), expected);
        }
    }
}
