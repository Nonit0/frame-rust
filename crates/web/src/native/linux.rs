//! WebKitGTK specifics: GTK start-up, the parent window and the GTK event loop.

use std::cell::Cell;
use std::ffi::{c_char, c_int, c_ulong};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gtk::glib;
use gtk::prelude::*;
use raw_window_handle::{
    HandleError, HasWindowHandle, RawWindowHandle, WindowHandle, XlibWindowHandle,
};
use wry::{WebView, WebViewBuilder, WebViewBuilderExtUnix};

use crate::host::WaylandPlacement;

/// An X11 window id in the only form `wry` accepts for child web views.
struct XlibParent(XlibWindowHandle);

impl HasWindowHandle for XlibParent {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        // SAFETY: An Xlib handle is a plain window id. A stale one makes X requests fail; it
        // cannot make the borrow unsound.
        Ok(unsafe { WindowHandle::borrow_raw(RawWindowHandle::Xlib(self.0)) })
    }
}

/// Name the GNOME Shell extension looks for; the desktop host uses the same.
const WALLPAPER_APP_ID: &str = "io.github.frame_rust.Wallpaper";
/// Title prefix of wallpaper windows; the connector name follows.
const TITLE_PREFIX: &str = "frame-rust-wallpaper@";

fn is_wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|name| !name.is_empty())
}

/// Starts GTK, which must happen before the first web context.
pub(crate) fn init() -> Result<(), String> {
    if gtk::is_initialized() {
        return Ok(());
    }
    if is_wayland() {
        // GTK sends the program name as the application id.
        glib::set_prgname(Some(WALLPAPER_APP_ID));
        gtk::gdk::set_allowed_backends("wayland");
    } else {
        gtk::gdk::set_allowed_backends("x11");
    }
    gtk::init().map_err(|err| format!("cannot start GTK: {err}"))
}

/// Creates the web view: a child of the X11 window behind `parent`, or in a window of its own on
/// Wayland.
pub(crate) fn build<W: HasWindowHandle>(
    builder: WebViewBuilder<'_>,
    parent: &W,
    wayland: Option<&WaylandPlacement>,
    _devtools: bool,
) -> wry::Result<(WebView, NativeInput)> {
    // The desktop has its own context menu; a wallpaper should not add a browser one.
    let builder = builder.with_initialization_script(
        "addEventListener('contextmenu', e => e.preventDefault(), true);",
    );
    if let Some(placement) = wayland {
        let window = wallpaper_window(placement).map_err(|err| {
            tracing::error!(error = %err, "cannot place the web wallpaper");
            wry::Error::Io(std::io::Error::other(err))
        })?;
        let webview = builder.build_gtk(&window.0)?;
        window.0.show_all();
        return Ok((
            webview,
            NativeInput {
                _window: Some(window),
            },
        ));
    }
    let window = match parent.window_handle()?.as_raw() {
        RawWindowHandle::Xcb(handle) => c_ulong::from(handle.window.get()),
        RawWindowHandle::Xlib(handle) => handle.window,
        _ => return Err(wry::Error::UnsupportedWindowHandle),
    };
    let webview = builder.build_as_child(&XlibParent(XlibWindowHandle::new(window)))?;
    Ok((webview, NativeInput { _window: None }))
}

/// Destroys the GTK window with the web view.
struct WallpaperWindow(gtk::Window);

impl Drop for WallpaperWindow {
    fn drop(&mut self) {
        // SAFETY: Nothing else keeps using the window; the web view is dropped before it.
        unsafe { self.0.destroy() };
        while gtk::events_pending() {
            gtk::main_iteration_do(false);
        }
    }
}

fn wallpaper_window(placement: &WaylandPlacement) -> Result<WallpaperWindow, String> {
    let window = gtk::Window::new(gtk::WindowType::Toplevel);
    let title = format!("{TITLE_PREFIX}{}", placement.monitor);
    window.set_title(&title);
    window.set_decorated(false);
    window.set_accept_focus(false);
    window.set_default_size(placement.size.0 as i32, placement.size.1 as i32);
    if placement.layer_shell {
        LayerShell::load()?.place(&window, placement)?;
    }
    Ok(WallpaperWindow(window))
}

type WindowFn = unsafe extern "C" fn(*mut gtk::ffi::GtkWindow);
type WindowIntFn = unsafe extern "C" fn(*mut gtk::ffi::GtkWindow, c_int);

/// The part of `gtk-layer-shell` used here. It is loaded at run time, so that desktops without
/// layer shell do not need the library.
struct LayerShell(libloading::Library);

