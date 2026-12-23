//! Clean, MIT/Apache-licensed thin dynamic FFI loader for `libmpv` API v2.x
//! via `libloading` (zero static LGPL/GPL linking).
//!
//! All function signatures and enum values match upstream `include/mpv/client.h`
//! ABI v2.x.

use std::ffi::{CStr, CString, c_char, c_double, c_int, c_ulong, c_void};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use libloading::Library;

use crate::error::{Result, VideoError};

/// Opaque `mpv_handle` C struct.
#[repr(C)]
pub struct RawMpvHandle {
    _private: [u8; 0],
}

/// `mpv_format` enum values from `include/mpv/client.h`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum MpvFormat {
    /// Invalid/none (`0`).
    None = 0,
    /// `char*` UTF-8 string (`1`).
    String = 1,
    /// OSD-formatted string (`2`).
    OsdString = 2,
    /// `int` boolean `0` or `1` (`3`).
    Flag = 3,
    /// `int64_t` signed 64-bit integer (`4`).
    Int64 = 4,
    /// `double` 64-bit float (`5`).
    Double = 5,
}

/// `mpv_event_id` subset used for non-blocking event draining.
pub const MPV_EVENT_NONE: c_int = 0;
/// Player shutdown event (`mpv_event_id::MPV_EVENT_SHUTDOWN`).
pub const MPV_EVENT_SHUTDOWN: c_int = 1;
/// Log message event (`mpv_event_id::MPV_EVENT_LOG_MESSAGE`).
pub const MPV_EVENT_LOG_MESSAGE: c_int = 2;
/// File load started (`mpv_event_id::MPV_EVENT_START_FILE`).
pub const MPV_EVENT_START_FILE: c_int = 6;
/// File playback ended (`mpv_event_id::MPV_EVENT_END_FILE`).
pub const MPV_EVENT_END_FILE: c_int = 7;
/// File loaded and ready for playback (`mpv_event_id::MPV_EVENT_FILE_LOADED`).
pub const MPV_EVENT_FILE_LOADED: c_int = 8;

/// Playback resumed after a seek or load (`mpv_event_id::MPV_EVENT_PLAYBACK_RESTART`).
pub const MPV_EVENT_PLAYBACK_RESTART: c_int = 21;

/// `mpv_end_file_reason` values from `include/mpv/client.h`.
pub const MPV_END_FILE_REASON_EOF: c_int = 0;
/// Playback stopped by command (`mpv_end_file_reason::MPV_END_FILE_REASON_STOP`).
pub const MPV_END_FILE_REASON_STOP: c_int = 2;
/// Player exiting (`mpv_end_file_reason::MPV_END_FILE_REASON_QUIT`).
pub const MPV_END_FILE_REASON_QUIT: c_int = 3;
/// Playback failed due to an error (`mpv_end_file_reason::MPV_END_FILE_REASON_ERROR`).
pub const MPV_END_FILE_REASON_ERROR: c_int = 4;
/// Redirected to another playlist entry (`mpv_end_file_reason::MPV_END_FILE_REASON_REDIRECT`).
pub const MPV_END_FILE_REASON_REDIRECT: c_int = 5;

/// `struct mpv_event_end_file` layout from `include/mpv/client.h` (ABI v2.x).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct MpvEventEndFile {
    /// End reason (`MPV_END_FILE_REASON_*`).
    pub reason: c_int,
    /// Associated mpv error code (negative on failure when `reason == ERROR`).
    pub error: c_int,
    /// Entry ID of the ended playlist item.
    pub playlist_entry_id: i64,
    /// Entry ID of the inserted redirect item (if any).
    pub playlist_insert_id: i64,
    /// Number of inserted playlist items.
    pub playlist_insert_num_entries: c_int,
}

/// High-level decoded `libmpv` event returned by [`MpvHandle::drain_events_detailed`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpvEventKind {
    /// `MPV_EVENT_SHUTDOWN`.
    Shutdown,
    /// `MPV_EVENT_START_FILE`.
    StartFile,
    /// `MPV_EVENT_FILE_LOADED`.
    FileLoaded,
    /// `MPV_EVENT_PLAYBACK_RESTART`.
    PlaybackRestart,
    /// `MPV_EVENT_END_FILE` with `reason` and `error` copied out safely.
    EndFile {
        /// `MPV_END_FILE_REASON_*`.
        reason: i32,
        /// Negative `mpv_error` code when `reason == MPV_END_FILE_REASON_ERROR`.
        error: i32,
    },
}

