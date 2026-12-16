//! Fixity: a SHA-256 for every stored book file, kept in `app.db` (`fixity_file`), so silent corruption, a swapped file
//! or a wrong-type upload is found instead of discovered years later (NDSA Levels, Integrity; DPC RAM H and I).
//!
//! The table is Rust's. It never touches `library/`: files are only read. A record is the BASELINE for a file; a later
//! pass that reads different bytes marks the row `changed` and keeps the baseline, so an operator decides whether the
//! file or the record is right (`accept`). Code that changes a file on purpose (upload, format replace, PDF compression)
//! rebaselines through [`record_path`], which keeps the old hash in `previous_sha256`.
//!
//! `kind` is a cheap structural check done in the same read: the magic bytes match the extension (reusing the upload
//! check), a PDF ends with `%%EOF` (a truncated copy does not), an EPUB opens as a zip with `META-INF/container.xml`.

use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};

const CHUNK: usize = 1 << 20;
const HEAD_BYTES: usize = 4096;
const TAIL_BYTES: usize = 1024;

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS fixity_file (
    book_id INTEGER NOT NULL,
    format TEXT NOT NULL,
    rel_path TEXT NOT NULL,
    sha256 TEXT NOT NULL,
    size INTEGER NOT NULL,
    mtime_ns INTEGER NOT NULL,
    recorded_at TEXT NOT NULL,
    verified_at TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'ok',
    observed_sha256 TEXT,
    kind TEXT NOT NULL DEFAULT 'ok',
    previous_sha256 TEXT,
    PRIMARY KEY (book_id, format)
);
CREATE INDEX IF NOT EXISTS ix_fixity_verified ON fixity_file (verified_at);";

/// What one read of a file found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scan {
    pub sha256: String,
    pub size: i64,
    pub mtime_ns: i64,
    /// `ok`, `empty`, `wrong-type`, `truncated` or `bad-zip`.
    pub kind: &'static str,
}

/// A stored baseline.
#[derive(Debug, Clone)]
pub struct Record {
    pub rel_path: String,
    pub sha256: String,
    pub size: i64,
    pub verified_at: String,
    pub status: String,
    pub observed_sha256: Option<String>,
    pub kind: String,
}

pub fn open(app_db: &Path) -> rusqlite::Result<Connection> {
    let conn = crate::authdb::open(app_db)?;
    // One autocommit write per file: with the default FULL every one fsyncs, which on this loaded host costs more than
    // reading the file. app.db is WAL, where NORMAL can only lose the last few records on power loss; the next pass
    // writes them again, and nothing else is stored through this connection.
    conn.execute_batch("PRAGMA synchronous=NORMAL")?;
    conn.execute_batch(SCHEMA)?;
    Ok(conn)
}

fn mtime_ns(metadata: &std::fs::Metadata) -> i64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|duration| i64::try_from(duration.as_nanos()).ok())
        .unwrap_or(0)
}

/// The stored file of a `data` row: exact name first, then a case-insensitive match in the same folder (a few library
/// folders differ from `data.name` by case).
pub fn find_file(library: &Path, folder: &str, name: &str, format: &str) -> Option<PathBuf> {
    let directory = library.join(folder);
    let wanted = format!("{name}.{}", format.to_lowercase());
    let direct = directory.join(&wanted);
    if direct.is_file() {
        return Some(direct);
    }
    let wanted = wanted.to_lowercase();
    std::fs::read_dir(&directory)
        .ok()?
        .flatten()
        .find_map(|entry| {
            (entry.file_name().to_string_lossy().to_lowercase() == wanted
                && entry.file_type().is_ok_and(|kind| kind.is_file()))
            .then(|| entry.path())
        })
}

fn epub_opens(path: &Path) -> bool {
    std::fs::File::open(path)
        .ok()
        .and_then(|file| zip::ZipArchive::new(file).ok())
        .is_some_and(|mut archive| archive.by_name("META-INF/container.xml").is_ok())
}

fn classify(extension: &str, head: &[u8], tail: &[u8], size: u64, path: &Path) -> &'static str {
    if size == 0 {
        return "empty";
    }
    match extension {
        "pdf" => {
            if !crate::upload_admin::content_matches("pdf", head) {
                "wrong-type"
            } else if !tail.windows(5).any(|window| window == b"%%EOF") {
                "truncated"
            } else {
                "ok"
            }
        }
        "epub" | "kepub" => {
            if !crate::upload_admin::content_matches("epub", head) {
                "wrong-type"
            } else if !epub_opens(path) {
                "bad-zip"
            } else {
                "ok"
            }
        }
        _ => "ok",
    }
}

