//! Built-in zero-DLL hardware-accelerated Video & Image/GIF wallpaper host backed by Windows
//! Edge WebView2 (`wry`) with streaming HTTP `206 Partial Content` byte-range serving.
//!
//! Used automatically when `libmpv-2.dll` is not installed alongside `frame-rust` (e.g. default
//! `.msi` / portable installs) and for static/animated image files (`.png`, `.jpg`, `.webp`, `.gif`).

use std::borrow::Cow;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use raw_window_handle::HasWindowHandle;
use wry::dpi::{PhysicalPosition, PhysicalSize};
use wry::http::{Request, Response, StatusCode, header};
use wry::{
    MemoryUsageLevel, Rect, WebContext, WebView, WebViewBuilder, WebViewBuilderExtWindows,
    WebViewExtWindows,
};

use crate::error::{Result, WebError};

/// Custom protocol scheme for the built-in zero-DLL media player (`https://framemedia.localhost/`).
pub const MEDIA_PROTOCOL_SCHEME: &str = "framemedia";

/// Compact Chromium flags passed to WebView2 for built-in video/image/GIF wallpapers.
/// Kept well below ~520 chars so WebView2 Runtime 159+ never fails with `HRESULT(0x80070490)`,
/// and kept identical across all media wallpapers to avoid `0x8007139F` environment mismatches.
const MEDIA_WEBVIEW_BROWSER_ARGS: &str = concat!(
    "--autoplay-policy=no-user-gesture-required ",
    "--disable-features=msWebOOUI,msPdfOOUI,Translate,MediaRouter,BackForwardCache,Prerender2,PaintHolding,SpareRendererForSitePerProcess,msEdgeSidebarV2 ",
    "--disable-component-update --disable-sync --disable-extensions ",
    "--renderer-process-limit=1 --num-raster-threads=2 ",
    "--js-flags=--max-old-space-size=64,--optimize-for-size --disk-cache-size=8388608 ",
    "--disable-background-timer-throttling --disable-renderer-backgrounding"
);

const MAX_STREAM_CHUNK_BYTES: u64 = 2 * 1024 * 1024;

/// Configuration for [`MediaWallpaperView`].
#[derive(Debug, Clone)]
pub struct MediaWallpaperConfig {
    /// Local video or image file path on disk.
    pub media_path: PathBuf,
    /// Initial physical viewport width.
    pub width: u32,
    /// Initial physical viewport height.
    pub height: u32,
    /// CSS `object-fit` mode (`"cover"`, `"contain"`, `"fill"`, `"none"`).
    pub object_fit: String,
    /// Start muted (`true` suppresses audio output).
    pub muted: bool,
    /// Audio volume (`0.0..=1.0`).
    pub volume: f64,
    /// Video playback rate multiplier (`0.1..=4.0`).
    pub speed: f64,
    /// Optional CSS `filter` string for per-wallpaper color/tone adjustments (#11).
    pub css_filter: Option<String>,
    /// Optional CSS `transform` string for per-wallpaper horizontal/vertical flip (#93).
    pub css_transform: Option<String>,
}

/// Hosted WebView2 view playing a local video or image wallpaper with zero external DLLs.
pub struct MediaWallpaperView {
    // Drop order: drop `webview` before `_web_context`.
    webview: WebView,
    _web_context: WebContext,
    ready: Arc<AtomicBool>,
    is_image: bool,
    paused: bool,
    muted: bool,
}

/// Returns `true` if `path` has a static or animated image extension.
#[must_use]
pub fn is_image_media_path(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "png" | "jpg" | "jpeg" | "webp" | "bmp" | "gif" | "avif" | "svg"
    )
}

fn media_mime_for_path(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "ogv" => "video/ogg",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "avif" => "image/avif",
        "svg" => "image/svg+xml",
        _ => "application/octet-stream",
    }
}

fn media_webview_data_dir() -> PathBuf {
    let base = frame_scene::local_data_dir();
    base.join("frame-rust").join("webview-media")
}

