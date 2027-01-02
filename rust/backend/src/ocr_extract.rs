//! Document text extraction and the OCR cache: port of `cps/ocr_service.py` (no axum here).
//!
//! PDFs go to a TurboOCR server (`TURBOOCR_URL`, `/ocr/stream`, NDJSON events) and are laid out by `ocr_layout`; EPUBs
//! are read from the file (`ocr_epub`). The result is sanitised (`clean_string`) and written to
//! `<OCR_CACHE_DIR>/<book id>-<sha256 of the request>.json` exactly as Python's `_save_cache` wrote it
//! (`json.dumps({"request":..,"result":..}, ensure_ascii=False)`, default separators, request keys in insertion order),
//! so `ocr_status::load_ready` and the old Python reader accept either side's files.
//!
//! Everything here is blocking: callers run it on `spawn_blocking` (the job queue does). The TurboOCR call and the
//! full-text push use the ambient Tokio runtime handle.

use crate::ocr_status::{CacheKey, cache_file_name, is_ready, load_ready, mtime_ns};
use crate::{ocr_epub, ocr_layout, ocr_pdf_fallback};
use futures_util::StreamExt;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio_util::task::TaskTracker;

pub const CACHE_VERSION: u32 = crate::ocr_status::CACHE_VERSION;
pub const EPUB_EXTRACT_VERSION: u32 = crate::ocr_status::EPUB_EXTRACT_VERSION;
pub const PDF_LAYOUT_VERSION: u32 = crate::ocr_status::PDF_LAYOUT_VERSION;

/// `_ocr_lock`: TurboOCR is the bottleneck, one PDF at a time.
static OCR_LOCK: Mutex<()> = Mutex::new(());

/// Full-text pushes still running; a one-shot command waits for them with [`finish_indexing`].
static INDEX_TASKS: LazyLock<TaskTracker> = LazyLock::new(TaskTracker::new);

/// Wait for every scheduled full-text push. Shutting the runtime down earlier drops the unfinished ones.
pub async fn finish_indexing() {
    INDEX_TASKS.close();
    INDEX_TASKS.wait().await;
}

const DECODE_ERRORS: [&str; 2] = ["IMAGE_DECODE_FAILED", "PAGE_DECODE_FAILED"];
const MODES: [&str; 4] = ["ocr", "geometric", "auto", "auto_verified"];

/// The Python exception classes, as one enum.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OcrError {
    /// `OcrUnavailableError`: a worker outage or an unreadable file; retryable for PDFs.
    Unavailable(String),
    /// `OcrNoTextError`: permanent for that file.
    NoText(String),
    /// `OcrNotReadyError`: PDF cache miss with extraction not allowed.
    NotReady(String),
    /// `OcrBookNotFoundError`.
    NotFound(String),
}

impl std::fmt::Display for OcrError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::Unavailable(m) | Self::NoText(m) | Self::NotReady(m) | Self::NotFound(m)) = self;
        f.write_str(m)
    }
}

impl std::error::Error for OcrError {}

impl OcrError {
    /// `OcrUnavailableError` or its subclass `OcrNoTextError` (Python's `except OcrUnavailableError`).
    pub fn is_unavailable(&self) -> bool {
        matches!(self, Self::Unavailable(_) | Self::NoText(_))
    }

    /// The TurboOCR request itself never got an answer (connection refused, timed out, DNS): the server is down or
    /// unreachable, as opposed to a file it could not read. This is what a reader and the scan can act on.
    pub fn is_server_unreachable(&self) -> bool {
        matches!(self, Self::Unavailable(message) if message.starts_with(REQUEST_FAILED))
    }
}

/// Prefix of the error for a TurboOCR request that got no answer; [`OcrError::is_server_unreachable`] matches on it.
const REQUEST_FAILED: &str = "TurboOCR request failed";

#[derive(Debug, Clone)]
pub struct Document {
    pub markdown_html: String,
    pub page_count: i64,
    pub pages_routed_to_ocr: i64,
    pub processing_time_ms: i64,
}

