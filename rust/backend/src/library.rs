//! Read-only queries on Calibre's `metadata.db`. This service never writes to the library.

use crate::settings::open_read_only;
use rusqlite::OptionalExtension;
use std::path::Path;

#[derive(Debug, Clone)]
pub struct Format {
    pub book_path: String,
    pub title: Option<String>,
    pub last_modified: Option<String>,
    pub first_author: Option<String>,
    /// File stem inside the book folder (`data.name`).
    pub name: String,
    pub size: Option<i64>,
}

/// One format of one book, or `None` when the book or the format does not exist.
///
/// `book_format` is matched upper-case, like `get_book_format(book.id, book_format.upper())`. The first author
/// is the lowest author id, which is the order SQLAlchemy's lazy load returns (checked against all 1,228
/// multi-author books in the live library).
pub fn find_format(
    metadata_db: &Path,
    book_id: i64,
    book_format: &str,
) -> rusqlite::Result<Option<Format>> {
    let conn = open_read_only(metadata_db)?;
    conn.query_row(
        "SELECT b.path, b.title, b.last_modified, d.name, d.uncompressed_size,
                (SELECT a.name FROM books_authors_link l JOIN authors a ON a.id = l.author
                 WHERE l.book = b.id ORDER BY l.author LIMIT 1)
         FROM books b JOIN data d ON d.book = b.id
         WHERE b.id = ?1 AND d.format = ?2 LIMIT 1",
        rusqlite::params![book_id, book_format.to_uppercase()],
        |row| {
            Ok(Format {
                book_path: row.get(0)?,
                title: row.get(1)?,
                last_modified: row.get(2)?,
                name: row.get(3)?,
                size: row.get(4)?,
                first_author: row.get(5)?,
            })
        },
    )
    .optional()
}

pub fn ping(path: &Path) -> Result<(), String> {
    let conn = open_read_only(path).map_err(|e| e.to_string())?;
    conn.query_row("SELECT 1", [], |_| Ok(()))
        .map_err(|e| e.to_string())
}

/// The SQL tail and parameters of Flask's `common_filters(allow_show_archived=True)` for the anonymous user:
/// guest language, denied tags and allowed tags. Appended after a `WHERE b.id = ?1 ...` condition on `books b`;
/// the parameters use anonymous `?`, so they number after the caller's explicit ones.
/// Archived books are not filtered (the callers pass `allow_show_archived=True`, or the guest has none).
pub fn visibility_clause(
    language: &str,
    denied: &str,
    allowed: &str,
) -> (String, Vec<rusqlite::types::Value>) {
    let denied = split_filter(denied);
    let allowed = split_filter(allowed);
    let mut sql = String::new();
    let mut values = Vec::new();
    if !language.is_empty() && language != "all" {
        sql.push_str(" AND EXISTS (SELECT 1 FROM books_languages_link bl JOIN languages l ON l.id = bl.lang_code WHERE bl.book = b.id AND l.lang_code = ?)");
        values.push(language.to_owned().into());
    }
    if !denied.is_empty() {
        sql.push_str(" AND NOT EXISTS (SELECT 1 FROM books_tags_link bt JOIN tags t ON t.id = bt.tag WHERE bt.book = b.id AND t.name IN (");
        placeholders(&mut sql, denied.len());
        sql.push_str("))");
        values.extend(denied.into_iter().map(Into::into));
    }
    if !allowed.is_empty() {
        sql.push_str(" AND EXISTS (SELECT 1 FROM books_tags_link bt JOIN tags t ON t.id = bt.tag WHERE bt.book = b.id AND t.name IN (");
        placeholders(&mut sql, allowed.len());
        sql.push_str("))");
        values.extend(allowed.into_iter().map(Into::into));
    }
    (sql, values)
}

/// Whether this visitor may see the book at all: the same guest language and tag filters the listing queries use.
/// Archived state is a per-account preference (the callers pass `allow_show_archived=True`), so it is not applied here.
pub fn book_visible(
    metadata_db: &Path,
    book_id: i64,
    language: &str,
    denied: &str,
    allowed: &str,
) -> rusqlite::Result<bool> {
    let conn = open_read_only(metadata_db)?;
    let (filter, extra) = visibility_clause(language, denied, allowed);
    let sql = format!("SELECT 1 FROM books b WHERE b.id = ?1{filter} LIMIT 1");
    let mut values: Vec<rusqlite::types::Value> = vec![book_id.into()];
    values.extend(extra);
    let found = conn
        .query_row(&sql, rusqlite::params_from_iter(values), |_| Ok(()))
        .optional()?;
    Ok(found.is_some())
}

