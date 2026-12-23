//! Safe, pure-Rust `.zip` and `.7z` wallpaper archive importer.
//!
//! Extracts user-selected or drag-and-dropped `.zip` / `.7z` archives (such as
//! Live2D `.model3.json` packs, Scene folders, Web wallpapers, or video bundles)
//! into `%LOCALAPPDATA%\frame-rust\downloads\<slug>\` with strict Zip-Slip path
//! traversal protection and total-size limits, then writes a `project.json`
//! manifest if the archive did not already contain one.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

/// Hard cap on total extracted bytes per archive (1 GiB).
const MAX_EXTRACT_BYTES: u64 = 1024 * 1024 * 1024;
/// Hard cap on total extracted file entries per archive.
const MAX_EXTRACT_FILES: usize = 5000;

/// Result of extracting an imported `.zip` or `.7z` wallpaper archive.
#[derive(Debug, Clone)]
pub struct ExtractedArchive {
    /// Directory ready to register/scan as a wallpaper entry.
    pub wallpaper_dir: PathBuf,
    /// Human-readable display title derived from the archive or model name.
    pub title: String,
    /// Detected wallpaper type label (`Live2D`, `Scene`, `Web`, `Video`, `Application`).
    pub kind_label: &'static str,
}

/// Returns `true` if `path` has a supported archive extension (`.zip` or `.7z`).
#[must_use]
pub fn is_supported_archive(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("zip") || e.eq_ignore_ascii_case("7z"))
}

/// Extracts `archive_path` (`.zip` or `.7z`) into `%LOCALAPPDATA%\frame-rust\downloads\`
/// and prepares a ready-to-load wallpaper directory.
pub fn extract_wallpaper_archive(archive_path: &Path) -> Result<ExtractedArchive, String> {
    let base_dir = downloads_root_dir();
    extract_wallpaper_archive_into(archive_path, &base_dir)
}

/// Testable core implementation that extracts into a caller-supplied `downloads_root`.
pub fn extract_wallpaper_archive_into(
    archive_path: &Path,
    downloads_root: &Path,
) -> Result<ExtractedArchive, String> {
    if !archive_path.is_file() {
        return Err(format!("Archive not found: `{}`", archive_path.display()));
    }
    let ext = archive_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    let stem = archive_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("wallpaper");
    let slug = sanitize_slug(stem);
    let hash = fnv1a_hash_str(&archive_path.to_string_lossy().to_ascii_lowercase());
    let dest_dir = downloads_root.join(format!("import-{slug}-{hash:08x}"));

    if dest_dir.exists() {
        let _ = fs::remove_dir_all(&dest_dir);
    }
    fs::create_dir_all(&dest_dir)
        .map_err(|e| format!("Failed to create `{}`: {e}", dest_dir.display()))?;

    let extract_res = match ext.as_str() {
        "zip" => extract_zip(archive_path, &dest_dir),
        "7z" => extract_7z(archive_path, &dest_dir),
        other => Err(format!("Unsupported archive format `.{other}`")),
    };
    if let Err(err) = extract_res {
        let _ = fs::remove_dir_all(&dest_dir);
        return Err(err);
    }

    if let Err(e) = hoist_project_folder(&dest_dir) {
        let _ = fs::remove_dir_all(&dest_dir);
        return Err(format!("Failed to unpack the wallpaper folder: {e}"));
    }

    // Locate the primary wallpaper entry inside the extracted tree.
    let found = detect_extracted_entry(&dest_dir).ok_or_else(|| {
        let _ = fs::remove_dir_all(&dest_dir);
        format!(
            "No supported wallpaper (.model3.json, project.json, .pkg, index.html, video/image) found inside `{}`",
            archive_path.display()
        )
    })?;

    // Keep the archive's own `project.json`; otherwise write one so `scan_wallpaper_library`
    // discovers the folder under `downloads/`.
    let title = project_title(&dest_dir).unwrap_or_else(|| derive_title(stem, &found.rel_entry));
    if !dest_dir.join("project.json").is_file() {
        let mut preview_rel = find_preview_image(&dest_dir);
        if preview_rel.is_none()
            && found.we_type == "live2d"
            && render_live2d_preview_thumbnail(
                &dest_dir.join(&found.rel_entry),
                &dest_dir.join("preview.png"),
            )
        {
            preview_rel = Some("preview.png".to_string());
        }
        write_wrapper_project_json(
            &dest_dir,
            &title,
            found.we_type,
            &found.rel_entry,
            preview_rel.as_deref(),
        )?;
    }

    Ok(ExtractedArchive {
        wallpaper_dir: dest_dir,
        title,
        kind_label: found.kind_label,
    })
}

