//! Linux video backend: libmpv render API drawing through EGL into the wallpaper window.
//!
//! Wayland has no `wid` embedding and X11 would bring mpv's own input handling with it, so mpv runs with `vo=libmpv` and a render context
//! ([`render`]) that draws into an EGL window surface ([`egl`]) created on the wallpaper's
//! `wl_surface` or X11 window. This module applies the mpv option set and starts the render thread.

mod egl;
pub(crate) mod frames;
mod render;

use std::sync::Arc;

use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};

use egl::NativeTarget;
pub(crate) use render::RenderThread;

use crate::error::{Result, VideoError};
use crate::mpv_ffi::{MpvHandle, MpvLibrary};
use crate::player::{MpvRenderBackend, STREAM_OPTIONS, VideoPlayerConfig};

/// Pre-init mpv options shared with the Windows player (minimal RAM, CPU and startup latency).
/// Each is non-fatal if an older libmpv rejects it.
const TUNING_OPTIONS: [(&str, &str); 23] = [
    ("config", "no"),
    ("load-scripts", "no"),
    ("ytdl", "no"),
    ("osc", "no"),
    ("osd-level", "0"),
    ("input-default-bindings", "no"),
    ("input-vo-keyboard", "no"),
    ("input-cursor", "no"),
    ("cursor-autohide", "no"),
    ("keep-open", "yes"),
    ("image-display-duration", "inf"),
    ("idle", "yes"),
    ("interpolation", "no"),
    ("cache", "no"),
    ("demuxer-max-bytes", "8MiB"),
    ("demuxer-max-back-bytes", "2MiB"),
    ("hr-seek", "no"),
    ("sub", "no"),
    ("audio-display", "no"),
    ("deband", "no"),
    ("scale", "bilinear"),
    ("cscale", "bilinear"),
    ("dscale", "bilinear"),
];

/// Backend options for the render API: `vo=libmpv` and `dither-depth=no`. The hardware decoder is
/// chosen by [`hwdec_for`].
const BACKEND_OPTIONS: [(&str, &str); 2] = [("vo", "libmpv"), ("dither-depth", "no")];

/// Returns the `hwdec` option: VA-API/NVDEC decoding with EGL interop where the driver allows
/// (`auto-safe`, with a software fallback), or `no` for the `software` backend. The other
/// Windows-only `MpvRenderBackend` variants (D3D11 modes) are ignored on Linux.
const fn hwdec_for(backend: MpvRenderBackend) -> &'static str {
    match backend {
        MpvRenderBackend::SoftwareFallback => "no",
        _ => "auto-safe",
    }
}

/// First libmpv client API major version whose `mpv_opengl_init_params` has exactly two fields.
///
/// mpv 0.34.x (client API 1.109) still declared a third, deprecated `extra_exts` field that libmpv
/// reads; mpv 0.35.0 (client API 2.0) removed it, which is the layout declared in `mpv_ffi`. The
/// loader already rejects other majors, so this guard documents and enforces the requirement of
/// the render path itself.
const MIN_RENDER_API_MAJOR: u64 = 2;

/// Returns `true` when a libmpv with this client API version can take our render parameters.
fn render_api_version_supported(major: u64, _minor: u64) -> bool {
    major >= MIN_RENDER_API_MAJOR
}

/// Extracts the native window from raw window handles.
fn native_target<W>(window: &W) -> Result<NativeTarget>
where
    W: HasWindowHandle + HasDisplayHandle + ?Sized,
{
    let display = window
        .display_handle()
        .map_err(|e| VideoError::Render(format!("no display handle: {e}")))?
        .as_raw();
    let window = window
        .window_handle()
        .map_err(|e| VideoError::Render(format!("no window handle: {e}")))?
        .as_raw();
    match (display, window) {
        (RawDisplayHandle::Wayland(display), RawWindowHandle::Wayland(surface)) => {
            Ok(NativeTarget::Wayland {
                display: display.display,
                surface: surface.surface,
            })
        }
        (RawDisplayHandle::Xcb(display), RawWindowHandle::Xcb(window)) => Ok(NativeTarget::Xcb {
            connection: display
                .connection
                .ok_or(VideoError::Unsupported("X11 window without a connection"))?,
            screen: display.screen,
            window: window.window.get(),
            visual: window.visual_id.map(std::num::NonZeroU32::get),
        }),
        _ => Err(VideoError::Unsupported("window handle of this kind")),
    }
}

