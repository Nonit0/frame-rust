//! Releases only carry Windows installers, so the Linux build never looks for updates and its UI
//! hides the update controls. The functions mirror `updater.rs` to keep the app free of platform
//! checks; none of them touches the network.

use std::path::{Path, PathBuf};

pub use crate::update_types::{UpdateCheckResult, UpdateDownloadProgress};

/// Current application version.
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

const UNSUPPORTED: &str = "Updates are only available on Windows";

/// Reports that there is no update.
#[must_use]
pub fn check_for_updates() -> UpdateCheckResult {
    UpdateCheckResult {
        current_version: CURRENT_VERSION.to_owned(),
        latest_version: None,
        update_available: false,
        msi_url: None,
        msi_name: None,
        msi_size_bytes: None,
        msi_sha256: None,
        sha256sums_url: None,
        release_url: None,
        release_notes: String::new(),
        error: None,
    }
}

/// Always fails: a Windows installer is of no use here.
pub fn download_msi_with_progress<F>(
    _msi_url: &str,
    _msi_name: Option<&str>,
    _expected_size_bytes: Option<u64>,
    _expected_sha256: Option<&str>,
    _sha256sums_url: Option<&str>,
    _on_progress: F,
) -> Result<PathBuf, String>
where
    F: FnMut(UpdateDownloadProgress),
{
    Err(UNSUPPORTED.to_owned())
}

/// Linux builds have no installer.
#[must_use]
pub const fn is_portable_install() -> bool {
    false
}

/// Always fails: see [`download_msi_with_progress`].
pub fn launch_detached_msi_upgrade(
    _msi_path: &Path,
    _wait_pid: u32,
    _current_exe: Option<&Path>,
) -> Result<(), String> {
    Err(UNSUPPORTED.to_owned())
}