fn downloads_root_dir() -> PathBuf {
    let base = frame_scene::local_data_dir();
    base.join("frame-rust").join("downloads")
}

/// Validates and normalizes an archive entry path, blocking Zip-Slip (`..`, drive letters, roots)
/// and skipping macOS `__MACOSX` resource-fork clutter.
fn sanitize_archive_rel_path(raw: &str) -> Option<PathBuf> {
    if raw.contains('\0') {
        return None;
    }
    let normalized = raw.replace('\\', "/");
    let mut out = PathBuf::new();
    for comp in Path::new(&normalized).components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_string_lossy();
                if s.eq_ignore_ascii_case("__MACOSX") || s.starts_with("._") {
                    return None;
                }
                out.push(seg);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if out.as_os_str().is_empty() {
        None
    } else {
        Some(out)
    }
}

fn extract_zip(archive_path: &Path, dest_dir: &Path) -> Result<(), String> {
    let file = File::open(archive_path)
        .map_err(|e| format!("Failed to open `{}`: {e}", archive_path.display()))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| format!("Failed to read ZIP `{}`: {e}", archive_path.display()))?;

    let mut total_bytes: u64 = 0;
    let mut file_count: usize = 0;

    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| format!("Failed to read ZIP entry #{i}: {e}"))?;
        let Ok(raw_name) = entry.name() else {
            continue;
        };
        let Some(rel) = sanitize_archive_rel_path(raw_name.as_ref()) else {
            continue;
        };
        let out_path = dest_dir.join(&rel);
        if entry.is_dir() {
            fs::create_dir_all(&out_path)
                .map_err(|e| format!("Failed to create dir `{}`: {e}", out_path.display()))?;
            continue;
        }

        file_count += 1;
        if file_count > MAX_EXTRACT_FILES {
            return Err("Archive exceeds maximum supported file count (5000)".to_string());
        }
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create dir `{}`: {e}", parent.display()))?;
        }
        let mut out_file = File::create(&out_path)
            .map_err(|e| format!("Failed to create `{}`: {e}", out_path.display()))?;
        let remaining = MAX_EXTRACT_BYTES.saturating_sub(total_bytes);
        let mut limited = (&mut entry).take(remaining.saturating_add(1));
        let copied = io::copy(&mut limited, &mut out_file)
            .map_err(|e| format!("Failed to extract `{}`: {e}", rel.display()))?;
        total_bytes = total_bytes.saturating_add(copied);
        if total_bytes > MAX_EXTRACT_BYTES {
            return Err("Archive exceeds maximum extracted size (1 GiB)".to_string());
        }
    }
    Ok(())
}

fn extract_7z(archive_path: &Path, dest_dir: &Path) -> Result<(), String> {
    let mut total_bytes: u64 = 0;
    let mut file_count: usize = 0;

    sevenz_rust2::decompress_file_with_extract_fn(archive_path, dest_dir, |entry, reader, _| {
        let Some(rel) = sanitize_archive_rel_path(entry.name()) else {
            return Ok(true);
        };
        let out_path = dest_dir.join(&rel);
        if entry.is_directory() {
            fs::create_dir_all(&out_path)
                .map_err(|e| sevenz_rust2::Error::Io(e, "mkdir".into()))?;
            return Ok(true);
        }

        file_count += 1;
        if file_count > MAX_EXTRACT_FILES {
            return Err(sevenz_rust2::Error::Other(
                "Archive exceeds maximum supported file count (5000)".into(),
            ));
        }
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent).map_err(|e| sevenz_rust2::Error::Io(e, "mkdir".into()))?;
        }
        let mut out_file =
            File::create(&out_path).map_err(|e| sevenz_rust2::Error::Io(e, "create".into()))?;
        let remaining = MAX_EXTRACT_BYTES.saturating_sub(total_bytes);
        let mut limited = reader.take(remaining.saturating_add(1));
        let copied = io::copy(&mut limited, &mut out_file)
            .map_err(|e| sevenz_rust2::Error::Io(e, "copy".into()))?;
        total_bytes = total_bytes.saturating_add(copied);
        if total_bytes > MAX_EXTRACT_BYTES {
            return Err(sevenz_rust2::Error::Other(
                "Archive exceeds maximum extracted size (1 GiB)".into(),
            ));
        }
        Ok(true)
    })
    .map_err(|e| format!("Failed to extract 7z `{}`: {e}", archive_path.display()))
}

