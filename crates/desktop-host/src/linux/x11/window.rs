//! One X11 wallpaper window and the raw handles renderers attach to.
//!
//! The window belongs to the host's connection, but renderers get a second, libxcb-based one:
//! Vulkan and EGL read presentation events from the connection they are given, and sharing it
//! would wake the host's event wait on every frame.

use std::ffi::{CString, c_int, c_void};
use std::num::NonZeroU32;
use std::ptr::NonNull;
use std::rc::Rc;

use raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, RawDisplayHandle,
    RawWindowHandle, WindowHandle, XcbDisplayHandle, XcbWindowHandle,
};
use x11rb::connection::Connection;
use x11rb::errors::ConnectionError;
use x11rb::properties::{WmHints, WmSizeHints, WmSizeHintsSpecification};
use x11rb::protocol::Event;
use x11rb::protocol::shape::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    AtomEnum, ClipOrdering, ConfigureWindowAux, ConnectionExt as _, CreateWindowAux, EventMask,
    PropMode, StackMode, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::xcb_ffi::XCBConnection;

use super::{Atoms, x11_err};
use crate::{MonitorInfo, Result};

/// `WM_CLASS` class of every wallpaper window, used to tell them from the icon window.
///
/// `nemo-desktop` refuses to draw icons when it starts and finds a desktop window of another
/// program, unless its class contains one of the names in `org.nemo.desktop
/// ignored-desktop-handlers`. `csd-background`, Cinnamon's own background, is in that list by
/// default, so carrying the name lets icons come back whichever of the two starts first.
pub(super) const WALLPAPER_CLASS: &str = "Frame-rust-csd-background";
/// `WM_CLASS` instance of every wallpaper window.
const WALLPAPER_INSTANCE: &str = "frame-rust-csd-background";
/// `_NET_WM_DESKTOP` value that means "on every workspace".
const ALL_DESKTOPS: u32 = 0xFFFF_FFFF;
/// `_NET_WM_BYPASS_COMPOSITOR` value that asks to always stay composited.
const NEVER_BYPASS: u32 = 2;

/// The libxcb connection renderers draw through.
pub(super) struct RenderConnection {
    conn: XCBConnection,
    screen: usize,
}

impl std::fmt::Debug for RenderConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RenderConnection")
            .field("screen", &self.screen)
            .finish_non_exhaustive()
    }
}

impl RenderConnection {
    /// Loads `libxcb.so.1` and connects to `$DISPLAY`.
    pub(super) fn open() -> Result<Rc<Self>> {
        let load = |err: &dyn std::fmt::Display| x11_err("cannot load libxcb.so.1", err);
        x11rb::xcb_ffi::load_libxcb().map_err(|err| load(&err))?;
        let display = std::env::var("DISPLAY")
            .ok()
            .and_then(|name| CString::new(name).ok());
        let (conn, screen) = XCBConnection::connect(display.as_deref())
            .map_err(|err| x11_err("cannot connect the renderer to the X server", err))?;
        Ok(Rc::new(Self { conn, screen }))
    }
}

/// Per-monitor X11 wallpaper window.
#[derive(Debug)]
pub(crate) struct X11Window {
    id: Window,
    visual: u32,
    monitor: MonitorInfo,
    host: Rc<RustConnection>,
    // Declared last: renderers hold raw pointers to it for as long as the window lives.
    render: Rc<RenderConnection>,
}

impl X11Window {
    /// Creates and maps the window, fully transparent so that it cannot cover the desktop icons
    /// before the window manager has stacked it. Call [`Self::reveal`] once it has a frame.
    pub(super) fn create(
        host: &Rc<RustConnection>,
        render: &Rc<RenderConnection>,
        screen: usize,
        atoms: &Atoms,
        monitor: MonitorInfo,
    ) -> Result<Self> {
        let screen = &host.setup().roots[screen];
        let id = host
            .generate_id()
            .map_err(|err| x11_err("allocate a window id", err))?;
        let bounds = monitor.bounds;
        let (width, height) = (clamp_size(bounds.width()), clamp_size(bounds.height()));
        host.create_window(
            screen.root_depth,
            id,
            screen.root,
            clamp_pos(bounds.left),
            clamp_pos(bounds.top),
            width,
            height,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &CreateWindowAux::new()
                .background_pixel(screen.black_pixel)
                .event_mask(EventMask::STRUCTURE_NOTIFY),
        )
        .map_err(|err| x11_err("create the wallpaper window", err))?
        .check()
        .map_err(|err| x11_err("create the wallpaper window", err))?;
        let window = Self {
            id,
            visual: screen.root_visual,
            monitor,
            host: Rc::clone(host),
            render: Rc::clone(render),
        };
        window
            .describe(atoms)
            .map_err(|err| x11_err("set the wallpaper window properties", err))?;
        host.map_window(id)
            .and_then(|_| host.flush())
            .map_err(|err| x11_err("map the wallpaper window", err))?;
        Ok(window)
    }

