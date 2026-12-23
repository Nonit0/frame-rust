//! Native Windows `WinHttp` Steam Workshop client (AppID `431960`) and automatic
//! Workshop folder download watcher.
//!
//! Fetches public Wallpaper Engine Workshop listings from `steamcommunity.com` without
//! requiring an API key or Valve's proprietary Steamworks SDK, opens items in the user's
//! own Steam client (`steam://url/CommunityFilePage/<id>`) for 1-click legal subscription,
//! and watches `steamapps/workshop/content/431960` so newly downloaded wallpapers appear
//! automatically in `Installed`.

use std::collections::BTreeSet;
#[cfg(windows)]
use std::ffi::c_void;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
#[cfg(windows)]
use windows::Win32::Networking::WinHttp::{
    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE, WinHttpCloseHandle, WinHttpConnect,
    WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable, WinHttpReadData,
    WinHttpReceiveResponse, WinHttpSendRequest,
};
#[cfg(windows)]
use windows::Win32::UI::Shell::ShellExecuteW;
#[cfg(windows)]
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
#[cfg(windows)]
use windows::core::PCWSTR;

const STEAM_HOST: &str = "steamcommunity.com";
const STEAM_API_HOST: &str = "api.steampowered.com";
const WE_APP_ID: u32 = 431_960;

/// Extracts a numeric Steam Workshop ID when `search` is either a raw Workshop ID
/// (e.g. `"3493548690"`) or a Steam Workshop URL (`sharedfiles/filedetails/?id=3493548690`,
/// `steam://url/CommunityFilePage/3493548690`).
#[must_use]
pub fn extract_workshop_id_query(search: &str) -> Option<String> {
    let trimmed = search.trim();
    if trimmed.is_empty() {
        return None;
    }
    if (6..=15).contains(&trimmed.len()) && trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Some(trimmed.to_string());
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(pos) = lower.find("id=") {
        let rest = &trimmed[pos + 3..];
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if (6..=15).contains(&digits.len()) {
            return Some(digits);
        }
    }
    if let Some(pos) = lower.find("communityfilepage/") {
        let rest = &trimmed[pos + "communityfilepage/".len()..];
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if (6..=15).contains(&digits.len()) {
            return Some(digits);
        }
    }
    None
}

/// Query parameters for browsing Wallpaper Engine Steam Workshop items.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkshopQuery {
    /// Sort mode: `"trend"`, `"toprated"`, `"mostrecent"`, or `"totaluniquesubscribers"`.
    #[serde(default = "default_sort")]
    pub sort: String,
    /// Optional search query text.
    #[serde(default)]
    pub search: String,
    /// Optional Wallpaper type tag (`"Scene"`, `"Video"`, `"Web"`, `"Application"`, or `""`).
    #[serde(default)]
    pub wallpaper_type: String,
    /// Age rating tag (`"Everyone"`, `"Questionable"`, `"Mature"`, or `"All"`).
    #[serde(default = "default_rating")]
    pub age_rating: String,
    /// Additional Steam Workshop required tags (e.g. resolution, genre, `Audio Responsive`, `Approved`).
    #[serde(default)]
    pub required_tags: Vec<String>,
    /// When `true`, excludes items tagged `Anime` via Steam's `excludedtags[]` query parameter.
    #[serde(default)]
    pub hide_anime: bool,
    /// 1-based page number.
    #[serde(default = "default_page")]
    pub page: u32,
}

fn default_sort() -> String {
    "trend".to_string()
}

fn default_rating() -> String {
    "Everyone".to_string()
}

fn default_page() -> u32 {
    1
}

/// One parsed Wallpaper Engine Steam Workshop catalog entry.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkshopItem {
    /// Steam Workshop `publishedfileid`.
    pub id: String,
    /// Display title.
    pub title: String,
    /// Short description snippet.
    pub description: String,
    /// High-resolution 16:9 Steam CDN thumbnail URL.
    pub preview_url: String,
    /// Compressed/installed file size in bytes (when reported).
    pub file_size_bytes: u64,
    /// Current subscriber count.
    pub subscriptions: u64,
    /// Detected wallpaper type tag (`Scene`, `Video`, `Web`, `Application`).
    pub wallpaper_type: String,
    /// Detected resolution tag (e.g. `3840 x 2160`), if present.
    pub resolution: Option<String>,
    /// Cleaned display tags.
    pub tags: Vec<String>,
    /// `true` if this Workshop ID is already installed in the local library.
    pub installed: bool,
}

/// Page result sent from the background fetch thread to `frame-ui`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkshopPageResult {
    /// Echoed query parameters.
    pub query: WorkshopQuery,
    /// Current 1-based page number.
    pub page: u32,
    /// Total pages available.
    pub total_pages: u32,
    /// Total matching items on Steam Workshop.
    pub total_count: u64,
    /// Parsed items for this page.
    pub items: Vec<WorkshopItem>,
    /// Error message if the fetch failed.
    pub error: Option<String>,
}

/// RAII wrapper around a WinHTTP `HINTERNET` (`*mut c_void`) handle.
#[cfg(windows)]
struct OwnedWinHttp(*mut c_void);

#[cfg(windows)]
impl OwnedWinHttp {
    fn new(ptr: *mut c_void) -> Option<Self> {
        if ptr.is_null() { None } else { Some(Self(ptr)) }
    }
}

