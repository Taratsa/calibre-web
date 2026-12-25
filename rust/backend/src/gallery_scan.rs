//! Galeri scan: finds photographs on the pages of the library's PDFs with the RF-DETR detector and stores each one as
//! a lossy WebP crop in the gallery database (`crate::gallery`).
//!
//! A page is read from a `pdftoppm -scale-to 1800` stream (one process per remaining PDF range),
//! run through [`rfdetr_photo::Detector`] at [`THRESHOLD`], and the crops plus the page counter are written in one
//! transaction. A page with no photograph is still counted, so a re-run resumes at the first page not yet looked at.
//! `scans.done` is that counter (pages 1..=done are finished); `scans.source` is the file identity, and a changed
//! source drops the book's photos and starts over. A failure on one book is kept, the scan goes on with the other
//! books, and the run ends in an error that lists every failure; whatever was committed stays.

use crate::gallery_engines::{DetectorDown, EngineKind, Pending, Pool, Reply, is_model_error};
use crate::gallery_stats::{self, Attempt, Engine, Outcome};
use crate::settings::Settings;
use anyhow::{Context, Result, anyhow, bail};
use image::RgbImage;
use rusqlite::{OptionalExtension, params};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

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

/// How the turn of one file ended.
enum FileEnd {
    /// Already complete; nothing was done.
    Skipped,
    Done,
    /// Units remain (cancelled or the page limit was reached).
    Partial,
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
    /// Where `gallery_attempts.jsonl` goes (beside the OCR cache).
    cache_dir: PathBuf,
    pool: Option<Pool>,
    pages: usize,
    photos: usize,
    /// Detected boxes by source: TurboOCR's, and those only RF-DETR found.
    layout_boxes: usize,
    added_boxes: usize,
    skipped: usize,
    /// Files that still need work when the scan began; progress is over these, not every file in the library.
    pending_total: usize,
    pending_done: usize,
    /// Wall time spent on the pages of this run (rendering and detecting overlap, the database is not counted), the
    /// base of the speed shown.
    busy: std::time::Duration,
    /// When the loop of the file in hand began, so the speed counts its pages while it is still running (`busy` takes
    /// the file's time only once it ends, so the first, long book of a run showed no speed at all).
    loop_started: Option<std::time::Instant>,
    /// Counters of the file in hand, reset per file and written to the attempt log when it ends.
    file: FileCost,
}

