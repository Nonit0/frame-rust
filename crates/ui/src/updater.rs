//! Zero-dependency native Windows (`WinHttp`) auto-update checker & `.msi` installer launcher
//! backed by GitHub Releases (`aliumutidiz/frame-rust`).

use std::ffi::c_void;
use std::fs;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde::Deserialize;
use windows::Win32::Networking::WinHttp::{
    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE, WINHTTP_OPTION_REDIRECT_POLICY,
    WINHTTP_OPTION_REDIRECT_POLICY_NEVER, WINHTTP_QUERY_CONTENT_LENGTH, WINHTTP_QUERY_FLAG_NUMBER,
    WINHTTP_QUERY_LOCATION, WINHTTP_QUERY_STATUS_CODE, WinHttpAddRequestHeaders,
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable,
    WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    WinHttpSetOption,
};
use windows::core::PCWSTR;

pub use crate::update_types::{UpdateCheckResult, UpdateDownloadProgress};

/// GitHub repository queried for official releases.
pub const GITHUB_REPO_OWNER: &str = "aliumutidiz";
/// GitHub repository name queried for official releases.
pub const GITHUB_REPO_NAME: &str = "frame-rust";
/// This build can look for new versions.
pub const IS_SUPPORTED: bool = true;
/// Current compiled application version (`Cargo.toml`).
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Deserialize)]
struct GithubRelease {
    tag_name: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    assets: Vec<GithubAsset>,
}

#[derive(Debug, Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    digest: Option<String>,
}

/// Parsed SemVer core + pre-release flag (`major.minor.patch[-pre]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SemVer {
    /// Major version component.
    pub major: u32,
    /// Minor version component.
    pub minor: u32,
    /// Patch version component.
    pub patch: u32,
    /// True if a `-alpha`/`-beta`/`-rc` suffix was present.
    pub is_prerelease: bool,
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.major, self.minor, self.patch, !self.is_prerelease).cmp(&(
            other.major,
            other.minor,
            other.patch,
            !other.is_prerelease,
        ))
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Parses a SemVer string such as `"v1.0.0"`, `"0.2.1-beta"`, or `"1.2.3"`.
#[must_use]
pub fn parse_semver(raw: &str) -> Option<SemVer> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    let (core, is_prerelease) = match trimmed.split_once('-') {
        Some((c, _)) => (c, true),
        None => (trimmed, false),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next()?.parse::<u32>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u32>().ok()?;
    Some(SemVer {
        major,
        minor,
        patch,
        is_prerelease,
    })
}

/// Queries GitHub Releases API for the latest official `frame-rust` release.
#[must_use]
pub fn check_for_updates() -> UpdateCheckResult {
    let path = format!("/repos/{GITHUB_REPO_OWNER}/{GITHUB_REPO_NAME}/releases/latest");
    match winhttp_https_get_bytes("api.github.com", &path, true) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            parse_github_release_json(&text, CURRENT_VERSION)
        }
        Err(err) => UpdateCheckResult {
            current_version: CURRENT_VERSION.to_string(),
            latest_version: None,
            update_available: false,
            msi_url: None,
            msi_name: None,
            msi_size_bytes: None,
            msi_sha256: None,
            sha256sums_url: None,
            release_url: Some(format!(
                "https://github.com/{GITHUB_REPO_OWNER}/{GITHUB_REPO_NAME}/releases"
            )),
            release_notes: String::new(),
            error: Some(err),
        },
    }
}

/// Parses a GitHub Releases API JSON payload and compares it against `current_version`.
#[must_use]
pub fn parse_github_release_json(json: &str, current_version: &str) -> UpdateCheckResult {
    let parsed: GithubRelease = match serde_json::from_str(json) {
        Ok(r) => r,
        Err(err) => {
            return UpdateCheckResult {
                current_version: current_version.to_string(),
                latest_version: None,
                update_available: false,
                msi_url: None,
                msi_name: None,
                msi_size_bytes: None,
                msi_sha256: None,
                sha256sums_url: None,
                release_url: Some(format!(
                    "https://github.com/{GITHUB_REPO_OWNER}/{GITHUB_REPO_NAME}/releases"
                )),
                release_notes: String::new(),
                error: Some(format!("failed to parse GitHub release metadata: {err}")),
            };
        }
    };

    if parsed.draft {
        return UpdateCheckResult {
            current_version: current_version.to_string(),
            latest_version: None,
            update_available: false,
            msi_url: None,
            msi_name: None,
            msi_size_bytes: None,
            msi_sha256: None,
            sha256sums_url: None,
            release_url: Some(parsed.html_url),
            release_notes: String::new(),
            error: None,
        };
    }

    let current_sv = parse_semver(current_version);
    let latest_sv = parse_semver(&parsed.tag_name).map(|mut sv| {
        if parsed.prerelease {
            sv.is_prerelease = true;
        }
        sv
    });
    let update_available = match (current_sv, latest_sv) {
        (Some(cur), Some(lat)) => lat > cur,
        _ => false,
    };

    let msi_asset = parsed
        .assets
        .iter()
        .find(|a| a.name.to_ascii_lowercase().ends_with(".msi"));
    let sums_asset = parsed
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case("SHA256SUMS.txt"));
    let msi_sha256 = msi_asset
        .and_then(|a| a.digest.as_deref())
        .and_then(parse_github_sha256_digest);

    let summary_notes: String = parsed
        .body
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(8)
        .collect::<Vec<_>>()
        .join("\n");

    UpdateCheckResult {
        current_version: current_version.to_string(),
        latest_version: Some(parsed.tag_name),
        update_available,
        msi_url: msi_asset.map(|a| a.browser_download_url.clone()),
        msi_name: msi_asset.map(|a| a.name.clone()),
        msi_size_bytes: msi_asset.and_then(|a| (a.size > 0).then_some(a.size)),
        msi_sha256,
        sha256sums_url: sums_asset.map(|a| a.browser_download_url.clone()),
        release_url: if parsed.html_url.is_empty() {
            Some(format!(
                "https://github.com/{GITHUB_REPO_OWNER}/{GITHUB_REPO_NAME}/releases"
            ))
        } else {
            Some(parsed.html_url)
        },
        release_notes: summary_notes,
        error: None,
    }
}