#[cfg(windows)]
impl Drop for OwnedWinHttp {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was returned by a `WinHttpOpen*`/`WinHttpConnect` call and owned here.
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

/// Builds the Steam Community Workshop browse request path for `query`.
#[must_use]
pub fn build_workshop_request_path(query: &WorkshopQuery) -> String {
    let sort = match query.sort.as_str() {
        "toprated" | "mostrecent" | "totaluniquesubscribers" | "trend" => query.sort.as_str(),
        _ => "trend",
    };
    let page = query.page.clamp(1, 1000);
    let mut path = format!(
        "/workshop/browse/?appid={WE_APP_ID}&browsesort={sort}&section=readytouseitems&actualsort={sort}&p={page}&numperpage=30"
    );
    if sort == "trend" {
        path.push_str("&days=7");
    }
    let trimmed = query.search.trim();
    if !trimmed.is_empty() {
        path.push_str("&searchtext=");
        path.push_str(&percent_encode(trimmed));
    }
    let wp_type = query.wallpaper_type.trim();
    if !wp_type.is_empty() && !wp_type.eq_ignore_ascii_case("all") {
        path.push_str("&requiredtags%5B%5D=");
        path.push_str(&percent_encode(wp_type));
    }
    let rating = query.age_rating.trim();
    if !rating.is_empty() && !rating.eq_ignore_ascii_case("all") {
        path.push_str("&requiredtags%5B%5D=");
        path.push_str(&percent_encode(rating));
    }
    for tag in &query.required_tags {
        let t = tag.trim();
        let excluded = query.hide_anime && t.eq_ignore_ascii_case("anime");
        if !t.is_empty() && !excluded {
            path.push_str("&requiredtags%5B%5D=");
            path.push_str(&percent_encode(t));
        }
    }
    if query.hide_anime {
        path.push_str("&excludedtags%5B%5D=Anime");
    }
    path
}

/// Fetches and parses a page of public Steam Workshop Wallpaper Engine entries via Windows `WinHttp`.
///
/// When `query.search` is a direct Workshop ID (e.g. `3493548690`) or Steam Workshop URL, resolves
/// that exact item directly through Valve's public keyless `GetPublishedFileDetails` endpoint.
pub fn fetch_workshop_page(
    query: &WorkshopQuery,
    installed_ids: &BTreeSet<String>,
) -> WorkshopPageResult {
    if let Some(id) = extract_workshop_id_query(&query.search) {
        return fetch_workshop_item_by_id(&id, query, installed_ids);
    }
    let req_path = build_workshop_request_path(query);
    match https_get(STEAM_HOST, &req_path) {
        Ok(html) => match parse_workshop_html(&html, query, installed_ids) {
            Ok(res) => res,
            Err(err) => WorkshopPageResult {
                query: query.clone(),
                page: query.page.max(1),
                total_pages: 1,
                total_count: 0,
                items: Vec::new(),
                error: Some(err),
            },
        },
        Err(err) => WorkshopPageResult {
            query: query.clone(),
            page: query.page.max(1),
            total_pages: 1,
            total_count: 0,
            items: Vec::new(),
            error: Some(err),
        },
    }
}

fn fetch_workshop_item_by_id(
    workshop_id: &str,
    query: &WorkshopQuery,
    installed_ids: &BTreeSet<String>,
) -> WorkshopPageResult {
    let form_body = format!("itemcount=1&publishedfileids%5B0%5D={workshop_id}");
    match https_post_form(
        STEAM_API_HOST,
        "/ISteamRemoteStorage/GetPublishedFileDetails/v1/",
        &form_body,
    ) {
        Ok(json_body) => {
            match parse_published_file_details_json(&json_body, query, installed_ids) {
                Ok(res) => res,
                Err(err) => WorkshopPageResult {
                    query: query.clone(),
                    page: 1,
                    total_pages: 1,
                    total_count: 0,
                    items: Vec::new(),
                    error: Some(err),
                },
            }
        }
        Err(err) => WorkshopPageResult {
            query: query.clone(),
            page: 1,
            total_pages: 1,
            total_count: 0,
            items: Vec::new(),
            error: Some(err),
        },
    }
}

/// Parses Steam's public `ISteamRemoteStorage/GetPublishedFileDetails/v1/` JSON response into a
/// single-item [`WorkshopPageResult`] (verifying `consumer_app_id == 431960`).
pub fn parse_published_file_details_json(
    json_str: &str,
    query: &WorkshopQuery,
    installed_ids: &BTreeSet<String>,
) -> Result<WorkshopPageResult, String> {
    let root: Value = serde_json::from_str(json_str)
        .map_err(|e| format!("Failed to parse Steam Workshop item response: {e}"))?;
    let detail = root
        .get("response")
        .and_then(|r| r.get("publishedfiledetails"))
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .ok_or_else(|| "Steam Workshop item was not found".to_string())?;

    let result_code = detail.get("result").and_then(Value::as_u64).unwrap_or(0);
    if result_code != 1 {
        return Ok(WorkshopPageResult {
            query: query.clone(),
            page: 1,
            total_pages: 1,
            total_count: 0,
            items: Vec::new(),
            error: None,
        });
    }
    let app_id = detail
        .get("consumer_app_id")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if app_id != u64::from(WE_APP_ID) {
        return Ok(WorkshopPageResult {
            query: query.clone(),
            page: 1,
            total_pages: 1,
            total_count: 0,
            items: Vec::new(),
            error: Some(format!(
                "Workshop ID is not a Wallpaper Engine item (AppID {app_id})"
            )),
        });
    }

    let id = detail
        .get("publishedfileid")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let title = detail
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("Untitled")
        .trim()
        .to_string();
    let description = detail
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .chars()
        .take(240)
        .collect::<String>();
    let raw_preview = detail
        .get("preview_url")
        .and_then(Value::as_str)
        .unwrap_or("");
    let preview_url = if raw_preview.is_empty() {
        String::new()
    } else if raw_preview.contains('?') {
        raw_preview.to_string()
    } else {
        format!(
            "{raw_preview}?imw=512&imh=288&ima=fit&impolicy=Letterbox&imcolor=%23000000&letterbox=false"
        )
    };
    let file_size_bytes = detail
        .get("file_size")
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
        })
        .unwrap_or(0);
    let subscriptions = detail
        .get("subscriptions")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let mut tags = Vec::new();
    let mut wallpaper_type = "Scene".to_string();
    let mut resolution = None;
    if let Some(arr) = detail.get("tags").and_then(Value::as_array) {
        for t in arr {
            let name = t
                .get("tag")
                .or_else(|| t.get("display_name"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if name.is_empty() {
                continue;
            }
            match name {
                "Scene" | "Video" | "Web" | "Application" => {
                    wallpaper_type = name.to_string();
                }
                r if r.contains(" x ") || r.contains("4K") || r.contains("Dual") => {
                    resolution = Some(r.to_string());
                }
                "Wallpaper" => {}
                other => tags.push(other.to_string()),
            }
        }
    }

    let item = WorkshopItem {
        installed: installed_ids.contains(&id),
        id,
        title,
        description,
        preview_url,
        file_size_bytes,
        subscriptions,
        wallpaper_type,
        resolution,
        tags,
    };
    Ok(WorkshopPageResult {
        query: query.clone(),
        page: 1,
        total_pages: 1,
        total_count: 1,
        items: vec![item],
        error: None,
    })
}

/// Launches a validated `steam://` or `https://` URI using Win32 `ShellExecuteW` so the
/// target application (Steam client or default browser) activates cleanly in the foreground.
pub fn open_external_uri(uri: &str) -> Result<(), String> {
    let trimmed = uri.trim();
    if !(trimmed.starts_with("steam://") || trimmed.starts_with("https://")) {
        return Err(format!("refusing unsupported URI scheme `{trimmed}`"));
    }
    open_with_shell(trimmed)
}

/// Opens a URI or a folder with the program the user has set for it.
#[cfg(target_os = "linux")]
pub(crate) fn open_with_shell(target: &str) -> Result<(), String> {
    let mut child = std::process::Command::new("xdg-open")
        .arg(target)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|err| format!("cannot run xdg-open: {err}"))?;
    // It can stay in the foreground as long as the program it starts.
    std::thread::spawn(move || child.wait());
    Ok(())
}

