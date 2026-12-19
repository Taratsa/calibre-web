//! Galeri scan: finds photographs on the pages of the library's PDFs with the RF-DETR detector and stores each one as
//! a lossy WebP crop in the gallery database (`crate::gallery`).
//!
//! A page is rendered by `pdftoppm -singlefile -scale-to 1800` (no output prefix, so the PNM comes back on stdout),
//! run through [`rfdetr_photo::Detector`] at [`THRESHOLD`], and the crops plus the page counter are written in one
//! transaction. A page with no photograph is still counted, so a re-run resumes at the first page not yet looked at.
//! `scans.done` is that counter (pages 1..=done are finished); `scans.source` is the file identity, and a changed
//! source drops the book's photos and starts over. A failure on one book is kept, the scan goes on with the other
//! books, and the run ends in an error that lists every failure; whatever was committed stays.

use crate::settings::Settings;
use anyhow::{Context, Result, anyhow, bail};
use image::RgbImage;
use rusqlite::{OptionalExtension, params};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Detector score threshold.
const THRESHOLD: f32 = 0.65;
/// Long side of the rendered page, in pixels.
const PAGE_SCALE: &str = "1800";
const DEFAULT_MODEL: &str = "/app/calibre-web/assets/sentiment_model/rfdetr-medium.onnx";

struct PdfBook {
    id: i64,
    path: PathBuf,
}

struct Run<'a, P: Fn(f64, String), C: Fn() -> bool> {
    app: &'a Path,
    limit: usize,
    progress: P,
    cancelled: C,
    detector: Option<rfdetr_photo::Detector>,
    pages: usize,
    photos: usize,
    skipped: usize,
}

/// Scan the PDFs of one book (`book`) or of the whole library for photographs. `limit` caps the pages newly processed
/// in this run (`0` is unlimited); `progress` gets a fraction in `0..=1` and a message; `cancelled` is polled before
/// every page.
pub fn scan(
    app: &Path,
    settings: &Settings,
    book: Option<i64>,
    limit: usize,
    progress: impl Fn(f64, String),
    cancelled: impl Fn() -> bool,
) -> Result<String> {
    let books = pdf_books(settings, book)?;
    if let Some(id) = book
        && books.is_empty()
    {
        bail!("book {id} has no PDF");
    }
    let mut run = Run {
        app,
        limit,
        progress,
        cancelled,
        detector: None,
        pages: 0,
        photos: 0,
        skipped: 0,
    };
    let total = books.len();
    let mut failures = Vec::new();
    let mut stopped = None;
    for (index, pdf) in books.iter().enumerate() {
        if (run.cancelled)() {
            stopped = Some("cancelled");
            break;
        }
        if run.limit > 0 && run.pages >= run.limit {
            stopped = Some("page limit reached");
            break;
        }
        if let Err(error) = run.book(pdf, index, total) {
            if run.detector.is_none() && is_model_error(&error) {
                // Nothing can be scanned without the model; every other book would fail the same way.
                return Err(error);
            }
            failures.push(format!("book {}: {error:#}", pdf.id));
        }
    }
    let mut summary = format!(
        "{} page(s) scanned, {} photo(s) found, {} book(s) already complete",
        run.pages, run.photos, run.skipped
    );
    if let Some(reason) = stopped {
        summary.push_str(&format!(", stopped: {reason}"));
    }
    if !failures.is_empty() {
        bail!(
            "{summary}; {} book(s) failed: {}",
            failures.len(),
            failures.join("; ")
        );
    }
    (run.progress)(1.0, summary.clone());
    Ok(summary)
}

#[derive(Debug)]
struct ModelError;

impl std::fmt::Display for ModelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("photo detector unavailable")
    }
}

impl std::error::Error for ModelError {}

fn is_model_error(error: &anyhow::Error) -> bool {
    error.downcast_ref::<ModelError>().is_some()
}

