//! Dry-run PDF compression audit: `/admin/pdf-audit` and its queue job.
//!
//! Each run measures the largest N PDFs (default 500; 0 = all), never writes one, and stores an estimate in
//! `<OCR cache dir>/../analysis/pdf_audit.json`. A book is a compression candidate when an image is placed above
//! 300 dpi (the floor TurboOCR's own fallback keeps) and the projected saving is at least 1 MiB and 10% of the file.
//! Monochrome CCITT/JBIG2 pages are reported but never counted as savings: they are already the smallest OCR input.
//! Effective resolution is derived from the image's pixel size against the page's MediaBox, which is exact for a
//! full-page scan (the library's dominant shape) and an upper bound for a smaller placed image; the report says so.
//!
//! The estimate is deliberately conservative: output ≈ input × 1.1 × (300/dpi)², the 1.1 factoring the measured
//! Ghostscript re-encode overhead. A rerun reuses an entry whose size and mtime are unchanged, so only new or changed
//! files are parsed.
//!
//! The job prototype reads with `lopdf` (the same parser the upload metadata and the OCR fallback use), so it cannot
//! decode encrypted files, JPEG 2000 or inline images; those are counted as skipped, never as savings.

use crate::AppState;
use crate::admin::{csrf_value, require_admin};
use crate::auth_page;
use crate::download::escape_html as e;
use crate::jobs::{Ctx, Job};
use crate::twofa::{csrf_ok, now, parse_form, redirect};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chrono::Utc;
use lopdf::{Dictionary, Document, Object, ObjectId};
use rusqlite::OpenFlags;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

/// Bump when the meaning of a stored entry changes; an older file is ignored as a whole.
pub const REPORT_VERSION: u32 = 1;
/// TurboOCR keeps a 300 dpi floor when it rebuilds an undecodable page, so 300 dpi is the OCR-safe target.
const TARGET_DPI: f64 = 300.0;
/// Encoder overhead over the pure pixel ratio at the target resolution. Pillow's q75 re-encode measured 0.98x
/// on book 349's pages; Ghostscript at QFactor 0.4 measured ~1.1x, part of which is its re-encode of untouched
/// images. 1.05 is the middle for a downsample-only pass at a quality that keeps OCR clean.
const REENCODE_OVERHEAD: f64 = 1.05;
/// A rewrite is worth it at this floor and share (10%).
const MIN_SAVING_BYTES: i64 = 1024 * 1024;
/// A checkpoint every this many books keeps a cancelled or crashed run useful.
const SAVE_EVERY: usize = 10;
/// Default scope: the largest PDFs, where the compression candidates are. `0` audits the whole library.
pub const DEFAULT_LIMIT: usize = 500;
/// Upper bound for the form value, so a typo cannot turn a bounded run into an accidental full pass.
pub const MAX_LIMIT: usize = 50_000;
/// The largest PDF the audit parses; a bigger one is reported as too large instead of exhausting memory.
const MAX_DOCUMENT_BYTES: u64 = 512 * 1024 * 1024;

const FORBIDDEN: (&str, &str) = (
    "Only administrators can audit PDF compression.",
    "Hanya administrator yang dapat mengaudit kompresi PDF.",
);

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/admin/pdf-audit", get(page))
        .route("/admin/pdf-audit/run", post(run))
}