/// What `BookRecord` + `FormatRecord` carried.
#[derive(Debug, Clone)]
pub struct Book {
    pub id: i64,
    pub path: String,
    pub name: String,
}

/// Where the library and the cache live, and whether to follow the cache with a full-text write.
#[derive(Debug, Clone)]
pub struct Config {
    pub library: PathBuf,
    pub cache_dir: PathBuf,
    pub index_fulltext: bool,
}

pub type Progress<'a> = &'a (dyn Fn(u64, u64) + Sync);

fn normalize_format(format: &str) -> Result<&'static str, OcrError> {
    match format.to_ascii_uppercase().as_str() {
        "PDF" => Ok("PDF"),
        "EPUB" => Ok("EPUB"),
        other => Err(OcrError::NotFound(format!(
            "Unsupported OCR format: {other}"
        ))),
    }
}

fn document_path(config: &Config, book: &Book, format: &str) -> Result<PathBuf, OcrError> {
    let path =
        config
            .library
            .join(&book.path)
            .join(format!("{}.{}", book.name, format.to_lowercase()));
    if path.is_file() {
        Ok(path)
    } else {
        Err(OcrError::NotFound(format!(
            "{format} not found at {}",
            path.display()
        )))
    }
}

#[path = "ocr_recovery.rs"]
pub(crate) mod recovery;

/// An owned [`CacheKey`].
struct OwnedKey {
    book_id: i64,
    format: String,
    name: String,
    size: u64,
    mtime_ns: u128,
}

impl OwnedKey {
    fn as_key(&self) -> CacheKey<'_> {
        CacheKey {
            book_id: self.book_id,
            format: &self.format,
            name: &self.name,
            size: self.size,
            mtime_ns: self.mtime_ns,
        }
    }
}

fn cache_key(book: &Book, format: &str, meta: &std::fs::Metadata) -> Option<OwnedKey> {
    Some(OwnedKey {
        book_id: book.id,
        format: format.to_owned(),
        name: book.name.clone(),
        size: meta.len(),
        mtime_ns: mtime_ns(meta)?,
    })
}

fn load_cached(config: &Config, key: &OwnedKey) -> Option<Document> {
    let ready = load_ready(&config.cache_dir, &key.as_key())?;
    Some(Document {
        markdown_html: ready.markdown_html,
        page_count: ready.page_count,
        pages_routed_to_ocr: ready.pages_routed_to_ocr,
        processing_time_ms: ready.processing_time_ms,
    })
}

/// `json.dumps(value, ensure_ascii=False)` of a string: only `"`, `\` and C0 controls are escaped.
fn dumps_utf8(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The exact bytes of `json.dumps({"request": request, "result": result}, ensure_ascii=False)`.
pub(crate) fn cache_json(key: &CacheKey<'_>, document: &Document) -> String {
    let version_field = if key.format == "EPUB" {
        format!("\"extract_version\": {EPUB_EXTRACT_VERSION}")
    } else {
        format!("\"layout_version\": {PDF_LAYOUT_VERSION}")
    };
    format!(
        "{{\"request\": {{\"version\": {CACHE_VERSION}, \"book_id\": {}, \"format\": {}, \"name\": {}, \"size\": {}, \"mtime_ns\": {}, {version_field}}}, \"result\": {{\"status\": \"ready\", \"markdown_html\": {}, \"page_count\": {}, \"pages_routed_to_ocr\": {}, \"processing_time_ms\": {}}}}}",
        key.book_id,
        dumps_utf8(key.format),
        dumps_utf8(key.name),
        key.size,
        key.mtime_ns,
        dumps_utf8(&document.markdown_html),
        document.page_count,
        document.pages_routed_to_ocr,
        document.processing_time_ms,
    )
}

/// `_save_cache`: the entry `name` is written compressed through a temporary file and a rename (`ocr_cache::write`),
/// which also drops a plain file of the same name an older build left.
fn save_cache(
    dir: &Path,
    name: &str,
    key: &CacheKey<'_>,
    document: &Document,
) -> std::io::Result<()> {
    crate::ocr_cache::write(dir, name, cache_json(key, document).as_bytes()).map(|_| ())
}

/// `_prune_superseded`: delete the other cache files of this book and format once `current` holds the new text.
/// Files that do not parse or name another format stay; a failed delete is logged and ignored.
fn prune_superseded(cache_dir: &Path, current: &str, book_id: i64, format: &str) {
    let prefix = format!("{book_id}-");
    for (file, path) in crate::ocr_cache::files_with_prefix(cache_dir, &prefix) {
        if file == current {
            continue;
        }
        let Ok(bytes) = crate::ocr_cache::read_bytes(&path) else {
            continue;
        };
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            continue;
        };
        let request = &value["request"];
        if request["book_id"].as_i64() != Some(book_id)
            || request["format"]
                .as_str()
                .is_none_or(|f| !f.eq_ignore_ascii_case(format))
        {
            continue;
        }
        if let Err(error) = crate::ocr_cache::remove(cache_dir, &file) {
            tracing::warn!("Could not prune superseded OCR cache {file}: {error}");
        }
    }
}

