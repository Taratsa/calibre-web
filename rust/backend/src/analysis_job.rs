//! Corpus text analysis for the Rust queue: `POST /analysis/run` and the rebuild job behind it.
//!
//! Port of `cps/text_analysis_store.py::build_corpus`, `cps/tasks/text_analysis.py` (`rebuild_corpus`,
//! `TaskTextAnalysis`) and the stopword/constant seam `cps/text_analysis.py`. The statistics themselves are the
//! `taratsa_text` crate (`taratsa_text::corpus::Builder`, the very code the Python extension ran); this module reads the
//! library and the OCR cache, feeds the builder in batches and writes the three stored files below
//! `<OCR_CACHE_DIR>/../analysis`:
//!
//! - `corpus.json` `{version, built_at, result}` (public overview, read by `analysis.rs`),
//! - `book_text.json` `{version, built_at, books: {id: profile}}` and
//! - `author_text.json` `{version, built_at, authors: {id: {books, cloud}}}` (both read by the frontend seed).
//!
//! Only cached text is used and nothing here runs OCR: a PDF without a cache file is left out. Python also extracted a
//! missing EPUB inline; that extractor is not part of this module, so an EPUB without a cache file is left out too (the
//! reader's first visit writes it).

use crate::AppState;
use crate::admin::{Admin, require_admin};
use crate::jobs::{Ctx, Job};
use crate::ocr_status::{CacheKey, cache_file_name, load_ready, mtime_ns};
use crate::twofa::{csrf_ok, now, parse_form};
use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::{Datelike, NaiveDate};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value as JsonValue, json};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use taratsa_text::ANALYSIS_VERSION;
use taratsa_text::constants::{TOKEN_CACHE_VERSION, TREND_YEAR_MAX, TREND_YEAR_MIN};
use taratsa_text::corpus::{Builder, TokenizedDocument};
use taratsa_text::data;
use taratsa_text::text::Tokenized;
use taratsa_text::token_cache;
use taratsa_text::tone::timestamp_now;
use taratsa_text::value::{Map, Value};

/// Documents are tokenized on several threads in batches; the cap keeps the HTML held in memory small (a few hundred MB
/// at most) and each batch big enough to keep every worker busy.
const BATCH_DOCUMENTS: usize = 64;
const BATCH_CHARACTERS: usize = 48_000_000;
/// Per-book tokenization cache beside the three corpus files: `<analysis>/token-cache/<source stem>.tok`.
const TOKEN_CACHE_DIRECTORY: &str = "token-cache";
/// Input manifest that lets an unchanged rebuild skip all tokenization and aggregation.
const INPUT_MANIFEST: &str = "corpus_inputs.json";
const OUTPUT_FILES: [(&str, &str); 3] = [
    ("corpus.json", "result"),
    ("book_text.json", "books"),
    ("author_text.json", "authors"),
];

const FORBIDDEN: (&str, &str) = (
    "Only administrators can use this maintenance action.",
    "Hanya administrator yang dapat menggunakan tindakan pemeliharaan ini.",
);

/// One book as the analysis sees it: the first of its EPUB/PDF rows (EPUB sorts before PDF).
#[derive(Debug, Clone)]
pub(crate) struct Entry {
    pub id: i64,
    pub path: String,
    pub format: String,
    pub name: String,
    pub authors: Vec<(i64, String)>,
    pub languages: Vec<String>,
    /// Reliable publication year, `None` when Calibre's placeholder or missing date makes it untrustworthy.
    pub year: Option<i32>,
}

/// `reliablePubdate()` from the frontend: Calibre writes the import date when a book has no real publication date.
fn reliable_year(pubdate: Option<&str>, timestamp: Option<&str>) -> Option<i32> {
    let day = pubdate?.get(..10)?;
    if day == "0101-01-01" {
        return None;
    }
    let published = NaiveDate::parse_from_str(day, "%Y-%m-%d").ok()?;
    let imported = timestamp
        .and_then(|value| value.get(..10))
        .and_then(|value| NaiveDate::parse_from_str(value, "%Y-%m-%d").ok());
    if let Some(imported) = imported
        && (imported - published).num_days() <= 31
    {
        return None;
    }
    Some(published.year())
}

/// Result presence is independent of version: old results belong after never-processed books.
pub(crate) fn result_ids(path: &Path, field: &str) -> std::collections::HashSet<i64> {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .map(|value| {
            value
                .get(field)
                .and_then(serde_json::Value::as_object)
                .map(|books| books.keys().filter_map(|key| key.parse().ok()).collect())
                .unwrap_or_default()
        })
        .unwrap_or_default()
}

/// Corpus tier per book: absent 0, another version 1, current `ANALYSIS_VERSION` 2. Every tier is still aggregated.
fn corpus_priorities(path: &Path) -> HashMap<i64, u8> {
    let Some(value) = fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
    else {
        return HashMap::new();
    };
    let Some(books) = value.get("books").and_then(serde_json::Value::as_object) else {
        return HashMap::new();
    };
    let priority = if value.get("version").and_then(serde_json::Value::as_u64)
        == Some(u64::from(ANALYSIS_VERSION))
    {
        2
    } else {
        1
    };
    books
        .keys()
        .filter_map(|key| key.parse().ok().map(|id| (id, priority)))
        .collect()
}

/// Evaluate disk-backed priorities once per entry, never inside the comparison loop.
pub(crate) fn prioritize<T>(items: &mut [T], mut key: impl FnMut(&T) -> (u8, i64)) {
    items.sort_by_cached_key(|item| {
        let (priority, id) = key(item);
        (priority, std::cmp::Reverse(id))
    });
}

fn sql_error(error: rusqlite::Error) -> String {
    error.to_string()
}