/// Returns `true` if `path` has a `.gif` extension.
#[must_use]
pub fn is_gif_media_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("gif"))
}

fn build_media_player_html(is_image: bool, is_gif: bool, cfg: &MediaWallpaperConfig) -> String {
    let fit = match cfg.object_fit.as_str() {
        "contain" | "fill" | "none" => cfg.object_fit.as_str(),
        _ => "cover",
    };
    let vol = cfg.volume.clamp(0.0, 1.0);
    let speed = cfg.speed.clamp(0.1, 4.0);
    let muted_attr = if cfg.muted || vol <= 0.001 {
        " muted"
    } else {
        ""
    };
    let muted_js = if cfg.muted || vol <= 0.001 {
        "true"
    } else {
        "false"
    };
    let filter_css = cfg
        .css_filter
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|f| format!(" filter: {f};"))
        .unwrap_or_default();
    let transform_css = cfg
        .css_transform
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|t| format!(" transform: {t}; transform-origin: center center;"))
        .unwrap_or_default();

    if is_image {
        // Upscaled low-resolution GIFs (especially pixel-art animations) become blurry under
        // Chromium's default bilinear scaling; switch to crisp nearest-neighbor (`pixelated`)
        // whenever a GIF is smaller than the physical viewport, while keeping smooth downscaling
        // when the GIF is larger than the screen.
        let gif_script = if is_gif {
            r#"
  <script>
    (function () {
      const m = document.getElementById("m");
      function updateRendering() {
        if (!m || !m.naturalWidth || !m.naturalHeight) return;
        const dpr = window.devicePixelRatio || 1;
        const physW = window.innerWidth * dpr;
        const physH = window.innerHeight * dpr;
        const upscaled = m.naturalWidth < physW || m.naturalHeight < physH;
        m.style.imageRendering = upscaled ? "pixelated" : "auto";
      }
      if (m.complete) updateRendering();
      m.addEventListener("load", updateRendering);
      window.addEventListener("resize", updateRendering);
    })();
  </script>"#
        } else {
            ""
        };
        let ready_script = r#"
  <script>
    (function () {
      const m = document.getElementById("m");
      let sent = false;
      function notifyReady() {
        if (sent) return;
        sent = true;
        requestAnimationFrame(function () {
          requestAnimationFrame(function () {
            if (window.ipc && typeof window.ipc.postMessage === "function") {
              window.ipc.postMessage("ready");
            }
          });
        });
      }
      if (m && m.complete && m.naturalWidth > 0) notifyReady();
      else if (m) {
        m.addEventListener("load", notifyReady, { once: true });
        m.addEventListener("error", notifyReady, { once: true });
      }
      setTimeout(notifyReady, 1200);
    })();
  </script>"#;
        format!(
            r#"<!DOCTYPE html>
<html>
<head>
<meta charset="utf-8" />
<style>
  html, body {{ margin: 0; padding: 0; width: 100%; height: 100%; overflow: hidden; background: #000; }}
  #m {{ width: 100%; height: 100%; object-fit: {fit}; display: block; user-select: none; -webkit-user-drag: none;{filter_css}{transform_css} }}
</style>
</head>
<body>
  <img id="m" src="https://{MEDIA_PROTOCOL_SCHEME}.localhost/media" alt="" />{gif_script}{ready_script}
</body>
</html>"#
        )
    } else {
        format!(
            r#"<!DOCTYPE html>
<html>
<head>
<meta charset="utf-8" />
<style>
  html, body {{ margin: 0; padding: 0; width: 100%; height: 100%; overflow: hidden; background: #000; }}
  #v {{ width: 100%; height: 100%; object-fit: {fit}; display: block; background: #000;{filter_css}{transform_css} }}
</style>
</head>
<body>
  <video id="v" autoplay loop playsinline preload="auto"{muted_attr} src="https://{MEDIA_PROTOCOL_SCHEME}.localhost/media"></video>
  <script>
    (function () {{
      const v = document.getElementById("v");
      v.volume = {vol:.4};
      v.muted = {muted_js};
      v.playbackRate = {speed:.4};
      function tryPlay() {{
        const p = v.play();
        if (p && typeof p.catch === "function") {{
          p.catch(function () {{
            v.muted = true;
            v.play().catch(function () {{}});
          }});
        }}
      }}
      let readySent = false;
      function notifyReady() {{
        if (readySent) return;
        readySent = true;
        requestAnimationFrame(function () {{
          requestAnimationFrame(function () {{
            if (window.ipc && typeof window.ipc.postMessage === "function") {{
              window.ipc.postMessage("ready");
            }}
          }});
        }});
      }}
      v.addEventListener("loadeddata", notifyReady, {{ once: true }});
      v.addEventListener("canplay", function () {{ tryPlay(); notifyReady(); }}, {{ once: true }});
      setTimeout(notifyReady, 1500);
      tryPlay();
      window.__frameSetPaused = function (paused) {{
        if (paused) {{
          if (!v.paused) v.pause();
        }} else {{
          if (v.paused) tryPlay();
        }}
      }};
      window.__frameSetMuted = function (muted) {{
        v.muted = Boolean(muted);
      }};
    }})();
  </script>
</body>
</html>"#
        )
    }
}

/// Serves either the wrapper HTML (`/`, `/index.html`) or byte-range-streamed media (`/media`).
pub fn serve_media_request(
    media_path: &Path,
    player_html: &str,
    request: &Request<Vec<u8>>,
) -> Response<Cow<'static, [u8]>> {
    let path = request.uri().path().trim_start_matches('/');
    if path.is_empty() || path == "index.html" {
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .header(header::CACHE_CONTROL, "no-store")
            .body(Cow::Owned(player_html.as_bytes().to_vec()))
            .unwrap_or_else(|_| Response::new(Cow::Borrowed(b"".as_slice())));
    }

    if path != "media" {
        return Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Cow::Borrowed(b"Not found".as_slice()))
            .unwrap_or_else(|_| Response::new(Cow::Borrowed(b"".as_slice())));
    }

    let Ok(meta) = fs::metadata(media_path) else {
        return Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Cow::Borrowed(b"Media file missing".as_slice()))
            .unwrap_or_else(|_| Response::new(Cow::Borrowed(b"".as_slice())));
    };
    let total_len = meta.len();
    let mime = media_mime_for_path(media_path);

    if total_len == 0 {
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, mime)
            .header(header::CONTENT_LENGTH, "0")
            .body(Cow::Borrowed(b"".as_slice()))
            .unwrap_or_else(|_| Response::new(Cow::Borrowed(b"".as_slice())));
    }

    let range_hdr = request
        .headers()
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok());

    if let Some(range_str) = range_hdr
        && let Some((start, end)) = parse_http_byte_range(range_str, total_len)
    {
        let chunk_end = end.min(start.saturating_add(MAX_STREAM_CHUNK_BYTES - 1));
        let len = (chunk_end - start + 1) as usize;
        let Ok(mut file) = File::open(media_path) else {
            return Response::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .body(Cow::Borrowed(b"Failed to open media".as_slice()))
                .unwrap_or_else(|_| Response::new(Cow::Borrowed(b"".as_slice())));
        };
        if file.seek(SeekFrom::Start(start)).is_err() {
            return Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .body(Cow::Borrowed(b"Seek failed".as_slice()))
                .unwrap_or_else(|_| Response::new(Cow::Borrowed(b"".as_slice())));
        }
        let mut buf = vec![0u8; len];
        let Ok(read_n) = read_exact_or_eof(&mut file, &mut buf) else {
            return Response::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .body(Cow::Borrowed(b"Failed to read media".as_slice()))
                .unwrap_or_else(|_| Response::new(Cow::Borrowed(b"".as_slice())));
        };
        buf.truncate(read_n);
        let actual_end = start + (read_n as u64).saturating_sub(1);
        return Response::builder()
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_TYPE, mime)
            .header(header::ACCEPT_RANGES, "bytes")
            .header(
                header::CONTENT_RANGE,
                format!("bytes {start}-{actual_end}/{total_len}"),
            )
            .header(header::CONTENT_LENGTH, read_n.to_string())
            .header(header::CACHE_CONTROL, "no-store")
            .body(Cow::Owned(buf))
            .unwrap_or_else(|_| Response::new(Cow::Borrowed(b"".as_slice())));
    }

    // Non-range request (e.g. images/GIFs or small videos).
    match fs::read(media_path) {
        Ok(bytes) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, mime)
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::CONTENT_LENGTH, bytes.len().to_string())
            .header(header::CACHE_CONTROL, "public, max-age=3600")
            .body(Cow::Owned(bytes))
            .unwrap_or_else(|_| Response::new(Cow::Borrowed(b"".as_slice()))),
        Err(_) => Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .body(Cow::Borrowed(b"Failed to read media".as_slice()))
            .unwrap_or_else(|_| Response::new(Cow::Borrowed(b"".as_slice()))),
    }
}

