//! Native Live2D Cubism 3/4/5 renderer powered by `mocari` (MIT) and `wgpu` 31.
//!
//! Renders `.model3.json` / `.moc3` models directly on `frame-rust`'s `wgpu` 31
//! device with full support for:
//! - Cubism art-mesh deformation, draw order sorting, and multiply/screen tints
//! - Premultiplied-alpha `Normal`, `Additive`, and `Multiplicative` blend modes
//! - 4-channel RGBA clipping mask atlas (normal & inverted masks)
//! - Smart bounding-box centering & framing (`Contain` default so models are never clipped)
//! - Universal Cubism 2/3/4/5 parameter binding for `EyeBlink`, `Breath`, `LookAt`
//!   (head/eye/body cursor tracking), `Physics3`, `Pose3` (zero double-fade ghosting),
//!   smooth fade-in/fade-out idle motion scheduling, and tap hit-area reactions
//! - Subtle radial studio backdrop or optional user-selected background image.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use mocari::ModelRuntime;
use mocari::animation::{Breath, BreathParameter, EyeBlink, LookAt, ModelAnimator};
use mocari::assets::{RuntimeModel, load_model_runtime_from_source};
use mocari::json::{Motion3, Pose3};
use mocari::moc3::{Moc3DrawableBlendMode, Moc3DrawableMesh};
use mocari::motion::{MotionPlayer, MotionPriority, load_motion};
use mocari::render::common::{
    DrawableInfo, DrawableVertex, draw_order_indices, encode_indices, encode_vertices_from_drawable,
};
use wgpu::util::DeviceExt;

use crate::context::GpuContext;
use crate::error::{RenderError, Result};
use crate::scene_renderer::SceneAlignment;

/// Default resolution of the shared 4-channel RGBA clipping mask atlas (`<= 36` contexts).
const INITIAL_MASK_ATLAS_SIZE: u32 = 1024;
/// High-capacity mask atlas resolution automatically activated when a model exceeds 36 contexts
/// (e.g. 64 masks = 512x512 px per mask, 144 masks = 341x341 px per mask, 256 masks = 256x256 px).
const LARGE_MASK_ATLAS_SIZE: u32 = 2048;
/// Initial uniform buffer capacity for clipping contexts (grows dynamically on demand with no hard 36 cap).
const INITIAL_CLIP_CAPACITY: usize = 36;
/// Byte alignment for dynamic uniform buffer offsets (safe across all D3D12/Vulkan GPUs).
const UNIFORM_ALIGN: usize = 256;

/// WGSL shader for subtle studio radial backdrop or user-provided background image.
const LIVE2D_BG_WGSL: &str = r#"
struct BgUniform {
    color_center: vec4<f32>,
    color_edge: vec4<f32>,
    uv_scale_offset: vec4<f32>, // xy = scale, zw = offset (for cover crop)
    flags: vec4<f32>,           // x > 0.5 => sample background image
};

struct BgOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@group(0) @binding(0)
var<uniform> u_bg: BgUniform;
@group(0) @binding(1)
var t_bg: texture_2d<f32>;
@group(0) @binding(2)
var s_bg: sampler;

@vertex
fn vs_bg(@builtin(vertex_index) idx: u32) -> BgOut {
    var positions = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -3.0),
        vec2<f32>(-1.0, 1.0),
        vec2<f32>(3.0, 1.0)
    );
    let p = positions[idx];
    var out: BgOut;
    out.pos = vec4<f32>(p, 0.0, 1.0);
    out.uv = vec2<f32>((p.x + 1.0) * 0.5, (1.0 - p.y) * 0.5);
    return out;
}

@fragment
fn fs_bg(in: BgOut) -> @location(0) vec4<f32> {
    if (u_bg.flags.x > 0.5) {
        let uv = in.uv * u_bg.uv_scale_offset.xy + u_bg.uv_scale_offset.zw;
        let tex = textureSample(t_bg, s_bg, uv);
        return vec4<f32>(tex.rgb, 1.0);
    }
    let d = length((in.uv - vec2<f32>(0.5, 0.48)) * vec2<f32>(1.25, 1.1));
    let t = clamp(d, 0.0, 1.0);
    let col = mix(u_bg.color_center.rgb, u_bg.color_edge.rgb, t * t);
    return vec4<f32>(col, 1.0);
}
"#;

/// WGSL shaders for unmasked and masked Live2D drawables.
const LIVE2D_DRAW_WGSL: &str = r#"
struct TransformUniform {
    mvp: mat4x4<f32>,
};

struct ClipUniform {
    clip_matrix: mat4x4<f32>,
    channel_flag: vec4<f32>,
    inverted: vec4<f32>,  // x > 0.5 => inverted mask
    uv_bounds: vec4<f32>, // u_min, v_min, u_max, v_max of this context's tile in mask atlas UV
    uv_clamp: vec4<f32>,  // half-texel-inset bounds for bleed-free bilinear sampling
};

struct VertexIn {
    @location(0) position: vec2<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) opacity: f32,
    @location(3) multiply_color: vec3<f32>,
    @location(4) screen_color: vec3<f32>,
};

struct VertexOut {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) opacity: f32,
    @location(2) multiply_color: vec3<f32>,
    @location(3) screen_color: vec3<f32>,
    @location(4) clip_coord: vec4<f32>,
};

@group(0) @binding(0)
var<uniform> u_transform: TransformUniform;

@group(1) @binding(0)
var t_color: texture_2d<f32>;
@group(1) @binding(1)
var s_linear: sampler;

@group(2) @binding(0)
var<uniform> u_clip: ClipUniform;
@group(2) @binding(1)
var t_mask: texture_2d<f32>;
@group(2) @binding(2)
var s_mask: sampler;

@vertex
fn vs_unmasked(v: VertexIn) -> VertexOut {
    var out: VertexOut;
    out.clip_pos = u_transform.mvp * vec4<f32>(v.position, 0.0, 1.0);
    out.uv = v.uv;
    out.opacity = v.opacity;
    out.multiply_color = v.multiply_color;
    out.screen_color = v.screen_color;
    out.clip_coord = vec4<f32>(0.0, 0.0, 0.0, 1.0);
    return out;
}

@vertex
fn vs_masked(v: VertexIn) -> VertexOut {
    var out: VertexOut;
    let pos = vec4<f32>(v.position, 0.0, 1.0);
    out.clip_pos = u_transform.mvp * pos;
    out.uv = v.uv;
    out.opacity = v.opacity;
    out.multiply_color = v.multiply_color;
    out.screen_color = v.screen_color;
    out.clip_coord = u_clip.clip_matrix * pos;
    return out;
}

@fragment
fn fs_unmasked(in: VertexOut) -> @location(0) vec4<f32> {
    // Textures are uploaded premultiplied-by-alpha so hardware bilinear filtering across
    // transparent edges never introduces dark fringing halos on light or dark backdrops.
    let tex = textureSample(t_color, s_linear, in.uv);
    let rgb_mul = tex.rgb * in.multiply_color;
    let rgb = rgb_mul + in.screen_color * tex.a - rgb_mul * in.screen_color;
    return vec4<f32>(rgb * in.opacity, tex.a * in.opacity);
}

@fragment
fn fs_masked(in: VertexOut) -> @location(0) vec4<f32> {
    let tex = textureSample(t_color, s_linear, in.uv);
    let rgb_mul = tex.rgb * in.multiply_color;
    let rgb = rgb_mul + in.screen_color * tex.a - rgb_mul * in.screen_color;
    let mask_uv = in.clip_coord.xy / in.clip_coord.w;
    let inside = step(u_clip.uv_bounds.x, mask_uv.x)
        * step(u_clip.uv_bounds.y, mask_uv.y)
        * step(mask_uv.x, u_clip.uv_bounds.z)
        * step(mask_uv.y, u_clip.uv_bounds.w);
    let safe_uv = clamp(mask_uv, u_clip.uv_clamp.xy, u_clip.uv_clamp.zw);
    let mask_sample = textureSample(t_mask, s_mask, safe_uv);
    let raw_mask = clamp(dot(mask_sample, u_clip.channel_flag), 0.0, 1.0) * inside;
    let mask_alpha = select(raw_mask, 1.0 - raw_mask, u_clip.inverted.x > 0.5);
    return vec4<f32>(rgb * in.opacity, tex.a * in.opacity) * mask_alpha;
}
"#;

/// WGSL shader for rendering clipping mask drawables into the shared RGBA mask atlas.
const LIVE2D_MASK_WGSL: &str = r#"
struct MaskUniform {
    mvp: mat4x4<f32>,
    channel_flag: vec4<f32>,
    clip_bounds: vec4<f32>, // x_min, y_min, x_max, y_max in mask NDC [-1, 1]
};

struct VertexIn {
    @location(0) position: vec2<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) opacity: f32,
    @location(3) multiply_color: vec3<f32>,
    @location(4) screen_color: vec3<f32>,
};

struct MaskVertexOut {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) clip_coord: vec4<f32>,
};

@group(0) @binding(0)
var<uniform> u_mask: MaskUniform;

@group(1) @binding(0)
var t_color: texture_2d<f32>;
@group(1) @binding(1)
var s_linear: sampler;

@vertex
fn vs_mask(v: VertexIn) -> MaskVertexOut {
    var out: MaskVertexOut;
    let clip = u_mask.mvp * vec4<f32>(v.position, 0.0, 1.0);
    out.clip_pos = clip;
    out.uv = v.uv;
    out.clip_coord = clip;
    return out;
}

