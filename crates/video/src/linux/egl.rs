//! EGL setup on a Wayland surface or an X11 window for the libmpv render API.
//!
//! `libEGL` is loaded at runtime through `khronos-egl` (`dynamic` feature), and
//! `libwayland-egl.so.1` and `libX11.so.6` through `libloading`, so none of their development
//! packages is needed to build. An [`EglWindow`] owns an EGL window surface and an OpenGL context (and a
//! `wl_egl_window` on Wayland); it is created, made current, used and dropped on the render
//! thread only.

use std::ffi::{CStr, c_char, c_int, c_ulong, c_void};
use std::ptr::NonNull;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use khronos_egl as egl;
use libloading::Library;

use crate::error::{Result, VideoError};

/// `EGL_PLATFORM_WAYLAND_KHR` from `EGL_KHR_platform_wayland` / EGL 1.5.
const EGL_PLATFORM_WAYLAND_KHR: egl::Enum = 0x31D8;
/// `EGL_PLATFORM_X11_KHR` from `EGL_KHR_platform_x11` / EGL 1.5.
///
/// The XCB platform would avoid Xlib, but the NVIDIA driver can decline it, and EGL then falls
/// back to Mesa's software renderer without reporting an error.
const EGL_PLATFORM_X11_KHR: egl::Enum = 0x31D5;
/// `EGL_PLATFORM_X11_SCREEN_KHR` from `EGL_KHR_platform_x11`.
const EGL_PLATFORM_X11_SCREEN_KHR: egl::Attrib = 0x31D6;
/// `GL_RENDERER`.
const GL_RENDERER: u32 = 0x1F01;

/// Native window a video is drawn into, as raw handles.
#[derive(Debug, Clone, Copy)]
pub(crate) enum NativeTarget {
    /// `wl_display*` and `wl_surface*` of one Wayland connection.
    Wayland {
        /// `wl_display*`.
        display: NonNull<c_void>,
        /// `wl_surface*`.
        surface: NonNull<c_void>,
    },
    /// An X11 window seen from an `xcb_connection_t*`.
    Xcb {
        /// `xcb_connection_t*` of the window's owner. EGL gets its own Xlib connection to the
        /// same server; this one only tells targets of different hosts apart.
        connection: NonNull<c_void>,
        /// Screen number on that connection.
        screen: c_int,
        /// Window id.
        window: u32,
        /// Visual the window was created with; the EGL config must match it.
        visual: Option<u32>,
    },
}

// SAFETY: The pointers are only handles. Wayland and xcb connections are thread-safe, and
// whoever creates a target guarantees that they outlive its users (see `RenderThread::start`).
unsafe impl Send for NativeTarget {}

impl NativeTarget {
    /// The connection pointer, which identifies the EGL display.
    const fn display_ptr(self) -> *mut c_void {
        match self {
            Self::Wayland { display, .. } => display.as_ptr(),
            Self::Xcb { connection, .. } => connection.as_ptr(),
        }
    }
}

/// `wl_egl_window_create(struct wl_surface*, int, int)`.
type FnWindowCreate = unsafe extern "C" fn(*mut c_void, c_int, c_int) -> *mut c_void;
/// `wl_egl_window_resize(struct wl_egl_window*, int, int, int, int)`.
type FnWindowResize = unsafe extern "C" fn(*mut c_void, c_int, c_int, c_int, c_int);
/// `wl_egl_window_destroy(struct wl_egl_window*)`.
type FnWindowDestroy = unsafe extern "C" fn(*mut c_void);

/// The three `libwayland-egl` entry points this module needs.
struct WaylandEglLib {
    // Keeps the library mapped for the lifetime of the function pointers.
    _lib: Library,
    create: FnWindowCreate,
    resize: FnWindowResize,
    destroy: FnWindowDestroy,
}

