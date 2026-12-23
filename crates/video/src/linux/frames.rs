//! Decodes an in-memory video into RGBA frames for the scene renderer (libmpv software render API).
//!
//! Scenes sample embedded MP4 textures from their own shaders, so the frames have to reach `wgpu`
//! instead of a window. One worker thread per video owns the mpv core and its render context. mpv
//! plays the video in a loop at its own pace; the core is paused while nobody asks for frames.

use std::ffi::{c_int, c_void};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::TUNING_OPTIONS;
use crate::error::{Result, VideoError};
use crate::mpv_ffi::{
    MPV_RENDER_UPDATE_FRAME, MpvEventKind, MpvHandle, MpvLibrary, MpvRenderParam,
    RENDER_API_TYPE_SW, RawRenderContext, RenderApi, render_param,
};

/// How long opening a video may take until its first frame.
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
/// How long [`FrameDecoder::take_frame`] waits for an exact seek.
const SEEK_TIMEOUT: Duration = Duration::from_millis(2500);
/// Playback pauses when no frame was requested for this long.
const IDLE_PAUSE: Duration = Duration::from_millis(500);
/// After a seek mpv may report the restart before the new frame reaches the render context.
const FRAME_AFTER_SEEK: Duration = Duration::from_millis(200);
/// Row alignment recommended by `render.h` for the software renderer.
const STRIDE_ALIGN: usize = 64;

/// One RGBA frame; every alpha byte is 255.
#[derive(Debug, Default)]
pub struct RgbaFrame {
    /// Pixel rows, [`Self::stride`] bytes each.
    pub data: Vec<u8>,
    /// Bytes per row, which can be more than `width * 4`.
    pub stride: u32,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

#[derive(Default)]
struct Slot {
    /// mpv reported that `mpv_render_context_update` should be called.
    dirty: bool,
    stop: bool,
    last_request: Option<Instant>,
    /// Exact position to jump to, in seconds.
    seek: Option<f64>,
    /// A requested seek has not produced its frame yet.
    seeking: bool,
    latest: Option<RgbaFrame>,
    recycled: Option<RgbaFrame>,
}

#[derive(Default)]
struct Shared {
    slot: Mutex<Slot>,
    changed: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Slot> {
        self.slot.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait(&self, slot: MutexGuard<'_, Slot>, timeout: Duration) {
        drop(
            self.changed
                .wait_timeout(slot, timeout)
                .unwrap_or_else(PoisonError::into_inner),
        );
    }
}

/// mpv's update callback: only signals the worker (calling mpv here is forbidden).
unsafe extern "C" fn on_mpv_update(ctx: *mut c_void) {
    // SAFETY: `ctx` is `Arc::as_ptr` of a `Shared` that outlives the render context; the callback
    // is cleared before the context is freed.
    let shared = unsafe { &*(ctx as *const Shared) };
    shared.lock().dirty = true;
    shared.changed.notify_all();
}

/// Looping decoder of one in-memory video.
pub struct FrameDecoder {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
    natural_size: (u32, u32),
}

impl FrameDecoder {
    /// Opens `video` and waits for its first frame, which [`Self::take_frame`] then returns.
    ///
    /// `output_size` gets the size of the video and returns the size of the frames.
    pub fn open(
        video: &[u8],
        output_size: impl FnOnce(u32, u32) -> (u32, u32) + Send + 'static,
    ) -> Result<Self> {
        let file = memory_file(video)
            .map_err(|err| VideoError::Render(format!("cannot buffer the video: {err}")))?;
        let shared = Arc::new(Shared::default());
        let worker_shared = Arc::clone(&shared);
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let worker = std::thread::Builder::new()
            .name("frame-vidtex-dec".to_owned())
            .spawn(move || {
                match Stream::open(&file, output_size, &worker_shared) {
                    Ok(mut stream) => {
                        let _ = ready_tx.send(Ok(stream.natural_size));
                        stream.run(&worker_shared);
                    }
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                    }
                };
            })
            .map_err(|err| VideoError::Render(format!("cannot spawn the video thread: {err}")))?;
        // Dropping `this` stops and joins the worker on the error paths too.
        let mut this = Self {
            shared,
            worker: Some(worker),
            natural_size: (0, 0),
        };
        this.natural_size = ready_rx
            .recv()
            .map_err(|_| VideoError::Render("the video thread stopped".into()))??;
        Ok(this)
    }

