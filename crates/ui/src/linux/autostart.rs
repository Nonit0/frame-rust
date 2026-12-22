//! Start with the session through an XDG autostart entry
//! (`~/.config/autostart/frame-rust.desktop`). The entry only exists after the user asks for it.

use std::fs;
use std::path::{Path, PathBuf};

fn entry_path() -> Option<PathBuf> {
    frame_scene::linux_paths::config_home().map(|dir| dir.join("autostart/frame-rust.desktop"))
}

/// Formats the `Exec` command, quoted as the desktop entry specification asks.
#[must_use]
pub fn format_autostart_command(exe_path: &Path) -> String {
    let mut quoted = String::from("\"");
    for c in exe_path.to_string_lossy().chars() {
        match c {
            // Escaped once for the quoted argument and once for the string value.
            '"' | '`' | '$' => quoted.push_str("\\\\"),
            '\\' => quoted.push_str("\\\\\\"),
            '%' => quoted.push('%'),
            _ => {}
        }
        quoted.push(c);
    }
    quoted.push_str("\" --minimized");
    quoted
}

fn entry_text(exe: &Path) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nName=frame-rust\nComment=Live wallpapers\n\
         Exec={}\nIcon=frame-rust\nTerminal=false\nX-GNOME-Autostart-enabled=true\n",
        format_autostart_command(exe)
    )
}

/// Desktop settings turn an entry off by editing these keys instead of deleting the file.
fn entry_is_enabled(text: &str) -> bool {
    !text.lines().any(|line| {
        let line = line.replace(' ', "");
        line.eq_ignore_ascii_case("Hidden=true")
            || line.eq_ignore_ascii_case("X-GNOME-Autostart-enabled=false")
    })
}

/// Linux desktops have no separate switch that overrides the entry.
#[must_use]
pub const fn is_task_manager_startup_disabled() -> bool {
    false
}

/// Returns `true` if the entry exists and is enabled.
#[must_use]
pub fn is_autostart_enabled() -> bool {
    entry_path()
        .and_then(|path| fs::read_to_string(path).ok())
        .is_some_and(|text| entry_is_enabled(&text))
}

/// Executable named by an entry this module wrote.
fn entry_executable(text: &str) -> Option<PathBuf> {
    let quoted = text.lines().find_map(|line| line.strip_prefix("Exec=\""))?;
    let (path, _) = quoted.rsplit_once('"')?;
    Some(PathBuf::from(path.replace("%%", "%").replace("\\\\", "")))
}

/// Returns the current state. An enabled entry whose executable is gone (for example because the
/// program was moved) is pointed at this one.
pub fn reconcile_autostart_on_launch() -> bool {
    let Some(path) = entry_path() else {
        return false;
    };
    let Ok(text) = fs::read_to_string(&path) else {
        return false;
    };
    let enabled = entry_is_enabled(&text);
    if enabled
        && entry_executable(&text).is_some_and(|exe| !exe.is_file())
        && let Ok(exe) = std::env::current_exe()
    {
        let _ = fs::write(path, entry_text(&exe));
    }
    enabled
}

/// Creates or removes the entry.
pub fn set_autostart_enabled(enabled: bool) -> Result<(), String> {
    let path = entry_path().ok_or("the home directory is unknown")?;
    if enabled {
        let exe = std::env::current_exe()
            .map_err(|err| format!("cannot locate the frame-rust executable: {err}"))?;
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)
                .map_err(|err| format!("cannot create `{}`: {err}", dir.display()))?;
        }
        fs::write(&path, entry_text(&exe))
            .map_err(|err| format!("cannot write `{}`: {err}", path.display()))
    } else {
        match fs::remove_file(&path) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                Err(format!("cannot remove `{}`: {err}", path.display()))
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_the_command() {
        assert_eq!(
            format_autostart_command(Path::new("/opt/my apps/50%/frame-ui")),
            "\"/opt/my apps/50%%/frame-ui\" --minimized"
        );
        assert_eq!(
            format_autostart_command(Path::new("/a$b")),
            "\"/a\\\\$b\" --minimized"
        );
    }

    #[test]
    fn respects_entries_disabled_by_the_desktop() {
        let text = entry_text(Path::new("/usr/bin/frame-ui"));
        assert!(entry_is_enabled(&text));
        assert_eq!(
            entry_executable(&text),
            Some(PathBuf::from("/usr/bin/frame-ui"))
        );
        assert!(!entry_is_enabled(
            &text.replace("enabled=true", "enabled=false")
        ));
        assert!(!entry_is_enabled(&format!("{text}Hidden=true\n")));
    }
}
