//! Raster processing shared by book covers and gallery crops.
use anyhow::{Context, Result, ensure};
use image::{ImageReader, RgbImage, codecs::jpeg::JpegEncoder};
use std::io::{BufRead, BufWriter, Cursor, Seek, Write};
use std::path::Path;

/// Allow existing oversized scans (including 8667 × 13000) but reject extreme dimensions before decoding.
fn decode(reader: impl BufRead + Seek) -> Result<RgbImage> {
    let mut reader = ImageReader::new(reader).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16383);
    limits.max_image_height = Some(16383);
    reader.limits(limits);
    let image = reader.decode()?;
    if !image.color().has_alpha() {
        return Ok(image.into_rgb8());
    }
    let rgba = image.into_rgba8();
    Ok(RgbImage::from_fn(rgba.width(), rgba.height(), |x, y| {
        let [r, g, b, a] = rgba.get_pixel(x, y).0;
        image::Rgb([r, g, b].map(|c| 255 - ((u16::from(255 - c) * u16::from(a) + 127) / 255) as u8))
    }))
}

pub(crate) fn open(path: &Path) -> Result<RgbImage> {
    decode(std::io::BufReader::new(std::fs::File::open(path)?))
        .with_context(|| format!("decoding {}", path.display()))
}

pub(crate) fn from_bytes(bytes: &[u8]) -> Result<RgbImage> {
    decode(Cursor::new(bytes))
}

pub(crate) fn jpeg(image: &RgbImage, path: &Path) -> Result<()> {
    let mut out = BufWriter::new(std::fs::File::create(path)?);
    JpegEncoder::new_with_quality(&mut out, 92).encode_image(image)?;
    out.flush()?;
    Ok(())
}

pub(crate) fn webp(rgb: &[u8], width: u32, height: u32, quality: f32) -> Result<webp::WebPMemory> {
    ensure!(
        (1..=16383).contains(&width) && (1..=16383).contains(&height),
        "invalid WebP dimensions"
    );
    ensure!(
        rgb.len() == (width * height * 3) as usize,
        "invalid RGB buffer length"
    );
    webp::Encoder::from_rgb(rgb, width, height)
        .encode_simple(false, quality)
        .map_err(|error| anyhow::anyhow!("encoding WebP: {error:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transparent_cover_pixels_are_composited_on_white() {
        let mut bytes = Cursor::new(Vec::new());
        image::RgbaImage::from_raw(2, 1, vec![0, 0, 0, 0, 255, 0, 0, 128])
            .unwrap()
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        let rgb = from_bytes(bytes.get_ref()).unwrap();
        assert_eq!(rgb.as_raw(), &[255, 255, 255, 255, 127, 127]);
    }
}
