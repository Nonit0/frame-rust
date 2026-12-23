//! Animated textures (`TEXS`): sheets of frames in one or more pages.
//!
//! Sheets are the largest textures of many scenes, often above 1 GB. The layers that show the same
//! one share it, and it is reduced when it is much larger than what they show on screen.

use std::sync::Arc;

use frame_pkg::{TexFile, TexFormat, TexSpriteFrame};

use crate::context::GpuContext;
use crate::texture::GpuTexture;

/// Texels kept per screen pixel in a reduced sheet, so that it stays sharp between pixels.
const TEXELS_PER_PIXEL: f32 = 1.25;
/// Sheets are not reduced to more than this part of their size: it would save too little.
const MAX_REDUCED_SCALE: f32 = 0.8;

/// Pages of an animated texture and its frames.
pub(crate) struct SpriteSheet {
    /// Rectangles in the pages, in texels.
    pub frames: Vec<TexSpriteFrame>,
    /// Size of the first frame in the original texture.
    pub frame_size: [f32; 2],
    /// Seconds that all the frames last.
    pub total_duration: f32,
    pub pages: Vec<Arc<GpuTexture>>,
    pub page_sizes: Vec<(u32, u32)>,
}

/// How long a frame is shown, in seconds.
pub(crate) fn frame_duration(frame: &TexSpriteFrame) -> f32 {
    if frame.frame_time > 1e-4 {
        frame.frame_time
    } else {
        1.0 / 30.0
    }
}

/// Size on screen of a layer that shows an animated texture.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ShownSize {
    /// Screen pixels per unit of the layer. Infinite if it can grow without limit.
    pub scale: f32,
    /// Size of the layer in its own units, if it is not that of a frame.
    pub size: Option<[f32; 2]>,
}

impl ShownSize {
    /// Screen pixels each texel of a frame takes.
    fn pixels_per_texel(self, frame_size: [f32; 2]) -> f32 {
        let stretch = self.size.map_or(1.0, |size| {
            (size[0] / frame_size[0]).max(size[1] / frame_size[1])
        });
        self.scale * stretch
    }
}

/// A frame in the original page and in the reduced one, as `[left, top, right, bottom]`.
#[derive(Debug, Clone, Copy, PartialEq)]
struct FrameCell {
    from: [u32; 4],
    to: [u32; 4],
}

impl SpriteSheet {
    /// Uploads the sheet of `tex`, if it has one. `shown` are the layers that use it.
    pub fn load(gpu: &GpuContext, tex: &TexFile, label: &str, shown: &[ShownSize]) -> Option<Self> {
        let sheet = tex.spritesheet.as_ref()?;
        let first = sheet.frames.first()?;
        let last_page = sheet.frames.iter().map(|f| f.image_id as usize).max()?;
        let page_count = (last_page + 1).min(tex.images.len());
        let frame_size = [
            first.width.abs().max(first.width_y.abs()).max(1.0),
            first.height.abs().max(first.height_x.abs()).max(1.0),
        ];
        let scale = needed_scale(frame_size, shown);
        let mut frames = sheet.frames.clone();
        let mut pages = Vec::with_capacity(page_count);
        for page in 0..page_count {
            let label = format!("{label}#page{page}");
            let reduced = scale.and_then(|scale| {
                reduced_page(gpu, tex, page, scale, &sheet.frames, &mut frames, &label)
            });
            let texture = match reduced {
                Some(texture) => texture,
                None => GpuTexture::from_tex_image_capped(gpu, tex, page, &label, None).ok()?,
            };
            pages.push(Arc::new(texture));
        }
        // A frame table in a texture without images: every caller reads the first page.
        if pages.is_empty() {
            return None;
        }
        Some(Self {
            frame_size,
            total_duration: frames.iter().map(frame_duration).sum(),
            frames,
            page_sizes: pages.iter().map(|page| page.texture_size).collect(),
            pages,
        })
    }
}