/// `struct mpv_event` layout from `include/mpv/client.h`.
#[repr(C)]
#[derive(Debug)]
pub struct MpvEvent {
    /// Event identifier (`mpv_event_id`).
    pub event_id: c_int,
    /// Associated mpv error code (for async replies).
    pub error: c_int,
    /// Request user data.
    pub reply_userdata: u64,
    /// Event-specific payload pointer.
    pub data: *mut c_void,
}

type FnClientApiVersion = unsafe extern "C" fn() -> c_ulong;
type FnCreate = unsafe extern "C" fn() -> *mut RawMpvHandle;
type FnInitialize = unsafe extern "C" fn(*mut RawMpvHandle) -> c_int;
type FnTerminateDestroy = unsafe extern "C" fn(*mut RawMpvHandle);
type FnSetOption =
    unsafe extern "C" fn(*mut RawMpvHandle, *const c_char, c_int, *mut c_void) -> c_int;
type FnSetOptionString =
    unsafe extern "C" fn(*mut RawMpvHandle, *const c_char, *const c_char) -> c_int;
type FnSetProperty =
    unsafe extern "C" fn(*mut RawMpvHandle, *const c_char, c_int, *mut c_void) -> c_int;
type FnSetPropertyString =
    unsafe extern "C" fn(*mut RawMpvHandle, *const c_char, *const c_char) -> c_int;
type FnGetProperty =
    unsafe extern "C" fn(*mut RawMpvHandle, *const c_char, c_int, *mut c_void) -> c_int;
type FnCommand = unsafe extern "C" fn(*mut RawMpvHandle, *const *const c_char) -> c_int;
type FnWaitEvent = unsafe extern "C" fn(*mut RawMpvHandle, c_double) -> *const MpvEvent;
type FnErrorString = unsafe extern "C" fn(c_int) -> *const c_char;
type FnFree = unsafe extern "C" fn(*mut c_void);

/// Opaque `mpv_render_context` C struct (`include/mpv/render.h`).
#[cfg(target_os = "linux")]
#[repr(C)]
pub struct RawRenderContext {
    _private: [u8; 0],
}

/// `enum mpv_render_param_type` values from `render.h` (only those used here).
#[cfg(target_os = "linux")]
pub mod render_param {
    use std::ffi::c_int;

    /// `MPV_RENDER_PARAM_INVALID`: terminates a parameter array.
    pub const INVALID: c_int = 0;
    /// `MPV_RENDER_PARAM_API_TYPE`: `char*`, e.g. [`super::RENDER_API_TYPE_OPENGL`].
    pub const API_TYPE: c_int = 1;
    /// `MPV_RENDER_PARAM_OPENGL_INIT_PARAMS`: `mpv_opengl_init_params*`.
    pub const OPENGL_INIT_PARAMS: c_int = 2;
    /// `MPV_RENDER_PARAM_OPENGL_FBO`: `mpv_opengl_fbo*`.
    pub const OPENGL_FBO: c_int = 3;
    /// `MPV_RENDER_PARAM_FLIP_Y`: `int*`.
    pub const FLIP_Y: c_int = 4;
    /// `MPV_RENDER_PARAM_X11_DISPLAY`: `Display*`.
    pub const X11_DISPLAY: c_int = 8;
    /// `MPV_RENDER_PARAM_WL_DISPLAY`: `struct wl_display*`.
    pub const WL_DISPLAY: c_int = 9;
    /// `MPV_RENDER_PARAM_SW_SIZE`: `int[2]`.
    pub const SW_SIZE: c_int = 17;
    /// `MPV_RENDER_PARAM_SW_FORMAT`: `char*`, e.g. `rgb0`.
    pub const SW_FORMAT: c_int = 18;
    /// `MPV_RENDER_PARAM_SW_STRIDE`: `size_t*`.
    pub const SW_STRIDE: c_int = 19;
    /// `MPV_RENDER_PARAM_SW_POINTER`: `void*` to the first pixel.
    pub const SW_POINTER: c_int = 20;
}

/// `MPV_RENDER_API_TYPE_OPENGL` (`"opengl"`), NUL-terminated for C.
#[cfg(target_os = "linux")]
pub const RENDER_API_TYPE_OPENGL: &[u8] = b"opengl\0";

