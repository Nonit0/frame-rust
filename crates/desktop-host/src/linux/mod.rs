//! Linux desktop host: the Wayland and X11 counterpart of the Windows `DesktopHost` public API.
//!
//! [`DesktopHost`] picks the display server (`session.rs`) and forwards to the Wayland host
//! (`host.rs`, `window.rs`, `monitor.rs`, `pointer.rs`, `windows.rs`) or to the X11 host (`x11/`). [`WallpaperWindow`] wraps
//! the window of either one (`wallpaper.rs`). Windows-only pieces that have no Linux
//! meaning (the system tray, application wallpapers, the synthetic 24H2 host) remain
//! **uninhabited** placeholders in `unsupported.rs`: a private `std::convert::Infallible` field,
//! a constructor returning [`DesktopHostError::Unsupported`], and `match self.never {}` bodies.
//! Free functions return a neutral value or `Unsupported`.

mod backend;
mod gnome;
mod host;
mod kwin;
mod layer_shell;
mod monitor;
mod pointer;
mod power;
mod process;
mod session;
mod toplevels;
mod tray;
mod unsupported;
mod wallpaper;
mod wayland;
mod window;
mod windows;
mod x11;

use std::ffi::c_void;
use std::fmt;

use crate::{DesktopHostError, Result};

pub use layer_shell::wallpaper_covers_desktop_icons;
pub use pointer::poll_left_mouse_button;
pub(crate) use process::LAUNCHER_THREAD;
pub use process::{
    lower_process_priority_below_normal, lower_process_tree_priority_below_normal,
    signal_named_event, trim_process_tree_working_sets, trim_process_working_set,
};
pub use session::{DesktopHost, enumerate_monitors};
pub use tray::SystemTrayIcon;
pub use unsupported::{EmbeddedAppWallpaper, Synthetic24h2Host};
pub use wallpaper::WallpaperWindow;

/// Embedding strategy a Linux desktop host can use to place wallpaper windows behind the shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbeddingMode {
    /// A GNOME Shell extension hosts the wallpaper surface inside the compositor.
    GnomeShellExtension,
    /// A `wlr-layer-shell` background-layer surface on wlroots-style compositors.
    WlrLayerShell,
    /// A `_NET_WM_WINDOW_TYPE_DESKTOP` window kept below the file manager's icon window on X11.
    X11Desktop,
}

/// Opaque native window handle standing in for the Win32 `HWND` field type on Linux.
///
/// It mirrors `HWND`'s shape (a tuple struct over a raw pointer) so call sites that print the
/// handle as an integer keep compiling. No Linux code ever constructs a non-null value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeWindowHandle(pub *mut c_void);

/// Resolved target where wallpaper windows are placed on Linux, created by [`DesktopHost`].
#[derive(Debug, Clone)]
pub struct DesktopEmbedTarget {
    /// Selected strategy.
    pub mode: EmbeddingMode,
    /// Parent surface handle; always null on Linux, kept for source compatibility.
    pub parent_hwnd: NativeWindowHandle,
    /// Optional sibling surface to place the wallpaper behind; unused on Linux.
    pub insert_after_hwnd: Option<NativeWindowHandle>,
    /// Diagnostic snapshot captured during probe.
    pub snapshot: DesktopHierarchySnapshot,
}

/// Diagnostic description of how the Linux host places wallpaper windows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopHierarchySnapshot {
    /// Human-readable name of the selected backend.
    backend: String,
}

impl DesktopHierarchySnapshot {
    /// Creates a snapshot naming the selected backend.
    pub(crate) fn new(backend: impl Into<String>) -> Self {
        Self {
            backend: backend.into(),
        }
    }
}

impl fmt::Display for DesktopHierarchySnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Linux desktop host, backend: {}", self.backend)
    }
}

/// Lists top-level shell windows; Linux has none, so this returns `(0, Vec::new())`.
#[must_use]
pub fn list_top_level_shell_windows() -> (usize, Vec<(isize, String)>) {
    (0, Vec::new())
}

/// Always returns `Err(Unsupported("desktop hierarchy inspection"))`.
pub fn inspect_desktop_hierarchy() -> Result<DesktopHierarchySnapshot> {
    Err(DesktopHostError::Unsupported(
        "desktop hierarchy inspection",
    ))
}

/// Always returns `Err(Unsupported("desktop embedding"))` until a Linux backend exists.
pub fn probe_and_prepare_desktop() -> Result<DesktopEmbedTarget> {
    Err(DesktopHostError::Unsupported("desktop embedding"))
}

/// No-op: there is no desktop surface to refresh on Linux.
pub fn refresh_desktop_surface(parent_hwnd: NativeWindowHandle) {
    let _ = parent_hwnd;
}

/// Returns `false`: DPI awareness is a Windows process setting with no Linux counterpart.
pub fn enable_per_monitor_dpi_awareness() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DesktopHostError, PixelRect};

    #[test]
    fn snapshot_names_the_backend() {
        assert_eq!(
            DesktopHierarchySnapshot::new("GNOME Shell extension").to_string(),
            "Linux desktop host, backend: GNOME Shell extension"
        );
    }

    #[test]
    fn windows_only_diagnostics_report_unsupported() {
        assert!(matches!(
            probe_and_prepare_desktop(),
            Err(DesktopHostError::Unsupported(_))
        ));
        assert!(matches!(
            inspect_desktop_hierarchy(),
            Err(DesktopHostError::Unsupported(_))
        ));
        assert!(Synthetic24h2Host::create(PixelRect::new(0, 0, 0, 0)).is_err());
        assert_eq!(list_top_level_shell_windows(), (0, Vec::new()));
        assert_eq!(poll_left_mouse_button(), (false, false));
    }
}
