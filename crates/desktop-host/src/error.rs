//! Error types for `frame-desktop-host`.

use std::fmt;

/// Errors returned by desktop host Win32 and embedding operations.
#[derive(Debug)]
pub enum DesktopHostError {
    /// A Win32 API call failed with an HRESULT / last-error wrapper.
    #[cfg(windows)]
    Win32 {
        /// Human-readable operation name.
        operation: &'static str,
        /// Underlying Windows error.
        source: windows::core::Error,
    },
    /// Explorer's `Progman` window could not be located.
    ProgmanNotFound,
    /// Neither Windows 11 24H2 Raised Desktop nor classic `WorkerW` could be located.
    DesktopTargetNotFound,
    /// No active display monitors were enumerated.
    NoMonitorsFound,
    /// A window handle was invalid or null when a non-null handle was required.
    InvalidWindowHandle(&'static str),
    /// Launching or embedding an external application wallpaper failed.
    AppEmbed(String),
    /// The named feature has no implementation on this operating system yet.
    Unsupported(&'static str),
    /// The GNOME Shell extension that places wallpaper windows is not installed or not enabled.
    GnomeExtensionMissing,
    /// A Wayland connection, protocol or dispatch step failed.
    Wayland(String),
    /// An X11 connection or request failed.
    X11(String),
    /// The system tray icon could not be registered.
    Tray(String),
}

impl fmt::Display for DesktopHostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            #[cfg(windows)]
            Self::Win32 { operation, source } => {
                write!(f, "Win32 call `{operation}` failed: {source}")
            }
            Self::ProgmanNotFound => write!(f, "Explorer `Progman` window not found"),
            Self::DesktopTargetNotFound => {
                write!(
                    f,
                    "Failed to locate desktop embedding target (Progman/WorkerW)"
                )
            }
            Self::NoMonitorsFound => write!(f, "No active display monitors found"),
            Self::InvalidWindowHandle(ctx) => write!(f, "Invalid window handle: {ctx}"),
            Self::AppEmbed(msg) => write!(f, "Application wallpaper error: {msg}"),
            Self::Unsupported(feature) => write!(f, "{feature} is not supported on Linux yet"),
            Self::GnomeExtensionMissing => write!(
                f,
                "frame-rust GNOME Shell extension is not installed or not enabled. Run `gnome-extensions enable frame-rust@zamiul-rashid.github.io`, then log out and back in"
            ),
            Self::Wayland(reason) => write!(f, "Wayland error: {reason}"),
            Self::X11(reason) => write!(f, "X11 error: {reason}"),
            Self::Tray(reason) => write!(f, "tray icon error: {reason}"),
        }
    }
}

impl std::error::Error for DesktopHostError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            #[cfg(windows)]
            Self::Win32 { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Convenience result alias for `frame-desktop-host`.
pub type Result<T> = std::result::Result<T, DesktopHostError>;

#[cfg(windows)]
pub(crate) fn win32_err(operation: &'static str, source: windows::core::Error) -> DesktopHostError {
    DesktopHostError::Win32 { operation, source }
}

#[cfg(windows)]
pub(crate) fn last_win32_err(operation: &'static str) -> DesktopHostError {
    DesktopHostError::Win32 {
        operation,
        source: windows::core::Error::from_thread(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsupported_displays_linux_message() {
        assert_eq!(
            DesktopHostError::Unsupported("desktop host").to_string(),
            "desktop host is not supported on Linux yet"
        );
    }

    #[test]
    fn gnome_extension_missing_says_how_to_enable_it() {
        assert_eq!(
            DesktopHostError::GnomeExtensionMissing.to_string(),
            "frame-rust GNOME Shell extension is not installed or not enabled. Run `gnome-extensions enable frame-rust@zamiul-rashid.github.io`, then log out and back in"
        );
    }

    #[test]
    fn wayland_error_displays_the_reason() {
        assert_eq!(
            DesktopHostError::Wayland("no compositor".to_owned()).to_string(),
            "Wayland error: no compositor"
        );
    }
}