/// Read `path` once: SHA-256, size and the structural check. `None` when `cancelled` fired mid-read.
pub fn scan_file(
    path: &Path,
    extension: &str,
    cancelled: &dyn Fn() -> bool,
) -> std::io::Result<Option<Scan>> {
    let mut file = std::fs::File::open(path)?;
    let mtime = file.metadata().map(|m| mtime_ns(&m)).unwrap_or(0);
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; CHUNK];
    let (mut head, mut tail) = (
        Vec::with_capacity(HEAD_BYTES),
        Vec::with_capacity(TAIL_BYTES * 2),
    );
    let mut size: u64 = 0;
    loop {
        if cancelled() {
            return Ok(None);
        }
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        let chunk = &buffer[..read];
        hasher.update(chunk);
        if head.len() < HEAD_BYTES {
            let take = (HEAD_BYTES - head.len()).min(read);
            head.extend_from_slice(&chunk[..take]);
        }
        if read >= TAIL_BYTES {
            tail.clear();
            tail.extend_from_slice(&chunk[read - TAIL_BYTES..]);
        } else {
            tail.extend_from_slice(chunk);
            if tail.len() > TAIL_BYTES {
                tail.drain(..tail.len() - TAIL_BYTES);
            }
        }
        size += read as u64;
    }
    let extension = extension.to_lowercase();
    Ok(Some(Scan {
        sha256: hex::encode(hasher.finalize()),
        size: i64::try_from(size).unwrap_or(i64::MAX),
        mtime_ns: mtime,
        kind: classify(&extension, &head, &tail, size, path),
    }))
}

pub fn record_of(conn: &Connection, book: i64, format: &str) -> rusqlite::Result<Option<Record>> {
    conn.query_row(
        "SELECT rel_path, sha256, size, verified_at, status, observed_sha256, kind
         FROM fixity_file WHERE book_id = ?1 AND format = ?2",
        params![book, format.to_uppercase()],
        |row| {
            Ok(Record {
                rel_path: row.get(0)?,
                sha256: row.get(1)?,
                size: row.get(2)?,
                verified_at: row.get(3)?,
                status: row.get(4)?,
                observed_sha256: row.get(5)?,
                kind: row.get(6)?,
            })
        },
    )
    .optional()
}

/// Make `scan` the baseline of `(book, format)`. A different hash moves the old one to `previous_sha256`.
pub fn upsert_baseline(
    conn: &Connection,
    book: i64,
    format: &str,
    rel_path: &str,
    scan: &Scan,
) -> rusqlite::Result<()> {
    let now = chrono::Utc::now().to_rfc3339();
    conn.execute(
        "INSERT INTO fixity_file (book_id, format, rel_path, sha256, size, mtime_ns, recorded_at, verified_at, status, kind)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, 'ok', ?8)
         ON CONFLICT(book_id, format) DO UPDATE SET
            previous_sha256 = CASE WHEN fixity_file.sha256 <> excluded.sha256
                                   THEN fixity_file.sha256 ELSE fixity_file.previous_sha256 END,
            recorded_at = CASE WHEN fixity_file.sha256 <> excluded.sha256
                               THEN excluded.recorded_at ELSE fixity_file.recorded_at END,
            rel_path = excluded.rel_path, sha256 = excluded.sha256, size = excluded.size,
            mtime_ns = excluded.mtime_ns, verified_at = excluded.verified_at,
            status = 'ok', observed_sha256 = NULL, kind = excluded.kind",
        params![
            book,
            format.to_uppercase(),
            rel_path,
            scan.sha256,
            scan.size,
            scan.mtime_ns,
            now,
            scan.kind
        ],
    )?;
    Ok(())
}

/// Hash `path` and make it the baseline. For code that wrote or replaced the file on purpose. Best effort: the book is
/// already stored, so a failure is logged and the next verification pass records the file instead.
pub fn record_path(app_db: &Path, library: &Path, book: i64, format: &str, path: &Path) {
    let outcome = (|| -> Result<(), String> {
        let scan = scan_file(path, &format.to_lowercase(), &|| false)
            .map_err(|error| error.to_string())?
            .ok_or("cancelled")?;
        let relative = path.strip_prefix(library).unwrap_or(path);
        let conn = open(app_db).map_err(|error| error.to_string())?;
        upsert_baseline(&conn, book, format, &relative.to_string_lossy(), &scan)
            .map_err(|error| error.to_string())
    })();
    if let Err(error) = outcome {
        tracing::warn!(book, format, %error, "cannot record the checksum of a stored file");
    }
}

/// Drop the baselines of a deleted book (`format = None`) or of one deleted format.
pub fn forget(app_db: &Path, book: i64, format: Option<&str>) {
    let result = open(app_db).and_then(|conn| match format {
        Some(format) => conn.execute(
            "DELETE FROM fixity_file WHERE book_id = ?1 AND format = ?2",
            params![book, format.to_uppercase()],
        ),
        None => conn.execute("DELETE FROM fixity_file WHERE book_id = ?1", [book]),
    });
    if let Err(error) = result {
        tracing::warn!(book, %error, "cannot drop checksum records of a deleted book");
    }
}