/// Creates and initializes an mpv core in render-API mode and starts its render thread.
///
/// # Safety
///
/// The window behind `window` and its display connection must outlive the returned
/// thread handle, which is also true of the mpv handle: both must be dropped before the window.
pub(crate) unsafe fn attach<W>(
    lib: &Arc<MpvLibrary>,
    window: &W,
    width: u32,
    height: u32,
    config: &VideoPlayerConfig,
) -> Result<(MpvHandle, RenderThread)>
where
    W: HasWindowHandle + HasDisplayHandle + ?Sized,
{
    let (api_major, api_minor) = lib.api_version();
    if !render_api_version_supported(api_major, api_minor) {
        return Err(VideoError::Unsupported("libmpv older than client API 2.0"));
    }
    if lib.render_api().is_none() {
        return Err(VideoError::Unsupported("libmpv render API"));
    }
    let target = native_target(window)?;
    let handle = lib.create_handle()?;

    for (opt, val) in TUNING_OPTIONS {
        if let Err(err) = handle.set_option_string(opt, val) {
            tracing::debug!(option = opt, value = val, error = %err, "optional mpv tuning skipped");
        }
    }
    if config.stream_mode {
        for (opt, val) in STREAM_OPTIONS {
            if let Err(err) = handle.set_option_string(opt, val) {
                tracing::debug!(option = opt, error = %err, "optional stream mpv option skipped");
            }
        }
        if !config.stream_include_audio {
            let _ = handle.set_option_string("aid", "no");
        }
    }
    for (opt, val) in BACKEND_OPTIONS {
        handle.set_option_string(opt, val)?;
    }
    for &(opt, val) in config.scaling_quality.mpv_scaling_options() {
        if let Err(err) = handle.set_option_string(opt, val) {
            tracing::debug!(option = opt, value = val, error = %err, "optional mpv scaling option skipped");
        }
    }
    handle.set_option_string("hwdec", hwdec_for(config.backend))?;
    if let Some(vf) = crate::player::mpv_flip_vf(config.flip_x, config.flip_y) {
        let _ = handle.set_option_string("hwdec", "auto-copy");
        let _ = handle.set_option_string("vf", vf);
    }
    handle.set_option_string("loop-file", if config.loop_file { "inf" } else { "no" })?;
    handle.set_option_string("mute", if config.muted { "yes" } else { "no" })?;
    let scale = config.scale_mode.mpv_properties();
    handle.set_option_string("keepaspect", scale.keepaspect)?;
    handle.set_option_string("panscan", scale.panscan)?;
    handle.set_option_string("video-unscaled", scale.video_unscaled)?;
    handle.initialize()?;

    let _ = handle.set_property_f64("volume", config.volume.clamp(0.0, 100.0));
    let speed = config.speed.clamp(0.1, 4.0);
    if (speed - 1.0).abs() > f64::EPSILON {
        let _ = handle.set_property_f64("speed", speed);
    }
    crate::player::apply_color_properties(&handle, config);

    // SAFETY: `handle` is initialized. The render thread is joined when the `RenderThread` value
    // is dropped, including on `start`'s error paths (`Drop`), and `handle` is dropped after it:
    // here on error (locals drop in reverse order of declaration) and in `VideoPlayer` through its
    // field order (`render` before `handle`). The native handles come from the caller's window,
    // which must outlive both (see this function's contract).
    let render = unsafe { RenderThread::start(lib, handle.as_raw(), target, width, height) }?;
    Ok((handle, render))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_api_needs_client_api_two() {
        assert!(!render_api_version_supported(1, 109));
        assert!(render_api_version_supported(2, 0));
        assert!(render_api_version_supported(2, 7));
    }

    #[test]
    fn backend_options_select_the_render_api_vo_and_safe_hwdec() {
        assert!(BACKEND_OPTIONS.contains(&("vo", "libmpv")));
        assert_eq!(hwdec_for(MpvRenderBackend::default()), "auto-safe");
        assert_eq!(hwdec_for(MpvRenderBackend::GpuD3d11), "auto-safe");
    }

    #[test]
    fn software_backend_disables_hardware_decoding() {
        assert_eq!(hwdec_for(MpvRenderBackend::SoftwareFallback), "no");
    }
}