impl LayerShell {
    fn load() -> Result<Self, String> {
        // SAFETY: `gtk-layer-shell` has no initialization code with preconditions.
        unsafe { libloading::Library::new("libgtk-layer-shell.so.0") }
            .map(Self)
            .map_err(|err| format!("web wallpapers on this desktop need gtk-layer-shell: {err}"))
    }

    /// Turns `window` into a background surface covering its monitor. It must not be shown yet.
    fn place(self, window: &gtk::Window, placement: &WaylandPlacement) -> Result<(), String> {
        const LAYER_BACKGROUND: c_int = 0;
        const LAYER_BOTTOM: c_int = 1;
        const EDGES: std::ops::Range<c_int> = 0..4;
        let monitor = monitor_at(placement);
        let raw = window.as_ptr();
        // SAFETY: The signatures match `gtk-layer-shell.h` (stable since 0.1, `namespace` takes a C
        // string that is copied). `raw` is a live, unmapped GTK window and GTK runs on this thread.
        let placed = unsafe {
            (|| -> Result<(), libloading::Error> {
                let init: libloading::Symbol<'_, WindowFn> =
                    self.0.get(b"gtk_layer_init_for_window\0")?;
                let namespace: libloading::Symbol<
                    '_,
                    unsafe extern "C" fn(*mut gtk::ffi::GtkWindow, *const c_char),
                > = self.0.get(b"gtk_layer_set_namespace\0")?;
                let layer: libloading::Symbol<'_, WindowIntFn> =
                    self.0.get(b"gtk_layer_set_layer\0")?;
                let zone: libloading::Symbol<'_, WindowIntFn> =
                    self.0.get(b"gtk_layer_set_exclusive_zone\0")?;
                let anchor: libloading::Symbol<
                    '_,
                    unsafe extern "C" fn(*mut gtk::ffi::GtkWindow, c_int, c_int),
                > = self.0.get(b"gtk_layer_set_anchor\0")?;
                let on: libloading::Symbol<
                    '_,
                    unsafe extern "C" fn(*mut gtk::ffi::GtkWindow, *mut gtk::gdk::ffi::GdkMonitor),
                > = self.0.get(b"gtk_layer_set_monitor\0")?;
                init(raw);
                namespace(raw, c"frame-rust-wallpaper".as_ptr());
                layer(
                    raw,
                    if placement.above_background {
                        LAYER_BOTTOM
                    } else {
                        LAYER_BACKGROUND
                    },
                );
                zone(raw, -1);
                for edge in EDGES {
                    anchor(raw, edge, 1);
                }
                if let Some(monitor) = &monitor {
                    on(raw, monitor.as_ptr());
                }
                Ok(())
            })()
        };
        // GTK keeps pointers into the library for as long as the window lives.
        std::mem::forget(self.0);
        placed.map_err(|err| format!("gtk-layer-shell is not usable: {err}"))
    }
}

/// GDK knows no connector names on Wayland, but the same logical positions.
fn monitor_at(placement: &WaylandPlacement) -> Option<gtk::gdk::Monitor> {
    let display = gtk::gdk::Display::default()?;
    (0..display.n_monitors())
        .filter_map(|index| display.monitor(index))
        .find(|monitor| {
            let area = monitor.geometry();
            (area.x(), area.y()) == placement.origin
        })
}

/// WebKitGTK has no memory target.
pub(crate) fn set_low_memory(_webview: &WebView, _low: bool) {}

/// Runs the GTK main loop, which draws the page and delivers its messages, for `timeout`.
pub fn run_events_for(timeout: Duration) {
    let context = glib::MainContext::default();
    let deadline = Instant::now() + timeout;
    let expired = Rc::new(Cell::new(false));
    let flag = Rc::clone(&expired);
    let timer = glib::timeout_add_local_once(timeout, move || flag.set(true));
    while !expired.get() && Instant::now() < deadline {
        context.iteration(true);
    }
    if !expired.get() {
        timer.remove();
    }
}

/// Mouse input always goes through the JavaScript bridge, which cannot reach into cross-origin
/// iframes.
///
/// On Wayland the page has its own window and gets the real pointer events; this owns that window.
pub(crate) struct NativeInput {
    _window: Option<WallpaperWindow>,
}

impl NativeInput {
    #[expect(clippy::unused_self, reason = "same interface as on Windows")]
    pub(crate) const fn refresh(&self) {}

    #[expect(clippy::unused_self, reason = "same interface as on Windows")]
    pub(crate) const fn mouse_move(&self, _: &WebView, _: i32, _: i32, _: bool) -> bool {
        false
    }

    #[expect(clippy::unused_self, reason = "same interface as on Windows")]
    pub(crate) const fn mouse_button(&self, _: &WebView, _: i32, _: i32, _: bool) -> bool {
        false
    }
}
