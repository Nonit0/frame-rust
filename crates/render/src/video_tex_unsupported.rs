//! Embedded MP4 texture decoding exists only for Windows (Media Foundation) and Linux (libmpv).

use crate::{GpuContext, GpuTexture};

pub enum VideoTexturePlayer {}

impl VideoTexturePlayer {
    pub fn from_mp4_bytes(
        _gpu: &GpuContext,
        _mp4_bytes: &[u8],
        _flags_raw: u32,
        _label: &str,
        _max_dim: Option<u32>,
    ) -> Result<(Self, GpuTexture), String> {
        Err("embedded MP4 video textures are unsupported on this platform".into())
    }

    pub fn has_started(&self) -> bool {
        match *self {}
    }

    pub fn request_time(&self, _time_sec: f32) {
        match *self {}
    }

    pub fn upload_ready(
        &self,
        _gpu: &GpuContext,
        _encoder: &mut wgpu::CommandEncoder,
        _target: &GpuTexture,
    ) {
        match *self {}
    }
}