/// The books with a PDF or EPUB, one entry per book, newest first (`rebuild_corpus` / `score_library`).
///
/// `book_ids` restricts the pass (the per-book tone button); `with_authors` adds the author list the corpus needs. The
/// author and language links are read without an `ORDER BY`, exactly as the Python queries were, so a book's author
/// order (and with it the key order of `author_text.json`) is the order SQLite returns them in.
pub(crate) fn load_entries(
    metadata_db: &Path,
    book_ids: Option<&[i64]>,
    with_authors: bool,
) -> Result<Vec<Entry>, String> {
    let connection = Connection::open_with_flags(
        metadata_db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(sql_error)?;
    connection
        .busy_timeout(std::time::Duration::from_secs(30))
        .map_err(sql_error)?;
    let mut rows = connection
        .prepare(
            "SELECT books.id, books.path, data.format, data.name, books.pubdate, books.timestamp \
             FROM books JOIN data ON data.book = books.id WHERE data.format IN ('PDF', 'EPUB') \
             ORDER BY books.id DESC, data.format",
        )
        .map_err(sql_error)?;
    let rows = rows
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
            ))
        })
        .map_err(sql_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(sql_error)?;

    let mut authors: HashMap<i64, Vec<(i64, String)>> = HashMap::new();
    if with_authors {
        let mut statement = connection
            .prepare(
                "SELECT books_authors_link.book, authors.id, authors.name FROM books_authors_link \
                 JOIN authors ON authors.id = books_authors_link.author",
            )
            .map_err(sql_error)?;
        let links = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(sql_error)?;
        for link in links {
            let (book, author, name) = link.map_err(sql_error)?;
            authors.entry(book).or_default().push((author, name));
        }
    }
    let mut languages: HashMap<i64, Vec<String>> = HashMap::new();
    let mut statement = connection
        .prepare(
            "SELECT books_languages_link.book, languages.lang_code FROM books_languages_link \
             JOIN languages ON languages.id = books_languages_link.lang_code",
        )
        .map_err(sql_error)?;
    let links = statement
        .query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(sql_error)?;
    for link in links {
        let (book, code) = link.map_err(sql_error)?;
        languages.entry(book).or_default().push(code);
    }

    let mut entries: Vec<Entry> = Vec::new();
    let mut last = None;
    for (id, path, format, name, pubdate, timestamp) in rows {
        if last == Some(id) || book_ids.is_some_and(|wanted| !wanted.contains(&id)) {
            continue;
        }
        last = Some(id);
        entries.push(Entry {
            id,
            path,
            format: format.to_uppercase(),
            name,
            authors: authors.remove(&id).unwrap_or_default(),
            languages: languages.remove(&id).unwrap_or_default(),
            year: reliable_year(pubdate.as_deref(), timestamp.as_deref()),
        });
    }
    Ok(entries)
}

fn source_key<'a>(book_path: &Path, entry: &'a Entry) -> Option<CacheKey<'a>> {
    let file =
        book_path
            .join(&entry.path)
            .join(format!("{}.{}", entry.name, entry.format.to_lowercase()));
    let meta = fs::metadata(&file).ok().filter(fs::Metadata::is_file)?;
    Some(CacheKey {
        book_id: entry.id,
        format: &entry.format,
        name: &entry.name,
        size: meta.len(),
        mtime_ns: mtime_ns(&meta)?,
    })
}

/// The cached reader HTML of a book (`extract_book_ocr(..., allow_extract=False)`), or `None` when the file or its
/// cache entry is missing.
pub(crate) fn cached_markup(
    book_path: &Path,
    cache_directory: &Path,
    entry: &Entry,
) -> Option<String> {
    let key = source_key(book_path, entry)?;
    load_ready(cache_directory, &key).map(|ready| ready.markdown_html)
}

/// The current OCR cache file name for an entry whose source file exists, or `None` when its source is absent.
fn source_cache_name(book_path: &Path, cache_directory: &Path, entry: &Entry) -> Option<String> {
    let key = source_key(book_path, entry)?;
    let name = cache_file_name(&key);
    crate::ocr_cache::exists(cache_directory, &name).then_some(name)
}

fn token_cache_file_name(source_name: &str) -> String {
    let stem = source_name.strip_suffix(".json").unwrap_or(source_name);
    format!("{stem}.tok")
}

fn token_cache_path(analysis_directory: &Path, source_name: &str) -> PathBuf {
    analysis_directory
        .join(TOKEN_CACHE_DIRECTORY)
        .join(token_cache_file_name(source_name))
}

fn load_tokenized_cache(path: &Path) -> Option<Tokenized> {
    let bytes = fs::read(path).ok()?;
    match token_cache::decode(&bytes) {
        Ok(document) => Some(document),
        Err(error) => {
            tracing::debug!(path = %path.display(), "Ignoring token cache: {error}");
            None
        }
    }
}

/// Write one book's token cache through a temporary file and rename, so an interrupted rebuild leaves the previous
/// file (or none) intact.
fn write_tokenized_cache(
    analysis_directory: &Path,
    source_name: &str,
    document: &Tokenized,
) -> Result<(), String> {
    let directory = analysis_directory.join(TOKEN_CACHE_DIRECTORY);
    fs::create_dir_all(&directory).map_err(|error| format!("{}: {error}", directory.display()))?;
    let name = token_cache_file_name(source_name);
    let path = directory.join(&name);
    let temporary = directory.join(format!(".{name}.{}.tmp", std::process::id()));
    fs::write(&temporary, token_cache::encode(document))
        .map_err(|error| format!("{}: {error}", temporary.display()))?;
    if let Err(error) = fs::rename(&temporary, &path) {
        let _ = fs::remove_file(&temporary);
        return Err(format!("{}: {error}", path.display()));
    }
    Ok(())
}

fn manifest_entries(entries: &[Entry], book_path: &Path, cache_directory: &Path) -> Vec<JsonValue> {
    entries
        .iter()
        .map(|entry| {
            let authors: Vec<JsonValue> = entry
                .authors
                .iter()
                .map(|(id, name)| json!([id, name]))
                .collect();
            json!({
                "id": entry.id,
                "format": &entry.format,
                "path": &entry.path,
                "name": &entry.name,
                "authors": authors,
                "languages": &entry.languages,
                "year": entry.year,
                "ocr_source": source_cache_name(book_path, cache_directory, entry),
            })
        })
        .collect()
}

fn current_manifest(entries: &[Entry], book_path: &Path, cache_directory: &Path) -> JsonValue {
    json!({
        "analysis_version": ANALYSIS_VERSION,
        "token_cache_version": TOKEN_CACHE_VERSION,
        "entries": manifest_entries(entries, book_path, cache_directory),
    })
}

/// All three stored snapshots must parse and carry the current `ANALYSIS_VERSION`; otherwise a rebuild is required.
fn outputs_current(directory: &Path) -> bool {
    OUTPUT_FILES.iter().all(|(name, field)| {
        let Ok(bytes) = fs::read(directory.join(name)) else {
            return false;
        };
        let Ok(value) = serde_json::from_slice::<JsonValue>(&bytes) else {
            return false;
        };
        value.get("version").and_then(JsonValue::as_u64) == Some(u64::from(ANALYSIS_VERSION))
            && value.get(field).is_some()
    })
}

/// The stored document count when the manifest matches the current inputs and every output is readable at the current
/// version; `None` means a full rebuild is needed.
fn unchanged_document_count(directory: &Path, current: &JsonValue) -> Option<usize> {
    let saved_bytes = fs::read(directory.join(INPUT_MANIFEST)).ok()?;
    let saved: JsonValue = serde_json::from_slice(&saved_bytes).ok()?;
    for key in ["analysis_version", "token_cache_version"] {
        if saved.get(key).and_then(JsonValue::as_u64)
            != current.get(key).and_then(JsonValue::as_u64)
        {
            return None;
        }
    }
    if saved.get("entries") != current.get("entries") || !outputs_current(directory) {
        return None;
    }
    saved
        .get("documents")
        .and_then(JsonValue::as_u64)
        .and_then(|count| usize::try_from(count).ok())
}