    /// Size of the video itself in pixels.
    #[must_use]
    pub const fn natural_size(&self) -> (u32, u32) {
        self.natural_size
    }

    /// Keeps the video playing; without calls it pauses after a moment.
    pub fn request(&self) {
        let mut slot = self.shared.lock();
        let was_idle = slot
            .last_request
            .replace(Instant::now())
            .is_none_or(|last| last.elapsed() > IDLE_PAUSE);
        drop(slot);
        if was_idle {
            self.shared.changed.notify_all();
        }
    }

    /// Jumps to the exact position `time_sec` (modulo the duration). The next
    /// [`Self::take_frame`] waits for that frame.
    pub fn seek(&self, time_sec: f64) {
        let mut slot = self.shared.lock();
        slot.seek = Some(time_sec.max(0.0));
        slot.seeking = true;
        drop(slot);
        self.shared.changed.notify_all();
    }

    /// Takes the newest frame, if there is one since the last call. Only waits after [`Self::seek`].
    #[must_use]
    pub fn take_frame(&self) -> Option<RgbaFrame> {
        let deadline = Instant::now() + SEEK_TIMEOUT;
        let mut slot = self.shared.lock();
        while slot.seeking && !self.worker.as_ref().is_none_or(JoinHandle::is_finished) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                slot.seeking = false;
                break;
            }
            self.shared.wait(slot, left.min(Duration::from_millis(100)));
            slot = self.shared.lock();
        }
        slot.latest.take()
    }

    /// Gives a frame's buffer back for reuse.
    pub fn recycle(&self, frame: RgbaFrame) {
        self.shared.lock().recycled = Some(frame);
    }
}

