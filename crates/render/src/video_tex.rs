//! Native Windows Media Foundation decoder for embedded MP4 `.tex` video textures
//! (`TEXB0004` with `is_video_mp4 == true`).
//!
//! Uses built-in OS Media Foundation (`IMFSourceReader`) with a D3D11 `IMFDXGIDeviceManager`
//! (`MF_SOURCE_READER_D3D_MANAGER`) running on a dedicated background decode thread per video:
//! - Unlocks true GPU hardware H.264/HEVC video decoding (AMD VCN / Intel QSV / NVIDIA NVDEC).
//! - Decodes directly to native `MFVideoFormat_NV12` (skipping MF's slow CPU color-space DSP
//!   and cutting upload bandwidth by 2.67×), with a tiny GPU `NV12 -> RGBA8` render pass.
//! - Decodes on the GPU that draws the wallpaper and shares each frame with it, so frames never
//!   travel through system memory. Reading them back is only the fallback.
//! - Falls back gracefully to CPU `NV12` or `MFVideoFormat_RGB32` if hardware DXVA is unavailable.
//! - Stays timestamp-locked to `time_sec % duration` across multiple simultaneous 4K video layers
//!   without ever blocking the main render thread (and supports deterministic parallel seeks for
//!   offline single-frame renders like `frame-tools render-scene --time T`).

use std::cell::{Cell, RefCell};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0,
    D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D10::ID3D10Multithread;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_FLAG, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device,
    ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer, IMFAttributes, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFSourceReader,
    MF_LOW_LATENCY, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE,
    MF_MT_SUBTYPE, MF_PD_DURATION, MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
    MF_SOURCE_READER_D3D_MANAGER, MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING,
    MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_SOURCE_READER_MEDIASOURCE,
    MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED, MF_SOURCE_READERF_ENDOFSTREAM, MF_VERSION,
    MFCreateAttributes, MFCreateDXGIDeviceManager, MFCreateMFByteStreamOnStream, MFCreateMediaType,
    MFCreateSourceReaderFromByteStream, MFMediaType_Video, MFSTARTUP_LITE, MFShutdown, MFStartup,
    MFVideoFormat_NV12, MFVideoFormat_RGB32,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize, IStream, STREAM_SEEK_SET,
};
use windows::Win32::UI::Shell::SHCreateMemStream;
use windows::core::{GUID, Interface};

use crate::GpuContext;
use crate::texture::{GpuTexture, reduced_size};
use crate::video_share::{ShareTarget, Shared, SharedFrame, SharedPool};