fn manifest_keep_set(inputs: &JsonValue) -> HashSet<String> {
    inputs
        .get("entries")
        .and_then(JsonValue::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.get("ocr_source").and_then(JsonValue::as_str))
        .map(token_cache_file_name)
        .collect()
}

/// Best effort: remove token cache files that no current OCR source references.
fn prune_token_caches(analysis_directory: &Path, keep: &HashSet<String>) {
    let directory = analysis_directory.join(TOKEN_CACHE_DIRECTORY);
    let Ok(entries) = fs::read_dir(&directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_file = entry.file_type().is_ok_and(|kind| kind.is_file());
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if is_file
            && !keep.contains(name)
            && let Err(error) = fs::remove_file(&path)
        {
            tracing::warn!(
                "Could not prune stale token cache {}: {error}",
                path.display()
            );
        }
    }
}

/// `<OCR_CACHE_DIR>/../analysis`, created when missing.
pub(crate) fn analysis_directory(cache_directory: &Path) -> Result<PathBuf, String> {
    let directory = cache_directory
        .parent()
        .ok_or_else(|| "the OCR cache directory has no parent".to_owned())?
        .join("analysis");
    fs::create_dir_all(&directory).map_err(|error| format!("{}: {error}", directory.display()))?;
    Ok(directory)
}

/// Write `<name>` through a temporary file in the same directory, so a reader never sees half a file.
pub(crate) fn write_atomically(directory: &Path, name: &str, content: &str) -> Result<(), String> {
    let path = directory.join(name);
    let temporary = directory.join(format!(".{name}.{}.tmp", std::process::id()));
    fs::write(&temporary, content).map_err(|error| format!("{}: {error}", temporary.display()))?;
    fs::rename(&temporary, &path).map_err(|error| format!("{}: {error}", path.display()))
}

fn stored(version_key: &str, built_at: &str, key: &str, value: Value) -> String {
    let mut payload = Map::new();
    payload.set(version_key, ANALYSIS_VERSION);
    payload.set("built_at", built_at);
    payload.set(key, value);
    Value::Map(payload).dumps()
}

struct PendingBook<'a> {
    entry: &'a Entry,
    source_name: String,
    tokenized: Option<Tokenized>,
    markup: Option<String>,
}

/// Tokenize cache misses on the builder pool, write their token caches before aggregation, then return the whole
/// batch in input order. Writing caches is best effort; a failed write is logged once and never fails the rebuild.
fn prepare_pending<'a>(
    builder: &Builder,
    pending: &mut Vec<PendingBook<'a>>,
    analysis_directory: &Path,
    cache_write_failed: &mut bool,
) -> Vec<TokenizedDocument> {
    if pending.is_empty() {
        return Vec::new();
    }
    let missing: Vec<usize> = pending
        .iter()
        .enumerate()
        .filter(|(_, item)| item.tokenized.is_none())
        .map(|(index, _)| index)
        .collect();
    if !missing.is_empty() {
        let markups: Vec<&str> = missing
            .iter()
            .map(|&index| {
                pending[index]
                    .markup
                    .as_deref()
                    .expect("cache miss carries markup")
            })
            .collect();
        let tokenized = builder.tokenize_batch(&markups);
        for (&index, document) in missing.iter().zip(tokenized) {
            let item = &mut pending[index];
            if let Err(error) =
                write_tokenized_cache(analysis_directory, &item.source_name, &document)
                && !*cache_write_failed
            {
                tracing::warn!("Could not write token cache: {error}");
                *cache_write_failed = true;
            }
            item.tokenized = Some(document);
            item.markup = None;
        }
    }
    pending
        .drain(..)
        .map(|item| TokenizedDocument {
            tokenized: item
                .tokenized
                .expect("tokenized cache hit or fresh tokenization"),
            book_format: item.entry.format.clone(),
            book_id: Some(item.entry.id),
            authors: item.entry.authors.clone(),
            languages: item.entry.languages.clone(),
            year: item.entry.year,
        })
        .collect()
}

// A sparse OCR retry changes the contents without changing the source filename.
// Don't let a concurrent rebuild repopulate the old token cache during publication.
static CORPUS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(crate) fn replace_ocr(
    cache: &Path,
    name: &str,
    publish: impl FnOnce() -> std::io::Result<()>,
) -> Result<(), String> {
    let directory = analysis_directory(cache)?;
    let _guard = CORPUS_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for path in [
        directory.join(INPUT_MANIFEST),
        token_cache_path(&directory, name),
    ] {
        if let Err(e) = fs::remove_file(&path)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            return Err(format!("{}: {e}", path.display()));
        }
    }
    publish().map_err(|e| e.to_string())
}

