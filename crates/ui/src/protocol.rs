//! Custom `https://frameui.localhost/` protocol serving embedded UI assets and
//! allow-listed local wallpaper preview images (`preview.gif`, `preview.jpg`, `preview.png`).

use std::borrow::Cow;
use std::collections::HashMap;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

use image::codecs::jpeg::JpegEncoder;
use image::{DynamicImage, ImageReader, Rgb, RgbImage};
use wry::http::{Request, Response, StatusCode, header};

use crate::process::BackgroundCommand;
#[cfg(windows)]
use crate::video_frame::{extract_video_frame_mf, extract_video_frame_shell};

/// Custom scheme registered with `wry` (`https://frameui.localhost/`).
pub const UI_PROTOCOL_SCHEME: &str = "frameui";

/// Root URL loaded by the desktop UI WebView2 instance.
///
/// WebView2 maps custom schemes to `https://<scheme>.localhost`; WebKitGTK uses them as they are.
pub const UI_ENTRY_URL: &str = if cfg!(target_os = "linux") {
    "frameui://localhost/index.html"
} else {
    "https://frameui.localhost/index.html"
};

/// Origin the embedded assets and `ipc.rs` are written for.
const WEBVIEW2_ORIGIN: &str = "https://frameui.localhost/";

/// Turns WebView2 URLs of this protocol into the ones the platform's web view understands.
pub(crate) fn localize_ui_urls(text: &str) -> Cow<'_, str> {
    if cfg!(target_os = "linux") && text.contains(WEBVIEW2_ORIGIN) {
        Cow::Owned(text.replace(WEBVIEW2_ORIGIN, "frameui://localhost/"))
    } else {
        Cow::Borrowed(text)
    }
}

const INDEX_HTML: &str = include_str!("../assets/index.html");
const STYLES_CSS: &str = include_str!("../assets/styles.css");
const APP_JS: &str = include_str!("../assets/app.js");
const YOUTUBE_JS: &str = include_str!("../assets/youtube.js");
const MUSIC_JS: &str = include_str!("../assets/music.js");

/// Embedded Simplified Chinese translation catalog (served only when `zh-CN` is selected).
pub const ZH_CN_JSON: &str = include_str!("../assets/i18n/zh-CN.json");

/// Embedded Turkish translation catalog (served only when `tr` is selected).
pub const TR_JSON: &str = include_str!("../assets/i18n/tr.json");

/// Embedded Spanish translation catalog (served only when `es` is selected).
pub const ES_JSON: &str = include_str!("../assets/i18n/es.json");

/// Embedded Arabic translation catalog (served only when `ar` is selected).
pub const AR_JSON: &str = include_str!("../assets/i18n/ar.json");

/// Embedded `frame-rust` application logo PNG (used in the UI header and taskbar).
pub const APP_LOGO_PNG: &[u8] = include_bytes!("../assets/logo.png");

/// Embedded cropped bold copper-`F` icon PNG for the 16x16 Windows system tray notification area.
pub const TRAY_LOGO_PNG: &[u8] = include_bytes!("../assets/tray.png");

/// Thread-safe allow-list mapping wallpaper preview IDs to validated on-disk image paths.
///
/// Serving previews strictly through this ID lookup table eliminates arbitrary filesystem read
/// or path traversal risks from WebView requests.
#[derive(Debug, Clone, Default)]
pub struct PreviewRegistry {
    map: Arc<RwLock<HashMap<String, PathBuf>>>,
}

impl PreviewRegistry {
    /// Replaces the registry with the latest scanned `(id -> preview_path)` mapping.
    pub fn replace_all(&self, entries: HashMap<String, PathBuf>) {
        if let Ok(mut guard) = self.map.write() {
            *guard = entries;
        }
    }

    /// Resolves a registered preview path by wallpaper key.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<PathBuf> {
        self.map.read().ok()?.get(key).cloned()
    }
}

