//! Web wallpaper host (`wry`: WebView2 on Windows, WebKitGTK on Linux) and Wallpaper Engine Web API compatibility layer.

pub mod error;
pub mod host;
#[cfg(windows)]
pub mod media_host;
#[cfg_attr(windows, path = "native/windows.rs")]
#[cfg_attr(target_os = "linux", path = "native/linux.rs")]
mod native;
pub mod protocol;
pub mod shim;

pub use error::{Result, WebError};
pub use host::{
    WaylandPlacement, WebIpcMessage, WebWallpaperConfig, WebWallpaperView,
    resolve_web_wallpaper_input,
};
#[cfg(windows)]
pub use media_host::{
    MEDIA_PROTOCOL_SCHEME, MediaWallpaperConfig, MediaWallpaperView, is_image_media_path,
};
#[cfg(target_os = "linux")]
pub use native::run_events_for;
pub use protocol::{WALLPAPER_PROTOCOL_SCHEME, build_entry_url, user_file_value};
pub use shim::{MediaPlaybackState, MediaPropertiesEvent, MediaThumbnailEvent, MediaTimelineEvent};

/// Returns the crate identifier for smoke testing the workspace layout.
#[must_use]
pub const fn crate_name() -> &'static str {
    "frame-web"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholder_smoke_test() {
        assert_eq!(crate_name(), "frame-web");
    }
}