/// Like [`find_format`], but only when the anonymous user may see the book.
pub fn find_visible_format(
    metadata_db: &Path,
    book_id: i64,
    book_format: &str,
    language: &str,
    denied: &str,
    allowed: &str,
) -> rusqlite::Result<Option<Format>> {
    let conn = open_read_only(metadata_db)?;
    let (filter, extra) = visibility_clause(language, denied, allowed);
    let sql = format!(
        "SELECT b.path, b.title, b.last_modified, d.name, d.uncompressed_size,
                (SELECT a.name FROM books_authors_link l JOIN authors a ON a.id = l.author
                 WHERE l.book = b.id ORDER BY l.author LIMIT 1)
         FROM books b JOIN data d ON d.book = b.id
         WHERE b.id = ?1 AND d.format = ?2{filter} LIMIT 1"
    );
    let mut values: Vec<rusqlite::types::Value> =
        vec![book_id.into(), book_format.to_uppercase().into()];
    values.extend(extra);
    conn.query_row(&sql, rusqlite::params_from_iter(values), |row| {
        Ok(Format {
            book_path: row.get(0)?,
            title: row.get(1)?,
            last_modified: row.get(2)?,
            name: row.get(3)?,
            size: row.get(4)?,
            first_author: row.get(5)?,
        })
    })
    .optional()
}
/// The visible book's title (the EPUB reader page shows it and needs nothing else from the row).
pub fn find_visible_title(
    metadata_db: &Path,
    book_id: i64,
    language: &str,
    denied: &str,
    allowed: &str,
) -> rusqlite::Result<Option<String>> {
    let conn = open_read_only(metadata_db)?;
    let (filter, extra) = visibility_clause(language, denied, allowed);
    let sql = format!("SELECT b.title FROM books b WHERE b.id = ?1{filter} LIMIT 1");
    let mut values: Vec<rusqlite::types::Value> = vec![book_id.into()];
    values.extend(extra);
    conn.query_row(&sql, rusqlite::params_from_iter(values), |row| {
        row.get::<_, Option<String>>(0)
    })
    .optional()
    .map(|found| found.flatten())
}

/// Data used by the PDF reader shell. Keep the book row even when it has no PDF: Flask still renders the reader and
/// points it at `/show/<id>/pdf`, which then answers the ordinary missing-file response.
#[derive(Debug, Clone)]
pub struct PdfReaderBook {
    pub title: String,
    pub last_modified: Option<String>,
    pub pdf_size: Option<i64>,
    /// Calibre's `pubdate` as stored (the import date when a book has none: the caller decides, see `reliablePubdate`).
    pub pubdate: Option<String>,
    pub timestamp: Option<String>,
    pub publisher: Option<String>,
    pub series: Option<String>,
    pub series_index: Option<f64>,
    /// Author names as Calibre stores them: `|` between the parts of one name, `&`-free, in link order.
    pub authors: Vec<String>,
    pub languages: Vec<String>,
}