    /// Sets the properties window managers read when the window is mapped.
    fn describe(&self, atoms: &Atoms) -> std::result::Result<(), ConnectionError> {
        describe(
            &self.host,
            self.id,
            atoms,
            atoms._NET_WM_WINDOW_TYPE_DESKTOP,
            &format!("frame-rust wallpaper {}", self.monitor.device_name),
        )?;
        self.set_size_hints()
    }

    fn set_size_hints(&self) -> std::result::Result<(), ConnectionError> {
        let bounds = self.monitor.bounds;
        let mut hints = WmSizeHints::new();
        hints.position = Some((
            WmSizeHintsSpecification::UserSpecified,
            bounds.left,
            bounds.top,
        ));
        hints.size = Some((
            WmSizeHintsSpecification::UserSpecified,
            bounds.width() as i32,
            bounds.height() as i32,
        ));
        hints.set_normal_hints(&*self.host, self.id)?;
        Ok(())
    }

    /// Returns the X11 window id.
    pub(crate) const fn id(&self) -> Window {
        self.id
    }

    /// Returns the monitor this window covers.
    pub(crate) const fn monitor(&self) -> &MonitorInfo {
        &self.monitor
    }

    /// Makes the window visible, once it is in its place.
    pub(super) fn reveal(&self, atoms: &Atoms) {
        let _ = self
            .host
            .delete_property(self.id, atoms._NET_WM_WINDOW_OPACITY);
        let _ = self.host.flush();
    }

    /// Asks the window manager to put the window at the bottom or top of its layer.
    ///
    /// Mutter and Muffin ignore the request (and flag the window as urgent) while the active
    /// window was used more recently than this one, so `time`, the current server time, goes
    /// first. Once the window is mapped the property no longer affects focus.
    pub(super) fn restack(&self, atoms: &Atoms, time: Option<u32>, mode: StackMode) {
        if let Some(time) = time {
            let _ = self.host.change_property32(
                PropMode::REPLACE,
                self.id,
                atoms._NET_WM_USER_TIME,
                AtomEnum::CARDINAL,
                &[time],
            );
        }
        let aux = ConfigureWindowAux::new().stack_mode(mode);
        let _ = self.host.configure_window(self.id, &aux);
        let _ = self.host.flush();
    }

    /// Moves the window to `monitor` after a display change.
    pub(super) fn set_monitor(&mut self, monitor: MonitorInfo) {
        self.monitor = monitor;
        let _ = self.set_size_hints();
        self.place();
    }

    /// Requests the geometry of the current monitor.
    pub(super) fn place(&self) {
        let bounds = self.monitor.bounds;
        let aux = ConfigureWindowAux::new()
            .x(bounds.left)
            .y(bounds.top)
            .width(u32::from(clamp_size(bounds.width())))
            .height(u32::from(clamp_size(bounds.height())));
        let _ = self.host.configure_window(self.id, &aux);
        let _ = self.host.flush();
    }

    /// Returns `true` when the window already covers its monitor exactly.
    pub(super) fn is_in_place(&self, root: Window) -> bool {
        let bounds = self.monitor.bounds;
        let size = self
            .host
            .get_geometry(self.id)
            .ok()
            .and_then(|cookie| cookie.reply().ok());
        let origin = self
            .host
            .translate_coordinates(self.id, root, 0, 0)
            .ok()
            .and_then(|cookie| cookie.reply().ok());
        // A failed query means the window is gone: there is nothing left to move.
        let (Some(size), Some(origin)) = (size, origin) else {
            return true;
        };
        i32::from(origin.dst_x) == bounds.left
            && i32::from(origin.dst_y) == bounds.top
            && u32::from(size.width) == bounds.width()
            && u32::from(size.height) == bounds.height()
    }
}

impl Drop for X11Window {
    fn drop(&mut self) {
        let _ = self.host.destroy_window(self.id);
        let _ = self.host.flush();
    }
}

impl HasWindowHandle for X11Window {
    fn window_handle(&self) -> std::result::Result<WindowHandle<'_>, HandleError> {
        let mut handle =
            XcbWindowHandle::new(NonZeroU32::new(self.id).ok_or(HandleError::Unavailable)?);
        handle.visual_id = NonZeroU32::new(self.visual);
        // SAFETY: the window id stays valid until `self` is dropped, and the returned handle
        // borrows `self`.
        Ok(unsafe { WindowHandle::borrow_raw(RawWindowHandle::Xcb(handle)) })
    }
}

impl HasDisplayHandle for X11Window {
    fn display_handle(&self) -> std::result::Result<DisplayHandle<'_>, HandleError> {
        let connection: NonNull<c_void> = NonNull::new(self.render.conn.get_raw_xcb_connection())
            .ok_or(HandleError::Unavailable)?;
        let handle = XcbDisplayHandle::new(Some(connection), self.render.screen as c_int);
        // SAFETY: `self.render` keeps the `xcb_connection_t` open for as long as `self` lives,
        // and the returned handle borrows `self`.
        Ok(unsafe { DisplayHandle::borrow_raw(RawDisplayHandle::Xcb(handle)) })
    }
}

