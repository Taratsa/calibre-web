//! Galeri scan: finds photographs on the pages of the library's PDFs with the RF-DETR detector and stores each one as
//! a lossy WebP crop in the gallery database (`crate::gallery`).
//!
//! A page is read from a `pdftoppm -scale-to 1800` stream (one process per remaining PDF range),
//! run through [`rfdetr_photo::Detector`] at [`THRESHOLD`], and the crops plus the page counter are written in one
//! transaction. A page with no photograph is still counted, so a re-run resumes at the first page not yet looked at.
//! `scans.done` is that counter (pages 1..=done are finished); `scans.source` is the file identity, and a changed
//! source drops the book's photos and starts over. A failure on one book is kept, the scan goes on with the other
//! books, and the run ends in an error that lists every failure; whatever was committed stays.

use crate::settings::Settings;
use anyhow::{Context, Result, anyhow, bail};
use image::RgbImage;
use rusqlite::{OptionalExtension, params};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Detector score threshold. Pages scanned earlier at 0.65 keep their crops (a scan resumes at its first unscanned page).
const THRESHOLD: f32 = 0.45;
/// Long side of the rendered page, in pixels.
const PAGE_SCALE: u32 = 1800;
/// An EPUB image smaller than this on its short side, or with fewer pixels, is an ornament or icon.
const MIN_SHORT_EDGE: u32 = 240;
const MIN_PIXELS: u64 = 100_000;
/// A strip longer than this many times its short side is a divider or banner.
const MAX_ASPECT: u32 = 5;
/// An EPUB image member is read up to this size, and decoded up to this many pixels.
const MAX_IMAGE_BYTES: u64 = 24 * 1024 * 1024;
const MAX_IMAGE_PIXELS: u64 = 40_000_000;
/// Kept images are stored at most this many pixels on the long side.
const MAX_EDGE: u32 = 1800;
/// A page scan is at least this long on its longest side and this share paper white (luma >= 230).
const PAGE_MIN_EDGE: u32 = 1000;
const PAGE_WHITE_SHARE: f64 = 0.75;
const DEFAULT_MODEL: &str = "/app/calibre-web/assets/sentiment_model/rfdetr-medium.onnx";

/// A box found on a page: `(x1, y1, x2, y2, score)` in page pixels.
type Detection = (f32, f32, f32, f32, f32);

/// Where pages are sent for detection: the model loaded in this process, or the `rfdetr_server` named by `PHOTO_URL`
/// (`rust/rfdetr_photo/src/bin/rfdetr_server.rs`, `POST /detect?threshold=`; same model, same guardrails, so the boxes
/// are the same either way).
enum Backend {
    Local(rfdetr_photo::Detector),
    Remote(RemoteDetector),
}

impl Backend {
    fn detect(&mut self, page: &RgbImage, threshold: f32) -> Result<Vec<Detection>> {
        match self {
            Self::Local(detector) => detector.detect(page, threshold),
            Self::Remote(remote) => remote.detect(page, threshold),
        }
    }
}

/// The remote detector stopped answering: every later page would fail the same way, so the scan ends and what was
/// committed stays, to be resumed once the service is back.
#[derive(Debug)]
struct DetectorDown;

impl std::fmt::Display for DetectorDown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("remote photo detector unreachable")
    }
}

impl std::error::Error for DetectorDown {}

/// Waits before each of the three retries of a request the remote detector did not answer. The server handles one page
/// at a time on CPU and can leave a connect hanging while it works, so the waits are long enough to ride that out.
const RETRY_WAITS: [std::time::Duration; 3] = [
    std::time::Duration::from_secs(5),
    std::time::Duration::from_secs(15),
    std::time::Duration::from_secs(30),
];

struct RemoteDetector {
    base: String,
    client: reqwest::blocking::Client,
    retry_waits: [std::time::Duration; 3],
}

#[derive(serde::Deserialize)]
struct RemoteReply {
    detections: Vec<RemoteBox>,
}