fn parse_http_byte_range(header_val: &str, total_len: u64) -> Option<(u64, u64)> {
    let spec = header_val.trim().strip_prefix("bytes=")?;
    let first_range = spec.split(',').next()?.trim();
    let (start_s, end_s) = first_range.split_once('-')?;
    if start_s.is_empty() {
        let suffix: u64 = end_s.trim().parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = total_len.saturating_sub(suffix);
        return Some((start, total_len - 1));
    }
    let start: u64 = start_s.trim().parse().ok()?;
    if start >= total_len {
        return None;
    }
    let end = if end_s.trim().is_empty() {
        total_len - 1
    } else {
        end_s.trim().parse::<u64>().ok()?.min(total_len - 1)
    };
    if end < start {
        return None;
    }
    Some((start, end))
}

fn read_exact_or_eof(file: &mut File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        let n = file.read(&mut buf[filled..])?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(filled)
}

impl MediaWallpaperView {
    /// Attaches a zero-DLL hardware-accelerated WebView2 media player to `parent_window`.
    pub fn build_for_window<W: HasWindowHandle>(
        parent_window: &W,
        config: MediaWallpaperConfig,
    ) -> Result<Self> {
        if !config.media_path.is_file() {
            return Err(WebError::EntryNotFound(config.media_path));
        }
        let is_image = is_image_media_path(&config.media_path);
        let is_gif = is_gif_media_path(&config.media_path);
        let html = build_media_player_html(is_image, is_gif, &config);
        let media_path = config.media_path.clone();

        let bounds = Rect {
            position: PhysicalPosition::new(0, 0).into(),
            size: PhysicalSize::new(config.width.max(1), config.height.max(1)).into(),
        };

        let data_dir = media_webview_data_dir();
        let _ = fs::create_dir_all(&data_dir);
        let mut web_context = WebContext::new(Some(data_dir));
        let ready = Arc::new(AtomicBool::new(false));
        let ready_sink = Arc::clone(&ready);

        let webview = WebViewBuilder::new_with_web_context(&mut web_context)
            .with_bounds(bounds)
            .with_background_color((0, 0, 0, 255))
            .with_devtools(false)
            .with_default_context_menus(false)
            .with_browser_accelerator_keys(false)
            .with_https_scheme(true)
            .with_additional_browser_args(MEDIA_WEBVIEW_BROWSER_ARGS)
            .with_ipc_handler(move |req| {
                if req.body() == "ready" {
                    ready_sink.store(true, Ordering::Release);
                }
            })
            .with_custom_protocol(MEDIA_PROTOCOL_SCHEME.to_string(), move |_id, req| {
                serve_media_request(&media_path, &html, &req)
            })
            .with_url(format!(
                "https://{MEDIA_PROTOCOL_SCHEME}.localhost/index.html"
            ))
            .build_as_child(parent_window)
            .map_err(|e| WebError::WebView(e.to_string()))?;

        if is_image {
            let _ = webview.set_memory_usage_level(MemoryUsageLevel::Low);
        }

        Ok(Self {
            webview,
            _web_context: web_context,
            ready,
            is_image,
            paused: false,
            muted: config.muted || config.volume <= 0.001,
        })
    }