/// Aggregate the cached text of `entries` into the stored statistics; returns the number of documents used.
#[tracing::instrument(
    level = "debug",
    skip(entries, book_path, cache_directory, ctx),
    fields(documents = entries.len())
)]
pub(crate) fn build_corpus(
    entries: &[Entry],
    book_path: &Path,
    cache_directory: &Path,
    ctx: Option<&Ctx>,
) -> Result<usize, String> {
    let _guard = CORPUS_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let directory = analysis_directory(cache_directory)?;
    let inputs = current_manifest(entries, book_path, cache_directory);
    if let Some(documents) = unchanged_document_count(&directory, &inputs) {
        tracing::info!(documents, "Corpus inputs unchanged; skipping rebuild");
        prune_token_caches(&directory, &manifest_keep_set(&inputs));
        return Ok(documents);
    }
    let mut builder = Builder::with_stopwords(data::stopwords());
    let mut cache_write_failed = false;
    // This is ordering, not incremental aggregation: every cached input still contributes.
    let previous = corpus_priorities(&directory.join("book_text.json"));
    let mut ordered: Vec<&Entry> = entries.iter().collect();
    prioritize(&mut ordered, |entry| {
        (previous.get(&entry.id).copied().unwrap_or(0), entry.id)
    });
    let total = entries.len().max(1) as f64;
    let mut pending: Vec<PendingBook<'_>> = Vec::new();
    let mut batch_characters = 0usize;
    for (index, entry) in ordered.iter().enumerate() {
        if let Some(ctx) = ctx {
            ctx.progress(0.5 * index as f64 / total);
        }
        let Some(key) = source_key(book_path, entry) else {
            continue;
        };
        let source_name = cache_file_name(&key);
        if !crate::ocr_cache::exists(cache_directory, &source_name) {
            continue;
        }
        let (tokenized, markup, characters) = if let Some(document) =
            load_tokenized_cache(&token_cache_path(&directory, &source_name))
        {
            let characters = usize::try_from(document.characters).unwrap_or(usize::MAX);
            (Some(document), None, characters)
        } else {
            let Some(markup) = load_ready(cache_directory, &key).map(|ready| ready.markdown_html)
            else {
                continue;
            };
            let characters = markup.chars().count();
            (None, Some(markup), characters)
        };
        batch_characters = batch_characters.saturating_add(characters);
        pending.push(PendingBook {
            entry,
            source_name,
            tokenized,
            markup,
        });
        if pending.len() >= BATCH_DOCUMENTS || batch_characters >= BATCH_CHARACTERS {
            let documents =
                prepare_pending(&builder, &mut pending, &directory, &mut cache_write_failed);
            builder.add_many_tokenized(&documents);
            batch_characters = 0;
        }
    }
    let documents = prepare_pending(&builder, &mut pending, &directory, &mut cache_write_failed);
    if !documents.is_empty() {
        builder.add_many_tokenized(&documents);
    }
    builder.prepare_trends();
    if let Some(ctx) = ctx {
        ctx.progress(0.5);
    }
    let dated: Vec<&Entry> = entries
        .iter()
        .filter(|entry| {
            entry
                .year
                .is_some_and(|year| (TREND_YEAR_MIN..=TREND_YEAR_MAX).contains(&year))
        })
        .collect();
    pending.clear();
    batch_characters = 0;
    let dated_total = dated.len().max(1) as f64;
    for (index, entry) in dated.iter().enumerate() {
        if let Some(ctx) = ctx {
            ctx.progress(0.5 + 0.5 * index as f64 / dated_total);
        }
        let Some(source_name) = source_cache_name(book_path, cache_directory, entry) else {
            continue;
        };
        let (tokenized, markup, characters) = if let Some(document) =
            load_tokenized_cache(&token_cache_path(&directory, &source_name))
        {
            let characters = usize::try_from(document.characters).unwrap_or(usize::MAX);
            (Some(document), None, characters)
        } else {
            let Some(key) = source_key(book_path, entry) else {
                continue;
            };
            let Some(markup) = load_ready(cache_directory, &key).map(|ready| ready.markdown_html)
            else {
                continue;
            };
            let characters = markup.chars().count();
            (None, Some(markup), characters)
        };
        batch_characters = batch_characters.saturating_add(characters);
        pending.push(PendingBook {
            entry,
            source_name,
            tokenized,
            markup,
        });
        if pending.len() >= BATCH_DOCUMENTS || batch_characters >= BATCH_CHARACTERS {
            let documents =
                prepare_pending(&builder, &mut pending, &directory, &mut cache_write_failed);
            builder.add_trends_tokenized(&documents);
            batch_characters = 0;
        }
    }
    let documents = prepare_pending(&builder, &mut pending, &directory, &mut cache_write_failed);
    if !documents.is_empty() {
        builder.add_trends_tokenized(&documents);
    }
    let built_at = timestamp_now();
    let similar = builder.similar_books();
    // `ocr` is not text analysis: the pure `Builder` knows nothing about it, so the backend adds it beside the text
    // statistics, from the same cache directory the text came from (see `ocr_stats`). `Null` leaves the key out.
    let result = builder.result().map(|mut map| {
        if let Value::Map(ocr) = crate::ocr_stats::summarize(cache_directory) {
            map.set("ocr", ocr);
        }
        // Entity extraction is its own job; its log lives beside the store and is summarized the same way.
        if let Value::Map(entities) = crate::entity_stats::summary(cache_directory) {
            map.set("entities", entities);
        }
        // The Galeri scan keeps the same kind of log: what each engine carried and what it cost.
        if let Value::Map(gallery) = crate::gallery_stats::summary(cache_directory) {
            map.set("gallery", gallery);
        }
        map
    });
    let documents = builder.document_count();
    let files = [
        (
            "corpus.json",
            stored(
                "version",
                &built_at,
                "result",
                result.map_or(Value::Null, Value::Map),
            ),
        ),
        (
            "book_text.json",
            stored(
                "version",
                &built_at,
                "books",
                Value::Map(builder.book_text(similar)),
            ),
        ),
        (
            "author_text.json",
            stored(
                "version",
                &built_at,
                "authors",
                Value::Map(builder.author_text()),
            ),
        ),
    ];
    for (name, content) in files {
        write_atomically(&directory, name, &content)?;
    }
    let mut manifest = inputs;
    if let Some(object) = manifest.as_object_mut() {
        object.insert("documents".to_owned(), json!(documents));
    }
    write_atomically(&directory, INPUT_MANIFEST, &manifest.to_string())?;
    prune_token_caches(&directory, &manifest_keep_set(&manifest));
    Ok(documents)
}

/// `TaskTextAnalysis`: rebuild the corpus statistics from every book whose text is in the cache.
pub struct TextAnalysis {
    pub metadata_db: PathBuf,
    pub book_path: PathBuf,
    pub cache_directory: PathBuf,
}

impl Job for TextAnalysis {
    fn name(&self) -> String {
        "Text analysis".to_owned()
    }

    fn parallel_safe(&self) -> bool {
        true
    }

    fn run(self: Box<Self>, ctx: &Ctx) -> Result<(), String> {
        ctx.message("Building corpus statistics");
        let entries = load_entries(&self.metadata_db, None, true)?;
        let documents = build_corpus(&entries, &self.book_path, &self.cache_directory, Some(ctx))?;
        ctx.progress(1.0);
        ctx.message(format!(
            "Text analysis complete: corpus of {documents} books"
        ));
        Ok(())
    }
}

pub(crate) fn json_response(status: StatusCode, value: serde_json::Value) -> Response {
    let mut response = (status, value.to_string()).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response
}

/// The administrator behind a maintenance POST, or the response to send instead: the login redirect or 403 of
/// `require_admin`, and 400 `{"success": false, "message": "CSRF token missing or invalid"}` as `maintenance_actions`.
pub(crate) async fn authorize(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    body: &Bytes,
    path: &str,
) -> Result<Admin, Box<Response>> {
    let admin = require_admin(state, headers, path, FORBIDDEN).await?;
    let mut form = parse_form(&String::from_utf8_lossy(body));
    if let Some(token) = headers
        .get("x-csrftoken")
        .and_then(|value| value.to_str().ok())
        .filter(|token| !token.is_empty())
    {
        form.push(("csrf_token".to_owned(), token.to_owned()));
    }
    if !csrf_ok(state, headers, &form, &admin.secret, now()).await {
        return Err(Box::new(json_response(
            StatusCode::BAD_REQUEST,
            json!({"success": false, "message": "CSRF token missing or invalid"}),
        )));
    }
    Ok(admin)
}

