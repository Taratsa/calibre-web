//! Images of clippings, and the clipping an agent proposes.
//!
//! Every stored image is WebP, re-encoded from the upload (which also drops EXIF and other metadata) and named by the
//! SHA-256 of the stored bytes: `<clippings dir>/media/<hash>.webp`. Markdown refers to it as
//! `/kliping/media/<hash>.webp`. Uploads by an agent wait in `media/.pending/`, which the public route never serves,
//! until an administrator approves a proposal that refers to them.

use crate::clippings::{self, Store};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use image::ImageDecoder;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Largest accepted upload.
pub const MAX_UPLOAD_BYTES: usize = 10 * 1024 * 1024;
/// A scanned newspaper column stays legible at this size; larger images are scaled down.
const MAX_EDGE: u32 = 3000;
const QUALITY: f32 = 80.0;
const MAX_PENDING_BYTES: u64 = 200 * 1024 * 1024;
/// An upload no proposal refers to is removed after this long.
const UNUSED_AGE: Duration = Duration::from_secs(24 * 3600);
const PUBLIC_PREFIX: &str = "/kliping/media/";

/// Where the clippings live: `$CLIPPINGS_DIR`, else `<app.db dir>/clippings`.
pub fn root(app_db: &Path) -> PathBuf {
    std::env::var("CLIPPINGS_DIR")
        .ok()
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            app_db
                .parent()
                .map_or_else(|| PathBuf::from("clippings"), |dir| dir.join("clippings"))
        })
}

fn published_dir(app_db: &Path) -> PathBuf {
    root(app_db).join("media")
}

fn pending_dir(app_db: &Path) -> PathBuf {
    published_dir(app_db).join(".pending")
}

