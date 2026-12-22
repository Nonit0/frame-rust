//! Per-user directory for everything frame-rust stores besides its settings.

use std::path::PathBuf;

/// Base directory for local application data: `%LOCALAPPDATA%` on Windows and the XDG data home
/// on Linux, or the temporary directory when neither is known.
///
/// Callers append `frame-rust/...`.
#[must_use]
pub fn local_data_dir() -> PathBuf {
    #[cfg(not(target_os = "linux"))]
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    #[cfg(target_os = "linux")]
    let base = crate::linux_paths::data_home();
    base.unwrap_or_else(std::env::temp_dir)
}
