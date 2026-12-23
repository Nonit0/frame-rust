//! Embedded MP4 `.tex` video textures (`is_video_mp4 == true`), decoded by libmpv.

use std::cell::Cell;

use frame_video::{FrameDecoder, RgbaFrame};

use crate::texture::reduced_size;
use crate::{GpuContext, GpuTexture};

/// Looping MP4 video texture.
pub struct VideoTexturePlayer {
    decoder: FrameDecoder,
    started: Cell<bool>,
}

impl VideoTexturePlayer {
    /// Opens the video and uploads its first frame into a new [`GpuTexture`], reduced to `max_dim`
    /// on its longest side like still images.
    pub fn from_mp4_bytes(
        gpu: &GpuContext,
        mp4_bytes: &[u8],
        flags_raw: u32,
        label: &str,
        max_dim: Option<u32>,
    ) -> Result<(Self, GpuTexture), String> {
        let decoder = FrameDecoder::open(mp4_bytes, move |w, h| reduced_size(w, h, max_dim))
            .map_err(|err| format!("embedded MP4 video texture: {err}"))?;
        let (width, height) = decoder.natural_size();
        let texture = GpuTexture::video_target(gpu, width, height, flags_raw, label, max_dim);
        let player = Self {
            decoder,
            started: Cell::new(false),
        };
        player.upload_latest(gpu, &texture);
        Ok((player, texture))
    }

    /// Whether [`Self::request_time`] was called before.
    #[must_use]
    pub const fn has_started(&self) -> bool {
        self.started.get()
    }

    /// Keeps the video playing. When the first call asks for a later moment (offline renders), the
    /// video jumps there and [`Self::upload_ready`] waits for that frame.
    pub fn request_time(&self, time_sec: f32) {
        if !self.started.replace(true) && time_sec > 0.25 {
            self.decoder.seek(f64::from(time_sec));
        }
        self.decoder.request();
    }

    /// Uploads the newest decoded frame, if any, into `target`.
    pub fn upload_ready(
        &self,
        gpu: &GpuContext,
        _encoder: &mut wgpu::CommandEncoder,
        target: &GpuTexture,
    ) {
        self.upload_latest(gpu, target);
    }

    fn upload_latest(&self, gpu: &GpuContext, target: &GpuTexture) {
        let Some(frame) = self.decoder.take_frame() else {
            return;
        };
        write_frame(gpu, target, &frame);
        self.decoder.recycle(frame);
    }
}

fn write_frame(gpu: &GpuContext, target: &GpuTexture, frame: &RgbaFrame) {
    gpu.queue().write_texture(
        target.texture.as_image_copy(),
        &frame.data,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(frame.stride),
            rows_per_image: Some(frame.height),
        },
        wgpu::Extent3d {
            width: frame.width,
            height: frame.height,
            depth_or_array_layers: 1,
        },
    );
}