/// A PDF rewritten with the same pages keeps its OCR text: move the entry of the old file identity (`(size, mtime
/// ns)`) to the new one. `false` when the old file had none.
pub(crate) fn carry_pdf_cache(
    cache_dir: &Path,
    book_id: i64,
    name: &str,
    old: (u64, u128),
    new: (u64, u128),
) -> std::io::Result<bool> {
    let file = |(size, mtime_ns)| {
        cache_file_name(&CacheKey {
            book_id,
            format: "PDF",
            name,
            size,
            mtime_ns,
        })
    };
    let (from, to) = (file(old), file(new));
    let Some(path) = crate::ocr_cache::locate(cache_dir, &from) else {
        return Ok(false);
    };
    // The modification time is the "last read by OCR" date of the sitemap and statistics.
    let written = std::fs::metadata(&path)?.modified()?;
    let mut document: serde_json::Value =
        serde_json::from_slice(&crate::ocr_cache::read_bytes(&path)?)?;
    document["request"]["size"] = new.0.into();
    document["request"]["mtime_ns"] = u64::try_from(new.1).unwrap_or(u64::MAX).into();
    let stored = crate::ocr_cache::write(cache_dir, &to, &serde_json::to_vec(&document)?)?;
    std::fs::File::options()
        .write(true)
        .open(stored)?
        .set_modified(written)?;
    crate::ocr_cache::remove(cache_dir, &from)?;
    Ok(true)
}

/// `ready_ocr_entries`: `(book id, lower-case format, newest mtime ns)` of every ready cache file of the current version.
pub fn ready_ocr_entries(cache_dir: &Path) -> Vec<(i64, String, u128)> {
    let mut entries: BTreeMap<(i64, String), u128> = BTreeMap::new();
    for (_, path) in crate::ocr_cache::files(cache_dir) {
        let Ok(bytes) = crate::ocr_cache::read_bytes(&path) else {
            continue;
        };
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            continue;
        };
        let (request, result) = (&value["request"], &value["result"]);
        let format = request["format"].as_str().unwrap_or("").to_lowercase();
        if request["version"].as_u64() != Some(u64::from(CACHE_VERSION))
            || result["status"] != "ready"
            || !(format == "pdf" || format == "epub")
        {
            continue;
        }
        let (Some(book_id), Some(modified)) = (
            request["book_id"].as_i64(),
            std::fs::metadata(&path).ok().and_then(|m| mtime_ns(&m)),
        ) else {
            continue;
        };
        let slot = entries.entry((book_id, format)).or_insert(0);
        *slot = (*slot).max(modified);
    }
    entries
        .into_iter()
        .map(|((id, format), modified)| (id, format, modified))
        .collect()
}

// ------------------------------------------------------------------------------------------------ TurboOCR (PDF)