// ------------------------------------------------------------------------------------------------ report

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BookAudit {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub size: i64,
    #[serde(default)]
    pub mtime_ns: i64,
    #[serde(default)]
    pub pages: i64,
    #[serde(default)]
    pub images: i64,
    /// Encoded bytes of the image XObjects (JPEG/JPX/CCITT payload, before decoding).
    #[serde(default)]
    pub image_bytes: i64,
    /// The share of `image_bytes` that is 1-bit or CCITT/JBIG2 encoded.
    #[serde(default)]
    pub mono_bytes: i64,
    /// Encoded bytes of images placed above 300 dpi (the part the estimate works on).
    #[serde(default)]
    pub hi_res_bytes: i64,
    #[serde(default)]
    pub text_pages: i64,
    #[serde(default)]
    pub estimate: i64,
    /// `candidate`, `no-gain`, `text-only`, `empty`, `missing`, `too-large`, `encrypted`, `unreadable`.
    #[serde(default)]
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Summary {
    #[serde(default)]
    pub pdfs: i64,
    #[serde(default)]
    pub bytes: i64,
    #[serde(default)]
    pub scanned: i64,
    #[serde(default)]
    pub candidates: i64,
    #[serde(default)]
    pub candidate_bytes: i64,
    #[serde(default)]
    pub estimated_saving: i64,
    #[serde(default)]
    pub missing: i64,
    #[serde(default)]
    pub unreadable: i64,
    #[serde(default)]
    pub text_only: i64,
    #[serde(default)]
    pub no_gain: i64,
    #[serde(default)]
    pub elapsed_seconds: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Report {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub built_at: String,
    #[serde(default)]
    pub complete: bool,
    /// PDFs in the library at the time of the run; `summary.pdfs` is the audited subset.
    #[serde(default)]
    pub library_total: i64,
    /// Requested cap: the largest N PDFs, or 0 for the whole library.
    #[serde(default)]
    pub limit: i64,
    #[serde(default)]
    pub library: String,
    #[serde(default)]
    pub summary: Summary,
    #[serde(default)]
    pub books: BTreeMap<String, BookAudit>,
}

impl Default for Report {
    fn default() -> Self {
        Self {
            version: REPORT_VERSION,
            built_at: String::new(),
            complete: false,
            library_total: 0,
            limit: 0,
            library: String::new(),
            summary: Summary::default(),
            books: BTreeMap::new(),
        }
    }
}

/// `<OCR cache dir>/../analysis/pdf_audit.json`, beside `corpus.json`.
pub fn report_path(state: &AppState) -> PathBuf {
    let directory = state
        .ocr_cache_directory
        .parent()
        .map_or_else(|| PathBuf::from("/config"), Path::to_path_buf);
    directory.join("analysis").join("pdf_audit.json")
}

pub fn load_report(path: &Path) -> Option<Report> {
    let bytes = std::fs::read(path).ok()?;
    let report: Report = serde_json::from_slice(&bytes).ok()?;
    (report.version == REPORT_VERSION).then_some(report)
}

fn save_report(path: &Path, report: &Report) -> Result<(), String> {
    if let Some(directory) = path.parent() {
        std::fs::create_dir_all(directory).map_err(|error| error.to_string())?;
    }
    let temporary = path.with_extension("json.tmp");
    let body = serde_json::to_vec(report).map_err(|error| error.to_string())?;
    std::fs::write(&temporary, body).map_err(|error| error.to_string())?;
    std::fs::rename(&temporary, path).map_err(|error| error.to_string())
}

// ------------------------------------------------------------------------------------------------ analysis

#[derive(Debug, Default, Clone, Copy)]
pub struct Facts {
    pub pages: i64,
    pub images: i64,
    pub image_bytes: i64,
    pub mono_bytes: i64,
    pub hi_res_bytes: i64,
    pub text_pages: i64,
    pub estimate: i64,
}

#[derive(Clone, Copy, Debug)]
struct Matrix {
    a: f64,
    b: f64,
    c: f64,
    d: f64,
    e: f64,
    f: f64,
}

impl Matrix {
    const IDENTITY: Self = Self {
        a: 1.0,
        b: 0.0,
        c: 0.0,
        d: 1.0,
        e: 0.0,
        f: 0.0,
    };

    /// PDF row-vector concatenation: the `cm` operand multiplied by the current CTM.
    fn multiply(self, other: Self) -> Self {
        Self {
            a: self.a * other.a + self.b * other.c,
            b: self.a * other.b + self.b * other.d,
            c: self.c * other.a + self.d * other.c,
            d: self.c * other.b + self.d * other.d,
            e: self.e * other.a + self.f * other.c + other.e,
            f: self.e * other.b + self.f * other.d + other.f,
        }
    }

    fn from_values(values: &[f64]) -> Option<Self> {
        (values.len() >= 6).then(|| Self {
            a: values[0],
            b: values[1],
            c: values[2],
            d: values[3],
            e: values[4],
            f: values[5],
        })
    }
}

#[derive(Clone, Debug)]
enum Operand {
    Number(f64),
    Name(Vec<u8>),
}

/// The pixel-scale factor the re-encode would use for one placed image: `1.0` when neither dimension is above
/// [`TARGET_DPI`], smaller when it is. Ghostscript scales both dimensions independently to the target.
pub fn scale_factor(dpi_x: f64, dpi_y: f64) -> f64 {
    if !(dpi_x.is_finite() && dpi_y.is_finite()) || dpi_x <= 0.0 || dpi_y <= 0.0 {
        return 1.0;
    }
    (TARGET_DPI / dpi_x).min(1.0) * (TARGET_DPI / dpi_y).min(1.0)
}

/// Projected saving of an image whose placed resolution is `factor` of its pixels. Zero at or above the target.
pub fn estimated_saving(bytes: i64, factor: f64) -> i64 {
    if bytes <= 0 || !factor.is_finite() || factor >= 1.0 {
        return 0;
    }
    (((bytes as f64) * (1.0 - REENCODE_OVERHEAD * factor)).max(0.0)) as i64
}

/// The factor for an image drawn into the unit square transformed by `ctm`.
fn placement_factor(ctm: Matrix, width_px: i64, height_px: i64) -> f64 {
    let width_pt = ctm.a.hypot(ctm.b);
    let height_pt = ctm.c.hypot(ctm.d);
    if width_pt < 0.5 || height_pt < 0.5 {
        return 1.0;
    }
    let dpi_x = width_px as f64 * 72.0 / width_pt;
    let dpi_y = height_px as f64 * 72.0 / height_pt;
    scale_factor(dpi_x, dpi_y)
}

/// `candidate` only when the saving is worth the rewrite; `images == 0` separates a text PDF from an empty one.
pub fn reason(size: i64, images: i64, text_pages: i64, estimate: i64) -> &'static str {
    if images == 0 {
        if text_pages > 0 { "text-only" } else { "empty" }
    } else if estimate >= MIN_SAVING_BYTES
        // Integer arithmetic: `100_000_000 * 0.10` is 10_000_000.000000002 in f64 and would refuse an exact 10%.
        && i128::from(estimate) * 100 >= i128::from(size.max(0)) * 10
    {
        "candidate"
    } else {
        "no-gain"
    }
}

/// Parse one PDF. `Ok` also carries a skip reason (`encrypted`), so callers keep the entry useful.
pub fn analyse_pdf(path: &Path, size: i64) -> Result<Facts, &'static str> {
    if size as u64 > MAX_DOCUMENT_BYTES {
        return Err("too-large");
    }
    let document = Document::load(path).map_err(|_| "unreadable")?;
    if document.is_encrypted() {
        return Err("encrypted");
    }
    Ok(analyse_document(&document))
}

pub fn analyse_document(document: &Document) -> Facts {
    let mut facts = Facts::default();
    let mut factors: std::collections::HashMap<ObjectId, f64> = std::collections::HashMap::new();
    for (_, page_id) in document.get_pages() {
        facts.pages += 1;
        if page_has_text(document, page_id) {
            facts.text_pages += 1;
        }
        let mut form_path = Vec::new();
        let placed = walk_page_content(document, page_id, &mut factors, &mut form_path);
        if placed == 0 {
            // A content stream this parser cannot read: fall back to the page box, which is exact for a full-page
            // scan and a lower bound for a smaller placement.
            fallback_page_images(document, page_id, &mut factors);
        }
    }
    for (id, factor) in factors {
        let Some(image) = image_facts(document, id) else {
            continue;
        };
        facts.images += 1;
        facts.image_bytes += image.bytes;
        if image.mono {
            facts.mono_bytes += image.bytes;
            continue;
        }
        let saving = estimated_saving(image.bytes, factor);
        if saving > 0 {
            facts.hi_res_bytes += image.bytes;
            facts.estimate += saving;
        }
    }
    facts
}

/// Walk the page's content operators, tracking `cm`/`q`/`Q` and resolving `Do` to image and form XObjects.
/// Returns the number of image placements seen, so an unreadable stream falls back to [`fallback_page_images`].
fn walk_page_content(
    document: &Document,
    page_id: ObjectId,
    images: &mut std::collections::HashMap<ObjectId, f64>,
    form_path: &mut Vec<ObjectId>,
) -> usize {
    let Ok(content) = document.get_page_content_with_limit(page_id, 8 * 1024 * 1024) else {
        return 0;
    };
    let Some(resources) = page_resources(document, page_id) else {
        return 0;
    };
    walk_content(
        document,
        &content,
        resources,
        Matrix::IDENTITY,
        0,
        images,
        form_path,
    )
}

