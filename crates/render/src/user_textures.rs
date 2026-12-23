//! Pictures that replace a material's texture (`usertextures`): the ones the user picks in the
//! wallpaper's options, and the cover of the music that is playing.

use std::cell::{Cell, RefCell};
use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;

use frame_pkg::TexFile;
use frame_script::MediaThumbnailInfo;
use image::{DynamicImage, ImageDecoder, ImageReader, RgbaImage};
use serde_json::Value;

use crate::context::GpuContext;
use crate::texture::GpuTexture;

/// Covers are drawn at this size, whatever the size of the original.
const COVER_SIZE: u32 = 512;
/// Largest picture or video file read from the user's disk.
const MAX_FILE_BYTES: u64 = 512 * 1024 * 1024;

/// What a texture slot takes its picture from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UserTexture {
    /// A `scenetexture` property.
    Property(String),
    /// The cover of the music that is playing.
    Cover,
    /// The cover of the previous track.
    PreviousCover,
}

/// Reads a `usertextures` list: one entry per texture slot.
pub(crate) fn parse_user_textures(list: Option<&Value>) -> Vec<Option<UserTexture>> {
    let parse = |entry: &Value| {
        let name = entry
            .as_str()
            .or_else(|| entry.get("name").and_then(Value::as_str))
            .filter(|name| !name.is_empty())?;
        Some(match name {
            "$mediaThumbnail" => UserTexture::Cover,
            "$mediaPreviousThumbnail" => UserTexture::PreviousCover,
            _ => UserTexture::Property(name.to_string()),
        })
    };
    list.and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(parse)
        .collect()
}

/// A picture or video of the user's.
pub(crate) enum UserMedia {
    Picture(RgbaImage),
    Video(Vec<u8>),
}

/// Reads the file at `path`, reducing pictures to at most `max_dim` pixels per side.
pub(crate) fn read_user_media(path: &Path, max_dim: u32) -> Result<UserMedia, String> {
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("not a file".into());
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err("the file is too large".into());
    }
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    // MP4 and WebM.
    if bytes.get(4..8) == Some(b"ftyp") || bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return Ok(UserMedia::Video(bytes));
    }
    let picture = decode_picture(&bytes)?;
    let (width, height) = (picture.width(), picture.height());
    let picture = if width.max(height) > max_dim {
        picture.resize(max_dim, max_dim, image::imageops::FilterType::Triangle)
    } else {
        picture
    };
    Ok(UserMedia::Picture(picture.into_rgba8()))
}

fn decode_picture(bytes: &[u8]) -> Result<DynamicImage, String> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| e.to_string())?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16384);
    limits.max_image_height = Some(16384);
    limits.max_alloc = Some(512 * 1024 * 1024);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().map_err(|e| e.to_string())?;
    // Phone cameras store the picture lying down and how to turn it.
    let orientation = decoder.orientation().map_err(|e| e.to_string())?;
    let mut picture = DynamicImage::from_decoder(decoder).map_err(|e| e.to_string())?;
    picture.apply_orientation(orientation);
    Ok(picture)
}

/// Uploads a picture that takes the place of `placeholder`, which decides the size of the layer.
pub(crate) fn upload_picture(
    gpu: &GpuContext,
    picture: &RgbaImage,
    placeholder: &GpuTexture,
    label: &str,
) -> GpuTexture {
    let mut texture = GpuTexture::from_rgba_pixels(
        gpu,
        picture.width(),
        picture.height(),
        picture.as_raw(),
        placeholder.flags,
        label,
    );
    texture.natural_size = placeholder.natural_size;
    texture
}

struct CoverSlot {
    texture: Arc<GpuTexture>,
    /// Shown while there is no cover.
    placeholder: RgbaImage,
    previous: bool,
}

/// Textures that show the cover of the music that is playing.
#[derive(Default)]
pub(crate) struct CoverTextures {
    slots: Vec<CoverSlot>,
    current: RefCell<Option<Arc<RgbaImage>>>,
    previous: RefCell<Option<Arc<RgbaImage>>>,
    /// Revision of the cover, `None` before the first one.
    revision: Cell<Option<u64>>,
    needs_upload: Cell<bool>,
}