impl Drop for FrameDecoder {
    fn drop(&mut self) {
        self.shared.lock().stop = true;
        self.shared.changed.notify_all();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Anonymous in-memory file with the contents of `video`, which mpv can open and seek.
fn memory_file(video: &[u8]) -> std::io::Result<std::fs::File> {
    let fd = rustix::fs::memfd_create("frame-video", rustix::fs::MemfdFlags::CLOEXEC)?;
    let mut file = std::fs::File::from(fd);
    file.write_all(video)?;
    Ok(file)
}

/// A software `mpv_render_context`; freed on drop.
struct SwContext {
    api: RenderApi,
    raw: *mut RawRenderContext,
}

impl SwContext {
    /// # Safety
    ///
    /// `handle` must be initialized and outlive the returned context, and so must `shared`.
    unsafe fn create(lib: &MpvLibrary, handle: &MpvHandle, shared: &Arc<Shared>) -> Result<Self> {
        let api = *lib
            .render_api()
            .ok_or(VideoError::Unsupported("libmpv render API"))?;
        let mut params = [
            MpvRenderParam {
                kind: render_param::API_TYPE,
                data: RENDER_API_TYPE_SW.as_ptr().cast_mut().cast(),
            },
            MpvRenderParam {
                kind: render_param::INVALID,
                data: std::ptr::null_mut(),
            },
        ];
        let mut raw = std::ptr::null_mut();
        // SAFETY: `params` is an INVALID-terminated array whose payloads outlive the call.
        let code = unsafe { (api.create)(&mut raw, handle.as_raw(), params.as_mut_ptr()) };
        if code < 0 || raw.is_null() {
            return Err(VideoError::Render(format!(
                "mpv_render_context_create failed (code {code}): {}",
                lib.error_string(code)
            )));
        }
        // SAFETY: The callback only touches `Shared`, which outlives this context (see above).
        unsafe {
            (api.set_update_callback)(
                raw,
                Some(on_mpv_update),
                Arc::as_ptr(shared).cast_mut().cast(),
            );
        }
        Ok(Self { api, raw })
    }

    /// Whether mpv has a new frame to render.
    fn has_new_frame(&self) -> bool {
        // SAFETY: `raw` is a live render context used from its owning thread.
        unsafe { (self.api.update)(self.raw) & MPV_RENDER_UPDATE_FRAME != 0 }
    }

    fn render(&self, (width, height): (u32, u32), frame: &mut RgbaFrame) -> Result<()> {
        let mut stride = (width as usize * 4).next_multiple_of(STRIDE_ALIGN);
        frame.data.resize(stride * height as usize, 0);
        (frame.width, frame.height, frame.stride) = (width, height, stride as u32);
        let mut size = [width as c_int, height as c_int];
        let mut params = [
            MpvRenderParam {
                kind: render_param::SW_SIZE,
                data: size.as_mut_ptr().cast(),
            },
            MpvRenderParam {
                kind: render_param::SW_FORMAT,
                data: c"rgb0".as_ptr().cast_mut().cast(),
            },
            MpvRenderParam {
                kind: render_param::SW_STRIDE,
                data: std::ptr::from_mut(&mut stride).cast(),
            },
            MpvRenderParam {
                kind: render_param::SW_POINTER,
                data: frame.data.as_mut_ptr().cast(),
            },
            MpvRenderParam {
                kind: render_param::INVALID,
                data: std::ptr::null_mut(),
            },
        ];
        // SAFETY: `params` is an INVALID-terminated array with payloads alive for the call, and
        // `data` holds `height` rows of `stride` bytes.
        let code = unsafe { (self.api.render)(self.raw, params.as_mut_ptr()) };
        if code < 0 {
            return Err(VideoError::Render(format!(
                "mpv_render_context_render failed (code {code})"
            )));
        }
        // The fourth byte of `rgb0` is undefined.
        for pixel in frame.data.as_chunks_mut::<4>().0 {
            pixel[3] = 255;
        }
        Ok(())
    }
}

impl Drop for SwContext {
    fn drop(&mut self) {
        // SAFETY: Clearing the callback first guarantees no further signalling; both calls run on
        // the owning thread while the mpv core is still alive.
        unsafe {
            (self.api.set_update_callback)(self.raw, None, std::ptr::null_mut());
            (self.api.free)(self.raw);
        }
    }
}

/// The worker's mpv core. `context` is declared first because it must be freed before `handle`.
struct Stream {
    context: SwContext,
    handle: MpvHandle,
    natural_size: (u32, u32),
    output_size: (u32, u32),
}

impl Stream {
    fn open(
        file: &std::fs::File,
        output_size: impl FnOnce(u32, u32) -> (u32, u32),
        shared: &Arc<Shared>,
    ) -> Result<Self> {
        let lib = MpvLibrary::load(None)?;
        let handle = lib.create_handle()?;
        for (opt, val) in TUNING_OPTIONS {
            if let Err(err) = handle.set_option_string(opt, val) {
                tracing::debug!(option = opt, error = %err, "optional mpv tuning skipped");
            }
        }
        for (opt, val) in [
            ("vo", "libmpv"),
            ("hwdec", "no"),
            ("audio", "no"),
            ("loop-file", "inf"),
            ("keepaspect", "no"),
            ("pause", "yes"),
        ] {
            handle.set_option_string(opt, val)?;
        }
        handle.initialize()?;
        // SAFETY: `handle` is initialized; `Stream` frees `context` before `handle`, and on the
        // error paths below locals drop in reverse order. The worker holds `shared` until then.
        let context = unsafe { SwContext::create(&lib, &handle, shared) }?;
        let path = format!("/proc/self/fd/{}", file.as_raw_fd());
        handle.command(&["loadfile", &path, "replace"])?;

        let deadline = Instant::now() + OPEN_TIMEOUT;
        // Also wait for the restart event, or a later seek would take it for its own.
        let (mut has_frame, mut started) = (false, false);
        loop {
            for event in handle.drain_events_detailed() {
                match event {
                    MpvEventKind::EndFile { error, .. } => {
                        return Err(VideoError::Render(format!(
                            "the video cannot be played: {}",
                            lib.error_string(error)
                        )));
                    }
                    MpvEventKind::PlaybackRestart => started = true,
                    _ => {}
                }
            }
            has_frame |= context.has_new_frame();
            if has_frame && started {
                break;
            }
            if Instant::now() >= deadline {
                return Err(VideoError::Render("the video gave no frame in time".into()));
            }
            let slot = shared.lock();
            // Events do not signal the condvar, so look at them regularly.
            shared.wait(slot, Duration::from_millis(10));
        }
        let dimension = |name| {
            handle
                .get_property_i64(name)
                .and_then(|value| u32::try_from(value).ok())
                .filter(|value| *value > 0)
                .ok_or(VideoError::Unsupported("video without dimensions"))
        };
        let natural_size = (dimension("width")?, dimension("height")?);
        let output_size = output_size(natural_size.0, natural_size.1);
        let stream = Self {
            context,
            handle,
            natural_size,
            output_size,
        };
        stream.publish(shared)?;
        Ok(stream)
    }

    /// Renders mpv's current frame and makes it the latest one.
    fn publish(&self, shared: &Shared) -> Result<()> {
        let mut frame = shared.lock().recycled.take().unwrap_or_default();
        self.context.render(self.output_size, &mut frame)?;
        let mut slot = shared.lock();
        if let Some(skipped) = slot.latest.replace(frame) {
            slot.recycled = Some(skipped);
        }
        Ok(())
    }

    /// Follows the requests until the decoder is dropped.
    fn run(&mut self, shared: &Shared) {
        let mut playing = false;
        // Whether mpv finished the running seek, and since when.
        let mut seek_running = false;
        let mut restarted: Option<Instant> = None;
        loop {
            let (seek, active) = {
                let mut slot = shared.lock();
                if slot.stop {
                    return;
                }
                let active = slot
                    .last_request
                    .is_some_and(|last| last.elapsed() <= IDLE_PAUSE);
                let timeout = if seek_running {
                    Duration::from_millis(5)
                } else if active || playing {
                    IDLE_PAUSE
                } else {
                    Duration::from_secs(3600)
                };
                if !slot.dirty
                    && (slot.seek.is_none() || seek_running)
                    && (active == playing || seek_running)
                {
                    shared.wait(slot, timeout);
                    slot = shared.lock();
                    if slot.stop {
                        return;
                    }
                }
                slot.dirty = false;
                let active = slot
                    .last_request
                    .is_some_and(|last| last.elapsed() <= IDLE_PAUSE);
                // One seek at a time, so that each restart event belongs to a known one.
                let seek = if seek_running { None } else { slot.seek.take() };
                (seek, active)
            };

            if let Some(time) = seek {
                self.handle.drain_events();
                let duration = self.handle.get_property_f64("duration").unwrap_or(0.0);
                let time = if duration > 0.0 { time % duration } else { 0.0 };
                match self
                    .handle
                    .command(&["seek", &format!("{time:.4}"), "absolute+exact"])
                {
                    Ok(()) => (seek_running, restarted) = (true, None),
                    Err(err) => {
                        tracing::warn!(error = %err, "seeking an embedded video failed");
                        finish_seek(shared);
                    }
                }
            }
            // An exact seek has to show its own frame, so playback waits for it.
            let play = active && !seek_running;
            if play != playing && self.handle.set_property_flag("pause", !play).is_ok() {
                playing = play;
            }

            if self
                .handle
                .drain_events_detailed()
                .contains(&MpvEventKind::PlaybackRestart)
                && seek_running
            {
                restarted = Some(Instant::now());
            }
            let mut rendered = false;
            if self.context.has_new_frame() {
                if let Err(err) = self.publish(shared) {
                    tracing::error!(error = %err, "rendering an embedded video failed");
                    finish_seek(shared);
                    return;
                }
                rendered = true;
            }
            if seek_running
                && restarted.is_some_and(|at| rendered || at.elapsed() >= FRAME_AFTER_SEEK)
            {
                seek_running = false;
                finish_seek(shared);
            }
        }
    }
}

fn finish_seek(shared: &Shared) {
    let mut slot = shared.lock();
    slot.seeking = slot.seek.is_some();
    drop(slot);
    shared.changed.notify_all();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_files_can_be_opened_again_by_path() {
        let file = memory_file(b"video").expect("memfd");
        let path = format!("/proc/self/fd/{}", file.as_raw_fd());
        assert_eq!(std::fs::read(path).expect("reopen"), b"video");
    }
}