/// An anonymous `read_book` lookup after Flask's `get_filtered_book`: guest language/tag filters, with a LEFT JOIN
/// because `get_pdf_reader_url()` falls back to `/show` when no PDF format row exists.
pub fn find_visible_pdf_reader_book(
    metadata_db: &Path,
    book_id: i64,
    language: &str,
    denied: &str,
    allowed: &str,
) -> rusqlite::Result<Option<PdfReaderBook>> {
    let conn = open_read_only(metadata_db)?;
    let (filter, extra) = visibility_clause(language, denied, allowed);
    let sql = format!(
        "SELECT b.title, b.last_modified, d.uncompressed_size, b.pubdate, b.timestamp,
                (SELECT p.name FROM books_publishers_link l JOIN publishers p ON p.id = l.publisher WHERE l.book = b.id),
                (SELECT s.name FROM books_series_link l JOIN series s ON s.id = l.series WHERE l.book = b.id),
                b.series_index
         FROM books b LEFT JOIN data d ON d.book = b.id AND d.format = 'PDF'
         WHERE b.id = ?1{filter} LIMIT 1"
    );
    let mut values: Vec<rusqlite::types::Value> = vec![book_id.into()];
    values.extend(extra);
    let found = conn
        .query_row(&sql, rusqlite::params_from_iter(values), |row| {
            Ok(PdfReaderBook {
                title: row.get::<_, Option<String>>(0)?.unwrap_or_default(),
                last_modified: row.get(1)?,
                pdf_size: row.get(2)?,
                pubdate: row.get(3)?,
                timestamp: row.get(4)?,
                publisher: row.get(5)?,
                series: row.get(6)?,
                series_index: row.get(7)?,
                authors: Vec::new(),
                languages: Vec::new(),
            })
        })
        .optional()?;
    let Some(mut book) = found else {
        return Ok(None);
    };
    // One row per author and per language, in link order: separate queries keep the main row single.
    let mut authors = conn.prepare(
        "SELECT a.name FROM books_authors_link l JOIN authors a ON a.id = l.author
         WHERE l.book = ?1 ORDER BY l.id",
    )?;
    book.authors = authors
        .query_map([book_id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut languages = conn.prepare(
        "SELECT lg.lang_code FROM books_languages_link l JOIN languages lg ON lg.id = l.lang_code
         WHERE l.book = ?1 ORDER BY l.item_order, l.id",
    )?;
    book.languages = languages
        .query_map([book_id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Some(book))
}

fn split_filter(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(|part| {
            part.trim_matches(|c: char| {
                c.is_whitespace() || matches!(c, '\u{200B}'..='\u{200D}' | '\u{FEFF}')
            })
        })
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect()
}

fn placeholders(sql: &mut String, count: usize) {
    for i in 0..count {
        if i > 0 {
            sql.push(',');
        }
        sql.push('?');
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn tag_filter_splits_and_trims_unicode_whitespace() {
        assert_eq!(
            super::split_filter(" foo, bar ,\u{200B}baz\u{FEFF}"),
            vec!["foo", "bar", "baz"]
        );
    }

    #[test]
    fn clause_is_empty_for_an_unfiltered_guest() {
        let (sql, values) = super::visibility_clause("all", "", "");
        assert!(sql.is_empty() && values.is_empty());
        let (sql, values) = super::visibility_clause("ind", "x, y", "");
        assert_eq!(values.len(), 3);
        assert_eq!(sql.matches('?').count(), 3);
    }

    /// The sidebar's Details pane needs authors, publisher, series and languages from their link tables, and the same
    /// language filter the reader uses. A hidden book must not leak any of them.
    #[test]
    fn the_reader_book_carries_its_catalogue_details_and_respects_the_filter() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("metadata.db");
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT, last_modified TEXT, pubdate TEXT,
                timestamp TEXT, series_index REAL);
             CREATE TABLE data (id INTEGER PRIMARY KEY, book INTEGER, format TEXT, uncompressed_size INTEGER);
             CREATE TABLE authors (id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE books_authors_link (id INTEGER PRIMARY KEY, book INTEGER, author INTEGER);
             CREATE TABLE publishers (id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE books_publishers_link (id INTEGER PRIMARY KEY, book INTEGER, publisher INTEGER);
             CREATE TABLE series (id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE books_series_link (id INTEGER PRIMARY KEY, book INTEGER, series INTEGER);
             CREATE TABLE languages (id INTEGER PRIMARY KEY, lang_code TEXT);
             CREATE TABLE books_languages_link (id INTEGER PRIMARY KEY, book INTEGER, lang_code INTEGER, item_order INTEGER);
             CREATE TABLE books_tags_link (id INTEGER PRIMARY KEY, book INTEGER, tag INTEGER);
             INSERT INTO books VALUES (1, 'Judul', '2026-01-01T00:00:00+00:00', '1929-01-01', '2026-01-01', 2.0);
             INSERT INTO books VALUES (2, 'Tersembunyi', '2026-01-01T00:00:00+00:00', '1929-01-01', '2026-01-01', 1.0);
             INSERT INTO data VALUES (1, 1, 'PDF', 1234), (2, 2, 'PDF', 1234);
             INSERT INTO authors VALUES (1, 'Murray, Hubert'), (2, 'Kedua, Penulis');
             INSERT INTO books_authors_link VALUES (1, 1, 2), (2, 1, 1), (3, 2, 1);
             INSERT INTO publishers VALUES (1, 'Penerbit');
             INSERT INTO books_publishers_link VALUES (1, 1, 1), (2, 2, 1);
             INSERT INTO series VALUES (1, 'Seri');
             INSERT INTO books_series_link VALUES (1, 1, 1);
             INSERT INTO languages VALUES (1, 'ind'), (2, 'eng');
             INSERT INTO books_languages_link VALUES (1, 1, 1, 0), (2, 1, 2, 1), (3, 2, 2, 0);",
        )
        .unwrap();
        drop(conn);

        let book = super::find_visible_pdf_reader_book(&path, 1, "all", "", "")
            .unwrap()
            .expect("visible book");
        assert_eq!(
            book.authors,
            vec!["Kedua, Penulis", "Murray, Hubert"],
            "link order"
        );
        assert_eq!(book.publisher.as_deref(), Some("Penerbit"));
        assert_eq!(book.series.as_deref(), Some("Seri"));
        assert_eq!(book.series_index, Some(2.0));
        assert_eq!(book.languages, vec!["ind", "eng"]);
        assert_eq!(book.pubdate.as_deref(), Some("1929-01-01"));

        // A guest who only sees Indonesian gets nothing for an English-only book, not even its authors.
        let hidden = super::find_visible_pdf_reader_book(&path, 2, "ind", "", "").unwrap();
        assert!(hidden.is_none());
    }
}