/// `sha256sum`-format lines (`<hash>  <path relative to the library>`) for every baseline, so
/// `cd library && sha256sum -c manifest` verifies a restored copy without this program.
pub fn manifest(app_db: &Path) -> rusqlite::Result<String> {
    let conn = open(app_db)?;
    let mut statement =
        conn.prepare("SELECT sha256, rel_path FROM fixity_file ORDER BY rel_path")?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut out = String::new();
    for row in rows {
        let (hash, path) = row?;
        out.push_str(&format!("{hash}  {path}\n"));
    }
    Ok(out)
}

/// Where the backup script records what it has verified in the off-host copy (`sha256sum` format). Only shown on
/// `/admin/fixity`; nothing is gated on it.
pub fn confirmed_path(app_db: &Path) -> PathBuf {
    std::env::var_os("BACKUP_CONFIRMED_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            app_db
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join("backup")
                .join("confirmed.sha256")
        })
}

/// The hashes the off-host backup has been verified to hold.
pub fn confirmed_hashes(path: &Path) -> HashSet<String> {
    std::fs::read_to_string(path)
        .map(|text| {
            text.lines()
                .filter_map(|line| line.split_whitespace().next())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Keep a verified copy of `source` under `directory` as `<sha256>.<extension>` before the library file is changed, and
/// return its path. The copy is a real copy, not a link: the data directory and the library are separate mounts. It is
/// hashed while it is written and compared with `expected_sha256`, so a source that changed after the gate, or a short
/// write on a full disk, aborts before anything in the library is touched. A copy already kept under that name is
/// reused (the same original compressed twice). Nothing here ever deletes a kept original.
pub fn preserve_original(
    source: &Path,
    directory: &Path,
    expected_sha256: &str,
    extension: &str,
    cancelled: &dyn Fn() -> bool,
) -> Result<PathBuf, String> {
    use std::io::Write;
    std::fs::create_dir_all(directory)
        .map_err(|error| format!("cannot create {}: {error}", directory.display()))?;
    let target = directory.join(format!("{expected_sha256}.{}", extension.to_lowercase()));
    let source_size = std::fs::metadata(source)
        .map_err(|error| format!("cannot read {}: {error}", source.display()))?
        .len();
    if std::fs::metadata(&target).is_ok_and(|kept| kept.len() == source_size) {
        return Ok(target);
    }
    let partial = directory.join(format!(".{expected_sha256}.part"));
    let copy = || -> Result<(), String> {
        let mut input = std::fs::File::open(source)
            .map_err(|error| format!("cannot read {}: {error}", source.display()))?;
        let mut output = std::fs::File::create(&partial)
            .map_err(|error| format!("cannot write {}: {error}", partial.display()))?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0u8; CHUNK];
        let mut written: u64 = 0;
        loop {
            if cancelled() {
                return Err("cancelled".to_owned());
            }
            let read = input.read(&mut buffer).map_err(|error| error.to_string())?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
            output
                .write_all(&buffer[..read])
                .map_err(|error| format!("cannot keep the original (disk full?): {error}"))?;
            written += read as u64;
        }
        output
            .sync_all()
            .map_err(|error| format!("cannot keep the original: {error}"))?;
        if written != source_size || hex::encode(hasher.finalize()) != expected_sha256 {
            return Err(
                "the original changed while it was being kept; nothing was replaced".to_owned(),
            );
        }
        std::fs::rename(&partial, &target).map_err(|error| error.to_string())
    };
    let outcome = copy();
    if outcome.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    outcome.map(|()| target)
}

/// A file may only be replaced when its bytes are intact (equal to the baseline). Returns the hash of the original,
/// which the caller then keeps with [`preserve_original`]: a replacement never destroys the original, so no off-host
/// backup is required for it.
pub fn gate_replace(
    app_db: &Path,
    library: &Path,
    book: i64,
    format: &str,
    path: &Path,
    cancelled: &dyn Fn() -> bool,
) -> Result<String, String> {
    let scan = scan_file(path, &format.to_lowercase(), cancelled)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?
        .ok_or("cancelled")?;
    let conn = open(app_db).map_err(|error| error.to_string())?;
    match record_of(&conn, book, format).map_err(|error| error.to_string())? {
        Some(record) if record.sha256 != scan.sha256 => {
            return Err(format!(
                "the file differs from its recorded checksum ({} recorded, {} now); resolve it at /admin/fixity before replacing",
                &record.sha256[..12],
                &scan.sha256[..12]
            ));
        }
        Some(_) => {}
        None => {
            let relative = path.strip_prefix(library).unwrap_or(path);
            upsert_baseline(&conn, book, format, &relative.to_string_lossy(), &scan)
                .map_err(|error| error.to_string())?;
        }
    }
    Ok(scan.sha256)
}