/// `MPV_RENDER_API_TYPE_SW` (`"sw"`), NUL-terminated for C.
#[cfg(target_os = "linux")]
pub const RENDER_API_TYPE_SW: &[u8] = b"sw\0";

/// `MPV_RENDER_UPDATE_FRAME`: a new video frame must be rendered.
#[cfg(target_os = "linux")]
pub const MPV_RENDER_UPDATE_FRAME: u64 = 1;

/// `struct mpv_render_param`: one `(type, data)` entry of a parameter array.
#[cfg(target_os = "linux")]
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct MpvRenderParam {
    /// `enum mpv_render_param_type` value (see [`render_param`]).
    pub kind: c_int,
    /// Type-specific payload pointer.
    pub data: *mut c_void,
}

/// Callback type of `mpv_opengl_init_params::get_proc_address`.
#[cfg(target_os = "linux")]
pub type GetProcAddressFn = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void;

/// `struct mpv_opengl_init_params`.
#[cfg(target_os = "linux")]
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct MpvOpenglInitParams {
    /// Resolves OpenGL function names; called on the thread creating the render context.
    pub get_proc_address: GetProcAddressFn,
    /// Opaque pointer passed as the first argument of `get_proc_address`.
    pub get_proc_address_ctx: *mut c_void,
}

/// `struct mpv_opengl_fbo`.
#[cfg(target_os = "linux")]
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct MpvOpenglFbo {
    /// Framebuffer object name (`0` renders into the default framebuffer).
    pub fbo: c_int,
    /// Framebuffer width in pixels.
    pub w: c_int,
    /// Framebuffer height in pixels.
    pub h: c_int,
    /// Internal texture format; `0` lets mpv assume a default.
    pub internal_format: c_int,
}

/// Update callback of `mpv_render_context_set_update_callback`. It may be called from any mpv
/// thread and must only signal; calling back into mpv from it is forbidden.
#[cfg(target_os = "linux")]
pub type RenderUpdateFn = unsafe extern "C" fn(*mut c_void);

/// Names of the render-API symbols resolved (optionally) from `libmpv`, in resolution order.
#[cfg(target_os = "linux")]
pub const RENDER_API_SYMBOLS: [&str; 5] = [
    "mpv_render_context_create",
    "mpv_render_context_set_update_callback",
    "mpv_render_context_update",
    "mpv_render_context_render",
    "mpv_render_context_free",
];

/// Resolved `mpv_render_context_*` entry points (`include/mpv/render.h`).
#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
pub struct RenderApi {
    /// `mpv_render_context_create`.
    pub create: unsafe extern "C" fn(
        *mut *mut RawRenderContext,
        *mut RawMpvHandle,
        *mut MpvRenderParam,
    ) -> c_int,
    /// `mpv_render_context_set_update_callback`.
    pub set_update_callback:
        unsafe extern "C" fn(*mut RawRenderContext, Option<RenderUpdateFn>, *mut c_void),
    /// `mpv_render_context_update`: returns `mpv_render_update_flag` bits.
    pub update: unsafe extern "C" fn(*mut RawRenderContext) -> u64,
    /// `mpv_render_context_render`.
    pub render: unsafe extern "C" fn(*mut RawRenderContext, *mut MpvRenderParam) -> c_int,
    /// `mpv_render_context_free`.
    pub free: unsafe extern "C" fn(*mut RawRenderContext),
}

/// Dynamically loaded `libmpv` shared library (`libmpv-2.dll` / `mpv-2.dll`) with
/// resolved C API v2.x function pointers.
pub struct MpvLibrary {
    // Kept alive for the lifetime of all resolved function pointers and `MpvHandle`s.
    _lib: Library,
    loaded_path: PathBuf,
    api_major: u64,
    api_minor: u64,
    fn_create: FnCreate,
    fn_initialize: FnInitialize,
    fn_terminate_destroy: FnTerminateDestroy,
    fn_set_option: FnSetOption,
    fn_set_option_string: FnSetOptionString,
    fn_set_property: FnSetProperty,
    fn_set_property_string: FnSetPropertyString,
    fn_get_property: FnGetProperty,
    fn_command: FnCommand,
    fn_wait_event: FnWaitEvent,
    fn_error_string: FnErrorString,
    fn_free: FnFree,
    /// Render API entry points; `None` when this `libmpv` build does not export all of them.
    #[cfg(target_os = "linux")]
    render_api: Option<RenderApi>,
}

