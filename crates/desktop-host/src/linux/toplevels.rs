//! Window list of compositors with `wlr-foreign-toplevel-management`.

use smithay_client_toolkit::output::OutputState;
use wayland_client::protocol::wl_output::WlOutput;
use wayland_client::{Connection, Dispatch, QueueHandle, event_created_child};
use wayland_protocols_wlr::foreign_toplevel::v1::client::zwlr_foreign_toplevel_handle_v1::{
    self as handle, ZwlrForeignToplevelHandleV1,
};
use wayland_protocols_wlr::foreign_toplevel::v1::client::zwlr_foreign_toplevel_manager_v1::{
    self as manager, ZwlrForeignToplevelManagerV1,
};

use super::wayland::WaylandState;
use super::windows::{Place, WindowReport, program_of_app_id};

#[derive(Default)]
struct Toplevel {
    app_id: String,
    state: Flags,
    outputs: Vec<WlOutput>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Flags {
    maximized: bool,
    minimized: bool,
    active: bool,
    fullscreen: bool,
}

impl Flags {
    /// Reads the `state` array: native-endian `u32` values of the protocol's `state` enum.
    fn parse(array: &[u8]) -> Self {
        let mut flags = Self::default();
        for value in array.as_chunks::<4>().0 {
            match handle::State::try_from(u32::from_ne_bytes(*value)) {
                Ok(handle::State::Maximized) => flags.maximized = true,
                Ok(handle::State::Minimized) => flags.minimized = true,
                Ok(handle::State::Activated) => flags.active = true,
                Ok(handle::State::Fullscreen) => flags.fullscreen = true,
                _ => {}
            }
        }
        flags
    }
}

/// Every window the compositor announced.
#[derive(Default)]
pub(crate) struct Toplevels {
    windows: Vec<(ZwlrForeignToplevelHandleV1, Toplevel)>,
}

impl Toplevels {
    /// Lists the visible windows that are active or cover a monitor.
    pub(crate) fn report(&self, outputs: &OutputState) -> Vec<WindowReport> {
        self.windows
            .iter()
            .map(|(_, window)| window)
            .filter(|window| !window.state.minimized)
            .filter(|window| {
                window.state.active || window.state.maximized || window.state.fullscreen
            })
            .map(|window| WindowReport {
                active: window.state.active,
                maximized: window.state.maximized,
                fullscreen: window.state.fullscreen,
                place: Place::Monitors(
                    window
                        .outputs
                        .iter()
                        .filter_map(|output| outputs.info(output).map(|info| info.id as isize))
                        .collect(),
                ),
                program: program_of_app_id(&window.app_id),
            })
            .collect()
    }
}

impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _manager: &ZwlrForeignToplevelManagerV1,
        event: manager::Event,
        (): &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let manager::Event::Toplevel { toplevel } = event {
            state
                .toplevels
                .windows
                .push((toplevel, Toplevel::default()));
        }
    }

    event_created_child!(WaylandState, ZwlrForeignToplevelManagerV1, [
        manager::EVT_TOPLEVEL_OPCODE => (ZwlrForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ZwlrForeignToplevelHandleV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        proxy: &ZwlrForeignToplevelHandleV1,
        event: handle::Event,
        (): &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        let windows = &mut state.toplevels.windows;
        if matches!(event, handle::Event::Closed) {
            windows.retain(|(handle, _)| handle != proxy);
            proxy.destroy();
            return;
        }
        let Some((_, window)) = windows.iter_mut().find(|(handle, _)| handle == proxy) else {
            return;
        };
        match event {
            handle::Event::AppId { app_id } => window.app_id = app_id,
            handle::Event::State { state } => window.state = Flags::parse(&state),
            handle::Event::OutputEnter { output } => window.outputs.push(output),
            handle::Event::OutputLeave { output } => window.outputs.retain(|o| *o != output),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_state_array_becomes_flags() {
        let bytes: Vec<u8> = [0_u32, 2, 99]
            .iter()
            .flat_map(|v| v.to_ne_bytes())
            .collect();
        assert_eq!(
            Flags::parse(&bytes),
            Flags {
                maximized: true,
                active: true,
                ..Flags::default()
            }
        );
        assert_eq!(Flags::parse(&[1, 2]), Flags::default());
    }
}