/// Returns `true` when the currently running `frame-rust.exe` appears to be running from a
/// portable `.zip` extraction rather than the standard per-user MSI install directory
/// (`%LOCALAPPDATA%\Programs\frame-rust\`, or legacy `%LOCALAPPDATA%\frame-rust\`). Portable
/// builds open the release page instead of running `msiexec` so updating never creates a duplicate
/// installation.
#[must_use]
pub fn is_portable_install() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    is_portable_exe_path(
        &exe,
        std::env::var_os("LOCALAPPDATA").as_deref(),
        std::env::var_os("ProgramFiles").as_deref(),
    )
}

fn is_portable_exe_path(
    exe: &Path,
    local_appdata: Option<&std::ffi::OsStr>,
    program_files: Option<&std::ffi::OsStr>,
) -> bool {
    let Some(exe_parent) = exe.parent() else {
        return false;
    };
    let exe_norm = exe_parent
        .to_string_lossy()
        .replace('/', "\\")
        .to_ascii_lowercase();
    let exe_trimmed = exe_norm.trim_end_matches('\\');

    let mut msi_roots: Vec<PathBuf> = Vec::new();
    if let Some(la) = local_appdata {
        let base = PathBuf::from(la);
        // Current WiX v5 per-user installer directory (`installer/frame-rust.wxs`).
        msi_roots.push(base.join("Programs").join("frame-rust"));
        // Legacy per-user path.
        msi_roots.push(base.join("frame-rust"));
    }
    if let Some(pf) = program_files {
        msi_roots.push(PathBuf::from(pf).join("frame-rust"));
    }
    if msi_roots.is_empty() {
        return false;
    }

    !msi_roots.iter().any(|root| {
        let root_norm = root
            .to_string_lossy()
            .replace('/', "\\")
            .to_ascii_lowercase();
        let root_trimmed = root_norm.trim_end_matches('\\');
        exe_trimmed == root_trimmed || exe_trimmed.starts_with(&format!("{root_trimmed}\\"))
    })
}

