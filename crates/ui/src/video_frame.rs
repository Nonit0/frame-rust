//! Video cover frames from Windows Shell thumbnails and Media Foundation.

use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use image::RgbImage;
use windows::Win32::Foundation::SIZE;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC,
    DeleteObject, GetDIBits, GetObjectW, HBITMAP, HDC, HGDIOBJ,
};
use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer, IMFAttributes, IMFSourceReader, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE,
    MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING,
    MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED,
    MF_SOURCE_READERF_ENDOFSTREAM, MF_VERSION, MFCreateAttributes, MFCreateMediaType,
    MFCreateSourceReaderFromURL, MFMediaType_Video, MFSTARTUP_LITE, MFShutdown, MFStartup,
    MFVideoFormat_RGB32,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::UI::Shell::{
    IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_BIGGERSIZEOK, SIIGBF_THUMBNAILONLY,
};
use windows::core::{GUID, Interface, PCWSTR};

/// RAII guard for per-call COM initialization on the protocol handler thread.
struct ComInitGuard {
    initialized: bool,
}

impl ComInitGuard {
    fn init() -> Self {
        // SAFETY: `CoInitializeEx` is safe to call on any thread; `RPC_E_CHANGED_MODE` returns
        // an error and is intentionally treated as already-initialized on the caller's apartment.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        Self {
            initialized: hr.is_ok(),
        }
    }
}

impl Drop for ComInitGuard {
    fn drop(&mut self) {
        if self.initialized {
            // SAFETY: Paired with a successful `CoInitializeEx` on this thread.
            unsafe {
                CoUninitialize();
            }
        }
    }
}

/// RAII guard ensuring a GDI `HBITMAP` is released with `DeleteObject`.
struct OwnedBitmap(HBITMAP);

impl Drop for OwnedBitmap {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` is an exclusively owned GDI bitmap returned by `IShellItemImageFactory`.
            unsafe {
                let _ = DeleteObject(HGDIOBJ(self.0.0));
            }
        }
    }
}

/// RAII guard ensuring a memory `HDC` is released with `DeleteDC`.
struct OwnedDc(HDC);

impl Drop for OwnedDc {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` was created by `CreateCompatibleDC` and is exclusively owned here.
            unsafe {
                let _ = DeleteDC(self.0);
            }
        }
    }
}

/// RAII guard pairing `MFStartup` with `MFShutdown`.
struct MfInitGuard;

impl MfInitGuard {
    fn start() -> Option<Self> {
        // SAFETY: `MFStartup(MF_VERSION, MFSTARTUP_LITE)` initializes Media Foundation ref-counted.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }
            .ok()
            .map(|()| Self)
    }
}

impl Drop for MfInitGuard {
    fn drop(&mut self) {
        // SAFETY: Paired with a successful `MFStartup` above.
        unsafe {
            let _ = MFShutdown();
        }
    }
}

fn to_wide_null(path: &Path) -> Vec<u16> {
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Extracts a video cover frame via Windows Shell (`IShellItemImageFactory::GetImage`),
/// leveraging OS codecs and Explorer's thumbnail pipeline with zero external DLLs.
pub(crate) fn extract_video_frame_shell(path: &Path) -> Option<RgbImage> {
    let _com = ComInitGuard::init();
    let wide = to_wide_null(path);
    // SAFETY: `wide` is NUL-terminated UTF-16 and COM is initialized for this call.
    let factory: IShellItemImageFactory =
        unsafe { SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None) }.ok()?;
    // Strictly require an actual decoded video thumbnail (never fall back to a generic media icon).
    // SAFETY: `factory` is a valid COM `IShellItemImageFactory`.
    let raw_hbm = unsafe {
        factory.GetImage(
            SIZE { cx: 640, cy: 360 },
            SIIGBF_THUMBNAILONLY | SIIGBF_BIGGERSIZEOK,
        )
    }
    .ok()?;
    let hbm = OwnedBitmap(raw_hbm);

    let mut bmp = BITMAP::default();
    // SAFETY: `hbm.0` is a valid `HBITMAP` and `bmp` has exact `BITMAP` size.
    let got = unsafe {
        GetObjectW(
            HGDIOBJ(hbm.0.0),
            size_of::<BITMAP>() as i32,
            Some(std::ptr::from_mut(&mut bmp).cast()),
        )
    };
    if got <= 0 || bmp.bmWidth <= 0 || bmp.bmHeight <= 0 {
        return None;
    }
    let w = (bmp.bmWidth as u32).min(1920);
    let h = (bmp.bmHeight as u32).min(1080);

    // SAFETY: Creating a temporary memory DC compatible with the screen for `GetDIBits`.
    let hdc = OwnedDc(unsafe { CreateCompatibleDC(None) });
    if hdc.0.is_invalid() {
        return None;
    }

    let mut bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w as i32,
            biHeight: -(h as i32), // top-down DIB
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bgra = vec![0u8; (w as usize) * (h as usize) * 4];
    // SAFETY: `bgra` is sized to `w * h * 4` matching `bmiHeader` (`32bpp BI_RGB`), and `hdc`/`hbm` are valid.
    let lines = unsafe {
        GetDIBits(
            hdc.0,
            hbm.0,
            0,
            h,
            Some(bgra.as_mut_ptr().cast()),
            &mut bmi,
            DIB_RGB_COLORS,
        )
    };
    if lines <= 0 {
        return None;
    }

    let mut rgb = RgbImage::new(w, h);
    let dst = rgb.as_mut();
    for (sp, dp) in bgra
        .as_chunks::<4>()
        .0
        .iter()
        .zip(dst.as_chunks_mut::<3>().0.iter_mut())
    {
        dp[0] = sp[2];
        dp[1] = sp[1];
        dp[2] = sp[0];
    }
    Some(rgb)
}