#[derive(serde::Deserialize)]
struct RemoteBox {
    x1: f32,
    y1: f32,
    x2: f32,
    y2: f32,
    score: f32,
}

impl RemoteDetector {
    /// The server answers `/healthz` before any page is sent; a refusal here is a configuration error, not a page error.
    fn connect(base: &str) -> Result<Self> {
        let client = reqwest::blocking::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            // One page takes 7 s on the CPU server and its requests are served one at a time.
            .timeout(std::time::Duration::from_secs(180))
            .build()?;
        let base = base.trim().trim_end_matches('/').to_owned();
        client
            .get(format!("{base}/healthz"))
            .send()
            .and_then(reqwest::blocking::Response::error_for_status)
            .with_context(|| format!("remote photo detector {base} is not answering"))?;
        Ok(Self {
            base,
            client,
            retry_waits: RETRY_WAITS,
        })
    }

    fn detect(&self, page: &RgbImage, threshold: f32) -> Result<Vec<Detection>> {
        use image::ImageEncoder;
        // Lossless, so the boxes match the in-process detector (JPEG moved scores by 0.002 on a test page).
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new_with_quality(
            &mut png,
            image::codecs::png::CompressionType::Fast,
            image::codecs::png::FilterType::Sub,
        )
        .write_image(
            page.as_raw(),
            page.width(),
            page.height(),
            image::ExtendedColorType::Rgb8,
        )?;
        let url = format!("{}/detect?threshold={threshold}", self.base);
        let mut last = None;
        // One try plus three retries, each after a longer wait; only then is the server taken to be down.
        for attempt in 0..=self.retry_waits.len() {
            if let Some(wait) = attempt.checked_sub(1).map(|i| self.retry_waits[i]) {
                std::thread::sleep(wait);
            }
            match self.client.post(&url).body(png.clone()).send() {
                // Busy (the server takes four connections): wait and ask again.
                Ok(response) if response.status() == reqwest::StatusCode::SERVICE_UNAVAILABLE => {
                    last = Some(anyhow!("remote detector busy"));
                }
                Ok(response) if response.status().is_success() => {
                    let reply: RemoteReply =
                        response.json().context("reading the detector's answer")?;
                    return Ok(reply
                        .detections
                        .into_iter()
                        .map(|b| (b.x1, b.y1, b.x2, b.y2, b.score))
                        .collect());
                }
                Ok(response) => {
                    let status = response.status();
                    let body = response.text().unwrap_or_default();
                    bail!("remote detector answered {status}: {body}");
                }
                Err(error) => last = Some(anyhow::Error::new(error)),
            }
        }
        Err(last
            .unwrap_or_else(|| anyhow!("remote detector gave no answer"))
            .context(DetectorDown))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Pdf,
    Epub,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Pdf => "pdf",
            Self::Epub => "epub",
        }
    }
}

/// One file to scan: a book's PDF or its EPUB (a book may have both, and each is scanned on its own).
struct Source {
    id: i64,
    kind: Kind,
    path: PathBuf,
}

struct Run<'a, P: Fn(f64, String), C: Fn() -> bool> {
    app: &'a Path,
    limit: usize,
    progress: P,
    cancelled: C,
    detector: Option<Backend>,
    pages: usize,
    photos: usize,
    skipped: usize,
    /// Time spent rendering and detecting (not waiting on the database), the base of the speed shown.
    busy: std::time::Duration,
}

/// `3.42 pages/s`, or nothing before a page has been timed.
fn speed(pages: usize, busy: std::time::Duration) -> Option<String> {
    let seconds = busy.as_secs_f64();
    (pages > 0 && seconds > 0.0).then(|| format!("{:.2} pages/s", pages as f64 / seconds))
}

/// `4m12s`, `1h05m`, `37s`.
fn clock(duration: std::time::Duration) -> String {
    let seconds = duration.as_secs_f64().round() as u64;
    let (hours, minutes, seconds) = (seconds / 3600, seconds % 3600 / 60, seconds % 60);
    if hours > 0 {
        format!("{hours}h{minutes:02}m")
    } else if minutes > 0 {
        format!("{minutes}m{seconds:02}s")
    } else {
        format!("{seconds}s")
    }
}

