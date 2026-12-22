//! The public wallpaper window: a Wayland surface or an X11 window behind one type.

use raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, WindowHandle,
};
use wayland_client::{Connection, QueueHandle};

use super::backend::BackendKind;
use super::wayland::WaylandState;
use super::window::WaylandWindow;
use super::x11::X11Window;
use crate::{
    DesktopEmbedTarget, DesktopHostError, EmbeddedWindowInspection, MonitorInfo, PixelRect, Result,
    SurfaceCompositionHint,
};

#[derive(Debug)]
enum Native {
    Wayland(Box<WaylandWindow>),
    X11(Box<X11Window>),
}

/// Per-monitor wallpaper window, created by the desktop host.
///
/// Any `wgpu::Surface` or video player made from this window must be dropped first.
#[derive(Debug)]
pub struct WallpaperWindow(Native);

/// Forwards a call to whichever window kind is inside.
macro_rules! forward {
    ($self:ident, $window:ident => $body:expr) => {
        match &$self.0 {
            Native::Wayland($window) => $body,
            Native::X11($window) => $body,
        }
    };
}

impl WallpaperWindow {
    /// Creates a Wayland window (see [`WaylandWindow::create`]).
    pub(crate) fn create_wayland(
        state: &mut WaylandState,
        qh: &QueueHandle<WaylandState>,
        connection: &Connection,
        monitor: MonitorInfo,
        kind: BackendKind,
    ) -> Result<Self> {
        WaylandWindow::create(state, qh, connection, monitor, kind)
            .map(|window| Self(Native::Wayland(Box::new(window))))
    }

    /// Wraps an X11 window created by the X11 host.
    pub(crate) fn from_x11(window: X11Window) -> Self {
        Self(Native::X11(Box::new(window)))
    }

    /// Returns the X11 window, or `None` for a Wayland one.
    pub(crate) fn as_x11(&self) -> Option<&X11Window> {
        match &self.0 {
            Native::X11(window) => Some(window),
            Native::Wayland(_) => None,
        }
    }

    /// Returns the Wayland window, or `None` for an X11 one.
    pub(crate) fn as_wayland(&self) -> Option<&WaylandWindow> {
        match &self.0 {
            Native::Wayland(window) => Some(window),
            Native::X11(_) => None,
        }
    }

    /// Mutable variant of [`Self::as_x11`].
    pub(crate) fn as_x11_mut(&mut self) -> Option<&mut X11Window> {
        match &mut self.0 {
            Native::X11(window) => Some(window),
            Native::Wayland(_) => None,
        }
    }

    /// Always returns `Err(Unsupported("wallpaper window"))`: on Linux the desktop host creates
    /// windows itself.
    pub fn create_embedded(
        monitor: MonitorInfo,
        target: &DesktopEmbedTarget,
        composition_hint: SurfaceCompositionHint,
    ) -> Result<Self> {
        Self::create_embedded_with_visibility(monitor, target, composition_hint, true)
    }

    /// Always returns `Err(Unsupported("wallpaper window"))`: on Linux the desktop host creates
    /// windows itself.
    pub fn create_embedded_with_visibility(
        monitor: MonitorInfo,
        target: &DesktopEmbedTarget,
        composition_hint: SurfaceCompositionHint,
        visible: bool,
    ) -> Result<Self> {
        let _ = (monitor, target, composition_hint, visible);
        Err(DesktopHostError::Unsupported("wallpaper window"))
    }

    /// Returns the X11 window id, or `0` on Wayland, whose windows have no integer handle.
    #[must_use]
    pub fn hwnd_isize(&self) -> isize {
        self.as_x11().map_or(0, |window| window.id() as isize)
    }

    /// Returns the monitor metadata associated with this window.
    #[must_use]
    pub fn monitor(&self) -> &MonitorInfo {
        forward!(self, window => window.monitor())
    }

    /// Returns the window's bounds in its own physical pixel space (origin at 0,0).
    #[must_use]
    pub fn local_rect(&self) -> PixelRect {
        match &self.0 {
            Native::Wayland(window) => window.local_rect(),
            Native::X11(window) => {
                let bounds = window.monitor().bounds;
                PixelRect::new(0, 0, bounds.width() as i32, bounds.height() as i32)
            }
        }
    }

    /// Always returns `Err(Unsupported("GDI fill"))`: GDI is Windows-only.
    pub fn fill_solid_gdi(&self, r: u8, g: u8, b: u8) -> Result<()> {
        let _ = (r, g, b);
        Err(DesktopHostError::Unsupported("GDI fill"))
    }

    /// Reports the window's own view of its state; no parent or Z-order is exposed on Linux.
    #[must_use]
    pub fn inspect_live_state(&self) -> EmbeddedWindowInspection {
        EmbeddedWindowInspection {
            hwnd: self.hwnd_isize(),
            parent: None,
            prev_in_z_order: None,
            screen_rect: Some(match &self.0 {
                Native::Wayland(window) => window.local_rect(),
                Native::X11(window) => window.monitor().bounds,
            }),
        }
    }

    /// Returns the swapchain size in physical pixels, at least 1 per axis.
    #[cfg(test)]
    pub(crate) fn physical_size(&self) -> (u32, u32) {
        let rect = self.local_rect();
        (rect.width().max(1), rect.height().max(1))
    }

    /// Replaces the monitor description of a Wayland window (the X11 host moves its own).
    pub(crate) fn update_monitor(&mut self, monitor: MonitorInfo) {
        if let Native::Wayland(window) = &mut self.0 {
            window.update_monitor(monitor);
        }
    }

    /// Refreshes a Wayland window from its latest configure; X11 windows are always current.
    pub(crate) fn sync(&mut self) {
        if let Native::Wayland(window) = &mut self.0 {
            window.sync();
        }
    }

    /// Returns `true` once the first frame may be presented.
    pub(crate) fn is_configured(&self) -> bool {
        match &self.0 {
            Native::Wayland(window) => window.is_configured(),
            Native::X11(_) => true,
        }
    }

    /// Returns `true` once the display server has asked the window to close.
    pub(crate) fn close_requested(&self) -> bool {
        match &self.0 {
            Native::Wayland(window) => window.close_requested(),
            Native::X11(_) => false,
        }
    }
}

impl HasWindowHandle for WallpaperWindow {
    fn window_handle(&self) -> std::result::Result<WindowHandle<'_>, HandleError> {
        forward!(self, window => window.window_handle())
    }
}

impl HasDisplayHandle for WallpaperWindow {
    fn display_handle(&self) -> std::result::Result<DisplayHandle<'_>, HandleError> {
        forward!(self, window => window.display_handle())
    }
}