/// Downloads a SHA-256-verified `.msi` installer from GitHub Releases into
/// `%TEMP%\frame-rust-updates\` without launching it yet (so the caller can shut down all
/// running executables cleanly first).
pub fn download_msi_with_progress<F>(
    msi_url: &str,
    msi_name: Option<&str>,
    expected_size_bytes: Option<u64>,
    expected_sha256: Option<&str>,
    sha256sums_url: Option<&str>,
    mut on_progress: F,
) -> Result<PathBuf, String>
where
    F: FnMut(UpdateDownloadProgress),
{
    let expected_total = expected_size_bytes.unwrap_or(0);
    on_progress(UpdateDownloadProgress {
        stage: "connecting".to_string(),
        percent: 0,
        downloaded_bytes: 0,
        total_bytes: expected_total,
        message: "Connecting to GitHub Releases…".to_string(),
    });

    let (host, path) = match parse_trusted_github_https_url(msi_url) {
        Ok(v) => v,
        Err(err) => {
            on_progress(UpdateDownloadProgress {
                stage: "error".to_string(),
                percent: 0,
                downloaded_bytes: 0,
                total_bytes: expected_total,
                message: err.clone(),
            });
            return Err(err);
        }
    };

    let mut last_emit = Instant::now() - Duration::from_secs(1);
    let mut last_pct: u8 = 255;
    let bytes = match winhttp_https_get_bytes_streaming(
        &host,
        &path,
        false,
        expected_total,
        |downloaded, total| {
            let pct = downloaded
                .saturating_mul(95)
                .checked_div(total)
                .map_or(0, |v| v.min(95) as u8);
            if pct != last_pct || last_emit.elapsed() >= Duration::from_millis(60) {
                last_pct = pct;
                last_emit = Instant::now();
                on_progress(UpdateDownloadProgress {
                    stage: "downloading".to_string(),
                    percent: pct.max(1),
                    downloaded_bytes: downloaded,
                    total_bytes: total,
                    message: "Downloading Windows installer…".to_string(),
                });
            }
        },
    ) {
        Ok(b) => b,
        Err(err) => {
            on_progress(UpdateDownloadProgress {
                stage: "error".to_string(),
                percent: 0,
                downloaded_bytes: 0,
                total_bytes: expected_total,
                message: err.clone(),
            });
            return Err(err);
        }
    };

    let final_total = bytes.len() as u64;
    on_progress(UpdateDownloadProgress {
        stage: "verifying".to_string(),
        percent: 97,
        downloaded_bytes: final_total,
        total_bytes: final_total,
        message: "Verifying Windows Installer package & SHA-256…".to_string(),
    });

    // Verify Windows Installer OLE Compound File magic (`D0 CF 11 E0 A1 B1 1A E1`).
    if bytes.len() < 8 || bytes[..8] != [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1] {
        let err = "downloaded update file is not a valid Windows .msi installer".to_string();
        on_progress(UpdateDownloadProgress {
            stage: "error".to_string(),
            percent: 0,
            downloaded_bytes: final_total,
            total_bytes: final_total,
            message: err.clone(),
        });
        return Err(err);
    }

    // Resolve expected SHA-256 from release metadata (`asset.digest`) and/or `SHA256SUMS.txt`.
    let safe_name = msi_name
        .and_then(|n| Path::new(n).file_name().and_then(|f| f.to_str()))
        .filter(|n| n.to_ascii_lowercase().ends_with(".msi"))
        .unwrap_or("frame-rust-update.msi");
    let sums_sha = sha256sums_url.and_then(|sums_url| {
        let (shost, spath) = parse_trusted_github_https_url(sums_url).ok()?;
        let sums_bytes = winhttp_https_get_bytes(&shost, &spath, false).ok()?;
        let text = String::from_utf8(sums_bytes).ok()?;
        parse_sha256sums_entry(&text, safe_name)
    });
    let expected_hash = match (expected_sha256.and_then(normalize_sha256_hex), sums_sha) {
        (Some(a), Some(b)) if a != b => {
            let err = "release metadata SHA-256 disagrees with SHA256SUMS.txt; aborting update"
                .to_string();
            on_progress(UpdateDownloadProgress {
                stage: "error".to_string(),
                percent: 0,
                downloaded_bytes: final_total,
                total_bytes: final_total,
                message: err.clone(),
            });
            return Err(err);
        }
        (Some(a), _) => a,
        (None, Some(b)) => b,
        (None, None) => {
            let err = "missing SHA-256 checksum for this release; refusing unverified MSI install"
                .to_string();
            on_progress(UpdateDownloadProgress {
                stage: "error".to_string(),
                percent: 0,
                downloaded_bytes: final_total,
                total_bytes: final_total,
                message: err.clone(),
            });
            return Err(err);
        }
    };
    let actual_hash = sha256_hex(&bytes);
    if actual_hash != expected_hash {
        let err = format!(
            "MSI SHA-256 mismatch (expected {}, got {}); refusing install",
            &expected_hash[..12],
            &actual_hash[..12]
        );
        on_progress(UpdateDownloadProgress {
            stage: "error".to_string(),
            percent: 0,
            downloaded_bytes: final_total,
            total_bytes: final_total,
            message: err.clone(),
        });
        return Err(err);
    }

    let dir = std::env::temp_dir().join("frame-rust-updates");
    fs::create_dir_all(&dir)
        .map_err(|e| format!("failed to create update dir `{}`: {e}", dir.display()))?;
    let dest = dir.join(safe_name);
    let tmp_dest = dir.join(format!("{safe_name}.tmp.{}", std::process::id()));
    fs::write(&tmp_dest, &bytes)
        .map_err(|e| format!("failed to save installer `{}`: {e}", tmp_dest.display()))?;
    let _ = fs::remove_file(&dest);
    fs::rename(&tmp_dest, &dest)
        .map_err(|e| format!("failed to finalize installer `{}`: {e}", dest.display()))?;

    on_progress(UpdateDownloadProgress {
        stage: "launching".to_string(),
        percent: 100,
        downloaded_bytes: final_total,
        total_bytes: final_total,
        message: "Closing frame-rust to install update…".to_string(),
    });

    Ok(dest)
}

/// PowerShell helper script run detached (`CREATE_NO_WINDOW`) after `frame-rust.exe` tears down
/// its workers, tray, and mutex. Waits for `FRAME_UPDATE_PID` and any remaining `frame-tools`
/// processes to exit so zero files are locked, runs `msiexec.exe /i <msi> /passive /norestart`,
/// and automatically relaunches the upgraded `frame-rust.exe`.
const DETACHED_MSI_UPDATER_PS1: &str = r#"$ErrorActionPreference = 'SilentlyContinue'
$waitPid = 0
[void][int]::TryParse($env:FRAME_UPDATE_PID, [ref]$waitPid)
$msiPath = $env:FRAME_UPDATE_MSI
$currentExe = $env:FRAME_UPDATE_EXE
$defaultExe = $env:FRAME_UPDATE_DEFAULT_EXE
$logPath = $env:FRAME_UPDATE_LOG

