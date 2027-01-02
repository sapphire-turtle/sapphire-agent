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

/// The picture and all its halves down to one pixel, so that it can be drawn
/// small without jagged edges.
fn levels(picture: RgbaImage) -> Vec<RgbaImage> {
    let mut levels = vec![picture];
    while let Some(last) = levels.last()
        && last.dimensions() != (1, 1)
        && !last.is_empty()
    {
        levels.push(half(last));
    }
    levels
}

fn texture(levels: &[RgbaImage], format: TextureFormat) -> Image {
    let (width, height) = levels[0].dimensions();
    let mut image = Image::new_uninit(
        Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        TextureDimension::D2,
        format,
        RenderAssetUsages::RENDER_WORLD,
    );
    image.texture_descriptor.mip_level_count = levels.len() as u32;
    image.data = Some(levels.iter().flat_map(|l| l.as_raw()).copied().collect());
    image.sampler = ImageSampler::Descriptor(ImageSamplerDescriptor::linear());
    image
}

/// A texture for bevy's own materials.
pub fn mipmapped(picture: RgbaImage) -> Image {
    texture(&levels(picture), TextureFormat::Rgba8UnormSrgb)
}

/// A texture of the bytes as they are, each colour times its alpha: then
/// nothing of a transparent pixel's colour shows at an edge.
pub fn premultiplied(picture: RgbaImage) -> Image {
    let mut levels = levels(picture);
    for px in levels.iter_mut().flat_map(|level| level.pixels_mut()) {
        let [r, g, b, a] = px.0;
        let times = |c: u8| ((u32::from(c) * u32::from(a) + 127) / 255) as u8;
        px.0 = [times(r), times(g), times(b), a];
    }
    texture(&levels, TextureFormat::Rgba8Unorm)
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
    fn a_premultiplied_picture_is_dark_where_it_is_see_through() {
        let picture = RgbaImage::from_pixel(1, 1, Rgba([200, 100, 50, 128]));
        assert_eq!(premultiplied(picture).data.unwrap(), [100, 50, 25, 128]);
    }

    #[test]
    fn every_level_is_there_down_to_one_pixel() {
        let image = mipmapped(RgbaImage::new(5, 3));
        // 5x3, 2x1, 1x1.
        assert_eq!(image.texture_descriptor.mip_level_count, 3);
        assert_eq!(image.data.unwrap().len(), (15 + 2 + 1) * 4);
    }
}
