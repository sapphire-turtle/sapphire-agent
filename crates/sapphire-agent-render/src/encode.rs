//! From what the GPU hands back to a frame's bytes.

use std::sync::LazyLock;

use sapphire_agent_core::render::FrameFormat;

const JPEG_QUALITY: u8 = 80;

/// Drop the padding the GPU adds to each row; `None` when the data does not
/// hold `width` × `height` pixels.
pub fn unpad(mut data: Vec<u8>, width: u32, height: u32) -> Option<Vec<u8>> {
    let (row, height) = (width as usize * 4, height as usize);
    let stride = data.len().checked_div(height)?;
    if row == 0 || stride < row {
        return None;
    }
    if stride > row {
        for y in 1..height {
            data.copy_within(y * stride..y * stride + row, y * row);
        }
    }
    data.truncate(row * height);
    Some(data)
}

/// The smallest rect (x, y, width, height) holding every pixel that is not
/// fully transparent.
pub fn opaque_rect(px: &[u8], width: u32) -> [u32; 4] {
    let width = width as usize;
    let (mut x0, mut x1, mut y0, mut y1) = (width, 0, None, 0);
    for (y, row) in px.chunks_exact(width * 4).enumerate() {
        let opaque = |x: &usize| row[x * 4 + 3] != 0;
        if let Some(first) = (0..width).find(opaque) {
            x0 = x0.min(first);
            x1 = x1.max((0..width).rfind(opaque).unwrap_or(first));
            y0.get_or_insert(y);
            y1 = y;
        }
    }
    match y0 {
        Some(y0) => [x0, y0, x1 - x0 + 1, y1 - y0 + 1].map(|n| n as u32),
        None => [0; 4],
    }
}

/// sRGB byte to linear light.
static LINEAR: LazyLock<[f32; 256]> = LazyLock::new(|| {
    std::array::from_fn(|i| {
        let c = i as f32 / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    })
});

fn srgb(c: f32) -> f32 {
    if c <= 0.003_130_8 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    }
}

/// The colour of a see-through pixel without its coverage, in 0..=1 sRGB.
/// The GPU blends in linear light and writes the covered colour as sRGB.
fn uncovered(c: u8, alpha: u8) -> f32 {
    srgb((LINEAR[c as usize] * 255.0 / f32::from(alpha)).min(1.0))
}

/// Turn the GPU's coverage, multiplied in linear light, into the usual
/// premultiplied alpha: each sRGB byte times its alpha.
pub fn premultiply(px: &mut [u8]) {
    for p in px.as_chunks_mut::<4>().0 {
        let a = p[3];
        if a != 0 && a != 255 {
            for c in &mut p[..3] {
                *c = (uncovered(*c, a) * f32::from(a)).round() as u8;
            }
        }
    }
}

/// How the colour of a see-through pixel was multiplied by its alpha.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Coverage {
    /// In linear light, as bevy's materials do.
    Linear,
    /// As it goes out: each sRGB byte times its alpha.
    Bytes,
}

/// Encode an unpadded picture: where it sits in the view, and its bytes.
pub fn encode(
    mut px: Vec<u8>,
    width: u32,
    height: u32,
    coverage: Coverage,
    format: FrameFormat,
) -> Result<([u32; 4], Vec<u8>), image::ImageError> {
    match format {
        FrameFormat::Jpeg => {
            let rgb: Vec<u8> = px
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|p| [p[0], p[1], p[2]])
                .collect();
            let mut out = Vec::new();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY).encode(
                &rgb,
                width,
                height,
                image::ExtendedColorType::Rgb8,
            )?;
            Ok(([0, 0, width, height], out))
        }
        FrameFormat::RgbaLz4 => {
            let rect @ [x, y, w, h] = opaque_rect(&px, width);
            if w == 0 {
                return Ok((rect, Vec::new()));
            }
            if coverage == Coverage::Linear {
                premultiply(&mut px);
            }
            let (row, left, len) = (width as usize * 4, x as usize * 4, w as usize * 4);
            let cropped: Vec<u8> = px
                .chunks_exact(row)
                .skip(y as usize)
                .take(h as usize)
                .flat_map(|r| &r[left..left + len])
                .copied()
                .collect();
            Ok((rect, lz4_flex::compress_prepend_size(&cropped)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_are_unpadded() {
        // 300 px are 1200 bytes, which the GPU pads to 1280.
        let mut data = vec![0xEE; 1280 * 2];
        data[..1200].fill(1);
        data[1280..1280 + 1200].fill(2);
        let px = unpad(data, 300, 2).unwrap();
        assert_eq!(px.len(), 300 * 2 * 4);
        assert!(px[..1200].iter().all(|b| *b == 1));
        assert!(px[1200..].iter().all(|b| *b == 2));
        assert_eq!(unpad(vec![0; 10], 300, 2), None);
    }

    fn canvas(w: u32, h: u32, opaque: &[(u32, u32)]) -> Vec<u8> {
        let mut px = vec![0; (w * h * 4) as usize];
        for (x, y) in opaque {
            px[((y * w + x) * 4 + 3) as usize] = 1;
        }
        px
    }

    #[test]
    fn crop_finds_the_opaque_rect() {
        assert_eq!(
            opaque_rect(&canvas(10, 8, &[(2, 6), (7, 3)]), 10),
            [2, 3, 6, 4]
        );
        assert_eq!(
            opaque_rect(&canvas(10, 8, &[(0, 0), (9, 7)]), 10),
            [0, 0, 10, 8]
        );
        assert_eq!(opaque_rect(&canvas(10, 8, &[]), 10), [0, 0, 0, 0]);
    }

    #[test]
    fn a_half_covered_white_pixel_stays_white() {
        // White over nothing at half coverage: linear 0.5, which sRGB writes
        // as 188.
        let mut px = vec![188, 188, 188, 128, 0, 0, 0, 0, 10, 20, 30, 255];
        premultiply(&mut px);
        assert!(px[0].abs_diff(128) <= 1, "{}", px[0]);
        assert_eq!(px[3], 128);
        assert_eq!(px[4..], [0, 0, 0, 0, 10, 20, 30, 255]);
    }

    #[test]
    fn a_transparent_frame_is_cropped_and_unpacks() {
        let mut px = vec![0; 4 * 4 * 4];
        px[(4 + 2) * 4..(4 + 3) * 4].copy_from_slice(&[9, 8, 7, 255]);
        let (rect, bytes) = encode(px, 4, 4, Coverage::Linear, FrameFormat::RgbaLz4).unwrap();
        assert_eq!(rect, [2, 1, 1, 1]);
        assert_eq!(
            lz4_flex::decompress_size_prepended(&bytes).unwrap(),
            [9, 8, 7, 255]
        );
        let (rect, bytes) =
            encode(vec![0; 64], 4, 4, Coverage::Linear, FrameFormat::RgbaLz4).unwrap();
        assert_eq!((rect, bytes.len()), ([0, 0, 0, 0], 0));
    }

    #[test]
    fn a_jpeg_covers_the_whole_view() {
        let (rect, bytes) = encode(
            vec![255; 16 * 8 * 4],
            16,
            8,
            Coverage::Linear,
            FrameFormat::Jpeg,
        )
        .unwrap();
        assert_eq!(rect, [0, 0, 16, 8]);
        let img = image::load_from_memory(&bytes).unwrap();
        assert_eq!((img.width(), img.height()), (16, 8));
    }
}