/// `POST /analysis/run` (`queue_text_analysis`): queue the corpus rebuild.
pub async fn run_handler(State(state): State<Arc<AppState>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let body = axum::body::to_bytes(body, 16 * 1024 * 1024)
        .await
        .unwrap_or_default();
    let admin = match authorize(&state, &parts.headers, &body, parts.uri.path()).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let settings = match state.settings().await {
        Ok(settings) => settings,
        Err(error) => {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"success": false, "message": error}),
            );
        }
    };
    if settings.use_google_drive {
        return json_response(
            StatusCode::OK,
            json!({"success": false, "message": "Text analysis does not support Google Drive libraries"}),
        );
    }
    let job = TextAnalysis {
        metadata_db: settings.metadata_db(),
        book_path: settings.book_path().to_owned(),
        cache_directory: state.ocr_cache_directory.clone(),
    };
    let task_id = state.queue().add(Some(&admin.name), job, false);
    json_response(
        StatusCode::OK,
        json!({"success": true, "message": "Text analysis queued", "task_id": task_id.to_string()}),
    )
}

/// The whole rebuild without a queue (the `text-analysis` shell subcommand): read the library, build, write the three
/// files. Returns the documents used.
pub fn rebuild(
    metadata_db: &Path,
    book_path: &Path,
    cache_directory: &Path,
) -> Result<usize, String> {
    let entries = load_entries(metadata_db, None, true)?;
    build_corpus(&entries, book_path, cache_directory, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use taratsa_text::value::Value;

    /// Byte-for-byte parity with the Python task on real data. Set `ANALYSIS_PARITY_LIBRARY` (the Calibre library),
    /// `ANALYSIS_PARITY_CACHE` (a COPY of a slice of the OCR cache, `<dir>/ocr-cache/results`) and
    /// `ANALYSIS_PARITY_REFERENCE` (a directory holding the Python output, built with `built_at` "T"); the three
    /// stored files must then equal the reference once `built_at` is normalised.
    #[test]
    fn real_slice_matches_python_output() {
        let (Some(library), Some(cache), Some(reference)) = (
            std::env::var_os("ANALYSIS_PARITY_LIBRARY"),
            std::env::var_os("ANALYSIS_PARITY_CACHE"),
            std::env::var_os("ANALYSIS_PARITY_REFERENCE"),
        ) else {
            return;
        };
        let library = PathBuf::from(library);
        let cache = PathBuf::from(cache);
        let documents = rebuild(&library.join("metadata.db"), &library, &cache).unwrap();
        assert!(documents > 0);
        let directory = cache.parent().unwrap().join("analysis");
        for name in ["corpus.json", "book_text.json", "author_text.json"] {
            let built = fs::read_to_string(directory.join(name)).unwrap();
            let built = regex_replace_built_at(&built);
            let expected = fs::read_to_string(PathBuf::from(&reference).join(name)).unwrap();
            assert!(built == expected, "{name} differs from the Python output");
        }
    }

    fn regex_replace_built_at(text: &str) -> String {
        let start = text.find("\"built_at\":\"").unwrap() + "\"built_at\":\"".len();
        let end = start + text[start..].find('"').unwrap();
        format!("{}T{}", &text[..start], &text[end..])
    }

    #[test]
    fn corpus_inputs_without_a_profile_go_first_without_being_dropped() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("book_text.json");
        fs::write(&path, r#"{"version":14,"books":{"60":{},"30":{}}}"#).unwrap();
        let previous = corpus_priorities(&path);
        let mut ids = [10, 20, 30, 40, 50, 60];
        prioritize(&mut ids, |id| (previous.get(id).copied().unwrap_or(0), *id));
        assert_eq!(ids, [50, 40, 20, 10, 60, 30]);
        assert_eq!(ids.len(), 6, "every input still contributes");
        fs::write(&path, r#"{"version":13,"books":{"60":{},"30":{}}}"#).unwrap();
        let previous = corpus_priorities(&path);
        assert_eq!(previous.get(&60), Some(&1));
        let mut ids = [10, 20, 30, 40, 50, 60];
        prioritize(&mut ids, |id| (previous.get(id).copied().unwrap_or(0), *id));
        assert_eq!(ids, [50, 40, 20, 10, 60, 30]);
    }

    #[test]
    fn reliable_years_reject_placeholders_import_dates_and_future_pubdates() {
        assert_eq!(reliable_year(None, Some("2026-01-01 00:00:00+00:00")), None);
        assert_eq!(
            reliable_year(Some("0101-01-01 00:00:00+00:00"), Some("2026-01-01")),
            None
        );
        assert_eq!(reliable_year(Some("tahun 1950"), None), None);
        assert_eq!(reliable_year(Some("1950-02-30"), None), None);
        assert_eq!(
            reliable_year(
                Some("1950-08-17 00:00:00+00:00"),
                Some("2026-12-18 00:00:00+00:00")
            ),
            Some(1950)
        );
        assert_eq!(reliable_year(Some("1950-08-17"), None), Some(1950));
        assert_eq!(
            reliable_year(Some("1950-08-17"), Some("not a date")),
            Some(1950)
        );
        // Exactly 31 days after publication is Calibre's import placeholder; 32 days is a real date.
        assert_eq!(reliable_year(Some("2025-01-01"), Some("2025-02-01")), None);
        assert_eq!(
            reliable_year(Some("2025-01-01"), Some("2025-02-02")),
            Some(2025)
        );
        // A future publication date is also a placeholder (timestamp - pubdate is negative).
        assert_eq!(reliable_year(Some("2027-01-01"), Some("2026-01-01")), None);
        assert_eq!(reliable_year(Some("1799-12-31"), None), Some(1799));
        assert_eq!(reliable_year(Some("2030-01-01"), None), Some(2030));
    }

    #[test]
    fn stored_file_layout_matches_python() {
        let mut result = Map::new();
        result.set("books", 2u64);
        let text = stored(
            "version",
            "2026-12-01T00:00:00+00:00",
            "result",
            Value::Map(result),
        );
        assert_eq!(
            text,
            format!(
                "{{\"version\":{ANALYSIS_VERSION},\"built_at\":\"2026-12-01T00:00:00+00:00\",\"result\":{{\"books\":2}}}}"
            )
        );
        assert_eq!(
            stored("version", "t", "result", Value::Null),
            format!("{{\"version\":{ANALYSIS_VERSION},\"built_at\":\"t\",\"result\":null}}")
        );
    }

    #[derive(Clone)]
    struct BookSpec {
        id: i64,
        path: String,
        format: String,
        name: String,
        markup: String,
        authors: Vec<(i64, String)>,
        languages: Vec<String>,
        year: Option<i32>,
    }

    impl BookSpec {
        fn entry(&self) -> Entry {
            Entry {
                id: self.id,
                path: self.path.clone(),
                format: self.format.clone(),
                name: self.name.clone(),
                authors: self.authors.clone(),
                languages: self.languages.clone(),
                year: self.year,
            }
        }
    }

    fn fixture_books() -> Vec<BookSpec> {
        let common = "pembangunan nasional masyarakat sejarah budaya pendidikan ekonomi sosial politik bahasa sastra seni hukum agama teknologi pertanian";
        let repeated = format!("{common} {common} {common}");
        let mut books = Vec::new();
        for offset in 0..20 {
            let id = 1 + offset;
            books.push(BookSpec {
                id,
                path: format!("penulis/buku-{id}"),
                format: if offset % 2 == 0 { "PDF" } else { "EPUB" }.to_owned(),
                name: format!("buku-{id}"),
                markup: format!(
                    "<p>{repeated} modern kata kata kata kata kata kata kata kata.</p>"
                ),
                authors: vec![(1, "Penulis Utama".to_owned())],
                languages: vec!["ind".to_owned()],
                year: Some(1950),
            });
        }
        for offset in 0..20 {
            let id = 21 + offset;
            books.push(BookSpec {
                id,
                path: format!("penulis/buku-{id}"),
                format: if offset % 2 == 0 { "EPUB" } else { "PDF" }.to_owned(),
                name: format!("buku-{id}"),
                markup: format!(
                    "<p>{repeated} lama sering sering kata kata kata kata kata kata kata kata.</p>"
                ),
                authors: vec![(1, "Penulis Utama".to_owned())],
                languages: vec!["ind".to_owned()],
                year: Some(1960),
            });
        }
        let old = "djalan tjerita oentoek ".repeat(105);
        books.push(BookSpec {
            id: 41,
            path: "penulis/buku-41".to_owned(),
            format: "EPUB".to_owned(),
            name: "buku-41".to_owned(),
            markup: format!("<p>{repeated} Café sosio-ekonomi {old}</p>"),
            authors: vec![(1, "Penulis Utama".to_owned())],
            languages: vec!["ind".to_owned()],
            year: Some(1970),
        });
        books.push(BookSpec {
            id: 42,
            path: "lain/buku-42".to_owned(),
            format: "PDF".to_owned(),
            name: "buku-42".to_owned(),
            markup: format!("<p>{repeated} terjemahan.</p>"),
            authors: vec![(2, "Penulis Lain".to_owned())],
            languages: vec!["eng".to_owned()],
            year: None,
        });
        books
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        metadata_db: PathBuf,
        book_path: PathBuf,
        cache_directory: PathBuf,
        analysis_directory: PathBuf,
    }

    impl Fixture {
        fn new(books: &[BookSpec]) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().to_path_buf();
            let book_path = root.join("library");
            let cache_directory = root.join("ocr-cache").join("results");
            let analysis_directory = root.join("ocr-cache").join("analysis");
            fs::create_dir_all(&book_path).unwrap();
            fs::create_dir_all(&cache_directory).unwrap();
            let metadata_db = book_path.join("metadata.db");
            let connection = Connection::open(&metadata_db).unwrap();
            connection
                .execute_batch(
                    "CREATE TABLE books (id INTEGER PRIMARY KEY, path TEXT, pubdate TEXT, timestamp TEXT);
                     CREATE TABLE data (id INTEGER PRIMARY KEY, book INTEGER, format TEXT, name TEXT);
                     CREATE TABLE authors (id INTEGER PRIMARY KEY, name TEXT);
                     CREATE TABLE books_authors_link (id INTEGER PRIMARY KEY, book INTEGER, author INTEGER);
                     CREATE TABLE languages (id INTEGER PRIMARY KEY, lang_code TEXT);
                     CREATE TABLE books_languages_link (id INTEGER PRIMARY KEY, book INTEGER, lang_code INTEGER);",
                )
                .unwrap();
            let mut language_ids: HashMap<String, i64> = HashMap::new();
            for book in books {
                let pubdate = book.year.map(|year| format!("{year}-06-15 00:00:00+00:00"));
                connection
                    .execute(
                        "INSERT INTO books (id, path, pubdate, timestamp) VALUES (?, ?, ?, ?)",
                        rusqlite::params![
                            book.id,
                            &book.path,
                            pubdate,
                            "2026-01-01 00:00:00+00:00"
                        ],
                    )
                    .unwrap();
                connection
                    .execute(
                        "INSERT INTO data (book, format, name) VALUES (?, ?, ?)",
                        rusqlite::params![book.id, &book.format, &book.name],
                    )
                    .unwrap();
                for (author_id, name) in &book.authors {
                    connection
                        .execute(
                            "INSERT OR IGNORE INTO authors (id, name) VALUES (?, ?)",
                            rusqlite::params![author_id, name],
                        )
                        .unwrap();
                    connection
                        .execute(
                            "INSERT INTO books_authors_link (book, author) VALUES (?, ?)",
                            rusqlite::params![book.id, author_id],
                        )
                        .unwrap();
                }
                for code in &book.languages {
                    let next = language_ids.len() as i64 + 1;
                    let lang_id = *language_ids.entry(code.clone()).or_insert_with(|| {
                        connection
                            .execute(
                                "INSERT INTO languages (id, lang_code) VALUES (?, ?)",
                                rusqlite::params![next, code],
                            )
                            .unwrap();
                        next
                    });
                    connection
                        .execute(
                            "INSERT INTO books_languages_link (book, lang_code) VALUES (?, ?)",
                            rusqlite::params![book.id, lang_id],
                        )
                        .unwrap();
                }
            }
            drop(connection);
            let fixture = Self {
                _dir: dir,
                metadata_db,
                book_path,
                cache_directory,
                analysis_directory,
            };
            for book in books {
                fixture.write_source(book, &book.markup);
            }
            fixture
        }

        fn book_file(&self, book: &BookSpec) -> PathBuf {
            self.book_path.join(&book.path).join(format!(
                "{}.{}",
                book.name,
                book.format.to_lowercase()
            ))
        }

        fn write_source(&self, book: &BookSpec, markup: &str) -> String {
            let file = self.book_file(book);
            if let Some(parent) = file.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            if !file.exists() {
                fs::write(&file, format!("source-{}-{}", book.id, book.name)).unwrap();
            }
            let entry = book.entry();
            let key = source_key(&self.book_path, &entry).unwrap();
            let document = crate::ocr_extract::Document {
                markdown_html: markup.to_owned(),
                page_count: 1,
                pages_routed_to_ocr: 0,
                processing_time_ms: 1,
            };
            let name = cache_file_name(&key);
            fs::create_dir_all(&self.cache_directory).unwrap();
            fs::write(
                self.cache_directory.join(&name),
                crate::ocr_extract::cache_json(&key, &document),
            )
            .unwrap();
            name
        }

        fn replace_source(&self, book: &BookSpec, markup: &str) -> String {
            let file = self.book_file(book);
            let mut bytes = fs::read(&file).unwrap();
            bytes.extend_from_slice(b"-changed");
            fs::write(&file, bytes).unwrap();
            self.write_source(book, markup)
        }

        fn sql(&self, statement: &str) {
            Connection::open(&self.metadata_db)
                .unwrap()
                .execute_batch(statement)
                .unwrap();
        }

        fn rebuild(&self) -> usize {
            rebuild(&self.metadata_db, &self.book_path, &self.cache_directory).unwrap()
        }

        fn output(&self, name: &str) -> String {
            fs::read_to_string(self.analysis_directory.join(name)).unwrap()
        }

        fn normalized_outputs(&self) -> [String; 3] {
            OUTPUT_FILES.map(|(name, _)| regex_replace_built_at(&self.output(name)))
        }

        fn token_cache_files(&self) -> Vec<String> {
            let mut names: Vec<String> =
                fs::read_dir(self.analysis_directory.join(TOKEN_CACHE_DIRECTORY))
                    .map(|entries| {
                        entries
                            .flatten()
                            .filter_map(|entry| entry.file_name().into_string().ok())
                            .collect()
                    })
                    .unwrap_or_default();
            names.sort();
            names
        }

        fn manifest(&self) -> JsonValue {
            serde_json::from_str(&self.output(INPUT_MANIFEST)).unwrap()
        }

        fn set_sentinel(&self) {
            let path = self.analysis_directory.join("corpus.json");
            let text = fs::read_to_string(&path).unwrap();
            fs::write(&path, with_built_at(&text, "sentinel")).unwrap();
        }

        fn sentinel_present(&self) -> bool {
            self.output("corpus.json")
                .contains("\"built_at\":\"sentinel\"")
        }
    }

    fn with_built_at(text: &str, value: &str) -> String {
        let start = text.find("\"built_at\":\"").unwrap() + "\"built_at\":\"".len();
        let end = start + text[start..].find('"').unwrap();
        format!("{}{}{}", &text[..start], value, &text[end..])
    }

    #[test]
    fn same_key_recovery_discards_stale_tokens_and_manifest() {
        let books = fixture_books();
        let fixture = Fixture::new(&books);
        fixture.rebuild();
        let before = fixture.output("book_text.json");
        let book = &books[0];
        let name = cache_file_name(&source_key(&fixture.book_path, &book.entry()).unwrap());
        replace_ocr(&fixture.cache_directory, &name, || {
            fixture.write_source(book, &"newspaper recovery tajuk berita ".repeat(500));
            Ok(())
        })
        .unwrap();
        fixture.rebuild();
        assert!(!before.contains("newspaper"));
        assert!(fixture.output("book_text.json").contains("newspaper"));
    }

    #[test]
    fn token_cache_hits_match_cold_builds_without_reading_ocr_json() {
        // EPUB-only so rewriting the OCR JSON to garbage does not change the separate `ocr` summary in corpus.json.
        let mut books = fixture_books();
        for book in &mut books {
            book.format = "EPUB".to_owned();
        }
        let fixture = Fixture::new(&books);
        let documents = fixture.rebuild();
        assert_eq!(documents, books.len());
        let cold = fixture.normalized_outputs();
        let corpus: JsonValue = serde_json::from_str(&fixture.output("corpus.json")).unwrap();
        assert!(corpus["result"].get("word_trends").is_some());
        assert!(
            corpus["result"]["word_trends"]["buckets"]
                .as_array()
                .is_some_and(|buckets| !buckets.is_empty())
        );
        assert!(
            fixture
                .output("book_text.json")
                .contains("\"spelling\":\"van_ophuijsen\"")
        );
        assert_eq!(fixture.token_cache_files().len(), books.len());

        // A forced rebuild (manifest removed) must reuse every token cache: the OCR JSON is unreadable now, so any
        // JSON parse or HTML retokenization in either pass would lose or change documents.
        for source in fs::read_dir(&fixture.cache_directory).unwrap().flatten() {
            fs::write(source.path(), b"not json").unwrap();
        }
        fs::write(
            fixture
                .analysis_directory
                .join(TOKEN_CACHE_DIRECTORY)
                .join("stale.tok"),
            b"stale",
        )
        .unwrap();
        fs::remove_file(fixture.analysis_directory.join(INPUT_MANIFEST)).unwrap();
        let documents = fixture.rebuild();
        assert_eq!(documents, books.len());
        assert_eq!(fixture.normalized_outputs(), cold);
        assert!(
            !fixture
                .analysis_directory
                .join(TOKEN_CACHE_DIRECTORY)
                .join("stale.tok")
                .exists()
        );
    }

    #[test]
    fn damaged_token_caches_fall_back_to_ocr_and_are_repaired() {
        let books = fixture_books();
        let fixture = Fixture::new(&books);
        fixture.rebuild();
        let cold = fixture.normalized_outputs();
        let token_directory = fixture.analysis_directory.join(TOKEN_CACHE_DIRECTORY);
        let mut caches: Vec<PathBuf> = fs::read_dir(&token_directory)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .collect();
        caches.sort();
        let original = fs::read(&caches[0]).unwrap();

        let mut version_mismatch = original.clone();
        let version_offset = token_cache::MAGIC.len();
        version_mismatch[version_offset..version_offset + 4]
            .copy_from_slice(&(TOKEN_CACHE_VERSION + 1).to_le_bytes());
        let cases: [(&str, Vec<u8>); 3] = [
            ("truncated", original[..original.len() / 2].to_vec()),
            ("corrupt", b"garbage".to_vec()),
            ("version", version_mismatch),
        ];
        for (label, damaged) in cases {
            fs::write(&caches[0], &damaged).unwrap();
            fs::remove_file(fixture.analysis_directory.join(INPUT_MANIFEST)).unwrap();
            let documents = fixture.rebuild();
            assert_eq!(documents, books.len(), "{label}");
            assert_eq!(fixture.normalized_outputs(), cold, "{label}");
            assert_eq!(
                fs::read(&caches[0]).unwrap(),
                original,
                "{label} cache was not repaired"
            );
        }
    }

    #[test]
    fn unchanged_rebuild_skips_and_input_changes_invalidate() {
        let books = fixture_books();
        let fixture = Fixture::new(&books);
        assert_eq!(fixture.rebuild(), books.len());

        // Drop the token caches too: an unchanged rebuild must skip before tokenization (the sentinel stays and the
        // cache directory is not recreated).
        fixture.set_sentinel();
        fs::remove_dir_all(fixture.analysis_directory.join(TOKEN_CACHE_DIRECTORY)).unwrap();
        assert_eq!(fixture.rebuild(), books.len());
        assert!(fixture.sentinel_present());
        assert!(
            !fixture
                .analysis_directory
                .join(TOKEN_CACHE_DIRECTORY)
                .exists()
        );

        let expect_rebuild = |label: &str| {
            fixture.set_sentinel();
            assert_eq!(fixture.rebuild(), books.len(), "{label}");
            assert!(!fixture.sentinel_present(), "{label} should have rebuilt");
            assert!(fixture.manifest()["entries"].is_array(), "{label}");
        };

        // Metadata (path), without changing the OCR source fingerprint.
        fixture.set_sentinel();
        let moved_from = fixture.book_file(&books[0]);
        let moved_dir = fixture.book_path.join("pindah/buku-1");
        fs::create_dir_all(&moved_dir).unwrap();
        let moved_to = moved_dir.join(moved_from.file_name().unwrap());
        fs::rename(&moved_from, &moved_to).unwrap();
        fixture.sql("UPDATE books SET path = 'pindah/buku-1' WHERE id = 1");
        assert_eq!(fixture.rebuild(), books.len());
        assert!(
            !fixture.sentinel_present(),
            "metadata change should rebuild"
        );
        assert_eq!(
            fixture.manifest()["entries"]
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["id"] == 1)
                .unwrap()["path"],
            "pindah/buku-1"
        );

        fixture.sql("UPDATE authors SET name = 'Penulis Baru' WHERE id = 1");
        expect_rebuild("author change");

        fixture.sql("UPDATE books_languages_link SET lang_code = 2 WHERE book = 1");
        expect_rebuild("language change");

        fixture.sql("UPDATE books SET pubdate = '1951-06-15 00:00:00+00:00' WHERE id = 1");
        fixture.set_sentinel();
        assert_eq!(fixture.rebuild(), books.len());
        assert!(!fixture.sentinel_present(), "year change should rebuild");
        assert_eq!(
            fixture.manifest()["entries"]
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["id"] == 1)
                .unwrap()["year"],
            1951
        );

        let before_source = fixture.manifest()["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["id"] == 2)
            .unwrap()["ocr_source"]
            .clone();
        fixture.replace_source(&books[1], "<p>isi baru yang berbeda sama sekali.</p>");
        fixture.set_sentinel();
        assert_eq!(fixture.rebuild(), books.len());
        assert!(!fixture.sentinel_present(), "source change should rebuild");
        let after_source = fixture.manifest()["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["id"] == 2)
            .unwrap()["ocr_source"]
            .clone();
        assert_ne!(before_source, after_source);

        let mut manifest = fixture.manifest();
        manifest["token_cache_version"] = json!(TOKEN_CACHE_VERSION + 1);
        fs::write(
            fixture.analysis_directory.join(INPUT_MANIFEST),
            manifest.to_string(),
        )
        .unwrap();
        fixture.set_sentinel();
        assert_eq!(fixture.rebuild(), books.len());
        assert!(
            !fixture.sentinel_present(),
            "token cache version should rebuild"
        );
        assert_eq!(
            fixture.manifest()["token_cache_version"],
            json!(TOKEN_CACHE_VERSION)
        );

        // Outputs at an older version are not reusable even with an identical manifest.
        let mut corpus: JsonValue = serde_json::from_str(&fixture.output("corpus.json")).unwrap();
        corpus["version"] = json!(ANALYSIS_VERSION - 1);
        fs::write(
            fixture.analysis_directory.join("corpus.json"),
            corpus.to_string(),
        )
        .unwrap();
        fixture.set_sentinel();
        assert_eq!(fixture.rebuild(), books.len());
        assert!(
            !fixture.sentinel_present(),
            "old output version should rebuild"
        );

        // Missing or corrupt manifest rebuilds.
        fs::write(fixture.analysis_directory.join(INPUT_MANIFEST), b"{broken").unwrap();
        fixture.set_sentinel();
        assert_eq!(fixture.rebuild(), books.len());
        assert!(
            !fixture.sentinel_present(),
            "corrupt manifest should rebuild"
        );
        fs::remove_file(fixture.analysis_directory.join(INPUT_MANIFEST)).unwrap();
        fixture.set_sentinel();
        assert_eq!(fixture.rebuild(), books.len());
        assert!(
            !fixture.sentinel_present(),
            "missing manifest should rebuild"
        );
    }

    #[test]
    fn prune_keeps_only_token_caches_of_current_sources() {
        let books = fixture_books();
        let fixture = Fixture::new(&books);
        fixture.rebuild();
        let active = fixture.token_cache_files();
        assert_eq!(active.len(), books.len());
        let stale = fixture
            .analysis_directory
            .join(TOKEN_CACHE_DIRECTORY)
            .join("999999-stale.tok");
        fs::write(&stale, b"stale").unwrap();
        let stale_temp = fixture
            .analysis_directory
            .join(TOKEN_CACHE_DIRECTORY)
            .join(".999999-stale.tok.1.tmp");
        fs::write(&stale_temp, b"stale temp").unwrap();

        fixture.set_sentinel();
        fs::write(
            fixture.analysis_directory.join("author_text.json"),
            format!("{{\"version\":{ANALYSIS_VERSION},\"built_at\":\"t\"}}"),
        )
        .unwrap();
        fixture.rebuild();
        assert!(!stale.exists());
        assert!(!stale_temp.exists());
        assert_eq!(fixture.token_cache_files(), active);

        // An unchanged skip also prunes stale token cache files without rewriting outputs.
        fs::write(&stale, b"stale again").unwrap();
        assert_eq!(fixture.rebuild(), books.len());
        assert!(!stale.exists());
        assert_eq!(fixture.token_cache_files(), active);

        // Removing one OCR cache source drops that book and prunes its token cache.
        let removed = fixture.write_source(&books[0], &books[0].markup);
        fs::remove_file(fixture.cache_directory.join(&removed)).unwrap();
        assert_eq!(fixture.rebuild(), books.len() - 1);
        let remaining = fixture.token_cache_files();
        assert_eq!(remaining.len(), books.len() - 1);
        assert!(!remaining.contains(&token_cache_file_name(&removed)));
    }

    #[test]
    fn token_cache_write_failure_is_non_fatal() {
        let books = fixture_books();
        let fixture = Fixture::new(&books);
        fs::create_dir_all(&fixture.analysis_directory).unwrap();
        fs::write(
            fixture.analysis_directory.join(TOKEN_CACHE_DIRECTORY),
            b"not a directory",
        )
        .unwrap();
        assert_eq!(fixture.rebuild(), books.len());
        assert_eq!(
            fixture.manifest()["analysis_version"],
            json!(ANALYSIS_VERSION)
        );
        for (name, field) in OUTPUT_FILES {
            let value: JsonValue = serde_json::from_str(&fixture.output(name)).unwrap();
            assert_eq!(value["version"], json!(ANALYSIS_VERSION));
            assert!(value.get(field).is_some(), "{name}");
        }
    }
}
