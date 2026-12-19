//! The trigram search index in `app.db` (`books_fts` + `books_fts_meta`), kept fresh by Rust.
//!
//! Port of `CalibreDB._fts_index_status` / `_rebuild_fts_index` (`cps/db.py`). The schema, the row-building SQL and the
//! fingerprint (`COUNT(*)|MAX(last_modified)` of `calibre.books`) are Flask's byte for byte, so the Python index code
//! and this one read each other's index. `metadata.db` is attached strictly read-only (the `library/` invariant) and only
//! `app.db` is written. Callers run it on a blocking thread: a rebuild of the 24k-book catalog takes about a second.

use rusqlite::{Connection, OpenFlags};
use std::path::Path;
use std::time::Duration;

/// `COUNT(*)|MAX(last_modified)` of a catalog, as Flask stores it in `books_fts_meta`.
const FINGERPRINT_SQL: &str =
    "SELECT COUNT(*), COUNT(*) || '|' || COALESCE(MAX(last_modified), '') FROM ";

/// `CalibreDB._rebuild_fts_index`'s `INSERT ... SELECT`, verbatim apart from line breaks.
const INSERT_SQL: &str = "INSERT INTO books_fts(rowid, title, authors, tags, series, publisher) \
    SELECT b.id, b.title, \
    COALESCE((SELECT group_concat(lower(a.name), ' ') FROM calibre.books_authors_link l \
    JOIN calibre.authors a ON a.id = l.author WHERE l.book = b.id), ''), \
    COALESCE((SELECT group_concat(lower(t.name), ' ') FROM calibre.books_tags_link l \
    JOIN calibre.tags t ON t.id = l.tag WHERE l.book = b.id), ''), \
    COALESCE((SELECT group_concat(lower(s.name), ' ') FROM calibre.books_series_link l \
    JOIN calibre.series s ON s.id = l.series WHERE l.book = b.id), ''), \
    COALESCE((SELECT group_concat(lower(p.name), ' ') FROM calibre.books_publishers_link l \
    JOIN calibre.publishers p ON p.id = l.publisher WHERE l.book = b.id), '') \
    FROM calibre.books b";

/// The catalog's book count once the index in `app_db` matches `metadata_db`, rebuilding it first when it is stale or
/// missing. `Err` means the index is unusable (the caller falls back to the plain LIKE query, as Flask does).
pub fn ensure_fresh(app_db: &Path, metadata_db: &Path) -> Result<i64, String> {
    let (count, fingerprint) = catalog_fingerprint(metadata_db)?;
    if stored_fingerprint(app_db).as_deref() == Some(fingerprint.as_str()) {
        return Ok(count);
    }
    rebuild(app_db, metadata_db)
}

fn catalog_fingerprint(metadata_db: &Path) -> Result<(i64, String), String> {
    let conn = Connection::open_with_flags(
        metadata_db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| format!("metadata.db: {error}"))?;
    conn.busy_timeout(Duration::from_secs(5))
        .map_err(|error| error.to_string())?;
    conn.query_row(&format!("{FINGERPRINT_SQL}books"), [], |row| {
        Ok((row.get(0)?, row.get(1)?))
    })
    .map_err(|error| format!("fingerprint: {error}"))
}

fn stored_fingerprint(app_db: &Path) -> Option<String> {
    let conn = crate::settings::open_read_only(app_db).ok()?;
    conn.query_row(
        "SELECT fingerprint FROM books_fts_meta WHERE id = 1",
        [],
        |row| row.get(0),
    )
    .ok()
}

/// `?mode=ro` URI of a path, percent-encoded the way `urllib.parse.quote` does (`/` and unreserved characters stay).
pub(crate) fn read_only_uri(path: &Path) -> String {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
    let mut uri = String::from("file:");
    for byte in absolute.to_string_lossy().bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'_' | b'.' | b'-' | b'~') {
            uri.push(char::from(byte));
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri.push_str("?mode=ro");
    uri
}

/// `_rebuild_fts_index`: drop and recreate the index inside one `BEGIN IMMEDIATE` transaction. The fingerprint is read
/// inside it, so it describes exactly the catalog the rows came from (Flask reads it just before). A concurrent rebuild
/// that finished while this one waited for the lock is detected and not repeated.
fn rebuild(app_db: &Path, metadata_db: &Path) -> Result<i64, String> {
    let fail = |context: &str| {
        let context = context.to_owned();
        move |error: rusqlite::Error| format!("{context}: {error}")
    };
    let conn = Connection::open_with_flags(
        app_db,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(fail("app.db"))?;
    conn.busy_timeout(Duration::from_secs(10))
        .map_err(fail("app.db"))?;
    conn.execute(
        "ATTACH DATABASE ?1 AS calibre",
        [read_only_uri(metadata_db)],
    )
    .map_err(fail("attach metadata.db"))?;
    conn.execute_batch("BEGIN IMMEDIATE")
        .map_err(fail("lock"))?;
    let outcome = rebuild_locked(&conn);
    match outcome {
        Ok(count) => {
            conn.execute_batch("COMMIT").map_err(fail("commit"))?;
            Ok(count)
        }
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(error)
        }
    }
}