impl<P: Fn(f64, String), C: Fn() -> bool> Run<'_, P, C> {
    fn book(&mut self, pdf: &PdfBook, index: usize, total: usize) -> Result<()> {
        let source = crate::gallery::source(&pdf.path)
            .with_context(|| format!("reading {}", pdf.path.display()))?;
        let mut conn = crate::gallery::open(self.app)?;
        let known: Option<(String, i64, i64)> = conn
            .query_row(
                "SELECT source, done, pages FROM scans WHERE book = ?1",
                [pdf.id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let (mut done, pages) = match known {
            Some((stored, done, pages)) if stored == source => (done, pages),
            other => {
                let pages = page_count(&pdf.path)?;
                let tx = conn.transaction()?;
                if other.is_some() {
                    tx.execute("DELETE FROM photos WHERE book = ?1", [pdf.id])?;
                }
                tx.execute(
                    "INSERT INTO scans (book, source, done, pages) VALUES (?1, ?2, 0, ?3)
                     ON CONFLICT(book) DO UPDATE SET source = ?2, done = 0, pages = ?3",
                    params![pdf.id, source, pages],
                )?;
                tx.commit()?;
                (0, pages)
            }
        };
        if done >= pages {
            self.skipped += 1;
            return Ok(());
        }
        while done < pages {
            if (self.cancelled)() || (self.limit > 0 && self.pages >= self.limit) {
                break;
            }
            let page = done + 1;
            let fraction = if self.limit > 0 {
                self.pages as f64 / self.limit as f64
            } else {
                (index as f64 + done as f64 / pages as f64) / total as f64
            };
            (self.progress)(
                fraction.min(0.999),
                format!(
                    "Book {} page {page}/{pages} ({} photo(s) so far)",
                    pdf.id, self.photos
                ),
            );
            let crops = self
                .page_crops(&pdf.path, page)
                .with_context(|| format!("page {page}"))?;
            let tx = conn.transaction()?;
            for crop in &crops {
                tx.execute(
                    "INSERT INTO photos (book, page, width, height, score, image) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![pdf.id, page, crop.width, crop.height, crop.score, crop.image],
                )?;
            }
            tx.execute(
                "UPDATE scans SET done = ?2 WHERE book = ?1",
                params![pdf.id, page],
            )?;
            tx.commit()?;
            self.photos += crops.len();
            self.pages += 1;
            done = page;
        }
        Ok(())
    }

    fn detector(&mut self) -> Result<&mut rfdetr_photo::Detector> {
        if self.detector.is_none() {
            let model = std::env::var("PHOTO_MODEL_PATH")
                .ok()
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| DEFAULT_MODEL.to_owned());
            let threads = std::thread::available_parallelism()
                .map_or(1, |count| count.get() / 2)
                .clamp(1, 4);
            let environment = taratsa_text::onnx_environment().map_err(anyhow::Error::msg);
            let detector = environment.and_then(|environment| {
                rfdetr_photo::Detector::with_environment(environment, &model, threads)
            });
            self.detector = Some(
                detector
                    .with_context(|| format!("loading photo model {model}"))
                    .map_err(|error| error.context(ModelError))?,
            );
        }
        self.detector
            .as_mut()
            .ok_or_else(|| anyhow!("photo detector unavailable"))
    }

    fn page_crops(&mut self, pdf: &Path, page: i64) -> Result<Vec<Crop>> {
        let image = render_page(pdf, page)?;
        let detections = self.detector()?.detect(&image, THRESHOLD)?;
        let (page_w, page_h) = image.dimensions();
        let mut crops = Vec::with_capacity(detections.len());
        for (x1, y1, x2, y2, score) in detections {
            let left = x1.max(0.0).floor() as u32;
            let top = y1.max(0.0).floor() as u32;
            let right = (x2.max(0.0).ceil() as u32).min(page_w);
            let bottom = (y2.max(0.0).ceil() as u32).min(page_h);
            if right <= left || bottom <= top {
                continue;
            }
            let (width, height) = (right - left, bottom - top);
            let crop = image::imageops::crop_imm(&image, left, top, width, height).to_image();
            let image = encode_webp(crop.as_raw(), width, height).context("encoding photo crop")?;
            crops.push(Crop {
                width,
                height,
                score: f64::from(score),
                image,
            });
        }
        Ok(crops)
    }
}

