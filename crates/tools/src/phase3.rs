//! Phase 3 CLI subcommands: `run-web` (multi-monitor WebView2 wallpaper host)
//! and `test-web-shim` (live WebView2 + WE JS API verification on synthetic 24H2 host).

use std::collections::{BTreeMap, HashMap};
#[cfg(windows)]
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use frame_audio::{
    MediaMetadataSnapshot, MediaPlaybackState as AudioMediaPlaybackState, OtherAudioMonitor,
    WasapiLoopbackCapture,
};
use frame_desktop_host::{
    DesktopHost, DesktopHostConfig, FullscreenPauseScope, PausePolicy, SurfaceCompositionHint,
    enable_per_monitor_dpi_awareness,
};
use frame_scene::WallpaperType;
#[cfg(windows)]
use frame_web::WebIpcMessage;
use frame_web::{
    MediaPlaybackState, MediaPropertiesEvent, MediaThumbnailEvent, MediaTimelineEvent,
    WebWallpaperConfig, WebWallpaperView, resolve_web_wallpaper_input,
};

use crate::{has_flag, install_ctrlc_flag, parse_opt_u64_flag, parse_str_flag, parse_u64_flag};

/// `frame-tools run-web <web-dir-or-html> [options]`
pub fn cmd_run_web(args: &[String]) -> Result<(), String> {
    let input = args
        .first()
        .filter(|a| !a.starts_with("--"))
        .ok_or_else(|| "missing <web-dir-or-html> argument for `run-web`".to_string())?;
    let flag_args = &args[1..];

    let (root_dir, entry_file, mut project) =
        resolve_web_wallpaper_input(Path::new(input)).map_err(|e| e.to_string())?;
    if let Some(ref proj) = project
        && !proj.raw_type.is_empty()
        && proj.wallpaper_type() != WallpaperType::Web
    {
        return Err(format!(
            "`{input}` has project type `{}` (expected `web`)",
            proj.raw_type
        ));
    }

    let target_fps = parse_u64_flag(flag_args, "--fps", 60).clamp(1, 240) as u32;
    let max_seconds = parse_opt_u64_flag(flag_args, "--seconds");
    let synthetic = has_flag(flag_args, "--synthetic");
    let devtools = has_flag(flag_args, "--devtools");

    let _ = enable_per_monitor_dpi_awareness();
    let composition_hint = match parse_str_flag(flag_args, "--child-style").unwrap_or("dcomp") {
        "dcomp" => SurfaceCompositionHint::DirectCompositionChild,
        "layered" => SurfaceCompositionHint::LayeredChild,
        other => {
            return Err(format!(
                "invalid --child-style `{other}` (use dcomp|layered)"
            ));
        }
    };
    let fullscreen_scope = match parse_str_flag(flag_args, "--pause-mode").unwrap_or("per-monitor")
    {
        "per-monitor" => FullscreenPauseScope::PerMonitor,
        "all" => FullscreenPauseScope::AllMonitors,
        other => {
            return Err(format!(
                "invalid --pause-mode `{other}` (use per-monitor|all)"
            ));
        }
    };
    let saved_settings =
        frame_scene::AppSettings::load_or_default(&frame_scene::AppSettings::default_path())
            .unwrap_or_default();
    let pause_policy = if has_flag(flag_args, "--no-pause") || synthetic {
        PausePolicy::disabled()
    } else {
        crate::build_pause_policy(&saved_settings, fullscreen_scope)
    };
    let watch_other_audio = !synthetic && saved_settings.mute_on_other_audio;

    // Apply any Workshop preset overrides and saved per-wallpaper user property overrides.
    let preset_dir = parse_str_flag(flag_args, "--preset-dir").map(std::path::PathBuf::from);
    let mut user_files: BTreeMap<String, PathBuf> = BTreeMap::new();
    if let Some(ref mut proj) = project {
        if let Some(ref pdir) = preset_dir
            && let Ok(pproj) = frame_scene::WallpaperProject::load_from_dir(pdir)
        {
            for (k, v) in pproj.preset_overrides() {
                if let Some(prop) = proj.general.properties.get_mut(&k) {
                    prop.value = v;
                }
            }
        }
        let mut overrides = saved_settings.property_overrides_for_path(&root_dir);
        if let Some(ref pdir) = preset_dir {
            overrides.extend(saved_settings.property_overrides_for_path(pdir));
        }
        for (k, v) in overrides {
            let Some(prop) = proj.general.properties.get_mut(&k) else {
                continue;
            };
            let is_path = matches!(
                prop.property_type.trim().to_ascii_lowercase().as_str(),
                "file" | "directory"
            );
            let path = v.as_str().map(Path::new).filter(|path| path.is_absolute());
            prop.value = match path.filter(|_| is_path) {
                Some(path) => {
                    let value = frame_web::user_file_value(path);
                    user_files.insert(k, path.to_path_buf());
                    value.into()
                }
                None => v,
            };
        }
    }

    let stop = install_ctrlc_flag()?;
    // Never enable 1000 Hz `WM_INPUT` on the WebView2 STA thread; sample cursor on the paced
    // tick below so WebView2 COM messages never trigger an unbounded `evaluate_script` storm.
    let ready_event = parse_str_flag(flag_args, "--ready-event").map(str::to_string);
    let span_all = has_flag(flag_args, "--span");
    let mut host = DesktopHost::new(DesktopHostConfig {
        composition_hint,
        pause_policy,
        enable_raw_mouse_input: cfg!(target_os = "linux"),
        synthetic_host: synthetic,
        target_monitor: parse_str_flag(flag_args, "--monitor").map(str::to_string),
        start_hidden: ready_event.is_some(),
        span_all_monitors: span_all,
    })
    .map_err(|e| e.to_string())?;

    let muted = has_flag(flag_args, "--mute") || synthetic;
    let render_scale_percent = saved_settings.render_scale_percent;
    let high_perf_gpu = saved_settings.high_perf_gpu;
    let display_ov =
        saved_settings.display_override_for_path(preset_dir.as_deref().unwrap_or(&root_dir));
    let css_filter = display_ov.to_css_filter();
    let css_transform = display_ov.to_css_transform();
    let mut views: HashMap<String, WebWallpaperView> = HashMap::new();
    for win in host.windows() {
        let cfg = WebWallpaperConfig {
            root_dir: root_dir.clone(),
            entry_file: entry_file.clone(),
            width: win.monitor().bounds.width(),
            height: win.monitor().bounds.height(),
            target_fps,
            language: "en-us".to_string(),
            project: project.clone(),
            user_files: user_files.clone(),
            devtools,
            muted,
            render_scale_percent,
            high_perf_gpu,
            dpi_scale: win.monitor().dpi_x.max(48) as f32 / 96.0,
            css_filter: css_filter.clone(),
            wayland: wayland_placement(&host, win.monitor()),
            css_transform: css_transform.clone(),
        };
        let view = WebWallpaperView::build_for_window(win, cfg).map_err(|e| e.to_string())?;
        views.insert(win.monitor().device_name.clone(), view);
    }

    println!(
        "frame-rust Phase 3 web wallpaper running ({} monitor(s), root=`{}`, entry=`{}`, title={:?}, mode={:?}). Press Ctrl-C to stop.",
        views.len(),
        root_dir.display(),
        entry_file,
        project
            .as_ref()
            .map(|p| p.title.as_str())
            .unwrap_or("<direct html>"),
        host.embed_target().mode,
    );

    if let Some(ev) = ready_event.as_deref() {
        // Wait for WebView2 to finish DOM load + first compositor paint before revealing the
        // hidden HWND and signaling readiness so switching/flipping Web wallpapers never flashes
        // an unpainted white WebView2 surface.
        let wait_start = Instant::now();
        let mut dom_ready_at: Option<Instant> = None;
        while !stop.load(Ordering::Acquire) && wait_start.elapsed() < Duration::from_millis(2500) {
            let _ = host.poll_events(false);
            if dom_ready_at.is_none()
                && !views.is_empty()
                && views.values().all(WebWallpaperView::is_dom_ready)
            {
                dom_ready_at = Some(Instant::now());
            }
            if let Some(ready_at) = dom_ready_at
                && ready_at.elapsed() >= Duration::from_millis(120)
            {
                break;
            }
            host.wait_for_events(15);
        }
        host.reveal_windows();
        frame_desktop_host::signal_named_event(ev);
    }
    frame_desktop_host::lower_process_priority_below_normal();

    run_web_event_loop(
        &mut host,
        &mut views,
        &root_dir,
        &entry_file,
        project.as_ref(),
        &user_files,
        target_fps,
        devtools,
        muted,
        render_scale_percent,
        high_perf_gpu,
        watch_other_audio && !muted,
        max_seconds,
        &stop,
    )?;

    // Strict drop order: drop WebView2 controllers BEFORE destroying parent HWNDs!
    drop(views);
    drop(host);
    println!("Stopped web wallpaper cleanly. Desktop surface restored.");
    Ok(())
}