/// Fallback native video cover frame extractor via Windows Media Foundation (`IMFSourceReader`),
/// ensuring local `.mp4`/`.mov`/`.wmv` covers still generate even when Explorer thumbnails are
/// disabled or when open-GOP MP4s have an empty `stss` sync-sample table (`stss count=0`).
pub(crate) fn extract_video_frame_mf(path: &Path) -> Option<RgbImage> {
    // Try seeking to 1.0s first so videos that fade in from black show a recognizable cover frame;
    // if the file lacks a seekable keyframe table (`stss count=0`) or is shorter than 1s, open a
    // clean reader starting directly at frame 0 with no seek.
    extract_video_frame_mf_at(path, Some(10_000_000))
        .or_else(|| extract_video_frame_mf_at(path, None))
}

fn extract_video_frame_mf_at(path: &Path, seek_hns: Option<i64>) -> Option<RgbImage> {
    let _com = ComInitGuard::init();
    let _mf = MfInitGuard::start()?;

    let mut attrs: Option<IMFAttributes> = None;
    // SAFETY: Allocates an `IMFAttributes` container for source reader flags.
    unsafe { MFCreateAttributes(&mut attrs, 1) }.ok()?;
    let attrs = attrs?;
    // SAFETY: Enables YUV/NV12 -> RGB32 video conversion in Media Foundation.
    unsafe { attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1) }.ok()?;

    let wide = to_wide_null(path);
    // SAFETY: `wide` is NUL-terminated UTF-16 and `attrs` is a valid `IMFAttributes`.
    let reader: IMFSourceReader =
        unsafe { MFCreateSourceReaderFromURL(PCWSTR(wide.as_ptr()), &attrs) }.ok()?;

    let stream_idx = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    // SAFETY: Allocates an uncompressed RGB32 output media type.
    let out_type = unsafe { MFCreateMediaType() }.ok()?;
    // SAFETY: Configures RGB32 output format on `reader`.
    unsafe {
        out_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .and_then(|()| out_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32))
            .and_then(|()| reader.SetCurrentMediaType(stream_idx, None, &out_type))
    }
    .ok()?;

    // SAFETY: Queries negotiated frame size and stride from the configured video stream.
    let cur_type = unsafe { reader.GetCurrentMediaType(stream_idx) }.ok()?;
    // SAFETY: `cur_type` is a valid `IMFMediaType`.
    let packed_size = unsafe { cur_type.GetUINT64(&MF_MT_FRAME_SIZE) }.ok()?;
    let mut width = ((packed_size >> 32) as u32).clamp(1, 4096);
    let mut height = ((packed_size & 0xFFFF_FFFF) as u32).clamp(1, 4096);
    // SAFETY: `cur_type` is a valid `IMFMediaType`.
    let mut stride = unsafe { cur_type.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
        .map(|v| v as i32)
        .unwrap_or((width * 4) as i32);

    if let Some(pos_hns) = seek_hns {
        let pos = PROPVARIANT::from(pos_hns);
        let guid_null = GUID::zeroed();
        // SAFETY: Best-effort seek on initialized `IMFSourceReader`.
        if unsafe { reader.SetCurrentPosition(&guid_null, &pos) }.is_err() {
            return None;
        }
    }

    // Allow up to 64 read steps so High-Profile B-frame buffering, `CURRENTMEDIATYPECHANGED`,
    // and stream ticks reliably yield their first decoded frame.
    for _ in 0..64 {
        let mut flags: u32 = 0;
        let mut sample = None;
        // SAFETY: Synchronous read of one decoded video frame from `reader`.
        if unsafe {
            reader.ReadSample(
                stream_idx,
                0,
                None,
                Some(&mut flags),
                None,
                Some(&mut sample),
            )
        }
        .is_err()
        {
            return None;
        }
        if (flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32) != 0 {
            // SAFETY: Re-queries media type if decoder updated dimensions/alignment on first sample.
            if let Ok(nt) = unsafe { reader.GetCurrentMediaType(stream_idx) } {
                // SAFETY: `nt` is a valid `IMFMediaType` returned by `GetCurrentMediaType`.
                if let Ok(ps) = unsafe { nt.GetUINT64(&MF_MT_FRAME_SIZE) } {
                    let nw = (ps >> 32) as u32;
                    let nh = (ps & 0xFFFF_FFFF) as u32;
                    if nw > 0 && nh > 0 {
                        width = nw.clamp(1, 4096);
                        height = nh.clamp(1, 4096);
                    }
                }
                // SAFETY: `nt` is a valid `IMFMediaType` returned by `GetCurrentMediaType`.
                if let Ok(ns) = unsafe { nt.GetUINT32(&MF_MT_DEFAULT_STRIDE) } {
                    stride = ns as i32;
                }
            }
        }
        if (flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
            return None;
        }
        let Some(sample) = sample else {
            continue;
        };

        let mut rgb = RgbImage::new(width, height);
        let row_bytes = (width as usize) * 4;
        // SAFETY: `sample` is a valid COM `IMFSample` returned by `ReadSample`.
        if let Ok(raw_buf) = unsafe { sample.GetBufferByIndex(0) }
            && let Ok(buf2d) = raw_buf.cast::<IMF2DBuffer>()
        {
            let mut scanline0: *mut u8 = std::ptr::null_mut();
            let mut pitch: i32 = 0;
            // SAFETY: Locks 2D video buffer for read-only pixel extraction; paired with `Unlock2D`.
            if unsafe { buf2d.Lock2D(&mut scanline0, &mut pitch) }.is_ok() && !scanline0.is_null() {
                let copy_bytes = row_bytes.min(pitch.unsigned_abs().max(row_bytes as u32) as usize);
                let dst_stride = (width as usize) * 3;
                let dst_all = rgb.as_mut();
                for y in 0..(height as usize) {
                    // SAFETY: `scanline0` + `y * pitch` addresses row `y` within the locked 2D surface.
                    let row_ptr = unsafe { scanline0.offset((y as isize) * (pitch as isize)) };
                    // SAFETY: Locked row contains at least `copy_bytes` readable bytes.
                    let src_row = unsafe { std::slice::from_raw_parts(row_ptr, copy_bytes) };
                    let dst_row = &mut dst_all[y * dst_stride..(y + 1) * dst_stride];
                    for (sp, dp) in src_row
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .zip(dst_row.as_chunks_mut::<3>().0.iter_mut())
                    {
                        dp[0] = sp[2];
                        dp[1] = sp[1];
                        dp[2] = sp[0];
                    }
                }
                // SAFETY: Paired with `Lock2D` above.
                unsafe {
                    let _ = buf2d.Unlock2D();
                }
                return Some(rgb);
            }
        }

        // SAFETY: Flattens decoded sample into a contiguous buffer for lock/copy.
        let buf = unsafe { sample.ConvertToContiguousBuffer() }.ok()?;
        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut cur_len: u32 = 0;
        // SAFETY: Locks contiguous buffer; paired with `Unlock`.
        if unsafe { buf.Lock(&mut ptr, None, Some(&mut cur_len)) }.is_err() || ptr.is_null() {
            return None;
        }
        // SAFETY: `ptr` is valid for `cur_len` bytes until `Unlock`.
        let src = unsafe { std::slice::from_raw_parts(ptr, cur_len as usize) };
        let abs_stride = stride.unsigned_abs().max(row_bytes as u32) as usize;
        let bottom_up = stride < 0;
        let h = height as usize;
        let dst_stride = (width as usize) * 3;
        let dst_all = rgb.as_mut();
        for y in 0..h {
            let src_y = if bottom_up { h - 1 - y } else { y };
            let src_off = src_y.saturating_mul(abs_stride);
            if src_off + row_bytes > src.len() {
                continue;
            }
            let src_row = &src[src_off..src_off + row_bytes];
            let dst_row = &mut dst_all[y * dst_stride..(y + 1) * dst_stride];
            for (sp, dp) in src_row
                .as_chunks::<4>()
                .0
                .iter()
                .zip(dst_row.as_chunks_mut::<3>().0.iter_mut())
            {
                dp[0] = sp[2];
                dp[1] = sp[1];
                dp[2] = sp[0];
            }
        }
        // SAFETY: Paired with `Lock` above.
        unsafe {
            let _ = buf.Unlock();
        }
        return Some(rgb);
    }
    None
}