impl std::fmt::Debug for MpvLibrary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MpvLibrary")
            .field("loaded_path", &self.loaded_path)
            .field(
                "api_version",
                &format!("{}.{}", self.api_major, self.api_minor),
            )
            .finish()
    }
}

/// Builds the deterministic DLL search list for `libmpv-2.dll` / `mpv-2.dll`.
///
/// On Linux the list ends with the bare names `libmpv.so.2` then `libmpv.so`, which `dlopen` resolves via the system library path.
#[must_use]
pub fn candidate_mpv_dll_paths(explicit_override: Option<&Path>) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(p) = explicit_override {
        paths.push(p.to_path_buf());
    }
    if let Ok(env_path) = std::env::var("FRAME_MPV_DLL")
        && !env_path.trim().is_empty()
    {
        paths.push(PathBuf::from(env_path));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        paths.push(dir.join("libmpv-2.dll"));
        paths.push(dir.join("mpv-2.dll"));
        paths.push(dir.join("bin").join("libmpv-2.dll"));
        paths.push(dir.join("bin").join("mpv-2.dll"));
        // Also find `third_party/mpv/` when running dev/test binaries from any working directory.
        #[cfg(windows)]
        if let Some(workspace_root) = dir.parent().and_then(Path::parent) {
            paths.push(workspace_root.join("third_party/mpv/libmpv-2.dll"));
            paths.push(workspace_root.join("third_party/mpv/mpv-2.dll"));
        }
    }
    // CWD-relative candidates stay Windows-only: on Linux `dlopen` resolves a path with a `/`
    // against the working directory, which would let a planted file be loaded.
    #[cfg(windows)]
    {
        paths.push(PathBuf::from("third_party/mpv/libmpv-2.dll"));
        paths.push(PathBuf::from("third_party/mpv/mpv-2.dll"));
    }
    paths.push(PathBuf::from("libmpv-2.dll"));
    paths.push(PathBuf::from("mpv-2.dll"));
    #[cfg(target_os = "linux")]
    {
        paths.push(PathBuf::from("libmpv.so.2"));
        paths.push(PathBuf::from("libmpv.so"));
    }
    paths
}

impl MpvLibrary {
    /// Dynamically loads `libmpv` from an explicit path, `FRAME_MPV_DLL`, adjacent to
    /// the executable, `third_party/mpv/`, or `PATH`.
    pub fn load(explicit_override: Option<&Path>) -> Result<Arc<Self>> {
        let candidates = candidate_mpv_dll_paths(explicit_override);
        let mut last_error = String::from("no candidates attempted");

        for candidate in &candidates {
            // SAFETY: Loading a user-supplied or system `libmpv` DLL via `libloading::Library::new`.
            // We validate ABI major version and all required symbol names immediately below.
            match unsafe { Library::new(candidate) } {
                Ok(lib) => {
                    return Self::from_library(lib, candidate.clone()).map(Arc::new);
                }
                Err(err) => {
                    last_error = err.to_string();
                }
            }
        }

        Err(VideoError::LibraryNotFound {
            searched: candidates,
            last_error,
        })
    }