/// Windows needs no separate window for the page.
#[cfg(windows)]
const fn wayland_placement(
    _host: &DesktopHost,
    _monitor: &frame_desktop_host::MonitorInfo,
) -> Option<frame_web::WaylandPlacement> {
    None
}

/// Where the page's own window goes on Wayland; `None` on X11.
#[cfg(target_os = "linux")]
fn wayland_placement(
    host: &DesktopHost,
    monitor: &frame_desktop_host::MonitorInfo,
) -> Option<frame_web::WaylandPlacement> {
    use frame_desktop_host::EmbeddingMode;
    let layer_shell = match host.embed_target().mode {
        EmbeddingMode::X11Desktop => return None,
        EmbeddingMode::WlrLayerShell => true,
        EmbeddingMode::GnomeShellExtension => false,
    };
    let logical =
        |pixels: i32| (f64::from(pixels) * 96.0 / f64::from(monitor.dpi_x.max(1))).round() as i32;
    let bounds = monitor.bounds;
    Some(frame_web::WaylandPlacement {
        monitor: monitor.device_name.clone(),
        origin: (logical(bounds.left), logical(bounds.top)),
        size: (
            logical(bounds.width() as i32).unsigned_abs(),
            logical(bounds.height() as i32).unsigned_abs(),
        ),
        layer_shell,
        above_background: frame_desktop_host::wallpaper_covers_desktop_icons(),
    })
}