/// Scan the PDFs and EPUBs of one book (`book`) or of the whole library for photographs and illustrations. `limit` caps the pages newly processed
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
    let books = sources(settings, book)?;
    if let Some(id) = book
        && books.is_empty()
    {
        bail!("book {id} has no PDF or EPUB");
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
        busy: std::time::Duration::ZERO,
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
            if (run.detector.is_none() && is_model_error(&error))
                || error.downcast_ref::<DetectorDown>().is_some()
            {
                // Nothing can be scanned without the model; every other book would fail the same way.
                return Err(error);
            }
            failures.push(format!("book {} ({}): {error:#}", pdf.id, pdf.kind.name()));
        }
    }
    let mut summary = format!(
        "{} page(s) or image(s) scanned, {} photo(s) found, {} file(s) already complete",
        run.pages, run.photos, run.skipped
    );
    if let Some(rate) = speed(run.pages, run.busy) {
        summary.push_str(&format!(
            ", detection speed {rate} over {}",
            clock(run.busy)
        ));
    }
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
    fn book(&mut self, file: &Source, index: usize, total: usize) -> Result<()> {
        let source = crate::gallery::source(&file.path)
            .with_context(|| format!("reading {}", file.path.display()))?;
        let format = file.kind.name();
        let mut conn = crate::gallery::open(self.app)?;
        let known: Option<(String, i64, i64)> = conn
            .query_row(
                "SELECT source, done, pages FROM scans WHERE book = ?1 AND format = ?2",
                params![file.id, format],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        // An EPUB's units are its images in reading order; they are listed again on every resume, which is cheap
        // (markup only) and keeps the list in step with the file the `source` identity vouches for.
        let epub_images = match file.kind {
            Kind::Epub => Some(
                crate::ocr_epub::epub_images(&file.path)
                    .map_err(|error| anyhow!("{error}"))
                    .with_context(|| format!("listing images of {}", file.path.display()))?,
            ),
            Kind::Pdf => None,
        };
        let (mut done, pages) = match known {
            Some((stored, done, pages)) if stored == source => (done, pages),
            other => {
                let pages = match &epub_images {
                    Some(images) => images.len() as i64,
                    None => page_count(&file.path)?,
                };
                let tx = conn.transaction()?;
                if other.is_some() {
                    tx.execute(
                        "DELETE FROM photos WHERE book = ?1 AND format = ?2",
                        params![file.id, format],
                    )?;
                }
                tx.execute(
                    "INSERT INTO scans (book, format, source, done, pages) VALUES (?1, ?2, ?3, 0, ?4)
                     ON CONFLICT(book, format) DO UPDATE SET source = ?3, done = 0, pages = ?4",
                    params![file.id, format, source, pages],
                )?;
                tx.commit()?;
                (0, pages)
            }
        };
        if done >= pages {
            self.skipped += 1;
            return Ok(());
        }
        let mut archive = match file.kind {
            Kind::Epub => Some(zip::ZipArchive::new(std::fs::File::open(&file.path)?)?),
            Kind::Pdf => None,
        };
        let mut renderer = if file.kind == Kind::Pdf {
            let last = if self.limit == 0 {
                pages
            } else {
                pages.min(done.saturating_add_unsigned((self.limit - self.pages) as u64))
            };
            Some(PageStream::start(&file.path, done + 1, last)?)
        } else {
            None
        };
        while done < pages {
            if (self.cancelled)() || (self.limit > 0 && self.pages >= self.limit) {
                break;
            }
            let unit = done + 1;
            let fraction = if self.limit > 0 {
                self.pages as f64 / self.limit as f64
            } else {
                (index as f64 + done as f64 / pages as f64) / total as f64
            };
            let what = match file.kind {
                Kind::Pdf => "page",
                Kind::Epub => "image",
            };
            let rate = speed(self.pages, self.busy)
                .map(|rate| format!(", {rate}"))
                .unwrap_or_default();
            (self.progress)(
                fraction.min(0.999),
                format!(
                    "Book {} {format} {what} {unit}/{pages} ({} photo(s) so far{rate})",
                    file.id, self.photos
                ),
            );
            let started = std::time::Instant::now();
            let crops = match (&epub_images, archive.as_mut()) {
                (Some(images), Some(archive)) => {
                    let image = usize::try_from(unit - 1)
                        .ok()
                        .and_then(|at| images.get(at))
                        .ok_or_else(|| {
                            anyhow!("the EPUB lists {} images, not {unit}", images.len())
                        })?;
                    self.epub_crops(archive, image)
                        .with_context(|| format!("image {unit} ({})", image.member))?
                }
                _ => {
                    let image = renderer
                        .as_mut()
                        .expect("PDF renderer")
                        .read(unit)
                        .with_context(|| format!("page {unit}"))?;
                    let detections = self.detector()?.detect(&image, THRESHOLD)?;
                    crops_of(&image, detections)?
                }
            };
            self.busy += started.elapsed();
            let tx = conn.transaction()?;
            for crop in &crops {
                tx.execute(
                    "INSERT INTO photos (book, format, page, width, height, score, alt, image)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        file.id,
                        format,
                        unit,
                        crop.width,
                        crop.height,
                        crop.score,
                        crop.alt,
                        crop.image
                    ],
                )?;
            }
            tx.execute(
                "UPDATE scans SET done = ?3 WHERE book = ?1 AND format = ?2",
                params![file.id, format, unit],
            )?;
            tx.commit()?;
            self.photos += crops.len();
            self.pages += 1;
            done = unit;
        }
        Ok(())
    }

    fn detector(&mut self) -> Result<&mut Backend> {
        if self.detector.is_none() {
            if let Some(url) = std::env::var("PHOTO_URL")
                .ok()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
            {
                self.detector = Some(Backend::Remote(
                    RemoteDetector::connect(&url).map_err(|error| error.context(ModelError))?,
                ));
                return self
                    .detector
                    .as_mut()
                    .ok_or_else(|| anyhow!("photo detector unavailable"));
            }
            let model = std::env::var("PHOTO_MODEL_PATH")
                .ok()
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| DEFAULT_MODEL.to_owned());
            let cores = std::thread::available_parallelism().map_or(1, usize::from);
            let threads = std::env::var("PHOTO_THREADS")
                .ok()
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or_else(|| (cores / 2).min(4))
                .clamp(1, cores);
            let environment = taratsa_text::onnx_environment().map_err(anyhow::Error::msg);
            let detector = environment.and_then(|environment| {
                rfdetr_photo::Detector::with_environment(environment, &model, threads)
            });
            self.detector = Some(Backend::Local(
                detector
                    .with_context(|| format!("loading photo model {model}"))
                    .map_err(|error| error.context(ModelError))?,
            ));
        }
        self.detector
            .as_mut()
            .ok_or_else(|| anyhow!("photo detector unavailable"))
    }

    /// The crops of one EPUB image: the whole picture when it is an illustration, the detector's crops when it is a scan
    /// of a printed page, nothing when it is too small to be one (ornaments, icons, dividers).
    fn epub_crops(
        &mut self,
        archive: &mut zip::ZipArchive<std::fs::File>,
        image: &crate::ocr_epub::EpubImage,
    ) -> Result<Vec<Crop>> {
        let mut member = archive
            .by_name(&image.member)
            .with_context(|| format!("opening {}", image.member))?;
        let mut bytes = Vec::new();
        std::io::Read::take(&mut member, MAX_IMAGE_BYTES + 1).read_to_end(&mut bytes)?;
        drop(member);
        if bytes.len() as u64 > MAX_IMAGE_BYTES {
            return Ok(Vec::new());
        }
        let reader = image::ImageReader::new(std::io::Cursor::new(&bytes)).with_guessed_format()?;
        let (width, height) = reader.into_dimensions()?;
        if !illustration_size(width, height)
            || u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS
        {
            return Ok(Vec::new());
        }
        let decoded = image::load_from_memory(&bytes)?;
        let rgb = flatten_on_white(&decoded);
        if looks_like_a_text_page(&rgb) {
            let detections = self.detector()?.detect(&rgb, THRESHOLD)?;
            return crops_of(&rgb, detections);
        }
        let rgb = fit_within(rgb, MAX_EDGE);
        let (width, height) = rgb.dimensions();
        Ok(vec![Crop {
            width,
            height,
            score: None,
            alt: image.alt.clone(),
            image: encode_webp(rgb.as_raw(), width, height).context("encoding EPUB image")?,
        }])
    }
}

