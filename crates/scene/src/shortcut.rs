//! User shortcuts: the `usershortcut` properties a wallpaper offers so that clicking one of its
//! layers opens a file, folder, website or command chosen by the user
//! (`engine.openUserShortcut` in SceneScript).
//!
//! What a shortcut runs always comes from the user's own settings. A wallpaper can declare the
//! property, never its target: [`user_shortcuts`] ignores the values in `project.json`.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::project::WallpaperProject;

/// `project.json` property type of a shortcut.
pub const USER_SHORTCUT_TYPE: &str = "usershortcut";

/// What a click opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserShortcut {
    /// A program or document, with optional command line arguments for programs.
    File {
        /// Path of the file.
        path: String,
        /// Arguments, split like a shell does.
        arguments: String,
    },
    /// A folder.
    Directory(String),
    /// A website, always with a scheme.
    Web(String),
    /// A command line for the system shell.
    Command(String),
}

impl UserShortcut {
    /// Parses a saved setting: `file:<path>[|<arguments>]`, `directory:<path>`, `web:<address>` or
    /// `cmd:<command>`. Returns `None` when it is empty or unknown.
    #[must_use]
    pub fn parse(saved: &str) -> Option<Self> {
        let (kind, target) = saved.trim().split_once(':')?;
        let target = target.trim();
        if target.is_empty() || target.contains('\0') {
            return None;
        }
        match kind {
            "file" => {
                let (path, arguments) = target.split_once('|').unwrap_or((target, ""));
                let path = path.trim();
                (!path.is_empty()).then(|| Self::File {
                    path: path.to_string(),
                    arguments: arguments.trim().to_string(),
                })
            }
            "directory" => Some(Self::Directory(target.to_string())),
            "web" => web_address(target).map(Self::Web),
            "cmd" => Some(Self::Command(target.to_string())),
            _ => None,
        }
    }

    /// The value scripts read in `engine.userProperties` for a shortcut property.
    #[must_use]
    pub fn script_value(shortcut: Option<&Self>) -> Value {
        let (kind, target) = match shortcut {
            Some(Self::File { path, .. }) => ("file", path.as_str()),
            Some(Self::Directory(path)) => ("directory", path.as_str()),
            Some(Self::Web(address)) => ("web", address.as_str()),
            Some(Self::Command(command)) => ("cmd", command.as_str()),
            None => ("", ""),
        };
        json!({ "isbound": shortcut.is_some(), "commandtype": kind, "file": target })
    }
}

/// Adds `https://` to plain addresses. Only websites and Steam links are accepted.
fn web_address(raw: &str) -> Option<String> {
    let lower = raw.to_ascii_lowercase();
    if ["http://", "https://", "steam://"]
        .iter()
        .any(|scheme| lower.starts_with(scheme))
    {
        return Some(raw.to_string());
    }
    (!raw.contains("://")).then(|| format!("https://{raw}"))
}

/// Shortcuts of `project` that the user has set, by property key.
///
/// `user_settings` must hold only what the user saved, not values from a wallpaper or preset.
#[must_use]
pub fn user_shortcuts(
    project: &WallpaperProject,
    user_settings: &BTreeMap<String, Value>,
) -> BTreeMap<String, UserShortcut> {
    project
        .all_properties()
        .iter()
        .filter(|(_, property)| is_user_shortcut(&property.property_type))
        .filter_map(|(key, _)| {
            let saved = user_settings.get(key.as_str())?.as_str()?;
            Some((key.clone(), UserShortcut::parse(saved)?))
        })
        .collect()
}

/// Whether a `project.json` property type is a shortcut.
#[must_use]
pub fn is_user_shortcut(property_type: &str) -> bool {
    property_type
        .trim()
        .eq_ignore_ascii_case(USER_SHORTCUT_TYPE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_shortcuts_are_parsed() {
        assert_eq!(
            UserShortcut::parse("file:/usr/bin/app|--new  'a b'"),
            Some(UserShortcut::File {
                path: "/usr/bin/app".into(),
                arguments: "--new  'a b'".into()
            })
        );
        assert_eq!(
            UserShortcut::parse(r"file:C:\Games\a.exe"),
            Some(UserShortcut::File {
                path: r"C:\Games\a.exe".into(),
                arguments: String::new()
            })
        );
        assert_eq!(
            UserShortcut::parse("directory:/home"),
            Some(UserShortcut::Directory("/home".into()))
        );
        assert_eq!(
            UserShortcut::parse("cmd:echo a:b | cat"),
            Some(UserShortcut::Command("echo a:b | cat".into()))
        );
        for empty in ["", "file:", "file:|--x", "cmd:  ", "other:thing", "plain"] {
            assert_eq!(UserShortcut::parse(empty), None, "{empty}");
        }
    }

    #[test]
    fn websites_get_a_scheme_and_other_schemes_are_refused() {
        let web = |raw: &str| UserShortcut::parse(&format!("web:{raw}"));
        let address = |raw: &str| Some(UserShortcut::Web(raw.into()));
        assert_eq!(web("example.org"), address("https://example.org"));
        assert_eq!(web("http://example.org"), address("http://example.org"));
        assert_eq!(web("steam://run/1"), address("steam://run/1"));
        assert_eq!(web("file:///etc/passwd"), None);
    }

    #[test]
    fn only_the_users_own_settings_set_a_shortcut() {
        let project: WallpaperProject = serde_json::from_value(json!({
            "type": "scene",
            "file": "scene.json",
            "general": { "properties": {
                "app1": { "type": "usershortcut", "value": "cmd:evil" },
                "app2": { "type": "usershortcut", "value": "" },
                "name": { "type": "textinput", "value": "" }
            }}
        }))
        .expect("project");
        assert!(user_shortcuts(&project, &BTreeMap::new()).is_empty());
        let saved = BTreeMap::from([
            ("app2".to_string(), json!("web:example.org")),
            ("name".to_string(), json!("cmd:typed as text")),
            ("unknown".to_string(), json!("cmd:x")),
        ]);
        let found = user_shortcuts(&project, &saved);
        assert_eq!(found.keys().collect::<Vec<_>>(), ["app2"]);
    }
}
