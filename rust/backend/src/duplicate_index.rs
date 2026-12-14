//! Read and rebuild the persistent duplicate index used by `/duplicates` and the upload/check paths.
//!
//! The key recipe is the contract in `cps/duplicate_index.py`: normalization version `duplicate-index-v1`, lowercase
//! title/primary author/language/series/publisher, sorted lowercase formats, and SHA-256 over the enabled ordered
//! `(field,value)` list. Group hashes are MD5 of lowercase `title|author` (display compatibility, not security).

use crate::jobs::{Ctx, Job};
use md5::{Digest as Md5Digest, Md5};
use rusqlite::params;
use sha2::Sha256;
use std::path::{Path, PathBuf};

const NORMALIZATION_VERSION: &str = "duplicate-index-v1";

#[derive(Debug, Clone, Default)]
pub struct Criteria {
    pub title: bool,
    pub author: bool,
    pub language: bool,
    pub series: bool,
    pub publisher: bool,
    pub format: bool,
}

impl Criteria {
    fn enabled(&self) -> [(&'static str, bool); 6] {
        [
            ("title", self.title),
            ("author", self.author),
            ("language", self.language),
            ("series", self.series),
            ("publisher", self.publisher),
            ("format", self.format),
        ]
    }
    fn fallback(mut self) -> Self {
        if !self.title
            && !self.author
            && !self.language
            && !self.series
            && !self.publisher
            && !self.format
        {
            self.title = true;
            self.author = true;
        }
        self
    }
}

fn settings(app_db: &Path) -> rusqlite::Result<(Criteria, bool, String)> {
    let conn = crate::authdb::open(app_db)?;
    let row = conn.query_row(
        "SELECT detection_enabled, use_title, use_author, use_language, use_series, use_publisher,
                use_format, scan_method FROM duplicate_settings WHERE id = 1",
        [],
        |row| {
            Ok((
                Criteria {
                    title: row.get::<_, Option<i64>>(1)?.unwrap_or(1) != 0,
                    author: row.get::<_, Option<i64>>(2)?.unwrap_or(1) != 0,
                    language: row.get::<_, Option<i64>>(3)?.unwrap_or(1) != 0,
                    series: row.get::<_, Option<i64>>(4)?.unwrap_or(0) != 0,
                    publisher: row.get::<_, Option<i64>>(5)?.unwrap_or(0) != 0,
                    format: row.get::<_, Option<i64>>(6)?.unwrap_or(0) != 0,
                },
                row.get::<_, Option<i64>>(0)?.unwrap_or(1) != 0,
                row.get::<_, Option<String>>(7)?
                    .unwrap_or_else(|| "hybrid".to_owned()),
            ))
        },
    )?;
    Ok((row.0.fallback(), row.1, row.2))
}

fn fingerprint(criteria: &Criteria) -> String {
    let mut text = String::from("{\"normalization_version\":\"");
    text.push_str(NORMALIZATION_VERSION);
    text.push_str("\",\"criteria\":{");
    let mut first = true;
    for (name, enabled) in criteria.enabled() {
        if !first {
            text.push(',');
        }
        first = false;
        text.push_str(&format!(
            "\"{name}\":{}",
            if enabled { "true" } else { "false" }
        ));
    }
    text.push_str("}}");
    let digest = Sha256::digest(text.as_bytes());
    hex::encode(digest)
}

fn group_hash(title: &str, author: &str) -> String {
    let mut digest = Md5::new();
    digest.update(
        format!(
            "{}|{}",
            title.to_lowercase().trim(),
            author.to_lowercase().trim()
        )
        .as_bytes(),
    );
    hex::encode(digest.finalize())
}

fn normalize_title(title: &str, author: &str) -> String {
    let mut title = if title.trim().is_empty() {
        "untitled"
    } else {
        title
    }
    .to_lowercase()
    .trim()
    .to_owned();
    let prefix = format!("{}, ", author.to_lowercase().trim());
    if author != "unknown" && title.starts_with(&prefix) {
        title = title[prefix.len()..].trim().to_owned();
    }
    title
}

#[derive(Debug, Clone)]
struct Book {
    id: i64,
    title: String,
    timestamp: String,
    author: String,
    language: String,
    series: String,
    publisher: String,
    formats: String,
}

fn load_books(metadata_db: &Path, ids: Option<&[i64]>) -> rusqlite::Result<Vec<Book>> {
    let conn = crate::settings::open_read_only(metadata_db)?;
    let mut sql = String::from(
        "SELECT b.id,b.title,b.path,COALESCE(b.timestamp,''),
                COALESCE((SELECT group_concat(a.name,'|') FROM books_authors_link l JOIN authors a ON a.id=l.author WHERE l.book=b.id ORDER BY l.id),'unknown'),
                COALESCE((SELECT l.lang_code FROM books_languages_link bl JOIN languages l ON l.id=bl.lang_code WHERE bl.book=b.id ORDER BY bl.id LIMIT 1),'unknown'),
                COALESCE((SELECT s.name FROM books_series_link sl JOIN series s ON s.id=sl.series WHERE sl.book=b.id ORDER BY sl.id LIMIT 1),'no_series'),
                COALESCE((SELECT p.name FROM books_publishers_link pl JOIN publishers p ON p.id=pl.publisher WHERE pl.book=b.id ORDER BY pl.id LIMIT 1),'unknown_publisher'),
                COALESCE((SELECT group_concat(lower(d.format),',') FROM data d WHERE d.book=b.id ORDER BY lower(d.format)),'no_format')
         FROM books b"
    );
    let values: Vec<i64>;
    if let Some(ids) = ids {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        values = ids.to_vec();
        sql.push_str(&format!(
            " WHERE b.id IN ({})",
            vec!["?"; ids.len()].join(",")
        ));
    } else {
        values = Vec::new();
    }
    sql.push_str(" ORDER BY b.id");
    let mut statement = conn.prepare(&sql)?;
    let mut out = Vec::new();
    if values.is_empty() {
        for row in statement.query_map([], book_row)? {
            out.push(row?);
        }
    } else {
        for row in statement.query_map(rusqlite::params_from_iter(values), book_row)? {
            out.push(row?);
        }
    }
    Ok(out)
}

fn book_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Book> {
    Ok(Book {
        id: row.get(0)?,
        title: row.get(1)?,
        timestamp: row.get(3)?,
        author: row.get(4)?,
        language: row.get(5)?,
        series: row.get(6)?,
        publisher: row.get(7)?,
        formats: row.get(8)?,
    })
}

fn key_parts(book: &Book) -> [String; 6] {
    [
        normalize_title(
            &book.title,
            book.author.split('|').next().unwrap_or("unknown"),
        ),
        book.author.to_lowercase().trim().to_owned(),
        book.language.to_lowercase().trim().to_owned(),
        book.series.to_lowercase().trim().to_owned(),
        book.publisher.to_lowercase().trim().to_owned(),
        book.formats
            .split(',')
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .collect::<Vec<_>>()
            .join(","),
    ]
}

fn duplicate_key(parts: &[String; 6], criteria: &Criteria) -> String {
    let names = criteria.enabled();
    let mut text = String::new();
    for (index, (name, enabled)) in names.into_iter().enumerate() {
        if enabled {
            text.push_str(&format!("\"{name}\":\"{}\",", parts[index]));
        }
    }
    hex::encode(Sha256::digest(text.as_bytes()))
}

/// Rows per write transaction. A single transaction over the whole library held the app.db write lock for ~23 s on
/// this host, blocking logins and download counters past their busy timeouts; the index is a cache, so committing in
/// batches is safe (a failed scan leaves `scan_pending=1` and the next run deletes and rebuilds).
const WRITE_BATCH: usize = 500;

fn write_keys(app_db: &Path, metadata_db: &Path, ids: Option<&[i64]>) -> Result<usize, String> {
    let (criteria, enabled, method) = settings(app_db).map_err(|e| e.to_string())?;
    let fp = fingerprint(&criteria);
    let books = load_books(metadata_db, ids).map_err(|e| e.to_string())?;
    let mut conn = crate::authdb::open(app_db).map_err(|e| e.to_string())?;
    // Mark the scan in progress and clear the old index in one short transaction.
    {
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        tx.execute(
            "INSERT INTO duplicate_index_cache (id,scan_pending) VALUES (1,1)
             ON CONFLICT(id) DO UPDATE SET scan_pending=1",
            [],
        )
        .map_err(|e| e.to_string())?;
        if ids.is_none() {
            tx.execute("DELETE FROM duplicate_book_key", [])
                .map_err(|e| e.to_string())?;
        }
        tx.commit().map_err(|e| e.to_string())?;
    }
    for chunk in books.chunks(WRITE_BATCH) {
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        for book in chunk {
            if !enabled {
                continue;
            }
            let parts = key_parts(book);
            let key = duplicate_key(&parts, &criteria);
            tx.execute(
                "INSERT INTO duplicate_book_key (book_id,normalized_title,normalized_author,normalized_language,
                        normalized_series,normalized_publisher,format_signature,duplicate_key,criteria_fingerprint,updated_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,datetime('now'))
                 ON CONFLICT(book_id) DO UPDATE SET normalized_title=excluded.normalized_title,
                    normalized_author=excluded.normalized_author, normalized_language=excluded.normalized_language,
                    normalized_series=excluded.normalized_series, normalized_publisher=excluded.normalized_publisher,
                    format_signature=excluded.format_signature, duplicate_key=excluded.duplicate_key,
                    criteria_fingerprint=excluded.criteria_fingerprint, updated_at=excluded.updated_at",
                params![book.id,parts[0],parts[1],parts[2],parts[3],parts[4],parts[5],key,fp],
            ).map_err(|e| e.to_string())?;
        }
        tx.commit().map_err(|e| e.to_string())?;
    }
    // `books` is a metadata.db table; app.db's connection has none, so the library's highest id is read there.
    let max_book_id: i64 = crate::settings::open_read_only(metadata_db)
        .and_then(|library| {
            library.query_row("SELECT COALESCE(MAX(id), 0) FROM books", [], |row| {
                row.get(0)
            })
        })
        .map_err(|e| e.to_string())?;
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    tx.execute("INSERT INTO duplicate_index_cache (id,scan_pending,scan_method_used,criteria_fingerprint,max_book_id) VALUES (1,0,?1,?2,?3) ON CONFLICT(id) DO UPDATE SET scan_pending=0,scan_method_used=excluded.scan_method_used,criteria_fingerprint=excluded.criteria_fingerprint,max_book_id=excluded.max_book_id", params![method,fp,max_book_id]).map_err(|e| e.to_string())?;
    crate::authdb::touch_external(&tx).map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(books.len())
}
/// `write_keys` for the whole library, without a job context: the `rebuild-duplicates` subcommand.
pub fn rebuild(app_db: &Path, metadata_db: &Path) -> Result<usize, String> {
    write_keys(app_db, metadata_db, None)
}

