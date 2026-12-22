//! Per-monitor WebView2 wallpaper host powered by `wry` (`build_as_child`).

use std::cell::Cell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use frame_scene::WallpaperProject;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use serde_json::Value;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, GWL_EXSTYLE, GetClassNameW, GetWindowLongPtrW, IsWindow, PostMessageW,
    SetWindowLongPtrW, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WS_EX_NOACTIVATE,
    WS_EX_TRANSPARENT,
};
use windows::core::BOOL;
use wry::dpi::{PhysicalPosition, PhysicalSize};
use wry::{
    MemoryUsageLevel, Rect, WebContext, WebView, WebViewBuilder, WebViewBuilderExtWindows,
    WebViewExtWindows,
};

use crate::error::{Result, WebError};
use crate::protocol::{WALLPAPER_PROTOCOL_SCHEME, build_entry_url, serve_local_asset};
use crate::shim::{
    MediaPlaybackState, MediaPropertiesEvent, MediaThumbnailEvent, MediaTimelineEvent,
    build_apply_general_properties_js, build_apply_user_properties_js, build_audio_dispatch_js,
    build_directory_files_js, build_media_properties_js, build_media_thumbnail_js,
    build_preload_shim_js_with_options, build_resolve_random_file_js, build_set_paused_js,
    project_properties_to_js_map,
};

/// IPC message emitted by the Wallpaper Engine JS shim back to the Rust host.
#[derive(Debug, Clone)]
pub enum WebIpcMessage {
    /// Page finished parsing and `window.__frameBridge` is ready.
    DomReady,
    /// Wallpaper contains a cross-origin `<iframe>` (OOPIF) that requires native Win32 mouse routing.
    CrossOriginIframe,
    /// Wallpaper registered a Wallpaper Engine audio (`"audio"`) or media (`"media"`) listener.
    ListenerRegistered {
        /// Listener family (`"audio"` or `"media"`).
        kind: String,
    },
    /// Wallpaper called `window.wallpaperRequestRandomFileForProperty(propertyName, cb)`.
    RequestRandomFile {
        /// Internal request ID to match the JS callback.
        id: u64,
        /// Directory property key from `project.json`.
        property_name: String,
    },
}

/// Configuration for creating a [`WebWallpaperView`].
#[derive(Debug, Clone)]
pub struct WebWallpaperConfig {
    /// Root folder of the web wallpaper on disk.
    pub root_dir: PathBuf,
    /// Relative entry HTML path (e.g. `"index.html"`).
    pub entry_file: String,
    /// Initial physical viewport width.
    pub width: u32,
    /// Initial physical viewport height.
    pub height: u32,
    /// Target FPS reported via `applyGeneralProperties({ fps })`.
    pub target_fps: u32,
    /// UI language reported via `applyGeneralProperties({ language })`.
    pub language: String,
    /// Optional parsed `project.json` for initial `applyUserProperties`.
    pub project: Option<WallpaperProject>,
    /// Enable WebView2 DevTools (default `false` for lower memory/overhead).
    pub devtools: bool,
    /// Mute Chromium/WebView2 audio playback for this web wallpaper.
    pub muted: bool,
    /// Quality render resolution scale percentage (`50..=100`, default `100`).
    pub render_scale_percent: u8,
    /// Prefer high-performance discrete GPU for WebGL instead of integrated `low-power` GPU.
    pub high_perf_gpu: bool,
    /// Monitor DPI scale factor (`dpi_x / 96.0`, e.g. `1.0`, `1.25`, `1.5`, `2.0`) used to
    /// convert physical monitor pixels into Chromium CSS viewport coordinates for native CDP input.
    pub dpi_scale: f32,
    /// Optional CSS `filter` string for per-wallpaper color/tone adjustments (#11).
    pub css_filter: Option<String>,
}