    fn from_library(lib: Library, loaded_path: PathBuf) -> Result<Self> {
        // SAFETY: Resolving standard C symbols exported by `libmpv` ABI v2.x (`client.h`).
        // The function pointers stay valid strictly because `_lib` is stored inside `Self`
        // and never dropped before any `MpvHandle` referencing `Arc<MpvLibrary>`.
        unsafe {
            let fn_version: FnClientApiVersion = load_sym(&lib, b"mpv_client_api_version\0")?;
            // `c_ulong` is `u32` on Windows but already `u64` on 64-bit Linux.
            #[allow(clippy::useless_conversion)]
            let version = u64::from(fn_version());
            let api_major = version >> 16;
            let api_minor = version & 0xFFFF;
            if api_major != 2 {
                return Err(VideoError::UnsupportedApiVersion {
                    major: api_major,
                    minor: api_minor,
                });
            }

            let fn_create: FnCreate = load_sym(&lib, b"mpv_create\0")?;
            let fn_initialize: FnInitialize = load_sym(&lib, b"mpv_initialize\0")?;
            let fn_terminate_destroy: FnTerminateDestroy =
                load_sym(&lib, b"mpv_terminate_destroy\0")?;
            let fn_set_option: FnSetOption = load_sym(&lib, b"mpv_set_option\0")?;
            let fn_set_option_string: FnSetOptionString =
                load_sym(&lib, b"mpv_set_option_string\0")?;
            let fn_set_property: FnSetProperty = load_sym(&lib, b"mpv_set_property\0")?;
            let fn_set_property_string: FnSetPropertyString =
                load_sym(&lib, b"mpv_set_property_string\0")?;
            let fn_get_property: FnGetProperty = load_sym(&lib, b"mpv_get_property\0")?;
            let fn_command: FnCommand = load_sym(&lib, b"mpv_command\0")?;
            let fn_wait_event: FnWaitEvent = load_sym(&lib, b"mpv_wait_event\0")?;
            let fn_error_string: FnErrorString = load_sym(&lib, b"mpv_error_string\0")?;
            let fn_free: FnFree = load_sym(&lib, b"mpv_free\0")?;

            #[cfg(target_os = "linux")]
            let render_api = load_render_api(&lib);

            tracing::info!(
                path = %loaded_path.display(),
                api_major,
                api_minor,
                "loaded libmpv dynamically"
            );

            Ok(Self {
                _lib: lib,
                loaded_path,
                api_major,
                api_minor,
                fn_create,
                fn_initialize,
                fn_terminate_destroy,
                fn_set_option,
                fn_set_option_string,
                fn_set_property,
                fn_set_property_string,
                fn_get_property,
                fn_command,
                fn_wait_event,
                fn_error_string,
                fn_free,
                #[cfg(target_os = "linux")]
                render_api,
            })
        }
    }

    /// Returns the path from which `libmpv` was loaded.
    #[must_use]
    pub fn loaded_path(&self) -> &Path {
        &self.loaded_path
    }

    /// Returns the `(major, minor)` client API version reported by `libmpv`.
    #[must_use]
    pub const fn api_version(&self) -> (u64, u64) {
        (self.api_major, self.api_minor)
    }

    /// Creates a new uninitialized RAII [`MpvHandle`].
    pub fn create_handle(self: &Arc<Self>) -> Result<MpvHandle> {
        // SAFETY: `fn_create` is a validated symbol from the live `MpvLibrary`.
        let raw = unsafe { (self.fn_create)() };
        if raw.is_null() {
            return Err(VideoError::CreateFailed);
        }
        Ok(MpvHandle {
            raw,
            lib: Arc::clone(self),
        })
    }

    /// Returns the render-API entry points, or `None` if this `libmpv` lacks them.
    #[cfg(target_os = "linux")]
    #[must_use]
    pub const fn render_api(&self) -> Option<&RenderApi> {
        self.render_api.as_ref()
    }

    pub(crate) fn error_string(&self, code: c_int) -> String {
        // SAFETY: `mpv_error_string` returns a static NUL-terminated UTF-8 string for any `code`.
        let ptr = unsafe { (self.fn_error_string)(code) };
        if ptr.is_null() {
            return format!("mpv error {code}");
        }
        // SAFETY: `ptr` is non-null and points to a static C string owned by libmpv.
        unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned()
    }
}

/// Resolves the five render-API symbols; all must be present or the API counts as absent.
#[cfg(target_os = "linux")]
fn load_render_api(lib: &Library) -> Option<RenderApi> {
    // SAFETY: Each signature matches the corresponding declaration in `include/mpv/render.h`;
    // the pointers stay valid because `lib` is retained inside `MpvLibrary`.
    unsafe {
        Some(RenderApi {
            create: load_sym(lib, b"mpv_render_context_create\0").ok()?,
            set_update_callback: load_sym(lib, b"mpv_render_context_set_update_callback\0").ok()?,
            update: load_sym(lib, b"mpv_render_context_update\0").ok()?,
            render: load_sym(lib, b"mpv_render_context_render\0").ok()?,
            free: load_sym(lib, b"mpv_render_context_free\0").ok()?,
        })
    }
}