impl WaylandEglLib {
    fn load() -> Result<Self> {
        // SAFETY: Loading the system `libwayland-egl`; only plain C functions are resolved.
        let lib = ["libwayland-egl.so.1", "libwayland-egl.so"]
            .iter()
            .find_map(|name| unsafe { Library::new(*name) }.ok())
            .ok_or_else(|| VideoError::Render("libwayland-egl.so.1 could not be loaded".into()))?;
        let missing = |name: &str, err: libloading::Error| {
            VideoError::Render(format!("libwayland-egl is missing `{name}`: {err}"))
        };
        // SAFETY: The signatures match `wayland-egl-core.h`; `lib` is stored next to the pointers.
        unsafe {
            let create = *lib
                .get::<FnWindowCreate>(b"wl_egl_window_create\0")
                .map_err(|e| missing("wl_egl_window_create", e))?;
            let resize = *lib
                .get::<FnWindowResize>(b"wl_egl_window_resize\0")
                .map_err(|e| missing("wl_egl_window_resize", e))?;
            let destroy = *lib
                .get::<FnWindowDestroy>(b"wl_egl_window_destroy\0")
                .map_err(|e| missing("wl_egl_window_destroy", e))?;
            Ok(Self {
                _lib: lib,
                create,
                resize,
                destroy,
            })
        }
    }
}

/// `XErrorHandler`.
type XErrorHandler = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;

/// Xlib's default handler ends the process on any X error, such as a window that went away with
/// its monitor while a frame was being shown.
unsafe extern "C" fn ignore_x_error(_display: *mut c_void, _event: *mut c_void) -> c_int {
    tracing::debug!("ignored an X error on the video connection");
    0
}

/// An Xlib connection to the server in `$DISPLAY`, closed on drop.
struct XlibDisplay {
    raw: NonNull<c_void>,
    close: unsafe extern "C" fn(*mut c_void) -> c_int,
    // Keeps the library mapped for the lifetime of `close`.
    _lib: Library,
}

impl XlibDisplay {
    fn open() -> Result<Self> {
        let missing = |err: libloading::Error| VideoError::Render(format!("libX11: {err}"));
        // SAFETY: Loads the system `libX11`; the signatures below match `Xlib.h`. `XInitThreads`
        // runs before any other Xlib call of this module, because every player has its own thread.
        unsafe {
            let lib = Library::new("libX11.so.6").map_err(missing)?;
            let init_threads = *lib
                .get::<unsafe extern "C" fn() -> c_int>(b"XInitThreads\0")
                .map_err(missing)?;
            let set_error_handler = *lib
                .get::<unsafe extern "C" fn(Option<XErrorHandler>) -> Option<XErrorHandler>>(
                    b"XSetErrorHandler\0",
                )
                .map_err(missing)?;
            let open = *lib
                .get::<unsafe extern "C" fn(*const c_char) -> *mut c_void>(b"XOpenDisplay\0")
                .map_err(missing)?;
            let close = *lib
                .get::<unsafe extern "C" fn(*mut c_void) -> c_int>(b"XCloseDisplay\0")
                .map_err(missing)?;
            init_threads();
            set_error_handler(Some(ignore_x_error));
            let raw = NonNull::new(open(std::ptr::null()))
                .ok_or_else(|| VideoError::Render("cannot open the X display".into()))?;
            Ok(Self {
                raw,
                close,
                _lib: lib,
            })
        }
    }
}

impl Drop for XlibDisplay {
    fn drop(&mut self) {
        // SAFETY: `raw` is the live display owned by `self`; EGL was terminated on it before.
        unsafe { (self.close)(self.raw.as_ptr()) };
    }
}

/// The `EGLDisplay` of one native connection, shared by every [`EglWindow`] on that connection.
///
/// EGL hands out one display handle per native display, and `eglTerminate` invalidates it for
/// everyone, so it is reference counted: the last window to go away terminates it.
struct SharedDisplay {
    egl: egl::DynamicInstance<egl::EGL1_5>,
    display: egl::Display,
    /// The connection pointer this display was created for (the registry key).
    key: usize,
    /// The connection EGL uses on X11. Closed after `Drop::drop` terminated the EGL display.
    xlib: Option<XlibDisplay>,
}

// SAFETY: EGL entry points and `EGLDisplay` handles are process-global and thread-safe per the
// EGL specification; the dynamically loaded function table is immutable.
unsafe impl Send for SharedDisplay {}
// SAFETY: See above; all access goes through thread-safe EGL calls.
unsafe impl Sync for SharedDisplay {}