fn walk_content(
    document: &Document,
    content: &[u8],
    resources: &Dictionary,
    ctm: Matrix,
    depth: usize,
    images: &mut std::collections::HashMap<ObjectId, f64>,
    form_path: &mut Vec<ObjectId>,
) -> usize {
    if depth > 16 {
        return 0;
    }
    let mut seen = 0usize;
    let mut stack: Vec<Matrix> = Vec::new();
    let mut current = ctm;
    iterate_operators(content, |operator, operands| match operator {
        b"q" => stack.push(current),
        b"Q" => {
            if let Some(previous) = stack.pop() {
                current = previous;
            }
        }
        b"cm" => {
            let values: Vec<f64> = operands
                .iter()
                .filter_map(|operand| match operand {
                    Operand::Number(value) => Some(*value),
                    Operand::Name(_) => None,
                })
                .collect();
            if let Some(matrix) = Matrix::from_values(&values[values.len().saturating_sub(6)..]) {
                current = matrix.multiply(current);
            }
        }
        b"Do" => {
            let Some(Operand::Name(name)) = operands.last() else {
                return;
            };
            let Some((stream, id)) = xobject(document, resources, name) else {
                return;
            };
            let subtype = stream.dict.get(b"Subtype").and_then(Object::as_name).ok();
            match subtype {
                Some(b"Image") => {
                    let Some(image) =
                        id.and_then(|id| image_facts(document, id).map(|facts| (id, facts)))
                    else {
                        return;
                    };
                    let (id, facts) = image;
                    let factor = placement_factor(current, facts.width, facts.height);
                    images
                        .entry(id)
                        .and_modify(|value| *value = value.min(factor))
                        .or_insert(factor);
                    seen += 1;
                }
                Some(b"Form") => {
                    // The path, not a document-wide visited set: a form may be drawn on several pages (or twice on
                    // one) at different scales, and a cycle must still not recurse.
                    if let Some(id) = id
                        && form_path.contains(&id)
                    {
                        return;
                    }
                    let nested_content = stream.decompressed_content().ok();
                    let Some(nested_content) = nested_content else {
                        return;
                    };
                    let matrix = form_matrix(document, &stream.dict);
                    let nested = stream
                        .dict
                        .get(b"Resources")
                        .ok()
                        .and_then(|value| document.dereference(value).ok())
                        .and_then(|(_, value)| value.as_dict().ok())
                        .unwrap_or(resources);
                    if let Some(id) = id {
                        form_path.push(id);
                    }
                    seen += walk_content(
                        document,
                        &nested_content,
                        nested,
                        matrix.multiply(current),
                        depth + 1,
                        images,
                        form_path,
                    );
                    if id.is_some() {
                        form_path.pop();
                    }
                }
                _ => {}
            }
        }
        _ => {}
    });
    seen
}

fn xobject<'a>(
    document: &'a Document,
    resources: &'a Dictionary,
    name: &[u8],
) -> Option<(&'a lopdf::Stream, Option<ObjectId>)> {
    let xobjects = document
        .dereference(resources.get(b"XObject").ok()?)
        .ok()?
        .1
        .as_dict()
        .ok()?;
    let (id, object) = document.dereference(xobjects.get(name).ok()?).ok()?;
    Some((object.as_stream().ok()?, id))
}

fn form_matrix(document: &Document, dict: &Dictionary) -> Matrix {
    let Ok(value) = dict.get(b"Matrix") else {
        return Matrix::IDENTITY;
    };
    let Ok((_, array)) = document.dereference(value) else {
        return Matrix::IDENTITY;
    };
    let Ok(items) = array.as_array() else {
        return Matrix::IDENTITY;
    };
    let values: Vec<f64> = items
        .iter()
        .filter_map(|item| {
            let (_, value) = document.dereference(item).ok()?;
            value
                .as_float_f64()
                .ok()
                .or_else(|| value.as_i64().ok().map(|value| value as f64))
        })
        .collect();
    Matrix::from_values(&values).unwrap_or(Matrix::IDENTITY)
}

/// The page-box fallback: every image XObject of the resources counts as a full-page placement.
fn fallback_page_images(
    document: &Document,
    page_id: ObjectId,
    images: &mut std::collections::HashMap<ObjectId, f64>,
) {
    let (Some((width, height)), Some(resources)) = (
        media_box(document, page_id),
        page_resources(document, page_id),
    ) else {
        return;
    };
    let (width, height) = if rotation(document, page_id) % 180 == 90 {
        (height, width)
    } else {
        (width, height)
    };
    let mut page_images = Vec::new();
    let mut visited = HashSet::new();
    collect_images(document, resources, &mut visited, &mut page_images, 0);
    for id in page_images {
        let Some(image) = image_facts(document, id) else {
            continue;
        };
        let dpi_x = image.width as f64 * 72.0 / width;
        let dpi_y = image.height as f64 * 72.0 / height;
        let factor = scale_factor(dpi_x, dpi_y);
        images
            .entry(id)
            .and_modify(|value| *value = value.min(factor))
            .or_insert(factor);
    }
}

/// The page's `/Resources`, inherited from the page tree like the OCR fallback reads it.
fn page_resources(document: &Document, page_id: ObjectId) -> Option<&Dictionary> {
    let mut node = document.get_dictionary(page_id).ok()?;
    for _ in 0..64 {
        if let Ok(resources) = node.get(b"Resources") {
            return document.dereference(resources).ok()?.1.as_dict().ok();
        }
        let parent = node.get(b"Parent").ok()?;
        node = document.dereference(parent).ok()?.1.as_dict().ok()?;
    }
    None
}

fn media_box(document: &Document, page_id: ObjectId) -> Option<(f64, f64)> {
    let mut node = document.get_dictionary(page_id).ok()?;
    for _ in 0..64 {
        if let Ok(value) = node.get(b"MediaBox")
            && let Ok((_, array)) = document.dereference(value)
            && let Ok(items) = array.as_array()
            && items.len() == 4
        {
            let number = |index: usize| -> Option<f64> {
                let (_, value) = document.dereference(&items[index]).ok()?;
                value
                    .as_float_f64()
                    .ok()
                    .or_else(|| value.as_i64().ok().map(|value| value as f64))
            };
            if let (Some(x0), Some(y0), Some(x1), Some(y1)) =
                (number(0), number(1), number(2), number(3))
            {
                let (width, height) = ((x1 - x0).abs(), (y1 - y0).abs());
                if width > 1.0 && height > 1.0 {
                    return Some((width, height));
                }
            }
        }
        let parent = node.get(b"Parent").ok()?;
        node = document.dereference(parent).ok()?.1.as_dict().ok()?;
    }
    None
}

fn rotation(document: &Document, page_id: ObjectId) -> i64 {
    document
        .get_dictionary(page_id)
        .ok()
        .and_then(|dict| dict.get(b"Rotate").ok())
        .and_then(|value| value.as_i64().ok())
        .unwrap_or(0)
        .rem_euclid(360)
}

fn collect_images(
    document: &Document,
    resources: &Dictionary,
    seen: &mut HashSet<ObjectId>,
    out: &mut Vec<ObjectId>,
    depth: usize,
) {
    if depth > 16 || out.len() > 50_000 {
        return;
    }
    let Ok(xobjects) = resources.get(b"XObject") else {
        return;
    };
    let Ok((_, xobjects)) = document.dereference(xobjects) else {
        return;
    };
    let Ok(xobjects) = xobjects.as_dict() else {
        return;
    };
    for (_, entry) in xobjects {
        let Ok((id, object)) = document.dereference(entry) else {
            continue;
        };
        let Ok(stream) = object.as_stream() else {
            continue;
        };
        let subtype = stream.dict.get(b"Subtype").and_then(Object::as_name).ok();
        match subtype {
            Some(b"Image") => {
                if let Some(id) = id
                    && !out.contains(&id)
                {
                    out.push(id);
                }
            }
            Some(b"Form") => {
                if let Some(id) = id
                    && !seen.insert(id)
                {
                    continue;
                }
                let nested = stream
                    .dict
                    .get(b"Resources")
                    .ok()
                    .and_then(|value| document.dereference(value).ok())
                    .and_then(|(_, value)| value.as_dict().ok())
                    .unwrap_or(resources);
                collect_images(document, nested, seen, out, depth + 1);
            }
            _ => {}
        }
    }
}