/// Hosted WebView2 child view rendering a Wallpaper Engine HTML/JS wallpaper inside a monitor HWND.
pub struct WebWallpaperView {
    // Field declaration order matters: drop `webview` before `_web_context`.
    webview: WebView,
    _web_context: WebContext,
    parent_hwnd: isize,
    render_host_hwnd: Cell<isize>,
    has_cross_origin_iframe: bool,
    dpi_scale: f32,
    paused: bool,
    muted: bool,
    wants_audio: bool,
    wants_media: bool,
    needs_media_resync: bool,
    ipc_inbox: Arc<Mutex<Vec<WebIpcMessage>>>,
    directory_bindings: BTreeMap<String, PathBuf>,
    random_counter: usize,
}

fn web_wallpaper_data_dir() -> PathBuf {
    let base = frame_scene::local_data_dir();
    base.join("frame-rust").join("webview-wallpaper")
}

/// Compact, memory-hardened WebView2 browser arguments for web wallpapers.
///
/// Must stay strictly under 520 characters (WebView2 Runtime 159+ rejects
/// `AdditionalBrowserArguments` above ~600 chars with `HRESULT(0x80070490)`), and must remain
/// 100% identical across all web wallpapers so shared `webview-wallpaper` profiles never hit
/// `HRESULT(0x8007139F)` (`ERROR_INVALID_STATE`).
const WEB_WALLPAPER_BROWSER_ARGS: &str = "\
--autoplay-policy=no-user-gesture-required \
--disable-features=msWebOOUI,BackForwardCache,Prerender2,PaintHolding,SpareRendererForSitePerProcess,msEdgeSidebarV2 \
--disable-sync \
--disable-extensions \
--renderer-process-limit=1 \
--num-raster-threads=2 \
--js-flags=--max-old-space-size=128,--optimize-for-size \
--force-gpu-mem-available-mb=128 \
--disk-cache-size=8388608 \
--disable-background-timer-throttling \
--disable-renderer-backgrounding \
--disable-backgrounding-occluded-windows";