@fragment
fn fs_mask(in: MaskVertexOut) -> @location(0) vec4<f32> {
    let pos = in.clip_coord.xy / in.clip_coord.w;
    let inside = step(u_mask.clip_bounds.x, pos.x)
        * step(u_mask.clip_bounds.y, pos.y)
        * step(pos.x, u_mask.clip_bounds.z)
        * step(pos.y, u_mask.clip_bounds.w);
    let alpha = textureSample(t_color, s_linear, in.uv).a * inside;
    return u_mask.channel_flag * alpha;
}
"#;

/// Summary report returned after loading a Live2D model.
#[derive(Debug, Clone)]
pub struct Live2DLoadReport {
    /// Resolved path to the `.model3.json` file.
    pub model_path: PathBuf,
    /// Number of art-mesh drawables in the model.
    pub drawable_count: usize,
    /// Number of uploaded texture atlases.
    pub texture_count: usize,
    /// Number of loaded idle motions.
    pub idle_motion_count: usize,
    /// Number of loaded interactive tap motions.
    pub tap_motion_count: usize,
    /// Whether `physics3.json` is active.
    pub has_physics: bool,
    /// Number of declared hit areas.
    pub hit_area_count: usize,
    /// Model canvas dimensions in pixels `(width, height)`.
    pub canvas_size: [f32; 2],
}

/// Default-pose visible bounding box in model coordinates, used for smart framing.
#[derive(Debug, Clone, Copy)]
pub struct ModelBounds {
    pub min_x: f32,
    pub max_x: f32,
    pub min_y: f32,
    pub max_y: f32,
}

impl ModelBounds {
    /// Computes tight visible mesh bounds with an 8% breathing margin around the character.
    #[must_use]
    pub fn from_default_pose(
        canvas: mocari::moc3::Moc3CanvasInfo,
        meshes: &[Moc3DrawableMesh],
    ) -> Self {
        let (mut min_x, mut min_y, mut max_x, mut max_y) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for mesh in meshes {
            if mesh.opacity() <= 0.01 {
                continue;
            }
            for v in mesh.vertices() {
                let [x, y] = v.position();
                if x.is_finite() && y.is_finite() {
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_x = max_x.max(x);
                    max_y = max_y.max(y);
                }
            }
        }
        if max_x > min_x + 1e-3 && max_y > min_y + 1e-3 {
            let pad_x = (max_x - min_x) * 0.08;
            let pad_y = (max_y - min_y) * 0.08;
            return Self {
                min_x: min_x - pad_x,
                max_x: max_x + pad_x,
                min_y: min_y - pad_y,
                max_y: max_y + pad_y,
            };
        }
        let ppu = canvas.pixels_per_unit();
        let (w, h) = if ppu.is_finite() && ppu > 1e-4 {
            (
                (canvas.width() / ppu).max(0.5),
                (canvas.height() / ppu).max(0.5),
            )
        } else {
            (2.0, 2.0)
        };
        Self {
            min_x: -w * 0.5,
            max_x: w * 0.5,
            min_y: -h * 0.5,
            max_y: h * 0.5,
        }
    }

    #[must_use]
    pub fn width(self) -> f32 {
        (self.max_x - self.min_x).max(0.1)
    }

    #[must_use]
    pub fn height(self) -> f32 {
        (self.max_y - self.min_y).max(0.1)
    }

    #[must_use]
    pub fn center(self) -> (f32, f32) {
        (
            (self.min_x + self.max_x) * 0.5,
            (self.min_y + self.max_y) * 0.5,
        )
    }
}

/// Preloaded motion entry ready to be cloned into a [`MotionPlayer`].
#[derive(Clone)]
struct PreloadedMotion {
    group: String,
    motion: Arc<Motion3>,
    fade_in: Option<f32>,
    fade_out: Option<f32>,
}

/// One uploaded model texture atlas and its bind group.
struct ModelTextureGpu {
    _texture: wgpu::Texture,
    _view: wgpu::TextureView,
    bind_group: wgpu::BindGroup,
}

/// Per-drawable slice inside the frame's concatenated vertex/index buffers.
struct DrawSlice {
    vertex_offset: u64,
    index_offset: u64,
    index_count: u32,
}

/// Cached GPU resources and runtime state for rendering a Live2D Cubism model.
pub struct Live2DRenderer {
    /// Mutable Cubism runtime (detached from `RuntimeModel` after GPU texture upload so
    /// uncompressed CPU RGBA8 texture atlases are freed immediately from RAM).
    runtime: ModelRuntime,
    animator: ModelAnimator,
    /// Part indices belonging to `pose3.json` mutually exclusive groups (used to prevent
    /// motion-fade × pose-fade double transparency ghosting).
    pose_part_indices: Vec<usize>,
    idle_motions: Vec<PreloadedMotion>,
    tap_motions: Vec<PreloadedMotion>,
    next_idle_idx: usize,
    next_tap_idx: usize,
    /// Cooldown in seconds before gently fading into the next idle gesture.
    idle_cooldown_sec: f32,
    alignment: SceneAlignment,
    clear_color: [f32; 3],
    bg_image_size: Option<(u32, u32)>,
    model_bounds: ModelBounds,
    last_mvp: [f32; 16],
    last_mvp_uploaded: Option<[f32; 16]>,
    last_bg_ub_uploaded: Option<[f32; 16]>,
    last_viewport: (u32, u32),
    report: Live2DLoadReport,

    // Background pass
    pipeline_bg: wgpu::RenderPipeline,
    bg_uniform_buffer: wgpu::Buffer,
    _bg_texture: wgpu::Texture,
    _bg_view: wgpu::TextureView,
    bg_bind_group: wgpu::BindGroup,

    // GPU pipelines
    pipeline_mask: wgpu::RenderPipeline,
    pipelines_unmasked: [wgpu::RenderPipeline; 3],
    pipelines_masked: [wgpu::RenderPipeline; 3],

    // GPU textures & bind groups
    textures: Vec<ModelTextureGpu>,
    transform_buffer: wgpu::Buffer,
    transform_bind_group: wgpu::BindGroup,

    // Mask atlas + dynamic uniform buffers (resized automatically for 64+ / 256+ clipping contexts)
    sampler: wgpu::Sampler,
    mask_uniform_bgl: wgpu::BindGroupLayout,
    clip_bgl: wgpu::BindGroupLayout,
    mask_atlas_size: u32,
    clip_capacity: usize,
    _mask_texture: wgpu::Texture,
    mask_view: wgpu::TextureView,
    mask_uniform_buffer: wgpu::Buffer,
    mask_uniform_bind_group: wgpu::BindGroup,
    clip_uniform_buffer: wgpu::Buffer,
    clip_bind_group: wgpu::BindGroup,

    // Reusable dynamic geometry buffers (grown on demand, zero per-frame allocations)
    vertex_buffer: wgpu::Buffer,
    vertex_capacity: usize,
    index_buffer: wgpu::Buffer,
    index_capacity: usize,
    vertex_scratch: Vec<u8>,
    mesh_vertex_tmp: Vec<u8>,
    index_scratch: Vec<u8>,
    static_indices_uploaded: bool,
    static_index_offsets: Vec<u64>,
    static_index_counts: Vec<u32>,
    draw_slices: Vec<Option<DrawSlice>>,
    drawable_infos: Vec<DrawableInfo>,
    drawable_to_ctx_scratch: Vec<Option<usize>>,
    mask_ub_scratch: Vec<u8>,
    clip_ub_scratch: Vec<u8>,
}

impl Live2DRenderer {
    /// Loads a `.model3.json` model targeting `Rgba8Unorm` for offscreen PNG/RGBA rendering.
    pub fn load_offscreen(
        gpu: &GpuContext,
        model3_path: &Path,
        clear_color: [f32; 3],
        bg_image_path: Option<&Path>,
    ) -> Result<Self> {
        Self::load(
            gpu,
            model3_path,
            wgpu::TextureFormat::Rgba8Unorm,
            clear_color,
            bg_image_path,
        )
    }