/// Live shared displays by connection pointer. The mutex also serializes creation against the
/// final `eglTerminate`, so a display is never terminated under a new user.
static DISPLAYS: Mutex<Vec<(usize, Weak<SharedDisplay>)>> = Mutex::new(Vec::new());

impl SharedDisplay {
    /// Returns the shared display for `target`'s connection, creating and initializing it if
    /// needed.
    ///
    /// # Safety
    ///
    /// The connection in `target` must be live.
    unsafe fn acquire(target: NativeTarget) -> Result<Arc<Self>> {
        let key = target.display_ptr() as usize;
        let mut registry = DISPLAYS.lock().unwrap_or_else(PoisonError::into_inner);
        registry.retain(|(_, weak)| weak.strong_count() > 0);
        if let Some(shared) = registry
            .iter()
            .find(|(k, _)| *k == key)
            .and_then(|(_, weak)| weak.upgrade())
        {
            return Ok(shared);
        }
        let render_err =
            |what: &str, err: &dyn std::fmt::Display| VideoError::Render(format!("{what}: {err}"));
        // SAFETY: Loads the system libEGL; the instance is stored in the returned value.
        let egl = unsafe { egl::DynamicInstance::<egl::EGL1_5>::load_required() }
            .map_err(|e| render_err("libEGL could not be loaded", &e))?;
        let xlib = match target {
            NativeTarget::Wayland { .. } => None,
            NativeTarget::Xcb { .. } => Some(XlibDisplay::open()?),
        };
        let native = xlib
            .as_ref()
            .map_or(target.display_ptr(), |xlib| xlib.raw.as_ptr());
        let (platform, attributes) = match target {
            NativeTarget::Wayland { .. } => (EGL_PLATFORM_WAYLAND_KHR, vec![egl::ATTRIB_NONE]),
            NativeTarget::Xcb { screen, .. } => (
                EGL_PLATFORM_X11_KHR,
                vec![
                    EGL_PLATFORM_X11_SCREEN_KHR,
                    screen as egl::Attrib,
                    egl::ATTRIB_NONE,
                ],
            ),
        };
        // SAFETY: `native` is a live connection of the kind `platform` names: the caller's on
        // Wayland, the one just opened on X11.
        let display = unsafe { egl.get_platform_display(platform, native, &attributes) }
            .map_err(|e| render_err("eglGetPlatformDisplay", &e))?;
        egl.initialize(display)
            .map_err(|e| render_err("eglInitialize", &e))?;
        let shared = Arc::new(Self {
            egl,
            display,
            key,
            xlib,
        });
        registry.push((key, Arc::downgrade(&shared)));
        Ok(shared)
    }
}

impl Drop for SharedDisplay {
    fn drop(&mut self) {
        let mut registry = DISPLAYS.lock().unwrap_or_else(PoisonError::into_inner);
        // A new user may have registered the same display while this drop waited for the lock:
        // then the display must stay initialized. On X11 every value has its own connection, and
        // so its own display.
        if self.xlib.is_none()
            && registry
                .iter()
                .any(|(k, weak)| *k == self.key && weak.strong_count() > 0)
        {
            return;
        }
        registry.retain(|(k, _)| *k != self.key);
        let _ = self.egl.terminate(self.display);
    }
}

/// The `wl_egl_window` between a `wl_surface` and its EGL surface.
struct WaylandEglWindow {
    raw: NonNull<c_void>,
    lib: WaylandEglLib,
}

impl WaylandEglWindow {
    /// # Safety
    ///
    /// `surface` must be a live `wl_surface*` that outlives the returned value.
    unsafe fn create(surface: NonNull<c_void>, width: u32, height: u32) -> Result<Self> {
        let lib = WaylandEglLib::load()?;
        // SAFETY: Caller guarantees `surface` is a live `wl_surface*`.
        let raw = unsafe {
            (lib.create)(
                surface.as_ptr(),
                width.max(1) as c_int,
                height.max(1) as c_int,
            )
        };
        let raw = NonNull::new(raw)
            .ok_or_else(|| VideoError::Render("wl_egl_window_create returned null".into()))?;
        Ok(Self { raw, lib })
    }