/// Crop each detection out of `page` and encode it.
fn crops_of(page: &RgbImage, detections: Vec<(f32, f32, f32, f32, f32)>) -> Result<Vec<Crop>> {
    let (page_w, page_h) = page.dimensions();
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
        let crop = image::imageops::crop_imm(page, left, top, width, height).to_image();
        let image = encode_webp(crop.as_raw(), width, height).context("encoding photo crop")?;
        crops.push(Crop {
            width,
            height,
            score: Some(f64::from(score)),
            alt: String::new(),
            image,
        });
    }
    Ok(crops)
}

/// An embedded image worth showing: not an icon, ornament or divider (measured on 44 real EPUB images: everything
/// shown on a page is at least 240 px on its short side).
fn illustration_size(width: u32, height: u32) -> bool {
    let (short, long) = (width.min(height), width.max(height));
    short >= MIN_SHORT_EDGE
        && u64::from(width) * u64::from(height) >= MIN_PIXELS
        && long <= short * MAX_ASPECT
}

/// Transparent pixels become white, as they would on the reader's page.
fn flatten_on_white(decoded: &image::DynamicImage) -> RgbImage {
    if !decoded.color().has_alpha() {
        return decoded.to_rgb8();
    }
    let rgba = decoded.to_rgba8();
    let mut out = RgbImage::new(rgba.width(), rgba.height());
    for (target, pixel) in out.pixels_mut().zip(rgba.pixels()) {
        let alpha = u32::from(pixel[3]);
        for channel in 0..3 {
            target[channel] =
                ((u32::from(pixel[channel]) * alpha + 255 * (255 - alpha) + 127) / 255) as u8;
        }
    }
    out
}