/// Sleeps until something happens or `timeout_ms` passed.
#[cfg(windows)]
fn wait_for_events(host: &DesktopHost, timeout_ms: u32) {
    host.wait_for_events(timeout_ms);
}

/// Sleeps in the GTK main loop, which draws the pages. Desktop events wait for the next poll.
#[cfg(target_os = "linux")]
fn wait_for_events(_host: &DesktopHost, timeout_ms: u32) {
    frame_web::run_events_for(Duration::from_millis(u64::from(timeout_ms)));
}

/// Primary button state of this tick: `(held, pressed since the last tick)`.
#[cfg(windows)]
fn left_button(_host: &DesktopHost, _was_held: bool) -> (bool, bool) {
    frame_desktop_host::poll_left_mouse_button()
}

/// Primary button state of this tick: `(held, pressed since the last tick)`.
#[cfg(target_os = "linux")]
fn left_button(host: &DesktopHost, was_held: bool) -> (bool, bool) {
    let (presses, releases) = host.take_raw_left_button_events();
    let held = if presses == releases {
        was_held
    } else {
        presses > releases
    };
    (held, presses > 0)
}

/// Live WebView2 smoke test on `Synthetic24h2Host` verifying `https://frame.localhost/`,
/// preload shim injection, `domReady` IPC, audio/media/property dispatch, and clean teardown.
#[cfg(windows)]
pub fn cmd_test_web_shim(args: &[String]) -> Result<(), String> {
    let seconds = parse_u64_flag(args, "--seconds", 3);
    let tmp = std::env::temp_dir().join("frame_rust_web_shim_smoke");
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).map_err(|e| format!("failed to create temp dir: {e}"))?;

    let html = r#"<!doctype html>