/// Handles a WebView2 custom-protocol request for `https://frameui.localhost/...`.
pub fn serve_ui_request(
    previews: &PreviewRegistry,
    language: &str,
    request: &Request<Vec<u8>>,
) -> Response<Cow<'static, [u8]>> {
    let raw_path = request.uri().path();
    let trimmed = raw_path.trim_start_matches('/');

    match trimmed {
        "" | "index.html" => text_response(StatusCode::OK, "text/html; charset=utf-8", INDEX_HTML),
        "styles.css" => text_response(StatusCode::OK, "text/css; charset=utf-8", STYLES_CSS),
        "app.js" => text_response(
            StatusCode::OK,
            "application/javascript; charset=utf-8",
            APP_JS,
        ),
        "youtube.js" => text_response(
            StatusCode::OK,
            "application/javascript; charset=utf-8",
            YOUTUBE_JS,
        ),
        "music.js" => text_response(
            StatusCode::OK,
            "application/javascript; charset=utf-8",
            MUSIC_JS,
        ),
        "i18n/zh-CN.json" if language == "zh-CN" => text_response(
            StatusCode::OK,
            "application/json; charset=utf-8",
            ZH_CN_JSON,
        ),
        "i18n/tr.json" if language == "tr" => {
            text_response(StatusCode::OK, "application/json; charset=utf-8", TR_JSON)
        }
        "i18n/es.json" if language == "es" => {
            text_response(StatusCode::OK, "application/json; charset=utf-8", ES_JSON)
        }
        "i18n/ar.json" if language == "ar" => {
            text_response(StatusCode::OK, "application/json; charset=utf-8", AR_JSON)
        }
        "logo.png" => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "image/png")
            .header(header::CACHE_CONTROL, "public, max-age=86400")
            .body(Cow::Borrowed(APP_LOGO_PNG))
            .unwrap_or_else(|_| Response::new(Cow::Borrowed(b"".as_slice()))),
        other => {
            if let Some(encoded_key) = other.strip_prefix("preview/") {
                serve_preview(previews, encoded_key, request.uri().query())
            } else {
                not_found("Resource not found")
            }
        }
    }
}

/// Directory storing on-disk static JPEG grid thumbnails (`%LOCALAPPDATA%\frame-rust\thumbs`).
fn thumbnail_cache_dir() -> PathBuf {
    let base = frame_scene::local_data_dir();
    base.join("frame-rust").join("thumbs")
}

/// Computes a compact `<len>_<mtime_secs>` fingerprint for an on-disk preview image.
fn file_stamp(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    Some(format!("{}_{}", meta.len(), mtime))
}

/// Returns `true` when `path` is a local video file whose cover thumbnail should be extracted
/// as a static JPEG frame rather than decoded with an image reader.
#[must_use]
pub fn is_video_preview_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "mp4" | "mkv" | "webm" | "mov" | "avi" | "m4v" | "wmv"
            )
        })
}

/// Final fallback video cover extractor via short-lived `frame-tools video-thumb` (`libmpv`).
///
/// Handles containers and codecs that Windows Shell and Media Foundation reject — notably open-GOP
/// MP4 files with an empty `stss` sync-sample table (`stss count=0`), `.webm` (VP8/VP9/AV1),
/// `.mkv`, and HEVC without Microsoft's paid codec extension — without mapping `libmpv-2.dll` into
/// the long-lived `frame-ui` process.
fn extract_video_frame_worker(path: &Path) -> Option<RgbImage> {
    static WORKER_THUMB_LOCK: Mutex<()> = Mutex::new(());
    static SEQ: AtomicU64 = AtomicU64::new(0);

    let worker = crate::supervisor::resolve_worker_executable();
    if !worker.is_file() {
        return None;
    }

    struct TempFileGuard(PathBuf);
    impl Drop for TempFileGuard {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    let _guard = WORKER_THUMB_LOCK.lock().ok()?;
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = TempFileGuard(
        std::env::temp_dir().join(format!("frame_ui_vthumb_{}_{seq}.jpg", std::process::id())),
    );

    let mut child = Command::new(&worker)
        .arg("video-thumb")
        .arg(path)
        .arg(&tmp.0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .in_background()
        .spawn()
        .ok()?;

    let deadline = Instant::now() + Duration::from_secs(6);
    let succeeded = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break false;
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
        }
    };
    if !succeeded {
        return None;
    }

    let bytes = fs::read(&tmp.0).ok()?;
    ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .decode()
        .ok()
        .map(DynamicImage::into_rgb8)
}