/// # Safety
/// Caller must ensure `T` matches the exact C ABI signature of `symbol_nul`.
unsafe fn load_sym<T: Copy>(lib: &Library, symbol_nul: &'static [u8]) -> Result<T> {
    // SAFETY: Caller verified `T` matches the exported C symbol ABI; copying the raw
    // function pointer is sound because `lib` is retained inside `MpvLibrary`.
    let sym = unsafe { lib.get::<T>(symbol_nul) }.map_err(|err| {
        let name = std::str::from_utf8(&symbol_nul[..symbol_nul.len().saturating_sub(1)])
            .unwrap_or("<non-utf8>");
        VideoError::MissingSymbol {
            symbol: name,
            detail: err.to_string(),
        }
    })?;
    Ok(*sym)
}

/// RAII wrapper around `mpv_handle*` that calls `mpv_terminate_destroy` on drop
/// while keeping `Arc<MpvLibrary>` alive until after teardown completes.
pub struct MpvHandle {
    raw: *mut RawMpvHandle,
    lib: Arc<MpvLibrary>,
}

impl MpvHandle {
    /// Returns the raw `mpv_handle*` (valid while `self` lives) for the render API.
    #[cfg(target_os = "linux")]
    pub(crate) const fn as_raw(&self) -> *mut RawMpvHandle {
        self.raw
    }

    /// Calls `mpv_initialize` after all pre-init options (like `wid`, `vo`, `hwdec`) are set.
    pub fn initialize(&self) -> Result<()> {
        // SAFETY: `self.raw` is a valid live `mpv_handle`.
        let code = unsafe { (self.lib.fn_initialize)(self.raw) };
        self.check("mpv_initialize", code)
    }

    /// Sets a pre-init string option via `mpv_set_option_string`.
    pub fn set_option_string(&self, name: &str, value: &str) -> Result<()> {
        let c_name = to_cstring(name)?;
        let c_val = to_cstring(value)?;
        // SAFETY: Both C strings are NUL-terminated and outlive the synchronous C call.
        let code =
            unsafe { (self.lib.fn_set_option_string)(self.raw, c_name.as_ptr(), c_val.as_ptr()) };
        self.check(&format!("mpv_set_option_string({name}={value})"), code)
    }

    /// Sets a pre-init 64-bit integer option (e.g., `wid` = Win32 `HWND` as `i64`).
    pub fn set_option_i64(&self, name: &str, mut value: i64) -> Result<()> {
        let c_name = to_cstring(name)?;
        // SAFETY: `value` is a valid mutable `i64` matching `MpvFormat::Int64`.
        let code = unsafe {
            (self.lib.fn_set_option)(
                self.raw,
                c_name.as_ptr(),
                MpvFormat::Int64 as c_int,
                std::ptr::from_mut(&mut value).cast(),
            )
        };
        self.check(&format!("mpv_set_option({name}={value})"), code)
    }

    /// Sets a runtime string property via `mpv_set_property_string`.
    pub fn set_property_string(&self, name: &str, value: &str) -> Result<()> {
        let c_name = to_cstring(name)?;
        let c_val = to_cstring(value)?;
        // SAFETY: Both C strings are NUL-terminated and valid for the duration of the call.
        let code =
            unsafe { (self.lib.fn_set_property_string)(self.raw, c_name.as_ptr(), c_val.as_ptr()) };
        self.check(&format!("mpv_set_property_string({name}={value})"), code)
    }

    /// Sets a runtime boolean property (`MPV_FORMAT_FLAG`).
    pub fn set_property_flag(&self, name: &str, value: bool) -> Result<()> {
        let c_name = to_cstring(name)?;
        let mut flag: c_int = i32::from(value);
        // SAFETY: `flag` is a valid `c_int` matching `MpvFormat::Flag`.
        let code = unsafe {
            (self.lib.fn_set_property)(
                self.raw,
                c_name.as_ptr(),
                MpvFormat::Flag as c_int,
                std::ptr::from_mut(&mut flag).cast(),
            )
        };
        self.check(&format!("mpv_set_property_flag({name}={value})"), code)
    }

    /// Sets a runtime floating-point property (`MPV_FORMAT_DOUBLE`).
    pub fn set_property_f64(&self, name: &str, mut value: f64) -> Result<()> {
        let c_name = to_cstring(name)?;
        // SAFETY: `value` is a valid `f64` matching `MpvFormat::Double`.
        let code = unsafe {
            (self.lib.fn_set_property)(
                self.raw,
                c_name.as_ptr(),
                MpvFormat::Double as c_int,
                std::ptr::from_mut(&mut value).cast(),
            )
        };
        self.check(&format!("mpv_set_property_f64({name}={value})"), code)
    }