/// Fullscreen triangle shader converting BT.709 `NV12` (`Y: R8Unorm`, `UV: Rg8Unorm`) -> `Rgba8Unorm`.
const NV12_TO_RGBA_WGSL: &str = r#"
@group(0) @binding(0) var y_tex: texture_2d<f32>;
@group(0) @binding(1) var uv_tex: texture_2d<f32>;
@group(0) @binding(2) var lin_sampler: sampler;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vid: u32) -> VsOut {
    var out: VsOut;
    let x = f32((vid << 1u) & 2u);
    let y = f32(vid & 2u);
    out.pos = vec4<f32>(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
    out.uv = vec2<f32>(x, y);
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    // When the target is smaller than the video, spread four samples over the source pixels each
    // target pixel covers. At the same size all four land on the pixel itself.
    let size = vec2<f32>(textureDimensions(y_tex));
    let covered = max(vec2<f32>(dpdx(in.uv.x), dpdy(in.uv.y)) * size, vec2<f32>(1.0));
    let o = (covered - 1.0) * 0.25 / size;
    let a = in.uv - o;
    let b_ = in.uv + o;
    let y_raw = 0.25 * (textureSample(y_tex, lin_sampler, a).r
        + textureSample(y_tex, lin_sampler, vec2<f32>(b_.x, a.y)).r
        + textureSample(y_tex, lin_sampler, vec2<f32>(a.x, b_.y)).r
        + textureSample(y_tex, lin_sampler, b_).r);
    let uv_raw = 0.25 * (textureSample(uv_tex, lin_sampler, a).rg
        + textureSample(uv_tex, lin_sampler, vec2<f32>(b_.x, a.y)).rg
        + textureSample(uv_tex, lin_sampler, vec2<f32>(a.x, b_.y)).rg
        + textureSample(uv_tex, lin_sampler, b_).rg);
    // BT.709 limited-range studio YCbCr (standard for HD/4K H.264/HEVC).
    let y = max(y_raw - (16.0 / 255.0), 0.0) * 1.16438356;
    let u = uv_raw.x - 0.5;
    let v = uv_raw.y - 0.5;
    let r = clamp(y + 1.79274107 * v, 0.0, 1.0);
    let g = clamp(y - 0.21324861 * u - 0.53290933 * v, 0.0, 1.0);
    let b = clamp(y + 2.11240179 * u, 0.0, 1.0);
    return vec4<f32>(r, g, b, 1.0);
}
"#;

/// How long a video can go unwatched before its decoder is closed.
const IDLE_DECODER: Duration = Duration::from_secs(2);

/// RAII guard for COM + Media Foundation lifetime on a decode worker thread.
struct MfLifetimeGuard {
    com_initialized: bool,
    mf_started: bool,
}

impl MfLifetimeGuard {
    fn init() -> Result<Self, String> {
        // SAFETY: `CoInitializeEx` initializes COM on this worker thread (tolerating `RPC_E_CHANGED_MODE`).
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let com_initialized = hr.is_ok();
        // SAFETY: `MFStartup(MF_VERSION, MFSTARTUP_LITE)` initializes Windows Media Foundation.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }
            .map_err(|e| format!("MFStartup failed: {e}"))?;
        Ok(Self {
            com_initialized,
            mf_started: true,
        })
    }
}

impl Drop for MfLifetimeGuard {
    fn drop(&mut self) {
        if self.mf_started {
            // SAFETY: Paired with `MFStartup` on the same thread/process.
            unsafe {
                let _ = MFShutdown();
            }
        }
        if self.com_initialized {
            // SAFETY: Paired with successful `CoInitializeEx`.
            unsafe {
                CoUninitialize();
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PixelFormat {
    Nv12,
    Rgb32,
}

enum DecodedFrame {
    /// Nothing allocated yet.
    Empty,
    /// Still in GPU memory.
    Shared(SharedFrame),
    Nv12 {
        y: Vec<u8>,
        uv: Vec<u8>,
    },
    Rgba {
        data: Vec<u8>,
        width: u32,
        height: u32,
    },
}

impl DecodedFrame {
    /// Whether this owns buffers worth reusing.
    const fn is_reusable(&self) -> bool {
        matches!(self, Self::Nv12 { .. } | Self::Rgba { .. })
    }
}

struct SharedDecodeSlot {
    target_time_sec: f64,
    sync_request_seq: u64,
    completed_sync_seq: u64,
    latest_frame: Option<DecodedFrame>,
    recycle_frame: Option<DecodedFrame>,
    stop: bool,
}

/// Textures CPU frames are uploaded to.
struct CpuPlanes {
    y_tex: wgpu::Texture,
    uv_tex: wgpu::Texture,
    bind_group: wgpu::BindGroup,
}

struct Nv12GpuBlitter {
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    pipeline: wgpu::RenderPipeline,
    width: u32,
    height: u32,
    /// Created by the first frame that arrives through system memory.
    cpu_planes: RefCell<Option<CpuPlanes>>,
}

impl Nv12GpuBlitter {
    fn new(gpu: &GpuContext, width: u32, height: u32) -> Self {
        let device = gpu.device();
        let w = width.max(2);
        let h = height.max(2);
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("vidtex-nv12-sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            ..Default::default()
        });

        let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("vidtex-nv12-bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("vidtex-nv12-shader"),
            source: wgpu::ShaderSource::Wgsl(NV12_TO_RGBA_WGSL.into()),
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("vidtex-nv12-layout"),
            bind_group_layouts: &[Some(&bgl)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("vidtex-nv12-pipeline"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    blend: Some(wgpu::BlendState::REPLACE),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        Self {
            layout: bgl,
            sampler,
            pipeline,
            width: w,
            height: h,
            cpu_planes: RefCell::new(None),
        }
    }

    fn bind(
        &self,
        gpu: &GpuContext,
        y: &wgpu::TextureView,
        uv: &wgpu::TextureView,
    ) -> wgpu::BindGroup {
        gpu.device().create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("vidtex-nv12-bg"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(y),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(uv),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
            ],
        })
    }

    fn create_cpu_planes(&self, gpu: &GpuContext) -> CpuPlanes {
        let plane = |label, format, width, height| {
            gpu.device().create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
                texture_binding_view_dimension: None,
            })
        };
        let y_tex = plane(
            "vidtex-nv12-y",
            wgpu::TextureFormat::R8Unorm,
            self.width,
            self.height,
        );
        let uv_tex = plane(
            "vidtex-nv12-uv",
            wgpu::TextureFormat::Rg8Unorm,
            self.width.div_ceil(2),
            self.height.div_ceil(2),
        );
        let bind_group = self.bind(
            gpu,
            &y_tex.create_view(&wgpu::TextureViewDescriptor::default()),
            &uv_tex.create_view(&wgpu::TextureViewDescriptor::default()),
        );
        CpuPlanes {
            y_tex,
            uv_tex,
            bind_group,
        }
    }

    fn upload_and_blit(
        &self,
        gpu: &GpuContext,
        encoder: &mut wgpu::CommandEncoder,
        target: &GpuTexture,
        y: &[u8],
        uv: &[u8],
    ) {
        let w = self.width;
        let h = self.height;
        let uv_w = w.div_ceil(2);
        let uv_h = h.div_ceil(2);
        let y_need = (w as usize) * (h as usize);
        let uv_need = (uv_w as usize) * (uv_h as usize) * 2;
        if y.len() < y_need || uv.len() < uv_need {
            return;
        }
        let mut planes = self.cpu_planes.borrow_mut();
        let planes = planes.get_or_insert_with(|| self.create_cpu_planes(gpu));
        gpu.queue().write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &planes.y_tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &y[..y_need],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(w),
                rows_per_image: Some(h),
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        gpu.queue().write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &planes.uv_tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &uv[..uv_need],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(uv_w * 2),
                rows_per_image: Some(uv_h),
            },
            wgpu::Extent3d {
                width: uv_w,
                height: uv_h,
                depth_or_array_layers: 1,
            },
        );
        self.draw(encoder, target, &planes.bind_group);
    }

    fn draw(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        target: &GpuTexture,
        bind_group: &wgpu::BindGroup,
    ) {
        // SAFETY: Fullscreen triangle covers 100% of `target.view` with `BlendState::REPLACE`.
        let load = wgpu::LoadOp::DontCare(unsafe { wgpu::LoadOpDontCare::enabled() });
        let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("vidtex-nv12-to-rgba"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &target.view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            occlusion_query_set: None,
            timestamp_writes: None,
            multiview_mask: None,
        });
        rpass.set_pipeline(&self.pipeline);
        rpass.set_bind_group(0, bind_group, &[]);
        rpass.draw(0..3, 0..1);
    }
}

/// Looping in-memory MP4 video texture decoder backed by an async DXVA/D3D11 Media Foundation
/// worker thread and GPU `NV12 -> RGBA8` conversion.
pub struct VideoTexturePlayer {
    width: u32,
    height: u32,
    shared: Arc<(Mutex<SharedDecodeSlot>, Condvar)>,
    worker: Option<JoinHandle<()>>,
    nv12_blitter: Option<Nv12GpuBlitter>,
    has_presented_frame: Cell<bool>,
    pending_sync_req: Cell<Option<u64>>,
}