/// A scan of a printed page rather than an illustration: large and mostly paper white. Only those go to the
/// detector; a figure is kept whole (the detector found nothing on 41 of 44 sampled EPUB figures).
fn looks_like_a_text_page(rgb: &RgbImage) -> bool {
    let (width, height) = rgb.dimensions();
    if width.max(height) < PAGE_MIN_EDGE {
        return false;
    }
    let step = (width.max(height) / 200).max(1) as usize;
    let (mut white, mut total) = (0u64, 0u64);
    for y in (0..height).step_by(step) {
        for x in (0..width).step_by(step) {
            let [r, g, b] = rgb.get_pixel(x, y).0;
            let luma = (u32::from(r) * 299 + u32::from(g) * 587 + u32::from(b) * 114) / 1000;
            total += 1;
            white += u64::from(luma >= 230);
        }
    }
    total > 0 && white as f64 / total as f64 >= PAGE_WHITE_SHARE
}

/// Scale down so the longest side is at most `edge`; a smaller image is returned as it is.
fn fit_within(rgb: RgbImage, edge: u32) -> RgbImage {
    let long = rgb.width().max(rgb.height());
    if long <= edge {
        return rgb;
    }
    let scale = f64::from(edge) / f64::from(long);
    let width = ((f64::from(rgb.width()) * scale).round() as u32).max(1);
    let height = ((f64::from(rgb.height()) * scale).round() as u32).max(1);
    image::imageops::resize(&rgb, width, height, image::imageops::FilterType::Lanczos3)
}

struct Crop {
    width: u32,
    height: u32,
    /// The detector's confidence; `None` for a whole image kept from an EPUB (nothing chose it).
    score: Option<f64>,
    /// The author's description of an EPUB image, else empty.
    alt: String,
    image: Vec<u8>,
}