struct ImageFacts {
    bytes: i64,
    width: i64,
    height: i64,
    mono: bool,
}

fn image_facts(document: &Document, id: ObjectId) -> Option<ImageFacts> {
    let stream = document.get_object(id).ok()?.as_stream().ok()?;
    let width = number(document, &stream.dict, b"Width")?;
    let height = number(document, &stream.dict, b"Height")?;
    if width <= 0 || height <= 0 {
        return None;
    }
    let bits = number(document, &stream.dict, b"BitsPerComponent").unwrap_or(8);
    let mask = stream
        .dict
        .get(b"ImageMask")
        .ok()
        .and_then(|value| value.as_bool().ok())
        .unwrap_or(false);
    let filters = filter_names(document, &stream.dict);
    let mono = mask
        || bits == 1
        || filters
            .iter()
            .any(|name| name == b"CCITTFaxDecode" || name == b"JBIG2Decode");
    Some(ImageFacts {
        bytes: stream.content.len() as i64,
        width,
        height,
        mono,
    })
}

fn number(document: &Document, dict: &Dictionary, key: &[u8]) -> Option<i64> {
    let value = dict.get(key).ok()?;
    let (_, value) = document.dereference(value).ok()?;
    value.as_i64().ok()
}

fn filter_names(document: &Document, dict: &Dictionary) -> Vec<Vec<u8>> {
    let Ok(value) = dict.get(b"Filter") else {
        return Vec::new();
    };
    let Ok((_, value)) = document.dereference(value) else {
        return Vec::new();
    };
    match value {
        Object::Name(name) => vec![name.clone()],
        Object::Array(items) => items
            .iter()
            .filter_map(|item| {
                let (_, value) = document.dereference(item).ok()?;
                value.as_name().ok().map(<[u8]>::to_vec)
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn page_has_text(document: &Document, page_id: ObjectId) -> bool {
    document
        .get_page_content_with_limit(page_id, 2 * 1024 * 1024)
        .is_ok_and(|content| has_text_operator(&content))
}

/// True when the content stream draws text (`Tj`, `TJ`, `'`, `"` outside strings and comments).
pub fn has_text_operator(data: &[u8]) -> bool {
    let mut found = false;
    iterate_operators(data, |operator, _| {
        if matches!(operator, b"Tj" | b"TJ" | b"'" | b"\"") {
            found = true;
        }
    });
    found
}

/// A small PDF content tokenizer: visits every operator with the operands since the previous operator. Strings,
/// hex strings, comments and arrays are skipped; names are kept because `Do` takes one.
fn iterate_operators(data: &[u8], mut visit: impl FnMut(&[u8], &[Operand])) {
    let mut operands: Vec<Operand> = Vec::new();
    let mut index = 0;
    while index < data.len() {
        match data[index] {
            b'%' => {
                while index < data.len() && data[index] != b'\n' && data[index] != b'\r' {
                    index += 1;
                }
            }
            b'(' => {
                index += 1;
                let mut depth = 1usize;
                while index < data.len() && depth > 0 {
                    match data[index] {
                        b'\\' => index += 2,
                        b'(' => {
                            depth += 1;
                            index += 1;
                        }
                        b')' => {
                            depth -= 1;
                            index += 1;
                        }
                        _ => index += 1,
                    }
                }
            }
            b'<' => {
                if data.get(index + 1) == Some(&b'<') {
                    index += 2;
                } else {
                    index += 1;
                    while index < data.len() && data[index] != b'>' {
                        index += 1;
                    }
                    index += 1;
                }
            }
            b'>' => {
                index += if data.get(index + 1) == Some(&b'>') {
                    2
                } else {
                    1
                };
            }
            b'/' => {
                index += 1;
                let start = index;
                while index < data.len() && !is_delimiter(data[index]) {
                    index += 1;
                }
                operands.push(Operand::Name(data[start..index].to_vec()));
            }
            b')' | b'[' | b']' | b'{' | b'}' => index += 1,
            // `'` and `"` are operators (text-showing variants) AND delimiters; visit them before the token branch
            // or the token scan makes no progress.
            b'\'' | b'"' => {
                visit(&data[index..index + 1], &operands);
                operands.clear();
                index += 1;
            }
            byte if byte.is_ascii_whitespace() => index += 1,
            _ => {
                let start = index;
                while index < data.len() && !is_delimiter(data[index]) {
                    index += 1;
                }
                let token = &data[start..index];
                if token.is_empty() {
                    // A delimiter without its own arm would otherwise leave `index` in place forever.
                    index += 1;
                    continue;
                }
                if let Ok(text) = std::str::from_utf8(token)
                    && let Ok(value) = text.parse::<f64>()
                {
                    operands.push(Operand::Number(value));
                    continue;
                }
                visit(token, &operands);
                operands.clear();
            }
        }
    }
}

fn is_delimiter(byte: u8) -> bool {
    byte.is_ascii_whitespace()
        || matches!(
            byte,
            b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%' | b'\'' | b'"'
        )
}

// ------------------------------------------------------------------------------------------------ job

struct PdfBook {
    id: i64,
    path: String,
    name: String,
    title: String,
    size: i64,
}

fn load_pdfs(metadata_db: &Path) -> Result<Vec<PdfBook>, String> {
    let connection = rusqlite::Connection::open_with_flags(
        metadata_db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| error.to_string())?;
    let mut statement = connection
        .prepare(
            "SELECT b.id, b.path, d.name, COALESCE(b.title, ''), COALESCE(d.uncompressed_size, 0)
             FROM books b JOIN data d ON d.book = b.id
             WHERE upper(d.format) = 'PDF'
             ORDER BY COALESCE(d.uncompressed_size, 0) DESC, b.id",
        )
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map([], |row| {
            Ok(PdfBook {
                id: row.get(0)?,
                path: row.get(1)?,
                name: row.get(2)?,
                title: row.get(3)?,
                size: row.get(4)?,
            })
        })
        .map_err(|error| error.to_string())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())
}

/// The stored file, exact first (the normal case), then a case-insensitive name in the same folder (the 3 ABG
/// directories whose `name` differs from the file by case).
fn find_pdf(library: &Path, folder: &str, name: &str) -> Option<PathBuf> {
    let directory = library.join(folder);
    let direct = directory.join(format!("{name}.pdf"));
    if direct.is_file() {
        return Some(direct);
    }
    let wanted = format!("{name}.pdf").to_lowercase();
    std::fs::read_dir(&directory)
        .ok()?
        .flatten()
        .find_map(|entry| {
            let file_name = entry.file_name();
            (file_name.to_string_lossy().to_lowercase() == wanted
                && entry
                    .file_type()
                    .map(|kind| kind.is_file())
                    .unwrap_or(false))
            .then(|| entry.path())
        })
}

fn mtime_ns(metadata: &std::fs::Metadata) -> i64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|duration| i64::try_from(duration.as_nanos()).ok())
        .unwrap_or(0)
}

pub struct PdfCompressionAudit {
    pub metadata_db: PathBuf,
    pub library: PathBuf,
    pub report_path: PathBuf,
    /// The largest N PDFs to audit; 0 means every PDF.
    pub limit: usize,
}

impl PdfCompressionAudit {
    pub fn from_state(
        state: &AppState,
        settings: &crate::settings::Settings,
        limit: usize,
    ) -> Self {
        Self {
            metadata_db: settings.metadata_db(),
            library: settings.book_path().to_path_buf(),
            report_path: report_path(state),
            limit,
        }
    }
}

impl Job for PdfCompressionAudit {
    fn name(&self) -> String {
        "PDF Compression Audit".to_owned()
    }

    fn cancellable(&self) -> bool {
        true
    }

    fn run(self: Box<Self>, ctx: &Ctx) -> Result<(), String> {
        let report = audit_library(
            &self.metadata_db,
            &self.library,
            &self.report_path,
            self.limit,
            &mut |fraction, message| {
                ctx.progress(fraction);
                ctx.message(message.to_owned());
            },
            &|| ctx.cancelled(),
        )?;
        ctx.message(format!(
            "Audited {} PDFs ({} candidates)",
            report.books.len(),
            report.summary.candidates
        ));
        Ok(())
    }
}

/// The job body, without the queue: one pass over the largest `limit` PDF rows (`0` = all), a checkpoint every
/// [`SAVE_EVERY`] books, the report written atomically on every save. `progress` gets (fraction, message);
/// `cancelled` is polled per book.
pub fn audit_library(
    metadata_db: &Path,
    library: &Path,
    report_path: &Path,
    limit: usize,
    progress: &mut dyn FnMut(f64, &str),
    cancelled: &dyn Fn() -> bool,
) -> Result<Report, String> {
    if library.as_os_str().is_empty() {
        return Err("Calibre library path is empty".to_owned());
    }
    let mut books = load_pdfs(metadata_db)?;
    let library_total = books.len();
    if limit > 0 {
        books.truncate(limit);
    }
    let total = books.len();
    let started = Instant::now();
    let mut report = load_report(report_path).unwrap_or_default();
    report.library = library.display().to_string();
    report.complete = false;
    report.library_total = i64::try_from(library_total).unwrap_or(i64::MAX);
    report.limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let live: HashSet<i64> = books.iter().map(|book| book.id).collect();
    report.books.retain(|key, _| {
        key.parse::<i64>()
            .map(|id| live.contains(&id))
            .unwrap_or(false)
    });
    for (index, book) in books.iter().enumerate() {
        if cancelled() {
            break;
        }
        progress(
            index as f64 / total.max(1) as f64,
            &format!("Auditing PDF {}/{total} (largest first)", index + 1),
        );
        let key = book.id.to_string();
        let file = find_pdf(library, &book.path, &book.name);
        let (size, mtime) = match &file {
            Some(path) => std::fs::metadata(path)
                .map(|metadata| {
                    (
                        i64::try_from(metadata.len()).unwrap_or(i64::MAX),
                        mtime_ns(&metadata),
                    )
                })
                .unwrap_or((book.size, 0)),
            None => (book.size, 0),
        };
        let mut entry = match report.books.get(&key) {
            Some(previous) if previous.size == size && previous.mtime_ns == mtime => {
                previous.clone()
            }
            _ => match &file {
                None => BookAudit {
                    size,
                    mtime_ns: mtime,
                    reason: "missing".to_owned(),
                    ..BookAudit::default()
                },
                Some(path) => match analyse_pdf(path, size) {
                    Ok(facts) => BookAudit {
                        size,
                        mtime_ns: mtime,
                        pages: facts.pages,
                        images: facts.images,
                        image_bytes: facts.image_bytes,
                        mono_bytes: facts.mono_bytes,
                        hi_res_bytes: facts.hi_res_bytes,
                        text_pages: facts.text_pages,
                        estimate: facts.estimate,
                        reason: reason(size, facts.images, facts.text_pages, facts.estimate)
                            .to_owned(),
                        ..BookAudit::default()
                    },
                    Err(reason) => BookAudit {
                        size,
                        mtime_ns: mtime,
                        reason: reason.to_owned(),
                        ..BookAudit::default()
                    },
                },
            },
        };
        entry.title = book.title.clone();
        report.books.insert(key, entry);
        if (index + 1) % SAVE_EVERY == 0 {
            report.summary = summarize(&report, started.elapsed().as_secs());
            let _ = save_report(report_path, &report);
        }
    }
    report.summary = summarize(&report, started.elapsed().as_secs());
    report.built_at = Utc::now().to_rfc3339();
    report.complete = !cancelled();
    save_report(report_path, &report)?;
    progress(1.0, "PDF audit finished");
    Ok(report)
}

fn summarize(report: &Report, elapsed_seconds: u64) -> Summary {
    let mut summary = Summary::default();
    for entry in report.books.values() {
        summary.pdfs += 1;
        summary.bytes += entry.size;
        match entry.reason.as_str() {
            "candidate" => {
                summary.candidates += 1;
                summary.candidate_bytes += entry.size;
                summary.estimated_saving += entry.estimate;
            }
            "missing" => summary.missing += 1,
            "text-only" => summary.text_only += 1,
            "no-gain" => summary.no_gain += 1,
            "unreadable" | "encrypted" | "too-large" => summary.unreadable += 1,
            _ => {}
        }
        if !matches!(
            entry.reason.as_str(),
            "missing" | "unreadable" | "encrypted" | "too-large"
        ) {
            summary.scanned += 1;
        }
    }
    summary.elapsed_seconds = i64::try_from(elapsed_seconds).unwrap_or(i64::MAX);
    summary
}

// ------------------------------------------------------------------------------------------------ routes

async fn page(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let admin = match require_admin(&state, &headers, "/admin/pdf-audit", FORBIDDEN).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let path = report_path(&state);
    let report = tokio::task::spawn_blocking(move || load_report(&path))
        .await
        .ok()
        .flatten();
    let running = state
        .queue()
        .tasks()
        .iter()
        .any(|task| task.name == "PDF Compression Audit" && !task.stat.dead());
    let csrf = csrf_value(&admin, &headers);
    let body = render_page(
        &admin,
        &csrf,
        report.as_ref(),
        running,
        query.contains_key("queued"),
        query.contains_key("csrf"),
    );
    let shell = auth_page::layout_htmx(
        &admin.settings.title,
        admin.locale,
        "PDF Compression Audit",
        &body,
        &admin.name,
        &csrf,
        true,
    );
    let mut response = (StatusCode::OK, shell).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/html; charset=utf-8"),
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("private, no-store"),
    );
    response
}