impl Drop for VideoTexturePlayer {
    fn drop(&mut self) {
        {
            let mut slot = self
                .shared
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            slot.stop = true;
            self.shared.1.notify_all();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

impl VideoTexturePlayer {
    /// Spawns a background Media Foundation decoder over `mp4_bytes`, decodes the initial frame,
    /// and uploads it into a newly created [`GpuTexture`] ready for rendering. The texture is
    /// reduced to `max_dim` on its longest side, like still images.
    pub fn from_mp4_bytes(
        gpu: &GpuContext,
        mp4_bytes: &[u8],
        flags_raw: u32,
        label: &str,
        max_dim: Option<u32>,
    ) -> Result<(Self, GpuTexture), String> {
        if mp4_bytes.len() < 16 {
            return Err("MP4 buffer too small".to_string());
        }
        let owned_mp4 = mp4_bytes.to_vec();
        let shared = Arc::new((
            Mutex::new(SharedDecodeSlot {
                target_time_sec: 0.0,
                sync_request_seq: 0,
                completed_sync_seq: 0,
                latest_frame: None,
                recycle_frame: None,
                stop: false,
            }),
            Condvar::new(),
        ));

        let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<
            Result<(u32, u32, PixelFormat, DecodedFrame), String>,
        >(1);
        let worker_shared = Arc::clone(&shared);
        let share_target = ShareTarget::new(gpu);
        let output_dim = max_dim;
        let worker = thread::Builder::new()
            .name("frame-vidtex-dec".to_string())
            .spawn(move || {
                run_decode_worker(owned_mp4, share_target, output_dim, worker_shared, init_tx);
            })
            .map_err(|e| format!("spawn video texture decode thread failed: {e}"))?;

        let init_res = init_rx
            .recv()
            .map_err(|_| "video texture decode worker exited during init".to_string())?;
        let (width, height, pix_fmt, first_frame) = match init_res {
            Ok(v) => v,
            Err(e) => {
                let _ = worker.join();
                return Err(e);
            }
        };

        // RGB frames are copied as they are, so they need a target of the same size.
        let max_dim = max_dim.filter(|_| pix_fmt == PixelFormat::Nv12);
        let gpu_tex = GpuTexture::video_target(gpu, width, height, flags_raw, label, max_dim);
        let nv12_blitter = if pix_fmt == PixelFormat::Nv12 {
            Some(Nv12GpuBlitter::new(gpu, width, height))
        } else {
            None
        };

        let player = Self {
            width,
            height,
            shared,
            worker: Some(worker),
            nv12_blitter,
            has_presented_frame: Cell::new(false),
            pending_sync_req: Cell::new(None),
        };

        // Upload the initial frame immediately so frame 0 is valid before the first draw.
        let mut enc = gpu
            .device()
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("vidtex-init-upload"),
            });
        player.upload_frame(gpu, &mut enc, &gpu_tex, first_frame);
        gpu.queue().submit(std::iter::once(enc.finish()));

        Ok((player, gpu_tex))
    }

    /// Video frame width in pixels.
    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Video frame height in pixels.
    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Whether [`Self::request_time`] was called before.
    #[must_use]
    pub const fn has_started(&self) -> bool {
        self.has_presented_frame.get()
    }

    /// Wakes this video's background worker with the latest `time_sec` (non-blocking) so
    /// multiple video layers seek and decode in parallel before [`Self::upload_ready`].
    pub fn request_time(&self, time_sec: f32) {
        let first_call = !self.has_presented_frame.replace(true);
        let want_sync_seek = first_call && time_sec > 0.25;
        let mut slot = self
            .shared
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slot.target_time_sec = f64::from(time_sec.max(0.0));
        if want_sync_seek {
            let req = slot.sync_request_seq.wrapping_add(1);
            slot.sync_request_seq = req;
            self.pending_sync_req.set(Some(req));
        } else {
            self.pending_sync_req.set(None);
        }
        self.shared.1.notify_all();
    }

    /// Uploads the latest decoded frame (if ready) into `target` using `encoder` — never blocking
    /// live playback (only waits for deterministic offline jumps requested by [`Self::request_time`]).
    pub fn upload_ready(
        &self,
        gpu: &GpuContext,
        encoder: &mut wgpu::CommandEncoder,
        target: &GpuTexture,
    ) {
        let sync_req = self.pending_sync_req.take();
        let frame_to_upload = {
            let mut slot = self
                .shared
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(req) = sync_req {
                let deadline = Instant::now() + Duration::from_millis(2500);
                while slot.completed_sync_seq != req && !slot.stop {
                    let rem = deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        break;
                    }
                    let (guard, timeout) = self
                        .shared
                        .1
                        .wait_timeout(slot, rem)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    slot = guard;
                    if timeout.timed_out() {
                        break;
                    }
                }
            }
            slot.latest_frame.take()
        };

        if let Some(frame) = frame_to_upload {
            self.upload_frame(gpu, encoder, target, frame);
        }
    }

    fn upload_frame(
        &self,
        gpu: &GpuContext,
        encoder: &mut wgpu::CommandEncoder,
        target: &GpuTexture,
        frame: DecodedFrame,
    ) {
        let frame = match frame {
            DecodedFrame::Shared(shared) => {
                copy_shared_frame(encoder, target, shared);
                return;
            }
            other => other,
        };
        match &frame {
            DecodedFrame::Empty | DecodedFrame::Shared(_) => return,
            DecodedFrame::Nv12 { y, uv } => {
                if let Some(blitter) = &self.nv12_blitter {
                    blitter.upload_and_blit(gpu, encoder, target, y, uv);
                }
            }
            DecodedFrame::Rgba {
                data,
                width,
                height,
            } => {
                let expected = (*width as usize) * (*height as usize) * 4;
                if data.len() >= expected {
                    gpu.queue().write_texture(
                        wgpu::TexelCopyTextureInfo {
                            texture: &target.texture,
                            mip_level: 0,
                            origin: wgpu::Origin3d::ZERO,
                            aspect: wgpu::TextureAspect::All,
                        },
                        &data[..expected],
                        wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(*width * 4),
                            rows_per_image: Some(*height),
                        },
                        wgpu::Extent3d {
                            width: *width,
                            height: *height,
                            depth_or_array_layers: 1,
                        },
                    );
                }
            }
        }
        // Return buffer to worker for zero-allocation reuse.
        let mut slot = self
            .shared
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slot.recycle_frame = Some(frame);
    }
}

/// Copies a frame the decoder left in GPU memory; it already has the size of `target`.
fn copy_shared_frame(encoder: &mut wgpu::CommandEncoder, target: &GpuTexture, frame: SharedFrame) {
    encoder.copy_texture_to_texture(
        frame.texture.as_image_copy(),
        target.texture.as_image_copy(),
        target.texture.size(),
    );
    // D3D11 expects the texture back in the COMMON state, which `wgpu` calls PRESENT.
    encoder.transition_resources(
        std::iter::empty(),
        std::iter::once(wgpu::TextureTransition {
            texture: &frame.texture,
            selector: None,
            state: wgpu::TextureUses::PRESENT,
        }),
    );
    // The decoder may write to this slot again once the GPU is done reading it.
    encoder.on_submitted_work_done(move || drop(frame));
}

struct D3d11HwDecode {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    _dxgi_mgr: IMFDXGIDeviceManager,
    staging: Option<(ID3D11Texture2D, u32, u32)>,
}