fn turboocr_url() -> Result<String, OcrError> {
    let url = std::env::var("TURBOOCR_URL").unwrap_or_default();
    let url = url.trim().trim_end_matches('/');
    if url.is_empty() {
        return Err(OcrError::Unavailable(
            "TURBOOCR_URL is not configured".to_owned(),
        ));
    }
    Ok(url.to_owned())
}

fn env_seconds(name: &str, default: u64) -> Result<u64, OcrError> {
    match std::env::var(name) {
        Ok(value) => value
            .trim()
            .parse::<i64>()
            .map(|v| v.max(1) as u64)
            .map_err(|_| {
                OcrError::Unavailable(format!("invalid literal for int() with base 10: {value:?}"))
            }),
        Err(_) => Ok(default),
    }
}

fn turboocr_mode() -> Result<String, OcrError> {
    let mode = std::env::var("TURBOOCR_MODE").unwrap_or_else(|_| "ocr".to_owned());
    let mode = mode.trim().to_lowercase();
    if MODES.contains(&mode.as_str()) {
        Ok(mode)
    } else {
        let mut sorted = MODES;
        sorted.sort_unstable();
        Err(OcrError::Unavailable(format!(
            "TURBOOCR_MODE must be one of {}, not '{mode}'",
            sorted.join(", ")
        )))
    }
}

#[path = "ocr_tesseract.rs"]
mod tesseract;

struct Streamed {
    content: String,
    page_count: i64,
    pages_routed_to_ocr: i64,
    elapsed_ms: i64,
}

fn invalid_stream(error: impl std::fmt::Display) -> OcrError {
    OcrError::Unavailable(format!("TurboOCR returned an invalid stream: {error}"))
}

/// One DPI applies to the whole stream. MediaBox bounds even a cropped page; rotating swaps the sides.
/// Round each raster dimension up before checking the GPU server's pixel and image-side limits.
fn render_dpi(pdf: &Path) -> Result<u32, OcrError> {
    const TARGET: u32 = 200;
    const MAX_PIXELS: f64 = 40_000_000.0;
    const MAX_SIDE: f64 = 16_384.0;

    // Discard images and page content, but keep object streams: they can contain the page tree.
    let options = lopdf::LoadOptions::with_filter(|id, object| {
        if let lopdf::Object::Stream(stream) = object
            && !stream.dict.has_type(b"ObjStm")
        {
            return None;
        }
        Some((id, object.clone()))
    });
    let Ok(document) = lopdf::Document::load_with_options(pdf, options) else {
        // TurboOCR can still read some PDFs that lopdf cannot parse.
        return Ok(TARGET);
    };
    let mut dpi = TARGET;
    for page in document.page_iter() {
        let Some((width, height)) = crate::pdf_audit::media_box(&document, page) else {
            continue;
        };
        let unit = document
            .get_dictionary(page)
            .and_then(|dict| dict.get_deref(b"UserUnit", &document))
            .and_then(lopdf::Object::as_float_f64)
            .unwrap_or(1.0)
            .max(1.0);
        // At most TARGET decrements across all pages, including mixed-size documents.
        loop {
            let scale = unit * f64::from(dpi) / 72.0;
            let w = (width * scale).ceil();
            let h = (height * scale).ceil();
            if w <= MAX_SIDE && h <= MAX_SIDE && w * h <= MAX_PIXELS {
                break;
            }
            if dpi == 1 {
                return Err(OcrError::NoText(
                    "PDF page exceeds TurboOCR render limits even at 1 dpi".to_owned(),
                ));
            }
            dpi -= 1;
        }
    }
    Ok(dpi)
}

