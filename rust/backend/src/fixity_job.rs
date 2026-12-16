//! The fixity pass: hash every stored book file against its baseline in `fixity_file`.
//!
//! One pass reads files in this order: no baseline yet, then the longest since verified. `limit` caps the files per
//! run, so a cron line can verify a slice each night and the whole library over a few weeks. A pass only reads.
//!
//! A row that no longer matches is labelled by what else moved:
//! * `corrupt`: same size AND same mtime but different bytes, so nothing wrote the file (bit rot, a bad sector);
//! * `changed`: size or mtime moved, so something rewrote it (Calibre desktop, a restore, an editor action that did
//!   not rebaseline);
//! * `missing`: the `data` row has no file on disk.

use crate::AppState;
use crate::fixity::{self, Scan};
use crate::jobs::{Ctx, Job};
use rusqlite::{Connection, OpenFlags, params};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Only files without a baseline.
    New,
    /// New files first, then re-read the oldest verifications (up to `limit`).
    All,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Summary {
    pub files: usize,
    pub recorded: usize,
    pub verified: usize,
    pub changed: usize,
    pub corrupt: usize,
    /// Files the catalogue lists that are not on disk (or cannot be read).
    pub missing: usize,
    /// The subset of `missing` that HAD a baseline: a file that existed and is gone. A file never recorded (already
    /// absent at the first pass) is only `missing`, which a backup tolerates; a lost one is not, because a mirroring
    /// backup would propagate the deletion.
    pub lost: usize,
    pub bad_kind: usize,
    pub bytes: u64,
    /// Results that could not be written to `app.db` (another writer held the lock past the busy timeout). Those rows
    /// keep their old `verified_at`, so the next pass reads them first; one lock must not abort a 30,000-file pass.
    pub unverified: usize,
}

impl Summary {
    pub fn describe(&self) -> String {
        format!(
            "{} read ({:.1} GB): {} new baselines, {} verified unchanged, {} changed, {} corrupt, {} missing ({} of them lost since a baseline), {} with a structural problem, {} results not saved (database busy; read again next pass)",
            self.files,
            self.bytes as f64 / (1024.0 * 1024.0 * 1024.0),
            self.recorded,
            self.verified,
            self.changed,
            self.corrupt,
            self.missing,
            self.lost,
            self.bad_kind,
            self.unverified
        )
    }
}

/// Record one result without letting a busy database abort the whole pass: the row keeps its previous `verified_at`,
/// so the next pass reads this file first. Damage counts (`corrupt`, `changed`) are already in the summary.
fn persist<E: std::fmt::Display>(result: Result<(), E>, summary: &mut Summary, book: i64) {
    if let Err(error) = result {
        tracing::warn!(book, %error, "could not record the checksum result");
        summary.unverified += 1;
    }
}

struct Entry {
    book: i64,
    format: String,
    folder: String,
    name: String,
}

fn load_entries(metadata_db: &Path) -> Result<Vec<Entry>, String> {
    let conn = Connection::open_with_flags(
        metadata_db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| error.to_string())?;
    let mut statement = conn
        .prepare(
            "SELECT b.id, upper(d.format), b.path, d.name FROM data d JOIN books b ON b.id = d.book ORDER BY b.id, d.format",
        )
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map([], |row| {
            Ok(Entry {
                book: row.get(0)?,
                format: row.get(1)?,
                folder: row.get(2)?,
                name: row.get(3)?,
            })
        })
        .map_err(|error| error.to_string())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())
}

/// `(sha256, size, mtime_ns, verified_at)` of one baseline.
type Baseline = (String, i64, i64, String);

fn load_baselines(conn: &Connection) -> rusqlite::Result<HashMap<(i64, String), Baseline>> {
    let mut statement = conn
        .prepare("SELECT book_id, format, sha256, size, mtime_ns, verified_at FROM fixity_file")?;
    let rows = statement.query_map([], |row| {
        Ok((
            (row.get::<_, i64>(0)?, row.get::<_, String>(1)?),
            (row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?),
        ))
    })?;
    rows.collect()
}

fn mark(
    conn: &Connection,
    book: i64,
    format: &str,
    status: &str,
    observed: Option<&str>,
    kind: Option<&str>,
    rel_path: Option<&str>,
) -> rusqlite::Result<()> {
    // `rel_path` follows folder renames (an author or title edit moves the folder), so the manifest stays checkable.
    conn.execute(
        "UPDATE fixity_file SET status = ?3, observed_sha256 = ?4, verified_at = ?5, kind = COALESCE(?6, kind),
                rel_path = COALESCE(?7, rel_path)
         WHERE book_id = ?1 AND format = ?2",
        params![
            book,
            format,
            status,
            observed,
            chrono::Utc::now().to_rfc3339(),
            kind,
            rel_path
        ],
    )?;
    Ok(())
}