    /// Loads a `.model3.json` model and builds all `wgpu` 31 pipelines and texture atlases.
    pub fn load(
        gpu: &GpuContext,
        model3_path: &Path,
        target_format: wgpu::TextureFormat,
        clear_color: [f32; 3],
        bg_image_path: Option<&Path>,
    ) -> Result<Self> {
        let model = load_model_runtime_from_source(model3_path, &read_model_file).map_err(|e| {
            RenderError::ShaderCompile(format!(
                "Failed to load Live2D model `{}`: {e}",
                model3_path.display()
            ))
        })?;

        let (idle_motions, tap_motions) = preload_model_motions(&model);
        let pose_part_indices = collect_pose_part_indices(&model);
        let canvas = model.runtime().canvas();
        let has_physics = model.runtime().physics().is_some();
        let hit_area_count = model.runtime().model().hit_areas().len();
        let drawable_count = model.runtime().meshes().len();
        let texture_count = model.textures().len();

        let report = Live2DLoadReport {
            model_path: model3_path.to_path_buf(),
            drawable_count,
            texture_count,
            idle_motion_count: idle_motions.len(),
            tap_motion_count: tap_motions.len(),
            has_physics,
            hit_area_count,
            canvas_size: [canvas.width(), canvas.height()],
        };

        // Build Cubism 2/3/4/5-aware procedural controllers (handles both `ParamAngleX` and `PARAM_ANGLE_X`).
        let breath = build_breath_controller(model.runtime());
        let look_at = build_look_at_controller(model.runtime());
        let mut animator = ModelAnimator {
            eye_blink: Some(EyeBlink::new(4.2, 0.09, 0.05, 0.14)),
            breath: Some(breath),
            look_at: Some(look_at),
            ..ModelAnimator::default()
        };

        // Stabilize physics and settle Pose3 in the clean default pose first so inactive arm
        // variants hidden by Pose3 do not inflate the tight visual framing bounds.
        let mut runtime = model.runtime().clone();
        runtime.stabilize_physics();
        let _ = animator.update(&mut runtime, 0.0);
        for &part_idx in &pose_part_indices {
            if let Some(cur) = runtime.part_opacity_by_index(part_idx) {
                runtime.set_part_opacity_by_index(part_idx, if cur >= 0.5 { 1.0 } else { 0.0 });
            }
        }
        runtime.apply_pose(10.0);
        for &part_idx in &pose_part_indices {
            runtime.set_part_opacity_by_index(part_idx, 1.0);
        }
        let _ = runtime.update_meshes();
        let model_bounds = ModelBounds::from_default_pose(canvas, runtime.meshes());

        let device = gpu.device();
        let queue = gpu.queue();

        let bg_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("frame-rust live2d bg shader"),
            source: wgpu::ShaderSource::Wgsl(LIVE2D_BG_WGSL.into()),
        });
        let draw_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("frame-rust live2d draw shader"),
            source: wgpu::ShaderSource::Wgsl(LIVE2D_DRAW_WGSL.into()),
        });
        let mask_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("frame-rust live2d mask shader"),
            source: wgpu::ShaderSource::Wgsl(LIVE2D_MASK_WGSL.into()),
        });

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("live2d linear sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            ..Default::default()
        });

        // Background pass resources
        let bg_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("live2d bg bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: wgpu::BufferSize::new(64),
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
        let (bg_tex_w, bg_tex_h, bg_pixels, bg_image_size) = match bg_image_path
            .and_then(|p| image::open(p).ok())
            .map(|img| {
                // The GPU API ends the process when a larger texture is created.
                let limit = device.limits().max_texture_dimension_2d;
                if img.width().max(img.height()) > limit {
                    img.resize(limit, limit, image::imageops::FilterType::Triangle)
                } else {
                    img
                }
            })
            .map(image::DynamicImage::into_rgba8)
        {
            Some(rgba) => {
                let (w, h) = (rgba.width().max(1), rgba.height().max(1));
                (w, h, rgba.into_raw(), Some((w, h)))
            }
            None => (1, 1, vec![0, 0, 0, 255], None),
        };
        let bg_texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("live2d bg texture"),
            size: wgpu::Extent3d {
                width: bg_tex_w,
                height: bg_tex_h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &bg_texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &bg_pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(bg_tex_w * 4),
                rows_per_image: Some(bg_tex_h),
            },
            wgpu::Extent3d {
                width: bg_tex_w,
                height: bg_tex_h,
                depth_or_array_layers: 1,
            },
        );
        let bg_view = bg_texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bg_uniform_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("live2d bg ub"),
            contents: &pack_f32_16(&[0.0; 16]),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });
        let bg_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("live2d bg bg"),
            layout: &bg_bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: bg_uniform_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&bg_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&sampler),
                },
            ],
        });
        let bg_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("live2d bg pl"),
            bind_group_layouts: &[Some(&bg_bgl)],
            immediate_size: 0,
        });
        let pipeline_bg = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("live2d bg pipeline"),
            layout: Some(&bg_pl),
            vertex: wgpu::VertexState {
                module: &bg_shader,
                entry_point: Some("vs_bg"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &bg_shader,
                entry_point: Some("fs_bg"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target_format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        // Drawable bind group layouts
        let transform_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("live2d transform bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: wgpu::BufferSize::new(64),
                },
                count: None,
            }],
        });

        let texture_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("live2d texture bgl"),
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
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let mask_uniform_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("live2d mask uniform bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: true,
                    min_binding_size: wgpu::BufferSize::new(96),
                },
                count: None,
            }],
        });

        let clip_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("live2d clip bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: true,
                        min_binding_size: wgpu::BufferSize::new(128),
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

        // Upload model textures
        let mut textures = Vec::with_capacity(model.textures().len());
        let limit = device.limits().max_texture_dimension_2d;
        for (idx, decoded) in model.textures().iter().enumerate() {
            let (width, height) = (decoded.width(), decoded.height());
            if width == 0 || height == 0 || width.max(height) > limit {
                return Err(RenderError::TextureUpload(format!(
                    "Live2D texture {idx} is {width}x{height}; the GPU takes 1 to {limit}"
                )));
            }
            let size = wgpu::Extent3d {
                width: decoded.width().max(1),
                height: decoded.height().max(1),
                depth_or_array_layers: 1,
            };
            let tex = device.create_texture(&wgpu::TextureDescriptor {
                label: Some(&format!("live2d texture {idx}")),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
                texture_binding_view_dimension: None,
            });
            let premul_rgba = premultiply_rgba8(decoded.rgba());
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &tex,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                &premul_rgba,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(decoded.width() * 4),
                    rows_per_image: Some(decoded.height()),
                },
                size,
            );
            let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
            let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some(&format!("live2d texture bg {idx}")),
                layout: &texture_bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&sampler),
                    },
                ],
            });
            textures.push(ModelTextureGpu {
                _texture: tex,
                _view: view,
                bind_group,
            });
        }
        // Drop `RuntimeModel` immediately after GPU upload to free all uncompressed CPU RGBA8 atlases.
        drop(model);

        // Transform uniform buffer
        let identity: [f32; 16] = [
            1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
        ];
        let transform_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("live2d transform ub"),
            contents: &pack_f32_16(&identity),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });
        let transform_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("live2d transform bg"),
            layout: &transform_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: transform_buffer.as_entire_binding(),
            }],
        });

        // Shared 4-channel RGBA mask atlas (starts at 1024x1024 / 36 contexts; lazily upgrades to
        // 2048x2048 + grown uniform buffers when a model uses > 36 clipping masks).
        let mask_atlas_size = INITIAL_MASK_ATLAS_SIZE;
        let clip_capacity = INITIAL_CLIP_CAPACITY;
        let (mask_texture, mask_view) = create_mask_atlas_texture(device, mask_atlas_size);
        let (mask_uniform_buffer, mask_uniform_bind_group) =
            create_mask_uniform_resources(device, &mask_uniform_bgl, clip_capacity);
        let (clip_uniform_buffer, clip_bind_group) =
            create_clip_uniform_resources(device, &clip_bgl, &mask_view, &sampler, clip_capacity);

        // Pipelines
        let vertex_layout = drawable_vertex_layout();

        let mask_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("live2d mask pl"),
            bind_group_layouts: &[Some(&mask_uniform_bgl), Some(&texture_bgl)],
            immediate_size: 0,
        });
        let pipeline_mask = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("live2d mask pipeline"),
            layout: Some(&mask_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &mask_shader,
                entry_point: Some("vs_mask"),
                buffers: &[Some(vertex_layout.clone())],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &mask_shader,
                entry_point: Some("fs_mask"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    blend: Some(wgpu::BlendState {
                        color: wgpu::BlendComponent {
                            src_factor: wgpu::BlendFactor::One,
                            dst_factor: wgpu::BlendFactor::One,
                            operation: wgpu::BlendOperation::Add,
                        },
                        alpha: wgpu::BlendComponent {
                            src_factor: wgpu::BlendFactor::One,
                            dst_factor: wgpu::BlendFactor::One,
                            operation: wgpu::BlendOperation::Add,
                        },
                    }),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                cull_mode: None,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        let unmasked_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("live2d unmasked pl"),
            bind_group_layouts: &[Some(&transform_bgl), Some(&texture_bgl)],
            immediate_size: 0,
        });
        let masked_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("live2d masked pl"),
            bind_group_layouts: &[Some(&transform_bgl), Some(&texture_bgl), Some(&clip_bgl)],
            immediate_size: 0,
        });

        let blend_modes = [
            Moc3DrawableBlendMode::Normal,
            Moc3DrawableBlendMode::Additive,
            Moc3DrawableBlendMode::Multiplicative,
        ];
        let pipelines_unmasked = blend_modes.map(|mode| {
            create_drawable_pipeline(
                device,
                &draw_shader,
                &unmasked_pl,
                &vertex_layout,
                target_format,
                mode,
                false,
            )
        });
        let pipelines_masked = blend_modes.map(|mode| {
            create_drawable_pipeline(
                device,
                &draw_shader,
                &masked_pl,
                &vertex_layout,
                target_format,
                mode,
                true,
            )
        });

        let vertex_capacity = 256 * 1024;
        let index_capacity = 64 * 1024;
        let vertex_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("live2d dynamic vb"),
            size: vertex_capacity as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let index_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("live2d dynamic ib"),
            size: index_capacity as u64,
            usage: wgpu::BufferUsages::INDEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        Ok(Self {
            runtime,
            animator,
            pose_part_indices,
            idle_motions,
            tap_motions,
            next_idle_idx: 0,
            next_tap_idx: 0,
            // Start cleanly in default pose (breathing + blinking + cursor tracking), then
            // gently play the first idle gesture after a brief moment.
            idle_cooldown_sec: 1.5,
            alignment: SceneAlignment::Contain,
            clear_color,
            bg_image_size,
            model_bounds,
            last_mvp: identity,
            last_mvp_uploaded: None,
            last_bg_ub_uploaded: None,
            last_viewport: (1920, 1080),
            report,
            pipeline_bg,
            bg_uniform_buffer,
            _bg_texture: bg_texture,
            _bg_view: bg_view,
            bg_bind_group,
            pipeline_mask,
            pipelines_unmasked,
            pipelines_masked,
            textures,
            transform_buffer,
            transform_bind_group,
            sampler,
            mask_uniform_bgl,
            clip_bgl,
            mask_atlas_size,
            clip_capacity,
            _mask_texture: mask_texture,
            mask_view,
            mask_uniform_buffer,
            mask_uniform_bind_group,
            clip_uniform_buffer,
            clip_bind_group,
            vertex_buffer,
            vertex_capacity,
            index_buffer,
            index_capacity,
            vertex_scratch: Vec::with_capacity(vertex_capacity),
            mesh_vertex_tmp: Vec::with_capacity(16 * 1024),
            index_scratch: Vec::with_capacity(index_capacity),
            static_indices_uploaded: false,
            static_index_offsets: Vec::with_capacity(drawable_count),
            static_index_counts: Vec::with_capacity(drawable_count),
            draw_slices: Vec::with_capacity(drawable_count),
            drawable_infos: Vec::with_capacity(drawable_count),
            drawable_to_ctx_scratch: Vec::with_capacity(drawable_count),
            mask_ub_scratch: Vec::with_capacity(clip_capacity * UNIFORM_ALIGN),
            clip_ub_scratch: Vec::with_capacity(clip_capacity * UNIFORM_ALIGN),
        })
    }

    /// Returns the load summary for CLI logging and UI diagnostics.
    #[must_use]
    pub fn report(&self) -> &Live2DLoadReport {
        &self.report
    }

    /// Updates the background clear color (`[r, g, b]` in `0.0..=1.0`).
    pub fn set_clear_color(&mut self, rgb: [f32; 3]) {
        self.clear_color = [
            rgb[0].clamp(0.0, 1.0),
            rgb[1].clamp(0.0, 1.0),
            rgb[2].clamp(0.0, 1.0),
        ];
    }

    /// Updates the viewport fit/cover alignment mode.
    pub fn set_alignment(&mut self, alignment: SceneAlignment) {
        self.alignment = alignment;
    }

    /// Updates cursor tracking (`nx`, `ny` normalized in `[0.0, 1.0]`, top-left origin).
    pub fn set_mouse_norm(&mut self, nx: f32, ny: f32) {
        if let Some(look_at) = &mut self.animator.look_at {
            let tx = (nx.clamp(0.0, 1.0) * 2.0 - 1.0).clamp(-1.0, 1.0);
            let ty = (1.0 - ny.clamp(0.0, 1.0) * 2.0).clamp(-1.0, 1.0);
            look_at.set_target(tx, ty);
        }
    }

    /// Dispatches a mouse click at normalized screen coordinates `(nx, ny)` to test
    /// Live2D hit areas and trigger a matching tap motion if available.
    pub fn dispatch_cursor_down(&mut self, nx: f32, ny: f32) {
        let ndc_x = nx.clamp(0.0, 1.0) * 2.0 - 1.0;
        let ndc_y = 1.0 - ny.clamp(0.0, 1.0) * 2.0;
        let sx = self.last_mvp[0];
        let sy = self.last_mvp[5];
        if sx.abs() < 1e-6 || sy.abs() < 1e-6 {
            return;
        }
        let model_x = (ndc_x - self.last_mvp[12]) / sx;
        let model_y = (ndc_y - self.last_mvp[13]) / sy;

        let hit_name = self
            .runtime
            .hit_test(model_x, model_y)
            .map(|hit| hit.name().to_ascii_lowercase());

        if self.tap_motions.is_empty() {
            return;
        }

        let chosen = if let Some(ref name) = hit_name {
            self.tap_motions
                .iter()
                .find(|m| m.group.to_ascii_lowercase().contains(name))
                .or_else(|| {
                    let idx = self.next_tap_idx % self.tap_motions.len();
                    self.next_tap_idx = self.next_tap_idx.wrapping_add(1);
                    self.tap_motions.get(idx)
                })
        } else if self.runtime.model().hit_areas().is_empty() {
            let hit_any = self.runtime.meshes().iter().any(|m| {
                m.opacity() > 0.05 && {
                    let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
                    for v in m.vertices() {
                        let [vx, vy] = v.position();
                        x0 = x0.min(vx);
                        y0 = y0.min(vy);
                        x1 = x1.max(vx);
                        y1 = y1.max(vy);
                    }
                    model_x >= x0 && model_x <= x1 && model_y >= y0 && model_y <= y1
                }
            });
            if hit_any {
                let idx = self.next_tap_idx % self.tap_motions.len();
                self.next_tap_idx = self.next_tap_idx.wrapping_add(1);
                self.tap_motions.get(idx)
            } else {
                None
            }
        } else {
            None
        };

        if let Some(motion) = chosen {
            let player = make_smooth_once_player(motion);
            self.animator.motions.play(player, MotionPriority::Normal);
            self.idle_cooldown_sec = 3.5;
        }
    }

    /// Advances animations, procedural eye-blink/breath/look-at, physics, pose, and meshes by `dt` seconds.
    pub fn step(&mut self, dt_seconds: f32) {
        let dt = if dt_seconds.is_finite() {
            dt_seconds.clamp(0.0, 0.1)
        } else {
            0.0
        };

        // Smooth idle gesture scheduler: play each idle motion once with smooth fade-in & fade-out,
        // resting naturally in breathing + blink + cursor tracking between gestures so short clips
        // never abruptly cut or twitch in a hard loop.
        if self.animator.motions.is_empty() && !self.idle_motions.is_empty() {
            self.idle_cooldown_sec -= dt;
            if self.idle_cooldown_sec <= 0.0 {
                let idx = self.next_idle_idx % self.idle_motions.len();
                self.next_idle_idx = self.next_idle_idx.wrapping_add(1);
                let entry = &self.idle_motions[idx];
                let duration = entry.motion.meta().duration();
                let player = make_smooth_once_player(entry);
                self.animator.motions.play(player, MotionPriority::Idle);
                // Short demo clips (< 3s, e.g. Shizuku 1.57s) get a calm 4.5s natural rest between
                // gestures; longer natural idle animations (>= 3s, e.g. Wanko 6–10s) transition
                // after a short 1.2s breath.
                self.idle_cooldown_sec = if duration < 3.0 { 4.5 } else { 1.2 };
            }
        }

        // Run the full Cubism update sequence with clean Pose3 part-opacity handoff so
        // motion fades NEVER double-multiply with `pose_opacities` (which caused disappearing/ghosting hands).
        let runtime = &mut self.runtime;
        runtime.reset_parameters();
        runtime.reset_part_opacities();
        runtime.set_opacity(1.0);

        self.animator.motions.tick(dt);
        self.animator.motions.apply(runtime);
        if let Some(blink) = &mut self.animator.eye_blink {
            blink.update(runtime, &self.animator.motions, dt);
        }
        self.animator.expressions.tick(dt);
        self.animator.expressions.apply(runtime);
        if let Some(breath) = &mut self.animator.breath {
            breath.update(runtime, dt);
        }
        if let Some(look_at) = &mut self.animator.look_at {
            look_at.update(runtime, dt);
        }
        if let Some(lip_sync) = &self.animator.lip_sync {
            lip_sync.apply(runtime);
        }
        runtime.apply_parameter_overrides();
        runtime.apply_physics(dt);

        // Snap mutually-exclusive Pose3 part overrides to crisp binary (0 or 1) for group selection,
        // let `apply_pose(dt)` compute smooth opaque crossfades, then set pose-group base overrides
        // to `1.0` so `update_meshes()` uses `1.0 * pose_opacities` with zero double-fade ghosting.
        for &part_idx in &self.pose_part_indices {
            if let Some(cur) = runtime.part_opacity_by_index(part_idx) {
                let snapped = if cur >= 0.5 { 1.0 } else { 0.0 };
                runtime.set_part_opacity_by_index(part_idx, snapped);
            }
        }
        runtime.apply_pose(dt);
        for &part_idx in &self.pose_part_indices {
            runtime.set_part_opacity_by_index(part_idx, 1.0);
        }

        let _ = runtime.update_meshes();
    }

    /// Renders the current Live2D frame into `target_view`.
    pub fn render_to_view(
        &mut self,
        gpu: &GpuContext,
        target_view: &wgpu::TextureView,
        viewport_width: u32,
        viewport_height: u32,
    ) {
        let vw = viewport_width.max(1);
        let vh = viewport_height.max(1);
        self.last_viewport = (vw, vh);

        let mvp = compute_model_mvp(self.model_bounds, vw, vh, self.alignment);
        self.last_mvp = mvp;

        let device = gpu.device();
        let queue = gpu.queue();
        if self.last_mvp_uploaded != Some(mvp) {
            queue.write_buffer(&self.transform_buffer, 0, &pack_f32_16(&mvp));
            self.last_mvp_uploaded = Some(mvp);
        }

        // Update background uniform (radial studio vignette or aspect-covered background image).
        let (uv_sx, uv_sy, uv_ox, uv_oy, has_img) = if let Some((bw, bh)) = self.bg_image_size {
            let vp_aspect = (vw as f32) / (vh as f32);
            let bg_aspect = (bw as f32) / (bh as f32);
            if vp_aspect > bg_aspect {
                let sy = bg_aspect / vp_aspect;
                (1.0, sy, 0.0, (1.0 - sy) * 0.5, 1.0)
            } else {
                let sx = vp_aspect / bg_aspect;
                (sx, 1.0, (1.0 - sx) * 0.5, 0.0, 1.0)
            }
        } else {
            (1.0, 1.0, 0.0, 0.0, 0.0)
        };
        let c = self.clear_color;
        let center_col = [
            (c[0] + 0.07).min(1.0),
            (c[1] + 0.08).min(1.0),
            (c[2] + 0.10).min(1.0),
            1.0,
        ];
        let edge_col = [c[0] * 0.65, c[1] * 0.65, c[2] * 0.65, 1.0];
        let bg_ub: [f32; 16] = [
            center_col[0],
            center_col[1],
            center_col[2],
            center_col[3],
            edge_col[0],
            edge_col[1],
            edge_col[2],
            edge_col[3],
            uv_sx,
            uv_sy,
            uv_ox,
            uv_oy,
            has_img,
            0.0,
            0.0,
            0.0,
        ];
        if self.last_bg_ub_uploaded != Some(bg_ub) {
            queue.write_buffer(&self.bg_uniform_buffer, 0, &pack_f32_16(&bg_ub));
            self.last_bg_ub_uploaded = Some(bg_ub);
        }

        // 1. Gather drawable metadata, sort order, and pack vertex/index buffers.
        let meshes = self.runtime.meshes();
        self.drawable_infos.clear();
        self.drawable_infos
            .extend(meshes.iter().map(DrawableInfo::from_mesh));
        let sorted_indices = draw_order_indices(&self.drawable_infos);

        // `.moc3` triangle indices are static unless mesh counts change; skip rebuilding &
        // uploading the index buffer after frame 0 (saves ~200 allocations + GPU copy per frame).
        let indices_dirty = !self.static_indices_uploaded
            || self.static_index_counts.len() != meshes.len()
            || meshes
                .iter()
                .zip(self.static_index_counts.iter())
                .any(|(m, &c)| m.indices().len() as u32 != c);

        self.vertex_scratch.clear();
        if indices_dirty {
            self.index_scratch.clear();
            self.static_index_offsets.clear();
            self.static_index_counts.clear();
            self.static_index_offsets.resize(meshes.len(), 0);
            self.static_index_counts.resize(meshes.len(), 0);
        }
        self.draw_slices.clear();
        self.draw_slices.resize_with(meshes.len(), || None);

        for (idx, mesh) in meshes.iter().enumerate() {
            let idx_len = mesh.indices().len();
            if mesh.vertices().is_empty() || idx_len == 0 {
                continue;
            }
            let vertex_offset = self.vertex_scratch.len() as u64;
            // `encode_vertices_from_drawable` clears its target buffer before writing.
            encode_vertices_from_drawable(mesh, &mut self.mesh_vertex_tmp);
            self.vertex_scratch.extend_from_slice(&self.mesh_vertex_tmp);

            let index_offset = if indices_dirty {
                while !self.index_scratch.len().is_multiple_of(4) {
                    self.index_scratch.push(0);
                }
                let off = self.index_scratch.len() as u64;
                let idx_bytes = encode_indices(mesh.indices());
                self.index_scratch.extend_from_slice(&idx_bytes);
                self.static_index_offsets[idx] = off;
                self.static_index_counts[idx] = idx_len as u32;
                off
            } else {
                self.static_index_offsets[idx]
            };

            self.draw_slices[idx] = Some(DrawSlice {
                vertex_offset,
                index_offset,
                index_count: idx_len as u32,
            });
        }
        if indices_dirty {
            while !self.index_scratch.len().is_multiple_of(4) {
                self.index_scratch.push(0);
            }
            if self.index_scratch.len() > self.index_capacity {
                self.index_capacity = self.index_scratch.len().next_power_of_two();
                self.index_buffer = device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("live2d dynamic ib"),
                    size: self.index_capacity as u64,
                    usage: wgpu::BufferUsages::INDEX | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
            }
            if !self.index_scratch.is_empty() {
                queue.write_buffer(&self.index_buffer, 0, &self.index_scratch);
            }
            self.static_indices_uploaded = true;
        }

        if self.vertex_scratch.len() > self.vertex_capacity {
            self.vertex_capacity = self.vertex_scratch.len().next_power_of_two();
            self.vertex_buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("live2d dynamic vb"),
                size: self.vertex_capacity as u64,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
        }
        if !self.vertex_scratch.is_empty() {
            queue.write_buffer(&self.vertex_buffer, 0, &self.vertex_scratch);
        }

        // 2. Prepare dynamic clipping plan (supports 64 / 144 / 256+ clipping contexts, normal &
        // inverted) and upload dynamic mask/clip uniforms in one contiguous batch each.
        let clip_contexts = build_dynamic_clip_plan(&self.drawable_infos);
        self.drawable_to_ctx_scratch.clear();
        self.drawable_to_ctx_scratch.resize(meshes.len(), None);

        if !clip_contexts.is_empty() {
            let ctx_count = clip_contexts.len();
            // Lazily upgrade the RGBA mask atlas from 1024x1024 to 2048x2048 when > 36 contexts
            // are active (64 contexts -> 512x512 px per mask, 256 contexts -> 256x256 px per mask).
            let mut need_rebuild_clip_bg = false;
            if ctx_count > INITIAL_CLIP_CAPACITY && self.mask_atlas_size < LARGE_MASK_ATLAS_SIZE {
                let (tex, view) = create_mask_atlas_texture(device, LARGE_MASK_ATLAS_SIZE);
                self._mask_texture = tex;
                self.mask_view = view;
                self.mask_atlas_size = LARGE_MASK_ATLAS_SIZE;
                need_rebuild_clip_bg = true;
            }
            if ctx_count > self.clip_capacity {
                self.clip_capacity = ctx_count.next_power_of_two().max(64);
                let (mask_ub, mask_bg) = create_mask_uniform_resources(
                    device,
                    &self.mask_uniform_bgl,
                    self.clip_capacity,
                );
                self.mask_uniform_buffer = mask_ub;
                self.mask_uniform_bind_group = mask_bg;
                need_rebuild_clip_bg = true;
            }
            if need_rebuild_clip_bg {
                let (clip_ub, clip_bg) = create_clip_uniform_resources(
                    device,
                    &self.clip_bgl,
                    &self.mask_view,
                    &self.sampler,
                    self.clip_capacity,
                );
                self.clip_uniform_buffer = clip_ub;
                self.clip_bind_group = clip_bg;
            }

            let total_bytes = ctx_count * UNIFORM_ALIGN;
            self.mask_ub_scratch.clear();
            self.mask_ub_scratch.resize(total_bytes, 0);
            self.clip_ub_scratch.clear();
            self.clip_ub_scratch.resize(total_bytes, 0);
            let half_texel = 0.5 / (self.mask_atlas_size as f32);

            for (ctx_idx, ctx) in clip_contexts.iter().enumerate() {
                let [lx, ly, lw, lh] = ctx.layout_rect;
                let clip_bounds = [
                    lx * 2.0 - 1.0,
                    ly * 2.0 - 1.0,
                    (lx + lw) * 2.0 - 1.0,
                    (ly + lh) * 2.0 - 1.0,
                ];
                let mut mask_ub = [0.0f32; 24];
                mask_ub[0..16].copy_from_slice(&ctx.matrix_for_mask);
                mask_ub[16..20].copy_from_slice(&ctx.channel_flag);
                mask_ub[20..24].copy_from_slice(&clip_bounds);
                let packed_mask = pack_f32_24(&mask_ub);
                let base = ctx_idx * UNIFORM_ALIGN;
                self.mask_ub_scratch[base..base + packed_mask.len()].copy_from_slice(&packed_mask);

                // Texture UV tile bounds (`v` is flipped relative to NDC `ly`).
                let u_min = lx;
                let u_max = lx + lw;
                let v_min = 1.0 - (ly + lh);
                let v_max = 1.0 - ly;
                let uv_bounds = [u_min, v_min, u_max, v_max];
                let uv_clamp = [
                    (u_min + half_texel).min(u_max),
                    (v_min + half_texel).min(v_max),
                    (u_max - half_texel).max(u_min),
                    (v_max - half_texel).max(v_min),
                ];

                let mut clip_ub = [0.0f32; 32];
                clip_ub[0..16].copy_from_slice(&ctx.matrix_for_draw);
                clip_ub[16..20].copy_from_slice(&ctx.channel_flag);
                clip_ub[20] = if ctx.inverted { 1.0 } else { 0.0 };
                clip_ub[24..28].copy_from_slice(&uv_bounds);
                clip_ub[28..32].copy_from_slice(&uv_clamp);
                let packed_clip = pack_f32_32(&clip_ub);
                self.clip_ub_scratch[base..base + packed_clip.len()].copy_from_slice(&packed_clip);

                for &d_idx in &ctx.drawable_indices {
                    if let Some(slot) = self.drawable_to_ctx_scratch.get_mut(d_idx) {
                        *slot = Some(ctx_idx);
                    }
                }
            }
            queue.write_buffer(&self.mask_uniform_buffer, 0, &self.mask_ub_scratch);
            queue.write_buffer(&self.clip_uniform_buffer, 0, &self.clip_ub_scratch);
        }

        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("live2d frame encoder"),
        });

        // 3. Render clipping mask atlas pass (when needed).
        if !clip_contexts.is_empty() {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("live2d mask pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &self.mask_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                occlusion_query_set: None,
                timestamp_writes: None,
                multiview_mask: None,
            });

            pass.set_pipeline(&self.pipeline_mask);
            for (ctx_idx, ctx) in clip_contexts.iter().enumerate() {
                let dyn_offset = (ctx_idx * UNIFORM_ALIGN) as u32;
                pass.set_bind_group(0, &self.mask_uniform_bind_group, &[dyn_offset]);

                for &raw_mask_idx in &ctx.masks {
                    let Ok(mask_idx) = usize::try_from(raw_mask_idx) else {
                        continue;
                    };
                    let Some(info) = self.drawable_infos.get(mask_idx) else {
                        continue;
                    };
                    let Ok(tex_idx) = usize::try_from(info.texture_index()) else {
                        continue;
                    };
                    let (Some(tex), Some(slice)) = (
                        self.textures.get(tex_idx),
                        self.draw_slices.get(mask_idx).and_then(Option::as_ref),
                    ) else {
                        continue;
                    };

                    pass.set_bind_group(1, &tex.bind_group, &[]);
                    pass.set_vertex_buffer(0, self.vertex_buffer.slice(slice.vertex_offset..));
                    pass.set_index_buffer(
                        self.index_buffer.slice(slice.index_offset..),
                        wgpu::IndexFormat::Uint16,
                    );
                    pass.draw_indexed(0..slice.index_count, 0, 0..1);
                }
            }
        }

        // 4. Main pass: background backdrop + sorted Live2D drawables.
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("live2d main pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: f64::from(self.clear_color[0]),
                            g: f64::from(self.clear_color[1]),
                            b: f64::from(self.clear_color[2]),
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                occlusion_query_set: None,
                timestamp_writes: None,
                multiview_mask: None,
            });

            // Background vignette or custom background image
            pass.set_pipeline(&self.pipeline_bg);
            pass.set_bind_group(0, &self.bg_bind_group, &[]);
            pass.draw(0..3, 0..1);

            // Live2D art meshes sorted back-to-front
            pass.set_bind_group(0, &self.transform_bind_group, &[]);

            for &d_idx in &sorted_indices {
                let Some(info) = self.drawable_infos.get(d_idx) else {
                    continue;
                };
                if !info.is_visible() {
                    continue;
                }
                let Ok(tex_idx) = usize::try_from(info.texture_index()) else {
                    continue;
                };
                let (Some(tex), Some(slice)) = (
                    self.textures.get(tex_idx),
                    self.draw_slices.get(d_idx).and_then(Option::as_ref),
                ) else {
                    continue;
                };

                let mode_idx = blend_mode_index(info.blend_mode());
                if let Some(ctx_idx) = self.drawable_to_ctx_scratch.get(d_idx).copied().flatten() {
                    let dyn_offset = (ctx_idx * UNIFORM_ALIGN) as u32;
                    pass.set_pipeline(&self.pipelines_masked[mode_idx]);
                    pass.set_bind_group(1, &tex.bind_group, &[]);
                    pass.set_bind_group(2, &self.clip_bind_group, &[dyn_offset]);
                } else {
                    pass.set_pipeline(&self.pipelines_unmasked[mode_idx]);
                    pass.set_bind_group(1, &tex.bind_group, &[]);
                }

                pass.set_vertex_buffer(0, self.vertex_buffer.slice(slice.vertex_offset..));
                pass.set_index_buffer(
                    self.index_buffer.slice(slice.index_offset..),
                    wgpu::IndexFormat::Uint16,
                );
                pass.draw_indexed(0..slice.index_count, 0, 0..1);
            }
        }

        queue.submit(Some(encoder.finish()));
    }

    /// Renders a single offscreen frame and returns tightly packed RGBA8 pixels.
    pub fn render_to_rgba(&mut self, gpu: &GpuContext, width: u32, height: u32) -> Result<Vec<u8>> {
        let w = width.max(1);
        let h = height.max(1);
        let device = gpu.device();
        let queue = gpu.queue();

        let target = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("live2d offscreen target"),
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let view = target.create_view(&wgpu::TextureViewDescriptor::default());
        self.render_to_view(gpu, &view, w, h);

        let bytes_per_row = (w * 4).div_ceil(256) * 256;
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("live2d readback buffer"),
            size: u64::from(bytes_per_row) * u64::from(h),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });

        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("live2d readback encoder"),
        });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &target,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(bytes_per_row),
                    rows_per_image: Some(h),
                },
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        queue.submit(Some(encoder.finish()));

        let slice = readback.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.send(res);
        });
        let _ = device.poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: None,
        });
        rx.recv()
            .map_err(|e| RenderError::ShaderCompile(format!("GPU readback channel failed: {e}")))?
            .map_err(|e| RenderError::ShaderCompile(format!("GPU readback map failed: {e}")))?;

        let mapped = slice
            .get_mapped_range()
            .map_err(|e| RenderError::ShaderCompile(format!("GPU readback range failed: {e}")))?;
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        let row_bytes = (w * 4) as usize;
        for y in 0..h as usize {
            let start = y * bytes_per_row as usize;
            rgba.extend_from_slice(&mapped[start..start + row_bytes]);
        }
        drop(mapped);
        readback.unmap();
        Ok(rgba)
    }

    /// Renders a single offscreen frame and writes it as a PNG file.
    pub fn render_to_png(
        &mut self,
        gpu: &GpuContext,
        width: u32,
        height: u32,
        out_path: &Path,
    ) -> Result<()> {
        let rgba = self.render_to_rgba(gpu, width, height)?;
        if let Some(parent) = out_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|e| {
                RenderError::ShaderCompile(format!(
                    "Failed to create directory `{}`: {e}",
                    parent.display()
                ))
            })?;
        }
        let img =
            image::RgbaImage::from_raw(width.max(1), height.max(1), rgba).ok_or_else(|| {
                RenderError::ShaderCompile("Failed to construct RgbaImage from readback".into())
            })?;
        img.save(out_path).map_err(|e| {
            RenderError::ShaderCompile(format!("Failed to save `{}`: {e}", out_path.display()))
        })?;
        Ok(())
    }
}