async fn run(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    let admin = match require_admin(&state, &headers, "/admin/pdf-audit", FORBIDDEN).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let mut form = parse_form(&String::from_utf8_lossy(&body));
    if let Some(token) = headers
        .get("x-csrftoken")
        .and_then(|value| value.to_str().ok())
        .filter(|token| !token.is_empty())
    {
        form.push(("csrf_token".to_owned(), token.to_owned()));
    }
    if !csrf_ok(&state, &headers, &form, &admin.secret, now()).await {
        return redirect("/admin/pdf-audit?csrf=1", None);
    }
    if state
        .queue()
        .tasks()
        .iter()
        .any(|task| task.name == "PDF Compression Audit" && !task.stat.dead())
    {
        return redirect("/admin/pdf-audit?queued=1", None);
    }
    let settings = match state.settings().await {
        Ok(settings) => settings,
        Err(_) => return redirect("/admin/pdf-audit", None),
    };
    let limit = form
        .iter()
        .rev()
        .find(|(key, _)| key == "limit")
        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_LIMIT)
        .min(MAX_LIMIT);
    let job = PdfCompressionAudit::from_state(&state, &settings, limit);
    state.queue().add(Some(&admin.name), job, false);
    redirect("/admin/pdf-audit?queued=1", None)
}