<html>
<head><meta charset="utf-8"><style>
body { margin: 0; background: #101828; color: #e2e8f0; font-family: sans-serif; display: grid; place-items: center; height: 100vh; }
</style></head>
<body>
<div id="status">Loading WE API shim...</div>
<script>
  const log = { userProps: false, generalProps: false, audio: false, media: false, randomFile: false };
  window.wallpaperPropertyListener = {
    applyUserProperties(props) { if (props && props.accent) log.userProps = true; },
    applyGeneralProperties(props) { if (props && props.fps) log.generalProps = true; },
    setPaused(paused) { document.body.dataset.paused = String(paused); }
  };
  window.wallpaperRegisterAudioListener(function(arr) {
    if (Array.isArray(arr) && arr.length === 128) log.audio = true;
  });
  window.wallpaperRegisterMediaPropertiesListener(function(ev) {
    if (ev && ev.title) log.media = true;
  });
  window.wallpaperRequestRandomFileForProperty("bg_folder", function(prop, path) {
    log.randomFile = Boolean(prop === "bg_folder" && path.length > 0);
    document.getElementById("status").textContent = JSON.stringify(log);
  });
</script>
</body>
</html>"#;
    fs::write(tmp.join("index.html"), html).map_err(|e| e.to_string())?;
    fs::write(
        tmp.join("project.json"),
        r#"{
            "title": "Synthetic WE Web API Smoke Test",
            "type": "web",
            "file": "index.html",
            "general": {
                "supportsaudioprocessing": true,
                "supportsmultimedia": true,
                "properties": {
                    "accent": { "order": 1, "type": "color", "value": "0.2 0.7 1.0" }
                }
            }
        }"#,
    )
    .map_err(|e| e.to_string())?;

    let (root_dir, entry_file, project) =
        resolve_web_wallpaper_input(&tmp).map_err(|e| e.to_string())?;

    let mut host = DesktopHost::new(DesktopHostConfig {
        composition_hint: SurfaceCompositionHint::LayeredChild,
        pause_policy: PausePolicy::disabled(),
        enable_raw_mouse_input: false,
        synthetic_host: true,
        target_monitor: None,
        ..DesktopHostConfig::default()
    })
    .map_err(|e| e.to_string())?;

    let win = host
        .windows()
        .first()
        .ok_or_else(|| "no synthetic window".to_string())?;
    let mut view = WebWallpaperView::build_for_window(
        win,
        WebWallpaperConfig {
            root_dir,
            entry_file,
            width: win.monitor().bounds.width(),
            height: win.monitor().bounds.height(),
            target_fps: 30,
            language: "en-us".to_string(),
            project,
            user_files: BTreeMap::new(),
            devtools: false,
            muted: true,
            render_scale_percent: 100,
            high_perf_gpu: false,
            dpi_scale: win.monitor().dpi_x.max(48) as f32 / 96.0,
            css_filter: None,
            wayland: None,
            css_transform: None,
        },
    )
    .map_err(|e| e.to_string())?;
    view.bind_directory_property("bg_folder", tmp.clone());

    let start = Instant::now();
    let mut saw_dom_ready = false;
    let mut saw_random_req = false;
    let mut pushed_live_events = false;

    while start.elapsed() < Duration::from_secs(seconds) {
        let _ = host.poll_events(false);
        for msg in view.pump_ipc() {
            match msg {
                WebIpcMessage::DomReady => saw_dom_ready = true,
                WebIpcMessage::CrossOriginIframe | WebIpcMessage::ListenerRegistered { .. } => {}
                WebIpcMessage::RequestRandomFile { .. } => saw_random_req = true,
            }
        }
        if saw_dom_ready && !pushed_live_events {
            pushed_live_events = true;
            let samples = [0.42f32; 128];
            let _ = view.push_audio_spectrum(&samples);
            let _ = view.push_media_status(true);
            let _ = view.push_media_playback(MediaPlaybackState::Playing);
            let _ = view.push_media_properties(&MediaPropertiesEvent {
                title: "Smoke Track".to_string(),
                artist: "frame-rust".to_string(),
                ..MediaPropertiesEvent::default()
            });
            let _ = view.forward_mouse_move(100, 120);
        }
        host.wait_for_events(50);
    }

    drop(view);
    drop(host);
    let _ = fs::remove_dir_all(&tmp);

    println!(
        "WebView2 live shim smoke test completed in {:.2}s: dom_ready={saw_dom_ready}, random_file_ipc={saw_random_req}, pushed_audio_and_media={pushed_live_events}",
        start.elapsed().as_secs_f32()
    );
    Ok(())
}