impl WebWallpaperView {
    /// Builds and attaches a child WebView2 instance to `parent_window` (e.g. `WallpaperWindow`).
    pub fn build_for_window<W: HasWindowHandle>(
        parent_window: &W,
        config: WebWallpaperConfig,
    ) -> Result<Self> {
        let entry_disk = config.root_dir.join(&config.entry_file);
        if !entry_disk.is_file() {
            return Err(WebError::EntryNotFound(entry_disk));
        }

        let initial_user_props = config
            .project
            .as_ref()
            .map(project_properties_to_js_map)
            .unwrap_or_default();
        let initial_user_json = serde_json::to_string(&Value::Object(initial_user_props))
            .map_err(|e| WebError::Serialization(e.to_string()))?;
        let initial_general_json = serde_json::to_string(&serde_json::json!({
            "fps": config.target_fps,
            "language": config.language,
            "__frameMuted": config.muted,
        }))
        .map_err(|e| WebError::Serialization(e.to_string()))?;

        let render_scale = (f32::from(config.render_scale_percent.clamp(50, 100))) / 100.0;
        let mut preload_js = build_preload_shim_js_with_options(
            &initial_user_json,
            &initial_general_json,
            render_scale,
            !config.high_perf_gpu,
        );
        if let Some(ref filter) = config.css_filter
            && !filter.trim().is_empty()
        {
            let filter_json = serde_json::to_string(filter).unwrap_or_else(|_| "\"\"".into());
            preload_js.push_str(&format!(
                "\n;(function(){{var f={filter_json};function applyFilter(){{if(document.documentElement)document.documentElement.style.filter=f;}}applyFilter();document.addEventListener('DOMContentLoaded',applyFilter,{{once:true}});}})();\n"
            ));
        }
        let root_for_protocol = config.root_dir.clone();
        let entry_url = build_entry_url(&config.entry_file);

        let ipc_inbox: Arc<Mutex<Vec<WebIpcMessage>>> = Arc::new(Mutex::new(Vec::new()));
        let ipc_sink = Arc::clone(&ipc_inbox);

        let bounds = Rect {
            position: PhysicalPosition::new(0, 0).into(),
            size: PhysicalSize::new(config.width.max(1), config.height.max(1)).into(),
        };

        let data_dir = web_wallpaper_data_dir();
        let _ = std::fs::create_dir_all(&data_dir);

        let browser_args = WEB_WALLPAPER_BROWSER_ARGS;

        // Retry briefly if a retiring overlap-hotswap worker is still releasing the WebView2
        // environment lock (`0x8007139F` / `ERROR_INVALID_STATE`).
        let mut last_err = String::new();
        let mut created = None;
        for attempt in 0..3u32 {
            if attempt > 0 {
                std::thread::sleep(std::time::Duration::from_millis(250 * u64::from(attempt)));
            }
            let mut web_context = WebContext::new(Some(data_dir.clone()));
            let root_for_protocol = root_for_protocol.clone();
            let ipc_sink = Arc::clone(&ipc_sink);
            let res = WebViewBuilder::new_with_web_context(&mut web_context)
                .with_bounds(bounds)
                .with_background_color((0, 0, 0, 255))
                .with_autoplay(true)
                .with_devtools(config.devtools)
                .with_default_context_menus(config.devtools)
                .with_browser_accelerator_keys(config.devtools)
                .with_https_scheme(true)
                .with_initialization_script(&preload_js)
                .with_additional_browser_args(browser_args)
                .with_custom_protocol(WALLPAPER_PROTOCOL_SCHEME.to_string(), move |_wv_id, req| {
                    serve_local_asset(&root_for_protocol, &req)
                })
                .with_ipc_handler(move |req| {
                    if let Ok(val) = serde_json::from_str::<Value>(req.body()) {
                        let msg_type = val.get("type").and_then(Value::as_str).unwrap_or("");
                        let parsed = match msg_type {
                            "domReady" => {
                                if val
                                    .get("hasCrossOriginIframe")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false)
                                    && let Ok(mut guard) = ipc_sink.lock()
                                {
                                    guard.push(WebIpcMessage::CrossOriginIframe);
                                }
                                Some(WebIpcMessage::DomReady)
                            }
                            "crossOriginIframe" => Some(WebIpcMessage::CrossOriginIframe),
                            "listenerRegistered" => Some(WebIpcMessage::ListenerRegistered {
                                kind: val
                                    .get("kind")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                            }),
                            "requestRandomFile" => Some(WebIpcMessage::RequestRandomFile {
                                id: val.get("id").and_then(Value::as_u64).unwrap_or(0),
                                property_name: val
                                    .get("propertyName")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                            }),
                            _ => None,
                        };
                        if let Some(m) = parsed
                            && let Ok(mut guard) = ipc_sink.lock()
                        {
                            guard.push(m);
                        }
                    }
                })
                .with_url(&entry_url)
                .build_as_child(parent_window);
            match res {
                Ok(wv) => {
                    created = Some((wv, web_context));
                    break;
                }
                Err(e) => {
                    last_err = e.to_string();
                    if !last_err.contains("0x8007139F") && !last_err.contains("8007139f") {
                        break;
                    }
                    tracing::warn!(
                        attempt = attempt + 1,
                        error = %last_err,
                        "transient WebView2 0x8007139F during startup; retrying"
                    );
                }
            }
        }
        let (webview, web_context) = created.ok_or(WebError::WebView(last_err))?;

        tracing::info!(
            url = %entry_url,
            width = config.width,
            height = config.height,
            "initialized WebView2 wallpaper"
        );

        let parent_hwnd = parent_window
            .window_handle()
            .ok()
            .and_then(|h| match h.as_raw() {
                RawWindowHandle::Win32(win32) => Some(win32.hwnd.get()),
                _ => None,
            })
            .unwrap_or(0);
        if parent_hwnd != 0 {
            make_webview_children_clickthrough(HWND(parent_hwnd as *mut core::ffi::c_void));
        }