/// The PDF and EPUB formats of every book (or of `book`), by id, PDFs first within a book.
fn sources(settings: &Settings, book: Option<i64>) -> Result<Vec<Source>> {
    let metadata = settings.metadata_db();
    let conn = crate::settings::open_read_only(&metadata)
        .with_context(|| format!("opening {}", metadata.display()))?;
    let mut statement = conn.prepare(
        "SELECT b.id, b.path, d.name, upper(d.format) FROM books b JOIN data d ON d.book = b.id
         WHERE upper(d.format) IN ('PDF', 'EPUB') AND (?1 IS NULL OR b.id = ?1)
         ORDER BY b.id, upper(d.format) DESC",
    )?;
    let rows = statement
        .query_map([book], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                row.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let library = settings.book_path();
    Ok(rows
        .into_iter()
        .map(|(id, folder, name, format)| {
            let kind = if format == "EPUB" {
                Kind::Epub
            } else {
                Kind::Pdf
            };
            Source {
                id,
                kind,
                path: find_file(&library.join(folder), &name, kind.name()),
            }
        })
        .collect())
}

/// The stored file name, else the same name in another case (some library folders differ by case). A file that does
/// not exist comes back as the stored name, so the book fails with the missing path in the message.
fn find_file(directory: &Path, name: &str, extension: &str) -> PathBuf {
    let direct = directory.join(format!("{name}.{extension}"));
    if direct.is_file() {
        return direct;
    }
    let wanted = format!("{name}.{extension}").to_lowercase();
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

/// Poppler renders the next page during inference. The stdout pipe provides backpressure
/// without a thread or an unbounded image queue. Never wait with unread output on cancellation.
struct PageStream {
    child: std::process::Child,
    output: BufReader<std::process::ChildStdout>,
    last: i64,
}

impl PageStream {
    fn start(pdf: &Path, first: i64, last: i64) -> Result<Self> {
        let mut child = Command::new("pdftoppm")
            .args([
                "-f",
                &first.to_string(),
                "-l",
                &last.to_string(),
                "-scale-to",
                &PAGE_SCALE.to_string(),
            ])
            .arg(pdf)
            .stdout(Stdio::piped())
            .spawn()
            .context("running pdftoppm")?;
        let output = BufReader::new(child.stdout.take().expect("piped stdout"));
        Ok(Self {
            child,
            output,
            last,
        })
    }

    fn read(&mut self, page: i64) -> Result<RgbImage> {
        let image = read_ppm(&mut self.output)?;
        if page == self.last {
            if !self.output.fill_buf()?.is_empty() {
                bail!("unexpected data after last PDF page");
            }
            let status = self.child.wait()?;
            if !status.success() {
                bail!("pdftoppm failed: {status}");
            }
        }
        Ok(image)
    }
}

impl Drop for PageStream {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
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
            crate::gallery::WEBP_QUALITY,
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

/// Read exactly one binary P6 frame. Even whitespace and '#' are pixels after the maxval separator.
fn read_ppm(input: &mut impl BufRead) -> Result<RgbImage> {
    fn number(input: &mut impl BufRead) -> Result<u32> {
        let mut value: Option<u32> = None;
        loop {
            let mut byte = [0];
            input.read_exact(&mut byte)?;
            match byte[0] {
                b'0'..=b'9' => {
                    value = Some(
                        value
                            .unwrap_or(0)
                            .checked_mul(10)
                            .and_then(|v| v.checked_add(u32::from(byte[0] - b'0')))
                            .context("PNM size overflow")?,
                    );
                }
                b'#' if value.is_none() => {
                    input.skip_until(b'\n')?;
                }
                b if b.is_ascii_whitespace() => {
                    if let Some(n) = value {
                        return Ok(n);
                    }
                }
                _ => bail!("bad PNM header"),
            }
        }
    }
    let mut magic = [0; 2];
    input.read_exact(&mut magic)?;
    if &magic != b"P6" {
        bail!("pdftoppm did not return a P6 image");
    }
    let width = number(input)?;
    let height = number(input)?;
    let maxval = number(input)?;
    // Poppler rounds fractional pixels up, including floating-point noise at the long edge.
    if maxval != 255 || width == 0 || height == 0 || width.max(height) > PAGE_SCALE + 1 {
        bail!("unsupported PNM {width}x{height} maxval {maxval}");
    }
    let mut image = RgbImage::new(width, height);
    input.read_exact(image.as_mut()).context("truncated PNM")?;
    Ok(image)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One-connection-at-a-time HTTP server that answers each request with the next canned `(status, body)`.
    fn canned_server(
        replies: Vec<(&'static str, &'static str)>,
    ) -> (String, std::thread::JoinHandle<Vec<String>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for (status, body) in replies {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                seen.push(line.trim().to_owned());
                let mut length = 0usize;
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).unwrap();
                    let header = header.trim_end().to_ascii_lowercase();
                    if header.is_empty() {
                        break;
                    }
                    if let Some(value) = header.strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                }
                std::io::copy(
                    &mut reader.by_ref().take(length as u64),
                    &mut std::io::sink(),
                )
                .unwrap();
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
            seen
        });
        (base, handle)
    }

    #[test]
    fn the_remote_detector_retries_a_busy_server_and_reads_the_boxes() {
        let (base, server) = canned_server(vec![
            ("200 OK", "{\"ok\":true,\"provider\":\"cpu\"}"),
            ("503 Service Unavailable", "{\"error\":\"busy\"}"),
            (
                "200 OK",
                "{\"width\":8,\"height\":8,\"threshold\":0.45,\"detections\":[{\"x1\":1.5,\"y1\":2.0,\"x2\":6.0,\"y2\":7.5,\"score\":0.9123}]}",
            ),
        ]);
        let mut remote = RemoteDetector::connect(&base).unwrap();
        remote.retry_waits = [std::time::Duration::from_millis(10); 3];
        let boxes = remote.detect(&RgbImage::new(8, 8), 0.45).unwrap();
        assert_eq!(boxes, vec![(1.5, 2.0, 6.0, 7.5, 0.9123)]);
        let seen = server.join().unwrap();
        assert_eq!(seen[0], "GET /healthz HTTP/1.1");
        assert_eq!(seen[1], "POST /detect?threshold=0.45 HTTP/1.1");
        assert_eq!(
            seen[2], seen[1],
            "the busy answer is retried with the same request"
        );
    }

    #[test]
    fn a_server_error_is_a_page_error_but_an_unreachable_server_stops_the_scan() {
        let (base, server) = canned_server(vec![
            ("200 OK", "{\"ok\":true,\"provider\":\"cpu\"}"),
            ("400 Bad Request", "{\"error\":\"cannot decode image\"}"),
        ]);
        let mut remote = RemoteDetector::connect(&base).unwrap();
        remote.retry_waits = [std::time::Duration::from_millis(10); 3];
        let error = remote.detect(&RgbImage::new(8, 8), 0.45).unwrap_err();
        assert!(error.downcast_ref::<DetectorDown>().is_none(), "{error:#}");
        assert!(format!("{error:#}").contains("400"), "{error:#}");
        server.join().unwrap();

        // Nothing listens on the port any more: every retry fails to connect.
        let error = remote.detect(&RgbImage::new(8, 8), 0.45).unwrap_err();
        assert!(error.downcast_ref::<DetectorDown>().is_some(), "{error:#}");
        assert!(RemoteDetector::connect(&base).is_err());
    }

    #[test]
    fn an_unanswered_request_is_retried_three_times_before_the_scan_gives_up() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        // A server that takes the connection and hangs up without answering, so every attempt fails.
        let counter = std::thread::spawn(move || {
            let mut accepted = 0;
            listener.set_nonblocking(true).unwrap();
            let mut quiet_since = std::time::Instant::now();
            while quiet_since.elapsed() < std::time::Duration::from_millis(600) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        accepted += 1;
                        drop(stream);
                        quiet_since = std::time::Instant::now();
                    }
                    Err(_) => std::thread::sleep(std::time::Duration::from_millis(5)),
                }
            }
            accepted
        });
        let mut remote = RemoteDetector {
            base,
            client: reqwest::blocking::Client::new(),
            retry_waits: [std::time::Duration::from_millis(20); 3],
        };
        let error = remote.detect(&RgbImage::new(8, 8), 0.45).unwrap_err();
        assert!(error.downcast_ref::<DetectorDown>().is_some(), "{error:#}");
        assert_eq!(counter.join().unwrap(), 4, "one try plus three retries");

        // The production waits grow, so a server that is only slow for a moment is ridden out.
        assert_eq!(RETRY_WAITS.len(), 3);
        assert!(RETRY_WAITS.windows(2).all(|pair| pair[0] < pair[1]));
        remote.retry_waits = RETRY_WAITS;
    }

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
        data.extend_from_slice(b"P6\n1 1\n255\n\n# ");
        let mut stream = BufReader::with_capacity(3, data.as_slice());
        assert_eq!(read_ppm(&mut stream).unwrap().dimensions(), (2, 1));
        assert_eq!(read_ppm(&mut stream).unwrap().as_raw(), b"\n# ");
        data.pop();
        let mut stream = data.as_slice();
        assert_eq!(read_ppm(&mut stream).unwrap().as_raw(), &[1, 2, 3, 4, 5, 6]);
        assert!(read_ppm(&mut stream).is_err());
        assert!(read_ppm(&mut &b"P6\n999999 1\n255\n"[..]).is_err());
    }

    #[test]
    fn only_illustration_sized_images_are_kept() {
        assert!(illustration_size(640, 436));
        assert!(illustration_size(1200, 1800));
        // Ornaments, icons and dividers.
        assert!(!illustration_size(120, 120));
        assert!(!illustration_size(1200, 100));
        assert!(!illustration_size(239, 900));
        // A strip many times longer than it is wide.
        assert!(!illustration_size(300, 1700));
    }

    #[test]
    fn paper_white_scans_are_pages_and_photographs_are_not() {
        let paper = RgbImage::from_pixel(1100, 1500, image::Rgb([250, 250, 246]));
        assert!(looks_like_a_text_page(&paper));
        let photo = RgbImage::from_fn(1100, 1500, |x, y| {
            image::Rgb([(x % 200) as u8, (y % 180) as u8, 90])
        });
        assert!(!looks_like_a_text_page(&photo));
        // A small white image (a diagram) is never sent to the detector.
        assert!(!looks_like_a_text_page(&RgbImage::from_pixel(
            800,
            600,
            image::Rgb([255, 255, 255])
        )));
    }

    #[test]
    fn transparent_pixels_flatten_to_white_and_big_images_shrink_in_proportion() {
        let rgba = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            2,
            1,
            image::Rgba([10, 20, 30, 0]),
        ));
        assert_eq!(flatten_on_white(&rgba).get_pixel(0, 0).0, [255, 255, 255]);
        let solid = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            2,
            1,
            image::Rgba([10, 20, 30, 255]),
        ));
        assert_eq!(flatten_on_white(&solid).get_pixel(0, 0).0, [10, 20, 30]);
        let big = fit_within(RgbImage::new(3600, 1800), 1800);
        assert_eq!(big.dimensions(), (1800, 900));
        assert_eq!(
            fit_within(RgbImage::new(640, 436), 1800).dimensions(),
            (640, 436)
        );
    }

    #[test]
    fn detection_speed_is_pages_over_busy_time_and_waits_for_a_timed_page() {
        use std::time::Duration;
        assert_eq!(speed(0, Duration::ZERO), None);
        assert_eq!(speed(5, Duration::ZERO), None);
        assert_eq!(
            speed(10, Duration::from_secs(4)).as_deref(),
            Some("2.50 pages/s")
        );
        assert_eq!(clock(Duration::from_millis(252_000)), "4m12s");
        assert_eq!(clock(Duration::from_secs(3_900)), "1h05m");
    }
}