impl D3d11HwDecode {
    /// Uses the adapter that draws the wallpaper when it is known. The system default can be
    /// another GPU, and then every frame has to cross between the two.
    fn try_create(target: Option<&ShareTarget>) -> Option<(Self, IMFDXGIDeviceManager)> {
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let adapter = target.and_then(ShareTarget::adapter);
        let driver_type = if adapter.is_some() {
            D3D_DRIVER_TYPE_UNKNOWN
        } else {
            D3D_DRIVER_TYPE_HARDWARE
        };
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        // SAFETY: Creates a hardware D3D11 device with video decode support for DXVA.
        unsafe {
            D3D11CreateDevice(
                adapter.as_ref(),
                driver_type,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .ok()?;
        }
        let device = device?;
        let context = context?;
        if let Ok(mt) = device.cast::<ID3D10Multithread>() {
            // SAFETY: Enables thread-safe D3D11 device access required by Media Foundation DXVA.
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }
        let mut reset_token = 0u32;
        let mut mgr: Option<IMFDXGIDeviceManager> = None;
        // SAFETY: Allocates an `IMFDXGIDeviceManager` bound to our D3D11 video device.
        unsafe {
            MFCreateDXGIDeviceManager(&mut reset_token, &mut mgr).ok()?;
        }
        let mgr = mgr?;
        // SAFETY: Binds `device` to `mgr` with its matching `reset_token`.
        unsafe {
            mgr.ResetDevice(&device, reset_token).ok()?;
        }
        Some((
            Self {
                device,
                context,
                _dxgi_mgr: mgr.clone(),
                staging: None,
            },
            mgr,
        ))
    }

    /// Decoder texture and subresource behind an `IMFDXGIBuffer`.
    fn surface(dxgi_buf: &IMFDXGIBuffer) -> Option<(ID3D11Texture2D, u32)> {
        let mut raw_tex: *mut core::ffi::c_void = std::ptr::null_mut();
        // SAFETY: Queries the underlying D3D11 NV12 `ID3D11Texture2D` from `IMFDXGIBuffer`;
        // on `Ok`, `raw_tex` holds an owned COM reference transferred into `ID3D11Texture2D::from_raw`.
        if unsafe { dxgi_buf.GetResource(&ID3D11Texture2D::IID, &mut raw_tex) }.is_err()
            || raw_tex.is_null()
        {
            return None;
        }
        // SAFETY: `GetResource` succeeded with `ID3D11Texture2D::IID` and returned a non-null owned COM pointer.
        let gpu_tex = unsafe { ID3D11Texture2D::from_raw(raw_tex) };
        // SAFETY: Valid `IMFDXGIBuffer` subresource index.
        let subresource = unsafe { dxgi_buf.GetSubresourceIndex() }.unwrap_or(0);
        Some((gpu_tex, subresource))
    }

    /// Reads a GPU-decoded NV12 `IMFDXGIBuffer` via a reusable D3D11 staging texture.
    fn copy_dxgi_nv12(
        &mut self,
        dxgi_buf: &IMFDXGIBuffer,
        vis_w: u32,
        vis_h: u32,
        dst_y: &mut [u8],
        dst_uv: &mut [u8],
    ) -> bool {
        let Some((gpu_tex, subresource)) = Self::surface(dxgi_buf) else {
            return false;
        };
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: Queries dimensions and format of the hardware-decoded surface.
        unsafe {
            gpu_tex.GetDesc(&mut desc);
        }
        let surf_w = desc.Width;
        let surf_h = desc.Height;
        if surf_w < vis_w || surf_h < vis_h {
            return false;
        }

        let need_new = self
            .staging
            .as_ref()
            .is_none_or(|(_, sw, sh)| *sw != surf_w || *sh != surf_h);
        if need_new {
            let st_desc = D3D11_TEXTURE2D_DESC {
                Width: surf_w,
                Height: surf_h,
                MipLevels: 1,
                ArraySize: 1,
                Format: desc.Format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: D3D11_BIND_FLAG(0).0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut st_tex: Option<ID3D11Texture2D> = None;
            // SAFETY: Allocates a CPU-readable staging texture matching the hardware NV12 surface.
            if unsafe {
                self.device
                    .CreateTexture2D(&st_desc, None, Some(&mut st_tex))
            }
            .is_err()
            {
                return false;
            }
            let Some(st_tex) = st_tex else {
                return false;
            };
            self.staging = Some((st_tex, surf_w, surf_h));
        }

        let Some((staging, _, _)) = &self.staging else {
            return false;
        };
        // SAFETY: Copies the decoded NV12 array slice to our single-slice staging texture.
        unsafe {
            self.context
                .CopySubresourceRegion(staging, 0, 0, 0, 0, &gpu_tex, subresource, None);
        }
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: Maps staging texture for CPU read; paired with `Unmap`.
        if unsafe {
            self.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
        }
        .is_err()
            || mapped.pData.is_null()
        {
            return false;
        }
        let ok = copy_nv12_from_2d(
            mapped.pData.cast::<u8>(),
            mapped.RowPitch as i32,
            surf_h,
            vis_w,
            vis_h,
            dst_y,
            dst_uv,
        );
        // SAFETY: Paired with `Map` above.
        unsafe {
            self.context.Unmap(staging, 0);
        }
        ok
    }
}

struct MfStream {
    reader: IMFSourceReader,
    /// Frames shared with the renderer; `None` once sharing turns out not to work.
    pool: Option<SharedPool>,
    d3d11: Option<D3d11HwDecode>,
    pix_fmt: PixelFormat,
    width: u32,
    height: u32,
    stride: i32,
    frame_duration: f64,
    duration_sec: f64,
    last_pts_sec: f64,
}

/// The MP4 file in memory, from which the decoder can be opened again.
struct Mp4Source {
    stream: IStream,
    target: Option<ShareTarget>,
    max_dim: Option<u32>,
    _mf: MfLifetimeGuard,
}

impl Mp4Source {
    fn new(
        mp4_bytes: &[u8],
        target: Option<ShareTarget>,
        max_dim: Option<u32>,
    ) -> Result<Self, String> {
        let mf = MfLifetimeGuard::init()?;
        // SAFETY: `SHCreateMemStream` copies `mp4_bytes` into a COM-refcounted memory `IStream`.
        let stream = unsafe { SHCreateMemStream(Some(mp4_bytes)) }
            .ok_or_else(|| "SHCreateMemStream returned null".to_string())?;
        Ok(Self {
            stream,
            target,
            max_dim,
            _mf: mf,
        })
    }
}

impl MfStream {
    fn open(source: &Mp4Source) -> Result<Self, String> {
        let Mp4Source {
            stream,
            target,
            max_dim,
            ..
        } = source;
        let (target, max_dim) = (target.clone(), *max_dim);
        // SAFETY: `stream` is a valid COM `IStream`; an earlier decoder may have left it at the end.
        let byte_stream = unsafe {
            stream
                .Seek(0, STREAM_SEEK_SET, None)
                .map_err(|e| format!("rewinding the video failed: {e}"))?;
            MFCreateMFByteStreamOnStream(stream)
        }
        .map_err(|e| format!("MFCreateMFByteStreamOnStream failed: {e}"))?;

        let stream_idx = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

        // 1. Best path: DXVA hardware H.264/HEVC via D3D11 `IMFDXGIDeviceManager` -> native NV12.
        // 2. Fallback: CPU Media Foundation -> native NV12 (still skips RGB32 color converter).
        // 3. Last resort: CPU Media Foundation + video processing -> RGB32.
        let mut d3d11_opt: Option<D3d11HwDecode> = None;
        let (reader, pix_fmt) = if let Some((hw, mgr)) = D3d11HwDecode::try_create(target.as_ref())
            && let Ok(r) = create_reader_with_format(
                &byte_stream,
                stream_idx,
                &MFVideoFormat_NV12,
                false,
                Some(&mgr),
            ) {
            d3d11_opt = Some(hw);
            (r, PixelFormat::Nv12)
        } else if let Ok(r) =
            create_reader_with_format(&byte_stream, stream_idx, &MFVideoFormat_NV12, false, None)
        {
            (r, PixelFormat::Nv12)
        } else {
            let r = create_reader_with_format(
                &byte_stream,
                stream_idx,
                &MFVideoFormat_RGB32,
                true,
                None,
            )?;
            (r, PixelFormat::Rgb32)
        };

        // SAFETY: Queries resolved output frame size from the configured `IMFMediaType`.
        let cur_type = unsafe { reader.GetCurrentMediaType(stream_idx) }
            .map_err(|e| format!("GetCurrentMediaType failed: {e}"))?;
        // SAFETY: `cur_type` is a valid COM `IMFMediaType` queried above.
        let packed_size = unsafe { cur_type.GetUINT64(&MF_MT_FRAME_SIZE) }
            .map_err(|e| format!("GetUINT64(FRAME_SIZE) failed: {e}"))?;
        let width = ((packed_size >> 32) as u32).clamp(2, 4096);
        let height = ((packed_size & 0xFFFF_FFFF) as u32).clamp(2, 4096);

        let default_stride = match pix_fmt {
            PixelFormat::Nv12 => width as i32,
            PixelFormat::Rgb32 => (width * 4) as i32,
        };
        // SAFETY: `cur_type` is a valid COM `IMFMediaType`.
        let stride = unsafe { cur_type.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
            .map(|v| v as i32)
            .unwrap_or(default_stride);

        // SAFETY: `cur_type` is a valid COM `IMFMediaType`; missing frame rate falls back to 30 FPS.
        let frame_duration = unsafe { cur_type.GetUINT64(&MF_MT_FRAME_RATE) }
            .ok()
            .and_then(|packed| {
                let num = (packed >> 32) as u32;
                let den = (packed & 0xFFFF_FFFF) as u32;
                if num > 0 && den > 0 {
                    Some((f64::from(den) / f64::from(num)).clamp(1.0 / 120.0, 0.5))
                } else {
                    None
                }
            })
            .unwrap_or(1.0 / 30.0);

        let duration_sec = query_duration_sec(&reader).unwrap_or(0.0);

        let pool = d3d11_opt.as_ref().zip(target).and_then(|(hw, t)| {
            let output = reduced_size(width, height, max_dim);
            SharedPool::new(t, &hw.device, &hw.context, (width, height), output)
        });

        Ok(Self {
            reader,
            pool,
            d3d11: d3d11_opt,
            pix_fmt,
            width,
            height,
            stride,
            frame_duration,
            duration_sec,
            last_pts_sec: -1.0,
        })
    }

    fn seek_to(&mut self, sec: f64) {
        let hns = (sec.max(0.0) * 10_000_000.0).round() as i64;
        let pos = PROPVARIANT::from(hns);
        let guid_null = GUID::zeroed();
        // SAFETY: Seeks `IMFSourceReader` to `hns` (100-nanosecond ticks).
        if unsafe { self.reader.SetCurrentPosition(&guid_null, &pos) }.is_ok() {
            self.last_pts_sec = -1.0;
        }
    }

    fn alloc_frame(&self) -> DecodedFrame {
        match self.pix_fmt {
            PixelFormat::Nv12 => {
                let w = self.width as usize;
                let h = self.height as usize;
                let uv_w = self.width.div_ceil(2) as usize;
                let uv_h = self.height.div_ceil(2) as usize;
                DecodedFrame::Nv12 {
                    y: vec![0u8; w * h],
                    uv: vec![128u8; uv_w * uv_h * 2],
                }
            }
            PixelFormat::Rgb32 => DecodedFrame::Rgba {
                data: vec![0u8; (self.width as usize) * (self.height as usize) * 4],
                width: self.width,
                height: self.height,
            },
        }
    }

    /// Reads and advances samples until the stream reaches at least `target_sec`, copying pixel
    /// data ONLY for the final displayed sample (discarding intermediate catch-up samples cheaply).
    fn decode_at_or_after(
        &mut self,
        target_sec: f64,
        max_steps: usize,
        dst: &mut DecodedFrame,
    ) -> bool {
        let stream_idx = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        let target_mod = wrap_loop_time(target_sec, self.duration_sec);

        // Seek directly if looping backwards or jumping significantly ahead.
        let need_seek = (self.last_pts_sec >= 0.0
            && (target_mod + self.frame_duration * 2.0 < self.last_pts_sec
                || target_mod - self.last_pts_sec > 1.5))
            || (self.last_pts_sec < 0.0 && target_mod > 0.25);
        if need_seek {
            self.seek_to(target_mod);
        }

        let mut rewound = false;
        let mut last_valid_sample = None;
        let mut last_valid_pts = self.last_pts_sec;

        for _step in 0..max_steps {
            let mut flags = 0u32;
            let mut ts_hns = 0i64;
            let mut sample = None;
            // SAFETY: Synchronous `ReadSample` on this worker thread with valid output pointers.
            if unsafe {
                self.reader.ReadSample(
                    stream_idx,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut ts_hns),
                    Some(&mut sample),
                )
            }
            .is_err()
            {
                break;
            }
            if (flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32) != 0 {
                // SAFETY: Re-queries stride after H.264/HEVC decoder negotiates padded surface pitch.
                if let Ok(cur_type) = unsafe { self.reader.GetCurrentMediaType(stream_idx) } {
                    // SAFETY: `cur_type` is a valid COM `IMFMediaType` returned above.
                    if let Ok(new_stride) = unsafe { cur_type.GetUINT32(&MF_MT_DEFAULT_STRIDE) } {
                        self.stride = new_stride as i32;
                    }
                }
            }
            if (flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
                if self.duration_sec <= 0.0 && self.last_pts_sec > 0.0 {
                    self.duration_sec = self.last_pts_sec + self.frame_duration;
                }
                if !rewound {
                    rewound = true;
                    self.seek_to(0.0);
                    if last_valid_sample.is_some() {
                        break;
                    }
                    continue;
                }
                break;
            }
            let Some(s) = sample else {
                continue;
            };
            let pts_sec = (ts_hns as f64) / 10_000_000.0;
            last_valid_pts = pts_sec;
            last_valid_sample = Some(s);
            if pts_sec + self.frame_duration * 0.5 >= target_mod {
                break;
            }
        }

        let Some(sample) = last_valid_sample else {
            return false;
        };
        self.last_pts_sec = last_valid_pts;
        if let Some(pool) = &mut self.pool {
            // SAFETY: `sample` is a valid COM `IMFSample` returned by `ReadSample`.
            let surface = unsafe { sample.GetBufferByIndex(0) }
                .and_then(|b| b.cast::<IMFDXGIBuffer>())
                .ok()
                .and_then(|b| D3d11HwDecode::surface(&b));
            match surface.map(|(tex, sub)| pool.share(&tex, sub)) {
                Some(Shared::Frame(frame)) => {
                    *dst = DecodedFrame::Shared(frame);
                    return true;
                }
                Some(Shared::Full) => return false,
                Some(Shared::Unsupported) | None => {
                    tracing::info!("video frames cannot be shared with the renderer; copying them");
                    self.pool = None;
                }
            }
        }
        if !dst.is_reusable() {
            *dst = self.alloc_frame();
        }
        extract_sample_pixels(
            &sample,
            self.d3d11.as_mut(),
            self.pix_fmt,
            self.width,
            self.height,
            self.stride,
            dst,
        )
    }
}

fn create_reader_with_format(
    byte_stream: &windows::Win32::Media::MediaFoundation::IMFByteStream,
    stream_idx: u32,
    subtype: &GUID,
    enable_video_processing: bool,
    dxgi_mgr: Option<&IMFDXGIDeviceManager>,
) -> Result<IMFSourceReader, String> {
    let mut attrs: Option<IMFAttributes> = None;
    // SAFETY: Allocates an `IMFAttributes` container for source reader flags.
    unsafe { MFCreateAttributes(&mut attrs, 4) }
        .map_err(|e| format!("MFCreateAttributes failed: {e}"))?;
    let attrs = attrs.ok_or_else(|| "MFCreateAttributes returned None".to_string())?;
    // SAFETY: Enables DXVA hardware H.264/HEVC decoding when a D3D11 device manager is bound.
    unsafe {
        if let Some(mgr) = dxgi_mgr {
            attrs
                .SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, mgr)
                .map_err(|e| format!("SetUnknown(D3D_MANAGER) failed: {e}"))?;
        }
        let _ = attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1);
        let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
        if enable_video_processing {
            attrs
                .SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)
                .map_err(|e| format!("SetUINT32(ENABLE_VIDEO_PROCESSING) failed: {e}"))?;
        }
    }

    // SAFETY: Creates `IMFSourceReader` over the in-memory MP4 byte stream.
    let reader = unsafe { MFCreateSourceReaderFromByteStream(byte_stream, &attrs) }
        .map_err(|e| format!("MFCreateSourceReaderFromByteStream failed: {e}"))?;

    // SAFETY: Configures output type to requested uncompressed subtype (`NV12` or `RGB32`).
    let out_type =
        unsafe { MFCreateMediaType() }.map_err(|e| format!("MFCreateMediaType failed: {e}"))?;
    // SAFETY: Sets major type to Video and subtype to `subtype`.
    unsafe {
        out_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| format!("SetGUID(MAJOR_TYPE) failed: {e}"))?;
        out_type
            .SetGUID(&MF_MT_SUBTYPE, subtype)
            .map_err(|e| format!("SetGUID(SUBTYPE) failed: {e}"))?;
        reader
            .SetCurrentMediaType(stream_idx, None, &out_type)
            .map_err(|e| format!("SetCurrentMediaType failed: {e}"))?;
    }
    Ok(reader)
}

