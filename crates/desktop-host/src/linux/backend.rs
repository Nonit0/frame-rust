//! Shell backend selection: which compositor mechanism places the wallpaper windows.
//!
//! [`select_backend`] is a pure decision from what the compositor advertises and
//! `XDG_CURRENT_DESKTOP`. [`ShellBackend`] hides the chosen mechanism from the desktop host.

use super::windows::WindowReport;
use super::{gnome, layer_shell::LayerShellBackend};
use crate::{DesktopHostError, Result};

/// The compositor mechanism that places wallpaper windows behind everything else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BackendKind {
    /// A GNOME Shell extension adopts ordinary toplevels and talks D-Bus.
    GnomeShell,
    /// A `zwlr_layer_shell_v1` background-layer surface (wlroots-style compositors).
    WlrLayerShell,
}

/// Rectangle in logical (compositor) coordinates, as the backend reports monitor geometry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LogicalRect {
    /// Left edge.
    pub x: i32,
    /// Top edge.
    pub y: i32,
    /// Width.
    pub width: i32,
    /// Height.
    pub height: i32,
}

/// One monitor as the backend (the shell extension) lays it out, in the backend's own order.
///
/// The scale is not carried: physical sizes and scales come from the `wl_output` data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BackendMonitor {
    /// Connector name, matching [`crate::MonitorInfo::device_name`].
    pub connector: String,
    /// Logical stage rectangle.
    pub logical: LogicalRect,
    /// Whether the shell considers this the primary monitor.
    pub primary: bool,
}

/// What the desktop host needs from the compositor-specific part.
pub(crate) trait ShellBackend: Send {
    /// Returns which mechanism this backend implements.
    fn kind(&self) -> BackendKind;

    /// Asks the backend for its current monitor layout, in the order its cursor reports index.
    fn monitor_layout(&self) -> Result<Vec<BackendMonitor>>;

    /// Returns `true` once after the backend reported a layout change.
    fn take_layout_changed(&self) -> bool;

    /// Returns the latest cursor report `(x, y, monitor_index)` in logical stage coordinates,
    /// or `None` before the first report or when the backend cannot track the cursor.
    fn latest_cursor(&self) -> Option<(i32, i32, i32)>;

    /// Returns the visible windows that are active or cover a monitor, or `None` when the backend
    /// does not know them.
    fn windows(&self) -> Option<Vec<WindowReport>>;
}

/// Chooses the backend: layer shell if advertised, else GNOME when `xdg_current_desktop`
/// (a `:`-separated list) contains a `GNOME` token (case-insensitive), else `Unsupported`.
pub(crate) fn select_backend(
    has_layer_shell: bool,
    xdg_current_desktop: Option<&str>,
) -> Result<BackendKind> {
    if has_layer_shell {
        return Ok(BackendKind::WlrLayerShell);
    }
    let is_gnome = xdg_current_desktop.is_some_and(|list| {
        list.split(':')
            .any(|token| token.eq_ignore_ascii_case("GNOME"))
    });
    if is_gnome {
        Ok(BackendKind::GnomeShell)
    } else {
        Err(DesktopHostError::Unsupported("this Wayland compositor"))
    }
}

/// Connects the backend for `kind`.
///
/// # Errors
///
/// [`DesktopHostError::GnomeExtensionMissing`] when the GNOME extension is absent or has a
/// different protocol version.
pub(crate) fn create_backend(kind: BackendKind) -> Result<Box<dyn ShellBackend>> {
    match kind {
        BackendKind::GnomeShell => Ok(Box::new(gnome::connect_gnome_backend()?)),
        BackendKind::WlrLayerShell => Ok(Box::new(LayerShellBackend)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DesktopHostError;

    #[test]
    fn layer_shell_wins_over_the_desktop_name() {
        assert_eq!(
            select_backend(true, None).ok(),
            Some(BackendKind::WlrLayerShell)
        );
        assert_eq!(
            select_backend(true, Some("GNOME")).ok(),
            Some(BackendKind::WlrLayerShell)
        );
    }

    #[test]
    fn gnome_is_matched_as_a_colon_separated_token() {
        for desktop in ["ubuntu:GNOME", "GNOME-Flashback:GNOME", "gnome"] {
            assert_eq!(
                select_backend(false, Some(desktop)).ok(),
                Some(BackendKind::GnomeShell),
                "{desktop}"
            );
        }
    }

    #[test]
    fn other_compositors_are_unsupported() {
        for desktop in [Some("KDE"), Some("GNOME-Flashback"), Some(""), None] {
            assert!(matches!(
                select_backend(false, desktop),
                Err(DesktopHostError::Unsupported("this Wayland compositor"))
            ));
        }
    }

    #[test]
    fn wlr_layer_shell_backend_is_available() {
        let backend = create_backend(BackendKind::WlrLayerShell).unwrap();
        assert_eq!(backend.kind(), BackendKind::WlrLayerShell);
        assert!(backend.monitor_layout().unwrap().is_empty());
        assert!(!backend.take_layout_changed());
        assert!(backend.latest_cursor().is_none());
    }
}