/// `_stream_pdf`: POST the PDF to `/ocr/stream` and collect the NDJSON page events.
fn stream_pdf(pdf: &Path, on_progress: Option<Progress<'_>>) -> Result<Streamed, OcrError> {
    let started = Instant::now();
    // Total per-request budget. A page takes ~1 s on the GPU host, so the server's 2,000-page cap hid nothing;
    // 28274 alone has 5,624 pages (~1.6 h), and 900 s aborted such books mid-stream.
    let timeout = env_seconds("TURBOOCR_TIMEOUT_SECONDS", 7200)?;
    let deadline = started + Duration::from_secs(timeout);
    let _guard = OCR_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let url = turboocr_url()?;
    let mode = turboocr_mode()?;
    // Silence between chunks, not the whole run: TurboOCR reads the uploaded PDF before it answers, so a big
    // file legitimately produces no bytes for minutes (2026-12-14: 150-186 MB PDFs were aborted at 120 s).
    let idle = env_seconds("TURBOOCR_IDLE_SECONDS", timeout)?;
    let handle = tokio::runtime::Handle::try_current().map_err(|_| {
        OcrError::Unavailable("no async runtime for the TurboOCR request".to_owned())
    })?;
    let dpi = render_dpi(pdf)?;
    handle.block_on(async {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(idle))
            .build()
            .map_err(|e| {
                OcrError::Unavailable(format!("TurboOCR client could not be built: {e}"))
            })?;
        let file = tokio::fs::File::open(pdf)
            .await
            .map_err(|e| OcrError::Unavailable(e.to_string()))?;
        let body = reqwest::Body::wrap_stream(tokio_util::io::ReaderStream::new(file));
        let response = client
            .post(format!("{url}/ocr/stream"))
            .query(&[
                ("mode", mode.as_str()),
                ("as_blocks", "1"),
                ("tables", "1"),
                ("autorotate", "1"),
            ])
            .query(&[("dpi", dpi)])
            .header("Content-Type", "application/pdf")
            .body(body)
            .send()
            .await
            .map_err(|e| OcrError::Unavailable(format!("{REQUEST_FAILED}: {e}")))?;
        if response.status() != reqwest::StatusCode::OK {
            let status = response.status().as_u16();
            let text = response.text().await.unwrap_or_default();
            let head: String = text.chars().take(300).collect();
            return Err(OcrError::Unavailable(format!(
                "TurboOCR returned HTTP {status}: {head}"
            )));
        }
        let mut pages: BTreeMap<i64, serde_json::Value> = BTreeMap::new();
        let mut expected: Option<i64> = None;
        let mut failed = 0i64;
        let mut ended = false;
        let mut stream = response.bytes_stream();
        let mut buffer: Vec<u8> = Vec::new();
        let mut handle_line = |line: &[u8]| -> Result<(), OcrError> {
            if Instant::now() > deadline {
                return Err(OcrError::Unavailable(format!(
                    "OCR processing exceeded {timeout} seconds"
                )));
            }
            if line.iter().all(u8::is_ascii_whitespace) {
                return Ok(());
            }
            let event: serde_json::Value = serde_json::from_slice(line).map_err(invalid_stream)?;
            let int = |name: &str| event.get(name).and_then(serde_json::Value::as_i64);
            match event.get("event").and_then(serde_json::Value::as_str) {
                Some("meta") => {
                    expected = Some(int("pages").ok_or_else(|| invalid_stream("'pages'"))?);
                }
                Some("page") => {
                    let index = int("page_index").ok_or_else(|| invalid_stream("'page_index'"))?;
                    pages.insert(index, event.clone());
                    if let (Some(report), Some(total)) = (on_progress, expected)
                        && total != 0
                    {
                        report(pages.len() as u64, total as u64);
                    }
                }
                Some("page_error") => failed += 1,
                Some("error") => {
                    let code = event.get("code").map_or_else(
                        || "None".to_owned(),
                        |c| c.as_str().map_or_else(|| c.to_string(), str::to_owned),
                    );
                    return Err(OcrError::Unavailable(format!(
                        "TurboOCR failed mid-stream: {code}"
                    )));
                }
                Some("end") => {
                    ended = true;
                    failed = failed.max(
                        event
                            .get("failed")
                            .and_then(serde_json::Value::as_i64)
                            .unwrap_or(0),
                    );
                }
                _ => {}
            }
            Ok(())
        };
        while let Some(chunk) = stream.next().await {
            let chunk = chunk
                .map_err(|e| OcrError::Unavailable(format!("TurboOCR stream interrupted: {e}")))?;
            buffer.extend_from_slice(&chunk);
            while let Some(end) = buffer.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = buffer.drain(..=end).collect();
                handle_line(&line[..line.len() - 1])?;
            }
        }
        if !buffer.is_empty() {
            handle_line(&buffer)?;
        }
        let count = pages.len() as i64;
        let Some(total) = expected else {
            return Err(OcrError::Unavailable(format!(
                "TurboOCR result incomplete: {count}/None pages, {failed} failed, ended={}",
                python_bool(ended)
            )));
        };
        if !ended || failed != 0 || count != total {
            return Err(OcrError::Unavailable(format!(
                "TurboOCR result incomplete: {count}/{total} pages, {failed} failed, ended={}",
                python_bool(ended)
            )));
        }
        let routed = pages
            .values()
            .filter(|p| p.get("mode").and_then(serde_json::Value::as_str) == Some("ocr"))
            .count() as i64;
        let content = ocr_layout::build_document_html(&pages);
        Ok(Streamed {
            content,
            page_count: total,
            pages_routed_to_ocr: routed,
            elapsed_ms: started.elapsed().as_millis() as i64,
        })
    })
}