function Write-Log([string]$msg) {
  if ($logPath) {
    $ts = (Get-Date).ToString('yyyy-MM-dd HH:mm:ss')
    Add-Content -Path $logPath -Value "[$ts] $msg" -Encoding UTF8
  }
}

Write-Log "Updater started (waitPid=$waitPid, msi=$msiPath)"

# 1. Wait for frame-rust.exe (waitPid) to exit cleanly (up to 15s) so file locks release.
if ($waitPid -gt 0) {
  for ($i = 0; $i -lt 150; $i++) {
    $proc = Get-Process -Id $waitPid -ErrorAction SilentlyContinue
    if (-not $proc) { break }
    Start-Sleep -Milliseconds 100
  }
}

# 2. Ensure any leftover frame-tools.exe worker has exited before msiexec touches bin/.
for ($i = 0; $i -lt 40; $i++) {
  $workers = Get-Process -Name 'frame-tools' -ErrorAction SilentlyContinue
  if (-not $workers) { break }
  if ($i -eq 15) {
    foreach ($w in $workers) { Stop-Process -Id $w.Id -Force -ErrorAction SilentlyContinue }
  }
  Start-Sleep -Milliseconds 100
}
Start-Sleep -Milliseconds 300

# 3. Run unattended passive Windows Installer upgrade (shows native progress bar, zero reboot).
$exitCode = -1
if ($msiPath -and (Test-Path -LiteralPath $msiPath)) {
  try {
    $quotedMsi = '"' + $msiPath.Replace('"', '""') + '"'
    $msiArgs = @('/i', $quotedMsi, '/passive', '/norestart')
    if ($env:FRAME_UPDATE_MSI_LOG) {
      $quotedLog = '"' + $env:FRAME_UPDATE_MSI_LOG.Replace('"', '""') + '"'
      $msiArgs += @('/l*v', $quotedLog)
    }
    Write-Log "Launching msiexec.exe $($msiArgs -join ' ')"
    $p = Start-Process -FilePath 'msiexec.exe' -ArgumentList $msiArgs -Wait -PassThru
    if ($p) { $exitCode = $p.ExitCode }
    Write-Log "msiexec exited with code $exitCode"
    if ($exitCode -eq 0) {
      Remove-Item -LiteralPath $msiPath -Force -ErrorAction SilentlyContinue
    }
  } catch {
    Write-Log "msiexec failed: $_"
  }
} else {
  Write-Log "MSI path missing or not found: $msiPath"
}

# 4. Relaunch the upgraded frame-rust.exe automatically.
$targetExe = $null
if ($defaultExe -and (Test-Path -LiteralPath $defaultExe)) {
  $targetExe = $defaultExe
} elseif ($currentExe -and (Test-Path -LiteralPath $currentExe)) {
  $targetExe = $currentExe
}
if ($targetExe) {
  Write-Log "Relaunching $targetExe"
  Start-Process -FilePath $targetExe -WorkingDirectory (Split-Path -Parent $targetExe)
}
"#;

/// Win32 creation flags for the detached windowless updater helper.
///
/// IMPORTANT: Never combine `CREATE_NO_WINDOW` (0x0800_0000) with `DETACHED_PROCESS` (0x0000_0008):
/// `CreateProcessW` rejects that combination with `ERROR_INVALID_PARAMETER` (87).
#[cfg(windows)]
const UPDATER_CREATION_FLAGS: u32 = 0x0800_0000 | 0x0000_0200; // CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP

fn resolve_powershell_exe() -> PathBuf {
    if let Some(sys_root) = std::env::var_os("SystemRoot") {
        let full = PathBuf::from(sys_root)
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe");
        if full.is_file() {
            return full;
        }
    }
    PathBuf::from("powershell.exe")
}

/// Spawns a detached, windowless updater helper that waits for `wait_pid` (`frame-rust.exe`)
/// and any `frame-tools.exe` workers to exit, runs `msiexec.exe /i <msi> /passive /norestart`,
/// and automatically relaunches the upgraded `frame-rust.exe`.
///
/// Must be called ONLY right before `frame-rust.exe` terminates (after stopping workers,
/// closing UI/tray, and dropping the single-instance mutex).
pub fn launch_detached_msi_upgrade(
    msi_path: &Path,
    wait_pid: u32,
    relaunch_exe: Option<&Path>,
) -> Result<(), String> {
    let dir = msi_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| std::env::temp_dir().join("frame-rust-updates"));
    fs::create_dir_all(&dir)
        .map_err(|e| format!("failed to prepare updater dir `{}`: {e}", dir.display()))?;
    let script_path = dir.join("apply-update.ps1");
    fs::write(&script_path, DETACHED_MSI_UPDATER_PS1)
        .map_err(|e| format!("failed to write updater script: {e}"))?;

    let default_exe = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .map(|base| {
            base.join("Programs")
                .join("frame-rust")
                .join("frame-rust.exe")
        });
    let logs_dir = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .map(|base| base.join("frame-rust").join("logs"));
    if let Some(ref ld) = logs_dir {
        let _ = fs::create_dir_all(ld);
    }
    let log_path = logs_dir.as_ref().map(|d| d.join("update.log"));
    let msi_log_path = logs_dir.as_ref().map(|d| d.join("msi-upgrade.log"));

    let mut cmd = Command::new(resolve_powershell_exe());
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-WindowStyle",
        "Hidden",
        "-File",
    ])
    .arg(&script_path)
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null())
    .env("FRAME_UPDATE_PID", wait_pid.to_string())
    .env("FRAME_UPDATE_MSI", msi_path);
    if let Some(exe) = relaunch_exe {
        cmd.env("FRAME_UPDATE_EXE", exe);
    }
    if let Some(def_exe) = default_exe {
        cmd.env("FRAME_UPDATE_DEFAULT_EXE", def_exe);
    }
    if let Some(lp) = log_path {
        cmd.env("FRAME_UPDATE_LOG", lp);
    }
    if let Some(mlp) = msi_log_path {
        cmd.env("FRAME_UPDATE_MSI_LOG", mlp);
    }
    #[cfg(windows)]
    {
        cmd.creation_flags(UPDATER_CREATION_FLAGS);
    }

    cmd.spawn()
        .map_err(|e| format!("failed to launch detached updater: {e}"))?;
    Ok(())
}