/// Media cover for web pages, kept until it changes.
#[derive(Default)]
struct MediaCover {
    revision: Option<u64>,
    event: MediaThumbnailEvent,
}

impl MediaCover {
    /// Largest cover sent to a page, which gets it as text.
    const MAX_BYTES: usize = 4 * 1024 * 1024;

    fn event(&mut self, snap: &MediaMetadataSnapshot) -> &MediaThumbnailEvent {
        if self.revision != Some(snap.thumbnail_rev) {
            self.revision = Some(snap.thumbnail_rev);
            self.event = snap
                .thumbnail_bytes
                .as_deref()
                .filter(|bytes| bytes.len() <= Self::MAX_BYTES)
                .and_then(Self::read)
                .unwrap_or_default();
        }
        &self.event
    }

    fn read(bytes: &[u8]) -> Option<MediaThumbnailEvent> {
        let info = frame_render::media_cover_info(bytes)?;
        let mime = if bytes.starts_with(b"\x89PNG") {
            "image/png"
        } else if bytes.starts_with(b"RIFF") {
            "image/webp"
        } else {
            "image/jpeg"
        };
        let hex = |color: [f32; 3]| {
            let [r, g, b] = color.map(|c| (c * 255.0).round() as u8);
            format!("#{r:02x}{g:02x}{b:02x}")
        };
        Some(MediaThumbnailEvent {
            thumbnail: format!("data:{mime};base64,{}", BASE64.encode(bytes)),
            primary_color: hex(info.primary_color),
            secondary_color: hex(info.secondary_color),
            tertiary_color: hex(info.tertiary_color),
            text_color: hex(info.text_color),
            high_contrast_color: hex(info.high_contrast_color),
        })
    }
}

fn push_full_media_snapshot(
    view: &WebWallpaperView,
    snap: &MediaMetadataSnapshot,
    cover: &MediaThumbnailEvent,
) {
    let web_state = match snap.state {
        AudioMediaPlaybackState::Stopped => MediaPlaybackState::Stopped,
        AudioMediaPlaybackState::Playing => MediaPlaybackState::Playing,
        AudioMediaPlaybackState::Paused => MediaPlaybackState::Paused,
    };
    let props_ev = MediaPropertiesEvent {
        title: snap.title.clone(),
        artist: snap.artist.clone(),
        sub_title: snap.sub_title.clone(),
        album_title: snap.album_title.clone(),
        album_artist: snap.album_artist.clone(),
        genres: String::new(),
        content_type: "music".to_string(),
    };
    let _ = view.push_media_status(true);
    let _ = view.push_media_playback(web_state);
    let _ = view.push_media_thumbnail(cover);
    let _ = view.push_media_properties(&props_ev);
    let _ = view.push_media_timeline(MediaTimelineEvent {
        position: snap.position_sec,
        duration: snap.duration_sec,
    });
}