fn rebuild_locked(conn: &Connection) -> Result<i64, String> {
    let fail = |context: &'static str| move |error: rusqlite::Error| format!("{context}: {error}");
    let (count, fingerprint): (i64, String) = conn
        .query_row(&format!("{FINGERPRINT_SQL}calibre.books"), [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .map_err(fail("fingerprint"))?;
    let stored: Option<String> = conn
        .query_row(
            "SELECT fingerprint FROM main.books_fts_meta WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .ok();
    if stored.as_deref() == Some(fingerprint.as_str()) {
        return Ok(count);
    }
    conn.execute_batch(
        "DROP TABLE IF EXISTS books_fts;
         CREATE VIRTUAL TABLE books_fts USING fts5(title, authors, tags, series, publisher, tokenize='trigram');",
    )
    .map_err(fail("create books_fts"))?;
    conn.execute(INSERT_SQL, [])
        .map_err(fail("fill books_fts"))?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS books_fts_meta (id INTEGER PRIMARY KEY, fingerprint TEXT NOT NULL)",
    )
    .map_err(fail("create books_fts_meta"))?;
    conn.execute(
        "INSERT INTO books_fts_meta(id, fingerprint) VALUES (1, ?1) \
         ON CONFLICT(id) DO UPDATE SET fingerprint = excluded.fingerprint",
        [&fingerprint],
    )
    .map_err(fail("store fingerprint"))?;
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog(dir: &Path) -> std::path::PathBuf {
        let path = dir.join("metadata.db");
        Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT, last_modified TEXT);
                 CREATE TABLE authors (id INTEGER PRIMARY KEY, name TEXT);
                 CREATE TABLE books_authors_link (id INTEGER PRIMARY KEY, book INTEGER, author INTEGER);
                 CREATE TABLE tags (id INTEGER PRIMARY KEY, name TEXT);
                 CREATE TABLE books_tags_link (id INTEGER PRIMARY KEY, book INTEGER, tag INTEGER);
                 CREATE TABLE series (id INTEGER PRIMARY KEY, name TEXT);
                 CREATE TABLE books_series_link (id INTEGER PRIMARY KEY, book INTEGER, series INTEGER);
                 CREATE TABLE publishers (id INTEGER PRIMARY KEY, name TEXT);
                 CREATE TABLE books_publishers_link (id INTEGER PRIMARY KEY, book INTEGER, publisher INTEGER);
                 INSERT INTO books VALUES (1, 'Alpha Book', '2026-01-01 10:00:00+00:00'),
                                          (2, 'Beta Buku', '2026-01-02 10:00:00+00:00');
                 INSERT INTO authors VALUES (1, 'Pramoedya Ananta Toer'), (2, 'Tan Malaka');
                 INSERT INTO books_authors_link (book, author) VALUES (1, 1), (2, 2), (2, 1);
                 INSERT INTO tags VALUES (1, 'Sejarah');
                 INSERT INTO books_tags_link (book, tag) VALUES (1, 1);",
            )
            .unwrap();
        path
    }

    fn matches(app_db: &Path, term: &str) -> Vec<i64> {
        let conn = Connection::open(app_db).unwrap();
        let mut statement = conn
            .prepare("SELECT rowid FROM books_fts WHERE books_fts MATCH ?1 ORDER BY rowid")
            .unwrap();
        statement
            .query_map([term], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    #[test]
    fn builds_then_reuses_then_rebuilds_when_the_catalog_changes() {
        let dir = tempfile::tempdir().unwrap();
        let metadata = catalog(dir.path());
        let app_db = dir.path().join("app.db");
        Connection::open(&app_db)
            .unwrap()
            .execute_batch("CREATE TABLE settings (id INTEGER)")
            .unwrap();

        assert_eq!(ensure_fresh(&app_db, &metadata), Ok(2));
        let conn = Connection::open(&app_db).unwrap();
        let fingerprint: String = conn
            .query_row("SELECT fingerprint FROM books_fts_meta", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fingerprint, "2|2026-01-02 10:00:00+00:00");
        assert_eq!(matches(&app_db, "\"pramoedya\""), vec![1, 2]);
        assert_eq!(matches(&app_db, "\"sejarah\""), vec![1]);
        // trigram matching is case-insensitive, so the title (stored as is) and the lowered names both match
        assert_eq!(matches(&app_db, "\"beta\""), vec![2]);

        // A fresh index is left alone: tamper with a row and it survives the second call.
        conn.execute("DELETE FROM books_fts WHERE rowid = 1", [])
            .unwrap();
        drop(conn);
        assert_eq!(ensure_fresh(&app_db, &metadata), Ok(2));
        assert_eq!(matches(&app_db, "\"pramoedya\""), vec![2]);

        // A changed catalog is detected by the fingerprint and rebuilt.
        Connection::open(&metadata)
            .unwrap()
            .execute_batch(
                "INSERT INTO books VALUES (3, 'Gamma', '2026-02-01 00:00:00+00:00');
                 INSERT INTO books_authors_link (book, author) VALUES (3, 2);",
            )
            .unwrap();
        assert_eq!(ensure_fresh(&app_db, &metadata), Ok(3));
        assert_eq!(matches(&app_db, "\"pramoedya\""), vec![1, 2]);
        assert_eq!(matches(&app_db, "\"malaka\""), vec![2, 3]);
    }

    #[test]
    fn metadata_db_is_never_modified_and_a_missing_catalog_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let metadata = catalog(dir.path());
        let app_db = dir.path().join("app.db");
        Connection::open(&app_db).unwrap();
        let before = std::fs::read(&metadata).unwrap();
        ensure_fresh(&app_db, &metadata).unwrap();
        assert_eq!(std::fs::read(&metadata).unwrap(), before);
        assert!(ensure_fresh(&app_db, &dir.path().join("absent.db")).is_err());
    }

    #[test]
    fn read_only_uri_encodes_like_urllib_quote() {
        let uri = read_only_uri(Path::new("/a b/ü/metadata.db"));
        assert_eq!(uri, "file:/a%20b/%C3%BC/metadata.db?mode=ro");
    }
}