#[cfg(windows)]
fn open_with_shell(trimmed: &str) -> Result<(), String> {
    let verb = encode_wide("open");
    let target = encode_wide(trimmed);
    // SAFETY: Valid NUL-terminated UTF-16 strings passed to `ShellExecuteW`.
    let code = unsafe {
        ShellExecuteW(
            None,
            PCWSTR::from_raw(verb.as_ptr()),
            PCWSTR::from_raw(target.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
        .0 as isize
    };
    if code <= 32 {
        return Err(format!(
            "ShellExecuteW failed for `{trimmed}` (code={code})"
        ));
    }
    Ok(())
}

/// Opens a Steam Workshop item directly in the user's installed Steam client via `steam://` URI
/// so WE owners can legally subscribe & download it with one click.
pub fn open_in_steam_client(workshop_id: &str) -> Result<(), String> {
    if !workshop_id.chars().all(|c| c.is_ascii_digit()) || workshop_id.is_empty() {
        return Err(format!("invalid Steam Workshop ID `{workshop_id}`"));
    }
    open_external_uri(&format!("steam://url/CommunityFilePage/{workshop_id}"))
}

/// Opens a Steam Workshop item page in the user's default web browser (`steamcommunity.com`).
pub fn open_in_browser(workshop_id: &str) -> Result<(), String> {
    if !workshop_id.chars().all(|c| c.is_ascii_digit()) || workshop_id.is_empty() {
        return Err(format!("invalid Steam Workshop ID `{workshop_id}`"));
    }
    open_external_uri(&format!(
        "https://steamcommunity.com/sharedfiles/filedetails/?id={workshop_id}"
    ))
}

/// Lightweight snapshot watcher for `steamapps/workshop/content/431960`,
/// `steamapps/workshop/downloads/431960`, and `steamapps/workshop/appworkshop_431960.acf` so
/// newly subscribed Steam Workshop items report subscription/download state and automatically
/// appear in `Installed` without manual Refresh.
#[derive(Debug, Default)]
pub struct WorkshopFolderWatcher {
    root: Option<PathBuf>,
    downloads_root: Option<PathBuf>,
    acf_path: Option<PathBuf>,
    last_acf_stamp: Option<(u64, std::time::SystemTime)>,
    known_ready_ids: BTreeSet<String>,
    known_downloading_ids: BTreeSet<String>,
    known_subscribed_ids: BTreeSet<String>,
}

impl WorkshopFolderWatcher {
    /// Initializes the watcher from the detected Steam Workshop `431960` directory, if present.
    #[must_use]
    pub fn new(root: Option<PathBuf>) -> Self {
        let workshop_base = root
            .as_ref()
            .and_then(|r| r.parent()) // content
            .and_then(|p| p.parent()) // workshop
            .map(Path::to_path_buf);
        let downloads_root = workshop_base
            .as_ref()
            .map(|ws| ws.join("downloads").join("431960"));
        let acf_path = workshop_base
            .as_ref()
            .map(|ws| ws.join("appworkshop_431960.acf"));
        let mut w = Self {
            root,
            downloads_root,
            acf_path,
            last_acf_stamp: None,
            known_ready_ids: BTreeSet::new(),
            known_downloading_ids: BTreeSet::new(),
            known_subscribed_ids: BTreeSet::new(),
        };
        w.known_ready_ids = w.scan_ready_ids();
        w.known_downloading_ids = w.scan_downloading_ids();
        w.last_acf_stamp = w.acf_file_stamp();
        w.known_subscribed_ids = w.scan_subscribed_ids();
        w
    }

    fn acf_file_stamp(&self) -> Option<(u64, std::time::SystemTime)> {
        let meta = fs::metadata(self.acf_path.as_ref()?).ok()?;
        Some((meta.len(), meta.modified().ok()?))
    }

    /// Detects newly subscribed Steam Workshop IDs written to `appworkshop_431960.acf` even
    /// before Steam finishes downloading their payload into `content/431960`.
    pub fn poll_newly_subscribed(&mut self) -> Vec<String> {
        let stamp = self.acf_file_stamp();
        if stamp.is_some() && stamp == self.last_acf_stamp {
            return Vec::new();
        }
        self.last_acf_stamp = stamp;
        let current = self.scan_subscribed_ids();
        if current == self.known_subscribed_ids {
            return Vec::new();
        }
        let added: Vec<String> = current
            .difference(&self.known_subscribed_ids)
            .filter(|id| !self.known_ready_ids.contains(*id))
            .cloned()
            .collect();
        self.known_subscribed_ids = current;
        added
    }

    fn scan_subscribed_ids(&self) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        let Some(ref acf) = self.acf_path else {
            return out;
        };
        let Ok(text) = fs::read_to_string(acf) else {
            return out;
        };
        // Parse Valve VDF section `"WorkshopItemDetails"` / `"WorkshopItemsInstalled"` keys
        // (each entry line starts with a quoted numeric Workshop ID like `"\t\t\"3540781237\""`).
        let mut in_section = false;
        let mut depth: i32 = 0;
        for raw_line in text.lines() {
            let line = raw_line.trim();
            if !in_section {
                if line.eq_ignore_ascii_case("\"WorkshopItemDetails\"")
                    || line.eq_ignore_ascii_case("\"WorkshopItemsInstalled\"")
                {
                    in_section = true;
                    depth = 0;
                }
                continue;
            }
            if line == "{" {
                depth += 1;
                continue;
            }
            if line == "}" {
                depth -= 1;
                if depth <= 0 {
                    in_section = false;
                }
                continue;
            }
            if depth == 1
                && let Some(id) = line.strip_prefix('"').and_then(|s| s.strip_suffix('"'))
                && !id.is_empty()
                && id.chars().all(|c| c.is_ascii_digit())
            {
                out.insert(id.to_string());
            }
        }
        out
    }

    /// Detects newly started Steam Workshop downloads in `steamapps/workshop/downloads/431960`.
    pub fn poll_downloading(&mut self) -> Vec<String> {
        let current = self.scan_downloading_ids();
        if current == self.known_downloading_ids {
            return Vec::new();
        }
        let started: Vec<String> = current
            .difference(&self.known_downloading_ids)
            .cloned()
            .collect();
        self.known_downloading_ids = current;
        started
    }

    fn scan_downloading_ids(&self) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        let Some(ref root) = self.downloads_root else {
            return out;
        };
        let Ok(entries) = fs::read_dir(root) else {
            return out;
        };
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str()
                && !name.is_empty()
                && name.chars().all(|c| c.is_ascii_digit())
            {
                out.insert(name.to_string());
            }
        }
        out
    }

    /// Re-scans the Workshop directory and returns any newly completed Workshop item IDs
    /// (folders that now contain `project.json`) or `None` if nothing changed.
    pub fn poll_changes(&mut self) -> Option<Vec<String>> {
        let current = self.scan_ready_ids();
        if current == self.known_ready_ids {
            return None;
        }
        let added: Vec<String> = current.difference(&self.known_ready_ids).cloned().collect();
        self.known_ready_ids = current;
        Some(added)
    }

    fn scan_ready_ids(&self) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        let Some(ref root) = self.root else {
            return out;
        };
        let Ok(entries) = fs::read_dir(root) else {
            return out;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir()
                && path.join("project.json").is_file()
                && let Some(name) = path.file_name().and_then(|n| n.to_str())
            {
                out.insert(name.to_string());
            }
        }
        out
    }
}