    /// Reads an optional string property (`MPV_FORMAT_STRING`) and frees libmpv's allocation.
    #[must_use]
    pub fn get_property_string(&self, name: &str) -> Option<String> {
        let c_name = to_cstring(name).ok()?;
        let mut out_ptr: *mut c_char = std::ptr::null_mut();
        // SAFETY: `out_ptr` receives an owned libmpv C string allocation when return >= 0.
        let code = unsafe {
            (self.lib.fn_get_property)(
                self.raw,
                c_name.as_ptr(),
                MpvFormat::String as c_int,
                std::ptr::from_mut(&mut out_ptr).cast(),
            )
        };
        if code < 0 || out_ptr.is_null() {
            return None;
        }
        // SAFETY: `out_ptr` is non-null, NUL-terminated, and freed immediately via `mpv_free`.
        let s = unsafe { CStr::from_ptr(out_ptr) }
            .to_string_lossy()
            .into_owned();
        // SAFETY: `out_ptr` was allocated by `mpv_get_property(MPV_FORMAT_STRING)`.
        unsafe {
            (self.lib.fn_free)(out_ptr.cast());
        }
        Some(s)
    }

    /// Reads an optional boolean flag property (`MPV_FORMAT_FLAG`).
    #[must_use]
    pub fn get_property_flag(&self, name: &str) -> Option<bool> {
        let c_name = to_cstring(name).ok()?;
        let mut out: c_int = 0;
        // SAFETY: `out` is valid writable `c_int` memory matching `MpvFormat::Flag`.
        let code = unsafe {
            (self.lib.fn_get_property)(
                self.raw,
                c_name.as_ptr(),
                MpvFormat::Flag as c_int,
                std::ptr::from_mut(&mut out).cast(),
            )
        };
        (code >= 0).then_some(out != 0)
    }

    /// Reads an optional `i64` property (`MPV_FORMAT_INT64`).
    #[must_use]
    pub fn get_property_i64(&self, name: &str) -> Option<i64> {
        let c_name = to_cstring(name).ok()?;
        let mut out: i64 = 0;
        // SAFETY: `out` is valid writable `i64` memory matching `MpvFormat::Int64`.
        let code = unsafe {
            (self.lib.fn_get_property)(
                self.raw,
                c_name.as_ptr(),
                MpvFormat::Int64 as c_int,
                std::ptr::from_mut(&mut out).cast(),
            )
        };
        (code >= 0).then_some(out)
    }

    /// Reads an optional `f64` property (`MPV_FORMAT_DOUBLE`).
    #[must_use]
    pub fn get_property_f64(&self, name: &str) -> Option<f64> {
        let c_name = to_cstring(name).ok()?;
        let mut out: f64 = 0.0;
        // SAFETY: `out` is valid writable `f64` memory matching `MpvFormat::Double`.
        let code = unsafe {
            (self.lib.fn_get_property)(
                self.raw,
                c_name.as_ptr(),
                MpvFormat::Double as c_int,
                std::ptr::from_mut(&mut out).cast(),
            )
        };
        (code >= 0).then_some(out)
    }

    /// Executes an mpv command array (e.g., `&["loadfile", path, "replace"]`).
    pub fn command(&self, args: &[&str]) -> Result<()> {
        let mut c_strings = Vec::with_capacity(args.len());
        for a in args {
            c_strings.push(to_cstring(a)?);
        }
        let mut ptrs: Vec<*const c_char> = c_strings.iter().map(|s| s.as_ptr()).collect();
        ptrs.push(std::ptr::null());

        // SAFETY: `ptrs` is a NULL-terminated array of NUL-terminated UTF-8 strings alive
        // for the synchronous duration of `mpv_command`.
        let code = unsafe { (self.lib.fn_command)(self.raw, ptrs.as_ptr()) };
        self.check(&format!("mpv_command({args:?})"), code)
    }

