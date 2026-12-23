//! Clean-room `project.json` data model and loader for Wallpaper Engine wallpapers.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Errors returned while reading or validating a Wallpaper Engine `project.json`.
#[derive(Debug)]
pub enum ProjectError {
    /// Failed to read `project.json` from disk.
    Io {
        /// Path that failed to open/read.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// Invalid JSON or schema mismatch.
    Parse {
        /// Optional path for context.
        path: Option<PathBuf>,
        /// Underlying `serde_json` error.
        source: serde_json::Error,
    },
    /// The `file` entry in `project.json` is empty or attempts directory traversal.
    InvalidEntryPath(String),
}

impl fmt::Display for ProjectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => {
                write!(f, "Failed to read `{}`: {source}", path.display())
            }
            Self::Parse {
                path: Some(path),
                source,
            } => write!(f, "Failed to parse `{}`: {source}", path.display()),
            Self::Parse { path: None, source } => {
                write!(f, "Failed to parse project.json: {source}")
            }
            Self::InvalidEntryPath(p) => {
                write!(f, "Invalid or unsafe wallpaper entry path: `{p}`")
            }
        }
    }
}

impl std::error::Error for ProjectError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Parse { source, .. } => Some(source),
            Self::InvalidEntryPath(_) => None,
        }
    }
}

/// Convenience result alias for `project.json` loading.
pub type Result<T> = std::result::Result<T, ProjectError>;

/// Wallpaper Engine content type (`project.json` `type` field, parsed case-insensitively).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WallpaperType {
    /// Layered 2D/3D scene wallpaper (`scene.json` / `scene.pkg`).
    Scene,
    /// Video wallpaper (`.mp4`, `.webm`, `.mkv`, ...).
    Video,
    /// HTML/CSS/JS web wallpaper (`index.html`).
    Web,
    /// Standalone Windows executable wallpaper (`.exe`).
    Application,
    /// User-saved preset referencing another wallpaper.
    Preset,
    /// Native Live2D Cubism 3/4/5 model wallpaper (`*.model3.json`).
    Live2D,
    /// Native low-power Now Playing / Music wallpaper reacting to OS media sessions (SMTC).
    Music,
    /// Unrecognized `type` value preserved for forward compatibility.
    Other(String),
}

impl WallpaperType {
    /// Parses a `project.json` `type` string case-insensitively.
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "scene" => Self::Scene,
            "video" => Self::Video,
            "web" => Self::Web,
            "application" => Self::Application,
            "preset" => Self::Preset,
            "live2d" => Self::Live2D,
            "music" => Self::Music,
            _ => Self::Other(raw.to_string()),
        }
    }
}

/// Deserialized representation of Wallpaper Engine's `project.json`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct WallpaperProject {
    /// Display title of the wallpaper.
    #[serde(default, deserialize_with = "crate::flex::string_or_default")]
    pub title: String,
    /// Optional human-readable description.
    #[serde(default, deserialize_with = "crate::flex::opt_string")]
    pub description: Option<String>,
    /// Relative path to the entry file (`scene.json`, `index.html`, `video.mp4`, ...).
    #[serde(default, deserialize_with = "crate::flex::string_or_default")]
    pub file: String,
    /// Raw `type` string from `project.json` (use [`Self::wallpaper_type`] for typed matching).
    #[serde(
        rename = "type",
        default,
        deserialize_with = "crate::flex::string_or_default"
    )]
    pub raw_type: String,
    /// Optional relative path to preview thumbnail (`preview.jpg` / `preview.gif`).
    #[serde(default, deserialize_with = "crate::flex::opt_string")]
    pub preview: Option<String>,
    /// Optional content rating (`Everyone`, `Questionable`, `Mature`).
    #[serde(default, deserialize_with = "crate::flex::opt_string")]
    pub contentrating: Option<String>,
    /// Optional tags.
    #[serde(default, deserialize_with = "crate::flex::vec_string_or_single")]
    pub tags: Vec<String>,
    /// Optional Steam Workshop ID (serialized as string or number in some projects).
    #[serde(default)]
    pub workshopid: Option<Value>,
    /// Optional base Workshop ID dependency (used by Steam Workshop presets).
    #[serde(default, deserialize_with = "crate::flex::opt_string")]
    pub dependency: Option<String>,
    /// Optional preset target folder/file (string) OR preset property overrides (JSON object).
    #[serde(default)]
    pub preset: Option<Value>,
    /// General capabilities and user-customizable properties (old items may store `null`).
    #[serde(default, deserialize_with = "crate::flex::default_or_null")]
    pub general: ProjectGeneral,
    /// Legacy top-level properties fallback (some older docs place `properties` at root).
    #[serde(default, deserialize_with = "crate::flex::hashmap_lenient")]
    pub properties: HashMap<String, ProjectProperty>,
}