/// Part of its size that a sheet needs, or `None` to keep it whole.
fn needed_scale(frame_size: [f32; 2], shown: &[ShownSize]) -> Option<f32> {
    let pixels = shown
        .iter()
        .map(|layer| layer.pixels_per_texel(frame_size))
        .reduce(f32::max)?;
    let scale = pixels * TEXELS_PER_PIXEL;
    (scale > 0.0 && scale <= MAX_REDUCED_SCALE).then_some(scale)
}

/// Uploads a page at `scale` and moves its frames there. Compressed pages are left alone.
fn reduced_page(
    gpu: &GpuContext,
    tex: &TexFile,
    page: usize,
    scale: f32,
    original: &[TexSpriteFrame],
    frames: &mut [TexSpriteFrame],
    label: &str,
) -> Option<GpuTexture> {
    let mip = tex.images.get(page)?.mipmaps.first()?;
    let (width, height) = (mip.width, mip.height);
    let is_raw = tex.free_image_format < 0;
    let decoded;
    let pixels = match tex.header.format {
        TexFormat::Rgba8888 if is_raw => &mip.data,
        _ if is_raw => return None,
        _ => {
            decoded = tex.decode_image_to_rgba(page).ok()?.pixels;
            &decoded
        }
    };
    if pixels.len() < width as usize * height as usize * 4 {
        return None;
    }
    let on_page = |frame: &TexSpriteFrame| frame.image_id as usize == page;
    let cells = original
        .iter()
        .filter(|frame| on_page(frame))
        .map(|frame| FrameCell::new(frame, (width, height), scale))
        .collect::<Option<Vec<_>>>()?;
    let moved = original
        .iter()
        .zip(frames)
        .filter(|(from, _)| on_page(from));
    for ((from, to), cell) in moved.zip(&cells) {
        cell.place(from, to);
    }
    let new_width = cells.iter().map(|cell| cell.to[2]).max()?;
    let new_height = cells.iter().map(|cell| cell.to[3]).max()?;
    let size = (new_width as usize, new_height as usize);
    let reduced = shrink(pixels, width as usize, &cells, size);
    let flags = tex.header.flags_raw;
    let texture = GpuTexture::from_rgba_pixels(gpu, new_width, new_height, &reduced, flags, label);
    gpu.record_texture_upload_bytes(reduced.len());
    Some(texture)
}

impl FrameCell {
    /// `None` if the frame is empty or outside of the page.
    fn new(frame: &TexSpriteFrame, page: (u32, u32), scale: f32) -> Option<Self> {
        // Frames can be stored rotated, so their sides go in any direction.
        let bounds = |start: f32, a: f32, b: f32, limit: u32| {
            let ends = [start, start + a, start + b, start + a + b];
            let low = ends.into_iter().fold(f32::INFINITY, f32::min).round();
            let high = ends.into_iter().fold(0.0, f32::max).round();
            (low >= 0.0 && low < high && high <= limit as f32).then_some((low as u32, high as u32))
        };
        let (left, right) = bounds(frame.x, frame.width, frame.height_x, page.0)?;
        let (top, bottom) = bounds(frame.y, frame.width_y, frame.height, page.1)?;
        // Neighbours share their edges, also after rounding.
        let edge = |v: u32| (v as f32 * scale).round() as u32;
        Some(Self {
            from: [left, top, right, bottom],
            to: [
                edge(left),
                edge(top),
                edge(right).max(edge(left) + 1),
                edge(bottom).max(edge(top) + 1),
            ],
        })
    }

    /// Original texels per reduced texel.
    fn ratio(&self) -> [f32; 2] {
        [0, 1].map(|i| {
            (self.from[i + 2] - self.from[i]) as f32 / (self.to[i + 2] - self.to[i]) as f32
        })
    }

