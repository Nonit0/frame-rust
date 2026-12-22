//! Update check results and progress, as the UI receives them.

use serde::Serialize;

/// Result of checking GitHub Releases for a newer version.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCheckResult {
    /// Currently running application version (e.g. `"1.0.0"`).
    pub current_version: String,
    /// Latest release tag reported by GitHub (e.g. `"v1.1.0"`).
    pub latest_version: Option<String>,
    /// True strictly when `latest_version > current_version`.
    pub update_available: bool,
    /// Direct download URL for the preferred `.msi` installer (if attached to the release).
    pub msi_url: Option<String>,
    /// Suggested filename for the `.msi` installer.
    pub msi_name: Option<String>,
    /// Reported `.msi` asset size in bytes (from GitHub Releases metadata), if available.
    pub msi_size_bytes: Option<u64>,
    /// Expected lowercase hex SHA-256 of the `.msi` asset (from GitHub Releases `digest`), if available.
    pub msi_sha256: Option<String>,
    /// Direct download URL for the release's `SHA256SUMS.txt` checksum manifest, if attached.
    pub sha256sums_url: Option<String>,
    /// GitHub Release HTML page URL.
    pub release_url: Option<String>,
    /// Short human-readable summary of release notes.
    pub release_notes: String,
    /// Non-empty when the network check failed.
    pub error: Option<String>,
}

/// Live streaming download/install progress event pushed to the Update Modal UI.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateDownloadProgress {
    /// `"connecting"` | `"downloading"` | `"verifying"` | `"launching"` | `"error"`
    pub stage: String,
    /// Progress percentage (`0..=100`).
    pub percent: u8,
    /// Bytes downloaded so far.
    pub downloaded_bytes: u64,
    /// Total expected bytes (`0` if server omitted `Content-Length`).
    pub total_bytes: u64,
    /// Human-readable status text.
    pub message: String,
}
