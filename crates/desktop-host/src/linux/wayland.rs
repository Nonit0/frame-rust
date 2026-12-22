//! Wayland connection and registry state for the Linux desktop host.
//!
//! [`WaylandState`] is the smithay-client-toolkit state holder every protocol object
//! (windows, fractional scale, viewports) hangs off. [`connect`] opens the display named by
//! `WAYLAND_DISPLAY`, binds the globals the host needs and runs the roundtrips that populate
//! the output list. The window-related handlers live in `window.rs`.

use std::collections::HashMap;
use std::sync::{Arc, Weak};

use smithay_client_toolkit::compositor::CompositorState;
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::shell::wlr_layer::LayerShell;
use smithay_client_toolkit::shell::xdg::XdgShell;
use smithay_client_toolkit::{delegate_output, delegate_registry, registry_handlers};
use wayland_client::backend::ObjectId;
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::wl_output;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{Connection, EventQueue, QueueHandle};
use wayland_protocols::wp::fractional_scale::v1::client::wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1;
use wayland_protocols::wp::viewporter::client::wp_viewporter::WpViewporter;
use wayland_protocols_wlr::foreign_toplevel::v1::client::zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1;

use super::pointer::PointerState;
use super::toplevels::Toplevels;
use super::window::WindowShared;
use crate::{DesktopHostError, Result};

/// Dispatch state shared by all Wayland protocol handlers of the host.
pub(crate) struct WaylandState {
    registry_state: RegistryState,
    output_state: OutputState,
    pub(crate) compositor_state: CompositorState,
    pub(crate) xdg_shell: Option<XdgShell>,
    pub(crate) layer_shell: Option<LayerShell>,
    /// `wp_fractional_scale_manager_v1`, when the compositor offers it.
    pub(crate) fractional_scale_manager: Option<WpFractionalScaleManagerV1>,
    /// `wp_viewporter`, when the compositor offers it.
    pub(crate) viewporter: Option<WpViewporter>,
    /// Pointer over the wallpaper surfaces.
    pub(crate) pointer: PointerState,
    /// First seat, the source of [`Self::pointer`].
    _seat: Option<WlSeat>,
    /// Windows of the compositor, when it announces them.
    pub(crate) toplevels: Toplevels,
    toplevel_manager: Option<ZwlrForeignToplevelManagerV1>,
    /// Set whenever an output appeared, changed or vanished; cleared by the host.
    outputs_dirty: bool,
    /// Per-window shared state keyed by `wl_surface` id; entries die with their window.
    windows: HashMap<ObjectId, Weak<WindowShared>>,
}

impl WaylandState {
    /// Returns the tracked `wl_output` / `xdg_output` state.
    pub(crate) fn output_state(&self) -> &OutputState {
        &self.output_state
    }

    /// Returns `true` when the compositor advertises `zwlr_layer_shell_v1` (backend selection).
    pub(crate) fn has_layer_shell(&self) -> bool {
        self.layer_shell.is_some()
    }

    /// Whether [`Self::toplevels`] is kept current by the compositor.
    pub(crate) const fn has_toplevels(&self) -> bool {
        self.toplevel_manager.is_some()
    }

    /// Returns whether any output changed since the last call, and clears the flag.
    pub(crate) fn take_outputs_dirty(&mut self) -> bool {
        std::mem::take(&mut self.outputs_dirty)
    }

    /// Rechecks outputs on the next poll when an old surface must be retired first.
    pub(crate) fn defer_outputs(&mut self) {
        self.outputs_dirty = true;
    }

    /// Registers a window's shared state so surface-keyed events can find it.
    pub(crate) fn register_window(&mut self, surface: ObjectId, shared: &Arc<WindowShared>) {
        self.windows.retain(|_, weak| weak.strong_count() > 0);
        self.windows.insert(surface, Arc::downgrade(shared));
    }

    /// Looks up the shared state of the window that owns `surface`.
    pub(crate) fn window_shared(&self, surface: &ObjectId) -> Option<Arc<WindowShared>> {
        self.windows.get(surface).and_then(Weak::upgrade)
    }
}

/// Connects to the compositor and performs the initial roundtrips.
///
/// Two roundtrips are needed after the registry listing: the first delivers each `wl_output`'s
/// events and creates its `xdg_output`, the second delivers the `xdg_output` events.
///
/// # Errors
///
/// Returns [`DesktopHostError::Wayland`] when there is no reachable Wayland display or a
/// roundtrip fails.
pub(crate) fn connect() -> Result<(Connection, EventQueue<WaylandState>, WaylandState)> {
    let conn = Connection::connect_to_env().map_err(|err| {
        DesktopHostError::Wayland(format!("cannot connect to the Wayland display: {err}"))
    })?;
    let (globals, mut queue) = registry_queue_init::<WaylandState>(&conn).map_err(|err| {
        DesktopHostError::Wayland(format!("cannot read the Wayland registry: {err}"))
    })?;
    let qh = queue.handle();
    let compositor_state = CompositorState::bind(&globals, &qh).map_err(|err| {
        DesktopHostError::Wayland(format!("compositor lacks wl_compositor: {err}"))
    })?;
    let xdg_shell = XdgShell::bind(&globals, &qh).ok();
    let layer_shell = LayerShell::bind(&globals, &qh).ok();
    let fractional_scale_manager = globals.bind(&qh, 1..=1, ()).ok();
    let viewporter = globals.bind(&qh, 1..=1, ()).ok();
    let mut state = WaylandState {
        registry_state: RegistryState::new(&globals),
        output_state: OutputState::new(&globals, &qh),
        compositor_state,
        xdg_shell,
        fractional_scale_manager,
        viewporter,
        layer_shell,
        pointer: PointerState::default(),
        _seat: globals.bind(&qh, 1..=5, ()).ok(),
        toplevels: Toplevels::default(),
        toplevel_manager: globals.bind(&qh, 1..=3, ()).ok(),
        outputs_dirty: false,
        windows: HashMap::new(),
    };
    for _ in 0..2 {
        queue
            .roundtrip(&mut state)
            .map_err(|err| DesktopHostError::Wayland(format!("Wayland roundtrip failed: {err}")))?;
    }
    Ok((conn, queue, state))
}

impl OutputHandler for WaylandState {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
        self.outputs_dirty = true;
    }

    fn update_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
        self.outputs_dirty = true;
    }

    fn output_destroyed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
        self.outputs_dirty = true;
    }
}

impl ProvidesRegistryState for WaylandState {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }

    registry_handlers![OutputState];
}

delegate_output!(WaylandState);
delegate_registry!(WaylandState);