    /// Drains all currently queued mpv events without blocking, returning structured lifecycle
    /// events including `FILE_LOADED` and `END_FILE`.
    pub fn drain_events_detailed(&self) -> Vec<MpvEventKind> {
        let mut events = Vec::new();
        loop {
            // SAFETY: Calling `mpv_wait_event` with `timeout = 0.0` is non-blocking and returns
            // a valid pointer owned by `self.raw` until the next `mpv_wait_event` call.
            let ev_ptr = unsafe { (self.lib.fn_wait_event)(self.raw, 0.0) };
            if ev_ptr.is_null() {
                break;
            }
            // SAFETY: `ev_ptr` is non-null and aligned to `MpvEvent`.
            let (event_id, data) = unsafe { ((*ev_ptr).event_id, (*ev_ptr).data) };
            if event_id == MPV_EVENT_NONE {
                break;
            }
            match event_id {
                MPV_EVENT_SHUTDOWN => events.push(MpvEventKind::Shutdown),
                MPV_EVENT_START_FILE => events.push(MpvEventKind::StartFile),
                MPV_EVENT_FILE_LOADED => events.push(MpvEventKind::FileLoaded),
                MPV_EVENT_PLAYBACK_RESTART => events.push(MpvEventKind::PlaybackRestart),
                MPV_EVENT_END_FILE if !data.is_null() => {
                    // SAFETY: When `event_id == MPV_EVENT_END_FILE`, `data` points to a valid
                    // `MpvEventEndFile` owned by `self.raw` until the next `mpv_wait_event` call.
                    let end = unsafe { *data.cast::<MpvEventEndFile>() };
                    events.push(MpvEventKind::EndFile {
                        reason: end.reason,
                        error: end.error,
                    });
                }
                _ => {}
            }
        }
        events
    }

    /// Drains all currently queued mpv events without blocking. Returns `true` if
    /// `MPV_EVENT_SHUTDOWN` was observed.
    pub fn drain_events(&self) -> bool {
        self.drain_events_detailed()
            .iter()
            .any(|e| matches!(e, MpvEventKind::Shutdown))
    }

    fn check(&self, op: &str, code: c_int) -> Result<()> {
        if code >= 0 {
            Ok(())
        } else {
            Err(VideoError::MpvApi {
                operation: op.to_string(),
                code,
                message: self.lib.error_string(code),
            })
        }
    }
}

impl Drop for MpvHandle {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            // SAFETY: `self.raw` is exclusively owned by this `MpvHandle`, and `self.lib`
            // (`Arc<MpvLibrary>`) is dropped AFTER `Drop::drop` finishes, keeping the DLL loaded.
            unsafe {
                (self.lib.fn_terminate_destroy)(self.raw);
            }
            self.raw = std::ptr::null_mut();
        }
    }
}

fn to_cstring(s: &str) -> Result<CString> {
    CString::new(s).map_err(|_| VideoError::InteriorNul(s.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_dll_paths_respects_explicit_override_first() {
        let custom = Path::new("C:/custom/libmpv-2.dll");
        let list = candidate_mpv_dll_paths(Some(custom));
        assert_eq!(list[0], custom);
        #[cfg(windows)]
        assert!(
            list.iter()
                .any(|p| p == Path::new("third_party/mpv/libmpv-2.dll"))
        );
        #[cfg(not(windows))]
        assert!(!list.iter().any(|p| p.starts_with("third_party")));
        assert!(list.iter().any(|p| p == Path::new("mpv-2.dll")));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn candidate_paths_end_with_linux_sonames() {
        let list = candidate_mpv_dll_paths(None);
        let n = list.len();
        assert_eq!(list[n - 2], Path::new("libmpv.so.2"));
        assert_eq!(list[n - 1], Path::new("libmpv.so"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn render_api_symbol_names_match_the_documented_functions() {
        assert_eq!(
            RENDER_API_SYMBOLS,
            [
                "mpv_render_context_create",
                "mpv_render_context_set_update_callback",
                "mpv_render_context_update",
                "mpv_render_context_render",
                "mpv_render_context_free",
            ]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn render_param_layouts_match_the_c_structs() {
        use std::mem::size_of;
        assert_eq!(size_of::<MpvOpenglFbo>(), 16);
        assert_eq!(size_of::<MpvOpenglInitParams>(), 2 * size_of::<usize>());
        assert_eq!(size_of::<MpvRenderParam>(), 2 * size_of::<usize>());
        assert_eq!(render_param::X11_DISPLAY, 8);
        assert_eq!(render_param::WL_DISPLAY, 9);
    }

    #[test]
    fn rejects_interior_nul_strings() {
        assert!(to_cstring("bad\0str").is_err());
        assert!(to_cstring("ok").is_ok());
    }
}
