//! Secure local custom-protocol asset server for WebView2 (`https://frame.localhost/...`),
//! avoiding `file://` CORS restrictions while blocking path traversal outside the wallpaper root.

use std::borrow::Cow;
use std::fs;
use std::path::{Component, Path, PathBuf};

use wry::http::{Request, Response, StatusCode, header};

/// Custom URI scheme registered with WebView2 (`https://frame.localhost/...`).
pub const WALLPAPER_PROTOCOL_SCHEME: &str = "frame";

/// Builds the full entry URL for `relative_entry` (e.g. `"index.html"` -> `"https://frame.localhost/index.html"`).
#[must_use]
pub fn build_entry_url(relative_entry: &str) -> String {
    let clean = relative_entry
        .replace('\\', "/")
        .trim_start_matches("./")
        .trim_start_matches('/')
        .to_string();
    if cfg!(windows) {
        format!("https://{WALLPAPER_PROTOCOL_SCHEME}.localhost/{clean}")
    } else {
        // WebKitGTK serves the scheme itself; only WebView2 maps it to an https host.
        format!("{WALLPAPER_PROTOCOL_SCHEME}://localhost/{clean}")
    }
}

/// First path segment of the addresses of files the user chose.
const USER_FILE_SEGMENT: &str = "__user_file__";

/// Address that stands for `file:///` in the page.
#[must_use]
pub fn user_file_root_url() -> String {
    build_entry_url(&format!("{USER_FILE_SEGMENT}/"))
}

/// The value a page gets for a file or folder the user chose. Like in Wallpaper Engine, the page
/// puts `file:///` before it to load it.
#[must_use]
pub fn user_file_value(path: &Path) -> String {
    let path = path.to_string_lossy().replace('\\', "/");
    let mut out = String::with_capacity(path.len());
    for byte in path.trim_start_matches('/').bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~/".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Finds the file behind a [`user_file_value`], if it is one of `allowed` or inside one of them.
fn resolve_user_file(allowed: &[PathBuf], encoded: &str) -> Option<PathBuf> {
    let once = percent_decode(encoded);
    // Some pages encode the value again.
    [percent_decode(&once), once]
        .into_iter()
        .map(|path| {
            if cfg!(windows) {
                PathBuf::from(path)
            } else {
                Path::new("/").join(path)
            }
        })
        .filter_map(|path| fs::canonicalize(path).ok())
        .find(|path| path.is_file() && allowed.iter().any(|root| path.starts_with(root)))
}

/// Resolves an incoming HTTP request path safely under `root_dir` and returns an HTTP response.
///
/// `user_files` are the canonical paths of the files and folders the user chose for this wallpaper.
/// Nothing else outside `root_dir` is served.
#[must_use]
pub fn serve_local_asset(
    root_dir: &Path,
    user_files: &[PathBuf],
    request: &Request<Vec<u8>>,
) -> Response<Cow<'static, [u8]>> {
    let raw_path = request.uri().path();
    if let Some(encoded) = raw_path
        .trim_start_matches('/')
        .strip_prefix(USER_FILE_SEGMENT)
        .and_then(|rest| rest.strip_prefix('/'))
    {
        return match resolve_user_file(user_files, encoded) {
            Some(path) => file_response(&path),
            None => text_response(StatusCode::FORBIDDEN, "The user did not choose this file"),
        };
    }
    let decoded = percent_decode(raw_path);
    let trimmed = decoded.trim_start_matches('/');
    let rel = if trimmed.is_empty() {
        "index.html"
    } else {
        trimmed
    };

    let Some(safe_path) = resolve_safe_path(root_dir, rel) else {
        return text_response(StatusCode::FORBIDDEN, "Forbidden path");
    };
    file_response(&safe_path)
}

fn file_response(path: &Path) -> Response<Cow<'static, [u8]>> {
    match fs::read(path) {
        Ok(bytes) => {
            let mime = guess_mime_type(path);
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, mime)
                .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
                .header(header::CACHE_CONTROL, "public, max-age=3600")
                .body(Cow::Owned(bytes))
                .unwrap_or_else(|_| {
                    text_response(StatusCode::INTERNAL_SERVER_ERROR, "Response error")
                })
        }
        Err(_) => text_response(StatusCode::NOT_FOUND, "Not found"),
    }
}