impl WallpaperProject {
    /// Loads and parses `<dir>/project.json` (with JSONC comment/trailing-comma tolerance).
    pub fn load_from_dir(dir: &Path) -> Result<Self> {
        let path = dir.join("project.json");
        let content = fs::read_to_string(&path).map_err(|source| ProjectError::Io {
            path: path.clone(),
            source,
        })?;
        let clean = crate::jsonc::sanitize_jsonc(&content);
        serde_json::from_str(&clean).map_err(|source| ProjectError::Parse {
            path: Some(path),
            source,
        })
    }

    /// Loads `<dir>/project.json` or falls back to inspecting the directory's files
    /// (`*.pkg` / `scene.json` -> Scene, `index.html` -> Web, video/image -> Video, `*.exe` -> Application)
    /// when `project.json` is missing, malformed, or omits `file`.
    #[must_use]
    pub fn load_or_infer_from_dir(dir: &Path) -> Option<Self> {
        if let Ok(mut proj) = Self::load_from_dir(dir) {
            if proj.file.trim().is_empty()
                && let Some((inferred_type, inferred_file)) = infer_dir_entry(dir)
            {
                proj.file = inferred_file;
                if proj.raw_type.trim().is_empty() {
                    proj.raw_type = inferred_type.to_string();
                }
            }
            return Some(proj);
        }
        let (inferred_type, inferred_file) = infer_dir_entry(dir)?;
        let title = dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("Wallpaper")
            .to_string();
        Some(Self {
            title,
            file: inferred_file,
            raw_type: inferred_type.to_string(),
            ..Self::default()
        })
    }

    /// Parses a `project.json` string directly (with JSONC tolerance).
    pub fn parse_str(json: &str) -> Result<Self> {
        let clean = crate::jsonc::sanitize_jsonc(json);
        serde_json::from_str(&clean).map_err(|source| ProjectError::Parse { path: None, source })
    }

    /// Returns the typed [`WallpaperType`] parsed case-insensitively, inferring from `file`
    /// extension or preset metadata when `project.json` omits `"type"`.
    #[must_use]
    pub fn wallpaper_type(&self) -> WallpaperType {
        let parsed = WallpaperType::parse(&self.raw_type);
        if matches!(parsed, WallpaperType::Other(ref s) if s.trim().is_empty()) {
            if self.preset_target().is_some() || !self.preset_overrides().is_empty() {
                return WallpaperType::Preset;
            }
            if self
                .file
                .trim()
                .to_ascii_lowercase()
                .ends_with(".model3.json")
            {
                return WallpaperType::Live2D;
            }
            let ext = Path::new(self.file.trim())
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            return match ext.as_str() {
                "json" | "pkg" => WallpaperType::Scene,
                "html" | "htm" => WallpaperType::Web,
                "mp4" | "mkv" | "webm" | "mov" | "avi" | "gif" => WallpaperType::Video,
                "exe" => WallpaperType::Application,
                _ => parsed,
            };
        }
        parsed
    }

    /// Returns the referenced base wallpaper ID/path for a preset wallpaper (`dependency` or string `preset`).
    #[must_use]
    pub fn preset_target(&self) -> Option<&str> {
        self.dependency
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                self.preset
                    .as_ref()
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
    }

    /// Extracts property overrides from a Workshop preset's `"preset": { ... }` object.
    #[must_use]
    pub fn preset_overrides(&self) -> BTreeMap<String, Value> {
        let mut out = BTreeMap::new();
        if let Some(obj) = self.preset.as_ref().and_then(Value::as_object) {
            for (k, v) in obj {
                if !v.is_null() {
                    out.insert(k.clone(), v.clone());
                }
            }
        }
        out
    }

    /// Returns merged user properties (preferring `general.properties` over legacy root `properties`).
    #[must_use]
    pub fn all_properties(&self) -> &HashMap<String, ProjectProperty> {
        if !self.general.properties.is_empty() {
            &self.general.properties
        } else {
            &self.properties
        }
    }

