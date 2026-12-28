//! Agent uploads stay outside the library until a separate administrator decision.
use crate::{authors, bookedit, fixity, settings::Settings};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Component, Path, PathBuf},
};
use tempfile::NamedTempFile;

pub const MAX_BYTES: usize = 180 * 1024 * 1024;
const MAX_PENDING_BYTES: i64 = 2 * 1024 * 1024 * 1024;

pub fn directory(db: &Path) -> PathBuf {
    db.with_file_name("agent-files")
}

pub fn pending(db: &Path, id: i64) -> PathBuf {
    directory(db).join(format!("{id}.pending"))
}

pub fn discard(db: &Path, id: i64) {
    if let Err(error) = fs::remove_file(pending(db, id))
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(id, %error, "cannot clean up staged replacement");
    }
}

fn target(
    conn: &Connection,
    settings: &Settings,
    book: i64,
    format: &str,
) -> Result<Option<PathBuf>> {
    let row: Option<(String, String)> = conn.query_row(
        "SELECT b.path, d.name FROM books b JOIN data d ON d.book=b.id WHERE b.id=?1 AND d.format=?2",
        params![book, format], |r| Ok((r.get(0)?, r.get(1)?)),
    ).optional()?;
    let Some((folder, name)) = row else {
        return Ok(None);
    };
    ensure!(
        !folder.is_empty()
            && Path::new(&folder)
                .components()
                .all(|c| matches!(c, Component::Normal(_)))
            && !name.is_empty()
            && !name.contains(['/', '\\']),
        "invalid catalogue path"
    );
    let root = settings.book_path().canonicalize()?;
    let Some(path) = fixity::find_file(&root, &folder, &name, format) else {
        return Ok(None);
    };
    ensure!(
        path.canonicalize()? == path,
        "linked book paths cannot be replaced"
    );
    Ok(Some(path))
}

fn scan(path: &Path, format: &str) -> Result<fixity::Scan> {
    fixity::scan_file(path, format, &|| false)?.context("scan interrupted")
}

#[derive(Debug)]
pub enum Refusal {
    Missing,
    Invalid,
    Identical,
    Full,
}
impl std::error::Error for Refusal {}
impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Missing => "Book or existing format not found",
            Self::Invalid => "Invalid replacement document",
            Self::Identical => "Replacement is identical to the current file",
            Self::Full => "Pending replacement storage is full",
        })
    }
}

pub fn stage(
    db: &Path,
    settings: &Settings,
    book: i64,
    format: &str,
    note: &str,
    file: NamedTempFile,
) -> Result<Value> {
    let conn = crate::settings::open_read_only(&settings.metadata_db())?;
    let path = target(&conn, settings, book, format)?.ok_or(Refusal::Missing)?;
    drop(conn);
    let new = scan(file.path(), format)?;
    if new.kind != "ok"
        || !match format {
            "PDF" => lopdf::Document::load(file.path())
                .is_ok_and(|doc| !doc.is_encrypted() && doc.page_iter().next().is_some()),
            "EPUB" => crate::meta::epub(file.path()).is_ok(),
            _ => false,
        }
    {
        return Err(Refusal::Invalid.into());
    }
    let old = scan(&path, format)?;
    if old.sha256 == new.sha256 {
        return Err(Refusal::Identical.into());
    }
    let changes = json!({"replacement": {"format": format, "size": new.size, "sha256": new.sha256,
        "previous_size": old.size, "previous_sha256": old.sha256}});
    file.as_file().sync_all()?;
    let mut app = crate::authdb::open(db)?;
    let tx = app.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let used: i64 = tx.query_row(
        "SELECT coalesce(sum(json_extract(changes,'$.replacement.size')),0)
        FROM agent_change WHERE status IN ('pending','applying')",
        [],
        |r| r.get(0),
    )?;
    if used + new.size > MAX_PENDING_BYTES {
        return Err(Refusal::Full.into());
    }
    let id = crate::agent_changes::insert(&tx, book, &changes, note)?;
    file.persist_noclobber(pending(db, id))?;
    if let Err(error) = tx.commit() {
        discard(db, id);
        return Err(error.into());
    }
    Ok(json!({"id": id, "book_id":book, "status":"pending", "changes":changes, "note":note}))
}