const fn python_bool(value: bool) -> &'static str {
    if value { "True" } else { "False" }
}

/// `_extract_pdf`: refuse non-PDFs, stream, and on a decode error retry once with downscaled page images.
fn extract_pdf(pdf: &Path, on_progress: Option<Progress<'_>>) -> Result<Streamed, OcrError> {
    match ocr_pdf_fallback::check_pdf_file(pdf) {
        Ok(check) => {
            if let Some(message) = check.message() {
                return Err(OcrError::NoText(message.to_owned()));
            }
        }
        Err(error) => return Err(OcrError::Unavailable(error.to_string())),
    }
    let remote = match stream_pdf(pdf, on_progress) {
        Err(OcrError::Unavailable(message))
            if DECODE_ERRORS.iter().any(|c| message.contains(c)) =>
        {
            tracing::warn!(
                "TurboOCR could not decode {} ({message}); retrying with downscaled page images",
                pdf.display()
            );
            let copy = std::env::temp_dir().join(format!(
                "ocr-downscaled-{}-{}.pdf",
                std::process::id(),
                started_nanos()
            ));
            let rebuilt = ocr_pdf_fallback::downscaled_pdf_copy(pdf, &copy);
            let result = match rebuilt {
                Ok(true) => stream_pdf(&copy, on_progress),
                Ok(false) => Err(OcrError::Unavailable(message)),
                Err(build_error) => {
                    tracing::warn!(
                        "Could not build a downscaled copy of {}: {build_error}",
                        pdf.display()
                    );
                    Err(OcrError::Unavailable(message))
                }
            };
            let _ = std::fs::remove_file(&copy);
            result
        }
        other => other,
    };
    match remote {
        Err(error @ OcrError::Unavailable(_)) => {
            let languages = std::env::var("TESSERACT_LANGS").unwrap_or_default();
            if languages.trim().is_empty() {
                return Err(error);
            }
            tracing::warn!(%error, "TurboOCR failed; trying local Tesseract");
            tesseract::extract(pdf, &languages, on_progress).map_err(|local| {
                // Preserve the remote failure class for the scan's retry/outage logic.
                tracing::warn!(%local, "Local OCR failed; discarding partial text");
                error
            })
        }
        other => other,
    }
}

fn started_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos())
}

// ------------------------------------------------------------------------------------------------ the service

fn epub_error(error: ocr_epub::EpubError) -> OcrError {
    match error {
        ocr_epub::EpubError::NoText(m) => OcrError::NoText(m),
        ocr_epub::EpubError::Unavailable(m) => OcrError::Unavailable(m),
    }
}