impl CoverTextures {
    pub(crate) const fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Adds a texture that shows `placeholder` until there is a cover.
    pub(crate) fn add(
        &mut self,
        gpu: &GpuContext,
        placeholder: &GpuTexture,
        placeholder_tex: Option<&[u8]>,
        previous: bool,
    ) -> Arc<GpuTexture> {
        let pixels = placeholder_tex
            .and_then(|bytes| TexFile::from_bytes(bytes).ok())
            .and_then(|tex| tex.decode_image_to_rgba(0).ok())
            .and_then(|image| RgbaImage::from_raw(image.width, image.height, image.pixels))
            .map_or_else(
                || RgbaImage::from_pixel(COVER_SIZE, COVER_SIZE, image::Rgba([255; 4])),
                |image| square(&DynamicImage::from(image), true),
            );
        let texture = Arc::new(upload_picture(gpu, &pixels, placeholder, "media-cover"));
        self.slots.push(CoverSlot {
            texture: Arc::clone(&texture),
            placeholder: pixels,
            previous,
        });
        texture
    }

    /// Takes a new cover. Returns what scripts are told, or `None` if it is the one already shown.
    pub(crate) fn update(
        &self,
        revision: u64,
        encoded: Option<&[u8]>,
    ) -> Option<MediaThumbnailInfo> {
        if self.revision.replace(Some(revision)) == Some(revision) {
            return None;
        }
        let cover = encoded.and_then(|bytes| {
            decode_picture(bytes)
                .inspect_err(|err| tracing::warn!(%err, "failed to read the media cover"))
                .ok()
        });
        let info = cover.as_ref().map(cover_info).unwrap_or_default();
        if !self.is_empty() {
            let cover = cover.map(|image| Arc::new(square(&image, false)));
            let last = self.current.replace(cover);
            if last.is_some() {
                self.previous.replace(last);
            }
            self.needs_upload.set(true);
        }
        Some(info)
    }

    /// Writes the last cover to the textures.
    pub(crate) fn upload(&self, gpu: &GpuContext) {
        if !self.needs_upload.replace(false) {
            return;
        }
        let current = self.current.borrow();
        let previous = self.previous.borrow();
        for slot in &self.slots {
            let cover = if slot.previous { &previous } else { &current };
            slot.texture
                .write_rgba_pixels(gpu, cover.as_deref().unwrap_or(&slot.placeholder));
        }
    }
}

/// Cover-sized copy of `image`. The sides that do not fit are cut unless `stretch` is set.
fn square(image: &DynamicImage, stretch: bool) -> RgbaImage {
    let filter = image::imageops::FilterType::Triangle;
    if stretch {
        image.resize_exact(COVER_SIZE, COVER_SIZE, filter)
    } else {
        image.resize_to_fill(COVER_SIZE, COVER_SIZE, filter)
    }
    .into_rgba8()
}

/// The colors of a cover, for scripts and web pages.
#[must_use]
pub fn media_cover_info(encoded: &[u8]) -> Option<MediaThumbnailInfo> {
    decode_picture(encoded).ok().as_ref().map(cover_info)
}

