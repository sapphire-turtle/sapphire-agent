//! Pictures from the avatar's files, ready to be drawn far smaller than they
//! are.

use std::io::Cursor;

use bevy::asset::RenderAssetUsages;
use bevy::image::{Image, ImageSampler, ImageSamplerDescriptor};
use bevy::render::render_resource::{Extent3d, TextureDimension, TextureFormat};
use image::{ImageReader, Limits, Rgba, RgbaImage};

/// The longest side of a picture, which any GPU we draw on takes.
pub const MAX_SIDE: u32 = 16384;

/// Decode a picture, by what is in it and not by its name.
pub fn read(bytes: &[u8]) -> Result<RgbaImage, String> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| e.to_string())?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    reader.limits(limits);
    Ok(reader.decode().map_err(|e| e.to_string())?.into_rgba8())
}

/// The picture at half the size, each colour counting by its opacity.
fn half(from: &RgbaImage) -> RgbaImage {
    let (width, height) = from.dimensions();
    RgbaImage::from_fn((width / 2).max(1), (height / 2).max(1), |x, y| {
        let mut sum = [0u32; 3];
        let mut alpha = 0;
        for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
            let (x, y) = ((x * 2 + dx).min(width - 1), (y * 2 + dy).min(height - 1));
            let [r, g, b, a] = from.get_pixel(x, y).0.map(u32::from);
            for (sum, c) in sum.iter_mut().zip([r, g, b]) {
                *sum += c * a;
            }
            alpha += a;
        }
        let [r, g, b] = sum.map(|c| (c + alpha / 2).checked_div(alpha).unwrap_or(0) as u8);
        Rgba([r, g, b, ((alpha + 2) / 4) as u8])
    })
}

/// A texture of the picture and all its halves, so that it can be drawn small
/// without jagged edges.
pub fn mipmapped(picture: RgbaImage) -> Image {
    let (width, height) = picture.dimensions();
    let levels = width.max(height).max(1).ilog2() + 1;
    let mut level = picture;
    let mut data = level.as_raw().clone();
    for _ in 1..levels {
        level = half(&level);
        data.extend_from_slice(&level);
    }
    let mut image = Image::new_uninit(
        Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        TextureDimension::D2,
        TextureFormat::Rgba8UnormSrgb,
        RenderAssetUsages::RENDER_WORLD,
    );
    image.texture_descriptor.mip_level_count = levels;
    image.data = Some(data);
    image.sampler = ImageSampler::Descriptor(ImageSamplerDescriptor::linear());
    image
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageFormat, Rgba};

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut out = std::io::Cursor::new(Vec::new());
        RgbaImage::new(width, height)
            .write_to(&mut out, ImageFormat::Png)
            .unwrap();
        out.into_inner()
    }

    #[test]
    fn a_broken_or_huge_picture_is_refused() {
        assert_eq!(read(&png(3, 2)).unwrap().dimensions(), (3, 2));
        assert!(read(&png(3, 2)[..30]).is_err());
        assert!(read(b"GIF89a").is_err());
        assert!(read(&png(MAX_SIDE + 1, 1)).is_err());
    }

    #[test]
    fn halving_mixes_no_colour_from_what_is_transparent() {
        let mut picture = RgbaImage::new(2, 2);
        picture.put_pixel(0, 0, Rgba([200, 100, 50, 255]));
        assert_eq!(half(&picture).get_pixel(0, 0).0, [200, 100, 50, 64]);
    }

    #[test]
    fn every_level_is_there_down_to_one_pixel() {
        let image = mipmapped(RgbaImage::new(5, 3));
        // 5x3, 2x1, 1x1.
        assert_eq!(image.texture_descriptor.mip_level_count, 3);
        assert_eq!(image.data.unwrap().len(), (15 + 2 + 1) * 4);
    }
}