/// Finds a parameter ID in `runtime` matching any candidate name case-insensitively.
fn find_param_id(runtime: &mocari::ModelRuntime, candidates: &[&str]) -> Option<String> {
    for &cand in candidates {
        if let Some(found) = runtime
            .parameter_ids()
            .iter()
            .find(|id| id.eq_ignore_ascii_case(cand))
        {
            return Some(found.clone());
        }
    }
    None
}

/// Builds a `Breath` controller supporting both Cubism 3/4 (`ParamBreath`) and Cubism 2 (`PARAM_BREATH`).
fn build_breath_controller(runtime: &mocari::ModelRuntime) -> Breath {
    let mut params = Vec::new();
    if let Some(id) = find_param_id(runtime, &["ParamBreath", "PARAM_BREATH"]) {
        params.push(BreathParameter::new(id, 0.5, 0.5, 3.2, 1.0));
    }
    if let Some(id) = find_param_id(runtime, &["ParamAngleZ", "PARAM_ANGLE_Z"]) {
        params.push(BreathParameter::new(id, 0.0, 2.2, 6.4, 0.6));
    }
    Breath::new(params)
}

/// Builds a `LookAt` controller supporting both Cubism 3/4 and Cubism 2 parameter IDs.
fn build_look_at_controller(runtime: &mocari::ModelRuntime) -> LookAt {
    let mut bindings = Vec::new();
    let specs: &[(&[&str], [f32; 2])] = &[
        (&["ParamAngleX", "PARAM_ANGLE_X"], [26.0, 0.0]),
        (&["ParamAngleY", "PARAM_ANGLE_Y"], [0.0, 22.0]),
        (&["ParamAngleZ", "PARAM_ANGLE_Z"], [-7.0, 0.0]),
        (&["ParamBodyAngleX", "PARAM_BODY_ANGLE_X"], [9.0, 0.0]),
        (&["ParamEyeBallX", "PARAM_EYE_BALL_X"], [1.0, 0.0]),
        (&["ParamEyeBallY", "PARAM_EYE_BALL_Y"], [0.0, 1.0]),
    ];
    for &(names, scale) in specs {
        if let Some(id) = find_param_id(runtime, names) {
            bindings.push((id, scale));
        }
    }
    let mut look = LookAt::default();
    look.set_response(7.5);
    if !bindings.is_empty() {
        look.set_bindings(bindings);
    }
    look
}