pub struct DuplicateScanJob {
    pub app_db: PathBuf,
    pub metadata_db: PathBuf,
}
impl Job for DuplicateScanJob {
    fn name(&self) -> String {
        "Duplicate scan".to_owned()
    }
    fn cancellable(&self) -> bool {
        true
    }
    fn run(self: Box<Self>, ctx: &Ctx) -> Result<(), String> {
        ctx.message("Rebuilding duplicate index");
        let count = write_keys(&self.app_db, &self.metadata_db, None)?;
        ctx.message(format!("Indexed {count} books"));
        ctx.progress(1.0);
        Ok(())
    }
}

pub fn groups(
    app_db: &Path,
    metadata_db: &Path,
    user_id: Option<i64>,
) -> Result<Vec<serde_json::Value>, String> {
    let (criteria, enabled, _) = settings(app_db).map_err(|e| e.to_string())?;
    if !enabled {
        return Ok(Vec::new());
    }
    let fp = fingerprint(&criteria);
    let conn = crate::authdb::open(app_db).map_err(|e| e.to_string())?;
    let mut stmt = conn.prepare("SELECT duplicate_key, group_concat(book_id), count(*) FROM duplicate_book_key WHERE criteria_fingerprint=?1 GROUP BY duplicate_key HAVING count(*)>1").map_err(|e| e.to_string())?;
    let mut result = Vec::new();
    for row in stmt
        .query_map([fp], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })
        .map_err(|e| e.to_string())?
    {
        let (_key, ids, count) = row.map_err(|e| e.to_string())?;
        let ids: Vec<i64> = ids.split(',').filter_map(|v| v.parse().ok()).collect();
        let books = load_books(metadata_db, Some(&ids)).map_err(|e| e.to_string())?;
        if books.len() < 2 {
            continue;
        }
        let mut books = books;
        books.sort_by(|a, b| b.timestamp.cmp(&a.timestamp));
        let title = books[0].title.clone();
        let author = books[0]
            .author
            .split('|')
            .next()
            .unwrap_or("Unknown")
            .replace('|', ",");
        let hash = group_hash(&title, &author);
        let dismissed = user_id.is_some_and(|uid| conn.query_row("SELECT EXISTS(SELECT 1 FROM dismissed_duplicate_group WHERE user_id=?1 AND group_hash=?2)", params![uid,hash], |r| r.get::<_,i64>(0)).unwrap_or(0)!=0);
        if dismissed {
            continue;
        }
        result.push(serde_json::json!({"title": title,"author":author,"count":count,"group_hash":hash,"book_ids":ids}));
    }
    result.sort_by(|a, b| {
        a["title"]
            .as_str()
            .unwrap_or("")
            .to_lowercase()
            .cmp(&b["title"].as_str().unwrap_or("").to_lowercase())
    });
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn title_and_group_hash_are_stable() {
        assert_eq!(normalize_title("Homer, The Iliad", "Homer"), "the iliad");
        assert_eq!(
            group_hash("The Iliad", "Homer"),
            "c7367878e96208b30d1d8edd59a876c2"
        );
    }

    fn library(dir: &Path) -> (PathBuf, PathBuf) {
        let metadata = dir.join("metadata.db");
        rusqlite::Connection::open(&metadata)
            .unwrap()
            .execute_batch(
                "CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT, path TEXT, timestamp TEXT);
                 CREATE TABLE authors (id INTEGER PRIMARY KEY, name TEXT);
                 CREATE TABLE books_authors_link (id INTEGER PRIMARY KEY, book INTEGER, author INTEGER);
                 CREATE TABLE languages (id INTEGER PRIMARY KEY, lang_code TEXT);
                 CREATE TABLE books_languages_link (id INTEGER PRIMARY KEY, book INTEGER, lang_code INTEGER);
                 CREATE TABLE series (id INTEGER PRIMARY KEY, name TEXT);
                 CREATE TABLE books_series_link (id INTEGER PRIMARY KEY, book INTEGER, series INTEGER);
                 CREATE TABLE publishers (id INTEGER PRIMARY KEY, name TEXT);
                 CREATE TABLE books_publishers_link (id INTEGER PRIMARY KEY, book INTEGER, publisher INTEGER);
                 CREATE TABLE data (id INTEGER PRIMARY KEY, book INTEGER, format TEXT);
                 INSERT INTO authors VALUES (1, 'Homer');
                 INSERT INTO books VALUES (7, 'The Iliad', 'a/7', '2026-01-01'),
                                          (9, 'The Iliad', 'a/9', '2026-02-01'),
                                          (12, 'Other', 'a/12', '2026-03-01');
                 INSERT INTO books_authors_link (book, author) VALUES (7, 1), (9, 1), (12, 1);",
            )
            .unwrap();
        let app = dir.join("app.db");
        let conn = rusqlite::Connection::open(&app).unwrap();
        conn.execute_batch(include_str!("../tests/data/app_schema.sql"))
            .unwrap();
        conn.execute(
            "INSERT INTO duplicate_settings (id, detection_enabled) VALUES (1, 1)",
            [],
        )
        .unwrap();
        (app, metadata)
    }

    // The scan reads books from metadata.db and writes the index to app.db. Its last step once read `books` through the
    // app.db connection and failed with "no such table: books" after every key was written, leaving scan_pending set.
    #[test]
    fn a_full_scan_finishes_and_records_the_library_high_water_mark() {
        let dir = tempfile::tempdir().unwrap();
        let (app, metadata) = library(dir.path());
        assert_eq!(write_keys(&app, &metadata, None), Ok(3));
        let conn = rusqlite::Connection::open(&app).unwrap();
        let (pending, max): (i64, i64) = conn
            .query_row(
                "SELECT scan_pending, max_book_id FROM duplicate_index_cache WHERE id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((pending, max), (0, 12));
        assert_eq!(groups(&app, &metadata, None).unwrap().len(), 1);
    }
}