pub fn verify_library(
    app_db: &Path,
    metadata_db: &Path,
    library: &Path,
    mode: Mode,
    limit: usize,
    progress: &mut dyn FnMut(f64, &str),
    cancelled: &dyn Fn() -> bool,
) -> Result<Summary, String> {
    let entries = load_entries(metadata_db)?;
    let conn = fixity::open(app_db).map_err(|error| error.to_string())?;
    let baselines = load_baselines(&conn).map_err(|error| error.to_string())?;
    let mut summary = Summary::default();
    // Orphans: a baseline whose `data` row is gone (the delete paths clean up, an external Calibre delete does not).
    let live: std::collections::HashSet<(i64, String)> = entries
        .iter()
        .map(|entry| (entry.book, entry.format.clone()))
        .collect();
    for key in baselines.keys().filter(|key| !live.contains(*key)) {
        let _ = conn.execute(
            "DELETE FROM fixity_file WHERE book_id = ?1 AND format = ?2",
            params![key.0, key.1],
        );
    }
    let mut queue: Vec<&Entry> = entries.iter().collect();
    queue.sort_by(|a, b| {
        let key = |entry: &Entry| {
            baselines
                .get(&(entry.book, entry.format.clone()))
                .map(|baseline| baseline.3.clone())
                .unwrap_or_default()
        };
        key(a).cmp(&key(b))
    });
    if mode == Mode::New {
        queue.retain(|entry| !baselines.contains_key(&(entry.book, entry.format.clone())));
    }
    if limit > 0 {
        queue.truncate(limit);
    }
    let total = queue.len();
    let started = Instant::now();
    for (index, entry) in queue.into_iter().enumerate() {
        if cancelled() {
            break;
        }
        progress(
            index as f64 / total.max(1) as f64,
            &format!(
                "Checksum {}/{total}: book {} {} ({:.0} s)",
                index + 1,
                entry.book,
                entry.format,
                started.elapsed().as_secs_f64()
            ),
        );
        let key = (entry.book, entry.format.clone());
        let baseline = baselines.get(&key);
        let Some(path) = fixity::find_file(library, &entry.folder, &entry.name, &entry.format)
        else {
            summary.missing += 1;
            if baseline.is_some() {
                summary.lost += 1;
                let _ = mark(
                    &conn,
                    entry.book,
                    &entry.format,
                    "missing",
                    None,
                    None,
                    None,
                );
            }
            continue;
        };
        let scan: Scan = match fixity::scan_file(&path, &entry.format.to_lowercase(), cancelled) {
            Ok(Some(scan)) => scan,
            Ok(None) => break,
            Err(error) => {
                tracing::warn!(book = entry.book, path = %path.display(), %error, "cannot read file for checksum");
                summary.missing += 1;
                summary.lost += usize::from(baseline.is_some());
                continue;
            }
        };
        summary.files += 1;
        summary.bytes += u64::try_from(scan.size).unwrap_or(0);
        if scan.kind != "ok" {
            summary.bad_kind += 1;
        }
        let relative = path
            .strip_prefix(library)
            .unwrap_or(&path)
            .to_string_lossy()
            .into_owned();
        match baseline {
            None => {
                let result =
                    fixity::upsert_baseline(&conn, entry.book, &entry.format, &relative, &scan);
                persist(result, &mut summary, entry.book);
                summary.recorded += 1;
            }
            Some((hash, _, _, _)) if *hash == scan.sha256 => {
                let result = mark(
                    &conn,
                    entry.book,
                    &entry.format,
                    "ok",
                    None,
                    Some(scan.kind),
                    Some(&relative),
                );
                persist(result, &mut summary, entry.book);
                summary.verified += 1;
            }
            Some((_, size, mtime, _)) => {
                let untouched = *size == scan.size && *mtime == scan.mtime_ns;
                let status = if untouched { "corrupt" } else { "changed" };
                if untouched {
                    summary.corrupt += 1;
                } else {
                    summary.changed += 1;
                }
                let result = mark(
                    &conn,
                    entry.book,
                    &entry.format,
                    status,
                    Some(&scan.sha256),
                    Some(scan.kind),
                    Some(&relative),
                );
                persist(result, &mut summary, entry.book);
            }
        }
    }
    progress(1.0, "Checksum pass finished");
    Ok(summary)
}

pub struct FixityVerify {
    pub app_db: PathBuf,
    pub metadata_db: PathBuf,
    pub library: PathBuf,
    pub mode: Mode,
    pub limit: usize,
}

