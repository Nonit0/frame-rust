//! Per-monitor web wallpaper host powered by `wry` (`build_as_child`).
//!
//! WebView2 on Windows and WebKitGTK on Linux. What differs between them is in `native`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use frame_scene::WallpaperProject;
use raw_window_handle::HasWindowHandle;
use serde_json::Value;
use wry::dpi::{PhysicalPosition, PhysicalSize};
use wry::{Rect, WebContext, WebView, WebViewBuilder};

use crate::error::{Result, WebError};
use crate::native::{self, NativeInput};
use crate::protocol::{
    WALLPAPER_PROTOCOL_SCHEME, build_entry_url, guess_mime_type, serve_local_asset,
    user_file_root_url, user_file_value,
};
use crate::shim::{
    MediaPlaybackState, MediaPropertiesEvent, MediaThumbnailEvent, MediaTimelineEvent,
    build_apply_general_properties_js, build_apply_user_properties_js, build_audio_dispatch_js,
    build_directory_files_js, build_media_properties_js, build_media_thumbnail_js,
    build_preload_shim_js_with_options, build_resolve_random_file_js, build_set_paused_js,
    build_user_files_js, project_properties_to_js_map,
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
    /// Files and folders the user chose, by property. The page can read them and no others, so
    /// paths from `project.json` must not be here.
    pub user_files: BTreeMap<String, PathBuf>,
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
    /// Optional CSS `transform` string for per-wallpaper horizontal/vertical flip (#93).
    pub css_transform: Option<String>,
    /// Where the page goes on Wayland, which has no windows inside windows of another toolkit.
    /// `None` on Windows and X11: the page is a child of the parent window.
    pub wayland: Option<WaylandPlacement>,
}

/// Monitor and mechanism for the window of a web wallpaper on Wayland.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaylandPlacement {
    /// Connector name of the monitor.
    pub monitor: String,
    /// Top-left corner of the monitor in logical coordinates.
    pub origin: (i32, i32),
    /// Logical size of the monitor.
    pub size: (u32, u32),
    /// Place the window with layer shell; otherwise the GNOME Shell extension adopts it.
    pub layer_shell: bool,
    /// Use the layer above the background one, where the desktop shell draws over that.
    pub above_background: bool,
}

/// Hosted WebView2 child view rendering a Wallpaper Engine HTML/JS wallpaper inside a monitor HWND.
pub struct WebWallpaperView {
    // Field declaration order matters: drop `webview` before `_web_context`.
    webview: WebView,
    _web_context: WebContext,
    input: NativeInput,
    has_cross_origin_iframe: bool,
    dpi_scale: f32,
    paused: bool,
    muted: bool,
    wants_audio: bool,
    wants_media: bool,
    needs_media_resync: bool,
    dom_ready: Arc<AtomicBool>,
    ipc_inbox: Arc<Mutex<Vec<WebIpcMessage>>>,
    directory_bindings: BTreeMap<String, PathBuf>,
    /// Those whose files the page gets all at once.
    fetched_directories: Vec<String>,
    random_counter: usize,
}