#[allow(clippy::too_many_arguments)]
fn run_web_event_loop(
    host: &mut DesktopHost,
    views: &mut HashMap<String, WebWallpaperView>,
    root_dir: &Path,
    entry_file: &str,
    project: Option<&frame_scene::WallpaperProject>,
    user_files: &BTreeMap<String, PathBuf>,
    target_fps: u32,
    devtools: bool,
    muted: bool,
    render_scale_percent: u8,
    high_perf_gpu: bool,
    watch_other_audio: bool,
    max_seconds: Option<u64>,
    stop: &Arc<AtomicBool>,
) -> Result<(), String> {
    let start = Instant::now();
    let pause_poll_interval = Duration::from_millis(500);
    let mut last_pause_check = Instant::now();
    // Cap JS IPC ticks (cursor/audio/media) to <= 30 Hz regardless of how frequently WebView2's
    // internal Chromium COM messages wake the Win32 message queue — prevents IPC feedback storms
    // while letting Chromium's own `requestAnimationFrame` run natively at display refresh.
    let ipc_hz = target_fps.clamp(1, 30);
    let tick_interval = Duration::from_secs_f64(1.0 / f64::from(ipc_hz));
    let mut next_tick = Instant::now();
    let audio_enabled = project.is_none_or(|p| p.general.supportsaudioprocessing);
    let mut audio_capture = audio_enabled.then(WasapiLoopbackCapture::start);
    let media_enabled = project.is_none_or(|p| p.general.supportsmultimedia);
    let mut smtc_monitor = media_enabled.then(crate::start_media_monitor);
    let mut other_audio_mon = watch_other_audio.then(crate::start_other_audio_monitor);
    let mut media_rev = 0u64;
    let mut media_cover = MediaCover::default();
    let mut timeline_rev = 0u64;
    let mut sent_silent_audio = true;
    let mut last_cursor_sent: Option<(String, i32, i32, u8)> = None;
    let mut prev_lbutton_down = false;
    let mut active_drag_monitor: Option<String> = None;
    let mut was_all_paused = false;
    let mut did_post_load_trim = false;

    'web_loop: while !stop.load(Ordering::Acquire) {
        if let Some(secs) = max_seconds
            && start.elapsed() >= Duration::from_secs(secs)
        {
            break;
        }

        // Pump Win32 & WebView2 STA messages until `next_tick` without firing JS IPC early.
        let events = loop {
            if stop.load(Ordering::Acquire) {
                break 'web_loop;
            }
            if let Some(secs) = max_seconds
                && start.elapsed() >= Duration::from_secs(secs)
            {
                break 'web_loop;
            }

            let now = Instant::now();
            let check_pause = last_pause_check.elapsed() >= pause_poll_interval;
            if check_pause {
                last_pause_check = now;
            }

            let ev = host.poll_events(check_pause).map_err(|e| e.to_string())?;
            if ev.quit_requested {
                break 'web_loop;
            }

            if !ev.topology_diff.is_empty() {
                for removed in &ev.topology_diff.removed {
                    views.remove(removed);
                }
                for updated in &ev.topology_diff.updated {
                    if let Some(v) = views.get_mut(&updated.device_name) {
                        v.set_dpi_scale(updated.dpi_x.max(48) as f32 / 96.0);
                        let _ = v.resize(updated.bounds.width(), updated.bounds.height());
                    }
                }
                for added in &ev.topology_diff.added {
                    if let Some(win) = host
                        .windows()
                        .iter()
                        .find(|w| w.monitor().device_name == added.device_name)
                    {
                        let cfg = WebWallpaperConfig {
                            root_dir: root_dir.to_path_buf(),
                            entry_file: entry_file.to_string(),
                            width: added.bounds.width(),
                            height: added.bounds.height(),
                            target_fps,
                            language: "en-us".to_string(),
                            project: project.cloned(),
                            user_files: user_files.clone(),
                            devtools,
                            muted,
                            render_scale_percent,
                            high_perf_gpu,
                            dpi_scale: added.dpi_x.max(48) as f32 / 96.0,
                            css_filter: frame_scene::AppSettings::load_or_default(
                                &frame_scene::AppSettings::default_path(),
                            )
                            .ok()
                            .and_then(|s| s.display_override_for_path(root_dir).to_css_filter()),
                            wayland: wayland_placement(host, added),
                            css_transform: frame_scene::AppSettings::load_or_default(
                                &frame_scene::AppSettings::default_path(),
                            )
                            .ok()
                            .and_then(|s| s.display_override_for_path(root_dir).to_css_transform()),
                        };
                        let view = WebWallpaperView::build_for_window(win, cfg)
                            .map_err(|e| e.to_string())?;
                        views.insert(added.device_name.clone(), view);
                    }
                }
            }

            let other_audio_active = other_audio_mon
                .as_ref()
                .is_some_and(OtherAudioMonitor::is_other_app_playing);
            let eff_muted = muted || ev.app_rule_mute || other_audio_active;
            for (name, view) in views.iter_mut() {
                let _ = view.pump_ipc();
                let should_pause = ev.pause_states.get(name).is_some_and(|r| r.is_paused());
                if let Err(err) = view.set_paused(should_pause) {
                    eprintln!("Web pause warning on {name}: {err}");
                }
                view.set_muted(eff_muted);
            }

            // Lazily start WASAPI loopback / SMTC even if `project.json` omitted
            // `supportsaudioprocessing` / `supportsmultimedia` as soon as the page registers a listener.
            if audio_capture.is_none() && views.values().any(WebWallpaperView::wants_audio) {
                audio_capture = Some(WasapiLoopbackCapture::start());
                sent_silent_audio = false;
            }
            if smtc_monitor.is_none() && views.values().any(WebWallpaperView::wants_media) {
                smtc_monitor = Some(crate::start_media_monitor());
                media_rev = 0;
                timeline_rev = 0;
            }

            if !did_post_load_trim && start.elapsed() >= Duration::from_secs(4) {
                did_post_load_trim = true;
                frame_desktop_host::lower_process_tree_priority_below_normal();
                frame_desktop_host::trim_process_tree_working_sets();
            }

            if ev.all_monitors_paused() {
                if !was_all_paused {
                    was_all_paused = true;
                    if let Some(ref audio) = audio_capture {
                        audio.set_paused(true);
                    }
                    frame_desktop_host::trim_process_tree_working_sets();
                }
                wait_for_events(host, 500);
                next_tick = Instant::now();
                continue;
            }
            if was_all_paused {
                was_all_paused = false;
                sent_silent_audio = false;
                if let Some(ref audio) = audio_capture {
                    audio.set_paused(false);
                }
            }

            if now >= next_tick {
                break ev;
            }
            let wait_ms = (next_tick - now).as_millis().min(250) as u32;
            if wait_ms > 0 {
                wait_for_events(host, wait_ms);
            } else {
                std::thread::yield_now();
            }
        };

        let now = Instant::now();
        let active_tick = if active_drag_monitor.is_some() {
            tick_interval.min(Duration::from_millis(16))
        } else {
            tick_interval
        };
        next_tick = (next_tick + active_tick).max(now);

        #[cfg(windows)]
        let mut repin_behind_icons = false;
        let (lbutton_down, lbutton_pressed) = left_button(host, prev_lbutton_down);
        if let Some(cursor) = host.sample_cursor_now()
            && let Some(view) = views.get(&cursor.monitor_device)
            && !view.is_paused()
        {
            let pressed_down =
                cursor.over_desktop && !prev_lbutton_down && (lbutton_down || lbutton_pressed);
            let quick_tap = pressed_down && !lbutton_down;
            let released_up = !lbutton_down && prev_lbutton_down;

            if pressed_down {
                // Ensure Chromium's hover target is updated at the exact click coordinate before
                // dispatching `mousePressed` (required by WebGL raycast/drag canvases like Elastic Man).
                let _ =
                    view.forward_mouse_move_with_buttons(cursor.local_px.0, cursor.local_px.1, 0);
                active_drag_monitor = Some(cursor.monitor_device.clone());
                let _ = view.forward_mouse_button(cursor.local_px.0, cursor.local_px.1, true);
                #[cfg(windows)]
                {
                    repin_behind_icons = true;
                }
                if quick_tap {
                    active_drag_monitor = None;
                    let _ = view.forward_mouse_button(cursor.local_px.0, cursor.local_px.1, false);
                }
            }

            let buttons = u8::from(active_drag_monitor.is_some() && lbutton_down);
            let unchanged = last_cursor_sent.as_ref().is_some_and(|(m, x, y, b)| {
                *x == cursor.local_px.0
                    && *y == cursor.local_px.1
                    && *b == buttons
                    && m == &cursor.monitor_device
            });
            if !unchanged {
                let _ = view.forward_mouse_move_with_buttons(
                    cursor.local_px.0,
                    cursor.local_px.1,
                    buttons,
                );
                if let Some((m, x, y, b)) = last_cursor_sent.as_mut() {
                    if m != &cursor.monitor_device {
                        m.clone_from(&cursor.monitor_device);
                    }
                    *x = cursor.local_px.0;
                    *y = cursor.local_px.1;
                    *b = buttons;
                } else {
                    last_cursor_sent = Some((
                        cursor.monitor_device.clone(),
                        cursor.local_px.0,
                        cursor.local_px.1,
                        buttons,
                    ));
                }
            }

            if released_up
                && let Some(drag_mon) = active_drag_monitor.take()
                && let Some(drag_view) = views.get(&drag_mon)
                && !drag_view.is_paused()
            {
                let _ = drag_view.forward_mouse_button(cursor.local_px.0, cursor.local_px.1, false);
            }
            prev_lbutton_down = lbutton_down;
        } else {
            if !lbutton_down {
                active_drag_monitor = None;
            }
            prev_lbutton_down = lbutton_down;
        }
        #[cfg(windows)]
        if repin_behind_icons {
            host.ensure_behind_icons();
        }

        if let Some(ref audio) = audio_capture
            && !events.all_monitors_paused()
        {
            let snap = audio.snapshot();
            if !snap.is_silent() || !sent_silent_audio {
                let arr = snap.to_we_web_128();
                for view in views.values() {
                    if !view.is_paused() {
                        let _ = view.push_audio_spectrum(&arr);
                    }
                }
                sent_silent_audio = snap.is_silent();
            }
        }

        if let Some(ref smtc) = smtc_monitor
            && !events.all_monitors_paused()
        {
            if let Some(snap) = smtc.snapshot_if_changed(&mut media_rev) {
                for view in views.values_mut() {
                    if !view.is_paused() {
                        let _ = view.take_media_resync_needed();
                        push_full_media_snapshot(view, &snap, media_cover.event(&snap));
                    }
                }
                let _ = smtc.timeline_if_changed(&mut timeline_rev);
            } else {
                let mut resync_snap: Option<MediaMetadataSnapshot> = None;
                for view in views.values_mut() {
                    if !view.is_paused() && view.take_media_resync_needed() {
                        let snap = resync_snap.get_or_insert_with(|| smtc.latest());
                        push_full_media_snapshot(view, snap, media_cover.event(snap));
                    }
                }
                if let Some((position, duration)) = smtc.timeline_if_changed(&mut timeline_rev) {
                    let tl_ev = MediaTimelineEvent { position, duration };
                    for view in views.values() {
                        if !view.is_paused() {
                            let _ = view.push_media_timeline(tl_ev);
                        }
                    }
                }
            }
        }
    }
    if let Some(ref mut mon) = other_audio_mon {
        mon.stop();
    }
    if let Some(ref mut smtc) = smtc_monitor {
        smtc.stop();
    }
    if let Some(ref mut audio) = audio_capture {
        audio.stop();
    }
    Ok(())
}