fn build_video_thumbnail_jpeg(path: &Path) -> Option<Vec<u8>> {
    #[cfg(windows)]
    let rgb = extract_video_frame_shell(path)
        .or_else(|| extract_video_frame_mf(path))
        .or_else(|| extract_video_frame_worker(path))?;
    #[cfg(not(windows))]
    let rgb = extract_video_frame_worker(path)?;
    let dyn_img = DynamicImage::ImageRgb8(rgb);
    let resized = if dyn_img.width() > 480 || dyn_img.height() > 270 {
        dyn_img.thumbnail(480, 270).to_rgb8()
    } else {
        dyn_img.to_rgb8()
    };
    let mut out = Vec::with_capacity(16 * 1024);
    let mut enc = JpegEncoder::new_with_quality(Cursor::new(&mut out), 84);
    enc.encode_image(&resized).ok()?;
    Some(out)
}

/// Encodes the first frame of `path` (image or local video) into a compact static JPEG thumbnail
/// composited over the dark card background (`#171a20`).
pub fn build_static_thumbnail_jpeg(path: &Path) -> Option<Vec<u8>> {
    if is_video_preview_path(path) {
        return build_video_thumbnail_jpeg(path);
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ext == "svg" {
        return None;
    }
    let decoded: DynamicImage = ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?
        .decode()
        .ok()?;
    let thumb = if decoded.width() > 384 || decoded.height() > 216 {
        decoded.thumbnail(384, 216)
    } else {
        decoded
    };
    let rgba = thumb.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut rgb = RgbImage::new(w, h);
    const BG: [u16; 3] = [0x17, 0x1a, 0x20];
    for (x, y, px) in rgba.enumerate_pixels() {
        let a = u16::from(px[3]);
        if a == 255 {
            rgb.put_pixel(x, y, Rgb([px[0], px[1], px[2]]));
        } else if a == 0 {
            rgb.put_pixel(x, y, Rgb([BG[0] as u8, BG[1] as u8, BG[2] as u8]));
        } else {
            let inv = 255 - a;
            let r = ((u16::from(px[0]) * a + BG[0] * inv + 127) / 255) as u8;
            let g = ((u16::from(px[1]) * a + BG[1] * inv + 127) / 255) as u8;
            let b = ((u16::from(px[2]) * a + BG[2] * inv + 127) / 255) as u8;
            rgb.put_pixel(x, y, Rgb([r, g, b]));
        }
    }
    let mut out = Vec::with_capacity(12 * 1024);
    let mut enc = JpegEncoder::new_with_quality(Cursor::new(&mut out), 82);
    enc.encode_image(&rgb).ok()?;
    Some(out)
}

fn load_or_build_thumbnail(key: &str, path: &Path) -> Option<Vec<u8>> {
    let stamp = file_stamp(path)?;
    let cache_dir = thumbnail_cache_dir();
    let cache_file = cache_dir.join(format!("{key}_{stamp}.jpg"));
    if let Ok(cached) = fs::read(&cache_file)
        && !cached.is_empty()
    {
        return Some(cached);
    }
    let jpeg = build_static_thumbnail_jpeg(path)?;
    if fs::create_dir_all(&cache_dir).is_ok() {
        let tmp = cache_dir.join(format!("{key}_{stamp}.{}.tmp", std::process::id()));
        if fs::write(&tmp, &jpeg).is_ok() {
            let _ = fs::rename(&tmp, &cache_file);
        }
    }
    Some(jpeg)
}

fn serve_preview(
    previews: &PreviewRegistry,
    encoded_key: &str,
    query: Option<&str>,
) -> Response<Cow<'static, [u8]>> {
    let key = percent_decode(encoded_key);
    if key.is_empty() || key.contains('/') || key.contains('\\') || key.contains("..") {
        return Response::builder()
            .status(StatusCode::BAD_REQUEST)
            .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
            .body(Cow::Borrowed(b"Invalid preview key".as_slice()))
            .unwrap_or_else(|_| Response::new(Cow::Borrowed(b"".as_slice())));
    }

    let Some(path) = previews.get(&key) else {
        return not_found("Preview not registered");
    };

    let want_thumb =
        query.is_some_and(|q| q.split('&').any(|kv| kv.eq_ignore_ascii_case("mode=thumb")));
    let has_version = query.is_some_and(|q| q.split('&').any(|kv| kv.starts_with("v=")));
    let cache_control = if has_version {
        "public, max-age=31536000, immutable"
    } else {
        "no-store"
    };

    let is_video = is_video_preview_path(&path);
    if (want_thumb || is_video)
        && let Some(jpeg) = load_or_build_thumbnail(&key, &path)
    {
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "image/jpeg")
            .header(header::CACHE_CONTROL, cache_control)
            .body(Cow::Owned(jpeg))
            .unwrap_or_else(|_| Response::new(Cow::Borrowed(b"".as_slice())));
    }
    if is_video {
        return not_found("Video preview unavailable");
    }

    let Ok(bytes) = fs::read(&path) else {
        return not_found("Preview file missing");
    };

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime_for_image(&path))
        .header(header::CACHE_CONTROL, cache_control)
        .body(Cow::Owned(bytes))
        .unwrap_or_else(|_| Response::new(Cow::Borrowed(b"".as_slice())))
}