fn web_wallpaper_data_dir() -> PathBuf {
    let base = frame_scene::local_data_dir();
    base.join("frame-rust").join("webview-wallpaper")
}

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
        if let Some(ref transform) = config.css_transform
            && !transform.trim().is_empty()
        {
            let transform_json = serde_json::to_string(transform).unwrap_or_else(|_| "\"\"".into());
            preload_js.push_str(&format!(
                "\n;(function(){{var t={transform_json};function applyFlip(){{if(document.documentElement){{document.documentElement.style.transform=t;document.documentElement.style.transformOrigin='center center';}}}}applyFlip();document.addEventListener('DOMContentLoaded',applyFlip,{{once:true}});}})();\n"
            ));
        }
        preload_js.push_str(&build_user_files_js(
            &build_entry_url(""),
            &user_file_root_url(),
        ));
        let root_for_protocol = config.root_dir.clone();
        let allowed_files: Vec<PathBuf> = config
            .user_files
            .values()
            .filter_map(|path| std::fs::canonicalize(path).ok())
            .collect();
        let directory_bindings: BTreeMap<String, PathBuf> = config
            .user_files
            .iter()
            .filter(|(_, path)| path.is_dir())
            .map(|(key, path)| (key.clone(), path.clone()))
            .collect();
        let is_fetched_whole = |key: &String| {
            config
                .project
                .as_ref()
                .and_then(|project| project.general.properties.get(key)?.mode.as_deref())
                .is_some_and(|mode| mode.eq_ignore_ascii_case("fetchall"))
        };
        let fetched_directories: Vec<String> = directory_bindings
            .keys()
            .filter(|key| is_fetched_whole(key))
            .cloned()
            .collect();
        let entry_url = build_entry_url(&config.entry_file);

        let ipc_inbox: Arc<Mutex<Vec<WebIpcMessage>>> = Arc::new(Mutex::new(Vec::new()));
        let ipc_sink = Arc::clone(&ipc_inbox);
        let dom_ready = Arc::new(AtomicBool::new(false));
        let dom_ready_sink = Arc::clone(&dom_ready);

        let bounds = Rect {
            position: PhysicalPosition::new(0, 0).into(),
            size: PhysicalSize::new(config.width.max(1), config.height.max(1)).into(),
        };

        native::init().map_err(WebError::WebView)?;
        let data_dir = web_wallpaper_data_dir();
        let _ = std::fs::create_dir_all(&data_dir);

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
            let allowed_files = allowed_files.clone();
            let ipc_sink = Arc::clone(&ipc_sink);
            let dom_ready_sink = Arc::clone(&dom_ready_sink);
            let builder = WebViewBuilder::new_with_web_context(&mut web_context)
                .with_bounds(bounds)
                .with_background_color((0, 0, 0, 255))
                .with_autoplay(true)
                .with_devtools(config.devtools)
                .with_initialization_script(&preload_js)
                .with_custom_protocol(WALLPAPER_PROTOCOL_SCHEME.to_string(), move |_wv_id, req| {
                    serve_local_asset(&root_for_protocol, &allowed_files, &req)
                })
                .with_ipc_handler(move |req| {
                    if let Ok(val) = serde_json::from_str::<Value>(req.body()) {
                        let msg_type = val.get("type").and_then(Value::as_str).unwrap_or("");
                        let parsed = match msg_type {
                            "domReady" => {
                                dom_ready_sink.store(true, Ordering::Release);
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
                .with_url(&entry_url);
            match native::build(
                builder,
                parent_window,
                config.wayland.as_ref(),
                config.devtools,
            ) {
                Ok((wv, input)) => {
                    created = Some((wv, web_context, input));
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
        let (webview, web_context, input) = created.ok_or(WebError::WebView(last_err))?;

        tracing::info!(
            url = %entry_url,
            width = config.width,
            height = config.height,
            "initialized WebView2 wallpaper"
        );

        input.refresh();

        Ok(Self {
            webview,
            _web_context: web_context,
            input,
            has_cross_origin_iframe: false,
            dpi_scale: config.dpi_scale.max(0.5),
            paused: false,
            muted: config.muted,
            wants_audio: false,
            wants_media: false,
            needs_media_resync: false,
            dom_ready,
            ipc_inbox,
            directory_bindings,
            fetched_directories,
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
        native::set_low_memory(&self.webview, paused);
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

    /// Returns `true` once the hosted web page has posted its initial `domReady` IPC event.
    #[must_use]
    pub fn is_dom_ready(&self) -> bool {
        self.dom_ready.load(Ordering::Acquire)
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
                    self.input.refresh();
                    for name in &self.fetched_directories {
                        let files = self.media_files(name);
                        let _ = self.notify_directory_files(name, &files, false);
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
        let mut files = self.media_files(property_name);
        if files.is_empty() {
            return None;
        }
        let idx = self.random_counter % files.len();
        self.random_counter = self.random_counter.wrapping_add(1);
        Some(files.swap_remove(idx))
    }

    /// Pictures, videos and sounds in the folder of a `directory` property, as the page gets them.
    fn media_files(&self, property_name: &str) -> Vec<String> {
        let Some(entries) = self
            .directory_bindings
            .get(property_name)
            .and_then(|dir| std::fs::read_dir(dir).ok())
        else {
            return Vec::new();
        };
        let mut files: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| {
                let mime = guess_mime_type(path);
                path.is_file()
                    && ["image/", "video/", "audio/"]
                        .iter()
                        .any(|kind| mime.starts_with(kind))
            })
            .collect();
        files.sort();
        files.iter().map(|path| user_file_value(path)).collect()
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
        if self.has_cross_origin_iframe
            && self
                .input
                .mouse_move(&self.webview, local_x, local_y, buttons != 0)
        {
            return Ok(());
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
        if self.has_cross_origin_iframe
            && self
                .input
                .mouse_button(&self.webview, local_x, local_y, is_down)
        {
            return Ok(());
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