    /// Returns `true` once the embedded image/GIF/video has loaded and painted its first frame.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    /// Pauses or resumes video playback and lowers WebView2 memory target while paused,
    /// keeping the last frozen video frame visible so maximizing/minimizing windows never
    /// flashes the bare Windows desktop.
    pub fn set_paused(&mut self, paused: bool) {
        if self.paused == paused {
            return;
        }
        self.paused = paused;
        if !self.is_image {
            let js = format!(
                "window.__frameSetPaused && window.__frameSetPaused({});",
                if paused { "true" } else { "false" }
            );
            let _ = self.webview.evaluate_script(&js);
            let _ = self.webview.set_memory_usage_level(if paused {
                MemoryUsageLevel::Low
            } else {
                MemoryUsageLevel::Normal
            });
        }
    }

    /// Mutes or unmutes `<video>` audio playback at runtime (no-op for static images or unchanged state).
    pub fn set_muted(&mut self, muted: bool) {
        if self.muted == muted {
            return;
        }
        self.muted = muted;
        if !self.is_image {
            let js = format!(
                "window.__frameSetMuted && window.__frameSetMuted({});",
                if muted { "true" } else { "false" }
            );
            let _ = self.webview.evaluate_script(&js);
        }
    }

    /// Resizes the child WebView2 bounds to match a monitor resolution or DPI change.
    pub fn resize(&self, width: u32, height: u32) {
        let bounds = Rect {
            position: PhysicalPosition::new(0, 0).into(),
            size: PhysicalSize::new(width.max(1), height.max(1)).into(),
        };
        let _ = self.webview.set_bounds(bounds);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streams_partial_content_byte_ranges_accurately() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let file = std::env::temp_dir().join(format!("frame_media_range_{unique}.mp4"));
        fs::write(&file, b"0123456789abcdefghij").unwrap();

        let req = Request::builder()
            .uri("https://framemedia.localhost/media")
            .header(header::RANGE, "bytes=4-9")
            .body(Vec::new())
            .unwrap();
        let resp = serve_media_request(&file, "<html></html>", &req);
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(resp.body().as_ref(), b"456789");
        assert_eq!(
            resp.headers()
                .get(header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok()),
            Some("bytes 4-9/20")
        );

        let _ = fs::remove_file(&file);
    }

    #[test]
    fn media_webview_args_stay_under_webview2_length_limit() {
        assert!(
            MEDIA_WEBVIEW_BROWSER_ARGS.len() < 520,
            "MEDIA_WEBVIEW_BROWSER_ARGS length {} risks WebView2 0x80070490",
            MEDIA_WEBVIEW_BROWSER_ARGS.len()
        );
    }

    #[test]
    fn gif_media_html_uses_pixelated_upscaling_guard() {
        let cfg = MediaWallpaperConfig {
            media_path: PathBuf::from("pixel_art.gif"),
            width: 1920,
            height: 1080,
            object_fit: "cover".to_string(),
            muted: true,
            volume: 0.0,
            speed: 1.0,
            css_filter: None,
            css_transform: Some("scaleX(-1)".to_string()),
        };
        let gif_html = build_media_player_html(true, true, &cfg);
        assert!(gif_html.contains("imageRendering"));
        assert!(gif_html.contains("pixelated"));
        assert!(gif_html.contains("transform: scaleX(-1)"));

        let png_html = build_media_player_html(true, false, &cfg);
        assert!(!png_html.contains("pixelated"));
    }
}