/// Archiving a wallpaper folder nests it one or more levels deep, while the library only reads
/// `project.json` directly inside an import directory. When nothing but folders (and desktop
/// litter) sit above a `project.json`, its folder becomes `dest_dir`.
fn hoist_project_folder(dest_dir: &Path) -> io::Result<()> {
    let mut dir = dest_dir.to_path_buf();
    while !dir.join("project.json").is_file() {
        let mut only = None;
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') || name == "Thumbs.db" || name == "desktop.ini" {
                continue;
            }
            if only.is_some() || !entry.file_type()?.is_dir() {
                return Ok(());
            }
            only = Some(entry.path());
        }
        let Some(next) = only else {
            return Ok(());
        };
        dir = next;
    }
    if dir == dest_dir {
        return Ok(());
    }
    let mut staging = dest_dir.as_os_str().to_owned();
    staging.push(".hoist");
    let staging = PathBuf::from(staging);
    let _ = fs::remove_dir_all(&staging);
    fs::rename(&dir, &staging)?;
    fs::remove_dir_all(dest_dir)?;
    fs::rename(&staging, dest_dir)
}

/// The non-empty `title` of `dir/project.json`, if there is one.
fn project_title(dir: &Path) -> Option<String> {
    let bytes = fs::read(dir.join("project.json")).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let title = value.get("title")?.as_str()?.trim();
    (!title.is_empty()).then(|| title.to_string())
}

struct DetectedEntry {
    we_type: &'static str,
    kind_label: &'static str,
    rel_entry: String,
}

fn detect_extracted_entry(root: &Path) -> Option<DetectedEntry> {
    let mut files = Vec::new();
    collect_files(root, root, 0, 5, &mut files);
    files.sort();

    // 1. Live2D `.model3.json`
    if let Some(rel) = files
        .iter()
        .find(|p| p.to_ascii_lowercase().ends_with(".model3.json"))
    {
        return Some(DetectedEntry {
            we_type: "live2d",
            kind_label: "Live2D",
            rel_entry: rel.clone(),
        });
    }
    // 2. Scene `.pkg` or `scene.json`
    if let Some(rel) = files
        .iter()
        .find(|p| {
            let low = p.to_ascii_lowercase();
            low.ends_with("/scene.pkg") || low == "scene.pkg" || low.ends_with(".pkg")
        })
        .or_else(|| {
            files.iter().find(|p| {
                let low = p.to_ascii_lowercase();
                low.ends_with("/scene.json") || low == "scene.json"
            })
        })
    {
        return Some(DetectedEntry {
            we_type: "scene",
            kind_label: "Scene",
            rel_entry: rel.clone(),
        });
    }
    // 3. Web `index.html` / `*.html`
    if let Some(rel) = files
        .iter()
        .find(|p| {
            let low = p.to_ascii_lowercase();
            low.ends_with("/index.html") || low == "index.html"
        })
        .or_else(|| {
            files.iter().find(|p| {
                let low = p.to_ascii_lowercase();
                low.ends_with(".html") || low.ends_with(".htm")
            })
        })
    {
        return Some(DetectedEntry {
            we_type: "web",
            kind_label: "Web",
            rel_entry: rel.clone(),
        });
    }
    // 4. Video / Image
    if let Some(rel) = files.iter().find(|p| {
        let low = p.to_ascii_lowercase();
        [
            ".mp4", ".mkv", ".webm", ".mov", ".avi", ".gif", ".png", ".jpg", ".jpeg", ".webp",
        ]
        .iter()
        .any(|ext| low.ends_with(ext))
    }) {
        return Some(DetectedEntry {
            we_type: "video",
            kind_label: "Video",
            rel_entry: rel.clone(),
        });
    }
    // 5. Application `.exe`
    if let Some(rel) = files
        .iter()
        .find(|p| p.to_ascii_lowercase().ends_with(".exe"))
    {
        return Some(DetectedEntry {
            we_type: "application",
            kind_label: "Application",
            rel_entry: rel.clone(),
        });
    }
    None
}