/// Collects all part indices belonging to `pose3.json` mutually-exclusive part groups.
fn collect_pose_part_indices(model: &RuntimeModel) -> Vec<usize> {
    let mut indices = Vec::new();
    let (Some(model_dir), Some(pose_file)) = (model.model_dir(), model.runtime().model().pose())
    else {
        return indices;
    };
    let Some(src) = read_model_file(&model_dir.join(pose_file))
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
    else {
        return indices;
    };
    let Ok(pose) = Pose3::from_json_str(&src) else {
        return indices;
    };
    for group in pose.groups() {
        for part in group {
            if let Some(idx) = model.runtime().part_index(part.id())
                && !indices.contains(&idx)
            {
                indices.push(idx);
            }
            for link in part.links() {
                if let Some(idx) = model.runtime().part_index(link)
                    && !indices.contains(&idx)
                {
                    indices.push(idx);
                }
            }
        }
    }
    indices
}

/// Largest file of a model that is read.
const MAX_MODEL_FILE_BYTES: u64 = 512 * 1024 * 1024;

/// Whether `path` is a regular file of a sane size. Reading a pipe would wait forever, and a
/// device such as `/dev/zero` would fill the memory.
fn is_model_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() <= MAX_MODEL_FILE_BYTES)
}

fn read_model_file(path: &Path) -> std::io::Result<Vec<u8>> {
    if std::fs::metadata(path)?.is_dir() || is_model_file(path) {
        return std::fs::read(path);
    }
    Err(std::io::Error::other("not a regular file, or too large"))
}