struct Crop {
    width: u32,
    height: u32,
    score: f64,
    image: Vec<u8>,
}

/// The PDF format of every book (or of `book`), by id.
fn pdf_books(settings: &Settings, book: Option<i64>) -> Result<Vec<PdfBook>> {
    let metadata = settings.metadata_db();
    let conn = crate::settings::open_read_only(&metadata)
        .with_context(|| format!("opening {}", metadata.display()))?;
    let mut statement = conn.prepare(
        "SELECT b.id, b.path, d.name FROM books b JOIN data d ON d.book = b.id
         WHERE upper(d.format) = 'PDF' AND (?1 IS NULL OR b.id = ?1) ORDER BY b.id",
    )?;
    let rows = statement
        .query_map([book], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                row.get::<_, Option<String>>(2)?.unwrap_or_default(),
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let library = settings.book_path();
    Ok(rows
        .into_iter()
        .map(|(id, folder, name)| PdfBook {
            id,
            path: find_pdf(&library.join(folder), &name),
        })
        .collect())
}

/// The stored file name, else the same name in another case (some library folders differ by case). A file that does
/// not exist comes back as the stored name, so the book fails with the missing path in the message.
fn find_pdf(directory: &Path, name: &str) -> PathBuf {
    let direct = directory.join(format!("{name}.pdf"));
    if direct.is_file() {
        return direct;
    }
    let wanted = format!("{name}.pdf").to_lowercase();
    std::fs::read_dir(directory)
        .ok()
        .and_then(|entries| {
            entries.flatten().find_map(|entry| {
                (entry.file_name().to_string_lossy().to_lowercase() == wanted
                    && entry.file_type().is_ok_and(|kind| kind.is_file()))
                .then(|| entry.path())
            })
        })
        .unwrap_or(direct)
}

fn page_count(pdf: &Path) -> Result<i64> {
    if let Ok(metadata) = lopdf::Document::load_metadata(pdf)
        && metadata.page_count > 0
    {
        return Ok(i64::from(metadata.page_count));
    }
    let output = Command::new("pdfinfo")
        .arg(pdf)
        .output()
        .context("running pdfinfo")?;
    if !output.status.success() {
        bail!(
            "pdfinfo failed for {}: {}",
            pdf.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| line.strip_prefix("Pages:")?.trim().parse::<i64>().ok())
        .filter(|pages| *pages > 0)
        .ok_or_else(|| anyhow!("{} has no readable page count", pdf.display()))
}

fn render_page(pdf: &Path, page: i64) -> Result<RgbImage> {
    let page_arg = page.to_string();
    let output = Command::new("pdftoppm")
        .args([
            "-f",
            &page_arg,
            "-l",
            &page_arg,
            "-singlefile",
            "-scale-to",
            PAGE_SCALE,
        ])
        .arg(pdf)
        .output()
        .context("running pdftoppm")?;
    if !output.status.success() {
        bail!(
            "pdftoppm failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    parse_ppm(&output.stdout)
}

/// Binary PNM (`P6`, 8 bit) as `pdftoppm` writes it.
/// Lossy WebP of raw 8-bit RGB samples through ImageMagick (the `image` crate only writes lossless WebP).
fn encode_webp(rgb: &[u8], width: u32, height: u32) -> Result<Vec<u8>> {
    let mut child = Command::new("convert")
        .args([
            "-size",
            &format!("{width}x{height}"),
            "-depth",
            "8",
            "rgb:-",
        ])
        .args([
            "-colorspace",
            "sRGB",
            "-quality",
            crate::thumbnail_job::WEBP_QUALITY,
        ])
        .args(["-define", "webp:method=4", "webp:-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("running convert")?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("convert has no stdin"))?;
    // Feed stdin on its own thread while `wait_with_output` drains stdout and stderr, so neither pipe can fill up.
    let (written, output) = std::thread::scope(|scope| {
        let writer = scope.spawn(move || stdin.write_all(rgb));
        let output = child.wait_with_output();
        (writer.join(), output)
    });
    let output = output.context("waiting for convert")?;
    if !output.status.success() {
        bail!(
            "convert failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    match written {
        Ok(Ok(())) => {}
        Ok(Err(error)) => return Err(error).context("writing pixels to convert"),
        Err(_) => bail!("convert stdin writer panicked"),
    }
    let webp = output.stdout;
    if webp.len() < 12 || &webp[..4] != b"RIFF" || &webp[8..12] != b"WEBP" {
        bail!("convert did not produce a WebP image");
    }
    Ok(webp)
}

fn parse_ppm(data: &[u8]) -> Result<RgbImage> {
    fn token(data: &[u8], at: &mut usize) -> Result<usize> {
        loop {
            match data.get(*at) {
                Some(b'#') => {
                    while data.get(*at).is_some_and(|byte| *byte != b'\n') {
                        *at += 1;
                    }
                }
                Some(byte) if byte.is_ascii_whitespace() => *at += 1,
                _ => break,
            }
        }
        let start = *at;
        while data.get(*at).is_some_and(u8::is_ascii_digit) {
            *at += 1;
        }
        std::str::from_utf8(&data[start..*at])?
            .parse()
            .map_err(|_| anyhow!("bad PNM header"))
    }
    if !data.starts_with(b"P6") {
        bail!("pdftoppm did not return a P6 image");
    }
    let mut at = 2;
    let width = token(data, &mut at)?;
    let height = token(data, &mut at)?;
    let maxval = token(data, &mut at)?;
    if maxval != 255 || width == 0 || height == 0 {
        bail!("unsupported PNM {width}x{height} maxval {maxval}");
    }
    // One whitespace byte separates the header from the samples.
    let start = at + 1;
    let length = width
        .checked_mul(height)
        .and_then(|pixels| pixels.checked_mul(3))
        .ok_or_else(|| anyhow!("PNM size overflow"))?;
    let samples = data
        .get(start..start + length)
        .ok_or_else(|| anyhow!("truncated PNM"))?;
    RgbImage::from_raw(
        u32::try_from(width)?,
        u32::try_from(height)?,
        samples.to_vec(),
    )
    .ok_or_else(|| anyhow!("PNM size mismatch"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crops_are_encoded_as_lossy_webp_of_the_crop_size() {
        let (width, height) = (64u32, 48u32);
        let rgb: Vec<u8> = (0..width * height * 3)
            .map(|i| (i * 7 % 251) as u8)
            .collect();
        let webp = encode_webp(&rgb, width, height).unwrap();
        assert_eq!(&webp[..4], b"RIFF");
        assert_eq!(&webp[8..12], b"WEBP");
        // A lossy file carries a `VP8 ` chunk; lossless would be `VP8L`.
        assert_eq!(&webp[12..16], b"VP8 ");
        let decoded = image::load_from_memory_with_format(&webp, image::ImageFormat::WebP).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (width, height));
    }

    #[test]
    fn a_short_pixel_buffer_fails_instead_of_storing_a_broken_image() {
        assert!(encode_webp(&[0; 10], 64, 48).is_err());
    }

    #[test]
    fn pnm_pages_parse_with_comments_and_reject_truncation() {
        let mut data = b"P6\n# c\n2 1\n255\n".to_vec();
        data.extend_from_slice(&[1, 2, 3, 4, 5, 6]);
        assert_eq!(parse_ppm(&data).unwrap().dimensions(), (2, 1));
        data.pop();
        assert!(parse_ppm(&data).is_err());
    }
}