fn parse_trusted_github_https_url(url: &str) -> Result<(String, String), String> {
    let rest = url
        .trim()
        .strip_prefix("https://")
        .ok_or_else(|| "update URL must use HTTPS".to_string())?;
    let (host, raw_path) = rest
        .split_once('/')
        .ok_or_else(|| "invalid update URL".to_string())?;
    let path = format!("/{raw_path}");
    let host_lc = host.to_ascii_lowercase();
    let trusted = if host_lc == "github.com" {
        let repo_prefix = format!(
            "/{}/{}/",
            GITHUB_REPO_OWNER.to_ascii_lowercase(),
            GITHUB_REPO_NAME.to_ascii_lowercase()
        );
        path.to_ascii_lowercase().starts_with(&repo_prefix)
    } else {
        host_lc == "objects.githubusercontent.com"
            || host_lc == "release-assets.githubusercontent.com"
    };
    if !trusted {
        return Err(format!("refusing untrusted update URL `{host}`"));
    }
    Ok((host.to_string(), path))
}

fn normalize_sha256_hex(raw: &str) -> Option<String> {
    let hex = raw.trim().to_ascii_lowercase();
    (hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())).then_some(hex)
}

fn parse_github_sha256_digest(digest: &str) -> Option<String> {
    let rest = digest
        .trim()
        .strip_prefix("sha256:")
        .or_else(|| digest.trim().strip_prefix("SHA256:"))?;
    normalize_sha256_hex(rest)
}

fn parse_sha256sums_entry(text: &str, filename: &str) -> Option<String> {
    for line in text.trim_start_matches('\u{feff}').lines() {
        let mut parts = line.trim_start_matches('\u{feff}').split_whitespace();
        let Some(hash) = parts.next() else {
            continue;
        };
        let Some(name_raw) = parts.next() else {
            continue;
        };
        let name = name_raw.trim_start_matches('*');
        if name.eq_ignore_ascii_case(filename) {
            return normalize_sha256_hex(hash);
        }
    }
    None
}

/// Pure-Rust FIPS 180-4 SHA-256 returning a lowercase 64-character hex digest.
#[must_use]
fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 64];
    for chunk in padded.as_chunks::<64>().0 {
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[4 * i],
                chunk[4 * i + 1],
                chunk[4 * i + 2],
                chunk[4 * i + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, delta) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(delta);
        }
    }

    let mut out = String::with_capacity(64);
    for word in h {
        use std::fmt::Write;
        let _ = write!(&mut out, "{word:08x}");
    }
    out
}

struct OwnedWinHttp(*mut c_void);

impl OwnedWinHttp {
    fn new(ptr: *mut c_void) -> Option<Self> {
        if ptr.is_null() { None } else { Some(Self(ptr)) }
    }
}