fn query_duration_sec(reader: &IMFSourceReader) -> Option<f64> {
    // SAFETY: Queries `MF_PD_DURATION` (u64 100ns ticks) from the media source presentation descriptor.
    let prop = unsafe {
        reader
            .GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)
            .ok()?
    };
    let hns = u64::try_from(&prop).ok()?;
    if hns == 0 {
        None
    } else {
        Some((hns as f64) / 10_000_000.0)
    }
}

fn run_decode_worker(
    mp4_bytes: Vec<u8>,
    share_target: Option<ShareTarget>,
    max_dim: Option<u32>,
    shared: Arc<(Mutex<SharedDecodeSlot>, Condvar)>,
    init_tx: std::sync::mpsc::SyncSender<Result<(u32, u32, PixelFormat, DecodedFrame), String>>,
) {
    let opened = Mp4Source::new(&mp4_bytes, share_target, max_dim)
        .and_then(|source| MfStream::open(&source).map(|stream| (source, stream)));
    // `SHCreateMemStream` made its own copy.
    drop(mp4_bytes);
    // `decoder` is declared after `source` so it is released before `MFShutdown`.
    let (source, mut stream) = match opened {
        Ok(v) => v,
        Err(e) => {
            let _ = init_tx.send(Err(e));
            return;
        }
    };

    let mut first_frame = DecodedFrame::Empty;
    let _ = stream.decode_at_or_after(0.0, 12, &mut first_frame);
    // The renderer builds its target and blitter for this format.
    let pix_fmt = stream.pix_fmt;
    let _ = init_tx.send(Ok((
        stream.width,
        stream.height,
        stream.pix_fmt,
        first_frame,
    )));

    let mut last_handled_sync = 0u64;
    let frame_duration = stream.frame_duration;
    let mut next_target_wake = frame_duration;
    let mut decoder = Some(stream);
    let mut last_used = Instant::now();

    loop {
        let (target_time, pending_sync, recycled) = {
            let mut slot = shared
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            loop {
                if slot.stop {
                    return;
                }
                let need_sync = slot.sync_request_seq != last_handled_sync;
                let time_advanced = slot.target_time_sec + 1e-4 >= next_target_wake
                    || slot.target_time_sec + frame_duration * 2.0 < next_target_wake;
                if need_sync || time_advanced {
                    let rec = slot.recycle_frame.take();
                    break (
                        slot.target_time_sec,
                        need_sync.then_some(slot.sync_request_seq),
                        rec,
                    );
                }
                let (guard, _) = shared
                    .1
                    .wait_timeout(slot, Duration::from_millis(250))
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                slot = guard;
                // Nobody is watching: free the decoder, which holds hundreds of MB for a 4K video.
                if last_used.elapsed() > IDLE_DECODER {
                    decoder = None;
                }
            }
        };
        last_used = Instant::now();
        if decoder.is_none() {
            decoder = MfStream::open(&source)
                .inspect_err(|e| tracing::warn!("reopening a video texture failed: {e}"))
                .ok()
                // Another format does not fit the target; the last frame stays instead.
                .filter(|reopened| reopened.pix_fmt == pix_fmt);
        }
        let Some(stream) = decoder.as_mut() else {
            next_target_wake = target_time + 1.0;
            // Answer a pending seek, or the loop would retry without waiting.
            if let Some(seq) = pending_sync {
                last_handled_sync = seq;
                shared
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .completed_sync_seq = seq;
                shared.1.notify_all();
            }
            continue;
        };

        let mut frame = recycled.unwrap_or(DecodedFrame::Empty);
        // Offline single-frame seeks can span a full 250-frame H.264 GOP; live playback steps <= 30.
        let max_steps = if pending_sync.is_some() { 300 } else { 30 };
        let ok = stream.decode_at_or_after(target_time, max_steps, &mut frame);
        next_target_wake = target_time + frame_duration * 0.9;

        let mut slot = shared
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if ok {
            if let Some(old) = slot.latest_frame.replace(frame)
                && old.is_reusable()
                && slot.recycle_frame.is_none()
            {
                slot.recycle_frame = Some(old);
            }
        } else if frame.is_reusable() && slot.recycle_frame.is_none() {
            slot.recycle_frame = Some(frame);
        }
        if let Some(seq) = pending_sync {
            last_handled_sync = seq;
            slot.completed_sync_seq = seq;
            shared.1.notify_all();
        }
    }
}