#[cfg(target_os = "linux")]
const fn steam_request<'a>(host: &'a str, path: &'a str, max_bytes: usize) -> crate::http::Get<'a> {
    crate::http::Get {
        host,
        path,
        user_agent: concat!(
            "frame-rust/",
            env!("CARGO_PKG_VERSION"),
            " (X11; Linux x86_64)"
        ),
        max_bytes,
        allow_redirects: true,
    }
}

#[cfg(target_os = "linux")]
fn https_get(host: &str, path: &str) -> Result<String, String> {
    let mut body = Vec::with_capacity(128 * 1024);
    steam_request(host, path, 4 * 1024 * 1024)
        .stream(|chunk, _| {
            body.extend_from_slice(chunk);
            Ok(())
        })
        .map_err(|err| format!("Failed to reach Steam Workshop: {err}"))?;
    Ok(String::from_utf8_lossy(&body).into_owned())
}

#[cfg(target_os = "linux")]
fn https_post_form(host: &str, path: &str, form_body: &str) -> Result<String, String> {
    let mut body = Vec::with_capacity(16 * 1024);
    steam_request(host, path, 512 * 1024)
        .post_form(form_body, |chunk, _| {
            body.extend_from_slice(chunk);
            Ok(())
        })
        .map_err(|err| format!("Failed to reach Steam Workshop API: {err}"))?;
    Ok(String::from_utf8_lossy(&body).into_owned())
}