pub fn apply(
    db: &Path,
    settings: &Settings,
    id: i64,
    book: i64,
    replacement: &Value,
) -> Result<()> {
    let format = replacement["format"].as_str().context("missing format")?;
    ensure!(matches!(format, "PDF" | "EPUB"), "unsupported format");
    let mut conn = authors::open_library(&settings.metadata_db(), Some(bookedit::title_regex(db)))?;
    let path = target(&conn, settings, book, format)?.context("format no longer exists")?;
    let folder = path.parent().context("missing folder")?;
    // Copy across volumes before taking the catalogue write lock. Check the actual
    // bytes that will be renamed, not just the staging file.
    let temp = NamedTempFile::new_in(folder)?;
    fs::copy(pending(db, id), temp.path())?;
    temp.as_file()
        .set_permissions(path.metadata()?.permissions())?;
    temp.as_file().sync_all()?;
    let new = scan(temp.path(), format)?;
    ensure!(
        replacement["sha256"] == new.sha256 && replacement["size"] == new.size,
        "staged file changed"
    );
    let backup = NamedTempFile::new_in(directory(db))?;
    std::io::copy(&mut fs::File::open(&path)?, &mut backup.as_file())?;
    backup.as_file().sync_all()?;
    ensure!(
        replacement["previous_sha256"] == scan(backup.path(), format)?.sha256,
        "original changed since proposal"
    );
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    ensure!(
        target(&tx, settings, book, format)?.as_ref() == Some(&path),
        "book path changed"
    );
    let original = fixity::gate_replace(db, settings.book_path(), book, format, &path, &|| false)
        .map_err(anyhow::Error::msg)?;
    ensure!(
        replacement["previous_sha256"] == original,
        "original changed since proposal"
    );
    ensure!(
        tx.execute(
            "UPDATE data SET uncompressed_size=?3 WHERE book=?1 AND format=?2",
            params![book, format, new.size]
        )? == 1,
        "ambiguous format"
    );
    // Signed download versions use seconds, not fractional timestamps.
    tx.execute(
        "UPDATE books SET last_modified=CASE WHEN unixepoch(last_modified)>=unixepoch(?2)
        THEN datetime(last_modified,'+1 second') ELSE ?2 END WHERE id=?1",
        params![book, authors::now_stamp()],
    )?;
    tx.execute(
        "INSERT OR IGNORE INTO metadata_dirtied (book) VALUES (?1)",
        [book],
    )?;
    let saved = directory(db).join(format!("{id}.original.{}", format.to_lowercase()));
    backup.persist_noclobber(&saved)?;
    let rollback = folder.join(format!(".agent-{}", uuid::Uuid::new_v4()));
    fs::hard_link(&path, &rollback)?;
    if let Err(error) = temp.persist(&path) {
        fs::remove_file(rollback)?;
        return Err(error.into());
    }
    if let Err(error) = tx.commit() {
        fs::rename(rollback, &path)?;
        return Err(error.into());
    }
    if let Err(error) = fs::remove_file(&rollback) {
        tracing::warn!(id, %error, "cannot remove rollback link");
    }
    fixity::record_path(db, settings.book_path(), book, format, &path);
    crate::gallery::forget(db, book, Some(format));
    if let Some(luxir) = crate::luxir::Luxir::from_env()
        && let Ok(handle) = tokio::runtime::Handle::try_current()
        && let Err(error) = handle.block_on(luxir.delete_format(book, format))
    {
        tracing::warn!(
            book,
            format,
            ?error,
            "cannot invalidate replaced full-text format"
        );
    }
    Ok(())
}