fn find_preview_image(root: &Path) -> Option<String> {
    let mut files = Vec::new();
    collect_files(root, root, 0, 4, &mut files);
    files.sort();
    for preferred in [
        "preview.gif",
        "preview.jpg",
        "preview.png",
        "icon.png",
        "thumbnail.png",
    ] {
        if let Some(found) = files.iter().find(|p| {
            let low = p.to_ascii_lowercase();
            low == preferred || low.ends_with(&format!("/{preferred}"))
        }) {
            return Some(found.clone());
        }
    }
    None
}

fn collect_files(root: &Path, dir: &Path, depth: usize, max_depth: usize, out: &mut Vec<String>) {
    if depth > max_depth {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_files(root, &path, depth + 1, max_depth, out);
        } else if path.is_file()
            && let Ok(rel) = path.strip_prefix(root)
        {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
}

fn write_wrapper_project_json(
    dest_dir: &Path,
    title: &str,
    we_type: &str,
    rel_entry: &str,
    preview_rel: Option<&str>,
) -> Result<(), String> {
    let mut obj = serde_json::json!({
        "title": title,
        "type": we_type,
        "file": rel_entry,
        "general": {
            "properties": {
                "schemecolor": {
                    "order": 0,
                    "text": "Background Color",
                    "type": "color",
                    "value": "0.09 0.11 0.14"
                },
                "backgroundimage": {
                    "order": 1,
                    "text": "Background Image",
                    "type": "file",
                    "value": ""
                }
            }
        }
    });
    if let Some(prev) = preview_rel
        && let Some(map) = obj.as_object_mut()
    {
        map.insert(
            "preview".to_string(),
            serde_json::Value::String(prev.to_string()),
        );
    }
    let json = serde_json::to_string_pretty(&obj).map_err(|e| e.to_string())?;
    fs::write(dest_dir.join("project.json"), json)
        .map_err(|e| format!("Failed to write wrapper project.json: {e}"))
}

fn derive_title(archive_stem: &str, rel_entry: &str) -> String {
    if rel_entry.to_ascii_lowercase().ends_with(".model3.json")
        && let Some(fname) = Path::new(rel_entry).file_name().and_then(|s| s.to_str())
    {
        let stripped = fname
            .strip_suffix(".model3.json")
            .or_else(|| fname.strip_suffix(".MODEL3.JSON"))
            .unwrap_or(fname)
            .trim();
        if !stripped.is_empty() {
            return stripped.to_string();
        }
    }
    let clean = archive_stem.replace(['_', '-'], " ").trim().to_string();
    if clean.is_empty() {
        "Imported Wallpaper".to_string()
    } else {
        clean
    }
}

fn sanitize_slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(32));
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if (ch == '-' || ch == '_' || ch == ' ') && !out.ends_with('-') {
            out.push('-');
        }
        if out.len() >= 32 {
            break;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "archive".to_string()
    } else {
        trimmed.to_string()
    }
}