impl FixityVerify {
    pub fn from_state(
        state: &AppState,
        settings: &crate::settings::Settings,
        mode: Mode,
        limit: usize,
    ) -> Self {
        Self {
            app_db: state.app_db.clone(),
            metadata_db: settings.metadata_db(),
            library: settings.book_path().to_path_buf(),
            mode,
            limit,
        }
    }
}

impl Job for FixityVerify {
    fn name(&self) -> String {
        "Checksum Verification".to_owned()
    }

    fn cancellable(&self) -> bool {
        true
    }

    fn run(self: Box<Self>, ctx: &Ctx) -> Result<(), String> {
        let summary = verify_library(
            &self.app_db,
            &self.metadata_db,
            &self.library,
            self.mode,
            self.limit,
            &mut |fraction, message| {
                ctx.progress(fraction);
                ctx.message(message.to_owned());
            },
            &|| ctx.cancelled(),
        )?;
        ctx.message(summary.describe());
        if summary.corrupt > 0 {
            return Err(format!(
                "{} file(s) changed with the same size and mtime: possible corruption. {}",
                summary.corrupt,
                summary.describe()
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        _dir: tempfile::TempDir,
        app: PathBuf,
        metadata: PathBuf,
        library: PathBuf,
    }

    fn pdf_bytes(tag: &str) -> Vec<u8> {
        format!("%PDF-1.4\n{tag}\n%%EOF\n").into_bytes()
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let metadata = dir.path().join("metadata.db");
        let app = dir.path().join("app.db");
        let library = dir.path().join("library");
        {
            let conn = Connection::open(&metadata).unwrap();
            conn.execute_batch(
                "CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT, path TEXT);
                 CREATE TABLE data (book INTEGER, format TEXT, uncompressed_size INTEGER, name TEXT);
                 INSERT INTO books VALUES (1, 'A', 'x/A (1)'), (2, 'B', 'x/B (2)'), (3, 'C', 'x/C (3)');
                 INSERT INTO data VALUES (1, 'PDF', 0, 'A'), (2, 'PDF', 0, 'B'), (3, 'PDF', 0, 'C');",
            )
            .unwrap();
        }
        Connection::open(&app).unwrap();
        for (folder, name, body) in [
            ("x/A (1)", "A.pdf", pdf_bytes("a")),
            ("x/B (2)", "B.pdf", pdf_bytes("b")),
        ] {
            std::fs::create_dir_all(library.join(folder)).unwrap();
            std::fs::write(library.join(folder).join(name), body).unwrap();
        }
        Fixture {
            _dir: dir,
            app,
            metadata,
            library,
        }
    }

    fn run(f: &Fixture, mode: Mode) -> Summary {
        verify_library(
            &f.app,
            &f.metadata,
            &f.library,
            mode,
            0,
            &mut |_, _| {},
            &|| false,
        )
        .unwrap()
    }

    #[test]
    fn a_first_pass_records_and_a_second_verifies() {
        let f = fixture();
        let first = run(&f, Mode::All);
        assert_eq!((first.recorded, first.verified, first.missing), (2, 0, 1));
        // Book 3 never had a file: missing, but not "lost", so it must not block a backup.
        assert_eq!(first.lost, 0);
        let second = run(&f, Mode::All);
        assert_eq!((second.recorded, second.verified), (0, 2));
        let manifest = fixity::manifest(&f.app).unwrap();
        assert_eq!(manifest.lines().count(), 2);
        assert!(manifest.contains("x/A (1)/A.pdf"));
    }

    #[test]
    fn same_size_and_mtime_with_other_bytes_is_corruption_and_a_rewrite_is_a_change() {
        let f = fixture();
        run(&f, Mode::All);
        let file = f.library.join("x/A (1)/A.pdf");
        // Flip a byte but restore the mtime: nothing "wrote" it as far as the file system says.
        let before = std::fs::metadata(&file).unwrap().modified().unwrap();
        let mut bytes = std::fs::read(&file).unwrap();
        bytes[9] ^= 0x01;
        std::fs::write(&file, &bytes).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(before)
            .unwrap();
        // A different size is a rewrite.
        std::fs::write(f.library.join("x/B (2)/B.pdf"), pdf_bytes("longer content")).unwrap();
        let summary = run(&f, Mode::All);
        assert_eq!((summary.corrupt, summary.changed), (1, 1));
        let conn = fixity::open(&f.app).unwrap();
        let status = |book| {
            fixity::record_of(&conn, book, "PDF")
                .unwrap()
                .unwrap()
                .status
        };
        assert_eq!(status(1), "corrupt");
        assert_eq!(status(2), "changed");
        assert!(
            fixity::record_of(&conn, 1, "PDF")
                .unwrap()
                .unwrap()
                .observed_sha256
                .is_some()
        );
    }

    #[test]
    fn a_file_that_vanishes_after_its_baseline_is_lost_but_one_never_recorded_is_not() {
        let f = fixture();
        run(&f, Mode::All);
        std::fs::remove_file(f.library.join("x/A (1)/A.pdf")).unwrap();
        let second = run(&f, Mode::All);
        assert_eq!((second.missing, second.lost, second.verified), (2, 1, 1));
        let conn = fixity::open(&f.app).unwrap();
        assert_eq!(
            fixity::record_of(&conn, 1, "PDF").unwrap().unwrap().status,
            "missing"
        );
    }

    #[test]
    fn a_truncated_pdf_and_a_wrong_type_are_labelled_without_failing_the_pass() {
        let f = fixture();
        std::fs::write(f.library.join("x/A (1)/A.pdf"), b"%PDF-1.4\nno trailer").unwrap();
        std::fs::write(
            f.library.join("x/B (2)/B.pdf"),
            b"ID3\x04 an mp3 saved as pdf",
        )
        .unwrap();
        let summary = run(&f, Mode::All);
        assert_eq!(summary.bad_kind, 2);
        let conn = fixity::open(&f.app).unwrap();
        assert_eq!(
            fixity::record_of(&conn, 1, "PDF").unwrap().unwrap().kind,
            "truncated"
        );
        assert_eq!(
            fixity::record_of(&conn, 2, "PDF").unwrap().unwrap().kind,
            "wrong-type"
        );
    }

    #[test]
    fn new_mode_skips_files_that_already_have_a_baseline_and_limit_caps_the_pass() {
        let f = fixture();
        let one = verify_library(
            &f.app,
            &f.metadata,
            &f.library,
            Mode::All,
            1,
            &mut |_, _| {},
            &|| false,
        )
        .unwrap();
        assert_eq!(one.recorded, 1);
        let new = run(&f, Mode::New);
        assert_eq!((new.recorded, new.verified), (1, 0));
    }

    #[test]
    fn a_replace_needs_an_intact_original_and_keeps_it() {
        let f = fixture();
        let file = f.library.join("x/A (1)/A.pdf");
        let stop = || false;
        let hash = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(
            std::fs::read(&file).unwrap(),
        ));
        // The original is copied aside and verified; a second call reuses it.
        let kept_dir = f.library.join("kept");
        let kept = fixity::preserve_original(&file, &kept_dir, &hash, "PDF", &stop).unwrap();
        assert_eq!(
            kept.file_name().unwrap().to_string_lossy(),
            format!("{hash}.pdf")
        );
        assert_eq!(std::fs::read(&kept).unwrap(), std::fs::read(&file).unwrap());
        assert_eq!(
            fixity::preserve_original(&file, &kept_dir, &hash, "PDF", &stop).unwrap(),
            kept
        );
        // A source that is not the hashed bytes keeps nothing and leaves no partial file.
        let other = f.library.join("x/B (2)/B.pdf");
        let error = fixity::preserve_original(&other, &kept_dir, &"0".repeat(64), "PDF", &stop)
            .unwrap_err();
        assert!(error.contains("changed while"), "{error}");
        assert_eq!(std::fs::read_dir(&kept_dir).unwrap().count(), 1);
        assert_eq!(
            fixity::gate_replace(&f.app, &f.library, 1, "PDF", &file, &stop).unwrap(),
            hash
        );
        std::fs::write(&file, pdf_bytes("tampered")).unwrap();
        let error = fixity::gate_replace(&f.app, &f.library, 1, "PDF", &file, &stop).unwrap_err();
        assert!(
            error.contains("differs from its recorded checksum"),
            "{error}"
        );
    }

    #[test]
    fn rebaselining_keeps_the_previous_hash() {
        let f = fixture();
        run(&f, Mode::All);
        let file = f.library.join("x/A (1)/A.pdf");
        let conn = fixity::open(&f.app).unwrap();
        let old = fixity::record_of(&conn, 1, "PDF").unwrap().unwrap().sha256;
        std::fs::write(&file, pdf_bytes("new")).unwrap();
        fixity::record_path(&f.app, &f.library, 1, "PDF", &file);
        let after: (String, Option<String>) = conn
            .query_row(
                "SELECT sha256, previous_sha256 FROM fixity_file WHERE book_id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_ne!(after.0, old);
        assert_eq!(after.1.as_deref(), Some(old.as_str()));
    }
}