/// `<64 hex>.webp`, the only file names the store reads.
pub fn valid_name(name: &str) -> bool {
    name.strip_suffix(".webp").is_some_and(|hash| {
        hash.len() == 64 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

pub fn url(name: &str) -> String {
    format!("{PUBLIC_PREFIX}{name}")
}

/// Why an upload was not stored.
#[derive(Debug)]
pub enum Refusal {
    Invalid(&'static str),
    Full,
    Io(std::io::Error),
}

impl From<std::io::Error> for Refusal {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

fn to_webp(bytes: &[u8]) -> Result<Vec<u8>, Refusal> {
    const UNREADABLE: Refusal = Refusal::Invalid("not a readable JPEG, PNG, WebP or BMP image");
    // A 40-megapixel decode and resize takes hundreds of MB: one at a time.
    static CONVERTING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _turn = CONVERTING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if bytes.len() > MAX_UPLOAD_BYTES {
        return Err(Refusal::Invalid("image is larger than 10 MiB"));
    }
    if crate::rasters::oversized(bytes) {
        return Err(Refusal::Invalid("image has more than 40 megapixels"));
    }
    // A phone photo is stored sideways with an EXIF note; the note is lost on re-encoding, so apply it first.
    let orientation = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()?
        .into_decoder()
        .and_then(|mut decoder| decoder.orientation())
        .map_err(|_| UNREADABLE)?;
    let mut picture =
        image::DynamicImage::ImageRgb8(crate::rasters::from_bytes(bytes).map_err(|_| UNREADABLE)?);
    picture.apply_orientation(orientation);
    if picture.width() > MAX_EDGE || picture.height() > MAX_EDGE {
        picture = picture.resize(MAX_EDGE, MAX_EDGE, image::imageops::FilterType::Lanczos3);
    }
    let rgb = picture.into_rgb8();
    crate::rasters::webp(&rgb, rgb.width(), rgb.height(), QUALITY)
        .map(|memory| memory.to_vec())
        .map_err(|_| UNREADABLE)
}

fn write(dir: &Path, name: &str, data: &[u8]) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    std::io::Write::write_all(&mut file, data)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o644))?;
    }
    file.persist(dir.join(name)).map_err(|error| error.error)?;
    Ok(())
}

/// Convert an upload to WebP and store it; `pending` keeps it private until approval. Returns the file name.
pub fn store(app_db: &Path, bytes: &[u8], pending: bool) -> Result<String, Refusal> {
    let data = to_webp(bytes)?;
    let name = format!("{}.webp", hex::encode(Sha256::digest(&data)));
    if published_dir(app_db).join(&name).is_file() {
        return Ok(name);
    }
    let dir = if pending {
        prune(app_db);
        let used: u64 = std::fs::read_dir(pending_dir(app_db))
            .map(|entries| {
                entries
                    .flatten()
                    .filter_map(|entry| entry.metadata().ok())
                    .map(|meta| meta.len())
                    .sum()
            })
            .unwrap_or(0);
        if used + data.len() as u64 > MAX_PENDING_BYTES {
            return Err(Refusal::Full);
        }
        pending_dir(app_db)
    } else {
        published_dir(app_db)
    };
    write(&dir, &name, &data)?;
    Ok(name)
}

/// Remove old uploads that no undecided proposal refers to. Best effort.
fn prune(app_db: &Path) {
    let Ok(entries) = std::fs::read_dir(pending_dir(app_db)) else {
        return;
    };
    let Ok(wanted) = referenced_by_proposals(app_db) else {
        return;
    };
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .is_ok_and(|at| at.elapsed().is_ok_and(|age| age > UNUSED_AGE));
        if old
            && entry
                .file_name()
                .to_str()
                .is_some_and(|name| !wanted.contains(name))
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn referenced_by_proposals(app_db: &Path) -> rusqlite::Result<std::collections::HashSet<String>> {
    let conn = crate::authdb::open(app_db)?;
    let mut statement = conn.prepare(
        "SELECT json_extract(changes, '$.clipping.body') FROM agent_change
         WHERE status IN ('pending', 'applying') AND json_type(changes, '$.clipping') IS NOT NULL",
    )?;
    let mut names = std::collections::HashSet::new();
    for body in statement.query_map([], |row| row.get::<_, String>(0))? {
        names.extend(
            images(&body?)
                .into_iter()
                .filter_map(|dest| dest.strip_prefix(PUBLIC_PREFIX).map(str::to_owned)),
        );
    }
    Ok(names)
}

/// The destination of every Markdown image in `body`.
fn images(body: &str) -> Vec<String> {
    use pulldown_cmark::{Event, Parser, Tag};
    Parser::new(body)
        .filter_map(|event| match event {
            Event::Start(Tag::Image { dest_url, .. }) => Some(dest_url.into_string()),
            _ => None,
        })
        .collect()
}

/// The stored images a body shows, by file name.
pub fn local_images(body: &str) -> Vec<String> {
    images(body)
        .into_iter()
        .filter_map(|dest| dest.strip_prefix(PUBLIC_PREFIX).map(str::to_owned))
        .filter(|name| valid_name(name))
        .collect()
}

/// A published image, else (for the review page) one still waiting for approval.
pub fn find(app_db: &Path, name: &str, include_pending: bool) -> Option<PathBuf> {
    if !valid_name(name) {
        return None;
    }
    let published = published_dir(app_db).join(name);
    if published.is_file() {
        return Some(published);
    }
    let pending = pending_dir(app_db).join(name);
    (include_pending && pending.is_file()).then_some(pending)
}

/// The bytes of one image. The name is a hash of the content, so a published one never changes.
pub async fn response(path: Option<PathBuf>, cache_control: &'static str) -> Response {
    let data = match path {
        Some(path) => tokio::fs::read(path).await.ok(),
        None => None,
    };
    let Some(data) = data else {
        return (StatusCode::NOT_FOUND, [(header::CACHE_CONTROL, "no-store")]).into_response();
    };
    (
        [
            (header::CONTENT_TYPE, "image/webp"),
            (header::CACHE_CONTROL, cache_control),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        data,
    )
        .into_response()
}

const FIELDS: [&str; 11] = [
    "title",
    "publication",
    "date",
    "issue",
    "page",
    "authors",
    "tags",
    "language",
    "source_url",
    "status",
    "body",
];

/// Validate a proposed clipping and return the `changes` object to store: `{"clipping": {...}}`. Every image must be
/// one the agent uploaded, so an approved clipping never loads pictures from elsewhere.
pub fn canonicalize(app_db: &Path, proposed: &Value) -> Result<Value, String> {
    let Some(object) = proposed.as_object() else {
        return Err("clipping must be a JSON object".to_owned());
    };
    if let Some(unknown) = object.keys().find(|key| !FIELDS.contains(&key.as_str())) {
        return Err(format!(
            "unknown clipping field '{unknown}' (allowed: {})",
            FIELDS.join(", ")
        ));
    }
    let body = match object.get("body") {
        Some(Value::String(text)) => text.replace("\r\n", "\n").trim().to_owned(),
        _ => return Err("'body' (Markdown text) is required".to_owned()),
    };
    if body.is_empty() {
        return Err("'body' must not be empty".to_owned());
    }
    for dest in images(&body) {
        let uploaded = dest
            .strip_prefix(PUBLIC_PREFIX)
            .is_some_and(|name| find(app_db, name, true).is_some());
        if !uploaded {
            return Err(format!(
                "image '{dest}' was not uploaded; POST it to /api/admin/v1/clippings/media first"
            ));
        }
    }
    let (meta, _) = clippings::normalize_meta(object).map_err(|error| error.to_string())?;
    if clippings::dump_document(&meta, &body, &[]).len() > clippings::MAX_DOCUMENT_BYTES {
        return Err("clipping is larger than 1 MiB".to_owned());
    }
    let mut out = Map::new();
    for key in FIELDS {
        let value = match key {
            "body" => Value::String(body.clone()),
            "authors" => Value::from(meta.authors.clone()),
            "tags" => Value::from(meta.tags.clone()),
            other => Value::String(meta.field(other)),
        };
        if value.as_str() != Some("") && value.as_array().is_none_or(|a| !a.is_empty()) {
            out.insert(key.to_owned(), value);
        }
    }
    Ok(serde_json::json!({ "clipping": out }))
}

/// Apply an approved proposal: publish its images, then create the clipping. Returns the clipping id.
pub fn create(app_db: &Path, proposed: &Value) -> Result<String, String> {
    let object = proposed
        .as_object()
        .ok_or("stored clipping is not an object")?;
    let body = object
        .get("body")
        .and_then(Value::as_str)
        .ok_or("stored clipping has no body")?;
    let (meta, _) = clippings::normalize_meta(object).map_err(|error| error.to_string())?;
    for name in local_images(body) {
        if find(app_db, &name, false).is_some() {
            continue;
        }
        let dir = published_dir(app_db);
        std::fs::create_dir_all(&dir)
            .and_then(|()| std::fs::rename(pending_dir(app_db).join(&name), dir.join(&name)))
            .map_err(|error| format!("image {name} could not be published: {error}"))?;
    }
    crate::clippings_admin::locked(root(app_db), |store: &mut Store| {
        store.create(&meta, body, &[])
    })
    .map(|clipping| clipping.id)
    .map_err(|error| error.to_string())
}