/// Preloads `"Idle"` and interactive tap motions declared in `.model3.json`.
fn preload_model_motions(model: &RuntimeModel) -> (Vec<PreloadedMotion>, Vec<PreloadedMotion>) {
    let mut idle = Vec::new();
    let mut tap = Vec::new();
    let Some(model_dir) = model.model_dir() else {
        return (idle, tap);
    };

    for (group, refs) in model.runtime().model().motions() {
        let is_idle = group.eq_ignore_ascii_case("idle");
        for mref in refs {
            let path = model_dir.join(mref.file());
            if !is_model_file(&path) {
                continue;
            }
            let Ok(motion) = load_motion(&path) else {
                continue;
            };
            let entry = PreloadedMotion {
                group: group.clone(),
                motion: Arc::new(motion),
                fade_in: mref.fade_in_time(),
                fade_out: mref.fade_out_time(),
            };
            if is_idle {
                idle.push(entry);
            } else {
                tap.push(entry);
            }
        }
    }
    (idle, tap)
}

/// Creates a one-shot motion player with clamped, smooth fade-in and fade-out times so
/// short clips never cut abruptly or spend most of their duration mid-fade.
fn make_smooth_once_player(entry: &PreloadedMotion) -> MotionPlayer {
    let duration = entry.motion.meta().duration().max(0.1);
    let max_fade = (duration * 0.28).min(0.55);
    let raw_in = entry.fade_in.unwrap_or_else(|| entry.motion.fade_in_time());
    let raw_out = entry
        .fade_out
        .unwrap_or_else(|| entry.motion.fade_out_time());
    let fade_in = raw_in.min(max_fade).max(0.18_f32.min(max_fade));
    let fade_out = raw_out.min(max_fade).max(0.22_f32.min(max_fade));
    let mut player = MotionPlayer::new_once((*entry.motion).clone());
    player.set_loop_fade_in(false);
    player.set_fade_times(fade_in, fade_out);
    player
}