    /// Resolves `self.file` safely relative to `project_dir`, rejecting parent traversal (`..`)
    /// or rooted paths outside the wallpaper directory.
    pub fn resolve_entry_path(&self, project_dir: &Path) -> Result<PathBuf> {
        let trimmed = self.file.trim();
        if trimmed.is_empty() {
            return Err(ProjectError::InvalidEntryPath(self.file.clone()));
        }
        let rel = Path::new(trimmed);
        for comp in rel.components() {
            match comp {
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(ProjectError::InvalidEntryPath(self.file.clone()));
                }
                Component::CurDir | Component::Normal(_) => {}
            }
        }
        Ok(project_dir.join(rel))
    }
}

/// `general` block inside `project.json`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ProjectGeneral {
    /// Whether the wallpaper requests desktop audio spectrum data.
    #[serde(default, deserialize_with = "crate::flex::bool_or_default")]
    pub supportsaudioprocessing: bool,
    /// Whether the wallpaper requests Windows media session metadata.
    #[serde(default, deserialize_with = "crate::flex::bool_or_default")]
    pub supportsmultimedia: bool,
    /// User-customizable properties keyed by identifier.
    #[serde(default, deserialize_with = "crate::flex::hashmap_lenient")]
    pub properties: HashMap<String, ProjectProperty>,
    /// Texts of the property labels, by locale (`en-us`) and key.
    #[serde(default, deserialize_with = "crate::flex::hashmap_lenient")]
    pub localization: HashMap<String, HashMap<String, Value>>,
}

/// One user property definition inside `project.json`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ProjectProperty {
    /// Display ordering integer.
    #[serde(default, deserialize_with = "crate::flex::i32_or_default")]
    pub order: i32,
    /// Display label or localization key.
    #[serde(default, deserialize_with = "crate::flex::string_or_default")]
    pub text: String,
    /// Property widget type (`bool`, `color`, `slider`, `combo`, `textinput`, `text`, `file`, `directory`, `scenetexture`).
    #[serde(
        rename = "type",
        default,
        deserialize_with = "crate::flex::string_or_default"
    )]
    pub property_type: String,
    /// Default value (type depends on `property_type`).
    #[serde(default)]
    pub value: Value,
    /// Optional visibility condition expression.
    #[serde(default, deserialize_with = "crate::flex::opt_string")]
    pub condition: Option<String>,
    /// Files a `file` property takes: `image` or `video`.
    #[serde(
        rename = "fileType",
        default,
        deserialize_with = "crate::flex::opt_string"
    )]
    pub file_type: Option<String>,
    /// How a page gets the files of a `directory`: `ondemand`, one at a time, or `fetchall`.
    #[serde(default, deserialize_with = "crate::flex::opt_string")]
    pub mode: Option<String>,
    /// Optional numeric minimum (for `slider`).
    #[serde(default, deserialize_with = "crate::flex::opt_f64")]
    pub min: Option<f64>,
    /// Optional numeric maximum (for `slider`).
    #[serde(default, deserialize_with = "crate::flex::opt_f64")]
    pub max: Option<f64>,
    /// Optional combo dropdown options.
    #[serde(default, deserialize_with = "crate::flex::vec_lenient")]
    pub options: Vec<ComboOption>,
}

/// Dropdown entry for a `combo` user property.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ComboOption {
    /// User-visible label.
    #[serde(default, deserialize_with = "crate::flex::string_or_default")]
    pub label: String,
    /// Underlying property value.
    #[serde(default)]
    pub value: Value,
}