impl Drop for OwnedWinHttp {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Valid WinHTTP handle closed once on drop.
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

fn encode_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn winhttp_https_get_bytes(host: &str, path: &str, github_api: bool) -> Result<Vec<u8>, String> {
    winhttp_https_get_bytes_streaming(host, path, github_api, 0, |_, _| {})
}

fn winhttp_https_get_bytes_streaming<F>(
    host: &str,
    path: &str,
    github_api: bool,
    fallback_total: u64,
    mut on_chunk: F,
) -> Result<Vec<u8>, String>
where
    F: FnMut(u64, u64),
{
    let ua = encode_wide(concat!(
        "frame-rust/",
        env!("CARGO_PKG_VERSION"),
        " (Windows NT 10.0; Win64; x64)"
    ));
    // SAFETY: Standard WinHTTP session handle wrapped in RAII `OwnedWinHttp`.
    let session = OwnedWinHttp::new(unsafe {
        WinHttpOpen(
            PCWSTR::from_raw(ua.as_ptr()),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        )
    })
    .ok_or_else(|| "WinHttpOpen failed".to_string())?;

    const MAX_REDIRECTS: usize = 5;
    let mut cur_host = host.to_string();
    let mut cur_path = path.to_string();
    let mut cur_github_api = github_api;

    for hop in 0..=MAX_REDIRECTS {
        let host_w = encode_wide(&cur_host);
        let verb_w = encode_wide("GET");
        let path_w = encode_wide(&cur_path);

        // SAFETY: Valid WinHTTP session handle and NUL-terminated UTF-16 host string.
        let connect = OwnedWinHttp::new(unsafe {
            WinHttpConnect(session.0, PCWSTR::from_raw(host_w.as_ptr()), 443, 0)
        })
        .ok_or_else(|| format!("WinHttpConnect({cur_host}) failed"))?;

        // SAFETY: Valid WinHTTP connection handle; HTTPS flag enabled.
        let request = OwnedWinHttp::new(unsafe {
            WinHttpOpenRequest(
                connect.0,
                PCWSTR::from_raw(verb_w.as_ptr()),
                PCWSTR::from_raw(path_w.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                std::ptr::null(),
                WINHTTP_FLAG_SECURE,
            )
        })
        .ok_or_else(|| "WinHttpOpenRequest failed".to_string())?;

        // Never auto-follow redirects to arbitrary hosts; validate every redirect hop manually.
        let policy_bytes = WINHTTP_OPTION_REDIRECT_POLICY_NEVER.to_le_bytes();
        // SAFETY: `policy_bytes` is a valid 4-byte `u32` matching `WINHTTP_OPTION_REDIRECT_POLICY`.
        unsafe {
            let _ = WinHttpSetOption(
                Some(request.0),
                WINHTTP_OPTION_REDIRECT_POLICY,
                Some(&policy_bytes),
            );
        }

        if cur_github_api {
            let hdr = encode_wide("Accept: application/vnd.github+json\r\n");
            // SAFETY: Valid WinHTTP request handle and UTF-16 header slice.
            unsafe {
                let _ = WinHttpAddRequestHeaders(request.0, &hdr[..hdr.len() - 1], 0);
            }
        }

        // SAFETY: Sends prepared HTTPS GET request and awaits response headers.
        unsafe {
            WinHttpSendRequest(request.0, None, None, 0, 0, 0)
                .map_err(|e| format!("HTTPS request failed: {e}"))?;
            WinHttpReceiveResponse(request.0, std::ptr::null_mut())
                .map_err(|e| format!("HTTPS response failed: {e}"))?;
        }

        let mut status_code: u32 = 0;
        let mut status_size: u32 = std::mem::size_of::<u32>() as u32;
        // SAFETY: `status_code` is a valid 4-byte `u32` buffer matching `WINHTTP_QUERY_FLAG_NUMBER`.
        let status_ok = unsafe {
            WinHttpQueryHeaders(
                request.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                PCWSTR::null(),
                Some((&mut status_code as *mut u32).cast()),
                &mut status_size,
                std::ptr::null_mut(),
            )
        }
        .is_ok();
        if status_ok && matches!(status_code, 301 | 302 | 303 | 307 | 308) {
            if hop == MAX_REDIRECTS {
                return Err("too many HTTPS redirects while downloading update".to_string());
            }
            let location = query_winhttp_header_string(request.0, WINHTTP_QUERY_LOCATION)
                .ok_or_else(|| "redirect response missing Location header".to_string())?;
            let (next_host, next_path) = parse_trusted_github_https_url(&location)?;
            cur_host = next_host;
            cur_path = next_path;
            cur_github_api = false;
            continue;
        }
        if status_ok && !(200..300).contains(&status_code) {
            return Err(format!("GitHub returned HTTP {status_code}"));
        }

        // Query server-reported Content-Length for accurate progress percentages.
        let mut content_len: u32 = 0;
        let mut content_len_size: u32 = std::mem::size_of::<u32>() as u32;
        // SAFETY: `content_len` is a valid 4-byte `u32` buffer matching `WINHTTP_QUERY_FLAG_NUMBER`.
        let total_bytes = if unsafe {
            WinHttpQueryHeaders(
                request.0,
                WINHTTP_QUERY_CONTENT_LENGTH | WINHTTP_QUERY_FLAG_NUMBER,
                PCWSTR::null(),
                Some((&mut content_len as *mut u32).cast()),
                &mut content_len_size,
                std::ptr::null_mut(),
            )
        }
        .is_ok()
            && content_len > 0
        {
            u64::from(content_len)
        } else {
            fallback_total
        };

        const MAX_BYTES: usize = 128 * 1024 * 1024;
        let mut out = if total_bytes > 0 && total_bytes <= MAX_BYTES as u64 {
            Vec::with_capacity(total_bytes as usize)
        } else {
            Vec::new()
        };
        const CHUNK_CAP: usize = 32 * 1024;
        let mut chunk = vec![0u8; CHUNK_CAP];
        loop {
            let mut avail: u32 = 0;
            // SAFETY: Valid request handle and writable `avail`.
            unsafe {
                WinHttpQueryDataAvailable(request.0, &mut avail)
                    .map_err(|e| format!("WinHttpQueryDataAvailable failed: {e}"))?;
            }
            if avail == 0 {
                break;
            }
            let to_read = (avail as usize).min(CHUNK_CAP);
            if out.len().saturating_add(to_read) > MAX_BYTES {
                return Err("downloaded update exceeded 128 MiB safety limit".to_string());
            }
            let mut read: u32 = 0;
            // SAFETY: Valid buffer slice for `to_read` bytes.
            unsafe {
                WinHttpReadData(
                    request.0,
                    chunk.as_mut_ptr().cast(),
                    to_read as u32,
                    &mut read,
                )
                .map_err(|e| format!("WinHttpReadData failed: {e}"))?;
            }
            if read == 0 {
                break;
            }
            out.extend_from_slice(&chunk[..read as usize]);
            on_chunk(out.len() as u64, total_bytes);
        }
        return Ok(out);
    }
    Err("HTTPS download failed after redirects".to_string())
}

fn query_winhttp_header_string(request: *mut c_void, query_flag: u32) -> Option<String> {
    let mut byte_len: u32 = 0;
    // SAFETY: Probing required buffer length by passing `None` buffer.
    let _ = unsafe {
        WinHttpQueryHeaders(
            request,
            query_flag,
            PCWSTR::null(),
            None,
            &mut byte_len,
            std::ptr::null_mut(),
        )
    };
    if byte_len == 0 || byte_len > 16 * 1024 {
        return None;
    }
    let mut wide = vec![0u16; (byte_len as usize).div_ceil(2)];
    // SAFETY: `wide` holds at least `byte_len` writable bytes for UTF-16 header text.
    unsafe {
        WinHttpQueryHeaders(
            request,
            query_flag,
            PCWSTR::null(),
            Some(wide.as_mut_ptr().cast()),
            &mut byte_len,
            std::ptr::null_mut(),
        )
        .ok()?;
    }
    let u16_len = (byte_len as usize / 2).min(wide.len());
    let raw = String::from_utf16_lossy(&wide[..u16_len]);
    let trimmed = raw.trim_end_matches('\0').trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_ordering_handles_prerelease_and_major_bumps() {
        let beta = parse_semver("v0.2.1-beta").unwrap();
        let stable_same = parse_semver("0.2.1").unwrap();
        let v1 = parse_semver("v1.0.0").unwrap();
        let v1_1 = parse_semver("1.1.0").unwrap();

        assert!(stable_same > beta);
        assert!(v1 > stable_same);
        assert!(v1_1 > v1);
    }

    #[test]
    fn parses_github_release_payload_and_selects_msi_asset() {
        let sample = r###"{
            "tag_name": "v1.1.0",
            "html_url": "https://github.com/aliumutidiz/frame-rust/releases/tag/v1.1.0",
            "body": "## Highlights\n- Faster startup\n- New shaders",
            "prerelease": false,
            "draft": false,
            "assets": [
                {
                    "name": "frame-rust-v1.1.0-win64-portable.zip",
                    "browser_download_url": "https://github.com/aliumutidiz/frame-rust/releases/download/v1.1.0/frame-rust-v1.1.0-win64-portable.zip"
                },
                {
                    "name": "frame-rust-v1.1.0-win64-setup.msi",
                    "browser_download_url": "https://github.com/aliumutidiz/frame-rust/releases/download/v1.1.0/frame-rust-v1.1.0-win64-setup.msi",
                    "size": 6098944
                }
            ]
        }"###;
        let res = parse_github_release_json(sample, "1.0.0");
        assert!(res.update_available);
        assert_eq!(res.latest_version.as_deref(), Some("v1.1.0"));
        assert_eq!(
            res.msi_name.as_deref(),
            Some("frame-rust-v1.1.0-win64-setup.msi")
        );
        assert_eq!(res.msi_size_bytes, Some(6_098_944));
        assert!(res.msi_url.as_deref().unwrap().ends_with(".msi"));

        let up_to_date = parse_github_release_json(sample, "1.1.0");
        assert!(!up_to_date.update_available);
    }

    #[test]
    fn rejects_untrusted_update_hosts() {
        assert!(
            parse_trusted_github_https_url("https://github.com/aliumutidiz/frame-rust/a.msi")
                .is_ok()
        );
        assert!(
            parse_trusted_github_https_url(
                "https://release-assets.githubusercontent.com/github-production-release-asset/foo"
            )
            .is_ok()
        );
        assert!(
            parse_trusted_github_https_url("https://github.com/other-user/other-repo/a.msi")
                .is_err()
        );
        assert!(parse_trusted_github_https_url("https://evil.example.com/a.msi").is_err());
        assert!(parse_trusted_github_https_url("http://github.com/a.msi").is_err());
    }

    #[test]
    fn sha256_matches_nist_vectors_and_parses_checksum_manifests() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let sums = "748d9bcafa482e4f46d5658ac283d6988638a8173b806f2e6b401a5745cdca19  frame-rust-v2.3.3-win64-setup.msi\n";
        assert_eq!(
            parse_sha256sums_entry(sums, "frame-rust-v2.3.3-win64-setup.msi").as_deref(),
            Some("748d9bcafa482e4f46d5658ac283d6988638a8173b806f2e6b401a5745cdca19")
        );
        assert_eq!(
            parse_github_sha256_digest(
                "sha256:748d9bcafa482e4f46d5658ac283d6988638a8173b806f2e6b401a5745cdca19"
            )
            .as_deref(),
            Some("748d9bcafa482e4f46d5658ac283d6988638a8173b806f2e6b401a5745cdca19")
        );
    }