const fn blend_mode_index(mode: Moc3DrawableBlendMode) -> usize {
    match mode {
        Moc3DrawableBlendMode::Normal => 0,
        Moc3DrawableBlendMode::Additive => 1,
        Moc3DrawableBlendMode::Multiplicative => 2,
    }
}

const fn live2d_blend_state(mode: Moc3DrawableBlendMode) -> wgpu::BlendState {
    match mode {
        Moc3DrawableBlendMode::Normal => wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                operation: wgpu::BlendOperation::Add,
            },
            alpha: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                operation: wgpu::BlendOperation::Add,
            },
        },
        Moc3DrawableBlendMode::Additive => wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::One,
                operation: wgpu::BlendOperation::Add,
            },
            alpha: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::Zero,
                dst_factor: wgpu::BlendFactor::One,
                operation: wgpu::BlendOperation::Add,
            },
        },
        Moc3DrawableBlendMode::Multiplicative => wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::Dst,
                dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                operation: wgpu::BlendOperation::Add,
            },
            alpha: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::Zero,
                dst_factor: wgpu::BlendFactor::One,
                operation: wgpu::BlendOperation::Add,
            },
        },
    }
}

fn drawable_vertex_layout() -> wgpu::VertexBufferLayout<'static> {
    const ATTRS: &[wgpu::VertexAttribute] = &[
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x2,
            offset: 0,
            shader_location: 0,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x2,
            offset: 8,
            shader_location: 1,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32,
            offset: 16,
            shader_location: 2,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x3,
            offset: 20,
            shader_location: 3,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x3,
            offset: 32,
            shader_location: 4,
        },
    ];
    wgpu::VertexBufferLayout {
        array_stride: DrawableVertex::STRIDE as u64,
        step_mode: wgpu::VertexStepMode::Vertex,
        attributes: ATTRS,
    }
}

fn create_drawable_pipeline(
    device: &wgpu::Device,
    shader: &wgpu::ShaderModule,
    layout: &wgpu::PipelineLayout,
    vertex_layout: &wgpu::VertexBufferLayout<'static>,
    target_format: wgpu::TextureFormat,
    mode: Moc3DrawableBlendMode,
    masked: bool,
) -> wgpu::RenderPipeline {
    let (vs, fs) = if masked {
        ("vs_masked", "fs_masked")
    } else {
        ("vs_unmasked", "fs_unmasked")
    };
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(if masked {
            "live2d masked pipeline"
        } else {
            "live2d unmasked pipeline"
        }),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some(vs),
            buffers: &[Some(vertex_layout.clone())],
            compilation_options: wgpu::PipelineCompilationOptions::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some(fs),
            targets: &[Some(wgpu::ColorTargetState {
                format: target_format,
                blend: Some(live2d_blend_state(mode)),
                write_mask: wgpu::ColorWrites::ALL,
            })],
            compilation_options: wgpu::PipelineCompilationOptions::default(),
        }),
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleList,
            cull_mode: None,
            ..Default::default()
        },
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    })
}

/// Computes a centered, aspect-correct column-major 4x4 projection matrix mapping Live2D model
/// coordinates into `wgpu` NDC `[-1, 1] x [-1, 1]`.
#[must_use]
pub fn compute_model_mvp(
    bounds: ModelBounds,
    viewport_width: u32,
    viewport_height: u32,
    alignment: SceneAlignment,
) -> [f32; 16] {
    let model_w = bounds.width();
    let model_h = bounds.height();
    let (cx, cy) = bounds.center();

    let vp_aspect = (viewport_width.max(1) as f32) / (viewport_height.max(1) as f32);
    let model_aspect = model_w / model_h;

    let (scale_x, scale_y) = match alignment {
        SceneAlignment::Stretch => (2.0 / model_w, 2.0 / model_h),
        SceneAlignment::Cover => {
            if vp_aspect >= model_aspect {
                let sx = 2.0 / model_w;
                (sx, sx * vp_aspect)
            } else {
                let sy = 2.0 / model_h;
                (sy / vp_aspect, sy)
            }
        }
        SceneAlignment::Contain | SceneAlignment::Center => {
            if vp_aspect >= model_aspect {
                let sy = 2.0 / model_h;
                (sy / vp_aspect, sy)
            } else {
                let sx = 2.0 / model_w;
                (sx, sx * vp_aspect)
            }
        }
    };

    let tx = -cx * scale_x;
    let ty = -cy * scale_y;

    [
        scale_x, 0.0, 0.0, 0.0, // col 0
        0.0, scale_y, 0.0, 0.0, // col 1
        0.0, 0.0, 1.0, 0.0, // col 2
        tx, ty, 0.0, 1.0, // col 3
    ]
}

/// Parses a Wallpaper Engine `"r g b"` space-separated color property into `[f32; 3]`.
#[must_use]
pub fn parse_live2d_bg_color(raw: &str) -> Option<[f32; 3]> {
    let parts: Vec<f32> = raw
        .split_whitespace()
        .filter_map(|p| p.parse::<f32>().ok())
        .collect();
    if parts.len() >= 3 && parts.iter().all(|v| v.is_finite()) {
        Some([
            parts[0].clamp(0.0, 1.0),
            parts[1].clamp(0.0, 1.0),
            parts[2].clamp(0.0, 1.0),
        ])
    } else {
        None
    }
}

/// One packed dynamic clipping context supporting arbitrary (> 36) mask counts on a 4-channel atlas.
#[derive(Debug, Clone)]
struct DynamicClipContext {
    masks: Vec<i32>,
    inverted: bool,
    drawable_indices: Vec<usize>,
    channel_flag: [f32; 4],
    /// Normalized `(lx, ly, lw, lh)` tile rect inside `[0, 1]` (NDC bottom-up Y convention).
    layout_rect: [f32; 4],
    matrix_for_mask: [f32; 16],
    matrix_for_draw: [f32; 16],
}

/// Computes `(channel_flag, [lx, ly, lw, lh])` for arbitrary `total` clipping contexts packed
/// evenly across the 4 RGBA channels (`1..=256+`, never capped at 36).
fn pack_dynamic_clip_slots(total: usize) -> Vec<([f32; 4], [f32; 4])> {
    const CHANNEL_FLAGS: [[f32; 4]; 4] = [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ];
    let mut out = Vec::with_capacity(total);
    for (ch, &flag) in CHANNEL_FLAGS.iter().enumerate() {
        let ch_count = total / 4 + usize::from(ch < total % 4);
        if ch_count == 0 {
            continue;
        }
        let (cols, rows) = match ch_count {
            1 => (1usize, 1usize),
            2 => (2, 1),
            3 | 4 => (2, 2),
            5..=9 => (3, 3),
            n => {
                let c = (n as f32).sqrt().ceil().max(1.0) as usize;
                let r = n.div_ceil(c);
                (c, r)
            }
        };
        let cell_w = 1.0 / (cols as f32);
        let cell_h = 1.0 / (rows as f32);
        for cell in 0..ch_count {
            let col = cell % cols;
            let row = cell / cols;
            out.push((
                flag,
                [col as f32 * cell_w, row as f32 * cell_h, cell_w, cell_h],
            ));
        }
    }
    out
}