/// `book_ocr_available`: true once the document has cached text. A PDF that is not a PDF is `NoText`; an EPUB is
/// extracted inline (well under a second) so "available" means "has extractable text".
pub fn book_ocr_available(config: &Config, book: &Book, format: &str) -> Result<bool, OcrError> {
    let format = normalize_format(format)?;
    let file = document_path(config, book, format)?;
    let meta = std::fs::metadata(&file).map_err(|e| OcrError::NotFound(e.to_string()))?;
    let key = cache_key(book, format, &meta)
        .ok_or_else(|| OcrError::Unavailable("file modification time unavailable".to_owned()))?;
    if is_ready(&config.cache_dir, &key.as_key()) {
        return Ok(true);
    }
    if format == "PDF" {
        match ocr_pdf_fallback::check_pdf_file(&file) {
            Ok(check) => {
                if let Some(message) = check.message() {
                    return Err(OcrError::NoText(message.to_owned()));
                }
            }
            Err(error) => return Err(OcrError::NotFound(error.to_string())),
        }
        return Ok(false);
    }
    match extract_book_ocr(config, book, format, None, true) {
        Ok(_) => Ok(true),
        Err(error) if error.is_unavailable() => Ok(false),
        Err(error) => Err(error),
    }
}

/// `extract_book_ocr`: the cached document, extracting it on a miss. With `allow_extract == false` a PDF miss is
/// `NotReady`, so request handlers never run a multi-minute TurboOCR extraction; an EPUB is always extracted inline.
///
/// Every real extraction (not a cache hit, not a refused `NotReady`) is logged for the `/data` statistics, whatever its
/// outcome: see [`crate::ocr_stats`].
pub fn extract_book_ocr(
    config: &Config,
    book: &Book,
    format: &str,
    on_progress: Option<Progress<'_>>,
    allow_extract: bool,
) -> Result<Document, OcrError> {
    extract_book_ocr_sourced(config, book, format, on_progress, allow_extract)
        .map(|(document, _)| document)
}

/// Where a document came from: the cache file already on disk, or an extraction that ran just now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Cached,
    Extracted,
}

/// [`extract_book_ocr`], also saying whether the document was a cache hit or was extracted by this call.
#[tracing::instrument(
    level = "debug",
    skip(config, book, on_progress),
    fields(book_id = book.id, format = %format, allow_extract)
)]
pub fn extract_book_ocr_sourced(
    config: &Config,
    book: &Book,
    format: &str,
    on_progress: Option<Progress<'_>>,
    allow_extract: bool,
) -> Result<(Document, Source), OcrError> {
    let format = normalize_format(format)?;
    let file = document_path(config, book, format)?;
    let meta = std::fs::metadata(&file).map_err(|e| OcrError::NotFound(e.to_string()))?;
    let key = cache_key(book, format, &meta)
        .ok_or_else(|| OcrError::Unavailable("file modification time unavailable".to_owned()))?;
    if let Some(document) = load_cached(config, &key) {
        return Ok((document, Source::Cached));
    }
    if !allow_extract && format == "PDF" {
        return Err(OcrError::NotReady(format!(
            "{format} of book {} has not been processed yet",
            book.id
        )));
    }
    let started = Instant::now();
    let outcome = extract_uncached(config, book, format, &file, &key, on_progress);
    log_attempt(config, book, format, started, &outcome);
    outcome.map(|document| (document, Source::Extracted))
}

