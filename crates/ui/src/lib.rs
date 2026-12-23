//! Desktop GUI application (`frame-ui`) built on a native Win32 or GTK window + on-demand
//! WebView2 or WebKitGTK (`wry`), Wallpaper Engine–inspired library browser, dynamic `project.json`
//! property inspector, multi-monitor display map, system tray integration, and an
//! isolated background wallpaper worker supervisor.

mod accent;
pub mod app;
pub mod archive;
#[cfg_attr(target_os = "linux", path = "linux/autostart.rs")]
pub mod autostart;
pub mod catalog;
#[cfg_attr(target_os = "linux", path = "linux/hotkeys.rs")]
pub mod hotkeys;
#[cfg(target_os = "linux")]
#[path = "linux/http.rs"]
mod http;
pub mod i18n;
#[cfg_attr(target_os = "linux", path = "linux/instance.rs")]
pub mod instance;
pub mod ipc;
mod labels;
#[cfg_attr(target_os = "linux", path = "linux/process.rs")]
mod process;
pub mod protocol;
pub mod sources;
#[cfg_attr(target_os = "linux", path = "linux/static_wallpaper.rs")]
pub mod static_wallpaper;
pub mod supervisor;
mod update_types;
#[cfg_attr(target_os = "linux", path = "linux/updater.rs")]
pub mod updater;
#[cfg(windows)]
mod video_frame;
#[cfg_attr(target_os = "linux", path = "linux/window.rs")]
pub mod window;
pub mod workshop;
pub mod youtube;

/// Returns the per-user diagnostics log directory (`%LOCALAPPDATA%\frame-rust\logs`, or
/// `~/.local/share/frame-rust/logs` on Linux).
#[must_use]
pub fn logs_dir() -> std::path::PathBuf {
    let base = frame_scene::local_data_dir();
    base.join("frame-rust").join("logs")
}

pub use accent::WindowsAccentPalette;
pub use app::{UiApp, UiAppConfig};
pub use supervisor::{SupervisorStatus, WallpaperSupervisor};

/// Returns the crate identifier for smoke testing the workspace layout.
#[must_use]
pub const fn crate_name() -> &'static str {
    "frame-ui"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholder_smoke_test() {
        assert_eq!(crate_name(), "frame-ui");
    }
}
