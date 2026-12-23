//! Looks for newer Linux packages. Packages are installed with the tools of each distribution, so the
//! app only says that there is a new one and opens its page: the functions that download and launch
//! the Windows installer always fail here.

use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::http::Get;
pub use crate::update_types::{UpdateCheckResult, UpdateDownloadProgress};

/// GitHub repository with the Linux packages.
const REPOSITORY: &str = "Nonit0/frame-rust";
/// This build can look for new versions.
pub const IS_SUPPORTED: bool = true;
/// Current application version.
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
/// Number of the package of this version, set when packages are built (`linux-v2.5.3-1` is `1`).
const PACKAGE_RELEASE: Option<&str> = option_env!("FRAME_PACKAGE_RELEASE");

const UNSUPPORTED: &str = "Updates are installed with the package of your distribution";

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    body: Option<String>,
}

/// The list of changes: the items of the release text, without the installation table.
fn changes(body: &str) -> String {
    body.lines()
        .map(str::trim)
        .filter(|line| line.starts_with("- "))
        .take(10)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Version and package number of a tag such as `linux-v2.5.3-1`.
fn parse_tag(tag: &str) -> Option<([u32; 3], u32)> {
    let (version, package) = tag.strip_prefix("linux-v")?.split_once('-')?;
    let numbers: Vec<u32> = version
        .split('.')
        .map(|part| part.parse().ok())
        .collect::<Option<_>>()?;
    Some((numbers.try_into().ok()?, package.parse().ok()?))
}

/// Asks GitHub for the newest Linux package.
#[must_use]
pub fn check_for_updates() -> UpdateCheckResult {
    let mut body = Vec::new();
    let request = Get {
        host: "api.github.com",
        path: &format!("/repos/{REPOSITORY}/releases/latest"),
        user_agent: "frame-rust-updater",
        max_bytes: 4 * 1024 * 1024,
        allow_redirects: false,
    };
    let release = request
        .stream(|chunk, _| {
            body.extend_from_slice(chunk);
            Ok(())
        })
        .and_then(|()| serde_json::from_slice(&body).map_err(|err| err.to_string()));
    // Built from the repository without a number: only another version counts as newer.
    let package = match PACKAGE_RELEASE {
        Some(number) => number.parse().unwrap_or(u32::MAX),
        None => u32::MAX,
    };
    compare(release, CURRENT_VERSION, package)
}

fn compare(release: Result<Release, String>, version: &str, package: u32) -> UpdateCheckResult {
    let mut result = UpdateCheckResult {
        current_version: version.to_owned(),
        latest_version: None,
        update_available: false,
        msi_url: None,
        msi_name: None,
        msi_size_bytes: None,
        msi_sha256: None,
        sha256sums_url: None,
        release_url: Some(format!("https://github.com/{REPOSITORY}/releases/latest")),
        release_notes: String::new(),
        error: None,
    };
    let release = match release {
        Ok(release) => release,
        Err(err) => {
            result.error = Some(err);
            return result;
        }
    };
    let current = parse_tag(&format!("linux-v{version}-{package}"));
    result.update_available = parse_tag(&release.tag_name)
        .zip(current)
        .is_some_and(|(latest, current)| latest > current);
    result.latest_version = Some(release.tag_name.trim_start_matches("linux-").to_owned());
    result.release_notes = changes(release.body.as_deref().unwrap_or_default());
    let page = format!("https://github.com/{REPOSITORY}/");
    if release.html_url.starts_with(&page) {
        result.release_url = Some(release.html_url);
    }
    result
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_are_only_the_listed_changes() {
        let body = "Packages of…\r\n\r\n- One.\r\n- Two.\r\n\r\n| Arch | `pacman` |\r\n";
        assert_eq!(changes(body), "- One.\n- Two.");
        assert_eq!(changes("| Arch | `pacman` |"), "");
    }

    fn is_newer(tag: &str, version: &str, package: u32) -> bool {
        let release = Release {
            tag_name: tag.to_owned(),
            html_url: String::new(),
            body: None,
        };
        compare(Ok(release), version, package).update_available
    }

    #[test]
    fn newer_packages_and_versions_are_announced() {
        assert!(is_newer("linux-v2.5.3-2", "2.5.3", 1));
        assert!(is_newer("linux-v2.10.0-1", "2.9.9", 7));
        assert!(!is_newer("linux-v2.5.3-1", "2.5.3", 1));
        assert!(!is_newer("linux-v2.5.2-9", "2.5.3", 1));
        assert!(!is_newer("linux-v2.5.3-9", "2.5.3", u32::MAX));
        assert!(!is_newer("v9.0.0", "2.5.3", 1));
        assert!(!is_newer("linux-v2.5-1", "2.4.0", 1));
    }

    #[test]
    fn only_pages_of_the_repository_are_opened() {
        let release = Release {
            tag_name: "linux-v2.5.3-2".to_owned(),
            html_url: "https://example.com/".to_owned(),
            body: Some("- One.".to_owned()),
        };
        let result = compare(Ok(release), "2.5.3", 1);
        assert_eq!(result.latest_version.as_deref(), Some("v2.5.3-2"));
        assert_eq!(result.release_notes, "- One.");
        assert_eq!(
            result.release_url.as_deref(),
            Some("https://github.com/Nonit0/frame-rust/releases/latest")
        );
        assert!(compare(Err("offline".into()), "2.5.3", 1).error.is_some());
    }
}