fn text_response(status: StatusCode, body: &'static str) -> Response<Cow<'static, [u8]>> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Cow::Borrowed(body.as_bytes()))
        .expect("static HTTP response is valid")
}

/// Resolves `relative` under `root_dir`, rejecting any `..`, drive prefix, or root component.
#[must_use]
pub fn resolve_safe_path(root_dir: &Path, relative: &str) -> Option<PathBuf> {
    let mut clean = PathBuf::new();
    for comp in Path::new(relative).components() {
        match comp {
            Component::Normal(seg) => clean.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if clean.as_os_str().is_empty() {
        return None;
    }
    Some(root_dir.join(clean))
}

/// Minimal percent-decoder for URL paths (handles `%20` spaces and UTF-8 sequences).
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

/// Maps common web wallpaper file extensions to accurate MIME types.
#[must_use]
pub fn guess_mime_type(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "application/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("mp3") => "audio/mpeg",
        Some("ogg") => "audio/ogg",
        Some("wav") => "audio/wav",
        Some("mp4") => "video/mp4",
        Some("webm") => "video/webm",
        Some("ogv") => "video/ogg",
        Some("mov") => "video/quicktime",
        Some("mkv") => "video/x-matroska",
        Some("avif") => "image/avif",
        Some("bmp") => "image/bmp",
        Some("m4a") => "audio/mp4",
        Some("flac") => "audio/flac",
        Some("wasm") => "application/wasm",
        Some("glsl" | "vert" | "frag" | "txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_path_traversal_and_decodes_spaces() {
        let root = Path::new("C:/wallpapers/web1");
        assert_eq!(
            resolve_safe_path(root, "assets/bg image.png"),
            Some(PathBuf::from("C:/wallpapers/web1/assets/bg image.png"))
        );
        assert_eq!(resolve_safe_path(root, "../../Windows/win.ini"), None);
        assert_eq!(percent_decode("/my%20file%20name.js"), "/my file name.js");
        assert_eq!(
            build_entry_url(r".\sub\index.html"),
            if cfg!(windows) {
                "https://frame.localhost/sub/index.html"
            } else {
                "frame://localhost/sub/index.html"
            }
        );
    }

    #[test]
    fn serves_only_the_files_the_user_chose() {
        let dir = std::env::temp_dir().join(format!("frame-user-files-{}", std::process::id()));
        let folder = dir.join("mis fotos");
        fs::create_dir_all(&folder).expect("dir");
        let photo = folder.join("año 100%.png");
        let secret = dir.join("secret.txt");
        fs::write(&photo, "photo").expect("write");
        fs::write(&secret, "secret").expect("write");
        let allowed = [fs::canonicalize(&folder).expect("canonical")];
        let status = |encoded: &str| {
            let request = Request::builder()
                .uri(format!("frame://localhost/{USER_FILE_SEGMENT}/{encoded}"))
                .body(Vec::new())
                .expect("request");
            serve_local_asset(&dir, &allowed, &request).status()
        };
        let value = user_file_value(&photo);
        assert!(value.ends_with("mis%20fotos/a%C3%B1o%20100%25.png"));
        assert!(!value.starts_with('/'));
        assert_eq!(status(&value), StatusCode::OK);
        assert_eq!(status(&value.replace('%', "%25")), StatusCode::OK);
        assert_eq!(status(&user_file_value(&secret)), StatusCode::FORBIDDEN);
        let around = format!("{}/../secret.txt", user_file_value(&folder));
        assert_eq!(status(&around), StatusCode::FORBIDDEN);
        assert_eq!(status(&user_file_value(&folder)), StatusCode::FORBIDDEN);
        fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn maps_common_web_mime_types() {
        assert_eq!(
            guess_mime_type(Path::new("index.html")),
            "text/html; charset=utf-8"
        );
        assert_eq!(
            guess_mime_type(Path::new("app.mjs")),
            "application/javascript; charset=utf-8"
        );
        assert_eq!(
            guess_mime_type(Path::new("shader.wasm")),
            "application/wasm"
        );
    }
}