#[cfg(windows)]
fn https_get(host: &str, path: &str) -> Result<String, String> {
    let ua = encode_wide(concat!(
        "frame-rust/",
        env!("CARGO_PKG_VERSION"),
        " (Windows NT 10.0; Win64; x64)"
    ));
    let host_w = encode_wide(host);
    let verb_w = encode_wide("GET");
    let path_w = encode_wide(path);

    // SAFETY: Standard WinHTTP session -> connection -> HTTPS request lifecycle wrapped in RAII guards.
    let session = OwnedWinHttp::new(unsafe {
        WinHttpOpen(
            PCWSTR::from_raw(ua.as_ptr()),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        )
    })
    .ok_or_else(|| "WinHttpOpen failed".to_string())?;

    // SAFETY: `session.0` is a valid WinHTTP session handle and `host_w` is NUL-terminated UTF-16.
    let connect = OwnedWinHttp::new(unsafe {
        WinHttpConnect(session.0, PCWSTR::from_raw(host_w.as_ptr()), 443, 0)
    })
    .ok_or_else(|| format!("WinHttpConnect({host}) failed"))?;

    // SAFETY: `connect.0` is a valid WinHTTP connection handle; using HTTPS (`WINHTTP_FLAG_SECURE`).
    let request = OwnedWinHttp::new(unsafe {
        WinHttpOpenRequest(
            connect.0,
            PCWSTR::from_raw(verb_w.as_ptr()),
            PCWSTR::from_raw(path_w.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        )
    })
    .ok_or_else(|| "WinHttpOpenRequest failed".to_string())?;

    // SAFETY: Sending an empty-body HTTPS GET request on our valid `request.0` handle.
    unsafe { WinHttpSendRequest(request.0, None, None, 0, 0, 0) }
        .map_err(|e| format!("Failed to reach Steam Workshop: {e}"))?;

    // SAFETY: Waiting for response headers on our sent request handle.
    unsafe { WinHttpReceiveResponse(request.0, std::ptr::null_mut()) }
        .map_err(|e| format!("Steam Workshop response error: {e}"))?;

    let mut body: Vec<u8> = Vec::with_capacity(128 * 1024);
    const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;

    loop {
        let mut avail: u32 = 0;
        // SAFETY: Querying available buffered response bytes into local `avail`.
        unsafe { WinHttpQueryDataAvailable(request.0, &mut avail) }
            .map_err(|e| format!("WinHttpQueryDataAvailable failed: {e}"))?;
        if avail == 0 {
            break;
        }
        let to_read = (avail as usize).min(64 * 1024);
        if body.len() + to_read > MAX_BODY_BYTES {
            break;
        }
        let start = body.len();
        body.resize(start + to_read, 0);
        let mut read_now: u32 = 0;
        // SAFETY: `body[start..]` has length `to_read` writable bytes.
        unsafe {
            WinHttpReadData(
                request.0,
                body[start..].as_mut_ptr().cast(),
                to_read as u32,
                &mut read_now,
            )
        }
        .map_err(|e| format!("WinHttpReadData failed: {e}"))?;
        body.truncate(start + read_now as usize);
        if read_now == 0 {
            break;
        }
    }

    Ok(String::from_utf8_lossy(&body).into_owned())
}

#[cfg(windows)]
fn https_post_form(host: &str, path: &str, form_body: &str) -> Result<String, String> {
    let ua = encode_wide(concat!(
        "frame-rust/",
        env!("CARGO_PKG_VERSION"),
        " (Windows NT 10.0; Win64; x64)"
    ));
    let host_w = encode_wide(host);
    let verb_w = encode_wide("POST");
    let path_w = encode_wide(path);
    let headers_w = encode_wide("Content-Type: application/x-www-form-urlencoded\r\n");

    // SAFETY: Standard WinHTTP session -> connection -> HTTPS POST lifecycle wrapped in RAII guards.
    let session = OwnedWinHttp::new(unsafe {
        WinHttpOpen(
            PCWSTR::from_raw(ua.as_ptr()),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        )
    })
    .ok_or_else(|| "WinHttpOpen failed".to_string())?;

    // SAFETY: `session.0` is a valid WinHTTP session handle and `host_w` is NUL-terminated UTF-16.
    let connect = OwnedWinHttp::new(unsafe {
        WinHttpConnect(session.0, PCWSTR::from_raw(host_w.as_ptr()), 443, 0)
    })
    .ok_or_else(|| format!("WinHttpConnect({host}) failed"))?;

    // SAFETY: `connect.0` is a valid WinHTTP connection handle; using HTTPS (`WINHTTP_FLAG_SECURE`).
    let request = OwnedWinHttp::new(unsafe {
        WinHttpOpenRequest(
            connect.0,
            PCWSTR::from_raw(verb_w.as_ptr()),
            PCWSTR::from_raw(path_w.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        )
    })
    .ok_or_else(|| "WinHttpOpenRequest failed".to_string())?;

    let body_bytes = form_body.as_bytes();
    let header_slice = &headers_w[..headers_w.len().saturating_sub(1)];
    // SAFETY: Sending a valid UTF-8 form body with matching byte length and valid UTF-16 header slice.
    unsafe {
        WinHttpSendRequest(
            request.0,
            Some(header_slice),
            Some(body_bytes.as_ptr().cast()),
            body_bytes.len() as u32,
            body_bytes.len() as u32,
            0,
        )
    }
    .map_err(|e| format!("Failed to reach Steam Workshop API: {e}"))?;

    // SAFETY: Waiting for response headers on our sent request handle.
    unsafe { WinHttpReceiveResponse(request.0, std::ptr::null_mut()) }
        .map_err(|e| format!("Steam Workshop API response error: {e}"))?;

    let mut body: Vec<u8> = Vec::with_capacity(16 * 1024);
    const MAX_BODY_BYTES: usize = 512 * 1024;
    loop {
        let mut avail: u32 = 0;
        // SAFETY: Querying available buffered response bytes into local `avail`.
        unsafe { WinHttpQueryDataAvailable(request.0, &mut avail) }
            .map_err(|e| format!("WinHttpQueryDataAvailable failed: {e}"))?;
        if avail == 0 {
            break;
        }
        let to_read = (avail as usize).min(64 * 1024);
        if body.len() + to_read > MAX_BODY_BYTES {
            break;
        }
        let start = body.len();
        body.resize(start + to_read, 0);
        let mut read_now: u32 = 0;
        // SAFETY: `body[start..]` has length `to_read` writable bytes.
        unsafe {
            WinHttpReadData(
                request.0,
                body[start..].as_mut_ptr().cast(),
                to_read as u32,
                &mut read_now,
            )
        }
        .map_err(|e| format!("WinHttpReadData failed: {e}"))?;
        body.truncate(start + read_now as usize);
        if read_now == 0 {
            break;
        }
    }

    Ok(String::from_utf8_lossy(&body).into_owned())
}

/// Parses Steam Workshop's embedded SSR JSON object (`{"eresult":1,...,"results":[...]}`).
pub fn parse_workshop_html(
    html: &str,
    query: &WorkshopQuery,
    installed_ids: &BTreeSet<String>,
) -> Result<WorkshopPageResult, String> {
    let json_val = extract_ssr_results_json(html)
        .ok_or_else(|| "Steam Workshop listing format was not found in response".to_string())?;

    let page = json_val
        .get("current_page")
        .and_then(Value::as_u64)
        .unwrap_or(query.page.max(1) as u64) as u32;
    let total_pages = json_val
        .get("total_pages")
        .and_then(Value::as_u64)
        .unwrap_or(1) as u32;
    let total_count = json_val
        .get("total_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let results = json_val
        .get("results")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut items = Vec::with_capacity(results.len());
    for entry in results {
        let Some(id) = entry.get("publishedfileid").and_then(Value::as_str) else {
            continue;
        };
        let title = entry
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("Untitled")
            .trim()
            .to_string();
        let description = entry
            .get("short_description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let raw_preview = entry
            .get("preview_url")
            .and_then(Value::as_str)
            .unwrap_or("");
        let preview_url = if raw_preview.is_empty() {
            String::new()
        } else if raw_preview.contains('?') {
            raw_preview.to_string()
        } else {
            format!(
                "{raw_preview}?imw=512&imh=288&ima=fit&impolicy=Letterbox&imcolor=%23000000&letterbox=false"
            )
        };
        let file_size_bytes = entry
            .get("file_size")
            .and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
            })
            .unwrap_or(0);
        let subscriptions = entry
            .get("subscriptions")
            .and_then(Value::as_u64)
            .unwrap_or(0);

        let mut tags = Vec::new();
        let mut wallpaper_type = "Scene".to_string();
        let mut resolution = None;

        if let Some(arr) = entry.get("tags").and_then(Value::as_array) {
            for t in arr {
                let name = t
                    .get("display_name")
                    .or_else(|| t.get("tag"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if name.is_empty() {
                    continue;
                }
                match name {
                    "Scene" | "Video" | "Web" | "Application" => {
                        wallpaper_type = name.to_string();
                    }
                    r if r.contains(" x ") || r.contains("4K") || r.contains("Dual") => {
                        resolution = Some(r.to_string());
                    }
                    "Wallpaper" => {}
                    other => tags.push(other.to_string()),
                }
            }
        }

        if query.hide_anime && tags.iter().any(|t| t.eq_ignore_ascii_case("anime")) {
            continue;
        }

        items.push(WorkshopItem {
            id: id.to_string(),
            title,
            description,
            preview_url,
            file_size_bytes,
            subscriptions,
            wallpaper_type,
            resolution,
            tags,
            installed: installed_ids.contains(id),
        });
    }

    Ok(WorkshopPageResult {
        query: query.clone(),
        page,
        total_pages,
        total_count,
        items,
        error: None,
    })
}

/// Extracts the balanced JSON object containing `"eresult":1` and `"results":[...]`
/// from either raw JSON or backslash-escaped SSR string data in Steam HTML.
fn extract_ssr_results_json(html: &str) -> Option<Value> {
    // 1. Check escaped SSR JSON inside Steam's React hydration payload (`\"eresult\":1`).
    if let Some(marker) = html.find(r#"{\"eresult\":1,"#) {
        let slice = &html[marker..];
        let mut raw = String::with_capacity(64 * 1024);
        let mut chars = slice.chars().peekable();
        let mut depth: i32 = 0;
        let mut in_str = false;

        while let Some(c) = chars.next() {
            // Unescape one JS-string layer (`\"` -> `"`, `\\` -> `\`).
            let ch = if c == '\\' {
                match chars.peek().copied() {
                    Some('"') => {
                        chars.next();
                        '"'
                    }
                    Some('\\') => {
                        chars.next();
                        '\\'
                    }
                    Some('/') => {
                        chars.next();
                        '/'
                    }
                    _ => c,
                }
            } else {
                c
            };

            raw.push(ch);
            if ch == '"' {
                // Count trailing backslashes before this quote inside `raw` (excluding `ch` itself).
                let bs = raw[..raw.len() - 1]
                    .chars()
                    .rev()
                    .take_while(|&x| x == '\\')
                    .count();
                if bs % 2 == 0 {
                    in_str = !in_str;
                }
            } else if !in_str {
                if ch == '{' {
                    depth += 1;
                } else if ch == '}' {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
            }
            if raw.len() > 1_500_000 {
                break;
            }
        }
        if let Ok(v) = serde_json::from_str::<Value>(&raw)
            && v.get("results").is_some()
        {
            return Some(v);
        }
    }

    // 2. Fallback: unescaped JSON (`{"eresult":1,`).
    if let Some(marker) = html.find(r#"{"eresult":1,"#) {
        let slice = &html[marker..];
        let mut depth: i32 = 0;
        let mut in_str = false;
        let mut escaped = false;
        let mut end = 0;
        for (i, ch) in slice.char_indices() {
            if in_str {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    in_str = false;
                }
            } else {
                match ch {
                    '"' => in_str = true,
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            end = i + 1;
                            break;
                        }
                    }
                    _ => {}
                }
            }
        }
        if end > 0
            && let Ok(v) = serde_json::from_str::<Value>(&slice[..end])
            && v.get("results").is_some()
        {
            return Some(v);
        }
    }

    None
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push_str("%20"),
            other => {
                out.push_str(&format!("%{other:02X}"));
            }
        }
    }
    out
}