/// Sets the properties shared by every window of this backend: transparent until revealed, no
/// frame, no taskbar entry, no focus, no input, on every workspace.
fn describe(
    conn: &RustConnection,
    id: Window,
    atoms: &Atoms,
    window_type: u32,
    title: &str,
) -> std::result::Result<(), ConnectionError> {
    let replace = PropMode::REPLACE;
    let class = format!("{WALLPAPER_INSTANCE}\0{WALLPAPER_CLASS}\0");
    let string = u32::from(AtomEnum::STRING);
    for (property, kind, text) in [
        (u32::from(AtomEnum::WM_NAME), string, title),
        (atoms._NET_WM_NAME, atoms.UTF8_STRING, title),
        (u32::from(AtomEnum::WM_CLASS), string, class.as_str()),
    ] {
        conn.change_property8(replace, id, property, kind, text.as_bytes())?;
    }
    let states = [
        atoms._NET_WM_STATE_SKIP_TASKBAR,
        atoms._NET_WM_STATE_SKIP_PAGER,
        atoms._NET_WM_STATE_STICKY,
    ];
    for (property, values) in [
        (atoms._NET_WM_WINDOW_TYPE, &[window_type][..]),
        (atoms._NET_WM_STATE, &states),
        (atoms.WM_PROTOCOLS, &[atoms.WM_DELETE_WINDOW]),
    ] {
        conn.change_property32(replace, id, property, AtomEnum::ATOM, values)?;
    }
    // A user time of 0 tells the window manager not to focus the window when it appears.
    for (property, value) in [
        (atoms._NET_WM_DESKTOP, ALL_DESKTOPS),
        (atoms._NET_WM_PID, std::process::id()),
        (atoms._NET_WM_USER_TIME, 0),
        (atoms._NET_WM_BYPASS_COMPOSITOR, NEVER_BYPASS),
        (atoms._NET_WM_WINDOW_OPACITY, 0),
    ] {
        conn.change_property32(replace, id, property, AtomEnum::CARDINAL, &[value])?;
    }
    // MWM_HINTS_DECORATIONS with no decorations.
    conn.change_property32(
        replace,
        id,
        atoms._MOTIF_WM_HINTS,
        atoms._MOTIF_WM_HINTS,
        &[2, 0, 0, 0, 0],
    )?;
    WmHints {
        input: Some(false),
        ..WmHints::new()
    }
    .set(conn, id)?;
    // An empty input region: every click goes to whatever is around the window.
    conn.shape_rectangles(
        shape::SO::SET,
        shape::SK::INPUT,
        ClipOrdering::UNSORTED,
        id,
        0,
        0,
        &[],
    )?;
    Ok(())
}

/// Returns the X server's clock, which only events carry.
///
/// Uses a connection of its own so that waiting for the event cannot take one of the host's.
pub(super) fn server_time() -> Option<u32> {
    let (conn, screen) = x11rb::connect(None).ok()?;
    let window = conn.generate_id().ok()?;
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        window,
        conn.setup().roots[screen].root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_ONLY,
        x11rb::COPY_FROM_PARENT,
        &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
    )
    .ok()?;
    // An empty append changes nothing but still sends the event.
    conn.change_property8(
        PropMode::APPEND,
        window,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        &[],
    )
    .ok()?;
    conn.flush().ok()?;
    loop {
        if let Event::PropertyNotify(event) = conn.wait_for_event().ok()? {
            return Some(event.time);
        }
    }
}

/// A one-pixel, fully transparent ordinary window, destroyed on drop.
pub(super) struct HelperWindow {
    id: Window,
    conn: Rc<RustConnection>,
}

impl HelperWindow {
    pub(super) fn map(conn: &Rc<RustConnection>, screen: usize, atoms: &Atoms) -> Result<Self> {
        let err = |err: &dyn std::fmt::Display| x11_err("map the helper window", err);
        let screen = &conn.setup().roots[screen];
        let id = conn.generate_id().map_err(|e| err(&e))?;
        conn.create_window(
            screen.root_depth,
            id,
            screen.root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &CreateWindowAux::new(),
        )
        .map_err(|e| err(&e))?;
        let window = Self {
            id,
            conn: Rc::clone(conn),
        };
        describe(
            conn,
            id,
            atoms,
            atoms._NET_WM_WINDOW_TYPE_UTILITY,
            "frame-rust helper",
        )
        .map_err(|e| err(&e))?;
        conn.map_window(id)
            .and_then(|_| conn.flush())
            .map_err(|e| err(&e))?;
        Ok(window)
    }

    pub(super) const fn id(&self) -> Window {
        self.id
    }
}

impl Drop for HelperWindow {
    fn drop(&mut self) {
        let _ = self.conn.destroy_window(self.id);
        let _ = self.conn.flush();
    }
}

/// Clamps a monitor side to what an X11 window can have.
fn clamp_size(value: u32) -> u16 {
    value.clamp(1, u32::from(u16::MAX)) as u16
}

/// Clamps a monitor origin to X11's 16-bit coordinates.
fn clamp_pos(value: i32) -> i16 {
    value.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16
}