    fn resize(&self, width: u32, height: u32) {
        // SAFETY: `raw` is the live `wl_egl_window*` owned by `self`.
        unsafe {
            (self.lib.resize)(
                self.raw.as_ptr(),
                width.max(1) as c_int,
                height.max(1) as c_int,
                0,
                0,
            );
        }
    }
}

impl Drop for WaylandEglWindow {
    fn drop(&mut self) {
        // SAFETY: `raw` is owned by `self`; its EGL surface was destroyed before it.
        unsafe { (self.lib.destroy)(self.raw.as_ptr()) };
    }
}

/// Picks an OpenGL window config with 8-bit colour. On X11 it must use the window's own visual,
/// or creating the surface fails with `EGL_BAD_MATCH`.
fn choose_config(
    egl: &egl::DynamicInstance<egl::EGL1_5>,
    display: egl::Display,
    visual: Option<u32>,
) -> Result<egl::Config> {
    let render_err = |e: egl::Error| VideoError::Render(format!("eglChooseConfig: {e}"));
    let attributes = [
        egl::SURFACE_TYPE,
        egl::WINDOW_BIT,
        egl::RENDERABLE_TYPE,
        egl::OPENGL_BIT,
        egl::RED_SIZE,
        8,
        egl::GREEN_SIZE,
        8,
        egl::BLUE_SIZE,
        8,
        egl::NONE,
    ];
    let count = egl
        .matching_config_count(display, &attributes)
        .map_err(render_err)?;
    let mut configs = Vec::with_capacity(count);
    egl.choose_config(display, &attributes, &mut configs)
        .map_err(render_err)?;
    configs
        .into_iter()
        .find(|config| {
            visual.is_none_or(|visual| {
                egl.get_config_attrib(display, *config, egl::NATIVE_VISUAL_ID)
                    .is_ok_and(|id| id as u32 == visual)
            })
        })
        .ok_or_else(|| VideoError::Render("no matching EGL config".into()))
}

/// An EGL window surface plus OpenGL context on a wallpaper window.
///
/// Not `Send`: it must stay on the thread that creates and uses it.
pub(crate) struct EglWindow {
    context: egl::Context,
    surface: egl::Surface,
    /// Present on Wayland only; X11 surfaces follow the size of their window. Dropped after the
    /// explicit teardown in `Drop::drop`.
    wayland: Option<WaylandEglWindow>,
    // Last field: dropped after the explicit teardown in `Drop::drop`.
    shared: Arc<SharedDisplay>,
}

impl EglWindow {
    /// Creates the EGL objects for `target` at `width` x `height` pixels (clamped to 1).
    ///
    /// # Safety
    ///
    /// The handles in `target` must be valid, belong to the same connection, and stay valid until
    /// the returned value is dropped.
    pub(crate) unsafe fn create(target: NativeTarget, width: u32, height: u32) -> Result<Self> {
        let render_err =
            |what: &str, err: &dyn std::fmt::Display| VideoError::Render(format!("{what}: {err}"));
        // SAFETY: Caller guarantees the connection is live.
        let shared = unsafe { SharedDisplay::acquire(target) }?;
        let egl = &shared.egl;
        let display = shared.display;
        egl.bind_api(egl::OPENGL_API)
            .map_err(|e| render_err("eglBindAPI(OpenGL)", &e))?;
        let visual = match target {
            NativeTarget::Wayland { .. } => None,
            NativeTarget::Xcb { visual, .. } => visual,
        };
        let config = choose_config(egl, display, visual)?;
        // Create the native part before any EGL object, so a missing library leaks nothing.
        let wayland = match target {
            NativeTarget::Wayland { surface, .. } => {
                // SAFETY: Caller guarantees `surface` is a live `wl_surface*` outliving this value.
                Some(unsafe { WaylandEglWindow::create(surface, width, height) }?)
            }
            NativeTarget::Xcb { .. } => None,
        };
        let context = egl
            .create_context(display, config, None, &[egl::NONE])
            .map_err(|e| render_err("eglCreateContext", &e))?;

        // The X11 platform takes a pointer to the Xlib `Window`, read during the call.
        let mut x11_window: c_ulong = match target {
            NativeTarget::Wayland { .. } => 0,
            NativeTarget::Xcb { window, .. } => window.into(),
        };
        let native = wayland.as_ref().map_or_else(
            || std::ptr::from_mut(&mut x11_window).cast::<c_void>(),
            |window| window.raw.as_ptr(),
        );
        // SAFETY: `native` is a live native window of the platform `display` belongs to.
        let surface = unsafe {
            egl.create_platform_window_surface(display, config, native, &[egl::ATTRIB_NONE])
        }
        .map_err(|e| {
            let _ = egl.destroy_context(display, context);
            render_err("eglCreatePlatformWindowSurface", &e)
        })?;
        Ok(Self {
            context,
            surface,
            wayland,
            shared,
        })
    }