fn megabytes(bytes: i64) -> String {
    format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
}

fn gigabytes(bytes: i64) -> String {
    format!("{:.1} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
}

fn render_page(
    admin: &crate::admin::Admin,
    csrf: &str,
    report: Option<&Report>,
    running: bool,
    queued: bool,
    csrf_failed: bool,
) -> String {
    let english = admin.locale.starts_with("en");
    let label = |en: &'static str, id: &'static str| if english { en } else { id };
    let mut out = String::new();
    out.push_str("<section class=\"plain-section\">");
    out.push_str(&format!(
        "<h1 class=\"plain-title\">{}</h1>",
        label("PDF Compression Audit", "Audit Kompresi PDF")
    ));
    out.push_str(&format!(
        "<p>{}</p>",
        label(
            "Read-only dry run: PDFs are measured, none is changed. By default the largest 500 PDFs are audited \
             (put 0 for every PDF). A file is a candidate when an image is placed above 300 dpi and the projected \
             saving is at least 1 MB and 10% of the file. Bitonal CCITT/JBIG2 pages are never counted. Effective \
             resolution is derived from the image's pixels against the page box, an upper bound for images \
             smaller than the page.",
            "Uji coba baca-saja: PDF diukur, tidak ada yang diubah. Secara bawaan 500 PDF terbesar yang diaudit \
             (isi 0 untuk semua PDF). Sebuah berkas menjadi kandidat bila gambar ditempatkan di atas 300 dpi dan \
             proyeksi penghematan minimal 1 MB dan 10% dari berkas. Halaman bitonal CCITT/JBIG2 tidak pernah \
             dihitung. Resolusi efektif diturunkan dari piksel gambar terhadap kotak halaman, batas atas untuk \
             gambar yang lebih kecil dari halaman."
        )
    ));
    if queued {
        out.push_str(&format!(
            "<p role=\"status\">{}</p>",
            label(
                "Audit queued. Watch its progress on the Tasks page.",
                "Audit dimasukkan ke antrean. Pantau kemajuannya di halaman Tasks."
            )
        ));
    }
    if csrf_failed {
        out.push_str(&format!(
            "<p role=\"status\">{}</p>",
            label(
                "The request was refused: the form expired. Try again.",
                "Permintaan ditolak: formulir kedaluwarsa. Coba lagi."
            )
        ));
    }
    if running {
        out.push_str(&format!(
            "<p role=\"status\">{}</p>",
            label("An audit is running.", "Audit sedang berjalan.")
        ));
    }
    let limit_value = report.map_or(DEFAULT_LIMIT, |report| report.limit.max(0) as usize);
    out.push_str("<form method=\"post\" action=\"/admin/pdf-audit/run\">");
    out.push_str(&format!(
        "<input type=\"hidden\" name=\"csrf_token\" value=\"{}\">",
        e(csrf)
    ));
    out.push_str(&format!(
        "<label>{} <input type=\"number\" name=\"limit\" min=\"0\" max=\"{MAX_LIMIT}\" value=\"{limit_value}\"></label> ",
        label(
            "Largest PDFs to audit (0 = every PDF)",
            "PDF terbesar yang diaudit (0 = semua PDF)"
        )
    ));
    out.push_str(&format!(
        "<button type=\"submit\"{}>{}</button></form>",
        if running { " disabled" } else { "" },
        label("Run dry run", "Jalankan uji coba")
    ));
    match report {
        None => out.push_str(&format!(
            "<p>{}</p>",
            label("No audit has run yet.", "Belum ada audit yang dijalankan.")
        )),
        Some(report) => {
            let s = &report.summary;
            out.push_str("<h2>");
            out.push_str(label("Summary", "Ringkasan"));
            out.push_str("</h2><table><tbody>");
            let row =
                |name: String, value: String| format!("<tr><th>{name}</th><td>{value}</td></tr>");
            let pdfs = if report.library_total > s.pdfs {
                format!("{} of {} (largest first)", s.pdfs, report.library_total)
            } else {
                s.pdfs.to_string()
            };
            out.push_str(&row(label("PDF files", "Berkas PDF").to_owned(), pdfs));
            out.push_str(&row(
                label("Library bytes", "Ukuran pustaka").to_owned(),
                gigabytes(s.bytes),
            ));
            out.push_str(&row(
                label("Scanned", "Terbaca").to_owned(),
                s.scanned.to_string(),
            ));
            out.push_str(&row(
                label("Candidates", "Kandidat").to_owned(),
                format!("{} ({})", s.candidates, megabytes(s.candidate_bytes)),
            ));
            out.push_str(&row(
                label("Projected saving", "Proyeksi penghematan").to_owned(),
                format!(
                    "{} ({:.0}%)",
                    megabytes(s.estimated_saving),
                    if s.bytes > 0 {
                        s.estimated_saving as f64 * 100.0 / s.bytes as f64
                    } else {
                        0.0
                    }
                ),
            ));
            out.push_str(&row(
                label("No gain", "Tanpa penghematan").to_owned(),
                s.no_gain.to_string(),
            ));
            out.push_str(&row(
                label("Text-only", "Hanya teks").to_owned(),
                s.text_only.to_string(),
            ));
            out.push_str(&row(
                label("Skipped", "Dilewati").to_owned(),
                format!("{} missing, {} unreadable", s.missing, s.unreadable),
            ));
            out.push_str(&row(
                label("Finished", "Selesai").to_owned(),
                format!("{} ({} s)", e(&report.built_at), s.elapsed_seconds),
            ));
            if !report.complete {
                out.push_str(&row(
                    label("Note", "Catatan").to_owned(),
                    label("incomplete (cancelled)", "tidak lengkap (dibatalkan)").to_owned(),
                ));
            }
            out.push_str("</tbody></table>");
            let mut candidates: Vec<(&String, &BookAudit)> = report
                .books
                .iter()
                .filter(|(_, entry)| entry.reason == "candidate")
                .collect();
            candidates.sort_by_key(|(_, entry)| std::cmp::Reverse(entry.estimate));
            if !candidates.is_empty() {
                out.push_str(&format!(
                    "<h2>{}</h2><div class=\"plain-table-wrap\"><table><thead><tr><th>ID</th><th>{}</th><th>{}</th><th>{}</th><th>{}</th><th>{}</th></tr></thead><tbody>",
                    label("Top candidates", "Kandidat teratas"),
                    label("Title", "Judul"),
                    label("Size", "Ukuran"),
                    label("Projected", "Proyeksi"),
                    label("High-resolution bytes", "Bita resolusi tinggi"),
                    label("Images", "Gambar"),
                ));
                for (id, entry) in candidates.into_iter().take(100) {
                    out.push_str(&format!(
                        "<tr><td><a href=\"/admin/book/{id}\">{id}</a></td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                        e(&entry.title),
                        megabytes(entry.size),
                        megabytes(entry.estimate),
                        megabytes(entry.hi_res_bytes),
                        entry.images,
                    ));
                }
                out.push_str("</tbody></table></div>");
            }
        }
    }
    out.push_str("</section>");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use lopdf::Stream;

    #[test]
    fn the_estimate_is_zero_at_or_below_the_ocr_floor() {
        assert_eq!(scale_factor(300.0, 300.0), 1.0);
        assert_eq!(scale_factor(150.0, 150.0), 1.0);
        assert!(scale_factor(305.0, 305.0) < 1.0);
        assert_eq!(estimated_saving(10_000_000, 1.0), 0);
        assert_eq!(estimated_saving(10_000_000, scale_factor(300.0, 300.0)), 0);
        // 305 dpi is above the target but the 1.1 re-encode overhead eats the gain.
        assert_eq!(estimated_saving(10_000_000, scale_factor(305.0, 305.0)), 0);
        assert_eq!(estimated_saving(0, scale_factor(600.0, 600.0)), 0);
        assert!(estimated_saving(10_000_000, scale_factor(600.0, 600.0)) > 5_000_000);
        assert!(estimated_saving(10_000_000, scale_factor(600.0, 600.0)) < 8_000_000);
    }

    #[test]
    fn a_candidate_needs_both_bytes_and_a_share() {
        assert_eq!(reason(10_000_000, 3, 0, MIN_SAVING_BYTES - 1), "no-gain");
        assert_eq!(reason(10_000_000, 3, 0, MIN_SAVING_BYTES), "candidate");
        assert_eq!(reason(100_000_000, 3, 0, MIN_SAVING_BYTES), "no-gain");
        assert_eq!(reason(100_000_000, 3, 0, 10_000_000), "candidate");
        assert_eq!(reason(100_000_000, 3, 0, 15_000_000), "candidate");
        assert_eq!(reason(1_000, 0, 1, 0), "text-only");
        assert_eq!(reason(1_000, 0, 0, 0), "empty");
    }

    #[test]
    fn text_is_detected_only_as_an_operator() {
        assert!(has_text_operator(b"BT /F1 12 Tf 72 700 Td (Hello) Tj ET"));
        assert!(has_text_operator(b"q 1 0 0 1 0 0 cm [(a) -10 (b)] TJ Q"));
        assert!(has_text_operator(b"(text) '"));
        assert!(!has_text_operator(b"q 612 0 0 792 0 0 cm /Im0 Do Q"));
        // Text-looking bytes inside strings, comments and hex strings are not operators.
        assert!(!has_text_operator(b"(Tj) T* (TJ) T* % Tj\n"));
        assert!(!has_text_operator(b"<54 6a> T*"));
        // A bare `)` (inline-image bytes, malformed content) must not stall the tokenizer.
        assert!(!has_text_operator(b") Q"));
        assert!(!has_text_operator(b"ID \x00))\x00 EI"));
    }

    /// One Letter page carrying `image` at its full size: 1224 px wide at 8.5 in is 144 dpi.
    fn document_with(width: i64, height: i64, payload: Vec<u8>) -> Document {
        let mut document = Document::with_version("1.4");
        let pages_id = document.new_object_id();
        let mut image = Dictionary::new();
        image.set("Type", Object::Name(b"XObject".to_vec()));
        image.set("Subtype", Object::Name(b"Image".to_vec()));
        image.set("Width", width);
        image.set("Height", height);
        image.set("ColorSpace", Object::Name(b"DeviceRGB".to_vec()));
        image.set("BitsPerComponent", 8i64);
        image.set("Filter", Object::Name(b"DCTDecode".to_vec()));
        let mut stream = Stream::new(image, payload);
        stream.allows_compression = false;
        let image_id = document.add_object(stream);
        let content = b"q 612 0 0 792 0 0 cm /Im0 Do Q".to_vec();
        let mut content_stream = Stream::new(Dictionary::new(), content);
        content_stream.allows_compression = false;
        let content_id = document.add_object(content_stream);
        let mut xobjects = Dictionary::new();
        xobjects.set("Im0", Object::Reference(image_id));
        let mut resources = Dictionary::new();
        resources.set("XObject", Object::Dictionary(xobjects));
        let mut page = Dictionary::new();
        page.set("Type", Object::Name(b"Page".to_vec()));
        page.set("Parent", Object::Reference(pages_id));
        page.set(
            "MediaBox",
            Object::Array(vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Integer(612),
                Object::Integer(792),
            ]),
        );
        page.set("Resources", Object::Dictionary(resources));
        page.set("Contents", Object::Reference(content_id));
        let page_id = document.add_object(page);
        let mut pages = Dictionary::new();
        pages.set("Type", Object::Name(b"Pages".to_vec()));
        pages.set("Count", 1i64);
        pages.set("Kids", Object::Array(vec![Object::Reference(page_id)]));
        document.set_object(pages_id, Object::Dictionary(pages));
        let mut catalog = Dictionary::new();
        catalog.set("Type", Object::Name(b"Catalog".to_vec()));
        catalog.set("Pages", Object::Reference(pages_id));
        let catalog_id = document.add_object(catalog);
        document.trailer.set("Root", Object::Reference(catalog_id));
        document
    }

    #[test]
    fn a_full_page_scan_at_352_dpi_is_measured_as_high_resolution() {
        // 2993 px over 8.5 in is ~352 dpi.
        let facts = analyse_document(&document_with(2993, 3878, vec![0u8; 20_000_000]));
        assert_eq!(facts.pages, 1);
        assert_eq!(facts.images, 1);
        assert_eq!(facts.text_pages, 0);
        assert_eq!(facts.mono_bytes, 0);
        assert!(facts.hi_res_bytes > 0);
        assert!(facts.estimate > 0);
        assert_eq!(
            reason(4_000_000, facts.images, 0, facts.estimate),
            "candidate"
        );
    }

    #[test]
    fn a_144_dpi_page_is_not_touched() {
        let facts = analyse_document(&document_with(1224, 1584, vec![0u8; 1_000_000]));
        assert_eq!(facts.images, 1);
        assert_eq!(facts.hi_res_bytes, 0);
        assert_eq!(facts.estimate, 0);
        assert_eq!(reason(1_000_000, facts.images, 0, 0), "no-gain");
    }

    #[test]
    fn a_run_writes_the_report_and_skips_an_unchanged_book_on_the_next_pass() {
        let directory = tempfile::tempdir().unwrap();
        let library = directory.path().join("library");
        let folder = library.join("Author/Book (7)");
        std::fs::create_dir_all(&folder).unwrap();
        document_with(2993, 3878, vec![7u8; 20_000_000])
            .save(folder.join("Book - Author.pdf"))
            .unwrap();
        let metadata_db = directory.path().join("metadata.db");
        let connection = rusqlite::Connection::open(&metadata_db).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE books (id INTEGER PRIMARY KEY, path TEXT, title TEXT);
                 CREATE TABLE data (book INTEGER, format TEXT, name TEXT, uncompressed_size INTEGER);
                 INSERT INTO books VALUES (7, 'Author/Book (7)', 'Book');
                 INSERT INTO data VALUES (7, 'PDF', 'Book - Author', 20000000);
                 INSERT INTO books VALUES (8, 'Author/Gone (8)', 'Gone');
                 INSERT INTO data VALUES (8, 'PDF', 'Gone - Author', 1000);",
            )
            .unwrap();
        drop(connection);
        let report_path = directory.path().join("analysis/pdf_audit.json");
        let mut progress = |_: f64, _: &str| {};
        let report = audit_library(
            &metadata_db,
            &library,
            &report_path,
            0,
            &mut progress,
            &|| false,
        )
        .unwrap();
        assert_eq!(report.summary.pdfs, 2);
        assert_eq!(report.summary.candidates, 1);
        assert_eq!(report.summary.missing, 1);
        assert_eq!(report.books["7"].reason, "candidate");
        assert!(report.books["7"].estimate > 0);
        assert_eq!(report.books["8"].reason, "missing");
        let loaded = load_report(&report_path).expect("the report is on disk");
        assert_eq!(loaded.books["7"].reason, "candidate");
        // A second pass keeps the candidate and its estimate without parsing the file again.
        let report = audit_library(
            &metadata_db,
            &library,
            &report_path,
            0,
            &mut progress,
            &|| false,
        )
        .unwrap();
        assert_eq!(report.summary.candidates, 1);
        assert_eq!(report.books["7"].estimate, loaded.books["7"].estimate);
    }

    #[test]
    fn a_limit_audits_only_the_largest_books() {
        let directory = tempfile::tempdir().unwrap();
        let library = directory.path().join("library");
        std::fs::create_dir_all(&library).unwrap();
        let metadata_db = directory.path().join("metadata.db");
        let connection = rusqlite::Connection::open(&metadata_db).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE books (id INTEGER PRIMARY KEY, path TEXT, title TEXT);
                 CREATE TABLE data (book INTEGER, format TEXT, name TEXT, uncompressed_size INTEGER);
                 INSERT INTO books VALUES (1, 'A/One (1)', 'One');
                 INSERT INTO books VALUES (2, 'A/Two (2)', 'Two');
                 INSERT INTO books VALUES (3, 'A/Three (3)', 'Three');
                 INSERT INTO data VALUES (1, 'PDF', 'One', 1000000);
                 INSERT INTO data VALUES (2, 'PDF', 'Two', 3000000);
                 INSERT INTO data VALUES (3, 'PDF', 'Three', 2000000);",
            )
            .unwrap();
        drop(connection);
        let report_path = directory.path().join("analysis/pdf_audit.json");
        let mut progress = |_: f64, _: &str| {};
        let report = audit_library(
            &metadata_db,
            &library,
            &report_path,
            2,
            &mut progress,
            &|| false,
        )
        .unwrap();
        assert_eq!(report.summary.pdfs, 2);
        assert_eq!(report.library_total, 3);
        assert_eq!(report.limit, 2);
        assert!(report.books.contains_key("2"));
        assert!(report.books.contains_key("3"));
        assert!(!report.books.contains_key("1"));
        // A later whole-library run drops the narrower scope and covers every PDF.
        let report = audit_library(
            &metadata_db,
            &library,
            &report_path,
            0,
            &mut progress,
            &|| false,
        )
        .unwrap();
        assert_eq!(report.summary.pdfs, 3);
        assert_eq!(report.limit, 0);
    }

    /// Real files, not generated ones: run with a colon-separated list.
    /// `PDF_AUDIT_FILES="a.pdf:b.pdf" cargo test --release --lib pdf_audit::tests::live_sample -- --ignored --nocapture`
    #[test]
    #[ignore = "reads real library files from PDF_AUDIT_FILES"]
    fn live_sample_reports_facts_for_real_pdfs() {
        let list = std::env::var("PDF_AUDIT_FILES").expect("PDF_AUDIT_FILES is set");
        for path in list.split(':').filter(|path| !path.is_empty()) {
            let path = Path::new(path);
            let size = i64::try_from(std::fs::metadata(path).unwrap().len()).unwrap();
            let started = Instant::now();
            let facts = analyse_pdf(path, size).expect("the sample is readable");
            println!(
                "{}: pages={} images={} image_bytes={} mono_bytes={} hi_res_bytes={} text_pages={} estimate={} elapsed_ms={}",
                path.display(),
                facts.pages,
                facts.images,
                facts.image_bytes,
                facts.mono_bytes,
                facts.hi_res_bytes,
                facts.text_pages,
                facts.estimate,
                started.elapsed().as_millis()
            );
            assert!(facts.pages >= 1);
            assert!(facts.mono_bytes <= facts.image_bytes);
            assert!(facts.hi_res_bytes <= facts.image_bytes);
        }
    }

    #[test]
    fn a_monochrome_page_is_reported_but_never_counted() {
        let mut document = document_with(5099, 6600, vec![0u8; 20_000]);
        // Mark the only image as 1-bit CCITT, the shape of the 600 dpi scans.
        for object in document.objects.values_mut() {
            if let Object::Stream(stream) = object
                && stream.dict.get(b"Subtype").and_then(Object::as_name).ok() == Some(b"Image")
            {
                stream.dict.set("BitsPerComponent", 1i64);
                stream
                    .dict
                    .set("Filter", Object::Name(b"CCITTFaxDecode".to_vec()));
                break;
            }
        }
        let facts = analyse_document(&document);
        assert_eq!(facts.images, 1);
        assert_eq!(facts.mono_bytes, 20_000);
        assert_eq!(facts.hi_res_bytes, 0);
        assert_eq!(facts.estimate, 0);
    }
}