    /// Puts in `to` the rectangle that `from` has in the reduced page.
    fn place(&self, from: &TexSpriteFrame, to: &mut TexSpriteFrame) {
        let [x, y] = self.ratio();
        to.x = self.to[0] as f32 + (from.x - self.from[0] as f32) / x;
        to.y = self.to[1] as f32 + (from.y - self.from[1] as f32) / y;
        to.width = from.width / x;
        to.height_x = from.height_x / x;
        to.width_y = from.width_y / y;
        to.height = from.height / y;
    }

    /// Writes the part of the frame that falls in line `y` of the reduced page.
    fn shrink_line(
        &self,
        page: &[u8],
        page_width: usize,
        y: u32,
        sums: &mut Vec<[f32; 4]>,
        line: &mut [u8],
    ) {
        // So that fully transparent texels keep their color.
        const MIN_WEIGHT: f32 = 0.01;
        let [ratio_x, ratio_y] = self.ratio();
        let [left, top, right, bottom] = self.from.map(|v| v as usize);
        sums.clear();
        sums.resize(right - left, [0.0; 4]);
        let start = (y - self.to[1]) as f32 * ratio_y;
        for (row, weight) in covered(start, start + ratio_y, bottom - top) {
            let first = ((top + row) * page_width + left) * 4;
            for (sum, texel) in sums.iter_mut().zip(page[first..].as_chunks::<4>().0) {
                let alpha = (f32::from(texel[3]) + MIN_WEIGHT) * weight;
                sum[0] += f32::from(texel[0]) * alpha;
                sum[1] += f32::from(texel[1]) * alpha;
                sum[2] += f32::from(texel[2]) * alpha;
                sum[3] += alpha;
            }
        }
        let cells = &mut line[self.to[0] as usize * 4..self.to[2] as usize * 4];
        for (x, out) in cells.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let start = x as f32 * ratio_x;
            let mut total = [0.0f32; 4];
            for (column, weight) in covered(start, start + ratio_x, sums.len()) {
                for (total, sum) in total.iter_mut().zip(sums[column]) {
                    *total += sum * weight;
                }
            }
            for channel in 0..3 {
                out[channel] = (total[channel] / total[3]).round() as u8;
            }
            out[3] = (total[3] / (ratio_x * ratio_y) - MIN_WEIGHT).round() as u8;
        }
    }
}

/// Texels between `start` and `end`, with the part of each that is inside.
fn covered(start: f32, end: f32, limit: usize) -> impl Iterator<Item = (usize, f32)> {
    let last = (end.ceil() as usize).min(limit);
    ((start as usize).min(limit - 1)..last).map(move |i| {
        let weight = end.min(i as f32 + 1.0) - start.max(i as f32);
        (i, weight.max(1e-6))
    })
}