    #[test]
    fn detects_portable_zip_install_outside_msi_directory() {
        let local = std::ffi::OsStr::new(r"C:\Users\Alice\AppData\Local");
        let pf = std::ffi::OsStr::new(r"C:\Program Files");
        // WiX v5 per-user MSI install directory (`%LOCALAPPDATA%\Programs\frame-rust\`)
        assert!(!is_portable_exe_path(
            Path::new(r"C:\Users\Alice\AppData\Local\Programs\frame-rust\frame-rust.exe"),
            Some(local),
            Some(pf),
        ));
        // Legacy per-user and per-machine directories
        assert!(!is_portable_exe_path(
            Path::new(r"C:\Users\Alice\AppData\Local\frame-rust\frame-rust.exe"),
            Some(local),
            Some(pf),
        ));
        assert!(!is_portable_exe_path(
            Path::new(r"C:\Program Files\frame-rust\frame-rust.exe"),
            Some(local),
            Some(pf),
        ));
        // Portable ZIP extraction outside managed install paths
        assert!(is_portable_exe_path(
            Path::new(r"D:\Downloads\frame-rust-portable\frame-rust.exe"),
            Some(local),
            Some(pf),
        ));
    }

    #[test]
    fn sha256sums_parser_handles_utf8_bom() {
        let sums = "\u{feff}3578cf33ae068b255fb0f2cf144d11b53ab5a0e05f441423cadb13bf64403ddd  frame-rust-v2.5.1-win64-setup.msi\r\n";
        assert_eq!(
            parse_sha256sums_entry(sums, "frame-rust-v2.5.1-win64-setup.msi").as_deref(),
            Some("3578cf33ae068b255fb0f2cf144d11b53ab5a0e05f441423cadb13bf64403ddd")
        );
    }