fn extract_sample_pixels(
    sample: &windows::Win32::Media::MediaFoundation::IMFSample,
    d3d11: Option<&mut D3d11HwDecode>,
    pix_fmt: PixelFormat,
    width: u32,
    height: u32,
    stride: i32,
    dst: &mut DecodedFrame,
) -> bool {
    // 1. Hardware DXVA D3D11 NV12 surface (`IMFDXGIBuffer`) -> reusable staging texture readback.
    // SAFETY: `sample` is a valid COM `IMFSample` returned by `ReadSample`.
    if let Ok(raw_buf) = unsafe { sample.GetBufferByIndex(0) } {
        if pix_fmt == PixelFormat::Nv12
            && let Some(hw) = d3d11
            && let DecodedFrame::Nv12 { y, uv } = &mut *dst
            && let Ok(dxgi_buf) = raw_buf.cast::<IMFDXGIBuffer>()
            && hw.copy_dxgi_nv12(&dxgi_buf, width, height, y, uv)
        {
            return true;
        }
        // 2. Native pitched `IMF2DBuffer::Lock2D`.
        if let Ok(buf2d) = raw_buf.cast::<IMF2DBuffer>() {
            let mut scanline0: *mut u8 = std::ptr::null_mut();
            let mut pitch: i32 = 0;
            // SAFETY: Locks 2D video surface read-only; paired with `Unlock2D`.
            if unsafe { buf2d.Lock2D(&mut scanline0, &mut pitch) }.is_ok() && !scanline0.is_null() {
                let copied = match (pix_fmt, &mut *dst) {
                    (PixelFormat::Nv12, DecodedFrame::Nv12 { y, uv }) => {
                        copy_nv12_from_2d(scanline0, pitch, height, width, height, y, uv)
                    }
                    (PixelFormat::Rgb32, DecodedFrame::Rgba { data, .. }) => {
                        copy_bgrx_from_2d(scanline0, pitch, width, height, data);
                        true
                    }
                    _ => false,
                };
                // SAFETY: Paired with `Lock2D` above.
                unsafe {
                    let _ = buf2d.Unlock2D();
                }
                if copied {
                    return true;
                }
            }
        }
    }

    // 3. Fallback: contiguous lock.
    // SAFETY: Flattens the decoded frame into a contiguous buffer for lock/copy.
    let Ok(buf) = (unsafe { sample.ConvertToContiguousBuffer() }) else {
        return false;
    };
    let mut ptr: *mut u8 = std::ptr::null_mut();
    let mut cur_len = 0u32;
    // SAFETY: Locks contiguous buffer read-only; paired with `Unlock`.
    if unsafe { buf.Lock(&mut ptr, None, Some(&mut cur_len)) }.is_err() || ptr.is_null() {
        return false;
    }
    // SAFETY: `ptr` is valid for `cur_len` bytes until `buf.Unlock()`.
    let src = unsafe { std::slice::from_raw_parts(ptr, cur_len as usize) };
    let ok = match (pix_fmt, dst) {
        (PixelFormat::Nv12, DecodedFrame::Nv12 { y, uv }) => {
            copy_nv12_contiguous(src, width, height, stride, y, uv)
        }
        (PixelFormat::Rgb32, DecodedFrame::Rgba { data, .. }) => {
            copy_bgrx_to_rgba(src, width, height, stride, data);
            true
        }
        _ => false,
    };
    // SAFETY: Releases the lock acquired above.
    unsafe {
        let _ = buf.Unlock();
    }
    ok
}