fn text_response(
    status: StatusCode,
    content_type: &'static str,
    body: &'static str,
) -> Response<Cow<'static, [u8]>> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "no-store")
        .body(match localize_ui_urls(body) {
            Cow::Borrowed(text) => Cow::Borrowed(text.as_bytes()),
            Cow::Owned(text) => Cow::Owned(text.into_bytes()),
        })
        .unwrap_or_else(|_| Response::new(Cow::Borrowed(b"".as_slice())))
}

fn not_found(msg: &'static str) -> Response<Cow<'static, [u8]>> {
    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Cow::Borrowed(msg.as_bytes()))
        .unwrap_or_else(|_| Response::new(Cow::Borrowed(b"".as_slice())))
}

/// Maps image file extensions to HTTP MIME types.
#[must_use]
pub fn mime_for_image(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "gif" => "image/gif",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        _ => "application/octet-stream",
    }
}

/// Minimal RFC 3986 percent-decoder for preview IDs in URL paths.
#[must_use]
pub fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_image_mime_types_and_blocks_preview_traversal() {
        assert_eq!(mime_for_image(Path::new("preview.gif")), "image/gif");
        assert_eq!(mime_for_image(Path::new("preview.JPG")), "image/jpeg");
        assert_eq!(mime_for_image(Path::new("preview.png")), "image/png");
        assert_eq!(mime_for_image(Path::new("preview.webp")), "image/webp");

        let registry = PreviewRegistry::default();
        let bad_req = Request::builder()
            .uri("https://frameui.localhost/preview/..%2Fsecret.png")
            .body(Vec::new())
            .unwrap();
        let resp = serve_ui_request(&registry, "en", &bad_req);
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        let missing_req = Request::builder()
            .uri("https://frameui.localhost/preview/nonexistent")
            .body(Vec::new())
            .unwrap();
        let resp2 = serve_ui_request(&registry, "en", &missing_req);
        assert_eq!(resp2.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn serves_embedded_ui_assets_and_registered_preview() {
        let dir = std::env::temp_dir().join("frame_ui_proto_test");
        let _ = fs::create_dir_all(&dir);
        let gif = dir.join("preview.gif");
        let sample = b"GIF89a";
        fs::write(&gif, sample).unwrap();

        let registry = PreviewRegistry::default();
        let mut map = HashMap::new();
        map.insert("item_0".to_string(), gif.clone());
        registry.replace_all(map);

        let html_req = Request::builder()
            .uri("https://frameui.localhost/index.html")
            .body(Vec::new())
            .unwrap();
        assert_eq!(
            serve_ui_request(&registry, "en", &html_req).status(),
            StatusCode::OK
        );

        let i18n_req = Request::builder()
            .uri("https://frameui.localhost/i18n/zh-CN.json")
            .body(Vec::new())
            .unwrap();
        assert_eq!(
            serve_ui_request(&registry, "en", &i18n_req).status(),
            StatusCode::NOT_FOUND
        );
        let i18n_resp = serve_ui_request(&registry, "zh-CN", &i18n_req);
        assert_eq!(i18n_resp.status(), StatusCode::OK);
        assert_eq!(
            i18n_resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/json; charset=utf-8"
        );
        let value: serde_json::Value = serde_json::from_slice(i18n_resp.body()).unwrap();
        assert_eq!(
            value.get("tray.exit").and_then(serde_json::Value::as_str),
            Some("退出")
        );

        let tr_req = Request::builder()
            .uri("https://frameui.localhost/i18n/tr.json")
            .body(Vec::new())
            .unwrap();
        assert_eq!(
            serve_ui_request(&registry, "en", &tr_req).status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            serve_ui_request(&registry, "zh-CN", &tr_req).status(),
            StatusCode::NOT_FOUND
        );
        let tr_resp = serve_ui_request(&registry, "tr", &tr_req);
        assert_eq!(tr_resp.status(), StatusCode::OK);
        assert_eq!(
            tr_resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/json; charset=utf-8"
        );
        let tr_value: serde_json::Value = serde_json::from_slice(tr_resp.body()).unwrap();
        assert_eq!(
            tr_value
                .get("tray.exit")
                .and_then(serde_json::Value::as_str),
            Some("Çıkış")
        );

        let es_req = Request::builder()
            .uri("https://frameui.localhost/i18n/es.json")
            .body(Vec::new())
            .unwrap();
        for language in ["en", "tr", "zh-CN"] {
            assert_eq!(
                serve_ui_request(&registry, language, &es_req).status(),
                StatusCode::NOT_FOUND
            );
        }
        let es_resp = serve_ui_request(&registry, "es", &es_req);
        assert_eq!(es_resp.status(), StatusCode::OK);
        assert_eq!(
            es_resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/json; charset=utf-8"
        );
        let es_value: serde_json::Value = serde_json::from_slice(es_resp.body()).unwrap();
        assert_eq!(
            es_value
                .get("tray.exit")
                .and_then(serde_json::Value::as_str),
            Some("Salir")
        );

        let prev_req = Request::builder()
            .uri("https://frameui.localhost/preview/item_0")
            .body(Vec::new())
            .unwrap();
        let prev_resp = serve_ui_request(&registry, "en", &prev_req);
        assert_eq!(prev_resp.status(), StatusCode::OK);
        assert_eq!(
            prev_resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "image/gif"
        );
        assert_eq!(&prev_resp.body()[..], sample);

        // Verify `?mode=thumb&v=...` downscales a real PNG into a compact static JPEG with immutable caching.
        let png_path = dir.join("big.png");
        let img = RgbImage::from_fn(800, 450, |x, y| {
            Rgb([(x % 256) as u8, (y % 256) as u8, 128])
        });
        img.save(&png_path).unwrap();
        let mut map2 = HashMap::new();
        map2.insert("thumb_test".to_string(), png_path.clone());
        registry.replace_all(map2);

        let thumb_req = Request::builder()
            .uri("https://frameui.localhost/preview/thumb_test?mode=thumb&v=1_1")
            .body(Vec::new())
            .unwrap();
        let thumb_resp = serve_ui_request(&registry, "en", &thumb_req);
        assert_eq!(thumb_resp.status(), StatusCode::OK);
        assert_eq!(
            thumb_resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "image/jpeg"
        );
        assert_eq!(
            thumb_resp.headers().get(header::CACHE_CONTROL).unwrap(),
            "public, max-age=31536000, immutable"
        );
        assert!(thumb_resp.body().starts_with(&[0xFF, 0xD8, 0xFF]));

        assert!(is_video_preview_path(Path::new("clip.mp4")));
        assert!(is_video_preview_path(Path::new("LOOP.WEBM")));
        assert!(!is_video_preview_path(Path::new("preview.jpg")));

        // Verify corrupt/empty `.mp4` returns `None` + 404 without dumping raw bytes as image.
        let fake_mp4 = dir.join("corrupt.mp4");
        fs::write(&fake_mp4, b"not-a-valid-mp4").unwrap();
        assert!(build_static_thumbnail_jpeg(&fake_mp4).is_none());
        let mut map3 = HashMap::new();
        map3.insert("vid_bad".to_string(), fake_mp4);
        registry.replace_all(map3);
        let bad_vid_req = Request::builder()
            .uri("https://frameui.localhost/preview/vid_bad?mode=thumb&v=1_1")
            .body(Vec::new())
            .unwrap();
        assert_eq!(
            serve_ui_request(&registry, "en", &bad_vid_req).status(),
            StatusCode::NOT_FOUND
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn extracts_jpeg_cover_from_local_mp4_when_available() {
        let Some(sample_str) = std::env::var_os("FRAME_TEST_VIDEO") else {
            return;
        };
        let sample = PathBuf::from(sample_str);
        if !sample.is_file() {
            return;
        }
        let jpeg = build_static_thumbnail_jpeg(&sample)
            .unwrap_or_else(|| panic!("video cover extraction failed for {}", sample.display()));
        assert!(jpeg.starts_with(&[0xFF, 0xD8, 0xFF]));
        assert!(jpeg.len() > 2048);
    }
}