fn cover_info(cover: &DynamicImage) -> MediaThumbnailInfo {
    // Pixels that share the upper 3 bits of each channel count as the same color.
    let mut groups = vec![([0.0f32; 3], 0.0f32); 512];
    for pixel in cover.thumbnail_exact(48, 48).into_rgb8().pixels() {
        let [r, g, b] = pixel.0;
        let index = usize::from(r >> 5) << 6 | usize::from(g >> 5) << 3 | usize::from(b >> 5);
        let (sum, count) = &mut groups[index];
        for (total, channel) in sum.iter_mut().zip([r, g, b]) {
            *total += f32::from(channel) / 255.0;
        }
        *count += 1.0;
    }
    groups.retain(|(_, count)| *count > 0.0);
    groups.sort_by(|a, b| b.1.total_cmp(&a.1));
    let colors: Vec<[f32; 3]> = groups
        .iter()
        .map(|(sum, count)| sum.map(|total| total / count))
        .collect();

    // The most common colors that can be told apart.
    let mut picked: Vec<[f32; 3]> = Vec::with_capacity(3);
    for color in &colors {
        let apart = |other: &[f32; 3]| {
            let distance: f32 = color.iter().zip(other).map(|(a, b)| (a - b).powi(2)).sum();
            distance.sqrt() > 0.25
        };
        if picked.len() < 3 && picked.iter().all(apart) {
            picked.push(*color);
        }
    }
    let primary = picked.first().copied().unwrap_or_default();
    let secondary = picked.get(1).copied().unwrap_or(primary);
    let tertiary = picked.get(2).copied().unwrap_or(secondary);
    let contrast = |color: [f32; 3]| {
        let (a, b) = (luminance(primary) + 0.05, luminance(color) + 0.05);
        a.max(b) / a.min(b)
    };
    let high_contrast = if contrast([1.0; 3]) >= contrast([0.0; 3]) {
        [1.0; 3]
    } else {
        [0.0; 3]
    };
    let text = [secondary, tertiary]
        .into_iter()
        .find(|color| contrast(*color) >= 4.5)
        .unwrap_or(high_contrast);
    MediaThumbnailInfo {
        has_thumbnail: true,
        primary_color: primary,
        secondary_color: secondary,
        tertiary_color: tertiary,
        text_color: text,
        high_contrast_color: high_contrast,
    }
}

/// Relative luminance as WCAG defines it.
fn luminance(color: [f32; 3]) -> f32 {
    let [r, g, b] = color.map(|c| {
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    });
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn png(width: u32, height: u32, color: impl Fn(u32, u32) -> [u8; 3]) -> Vec<u8> {
        let image = image::RgbImage::from_fn(width, height, |x, y| image::Rgb(color(x, y)));
        let mut out = Cursor::new(Vec::new());
        image
            .write_to(&mut out, image::ImageFormat::Png)
            .expect("png");
        out.into_inner()
    }

    #[test]
    fn reads_both_kinds_of_user_texture_lists() {
        let list = json!(["app1image", null, "", { "name": "$mediaThumbnail", "type": "system" }]);
        assert_eq!(
            parse_user_textures(Some(&list)),
            [
                Some(UserTexture::Property("app1image".into())),
                None,
                None,
                Some(UserTexture::Cover)
            ]
        );
        assert!(parse_user_textures(None).is_empty());
    }

    #[test]
    fn pictures_are_reduced_and_other_files_refused() {
        let dir = std::env::temp_dir().join(format!("frame-user-texture-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let picture = dir.join("photo.png");
        std::fs::write(&picture, png(400, 200, |_, _| [10, 20, 30])).expect("write");
        let Ok(UserMedia::Picture(image)) = read_user_media(&picture, 100) else {
            panic!("not a picture");
        };
        assert_eq!(image.dimensions(), (100, 50));
        let text = dir.join("notes.png");
        std::fs::write(&text, "hello").expect("write");
        assert!(read_user_media(&text, 100).is_err());
        assert!(read_user_media(&dir, 100).is_err());
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn a_cover_is_told_once_with_its_main_colors() {
        let covers = CoverTextures::default();
        assert_eq!(covers.update(0, None), Some(MediaThumbnailInfo::default()));
        assert_eq!(covers.update(0, None), None);
        // Two thirds dark blue, one third yellow.
        let cover = png(
            90,
            90,
            |x, _| {
                if x < 60 { [0, 0, 100] } else { [250, 240, 20] }
            },
        );
        let info = covers.update(1, Some(&cover)).expect("new cover");
        assert!(info.has_thumbnail);
        assert!(info.primary_color[2] > 0.3 && info.primary_color[0] < 0.1);
        assert!(info.secondary_color[0] > 0.9);
        assert_eq!(info.text_color, info.secondary_color);
        assert_eq!(info.high_contrast_color, [1.0; 3]);
    }
}