/// What one file cost, by hardware (see `gallery_stats`).
#[derive(Default)]
struct FileCost {
    units: u64,
    photos: u64,
    render: std::time::Duration,
    encode: std::time::Duration,
    engines: BTreeMap<&'static str, Engine>,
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
    let pending = if limit == 0 {
        pending_files(app, &books)
    } else {
        HashSet::new()
    };
    let mut run = Run {
        app,
        limit,
        progress,
        cancelled,
        cache_dir: gallery_stats::default_cache_dir(),
        pool: None,
        pages: 0,
        photos: 0,
        layout_boxes: 0,
        added_boxes: 0,
        skipped: 0,
        busy: std::time::Duration::ZERO,
        loop_started: None,
        file: FileCost::default(),
        pending_total: pending.len(),
        pending_done: 0,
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
        let is_pending = pending.contains(&(pdf.id, pdf.kind.name()));
        let outcome = run.book(pdf, index, total);
        if is_pending {
            run.pending_done += 1;
        }
        if let Err(error) = outcome {
            if is_model_error(&error) || error.downcast_ref::<DetectorDown>().is_some() {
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
    if run.layout_boxes > 0 {
        summary.push_str(&format!(
            " ({} from TurboOCR, {} only from RF-DETR)",
            run.layout_boxes, run.added_boxes
        ));
    }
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

impl<P: Fn(f64, String), C: Fn() -> bool> Run<'_, P, C> {
    /// Scan one file and log what it cost (`gallery_attempts.jsonl`). A file that was already complete costs nothing
    /// and is not logged.
    fn book(&mut self, file: &Source, index: usize, total: usize) -> Result<()> {
        self.file = FileCost::default();
        let failovers_before = self.pool.as_ref().map_or(0, Pool::failovers);
        let started = std::time::Instant::now();
        let cpu_before = gallery_stats::process_cpu_ms();
        let result = self.scan_file(file, index, total);
        let outcome = match &result {
            Ok(FileEnd::Skipped) => return Ok(()),
            Ok(FileEnd::Done) => Outcome::Done,
            Ok(FileEnd::Partial) => Outcome::Partial,
            Err(_) => Outcome::Failed,
        };
        let engines = std::mem::take(&mut self.file.engines)
            .into_iter()
            .map(|(kind, engine)| (kind.to_owned(), engine))
            .collect();
        let failovers = self
            .pool
            .as_ref()
            .map_or(0, Pool::failovers)
            .saturating_sub(failovers_before);
        gallery_stats::record(
            &self.cache_dir,
            &Attempt {
                at: chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
                book: file.id,
                format: file.kind.name().to_owned(),
                outcome,
                units: self.file.units,
                photos: self.file.photos,
                wall_ms: started.elapsed().as_millis() as u64,
                render_ms: self.file.render.as_millis() as u64,
                encode_ms: self.file.encode.as_millis() as u64,
                cpu_ms: cpu_before
                    .zip(gallery_stats::process_cpu_ms())
                    .map(|(before, after)| after.saturating_sub(before)),
                engines,
                failovers: failovers as u64,
                reason: result.as_ref().err().map(|error| format!("{error:#}")),
            },
        );
        result.map(|_| ())
    }

    fn scan_file(&mut self, file: &Source, index: usize, total: usize) -> Result<FileEnd> {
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
        let (done, pages) = match known {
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
            return Ok(FileEnd::Skipped);
        }
        let mut archive = match file.kind {
            Kind::Epub => Some(zip::ZipArchive::new(std::fs::File::open(&file.path)?)?),
            Kind::Pdf => None,
        };
        let remaining = if self.limit == 0 {
            i64::MAX
        } else {
            i64::try_from(self.limit.saturating_sub(self.pages)).unwrap_or(i64::MAX)
        };
        let last = pages.min(done.saturating_add(remaining));
        let loop_started = std::time::Instant::now();
        self.loop_started = Some(loop_started);
        let reached = if file.kind == Kind::Pdf {
            self.pdf_pages(file, &mut conn, done, last, pages, index, total)
        } else {
            self.epub_images(
                file,
                &mut conn,
                &mut archive,
                epub_images.as_deref().unwrap_or(&[]),
                done,
                last,
                pages,
                index,
                total,
            )
        };
        self.busy += loop_started.elapsed();
        self.loop_started = None;
        Ok(if reached? >= pages {
            FileEnd::Done
        } else {
            FileEnd::Partial
        })
    }

    /// Commit the crops of one unit and move the file counter, in one transaction. `false` means another scan got there
    /// first (see [`advance`]): nothing was written and this scan leaves the file to it.
    fn commit(
        &mut self,
        conn: &mut rusqlite::Connection,
        file: &Source,
        unit: i64,
        crops: &[Crop],
    ) -> Result<bool> {
        if !advance(conn, file.id, file.kind.name(), unit, crops)? {
            tracing::warn!(
                "[galeri] book {} {} unit {unit} was already committed by another scan; leaving the file to it",
                file.id,
                file.kind.name()
            );
            return Ok(false);
        }
        self.photos += crops.len();
        self.pages += 1;
        self.file.units += 1;
        self.file.photos += crops.len() as u64;
        Ok(true)
    }

    fn report(
        &self,
        file: &Source,
        unit: i64,
        pages: i64,
        _index: usize,
        _total: usize,
        done: i64,
    ) {
        let fraction = if self.limit > 0 {
            self.pages as f64 / self.limit as f64
        } else if self.pending_total > 0 {
            (self.pending_done as f64 + done as f64 / pages as f64) / self.pending_total as f64
        } else {
            1.0
        };
        let what = match file.kind {
            Kind::Pdf => "page",
            Kind::Epub => "image",
        };
        let running = self
            .loop_started
            .map_or(std::time::Duration::ZERO, |at| at.elapsed());
        let rate = speed(self.pages, self.busy + running)
            .map(|rate| format!(", {rate}"))
            .unwrap_or_default();
        let engines = self
            .pool
            .as_ref()
            .map(|pool| format!(", {} detector(s)", pool.kinds().len()))
            .unwrap_or_default();
        (self.progress)(
            fraction.min(0.999),
            format!(
                "Book {} {} {what} {unit}/{pages} ({} photo(s) so far{rate}{engines})",
                file.id,
                file.kind.name(),
                self.photos
            ),
        );
    }

    /// Pages of a PDF: poppler renders ahead, every engine takes the next page from one queue, and the results are
    /// committed strictly in page order so `scans.done` still means "pages 1..=done are finished". Returns the last
    /// page committed.
    #[allow(clippy::too_many_arguments)]
    fn pdf_pages(
        &mut self,
        file: &Source,
        conn: &mut rusqlite::Connection,
        mut done: i64,
        last: i64,
        pages: i64,
        index: usize,
        total: usize,
    ) -> Result<i64> {
        if done >= last {
            return Ok(done);
        }
        let window = self.pool()?.window();
        let mut renderer = PageStream::start(&file.path, done + 1, last)?;
        // Pages sent to an engine whose answer has not been read yet, oldest first.
        let mut flight: VecDeque<(i64, Arc<RgbImage>, Pending)> = VecDeque::new();
        let mut next = done + 1;
        loop {
            if (self.cancelled)() {
                // Pages still in flight are dropped; a rerun starts at `done + 1` and does them again.
                return Ok(done);
            }
            if next <= last && flight.len() < window {
                self.report(file, next, pages, index, total, done);
                let started = std::time::Instant::now();
                let image = Arc::new(
                    renderer
                        .read(next)
                        .with_context(|| format!("page {next}"))?,
                );
                self.file.render += started.elapsed();
                let pending = self.pool()?.submit(Arc::clone(&image), THRESHOLD)?;
                flight.push_back((next, image, pending));
                next += 1;
                continue;
            }
            let Some((unit, image, pending)) = flight.pop_front() else {
                return Ok(done);
            };
            let reply = pending.wait()?;
            self.account(&reply);
            let boxes = reply.result.with_context(|| format!("page {unit}"))?.boxes;
            let started = std::time::Instant::now();
            let crops = crops_of(&image, boxes)?;
            self.file.encode += started.elapsed();
            if !self.commit(conn, file, unit, &crops)? {
                return Ok(done);
            }
            done = unit;
        }
    }

    /// Images of an EPUB, one after the other (most are kept whole and never reach a detector).
    #[allow(clippy::too_many_arguments)]
    fn epub_images(
        &mut self,
        file: &Source,
        conn: &mut rusqlite::Connection,
        archive: &mut Option<zip::ZipArchive<std::fs::File>>,
        images: &[crate::ocr_epub::EpubImage],
        mut done: i64,
        last: i64,
        pages: i64,
        index: usize,
        total: usize,
    ) -> Result<i64> {
        while done < last {
            if (self.cancelled)() {
                break;
            }
            let unit = done + 1;
            self.report(file, unit, pages, index, total, done);
            let archive = archive.as_mut().expect("EPUB archive");
            let image = usize::try_from(unit - 1)
                .ok()
                .and_then(|at| images.get(at))
                .ok_or_else(|| anyhow!("the EPUB lists {} images, not {unit}", images.len()))?;
            let crops = self
                .epub_crops(archive, image)
                .with_context(|| format!("image {unit} ({})", image.member))?;
            if !self.commit(conn, file, unit, &crops)? {
                break;
            }
            done = unit;
        }
        Ok(done)
    }

    /// The engines, started on first use.
    fn pool(&mut self) -> Result<&Pool> {
        if self.pool.is_none() {
            self.pool = Some(Pool::from_env()?);
        }
        self.pool
            .as_ref()
            .ok_or_else(|| anyhow!("photo detector unavailable"))
    }

    /// Fold what one detection cost into the counters of the file in hand.
    fn account(&mut self, reply: &Reply) {
        let kind = match self.pool.as_ref().map(|pool| pool.kinds()[reply.engine]) {
            Some(EngineKind::Remote) => EngineKind::Remote,
            _ => EngineKind::Local,
        };
        let engine = self.file.engines.entry(kind.name()).or_default();
        engine.units += 1;
        engine.busy_ms += reply.elapsed.as_millis() as u64;
        if let Ok(done) = &reply.result {
            self.layout_boxes += done.from_layout;
            self.added_boxes += done.boxes.len() - done.from_layout;
            engine.bytes += done.bytes_sent;
            engine.retries += u64::from(done.retries);
        }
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
            let reply = self.pool()?.detect(rgb.clone(), THRESHOLD)?;
            self.account(&reply);
            let boxes = reply.result?.boxes;
            return crops_of(&rgb, boxes);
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
fn crops_of(
    page: &RgbImage,
    detections: Vec<crate::gallery_engines::Detection>,
) -> Result<Vec<Crop>> {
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

/// Claim unit `unit` of a file and store its crops, atomically. The counter moves first and only from `unit - 1`, so of
/// two scans that both read `done = 13` and both detected page 14, exactly one passes: the other's UPDATE matches no
/// row once the first has committed (SQLite serialises the writers; the open connection waits up to its busy timeout),
/// so it inserts nothing. Before this the photos were inserted first and the counter set unconditionally, and two scans
/// running at once stored a page twice. Returns whether this call stored the unit.
fn advance(
    conn: &mut rusqlite::Connection,
    book: i64,
    format: &str,
    unit: i64,
    crops: &[Crop],
) -> Result<bool> {
    let tx = conn.transaction()?;
    let claimed = tx.execute(
        "UPDATE scans SET done = ?3 WHERE book = ?1 AND format = ?2 AND done = ?3 - 1",
        params![book, format, unit],
    )?;
    if claimed == 0 {
        return Ok(false);
    }
    for crop in crops {
        tx.execute(
            "INSERT INTO photos (book, format, page, width, height, score, alt, image)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                book,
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
    tx.commit()?;
    Ok(true)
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

/// Files with no completed scan for the same source, so progress and its ETA ignore books already done.
fn pending_files(app: &Path, books: &[Source]) -> HashSet<(i64, &'static str)> {
    let mut stored: HashMap<(i64, String), (String, i64, i64)> = HashMap::new();
    if let Ok(conn) = crate::gallery::open(app)
        && let Ok(mut statement) =
            conn.prepare("SELECT book, format, source, done, pages FROM scans")
        && let Ok(rows) = statement.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
            ))
        })
    {
        for row in rows.flatten() {
            stored.insert((row.0, row.1), (row.2, row.3, row.4));
        }
    }
    books
        .iter()
        .filter(|file| {
            let Some((source, done, pages)) = stored.get(&(file.id, file.kind.name().to_owned()))
            else {
                return true;
            };
            !matches!(crate::gallery::source(&file.path), Ok(current) if &current == source && done >= pages)
        })
        .map(|file| (file.id, file.kind.name()))
        .collect()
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

    fn crop(width: u32, image: &[u8]) -> Crop {
        Crop {
            width,
            height: 10,
            score: Some(0.9),
            alt: String::new(),
            image: image.to_vec(),
        }
    }

    #[test]
    fn two_scans_cannot_store_the_same_page_twice() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app.db");
        let mut first = crate::gallery::open(&app).unwrap();
        let mut second = crate::gallery::open(&app).unwrap();
        first
            .execute(
                "INSERT INTO scans (book, format, source, done, pages) VALUES (7, 'pdf', 's', 13, 20)",
                [],
            )
            .unwrap();
        // Both scanners read done = 13 and both detected page 14; the second to commit must lose.
        assert!(advance(&mut first, 7, "pdf", 14, &[crop(100, b"a")]).unwrap());
        assert!(
            !advance(
                &mut second,
                7,
                "pdf",
                14,
                &[crop(100, b"a"), crop(200, b"b")]
            )
            .unwrap()
        );
        let (rows, done): (i64, i64) = first
            .query_row(
                "SELECT (SELECT COUNT(*) FROM photos WHERE book = 7), (SELECT done FROM scans WHERE book = 7)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            (rows, done),
            (1, 14),
            "the loser stored nothing and the counter moved once"
        );
        // The next page is still open to either scanner, and a page already passed is refused.
        assert!(advance(&mut second, 7, "pdf", 15, &[]).unwrap());
        assert!(!advance(&mut first, 7, "pdf", 14, &[crop(100, b"a")]).unwrap());
        // A skipped page (done 15, page 17) is not accepted either: units are committed strictly in order.
        assert!(!advance(&mut first, 7, "pdf", 17, &[]).unwrap());
    }

    #[test]
    fn scans_running_on_different_threads_store_every_page_exactly_once() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app.db");
        crate::gallery::open(&app)
            .unwrap()
            .execute(
                "INSERT INTO scans (book, format, source, done, pages) VALUES (9, 'pdf', 's', 0, 60)",
                [],
            )
            .unwrap();
        let workers: Vec<_> = (0..4)
            .map(|id| {
                let app = app.clone();
                std::thread::spawn(move || {
                    let mut conn = crate::gallery::open(&app).unwrap();
                    let mut won = 0;
                    // Every worker walks all 60 pages, as two scans of one book would.
                    for unit in 1..=60 {
                        if advance(&mut conn, 9, "pdf", unit, &[crop(id, &[id as u8])]).unwrap() {
                            won += 1;
                        }
                    }
                    won
                })
            })
            .collect();
        let won: i64 = workers.into_iter().map(|w| w.join().unwrap()).sum();
        let conn = crate::gallery::open(&app).unwrap();
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM photos", [], |r| r.get(0))
            .unwrap();
        let pages: i64 = conn
            .query_row("SELECT COUNT(DISTINCT page) FROM photos", [], |r| r.get(0))
            .unwrap();
        assert_eq!(won, 60, "each page has exactly one winner");
        assert_eq!((rows, pages), (60, 60), "one row per page, none doubled");
    }

    #[test]
    fn pending_files_only_counts_scans_that_still_need_work() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app.db");
        let file = |name: &str, bytes: &[u8]| {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            path
        };
        let a = file("a.pdf", b"fixture-a");
        let b = file("b.pdf", b"fixture-bb");
        let c = file("c.pdf", b"fixture-ccc");
        let conn = crate::gallery::open(&app).unwrap();
        let insert = |book: i64, path: &Path, done: i64, pages: i64| {
            let source = crate::gallery::source(path).unwrap();
            conn.execute(
                "INSERT INTO scans (book, format, source, done, pages) VALUES (?1, 'pdf', ?2, ?3, ?4)",
                params![book, source, done, pages],
            )
            .unwrap();
        };
        insert(1, &a, 5, 5);
        insert(2, &b, 1, 5);
        insert(4, &a, 5, 5); // stored source differs from c.pdf
        let books = [
            Source {
                id: 1,
                kind: Kind::Pdf,
                path: a,
            },
            Source {
                id: 2,
                kind: Kind::Pdf,
                path: b,
            },
            Source {
                id: 3,
                kind: Kind::Epub,
                path: dir.path().join("d.epub"),
            },
            Source {
                id: 4,
                kind: Kind::Pdf,
                path: c,
            },
        ];
        let pending = pending_files(&app, &books);
        assert_eq!(
            pending,
            HashSet::from([(2, "pdf"), (3, "epub"), (4, "pdf")])
        );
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