/// Builds a dynamic 4-channel RGBA clipping plan for all visible masked drawables, supporting
/// models with 64, 144, 256+ unique clipping mask sets (normal and inverted).
fn build_dynamic_clip_plan(drawables: &[DrawableInfo]) -> Vec<DynamicClipContext> {
    struct Group {
        masks: Vec<i32>,
        inverted: bool,
        drawable_indices: Vec<usize>,
        bounds: [f32; 4], // min_x, min_y, max_x, max_y
    }

    let mut groups: Vec<Group> = Vec::new();
    for (d_idx, info) in drawables.iter().enumerate() {
        if !info.is_visible() || info.masks().is_empty() {
            continue;
        }
        let Some(rect) = info.bounds() else {
            continue;
        };
        let mut key: Vec<i32> = info.masks().to_vec();
        key.sort_unstable();
        key.dedup();
        let min_x = rect.x();
        let min_y = rect.y();
        let max_x = rect.x() + rect.width();
        let max_y = rect.y() + rect.height();

        if let Some(g) = groups
            .iter_mut()
            .find(|g| g.inverted == info.inverted_mask() && g.masks == key)
        {
            g.drawable_indices.push(d_idx);
            g.bounds[0] = g.bounds[0].min(min_x);
            g.bounds[1] = g.bounds[1].min(min_y);
            g.bounds[2] = g.bounds[2].max(max_x);
            g.bounds[3] = g.bounds[3].max(max_y);
        } else {
            groups.push(Group {
                masks: key,
                inverted: info.inverted_mask(),
                drawable_indices: vec![d_idx],
                bounds: [min_x, min_y, max_x, max_y],
            });
        }
    }

    if groups.is_empty() {
        return Vec::new();
    }

    let slots = pack_dynamic_clip_slots(groups.len());
    let mut contexts = Vec::with_capacity(groups.len());
    for (group, (channel_flag, layout_rect)) in groups.into_iter().zip(slots) {
        let raw_w = (group.bounds[2] - group.bounds[0]).max(1e-4);
        let raw_h = (group.bounds[3] - group.bounds[1]).max(1e-4);
        let margin_x = raw_w * 0.05;
        let margin_y = raw_h * 0.05;
        let bx = group.bounds[0] - margin_x;
        let by = group.bounds[1] - margin_y;
        let bw = raw_w + margin_x * 2.0;
        let bh = raw_h + margin_y * 2.0;

        let [lx, ly, lw, lh] = layout_rect;
        let sx = lw / bw;
        let sy = lh / bh;
        let tx_u = -bx * sx + lx;
        let ty_ndc_norm = -by * sy + ly;
        let ty_v = 1.0 - ly + by * sy;

        let matrix_for_mask = [
            sx * 2.0,
            0.0,
            0.0,
            0.0,
            0.0,
            sy * 2.0,
            0.0,
            0.0,
            0.0,
            0.0,
            1.0,
            0.0,
            tx_u * 2.0 - 1.0,
            ty_ndc_norm * 2.0 - 1.0,
            0.0,
            1.0,
        ];
        let matrix_for_draw = [
            sx, 0.0, 0.0, 0.0, 0.0, -sy, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, tx_u, ty_v, 0.0, 1.0,
        ];

        contexts.push(DynamicClipContext {
            masks: group.masks,
            inverted: group.inverted,
            drawable_indices: group.drawable_indices,
            channel_flag,
            layout_rect,
            matrix_for_mask,
            matrix_for_draw,
        });
    }
    contexts
}

/// Converts straight-alpha RGBA8 pixels to premultiplied-alpha RGBA8 for bleed-free GPU linear filtering.
fn premultiply_rgba8(straight: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(straight.len());
    for px in straight.as_chunks::<4>().0 {
        let a = u16::from(px[3]);
        if a == 255 {
            out.extend_from_slice(px);
        } else if a == 0 {
            out.extend_from_slice(&[0, 0, 0, 0]);
        } else {
            let r = ((u16::from(px[0]) * a + 127) / 255) as u8;
            let g = ((u16::from(px[1]) * a + 127) / 255) as u8;
            let b = ((u16::from(px[2]) * a + 127) / 255) as u8;
            out.extend_from_slice(&[r, g, b, px[3]]);
        }
    }
    out
}

fn create_mask_atlas_texture(
    device: &wgpu::Device,
    atlas_size: u32,
) -> (wgpu::Texture, wgpu::TextureView) {
    let tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("live2d mask atlas"),
        size: wgpu::Extent3d {
            width: atlas_size,
            height: atlas_size,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
    (tex, view)
}

fn create_mask_uniform_resources(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    capacity: usize,
) -> (wgpu::Buffer, wgpu::BindGroup) {
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("live2d mask dynamic ub"),
        size: (capacity.max(1) * UNIFORM_ALIGN) as u64,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("live2d mask uniform bg"),
        layout,
        entries: &[wgpu::BindGroupEntry {
            binding: 0,
            resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                buffer: &buffer,
                offset: 0,
                size: wgpu::BufferSize::new(96),
            }),
        }],
    });
    (buffer, bind_group)
}

fn create_clip_uniform_resources(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    mask_view: &wgpu::TextureView,
    sampler: &wgpu::Sampler,
    capacity: usize,
) -> (wgpu::Buffer, wgpu::BindGroup) {
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("live2d clip dynamic ub"),
        size: (capacity.max(1) * UNIFORM_ALIGN) as u64,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("live2d clip bg"),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: &buffer,
                    offset: 0,
                    size: wgpu::BufferSize::new(128),
                }),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(mask_view),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::Sampler(sampler),
            },
        ],
    });
    (buffer, bind_group)
}

fn pack_f32_16(floats: &[f32; 16]) -> [u8; 64] {
    let mut out = [0u8; 64];
    for (i, &f) in floats.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&f.to_ne_bytes());
    }
    out
}

fn pack_f32_24(floats: &[f32; 24]) -> [u8; 96] {
    let mut out = [0u8; 96];
    for (i, &f) in floats.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&f.to_ne_bytes());
    }
    out
}

fn pack_f32_32(floats: &[f32; 32]) -> [u8; 128] {
    let mut out = [0u8; 128];
    for (i, &f) in floats.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&f.to_ne_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn devices_are_not_read_as_model_files() {
        let dir = std::env::temp_dir().join(format!("frame-live2d-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.moc3");
        std::fs::write(&file, b"MOC3").unwrap();
        assert_eq!(read_model_file(&file).unwrap(), b"MOC3");
        assert!(is_model_file(&file));
        let link = dir.join("b.moc3");
        // Empty, so that a failing test does not fill the memory.
        std::os::unix::fs::symlink("/dev/null", &link).unwrap();
        assert!(read_model_file(&link).is_err());
        assert!(!is_model_file(&link));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn parse_bg_color_handles_valid_and_invalid_strings() {
        assert_eq!(parse_live2d_bg_color("0.1 0.2 0.3"), Some([0.1, 0.2, 0.3]));
        assert_eq!(parse_live2d_bg_color("2.0 -1.0 0.5"), Some([1.0, 0.0, 0.5]));
        assert_eq!(parse_live2d_bg_color("invalid"), None);
        assert_eq!(parse_live2d_bg_color("0.1 0.2"), None);
    }

    #[test]
    fn compute_mvp_centers_offset_model_bounds() {
        let bounds = ModelBounds {
            min_x: -0.5,
            max_x: 0.5,
            min_y: -1.0,
            max_y: 0.0,
        };
        let mvp = compute_model_mvp(bounds, 1920, 1080, SceneAlignment::Contain);
        // Center y is -0.5, scale_y is 2.0 => ty should shift center to 0.0 (+1.0)
        assert!((mvp[5] - 2.0).abs() < 1e-4);
        assert!((mvp[13] - 1.0).abs() < 1e-4);
        assert!(mvp[12].abs() < 1e-4);
    }

    #[test]
    fn blend_mode_indices_are_distinct() {
        assert_eq!(blend_mode_index(Moc3DrawableBlendMode::Normal), 0);
        assert_eq!(blend_mode_index(Moc3DrawableBlendMode::Additive), 1);
        assert_eq!(blend_mode_index(Moc3DrawableBlendMode::Multiplicative), 2);
    }

    #[test]
    fn dynamic_clip_slots_support_64_and_256_masks_without_overlap() {
        for count in [1usize, 36, 64, 144, 256] {
            let slots = pack_dynamic_clip_slots(count);
            assert_eq!(slots.len(), count);
            // Every tile must fit strictly within [0, 1] x [0, 1] and no two tiles in the same
            // RGBA channel may overlap.
            for (i, (flag_i, rect_i)) in slots.iter().enumerate() {
                assert!(rect_i[0] >= -1e-6 && rect_i[1] >= -1e-6);
                assert!(rect_i[0] + rect_i[2] <= 1.0 + 1e-5);
                assert!(rect_i[1] + rect_i[3] <= 1.0 + 1e-5);
                for (flag_j, rect_j) in slots.iter().skip(i + 1) {
                    if flag_i != flag_j {
                        continue;
                    }
                    let overlap_x = rect_i[0] + 1e-5 < rect_j[0] + rect_j[2]
                        && rect_j[0] + 1e-5 < rect_i[0] + rect_i[2];
                    let overlap_y = rect_i[1] + 1e-5 < rect_j[1] + rect_j[3]
                        && rect_j[1] + 1e-5 < rect_i[1] + rect_i[3];
                    assert!(
                        !(overlap_x && overlap_y),
                        "overlapping clip tiles for count={count}: {rect_i:?} vs {rect_j:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn premultiply_rgba8_eliminates_edge_color_leak_at_zero_alpha() {
        let straight = [255, 128, 64, 0, 200, 100, 50, 128, 10, 20, 30, 255];
        let premul = premultiply_rgba8(&straight);
        assert_eq!(&premul[0..4], &[0, 0, 0, 0]);
        assert_eq!(premul[4], 100);
        assert_eq!(premul[5], 50);
        assert_eq!(premul[6], 25);
        assert_eq!(premul[7], 128);
        assert_eq!(&premul[8..12], &[10, 20, 30, 255]);
    }
}