fn copy_nv12_from_2d(
    scanline0: *const u8,
    pitch: i32,
    surface_height: u32,
    width: u32,
    height: u32,
    dst_y: &mut [u8],
    dst_uv: &mut [u8],
) -> bool {
    if pitch <= 0 || surface_height < height {
        return false;
    }
    let w = width as usize;
    let h = height as usize;
    let sh = surface_height as usize;
    let uv_w_bytes = (width.div_ceil(2) as usize) * 2;
    let uv_h = height.div_ceil(2) as usize;
    let p = pitch as usize;
    if p < w || dst_y.len() < w * h || dst_uv.len() < uv_w_bytes * uv_h {
        return false;
    }

    if p == w {
        // SAFETY: Locked NV12 2D surface has `h` visible Y rows (`p == w`).
        let y_src = unsafe { std::slice::from_raw_parts(scanline0, w * h) };
        dst_y[..w * h].copy_from_slice(y_src);
        // SAFETY: UV plane starts right after the full padded `surface_height` luma rows (`sh * p`).
        let uv_ptr = unsafe { scanline0.add(p * sh) };
        // SAFETY: UV plane holds `uv_h` visible rows of `uv_w_bytes` bytes (`p == w >= uv_w_bytes`).
        let uv_src = unsafe { std::slice::from_raw_parts(uv_ptr, uv_w_bytes * uv_h) };
        dst_uv[..uv_w_bytes * uv_h].copy_from_slice(uv_src);
    } else {
        for row in 0..h {
            // SAFETY: Row `row` within locked NV12 Y plane (`row * p .. row * p + w`).
            let srow = unsafe { std::slice::from_raw_parts(scanline0.add(row * p), w) };
            dst_y[row * w..(row + 1) * w].copy_from_slice(srow);
        }
        // SAFETY: UV plane starts at byte offset `sh * p` (accounting for 16px H.264 height padding).
        let uv_base = unsafe { scanline0.add(sh * p) };
        for row in 0..uv_h {
            // SAFETY: Row `row` within locked NV12 UV plane (`row * p .. row * p + uv_w_bytes`).
            let srow = unsafe { std::slice::from_raw_parts(uv_base.add(row * p), uv_w_bytes) };
            dst_uv[row * uv_w_bytes..(row + 1) * uv_w_bytes].copy_from_slice(srow);
        }
    }
    true
}

