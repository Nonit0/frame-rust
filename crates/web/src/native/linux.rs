//! WebKitGTK specifics: GTK start-up, the X11 parent window and the GTK event loop.

use std::cell::Cell;
use std::ffi::c_ulong;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gtk::glib;
use raw_window_handle::{
    HandleError, HasWindowHandle, RawWindowHandle, WindowHandle, XlibWindowHandle,
};
use wry::{WebView, WebViewBuilder};

/// An X11 window id in the only form `wry` accepts for child web views.
struct XlibParent(XlibWindowHandle);

impl HasWindowHandle for XlibParent {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        // SAFETY: An Xlib handle is a plain window id. A stale one makes X requests fail; it
        // cannot make the borrow unsound.
        Ok(unsafe { WindowHandle::borrow_raw(RawWindowHandle::Xlib(self.0)) })
    }
}

/// Starts GTK, which must happen before the first web context.
pub(crate) fn init() -> Result<(), String> {
    if gtk::is_initialized() {
        return Ok(());
    }
    gtk::gdk::set_allowed_backends("x11");
    gtk::init().map_err(|err| format!("cannot start GTK: {err}"))
}

/// Creates the web view as a child of the X11 window behind `parent`.
pub(crate) fn build<W: HasWindowHandle>(
    builder: WebViewBuilder<'_>,
    parent: &W,
    _devtools: bool,
) -> wry::Result<WebView> {
    let window = match parent.window_handle()?.as_raw() {
        RawWindowHandle::Xcb(handle) => c_ulong::from(handle.window.get()),
        RawWindowHandle::Xlib(handle) => handle.window,
        // Wayland has no windows inside windows of another toolkit.
        _ => return Err(wry::Error::UnsupportedWindowHandle),
    };
    builder.build_as_child(&XlibParent(XlibWindowHandle::new(window)))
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
pub(crate) struct NativeInput;

impl NativeInput {
    pub(crate) fn new<W: HasWindowHandle>(_parent: &W) -> Self {
        Self
    }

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