        Ok(Self {
            webview,
            _web_context: web_context,
            parent_hwnd,
            render_host_hwnd: Cell::new(0),
            has_cross_origin_iframe: false,
            dpi_scale: config.dpi_scale.max(0.5),
            paused: false,
            muted: config.muted,
            wants_audio: false,
            wants_media: false,
            needs_media_resync: false,
            ipc_inbox,
            directory_bindings: BTreeMap::new(),
            random_counter: 0,
        })
    }

    /// Resizes the child WebView2 bounds to match physical monitor dimensions.
    pub fn resize(&self, width: u32, height: u32) -> Result<()> {
        let bounds = Rect {
            position: PhysicalPosition::new(0, 0).into(),
            size: PhysicalSize::new(width.max(1), height.max(1)).into(),
        };
        self.webview
            .set_bounds(bounds)
            .map_err(|e| WebError::WebView(e.to_string()))
    }

    /// Updates the monitor DPI scale factor after a display scaling change.
    pub fn set_dpi_scale(&mut self, dpi_scale: f32) {
        self.dpi_scale = dpi_scale.max(0.5);
    }

    /// Pauses or resumes the web wallpaper, invoking `wallpaperPropertyListener.setPaused`
    /// (which suspends `requestAnimationFrame`, `<video>` playback, and CSS animations) and
    /// lowering WebView2 memory target while keeping the last rendered frame visible behind
    /// desktop icons so maximizing/minimizing windows never flashes the bare Windows desktop.
    pub fn set_paused(&mut self, paused: bool) -> Result<()> {
        if self.paused == paused {
            return Ok(());
        }
        let js = build_set_paused_js(paused);
        let _ = self.webview.evaluate_script(&js);
        let _ = self.webview.set_memory_usage_level(if paused {
            MemoryUsageLevel::Low
        } else {
            MemoryUsageLevel::Normal
        });
        self.paused = paused;
        if !paused {
            self.needs_media_resync = true;
        }
        Ok(())
    }

    /// Returns whether this web wallpaper is currently paused.
    #[must_use]
    pub const fn is_paused(&self) -> bool {
        self.paused
    }

    /// Returns `true` if the web page called `window.wallpaperRegisterAudioListener`.
    #[must_use]
    pub const fn wants_audio(&self) -> bool {
        self.wants_audio
    }

    /// Returns `true` if the web page called any `window.wallpaperRegisterMedia*Listener`.
    #[must_use]
    pub const fn wants_media(&self) -> bool {
        self.wants_media
    }

    /// Returns `true` once after `DomReady`, late media listener registration, or unpausing
    /// so the host pushes the current SMTC media snapshot + timeline immediately.
    pub const fn take_media_resync_needed(&mut self) -> bool {
        let flag = self.needs_media_resync;
        self.needs_media_resync = false;
        flag
    }

    /// Mutes or unmutes `<audio>`/`<video>` and Web Audio contexts inside the web wallpaper at runtime.
    pub fn set_muted(&mut self, muted: bool) {
        if self.muted == muted {
            return;
        }
        self.muted = muted;
        let flag = if muted { "true" } else { "false" };
        let js = format!("window.__frameBridge && window.__frameBridge.setMuted({flag});");
        let _ = self.webview.evaluate_script(&js);
    }

    /// Binds a local folder to a `directory` user property (`ondemand` / `fetchall`).
    pub fn bind_directory_property(&mut self, property_name: impl Into<String>, dir: PathBuf) {
        self.directory_bindings.insert(property_name.into(), dir);
    }

    /// Drains queued IPC messages from JavaScript (handling `requestRandomFile` automatically)
    /// and returns all observed messages.
    pub fn pump_ipc(&mut self) -> Vec<WebIpcMessage> {
        let messages = {
            let Ok(mut guard) = self.ipc_inbox.lock() else {
                return Vec::new();
            };
            std::mem::take(&mut *guard)
        };

        for msg in &messages {
            match msg {
                WebIpcMessage::DomReady => {
                    self.needs_media_resync = true;
                    if self.parent_hwnd != 0 {
                        make_webview_children_clickthrough(HWND(
                            self.parent_hwnd as *mut core::ffi::c_void,
                        ));
                    }
                }
                WebIpcMessage::CrossOriginIframe => {
                    self.has_cross_origin_iframe = true;
                }
                WebIpcMessage::ListenerRegistered { kind } => match kind.as_str() {
                    "audio" => self.wants_audio = true,
                    "media" => {
                        self.wants_media = true;
                        self.needs_media_resync = true;
                    }
                    _ => {}
                },
                WebIpcMessage::RequestRandomFile { id, property_name } => {
                    let picked = self.pick_random_file(property_name).unwrap_or_default();
                    if let Ok(js) = build_resolve_random_file_js(*id, property_name, &picked) {
                        let _ = self.webview.evaluate_script(&js);
                    }
                }
            }
        }
        messages
    }

    fn pick_random_file(&mut self, property_name: &str) -> Option<String> {
        let dir = self.directory_bindings.get(property_name)?;
        let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
            .ok()?
            .filter_map(|e| e.ok().map(|entry| entry.path()))
            .filter(|p| p.is_file())
            .collect();
        files.sort();
        if files.is_empty() {
            return None;
        }
        let idx = self.random_counter % files.len();
        self.random_counter = self.random_counter.wrapping_add(1);
        Some(files[idx].to_string_lossy().replace('\\', "/"))
    }

    /// Sends updated user properties to `window.wallpaperPropertyListener.applyUserProperties`.
    pub fn apply_user_properties(&self, props: &BTreeMap<String, Value>) -> Result<()> {
        let js = build_apply_user_properties_js(props)?;
        self.webview
            .evaluate_script(&js)
            .map_err(|e| WebError::WebView(e.to_string()))
    }

    /// Sends general settings (`fps`, `language`) to `applyGeneralProperties`.
    pub fn apply_general_properties(&self, fps: u32, language: &str) -> Result<()> {
        let js = build_apply_general_properties_js(fps, language)?;
        self.webview
            .evaluate_script(&js)
            .map_err(|e| WebError::WebView(e.to_string()))
    }

    /// Pushes a 128-element stereo audio spectrum (`0..63` L, `64..127` R) to registered listeners.
    pub fn push_audio_spectrum(&self, samples: &[f32; 128]) -> Result<()> {
        let js = build_audio_dispatch_js(samples);
        self.webview
            .evaluate_script(&js)
            .map_err(|e| WebError::WebView(e.to_string()))
    }

    /// Notifies `wallpaperRegisterMediaStatusListener`.
    pub fn push_media_status(&self, enabled: bool) -> Result<()> {
        let js = format!(
            "window.__frameBridge && window.__frameBridge.dispatchMediaStatus({});",
            if enabled { "true" } else { "false" }
        );
        self.webview
            .evaluate_script(&js)
            .map_err(|e| WebError::WebView(e.to_string()))
    }

    /// Notifies `wallpaperRegisterMediaPropertiesListener`.
    pub fn push_media_properties(&self, ev: &MediaPropertiesEvent) -> Result<()> {
        let js = build_media_properties_js(ev)?;
        self.webview
            .evaluate_script(&js)
            .map_err(|e| WebError::WebView(e.to_string()))
    }

    /// Notifies `wallpaperRegisterMediaPlaybackListener`.
    pub fn push_media_playback(&self, state: MediaPlaybackState) -> Result<()> {
        let js = format!(
            "window.__frameBridge && window.__frameBridge.dispatchMediaPlayback({});",
            state as u8
        );
        self.webview
            .evaluate_script(&js)
            .map_err(|e| WebError::WebView(e.to_string()))
    }

    /// Notifies `wallpaperRegisterMediaTimelineListener`.
    pub fn push_media_timeline(&self, ev: MediaTimelineEvent) -> Result<()> {
        let pos = if ev.position.is_finite() {
            ev.position.max(0.0)
        } else {
            0.0
        };
        let dur = if ev.duration.is_finite() {
            ev.duration.max(0.0)
        } else {
            0.0
        };
        let js = format!(
            "window.__frameBridge && window.__frameBridge.dispatchMediaTimeline({pos:.3}, {dur:.3});"
        );
        self.webview
            .evaluate_script(&js)
            .map_err(|e| WebError::WebView(e.to_string()))
    }

    /// Notifies `wallpaperRegisterMediaThumbnailListener`.
    pub fn push_media_thumbnail(&self, ev: &MediaThumbnailEvent) -> Result<()> {
        let js = build_media_thumbnail_js(ev)?;
        self.webview
            .evaluate_script(&js)
            .map_err(|e| WebError::WebView(e.to_string()))
    }

    /// Notifies `userDirectoryFilesAddedOrChanged` or `userDirectoryFilesRemoved`.
    pub fn notify_directory_files(
        &self,
        property_name: &str,
        files: &[String],
        removed: bool,
    ) -> Result<()> {
        let js = build_directory_files_js(property_name, files, removed)?;
        self.webview
            .evaluate_script(&js)
            .map_err(|e| WebError::WebView(e.to_string()))
    }

    /// Locates and caches WebView2's `Chrome_RenderWidgetHostHWND` child window.
    ///
    /// Posting native Win32 mouse messages directly to this HWND feeds Chromium's own
    /// `RenderWidgetHostViewAura` input router (handling cross-origin `<iframe>` OOPIF hit-tests,
    /// DPI conversion, CSS `:hover`, WebGL raycasts, and `isTrusted: true` events) with **zero**
    /// DevTools/CDP agent overhead and **zero** JS IPC heap churn.
    fn resolve_render_host_hwnd(&self) -> Option<HWND> {
        let cached = self.render_host_hwnd.get();
        if cached != 0 {
            let hwnd = HWND(cached as *mut core::ffi::c_void);
            // SAFETY: `IsWindow` safely validates whether a cached Win32 `HWND` is still alive.
            if unsafe { IsWindow(Some(hwnd)) }.as_bool() {
                return Some(hwnd);
            }
            self.render_host_hwnd.set(0);
        }

        let found = find_chrome_render_widget_host(self.webview.hwnd()).or_else(|| {
            if self.parent_hwnd != 0 {
                find_chrome_render_widget_host(HWND(self.parent_hwnd as *mut core::ffi::c_void))
            } else {
                None
            }
        });
        if let Some(hwnd) = found {
            make_hwnd_clickthrough(hwnd);
            if self.parent_hwnd != 0 {
                make_webview_children_clickthrough(HWND(
                    self.parent_hwnd as *mut core::ffi::c_void,
                ));
            }
            self.render_host_hwnd.set(hwnd.0 as isize);
        }
        found
    }

    /// Posts a native Win32 mouse message directly into `Chrome_RenderWidgetHostHWND`.
    fn post_native_mouse_message(
        &self,
        msg: u32,
        wparam: usize,
        local_x: i32,
        local_y: i32,
    ) -> bool {
        let Some(rwh) = self.resolve_render_host_hwnd() else {
            return false;
        };
        let lparam = pack_mouse_lparam(local_x, local_y);
        // SAFETY: `rwh` was validated as a live child `HWND` (`Chrome_RenderWidgetHostHWND`);
        // `PostMessageW` enqueues the message asynchronously without blocking or stealing focus.
        unsafe { PostMessageW(Some(rwh), msg, WPARAM(wparam), lparam) }.is_ok()
    }

    /// Forwards a monitor-local mouse move event (physical pixels + button bitmask) into the DOM.
    pub fn forward_mouse_move(&self, local_x: i32, local_y: i32) -> Result<()> {
        self.forward_mouse_move_with_buttons(local_x, local_y, 0)
    }

    /// Forwards a monitor-local mouse move event with active button state (`1` = primary button held).
    ///
    /// Same-origin web wallpapers use the pure JS bridge (`window.__frameBridge`) so Chromium never
    /// receives native Win32 mouse messages that could steal `SetCapture` from Explorer's desktop
    /// icon marquee selection (`#38`). Cross-origin `<iframe>` wallpapers (OOPIF) use `PostMessageW`
    /// into `Chrome_RenderWidgetHostHWND` so nested cross-origin frames remain interactive.
    pub fn forward_mouse_move_with_buttons(
        &self,
        local_x: i32,
        local_y: i32,
        buttons: u8,
    ) -> Result<()> {
        if self.has_cross_origin_iframe {
            const MK_LBUTTON_FLAG: usize = 0x0001;
            let wparam = if buttons != 0 { MK_LBUTTON_FLAG } else { 0 };
            if self.post_native_mouse_message(WM_MOUSEMOVE, wparam, local_x, local_y) {
                return Ok(());
            }
        }
        let js = format!(
            "window.__frameBridge && window.__frameBridge.dispatchMouseMove({local_x}, {local_y}, {buttons});"
        );
        self.webview
            .evaluate_script(&js)
            .map_err(|e| WebError::WebView(e.to_string()))
    }

    /// Forwards a primary mouse button press or release (plus `click` on release) into the DOM.
    ///
    /// Uses pure JS DOM events for standard web wallpapers so Chromium never calls Win32
    /// `SetCapture` / `SetFocus` (which would otherwise cancel Explorer's desktop bulk icon
    /// selection rectangle on the shared desktop input queue).
    pub fn forward_mouse_button(&self, local_x: i32, local_y: i32, is_down: bool) -> Result<()> {
        if self.has_cross_origin_iframe {
            const MK_LBUTTON_FLAG: usize = 0x0001;
            let (msg, wparam) = if is_down {
                (WM_LBUTTONDOWN, MK_LBUTTON_FLAG)
            } else {
                (WM_LBUTTONUP, 0)
            };
            if self.post_native_mouse_message(msg, wparam, local_x, local_y) {
                return Ok(());
            }
        }
        let flag = if is_down { "true" } else { "false" };
        let js = format!(
            "window.__frameBridge && window.__frameBridge.dispatchMouseButton({local_x}, {local_y}, {flag});"
        );
        self.webview
            .evaluate_script(&js)
            .map_err(|e| WebError::WebView(e.to_string()))
    }
}