    #[test]
    #[ignore = "live network test hitting GitHub Releases"]
    fn live_updater_downloads_and_verifies_latest_release_msi() {
        let info = check_for_updates();
        assert!(
            info.error.is_none(),
            "check_for_updates failed: {:?}",
            info.error
        );
        let msi_url = info
            .msi_url
            .as_deref()
            .expect("latest release must have .msi asset");
        let mut stages: Vec<String> = Vec::new();
        let path = download_msi_with_progress(
            msi_url,
            info.msi_name.as_deref(),
            info.msi_size_bytes,
            info.msi_sha256.as_deref(),
            info.sha256sums_url.as_deref(),
            |p| {
                if stages.last().map(String::as_str) != Some(p.stage.as_str()) {
                    stages.push(p.stage);
                }
            },
        )
        .expect("live MSI download & SHA-256 verification must succeed");
        assert!(path.is_file(), "downloaded MSI must exist on disk");
        assert!(stages.iter().any(|s| s == "downloading"));
        assert!(stages.iter().any(|s| s == "verifying"));
        assert!(stages.iter().any(|s| s == "launching"));
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn detached_updater_script_waits_for_pid_runs_passive_msi_and_relaunches() {
        assert!(DETACHED_MSI_UPDATER_PS1.contains("FRAME_UPDATE_PID"));
        assert!(DETACHED_MSI_UPDATER_PS1.contains("frame-tools"));
        assert!(DETACHED_MSI_UPDATER_PS1.contains("'/passive'"));
        assert!(DETACHED_MSI_UPDATER_PS1.contains("'/norestart'"));
        assert!(DETACHED_MSI_UPDATER_PS1.contains("Start-Process -FilePath $targetExe"));
    }

    #[cfg(windows)]
    #[test]
    fn spawns_windowless_powershell_with_exact_updater_creation_flags() {
        let dir = std::env::temp_dir().join(format!("frame-rust-upd-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let script = dir.join("probe.ps1");
        let marker = dir.join("ok.txt");
        fs::write(
            &script,
            "Set-Content -Path $env:FRAME_TEST_MARKER -Value 'ok' -NoNewline",
        )
        .unwrap();

        let mut cmd = Command::new(resolve_powershell_exe());
        cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-WindowStyle",
            "Hidden",
            "-File",
        ])
        .arg(&script)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .env("FRAME_TEST_MARKER", &marker)
        .creation_flags(UPDATER_CREATION_FLAGS);

        let mut child = cmd
            .spawn()
            .expect("CreateProcessW must accept UPDATER_CREATION_FLAGS");
        let status = child.wait().expect("probe powershell exited");
        assert!(status.success(), "probe powershell status: {status}");
        assert_eq!(fs::read_to_string(&marker).unwrap_or_default(), "ok");
        let _ = fs::remove_dir_all(&dir);
    }
}
