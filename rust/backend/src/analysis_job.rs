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
use crate::ocr_status::{CacheKey, load_ready, mtime_ns};
use crate::twofa::{csrf_ok, now, parse_form};
use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use rusqlite::{Connection, OpenFlags};
use serde_json::json;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use taratsa_text::ANALYSIS_VERSION;
use taratsa_text::corpus::{BatchDocument, Builder};
use taratsa_text::data;
use taratsa_text::tone::timestamp_now;
use taratsa_text::value::{Map, Value};

/// Documents are tokenized on several threads in batches; the cap keeps the HTML held in memory small (a few hundred MB
/// at most) and each batch big enough to keep every worker busy.
const BATCH_DOCUMENTS: usize = 64;
const BATCH_CHARACTERS: usize = 48_000_000;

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
}

fn sql_error(error: rusqlite::Error) -> String {
    error.to_string()
}

/// The books with a PDF or EPUB, one entry per book, in id order (`rebuild_corpus` / `score_library`).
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
            "SELECT books.id, books.path, data.format, data.name FROM books \
             JOIN data ON data.book = books.id WHERE data.format IN ('PDF', 'EPUB') \
             ORDER BY books.id, data.format",
        )
        .map_err(sql_error)?;
    let rows = rows
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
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
    for (id, path, format, name) in rows {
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
        });
    }
    Ok(entries)
}

/// The cached reader HTML of a book (`extract_book_ocr(..., allow_extract=False)`), or `None` when the file or its
/// cache entry is missing.
pub(crate) fn cached_markup(
    book_path: &Path,
    cache_directory: &Path,
    entry: &Entry,
) -> Option<String> {
    let file =
        book_path
            .join(&entry.path)
            .join(format!("{}.{}", entry.name, entry.format.to_lowercase()));
    let meta = fs::metadata(&file).ok().filter(fs::Metadata::is_file)?;
    let key = CacheKey {
        book_id: entry.id,
        format: &entry.format,
        name: &entry.name,
        size: meta.len(),
        mtime_ns: mtime_ns(&meta)?,
    };
    load_ready(cache_directory, &key).map(|ready| ready.markdown_html)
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
    let mut builder = Builder::with_stopwords(
        data::stopwords(),
        data::sentiment_config(),
        data::language_words(),
    );
    let mut batch: Vec<BatchDocument> = Vec::new();
    let mut batch_characters = 0usize;
    for (index, entry) in entries.iter().enumerate() {
        if let Some(ctx) = ctx {
            ctx.progress(index as f64 / entries.len().max(1) as f64);
        }
        let Some(markup) = cached_markup(book_path, cache_directory, entry) else {
            continue;
        };
        batch_characters += markup.chars().count();
        batch.push(BatchDocument {
            markup,
            book_format: entry.format.clone(),
            book_id: Some(entry.id),
            authors: entry.authors.clone(),
            languages: entry.languages.clone(),
        });
        if batch.len() >= BATCH_DOCUMENTS || batch_characters >= BATCH_CHARACTERS {
            builder.add_many(&batch);
            batch.clear();
            batch_characters = 0;
        }
    }
    if !batch.is_empty() {
        builder.add_many(&batch);
    }
    let built_at = timestamp_now();
    let directory = analysis_directory(cache_directory)?;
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
        map
    });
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
    Ok(builder.document_count())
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

/// The whole rebuild without a queue: read the library, build, write the three files. Returns the documents used.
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
            "{\"version\":13,\"built_at\":\"2026-12-01T00:00:00+00:00\",\"result\":{\"books\":2}}"
        );
        assert_eq!(
            stored("version", "t", "result", Value::Null),
            "{\"version\":13,\"built_at\":\"t\",\"result\":null}"
        );
    }
}