fn copy_bgrx_from_2d(
    scanline0: *const u8,
    pitch: i32,
    width: u32,
    height: u32,
    out_rgba: &mut [u8],
) {
    let row_bytes = (width as usize) * 4;
    let abs_pitch = pitch.unsigned_abs().max(row_bytes as u32) as usize;
    let h = height as usize;
    let copy_bytes = row_bytes.min(abs_pitch);
    for y in 0..h {
        // SAFETY: `scanline0` points to row 0; `pitch` (positive top-down or negative bottom-up)
        // advances by `y * pitch` bytes within the locked 2D surface.
        let row_ptr = unsafe { scanline0.offset((y as isize) * (pitch as isize)) };
        // SAFETY: Locked 2D video buffer row is valid for at least `copy_bytes` bytes.
        let src_row = unsafe { std::slice::from_raw_parts(row_ptr, copy_bytes) };
        let dst_off = y * row_bytes;
        let dst_row = &mut out_rgba[dst_off..dst_off + copy_bytes];
        for (sp, dp) in src_row
            .as_chunks::<4>()
            .0
            .iter()
            .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
        {
            dp[0] = sp[2];
            dp[1] = sp[1];
            dp[2] = sp[0];
            dp[3] = 255;
        }
    }
}

/// Copies a contiguous Media Foundation `NV12` buffer (luma `Y` plane followed by interleaved `UV`
/// plane, supporting padded row strides) into tightly packed `dst_y` and `dst_uv`.
pub(crate) fn copy_nv12_contiguous(
    src: &[u8],
    width: u32,
    height: u32,
    stride: i32,
    dst_y: &mut [u8],
    dst_uv: &mut [u8],
) -> bool {
    let w = width as usize;
    let h = height as usize;
    let uv_w_bytes = (width.div_ceil(2) as usize) * 2;
    let uv_h = height.div_ceil(2) as usize;
    let p = stride.unsigned_abs().max(width) as usize;
    let y_plane_bytes = p.saturating_mul(h);
    let total_needed = y_plane_bytes.saturating_add(p.saturating_mul(uv_h));
    if src.len() < total_needed || dst_y.len() < w * h || dst_uv.len() < uv_w_bytes * uv_h {
        return false;
    }

    if p == w {
        dst_y[..w * h].copy_from_slice(&src[..w * h]);
        dst_uv[..uv_w_bytes * uv_h]
            .copy_from_slice(&src[y_plane_bytes..y_plane_bytes + uv_w_bytes * uv_h]);
    } else {
        for row in 0..h {
            let so = row * p;
            dst_y[row * w..(row + 1) * w].copy_from_slice(&src[so..so + w]);
        }
        for row in 0..uv_h {
            let so = y_plane_bytes + row * p;
            dst_uv[row * uv_w_bytes..(row + 1) * uv_w_bytes]
                .copy_from_slice(&src[so..so + uv_w_bytes]);
        }
    }
    true
}

/// Maps monotonically increasing playback time into `[0, duration_sec)` for synchronized looping.
pub(crate) fn wrap_loop_time(time_sec: f64, duration_sec: f64) -> f64 {
    let t = time_sec.max(0.0);
    if duration_sec > 1e-3 {
        t.rem_euclid(duration_sec)
    } else {
        t
    }
}

/// Converts a Windows Media Foundation `RGB32` (`BGRX`) surface (supporting both top-down and
/// negative bottom-up strides) into tightly packed `RGBA8` with opaque alpha.
pub(crate) fn copy_bgrx_to_rgba(src: &[u8], width: u32, height: u32, stride: i32, dst: &mut [u8]) {
    let w = width as usize;
    let h = height as usize;
    let row_bytes = w * 4;
    let abs_stride = stride.unsigned_abs().max(row_bytes as u32) as usize;
    let bottom_up = stride < 0;

    for y in 0..h {
        let src_y = if bottom_up { h - 1 - y } else { y };
        let src_off = src_y.saturating_mul(abs_stride);
        let dst_off = y * row_bytes;
        if src_off + row_bytes > src.len() || dst_off + row_bytes > dst.len() {
            continue;
        }
        let srow = &src[src_off..src_off + row_bytes];
        let drow = &mut dst[dst_off..dst_off + row_bytes];
        for (sp, dp) in srow
            .as_chunks::<4>()
            .0
            .iter()
            .zip(drow.as_chunks_mut::<4>().0.iter_mut())
        {
            dp[0] = sp[2]; // R
            dp[1] = sp[1]; // G
            dp[2] = sp[0]; // B
            dp[3] = 255; // A
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_top_down_and_bottom_up_bgrx_to_rgba() {
        let src = [
            255, 0, 0, 0, 0, 255, 0, 0, // row 0 (B=255, G=255)
            0, 0, 255, 0, 255, 255, 255, 0, // row 1 (R=255, white)
        ];
        let mut dst = vec![0u8; 16];
        copy_bgrx_to_rgba(&src, 2, 2, 8, &mut dst);
        assert_eq!(&dst[0..4], &[0, 0, 255, 255]);
        assert_eq!(&dst[8..12], &[255, 0, 0, 255]);

        copy_bgrx_to_rgba(&src, 2, 2, -8, &mut dst);
        assert_eq!(&dst[0..4], &[255, 0, 0, 255]);
        assert_eq!(&dst[8..12], &[0, 0, 255, 255]);
    }

    #[test]
    fn copies_nv12_with_padded_stride_cleanly() {
        let src = [
            10, 20, 30, 40, 0, 0, 0, 0, // Y row 0
            50, 60, 70, 80, 0, 0, 0, 0, // Y row 1
            100, 150, 110, 160, 0, 0, 0, 0, // UV row 0
        ];
        let mut y = vec![0u8; 8];
        let mut uv = vec![0u8; 4];
        assert!(copy_nv12_contiguous(&src, 4, 2, 8, &mut y, &mut uv));
        assert_eq!(y, vec![10, 20, 30, 40, 50, 60, 70, 80]);
        assert_eq!(uv, vec![100, 150, 110, 160]);
    }

    #[test]
    fn wrap_loop_time_keeps_layers_synced() {
        assert!((wrap_loop_time(16.5, 16.0) - 0.5).abs() < 1e-6);
        assert!((wrap_loop_time(32.25, 16.0) - 0.25).abs() < 1e-6);
        assert!((wrap_loop_time(5.0, 0.0) - 5.0).abs() < 1e-6);
    }
}
