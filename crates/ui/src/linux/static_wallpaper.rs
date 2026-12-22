//! Copying a still of the live wallpaper to the system wallpaper and lock screen is only done on
//! Windows. The Linux UI hides those settings, and this type keeps the supervisor free of
//! platform checks.

use std::path::PathBuf;

use frame_scene::AppSettings;

/// Does nothing on Linux.
#[derive(Debug, Default)]
pub struct StaticWallpaperSyncer;

impl StaticWallpaperSyncer {
    /// Creates the syncer.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// Does nothing.
    pub fn schedule_apply(
        &self,
        _monitor_key: &str,
        _wallpaper_path: PathBuf,
        _worker_exe: PathBuf,
        _settings: &AppSettings,
        _update_lockscreen: bool,
    ) {
    }

    /// Does nothing.
    pub fn schedule_restore_desktop(&self) {}

    /// Does nothing.
    pub fn schedule_restore_lockscreen(&self) {}
}
