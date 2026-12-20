//! PNG / JPEG pages.
//!
//! The file is decoded once; each view then resamples only the part of the image it shows, straight
//! to output pixels. Reduction averages every source pixel it covers (a plain bilinear fetch would
//! skip most of them and leave thin lines broken), and magnification interpolates.

use std::path::Path;

use anyhow::{anyhow, Context, Result};
use fast_image_resize as fir;
use image::{DynamicImage, ImageDecoder, ImageReader};

use crate::render_worker::PageSource;

/// Whether `ext` (lowercase) names a raster image this module opens.
pub fn is_raster_ext(ext: &str) -> bool {
    matches!(ext, "png" | "jpg" | "jpeg")
}

pub struct RasterSource {
    /// Opaque pixels: transparency is already composited, so views don't have to carry alpha.
    rgb: fir::images::Image<'static>,
}

impl RasterSource {
    pub fn open(path: &Path) -> Result<Self> {
        // Go by the content rather than the extension: a JPEG saved as `.png` is common enough.
        let mut decoder = ImageReader::open(path)
            .and_then(|r| r.with_guessed_format())
            .context("cannot open image")?
            .into_decoder()
            .context("cannot decode image")?;
        // Cameras store the sensor's pixels and note how the camera was held in EXIF.
        let orientation = decoder
            .orientation()
            .unwrap_or(image::metadata::Orientation::NoTransforms);
        let mut img = DynamicImage::from_decoder(decoder).context("cannot decode image")?;
        img.apply_orientation(orientation);
        let (w, h) = (img.width(), img.height());
        let rgb = if img.color().has_alpha() {
            over_white(&img.into_rgba8())
        } else {
            img.into_rgb8().into_raw()
        };
        let rgb = fir::images::Image::from_vec_u8(w, h, rgb, fir::PixelType::U8x3)
            .map_err(|e| anyhow!("unusable image buffer: {e}"))?;
        Ok(Self { rgb })
    }
}

/// Composite onto white, the same paper SVG and PDF pages are drawn on.
fn over_white(img: &image::RgbaImage) -> Vec<u8> {
    img.pixels()
        .flat_map(|p| {
            let a = u32::from(p[3]);
            [0, 1, 2].map(|i| ((u32::from(p[i]) * a + 255 * (255 - a) + 127) / 255) as u8)
        })
        .collect()
}

impl PageSource for RasterSource {
    fn page_count(&self) -> usize {
        1
    }

    fn page_size(&self, _page: usize) -> Result<(f32, f32)> {
        Ok((self.rgb.width() as f32, self.rgb.height() as f32))
    }

    fn render(&self, _page: usize, viewport: [f32; 4], out_w: u32, out_h: u32) -> Result<Vec<u8>> {
        let mut out = vec![255u8; out_w as usize * out_h as usize * 4];
        let (iw, ih) = (f64::from(self.rgb.width()), f64::from(self.rgb.height()));
        let Some((x, dw, left, cw)) = span(viewport[0], viewport[2], out_w, iw) else {
            return Ok(out);
        };
        let Some((y, dh, top, ch)) = span(viewport[1], viewport[3], out_h, ih) else {
            return Ok(out);
        };

        let filter = if cw > f64::from(dw) {
            fir::FilterType::Lanczos3
        } else {
            fir::FilterType::CatmullRom
        };
        let opts = fir::ResizeOptions::new()
            .crop(left, top, cw, ch)
            .resize_alg(fir::ResizeAlg::Convolution(filter));
        let mut part = fir::images::Image::new(dw, dh, fir::PixelType::U8x3);
        fir::Resizer::new()
            .resize(&self.rgb, &mut part, &opts)
            .map_err(|e| anyhow!("image resampling failed: {e}"))?;

        for (row, src) in part.buffer().chunks_exact(dw as usize * 3).enumerate() {
            let start = ((y as usize + row) * out_w as usize + x as usize) * 4;
            let dst = &mut out[start..start + dw as usize * 4];
            for (d, s) in dst
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(src.as_chunks::<3>().0)
            {
                d[..3].copy_from_slice(s);
            }
        }
        Ok(out)
    }

    /// The whole image. "Fit width / height" then works on the image itself; blank margins in a
    /// picture are part of the picture.
    fn content_bbox(&self, page: usize) -> Option<[f32; 4]> {
        let (w, h) = self.page_size(page).ok()?;
        Some([0.0, 0.0, w, h])
    }
}

/// Along one axis: the output pixels the image covers and the source range they show, as
/// `(first output pixel, output length, source start, source length)`. `None` when out of view.
///
/// The output edges round exactly as [`fill_letterbox`](crate::fill_letterbox) rounds them, so no
/// sliver of background is left between the image and the letterbox.
fn span(origin: f32, len: f32, out: u32, image: f64) -> Option<(u32, u32, f64, f64)> {
    let (origin, len) = (f64::from(origin), f64::from(len).max(f64::MIN_POSITIVE));
    let scale = f64::from(out) / len;
    let d0 = ((-origin) * scale).round().clamp(0.0, f64::from(out));
    let d1 = ((image - origin) * scale)
        .round()
        .clamp(0.0, f64::from(out));
    if d1 <= d0 {
        return None;
    }
    let s0 = (origin + d0 / scale).clamp(0.0, image);
    let s1 = (origin + d1 / scale).clamp(0.0, image);
    (s1 > s0).then_some((d0 as u32, (d1 - d0) as u32, s0, s1 - s0))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Left half red, right half blue.
    fn two_tone(w: u32, h: u32) -> RasterSource {
        let px = (0..h)
            .flat_map(|_| {
                (0..w).flat_map(move |x| if x < w / 2 { [255, 0, 0] } else { [0, 0, 255] })
            })
            .collect();
        RasterSource {
            rgb: fir::images::Image::from_vec_u8(w, h, px, fir::PixelType::U8x3).unwrap(),
        }
    }

    fn at(buf: &[u8], w: u32, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * w + x) * 4) as usize;
        buf[i..i + 4].try_into().unwrap()
    }

    #[test]
    fn whole_image_fills_its_place_and_nothing_else() {
        // 40x20 image into 40x40: bands of 10 rows above and below stay untouched.
        let out = two_tone(40, 20)
            .render(0, [0.0, -10.0, 40.0, 40.0], 40, 40)
            .unwrap();
        assert_eq!(at(&out, 40, 5, 9), [255, 255, 255, 255]);
        assert_eq!(at(&out, 40, 5, 10), [255, 0, 0, 255]);
        assert_eq!(at(&out, 40, 35, 29), [0, 0, 255, 255]);
        assert_eq!(at(&out, 40, 35, 30), [255, 255, 255, 255]);
    }

    #[test]
    fn zoomed_view_shows_only_its_part() {
        let out = two_tone(40, 20)
            .render(0, [30.0, 5.0, 10.0, 10.0], 100, 100)
            .unwrap();
        assert!(out
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| *p == [0, 0, 255, 255]));
    }

    #[test]
    fn view_outside_the_image_is_blank() {
        let out = two_tone(40, 20)
            .render(0, [100.0, 0.0, 10.0, 10.0], 8, 8)
            .unwrap();
        assert!(out.iter().all(|&b| b == 255));
    }

    #[test]
    fn transparency_becomes_white() {
        let img = image::RgbaImage::from_raw(3, 1, vec![0, 0, 0, 0, 0, 0, 0, 255, 0, 0, 0, 128]);
        assert_eq!(
            over_white(&img.unwrap()),
            [255, 255, 255, 0, 0, 0, 127, 127, 127]
        );
    }
}
