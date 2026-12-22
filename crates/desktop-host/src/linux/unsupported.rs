//! Linux placeholders for Windows-only desktop diagnostics and application embedding.
//!
//! Each type is uninhabited (a private `std::convert::Infallible` field); its constructor
//! returns [`DesktopHostError::Unsupported`], so no value ever exists and the methods are
//! `match self.never {}`.

use std::convert::Infallible;

use super::{DesktopEmbedTarget, WallpaperWindow};
use crate::{AppWallpaperConfig, DesktopHostError, PixelRect, Result};

/// Synthetic Windows 24H2 test harness. Uninhabited on Linux.
#[derive(Debug)]
pub struct Synthetic24h2Host {
    never: Infallible,
}

impl Drop for Synthetic24h2Host {
    /// Never runs: the type is uninhabited. The impl keeps `drop(..)` meaningful to callers,
    /// as on Windows where these types own OS resources.
    fn drop(&mut self) {
        match self.never {}
    }
}

impl Synthetic24h2Host {
    /// Always returns `Err(Unsupported("synthetic desktop host"))`.
    pub fn create(bounds: PixelRect) -> Result<Self> {
        let _ = bounds;
        Err(DesktopHostError::Unsupported("synthetic desktop host"))
    }

    /// Returns the embed target of the synthetic hierarchy.
    #[must_use]
    pub fn as_embed_target(&self) -> DesktopEmbedTarget {
        match self.never {}
    }

    /// Returns the synthetic overlay handle as `isize`.
    #[must_use]
    pub fn overlay_hwnd_isize(&self) -> isize {
        match self.never {}
    }

    /// Returns the synthetic parent handle as `isize`.
    #[must_use]
    pub fn parent_hwnd_isize(&self) -> isize {
        match self.never {}
    }
}

/// Embedded application wallpaper process. Uninhabited on Linux.
pub struct EmbeddedAppWallpaper {
    never: Infallible,
}

impl Drop for EmbeddedAppWallpaper {
    /// Never runs: the type is uninhabited. The impl keeps `drop(..)` meaningful to callers,
    /// as on Windows where these types own OS resources.
    fn drop(&mut self) {
        match self.never {}
    }
}

impl EmbeddedAppWallpaper {
    /// Always returns `Err(Unsupported("application wallpaper"))`.
    pub fn launch_into(host_window: &WallpaperWindow, cfg: &AppWallpaperConfig) -> Result<Self> {
        let _ = (host_window, cfg);
        Err(DesktopHostError::Unsupported("application wallpaper"))
    }

    /// Returns the child process ID.
    #[must_use]
    pub fn pid(&self) -> u32 {
        match self.never {}
    }

    /// Returns the embedded child window handle as `isize`.
    #[must_use]
    pub fn child_hwnd_isize(&self) -> isize {
        match self.never {}
    }

    /// Returns `true` if the child process and its window are still alive.
    pub fn is_alive(&mut self) -> bool {
        match self.never {}
    }

    /// Resizes the embedded application window to `(width, height)`.
    pub fn resize(&mut self, width: u32, height: u32) {
        let _ = (width, height);
        match self.never {}
    }

    /// Pauses or resumes the embedded application.
    pub fn set_paused(&mut self, paused: bool) {
        let _ = paused;
        match self.never {}
    }
}