/// Reduces every frame on its own, so that none takes color from its neighbours.
fn shrink(page: &[u8], page_width: usize, cells: &[FrameCell], size: (usize, usize)) -> Vec<u8> {
    let (width, height) = size;
    let mut out = vec![0u8; width * height * 4];
    let threads = std::thread::available_parallelism().map_or(4, std::num::NonZeroUsize::get);
    let lines_each = height.div_ceil(threads);
    std::thread::scope(|scope| {
        for (part, lines) in out.chunks_mut(lines_each * width * 4).enumerate() {
            scope.spawn(move || {
                let mut sums = Vec::new();
                for (i, line) in lines.chunks_exact_mut(width * 4).enumerate() {
                    let y = (part * lines_each + i) as u32;
                    for cell in cells.iter().filter(|c| (c.to[1]..c.to[3]).contains(&y)) {
                        cell.shrink_line(page, page_width, y, &mut sums, line);
                    }
                }
            });
        }
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(x: f32, y: f32, width: f32, height: f32) -> TexSpriteFrame {
        TexSpriteFrame {
            image_id: 0,
            frame_time: 0.1,
            x,
            y,
            width,
            width_y: 0.0,
            height_x: 0.0,
            height,
        }
    }

    #[test]
    fn a_frame_table_without_images_is_not_a_sheet() {
        let gpu = GpuContext::new(
            GpuContext::create_instance(Default::default()),
            None,
            Default::default(),
        )
        .expect("headless GPU context");
        let mut bytes =
            frame_pkg::build_synthetic_tex_v3(0, 0, 4, 4, 4, 4, -1, false, &[255u8; 64]);
        bytes.extend_from_slice(b"TEXS0002\0");
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        for value in [0.1f32, 0.0, 0.0, 4.0, 0.0, 0.0, 4.0] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        let mut tex = TexFile::from_bytes(&bytes).expect("tex");
        assert!(SpriteSheet::load(&gpu, &tex, "whole", &[]).is_some());
        tex.images.clear();
        assert!(SpriteSheet::load(&gpu, &tex, "empty", &[]).is_none());
    }

    #[test]
    fn frames_shrink_without_mixing_with_their_neighbours() {
        // Two frames of 5x4 side by side: opaque red, and green that is half transparent.
        let (red, green) = ([200, 0, 0, 255], [0, 100, 0, 128]);
        let row = [[red; 5], [green; 5]].concat().concat();
        let page = row.repeat(4);
        let frames = [frame(0.0, 0.0, 5.0, 4.0), frame(5.0, 0.0, 5.0, 4.0)];
        let cells = [0, 1].map(|i| FrameCell::new(&frames[i], (10, 4), 0.5).expect("cell"));
        assert_eq!(cells[0].to, [0, 0, 3, 2]);
        assert_eq!(cells[1].to, [3, 0, 5, 2]);
        let small = shrink(&page, 10, &cells, (5, 2));
        assert_eq!(
            small,
            [vec![red; 3], vec![green; 2]].concat().concat().repeat(2)
        );

        let mut moved = frames[1].clone();
        cells[1].place(&frames[1], &mut moved);
        assert_eq!(
            [moved.x, moved.y, moved.width, moved.height],
            [3.0, 0.0, 2.0, 2.0]
        );
    }

    #[test]
    fn transparent_texels_do_not_darken_the_edges() {
        // Half of each reduced texel is transparent black.
        let page = [[240, 120, 60, 254], [0, 0, 0, 0]].concat().repeat(4);
        let cell = FrameCell::new(&frame(0.0, 0.0, 4.0, 2.0), (4, 2), 0.5).expect("cell");
        assert_eq!(
            shrink(&page, 4, &[cell], (2, 1)),
            [240, 120, 60, 127].repeat(2)
        );
    }

    #[test]
    fn rotated_frames_keep_their_direction() {
        let rotated = TexSpriteFrame {
            width: 0.0,
            width_y: -8.0,
            height_x: 4.0,
            height: 0.0,
            ..frame(2.0, 8.0, 0.0, 0.0)
        };
        let cell = FrameCell::new(&rotated, (8, 8), 0.5).expect("cell");
        assert_eq!((cell.from, cell.to), ([2, 0, 6, 8], [1, 0, 3, 4]));
        let mut moved = rotated.clone();
        cell.place(&rotated, &mut moved);
        assert_eq!([moved.x, moved.y], [1.0, 4.0]);
        assert_eq!([moved.width_y, moved.height_x], [-4.0, 2.0]);
        assert!(FrameCell::new(&frame(6.0, 0.0, 4.0, 4.0), (8, 8), 0.5).is_none());
    }

    #[test]
    fn sheets_are_reduced_to_what_the_largest_layer_shows() {
        let layer = |scale, size| ShownSize { scale, size };
        let frame_size = [800.0, 600.0];
        assert_eq!(needed_scale(frame_size, &[]), None);
        let small = layer(0.2, None);
        assert_eq!(needed_scale(frame_size, &[small]), Some(0.25));
        // A layer twice the size of the frame.
        let large = layer(0.2, Some([1600.0, 600.0]));
        assert_eq!(needed_scale(frame_size, &[small, large]), Some(0.5));
        for whole in [layer(0.7, None), layer(f32::INFINITY, None)] {
            assert_eq!(needed_scale(frame_size, &[small, whole]), None);
        }
    }
}
