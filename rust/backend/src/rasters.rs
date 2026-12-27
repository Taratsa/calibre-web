//! Raster processing shared by book covers and gallery crops.
use anyhow::{Context, Result, ensure};
use image::{ImageReader, RgbImage, codecs::jpeg::JpegEncoder};
use std::collections::BTreeMap;
use std::io::{BufRead, BufWriter, Cursor, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use tokio::sync::{OwnedMutexGuard, OwnedSemaphorePermit, Semaphore};

/// Largest image accepted from an upload or from a newly added book file. Covers already in the library may be larger.
const NEW_IMAGE_MAX_PIXELS: u64 = 40_000_000;
const COVER_CONVERSIONS: u32 = 2;
static COVERS: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(COVER_CONVERSIONS as usize)));
static IN_FLIGHT: Mutex<BTreeMap<PathBuf, Weak<tokio::sync::Mutex<()>>>> =
    Mutex::new(BTreeMap::new());

/// Hold this while producing `target`, and check for the file again once it is granted: concurrent cache misses then
/// decode the source once.
pub(crate) async fn single_flight(target: &Path) -> OwnedMutexGuard<()> {
    let lock = {
        let mut map = IN_FLIGHT.lock().unwrap_or_else(|e| e.into_inner());
        match map.get(target).and_then(Weak::upgrade) {
            Some(lock) => lock,
            None => {
                map.retain(|_, lock| lock.strong_count() > 0);
                let lock = Arc::default();
                map.insert(target.to_owned(), Arc::downgrade(&lock));
                lock
            }
        }
    };
    lock.lock_owned().await
}

/// A slot for decoding a cover. An oversized source takes every slot, so only one is in memory at a time.
pub(crate) async fn cover_permit(source: &Path) -> OwnedSemaphorePermit {
    let large = image::image_dimensions(source)
        .is_ok_and(|(w, h)| u64::from(w) * u64::from(h) > NEW_IMAGE_MAX_PIXELS);
    let slots = if large { COVER_CONVERSIONS } else { 1 };
    Arc::clone(&COVERS)
        .acquire_many_owned(slots)
        .await
        .expect("the cover semaphore is never closed")
}

/// Whether a new image's header declares more than [`NEW_IMAGE_MAX_PIXELS`]. Nothing is decoded.
pub(crate) fn oversized(bytes: &[u8]) -> bool {
    ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()
        .and_then(|reader| reader.into_dimensions().ok())
        .is_some_and(|(w, h)| u64::from(w) * u64::from(h) > NEW_IMAGE_MAX_PIXELS)
}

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
    fn only_images_over_the_pixel_budget_are_oversized() {
        // A PNG header is enough: the check must not need pixel data.
        let header = |width: u32, height: u32| {
            let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
            bytes.extend(width.to_be_bytes());
            bytes.extend(height.to_be_bytes());
            bytes.extend([8, 2, 0, 0, 0]);
            let mut crc = flate2::Crc::new();
            crc.update(&bytes[12..]);
            bytes.extend(crc.sum().to_be_bytes());
            bytes.extend(b"\0\0\0\0IDAT\x35\xaf\x06\x1e");
            bytes
        };
        assert!(oversized(&header(8000, 5001)));
        assert!(!oversized(&header(8000, 5000)));
        assert!(!oversized(b"not an image"));
    }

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