/// Packs client-local `(x, y)` coordinates into Win32 `WM_MOUSE*` `LPARAM` layout (`MAKELPARAM`).
#[inline]
fn pack_mouse_lparam(x: i32, y: i32) -> LPARAM {
    let lo = (x as i16) as u16 as usize;
    let hi = ((y as i16) as u16 as usize) << 16;
    LPARAM((hi | lo) as isize)
}

/// Applies `WS_EX_TRANSPARENT | WS_EX_NOACTIVATE` to a WebView2 child HWND so it never
/// intercepts native desktop hit-testing or steals drag-selection from Explorer's `SysListView32`,
/// while still accepting explicitly posted `WM_MOUSE*` messages via `PostMessageW`.
fn make_hwnd_clickthrough(hwnd: HWND) {
    if hwnd.0.is_null() {
        return;
    }
    // SAFETY: Reading and updating `GWL_EXSTYLE` on a validated live WebView2 child HWND.
    unsafe {
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        let wanted = ex | WS_EX_TRANSPARENT.0 | WS_EX_NOACTIVATE.0;
        if wanted != ex {
            let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, wanted as isize);
        }
    }
}

fn make_webview_children_clickthrough(root: HWND) {
    if root.0.is_null() {
        return;
    }
    unsafe extern "system" fn enum_proc(hwnd: HWND, _lparam: LPARAM) -> BOOL {
        make_hwnd_clickthrough(hwnd);
        BOOL(1)
    }
    // SAFETY: `EnumChildWindows` synchronously visits live descendant HWNDs under `root`.
    unsafe {
        let _ = EnumChildWindows(Some(root), Some(enum_proc), LPARAM(0));
    }
}