fn fnv1a_hash_str(s: &str) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for b in s.as_bytes() {
        h ^= u32::from(*b);
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

/// Renders an offscreen `640×360` preview PNG for an imported Live2D model using the
/// companion `frame-tools.exe` binary (windowless). Returns `true` if `out_png` was created.
fn render_live2d_preview_thumbnail(model3_path: &Path, out_png: &Path) -> bool {
    use crate::process::BackgroundCommand;

    let Some(tools_exe) = locate_frame_tools_exe() else {
        return false;
    };
    let status = std::process::Command::new(tools_exe)
        .arg("render-live2d")
        .arg(model3_path)
        .arg("--out")
        .arg(out_png)
        .arg("--width")
        .arg("640")
        .arg("--height")
        .arg("360")
        .arg("--time")
        .arg("0.5")
        .in_background()
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    status.is_ok_and(|s| s.success()) && out_png.is_file()
}

fn locate_frame_tools_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    [
        dir.join(crate::process::WORKER_EXE_NAME),
        dir.join("bin").join(crate::process::WORKER_EXE_NAME),
    ]
    .into_iter()
    .find(|cand| cand.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn sanitize_blocks_zip_slip_and_macosx() {
        assert_eq!(sanitize_archive_rel_path("../evil.txt"), None);
        assert_eq!(sanitize_archive_rel_path("a/../../evil.txt"), None);
        assert_eq!(sanitize_archive_rel_path("/abs/path.txt"), None);
        assert_eq!(sanitize_archive_rel_path("__MACOSX/Hiyori/._a"), None);
        assert_eq!(
            sanitize_archive_rel_path("Hiyori/Hiyori.model3.json"),
            Some(PathBuf::from("Hiyori/Hiyori.model3.json"))
        );
    }

    #[test]
    fn extracts_synthetic_live2d_zip_and_writes_project_json() {
        let tmp =
            std::env::temp_dir().join(format!("frame-rust-archive-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let zip_path = tmp.join("HiyoriSample.zip");
        {
            let file = File::create(&zip_path).unwrap();
            let mut zw = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("Hiyori/runtime/Hiyori.model3.json", opts)
                .unwrap();
            zw.write_all(br#"{"Version":3,"FileReferences":{"Moc":"Hiyori.moc3","Textures":[]}}"#)
                .unwrap();
            zw.finish().unwrap();
        }

        let downloads = tmp.join("downloads");
        let extracted = extract_wallpaper_archive_into(&zip_path, &downloads).unwrap();
        assert_eq!(extracted.kind_label, "Live2D");
        assert_eq!(extracted.title, "Hiyori");
        assert!(extracted.wallpaper_dir.join("project.json").is_file());

        let proj = frame_scene::WallpaperProject::load_from_dir(&extracted.wallpaper_dir).unwrap();
        assert_eq!(proj.wallpaper_type(), frame_scene::WallpaperType::Live2D);
        assert_eq!(proj.file, "Hiyori/runtime/Hiyori.model3.json");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn zipped_and_7zipped_wallpaper_folders_keep_their_project_json() {
        let tmp = std::env::temp_dir().join(format!(
            "frame-rust-archive-hoist-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let folder = tmp.join("src").join("My Wallpaper");
        fs::create_dir_all(folder.join("media")).unwrap();
        let manifest =
            br#"{"title":"Zipped Good","type":"web","file":"index.html","tags":["Abstract"]}"#;
        fs::write(folder.join("project.json"), manifest).unwrap();
        fs::write(folder.join("index.html"), "<html></html>").unwrap();
        fs::write(folder.join("media").join("a.js"), "//").unwrap();

        let zip_path = tmp.join("folder.zip");
        let mut zw = zip::ZipWriter::new(File::create(&zip_path).unwrap());
        let opts = zip::write::SimpleFileOptions::default();
        for name in ["project.json", "index.html", "media/a.js"] {
            zw.start_file(format!("My Wallpaper/{name}"), opts).unwrap();
            zw.write_all(&fs::read(folder.join(name)).unwrap()).unwrap();
        }
        zw.finish().unwrap();
        let seven_path = tmp.join("folder-7z.7z");
        let mut sw = sevenz_rust2::ArchiveWriter::create(&seven_path).unwrap();
        for name in ["project.json", "index.html", "media/a.js"] {
            sw.push_archive_entry(
                sevenz_rust2::ArchiveEntry::new_file(&format!("My Wallpaper/{name}")),
                Some(File::open(folder.join(name)).unwrap()),
            )
            .unwrap();
        }
        sw.finish().unwrap();

        for archive in [zip_path, seven_path] {
            let downloads = tmp.join("downloads");
            let got = extract_wallpaper_archive_into(&archive, &downloads).unwrap();
            assert_eq!(got.title, "Zipped Good");
            assert_eq!(
                fs::read(got.wallpaper_dir.join("project.json")).unwrap(),
                manifest
            );
            assert!(got.wallpaper_dir.join("media").join("a.js").is_file());
            assert!(!got.wallpaper_dir.join("My Wallpaper").exists());
        }

        // A folder next to other content is left where it is.
        let mixed = tmp.join("mixed");
        fs::create_dir_all(mixed.join("inner")).unwrap();
        fs::write(mixed.join("inner").join("project.json"), manifest).unwrap();
        fs::write(mixed.join("clip.mp4"), "x").unwrap();
        hoist_project_folder(&mixed).unwrap();
        assert!(mixed.join("clip.mp4").is_file());
        assert!(mixed.join("inner").join("project.json").is_file());

        let _ = fs::remove_dir_all(&tmp);
    }
}