    /// Makes the context current on the calling thread and sets swap interval 0.
    ///
    /// Interval 1 would pace `eglSwapBuffers` by the compositor's frame callbacks, but GNOME stops
    /// sending them while the surface is not shown (for example in the Activities overview), so
    /// the swap would block the render thread and make shutdown hang. mpv already schedules a
    /// frame only when one is due, so an unthrottled swap costs one commit per video frame.
    pub(crate) fn make_current(&self) -> Result<()> {
        self.shared
            .egl
            .make_current(
                self.shared.display,
                Some(self.surface),
                Some(self.surface),
                Some(self.context),
            )
            .map_err(|e| VideoError::Render(format!("eglMakeCurrent: {e}")))?;
        if let Err(err) = self.shared.egl.swap_interval(self.shared.display, 0) {
            tracing::warn!(error = %err, "eglSwapInterval(0) failed; swaps may block while hidden");
        }
        match self.renderer() {
            Some(name) if name.contains("llvmpipe") || name.contains("softpipe") => {
                tracing::warn!(renderer = %name, "no GPU for video; OpenGL runs on the CPU");
            }
            name => tracing::info!(renderer = ?name, "video OpenGL renderer"),
        }
        Ok(())
    }

    /// `GL_RENDERER` of the current context.
    fn renderer(&self) -> Option<String> {
        let get_string = NonNull::new(self.proc_address("glGetString"))?;
        // SAFETY: `glGetString` has this signature, the context is current on this thread, and
        // the returned string is static and NUL-terminated (or null).
        unsafe {
            let get_string: unsafe extern "C" fn(u32) -> *const c_char =
                std::mem::transmute(get_string.as_ptr());
            let name = get_string(GL_RENDERER);
            (!name.is_null()).then(|| CStr::from_ptr(name).to_string_lossy().into_owned())
        }
    }

    /// The Xlib `Display*` EGL uses, on X11.
    pub(crate) fn xlib_display(&self) -> Option<NonNull<c_void>> {
        self.shared.xlib.as_ref().map(|xlib| xlib.raw)
    }

    /// Presents the back buffer (does not wait for the compositor with swap interval 0).
    pub(crate) fn swap(&self) -> Result<()> {
        self.shared
            .egl
            .swap_buffers(self.shared.display, self.surface)
            .map_err(|e| VideoError::Render(format!("eglSwapBuffers: {e}")))
    }

    /// Resizes the native window; EGL picks the new size up on the next swap. X11 surfaces follow
    /// their window by themselves.
    pub(crate) fn resize(&self, width: u32, height: u32) {
        if let Some(window) = &self.wayland {
            window.resize(width, height);
        }
    }

    /// Resolves an OpenGL function through `eglGetProcAddress`; null when unknown.
    pub(crate) fn proc_address(&self, name: &str) -> *mut c_void {
        self.shared
            .egl
            .get_proc_address(name)
            .map_or(std::ptr::null_mut(), |f| f as *mut c_void)
    }
}

impl Drop for EglWindow {
    fn drop(&mut self) {
        let egl = &self.shared.egl;
        let display = self.shared.display;
        let _ = egl.make_current(display, None, None, None);
        let _ = egl.destroy_surface(display, self.surface);
        let _ = egl.destroy_context(display, self.context);
        // Now that the EGL surface is gone, the `wl_egl_window` field can go too. The display itself is terminated by `SharedDisplay::drop` when the last window is gone.
    }
}
