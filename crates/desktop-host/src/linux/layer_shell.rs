//! Background-layer wallpaper surfaces for compositors advertising wlr-layer-shell.

use smithay_client_toolkit::compositor::Surface;
use smithay_client_toolkit::delegate_layer;
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shell::wlr_layer::{
    Anchor, KeyboardInteractivity, Layer, LayerShellHandler, LayerSurface, LayerSurfaceConfigure,
};
use wayland_client::{Connection, Proxy, QueueHandle};

use super::backend::{BackendKind, BackendMonitor, ShellBackend};
use super::wayland::WaylandState;
use super::windows::WindowReport;
use crate::{DesktopHostError, MonitorInfo, Result};

/// Layer shell places windows directly; output discovery is handled by the Wayland host.
pub(crate) struct LayerShellBackend;

impl ShellBackend for LayerShellBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::WlrLayerShell
    }

    fn monitor_layout(&self) -> Result<Vec<BackendMonitor>> {
        Ok(Vec::new())
    }

    fn take_layout_changed(&self) -> bool {
        false
    }

    fn latest_cursor(&self) -> Option<(i32, i32, i32)> {
        None
    }

    fn windows(&self) -> Option<Vec<WindowReport>> {
        None
    }
}

pub(crate) fn create_surface(
    state: &WaylandState,
    qh: &QueueHandle<WaylandState>,
    surface: Surface,
    monitor: &MonitorInfo,
) -> Result<LayerSurface> {
    let shell = state
        .layer_shell
        .as_ref()
        .ok_or(DesktopHostError::Unsupported("wlr-layer-shell backend"))?;
    let outputs = state.output_state();
    let output = outputs
        .outputs()
        .find(|output| {
            outputs
                .info(output)
                .is_some_and(|info| info.id as isize == monitor.handle)
        })
        .ok_or_else(|| {
            DesktopHostError::Wayland(format!(
                "output {} is no longer available",
                monitor.device_name
            ))
        })?;
    let layer = shell.create_layer_surface(
        qh,
        surface,
        wallpaper_layer(),
        Some("frame-rust-wallpaper"),
        Some(&output),
    );
    layer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
    layer.set_size(0, 0);
    layer.set_exclusive_zone(-1);
    layer.set_keyboard_interactivity(KeyboardInteractivity::None);
    Ok(layer)
}

/// Whether the session is KDE Plasma, going by `XDG_CURRENT_DESKTOP`.
pub(crate) fn desktop_is_kde() -> bool {
    std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|list| names_kde(&list))
}

fn names_kde(desktops: &str) -> bool {
    desktops
        .split(':')
        .any(|name| name.eq_ignore_ascii_case("KDE"))
}

/// Whether wallpapers go on the layer above the background one.
///
/// KWin always stacks Plasma's own desktop window, which is opaque, on top of the background
/// layer, so a wallpaper there would never be seen. One layer up it covers Plasma's desktop icons
/// and widgets, but stays below every window and lets clicks through to Plasma.
#[must_use]
pub fn wallpaper_covers_desktop_icons() -> bool {
    desktop_is_kde()
}

fn wallpaper_layer() -> Layer {
    if wallpaper_covers_desktop_icons() {
        Layer::Bottom
    } else {
        Layer::Background
    }
}

impl LayerShellHandler for WaylandState {
    fn closed(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, layer: &LayerSurface) {
        if let Some(shared) = self.window_shared(&layer.wl_surface().id()) {
            shared.request_close();
        }
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        // SCTK acknowledges the configure before calling this handler.
        if let Some(shared) = self.window_shared(&layer.wl_surface().id()) {
            shared.configure_layer(configure.new_size);
        }
    }
}

delegate_layer!(WaylandState);

#[cfg(test)]
mod tests {
    use super::names_kde;

    #[test]
    fn kde_is_recognized_in_the_desktop_list() {
        assert!(names_kde("KDE"));
        assert!(names_kde("custom:kde"));
        assert!(!names_kde("ubuntu:GNOME"));
        assert!(!names_kde(""));
    }
}