fn find_chrome_render_widget_host(root: HWND) -> Option<HWND> {
    if root.0.is_null() {
        return None;
    }
    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let mut buf = [0u16; 64];
        // SAFETY: `buf` is valid writable UTF-16 memory for `GetClassNameW`.
        let len = unsafe { GetClassNameW(hwnd, &mut buf) } as usize;
        const TARGET: &[u8] = b"Chrome_RenderWidgetHostHWND";
        if len == TARGET.len()
            && buf[..len]
                .iter()
                .zip(TARGET.iter())
                .all(|(&u, &b)| u == u16::from(b))
        {
            // SAFETY: `lparam` carries a valid `*mut HWND` pointing to `found` in the caller stack.
            unsafe {
                *(lparam.0 as *mut HWND) = hwnd;
            }
            return BOOL(0);
        }
        BOOL(1)
    }

    let mut found = HWND::default();
    // SAFETY: `found` lives on the stack for the entire synchronous `EnumChildWindows` call.
    let _ = unsafe {
        EnumChildWindows(
            Some(root),
            Some(enum_proc),
            LPARAM(std::ptr::from_mut(&mut found) as isize),
        )
    };
    if found.0.is_null() { None } else { Some(found) }
}

/// Resolves either a WE web wallpaper folder (with `project.json`) or a direct `.html` file
/// into `(root_dir, relative_entry, optional_project)`.
pub fn resolve_web_wallpaper_input(
    input: &Path,
) -> Result<(PathBuf, String, Option<WallpaperProject>)> {
    if input.is_dir() {
        let proj_path = input.join("project.json");
        if proj_path.is_file() {
            let project = WallpaperProject::load_from_dir(input)
                .map_err(|e| WebError::WebView(e.to_string()))?;
            let entry_abs = project
                .resolve_entry_path(input)
                .map_err(|e| WebError::WebView(e.to_string()))?;
            if !entry_abs.is_file() {
                return Err(WebError::EntryNotFound(entry_abs));
            }
            return Ok((input.to_path_buf(), project.file.clone(), Some(project)));
        }
        let default_index = input.join("index.html");
        if default_index.is_file() {
            return Ok((input.to_path_buf(), "index.html".to_string(), None));
        }
        return Err(WebError::EntryNotFound(default_index));
    }

    if input.is_file() {
        let root = input
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let file_name = input
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("index.html")
            .to_string();
        return Ok((root, file_name, None));
    }

    Err(WebError::EntryNotFound(input.to_path_buf()))
}

#[cfg(test)]
mod tests {
    use super::{WEB_WALLPAPER_BROWSER_ARGS, pack_mouse_lparam};

    #[test]
    fn web_wallpaper_browser_args_stay_under_webview2_length_limit() {
        assert!(
            WEB_WALLPAPER_BROWSER_ARGS.len() < 520,
            "WEB_WALLPAPER_BROWSER_ARGS length {} risks WebView2 0x80070490",
            WEB_WALLPAPER_BROWSER_ARGS.len()
        );
        assert!(WEB_WALLPAPER_BROWSER_ARGS.contains("SpareRendererForSitePerProcess"));
        assert!(WEB_WALLPAPER_BROWSER_ARGS.contains("--optimize-for-size"));
        assert!(WEB_WALLPAPER_BROWSER_ARGS.contains("--num-raster-threads=2"));
    }

    #[test]
    fn pack_mouse_lparam_matches_win32_makelparam_layout() {
        let lp = pack_mouse_lparam(1234, 567);
        assert_eq!((lp.0 as usize) & 0xFFFF, 1234);
        assert_eq!(((lp.0 as usize) >> 16) & 0xFFFF, 567);
    }
}