/// Inspects a wallpaper directory when `project.json` is missing/broken or omits `"file"`,
/// returning `(type_str, entry_filename)`.
fn infer_dir_entry(dir: &Path) -> Option<(&'static str, String)> {
    let entries: Vec<String> = fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|e| e.path().is_file())
        .filter_map(|e| e.file_name().to_str().map(str::to_string))
        .collect();
    if let Some(pkg) = entries
        .iter()
        .find(|n| n.eq_ignore_ascii_case("scene.pkg"))
        .or_else(|| {
            entries
                .iter()
                .find(|n| n.to_ascii_lowercase().ends_with(".pkg"))
        })
    {
        return Some(("scene", pkg.clone()));
    }
    if let Some(model3) = entries
        .iter()
        .find(|n| n.to_ascii_lowercase().ends_with(".model3.json"))
    {
        return Some(("live2d", model3.clone()));
    }
    if let Some(scene) = entries
        .iter()
        .find(|n| n.eq_ignore_ascii_case("scene.json"))
    {
        return Some(("scene", scene.clone()));
    }
    if let Some(html) = entries
        .iter()
        .find(|n| n.eq_ignore_ascii_case("index.html") || n.eq_ignore_ascii_case("index.htm"))
        .or_else(|| {
            entries.iter().find(|n| {
                let low = n.to_ascii_lowercase();
                low.ends_with(".html") || low.ends_with(".htm")
            })
        })
    {
        return Some(("web", html.clone()));
    }
    if let Some(vid) = entries.iter().find(|n| {
        let low = n.to_ascii_lowercase();
        !low.starts_with("preview.")
            && [
                ".mp4", ".webm", ".mkv", ".mov", ".avi", ".m4v", ".wmv", ".gif", ".png", ".jpg",
                ".jpeg", ".webp",
            ]
            .iter()
            .any(|ext| low.ends_with(ext))
    }) {
        return Some(("video", vid.clone()));
    }
    if let Some(exe) = entries
        .iter()
        .find(|n| n.to_ascii_lowercase().ends_with(".exe"))
    {
        return Some(("application", exe.clone()));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_video_project_json_case_insensitively() {
        let raw = r#"{
            "title": "Cyber Rain Loop",
            "type": "Video",
            "file": "rain_4k.mp4",
            "preview": "preview.jpg",
            "tags": ["Cyberpunk", "Rain"],
            "general": {
                "supportsaudioprocessing": false,
                "properties": {
                    "schemecolor": {
                        "order": 0,
                        "text": "ui_browse_properties_scheme_color",
                        "type": "color",
                        "value": "0.1 0.2 0.3"
                    }
                }
            }
        }"#;

        let proj = WallpaperProject::parse_str(raw).expect("valid project.json");
        assert_eq!(proj.title, "Cyber Rain Loop");
        assert_eq!(proj.wallpaper_type(), WallpaperType::Video);
        assert_eq!(proj.all_properties().len(), 1);
        assert_eq!(
            proj.resolve_entry_path(Path::new("C:/wallpapers/123"))
                .expect("valid relative path"),
            PathBuf::from("C:/wallpapers/123/rain_4k.mp4")
        );
    }

    #[test]
    fn rejects_directory_traversal_in_entry_file() {
        let raw = r#"{ "title": "Bad", "type": "video", "file": "../../evil.mp4" }"#;
        let proj = WallpaperProject::parse_str(raw).expect("valid json");
        assert!(
            proj.resolve_entry_path(Path::new("C:/wallpapers/123"))
                .is_err()
        );
    }

    #[test]
    fn infers_wallpaper_type_from_file_extension_when_type_is_omitted() {
        let raw = r#"{ "title": "Techno", "file": "techno.json" }"#;
        let proj = WallpaperProject::parse_str(raw).expect("valid legacy project.json");
        assert_eq!(proj.wallpaper_type(), WallpaperType::Scene);
    }

    #[test]
    fn null_general_block_is_treated_as_empty() {
        let raw = r#"{"file":"a.mp4","general":null,"title":"Old video","type":"video"}"#;
        let proj = WallpaperProject::parse_str(raw).expect("null general");
        assert_eq!(proj.title, "Old video");
        assert!(proj.general.properties.is_empty());
    }

    #[test]
    fn parses_workshop_preset_dependency_and_property_overrides() {
        let raw = r#"{
            "title": "blue ness",
            "dependency": "2156479578",
            "preset": {
                "background_color": "0 0.02 0.04",
                "speed": 2.5,
                "Texte": null
            }
        }"#;
        let proj = WallpaperProject::parse_str(raw).expect("valid preset project.json");
        assert_eq!(proj.wallpaper_type(), WallpaperType::Preset);
        assert_eq!(proj.preset_target(), Some("2156479578"));
        let overrides = proj.preset_overrides();
        assert_eq!(overrides.len(), 2);
        assert_eq!(
            overrides.get("background_color").and_then(Value::as_str),
            Some("0 0.02 0.04")
        );
    }
}