#[cfg(windows)]
fn encode_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Resolves the default Steam Workshop `431960` root directory if Steam WE is detected.
#[must_use]
pub fn detect_workshop_dir(we_assets_override: Option<&Path>) -> Option<PathBuf> {
    if let Some(paths) = frame_scene::auto_detect_wallpaper_engine_paths()
        && paths.workshop_dir.is_dir()
    {
        return Some(paths.workshop_dir);
    }
    if let Some(assets) = we_assets_override {
        // Check sibling Steam workshop path (`.../steamapps/common/wallpaper_engine/assets` -> `.../steamapps/workshop/content/431960`).
        let candidate = assets
            .parent()
            .and_then(Path::parent)
            .and_then(Path::parent)
            .map(|steamapps| steamapps.join("workshop").join("content").join("431960"));
        if let Some(c) = candidate
            && c.is_dir()
        {
            return Some(c);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_encoded_workshop_browse_url() {
        let q = WorkshopQuery {
            sort: "trend".into(),
            search: "cyberpunk cat".into(),
            wallpaper_type: "Scene".into(),
            age_rating: "Everyone".into(),
            required_tags: vec!["3840 x 2160".into(), "Anime".into()],
            hide_anime: false,
            page: 2,
        };
        let url = build_workshop_request_path(&q);
        assert!(url.contains("appid=431960"));
        assert!(url.contains("p=2"));
        assert!(url.contains("searchtext=cyberpunk%20cat"));
        assert!(url.contains("requiredtags%5B%5D=Scene"));
        assert!(url.contains("requiredtags%5B%5D=Everyone"));
        assert!(url.contains("requiredtags%5B%5D=Anime"));
        assert!(!url.contains("excludedtags"));

        let q_no_anime = WorkshopQuery {
            hide_anime: true,
            ..q
        };
        let url_no_anime = build_workshop_request_path(&q_no_anime);
        assert!(url_no_anime.contains("excludedtags%5B%5D=Anime"));
        assert!(!url_no_anime.contains("requiredtags%5B%5D=Anime"));
    }

    #[test]
    fn parses_escaped_steam_ssr_workshop_json() {
        let sample = r#"window.__SSR = "{\"eresult\":1,\"current_page\":1,\"total_pages\":50,\"total_count\":1500,\"results\":[{\"publishedfileid\":\"3085606089\",\"title\":\"Stray Feline\",\"short_description\":\"Cat in rain\",\"preview_url\":\"https://images.steamusercontent.com/ugc/1/2/\",\"file_size\":\"41943040\",\"subscriptions\":9500,\"tags\":[{\"tag\":\"Scene\",\"display_name\":\"Scene\"},{\"tag\":\"2560 x 1440\",\"display_name\":\"2560 x 1440\"},{\"tag\":\"Everyone\",\"display_name\":\"Everyone\"}]},{\"publishedfileid\":\"9999999999\",\"title\":\"Anime Test\",\"short_description\":\"Test\",\"preview_url\":\"\",\"file_size\":\"1000\",\"subscriptions\":10,\"tags\":[{\"tag\":\"Scene\",\"display_name\":\"Scene\"},{\"tag\":\"Anime\",\"display_name\":\"Anime\"}]}]}";"#;
        let q = WorkshopQuery {
            sort: "trend".into(),
            search: String::new(),
            wallpaper_type: String::new(),
            age_rating: "Everyone".into(),
            required_tags: Vec::new(),
            hide_anime: true,
            page: 1,
        };
        let mut installed = BTreeSet::new();
        installed.insert("3085606089".to_string());
        let parsed = parse_workshop_html(sample, &q, &installed).unwrap();
        assert_eq!(parsed.total_count, 1500);
        assert_eq!(parsed.items.len(), 1);
        assert_eq!(parsed.items[0].title, "Stray Feline");
        assert_eq!(parsed.items[0].wallpaper_type, "Scene");
        assert_eq!(parsed.items[0].resolution.as_deref(), Some("2560 x 1440"));
        assert!(parsed.items[0].installed);
    }

    #[test]
    fn watcher_detects_newly_subscribed_ids_in_appworkshop_acf() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let base = std::env::temp_dir().join(format!("frame_rust_ws_acf_{unique}"));
        let content_dir = base.join("content").join("431960");
        let acf_path = base.join("appworkshop_431960.acf");
        fs::create_dir_all(&content_dir).unwrap();
        fs::write(
            &acf_path,
            "\"AppWorkshop\"\n{\n\t\"WorkshopItemDetails\"\n\t{\n\t\t\"1001\"\n\t\t{\n\t\t\t\"manifest\"\t\"1\"\n\t\t}\n\t}\n}\n",
        )
        .unwrap();

        let mut watcher = WorkshopFolderWatcher::new(Some(content_dir));
        assert!(watcher.poll_newly_subscribed().is_empty());

        fs::write(
            &acf_path,
            "\"AppWorkshop\"\n{\n\t\"WorkshopItemDetails\"\n\t{\n\t\t\"1001\"\n\t\t{\n\t\t\t\"manifest\"\t\"1\"\n\t\t}\n\t\t\"2002\"\n\t\t{\n\t\t\t\"manifest\"\t\"2\"\n\t\t}\n\t}\n}\n",
        )
        .unwrap();
        assert_eq!(watcher.poll_newly_subscribed(), vec!["2002".to_string()]);
        assert!(watcher.poll_newly_subscribed().is_empty());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn extracts_workshop_id_from_plain_digits_and_steam_urls() {
        assert_eq!(
            extract_workshop_id_query("3493548690").as_deref(),
            Some("3493548690")
        );
        assert_eq!(
            extract_workshop_id_query(
                "https://steamcommunity.com/sharedfiles/filedetails/?id=3493548690&searchtext=foo"
            )
            .as_deref(),
            Some("3493548690")
        );
        assert_eq!(
            extract_workshop_id_query("steam://url/CommunityFilePage/3493548690").as_deref(),
            Some("3493548690")
        );
        assert_eq!(extract_workshop_id_query("cyberpunk 2077"), None);
        assert_eq!(extract_workshop_id_query("4k"), None);
    }

    #[test]
    fn parses_steam_published_file_details_json_for_direct_id_lookup() {
        let sample = r#"{"response":{"result":1,"resultcount":1,"publishedfiledetails":[{"publishedfileid":"3493548690","result":1,"consumer_app_id":431960,"title":"Nikke cinderella","description":"Test desc","preview_url":"https://images.steamusercontent.com/ugc/1/2/","file_size":"10228307","subscriptions":8956,"tags":[{"tag":"Wallpaper"},{"tag":"Scene"},{"tag":"3840 x 2160"},{"tag":"Anime"}]}]}}"#;
        let q = WorkshopQuery {
            sort: "trend".into(),
            search: "3493548690".into(),
            wallpaper_type: String::new(),
            age_rating: "Everyone".into(),
            required_tags: Vec::new(),
            hide_anime: false,
            page: 1,
        };
        let mut installed = BTreeSet::new();
        installed.insert("3493548690".to_string());
        let res = parse_published_file_details_json(sample, &q, &installed).unwrap();
        assert_eq!(res.total_count, 1);
        assert_eq!(res.items.len(), 1);
        assert_eq!(res.items[0].id, "3493548690");
        assert_eq!(res.items[0].title, "Nikke cinderella");
        assert_eq!(res.items[0].wallpaper_type, "Scene");
        assert_eq!(res.items[0].resolution.as_deref(), Some("3840 x 2160"));
        assert!(res.items[0].installed);
    }
}