/// Record one finished extraction. EPUBs are logged too (their wall time is local parsing, kept apart from OCR figures
/// by the `format` field).
fn log_attempt(
    config: &Config,
    book: &Book,
    format: &str,
    started: Instant,
    outcome: &Result<Document, OcrError>,
) {
    use crate::ocr_stats::{Attempt, Outcome};
    let wall_ms = started.elapsed().as_millis() as i64;
    let (kind, pdf, reason) = match outcome {
        Ok(document) => (
            Outcome::Ready,
            (format == "PDF").then_some((
                document.page_count,
                document.pages_routed_to_ocr,
                document.processing_time_ms,
            )),
            None,
        ),
        Err(OcrError::Unavailable(message)) => (Outcome::Unavailable, None, Some(message.as_str())),
        Err(OcrError::NoText(message)) => (Outcome::NoText, None, Some(message.as_str())),
        Err(OcrError::NotFound(message)) => (Outcome::NotFound, None, Some(message.as_str())),
        // Refused before any work; nothing to record.
        Err(OcrError::NotReady(_)) => return,
    };
    crate::ocr_stats::record(
        &config.cache_dir,
        &Attempt {
            book: book.id,
            format,
            outcome: kind,
            pdf,
            wall_ms,
            reason,
        },
    );
}

/// The work behind a cache miss: extract, sanitise, write the cache file, schedule the full-text push.
fn extract_uncached(
    config: &Config,
    book: &Book,
    format: &str,
    file: &Path,
    key: &OwnedKey,
    on_progress: Option<Progress<'_>>,
) -> Result<Document, OcrError> {
    let (content, page_count, routed, processing_time_ms) = if format == "PDF" {
        let streamed = extract_pdf(file, on_progress)?;
        (
            streamed.content,
            streamed.page_count,
            streamed.pages_routed_to_ocr,
            streamed.elapsed_ms,
        )
    } else {
        let started = Instant::now();
        let extracted = ocr_epub::extract_epub(file, key.book_id).map_err(epub_error)?;
        (
            extracted.content,
            extracted.page_count as i64,
            0,
            (started.elapsed().as_secs_f64() * 1000.0).round_ties_even() as i64,
        )
    };
    let document = Document {
        markdown_html: ocr_epub::clean_string(&content),
        page_count,
        pages_routed_to_ocr: routed,
        processing_time_ms,
    };
    std::fs::create_dir_all(&config.cache_dir).map_err(|e| OcrError::Unavailable(e.to_string()))?;
    let name = cache_file_name(&key.as_key());
    save_cache(&config.cache_dir, &name, &key.as_key(), &document)
        .map_err(|e| OcrError::Unavailable(e.to_string()))?;
    prune_superseded(&config.cache_dir, &name, book.id, format);
    if config.index_fulltext {
        index_later(book.id, format, &document.markdown_html);
    }
    Ok(document)
}

/// `replace_format_later`: derived data, written off this thread; a failure is logged and never fails the OCR job.
fn index_later(book_id: i64, format: &str, markup: &str) {
    let Some(luxir) = crate::luxir::Luxir::from_env() else {
        return;
    };
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let (format, markup) = (format.to_owned(), markup.to_owned());
    INDEX_TASKS.spawn_on(
        async move {
            if let Err(error) = luxir.replace_format(book_id, &format, &markup).await {
                tracing::warn!("Full-text index of book {book_id} {format} failed: {error}");
            }
        },
        &handle,
    );
}

/// What one scanned book format came to: from the cache, or freshly extracted (with its size, for the scan summary).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scanned {
    pub source: Source,
    pub page_count: i64,
    pub pages_routed_to_ocr: i64,
    pub processing_time_ms: i64,
}

/// `scan_book_ocr`: extract (and cache) one book format.
#[tracing::instrument(
    level = "debug",
    skip(config, book, on_progress),
    fields(book_id = book.id, format = %format)
)]
pub fn scan_book_ocr(
    config: &Config,
    book: &Book,
    format: &str,
    on_progress: Option<Progress<'_>>,
) -> Result<Scanned, OcrError> {
    let format = normalize_format(format)?;
    extract_book_ocr_sourced(config, book, format, on_progress, true).map(|(document, source)| {
        Scanned {
            source,
            page_count: document.page_count,
            pages_routed_to_ocr: document.pages_routed_to_ocr,
            processing_time_ms: document.processing_time_ms,
        }
    })
}
