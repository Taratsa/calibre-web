//! The merge step of `/admin/books/bulk`: copy formats the kept book lacks, then delete each source only after its
//! format copies and metadata rows commit. Port of `_bulk_merge` in `cps/editbooks.py`.
//!
//! A source with a missing/unreadable format is left intact, and files already copied for that source are removed.
//! A source is deleted only after all its new files and `data` rows commit. If deletion is refused, the source remains
//! and the target keeps its copied formats, matching Flask's copy-then-delete order.

use crate::authors::open_library;
use crate::bookedit::title_regex;
use crate::books_delete;
use crate::filename::library_name;
use rusqlite::{OptionalExtension, params};
use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

pub struct Merged {
    pub target: i64,
    pub count: usize,
    pub errors: Vec<(String, String)>,
    pub sources: Vec<i64>,
}

#[derive(Debug)]
struct Format {
    format: String,
    size: i64,
    name: String,
}

fn book_formats(conn: &rusqlite::Connection, id: i64) -> rusqlite::Result<Vec<Format>> {
    let mut statement = conn
        .prepare("SELECT format, uncompressed_size, name FROM data WHERE book = ?1 ORDER BY id")?;
    let rows = statement.query_map([id], |row| {
        Ok(Format {
            format: row.get(0)?,
            size: row.get(1)?,
            name: row.get(2)?,
        })
    })?;
    rows.collect()
}

fn book_folder(library: &Path, stored_path: &str) -> Result<PathBuf, String> {
    if !library.is_dir() {
        return Err(format!("invalid library path: {}", library.display()));
    }
    if stored_path.contains('\\') {
        return Err(format!("invalid book path: {stored_path}"));
    }
    let components: Vec<_> = Path::new(stored_path).components().collect();
    if components.len() != 2
        || components
            .iter()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(format!("invalid book path: {stored_path}"));
    }
    let root = std::fs::canonicalize(library).map_err(|error| error.to_string())?;
    let mut folder = root;
    for component in components {
        let Component::Normal(name) = component else {
            unreachable!("validated above")
        };
        folder.push(name);
        let metadata = std::fs::symlink_metadata(&folder).map_err(|error| error.to_string())?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err(format!("book path is not a real directory: {stored_path}"));
        }
    }
    Ok(folder)
}

fn source_file(folder: &Path, name: &str, extension: &str) -> Result<PathBuf, String> {
    if extension.is_empty()
        || !extension.bytes().all(|byte| byte.is_ascii_alphanumeric())
        || Path::new(name).is_absolute()
        || name.contains('\\')
    {
        return Err(format!("invalid format filename: {name}.{extension}"));
    }
    let mut components = Path::new(name).components();
    if !matches!(components.next(), Some(Component::Normal(_))) || components.next().is_some() {
        return Err(format!("invalid format filename: {name}.{extension}"));
    }
    let path = folder.join(format!("{name}.{extension}"));
    let metadata = std::fs::symlink_metadata(&path).map_err(|error| error.to_string())?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(format!("format is not a regular file: {}", path.display()));
    }
    Ok(path)
}

fn copy_to(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut source = std::fs::File::open(from)?;
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Stage beside the destination, then atomically hard-link it into place. The link cannot overwrite a stale file,
    // and cleanup after a later metadata failure can only remove a file created by this merge.
    let temporary = to.with_file_name(format!(".taratsa-merge-{}.tmp", crate::random::hex(12)));
    let mut staging = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    let copied = std::io::copy(&mut source, &mut staging).map(|_| ());
    drop(staging);
    if let Err(error) = copied {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    if let Err(error) = std::fs::hard_link(&temporary, to) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    let _ = std::fs::remove_file(&temporary);
    Ok(())
}

fn target_book(conn: &rusqlite::Connection, id: i64) -> rusqlite::Result<(String, String, String)> {
    conn.query_row(
        "SELECT b.title, b.path, COALESCE((SELECT a.name FROM books_authors_link l JOIN authors a ON a.id = l.author \
         WHERE l.book = b.id ORDER BY l.id LIMIT 1), 'Unknown') FROM books b WHERE b.id = ?1",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
}

/// Where a merge runs and who asked for it.
pub struct Context<'a> {
    pub library: &'a Path,
    pub metadata_db: &'a Path,
    pub app_db: &'a Path,
    pub manticore: Option<&'a str>,
    pub unicode: bool,
    pub actor: i64,
    pub ip: &'a str,
}

/// Merge `sources` into `target`, preserving the per-source failure rule of Flask.
pub fn merge_books(cx: &Context, target: i64, sources: &[i64]) -> Result<Merged, String> {
    let Context {
        library,
        metadata_db,
        app_db,
        manticore,
        unicode,
        actor,
        ip,
    } = *cx;
    let mut conn =
        open_library(metadata_db, Some(title_regex(app_db))).map_err(|error| error.to_string())?;
    let (title, target_path, author) =
        target_book(&conn, target).map_err(|error| error.to_string())?;
    let safe_title =
        library_name(&title, 96, unicode).ok_or("target title has no valid filename")?;
    let safe_author =
        library_name(&author, 96, unicode).ok_or("target author has no valid filename")?;
    let file_stem = format!("{safe_title} - {safe_author}");
    let mut formats: BTreeSet<String> = book_formats(&conn, target)
        .map_err(|error| error.to_string())?
        .into_iter()
        .map(|format| format.format)
        .collect();
    let mut result = Merged {
        target,
        count: 0,
        errors: Vec::new(),
        sources: Vec::new(),
    };
    let target_folder = book_folder(library, &target_path)?;

    for source in sources.iter().copied().filter(|id| *id != target) {
        let source_data = book_formats(&conn, source).map_err(|error| error.to_string())?;
        let source_title: String = conn
            .query_row("SELECT title FROM books WHERE id = ?1", [source], |row| {
                row.get(0)
            })
            .optional()
            .map_err(|error| error.to_string())?
            .unwrap_or_else(|| format!("Book #{source}"));
        let source_path: Option<String> = conn
            .query_row("SELECT path FROM books WHERE id = ?1", [source], |row| {
                row.get(0)
            })
            .optional()
            .map_err(|error| error.to_string())?;
        let Some(source_path) = source_path else {
            result
                .errors
                .push((source_title, "book no longer exists".to_owned()));
            continue;
        };
        let source_folder = match book_folder(library, &source_path) {
            Ok(folder) => folder,
            Err(error) => {
                result.errors.push((source_title, error));
                continue;
            }
        };
        if source_folder == target_folder {
            result
                .errors
                .push((source_title, "source and target share a folder".to_owned()));
            continue;
        }
        let mut additions = Vec::new();
        let mut copied: Vec<PathBuf> = Vec::new();
        let mut formats_for_source = formats.clone();
        let mut failed = None;
        for format in source_data {
            if formats_for_source.contains(&format.format) {
                continue;
            }
            let ext = format.format.to_lowercase();
            let old = match source_file(&source_folder, &format.name, &ext) {
                Ok(path) => path,
                Err(error) => {
                    failed = Some(error);
                    break;
                }
            };
            let new = target_folder.join(format!("{file_stem}.{ext}"));
            if let Err(error) = copy_to(&old, &new) {
                failed = Some(error.to_string());
                break;
            }
            copied.push(new);
            additions.push((format.format.clone(), format.size, file_stem.clone()));
            formats_for_source.insert(format.format);
        }
        if let Some(error) = failed {
            for path in copied {
                let _ = std::fs::remove_file(path);
            }
            result.errors.push((source_title, error));
            continue;
        }
        let write = (|| -> rusqlite::Result<()> {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            for (format, size, name) in &additions {
                tx.execute(
                    "INSERT INTO data (book, format, uncompressed_size, name) VALUES (?1, ?2, ?3, ?4)",
                    params![target, format, size, name],
                )?;
            }
            tx.commit()
        })();
        if let Err(error) = write {
            for path in copied {
                let _ = std::fs::remove_file(path);
            }
            result.errors.push((source_title, error.to_string()));
            continue;
        }
        formats = formats_for_source;
        let deleted =
            books_delete::delete_books(library, metadata_db, app_db, manticore, &[source])
                .map_err(|error| error.to_string())?;
        if !deleted.deleted.contains(&source) {
            // The target now has the source's extra formats; the source remains, as requested in Flask's own comment.
            result.errors.extend(
                deleted
                    .lines
                    .into_iter()
                    .map(|(_, text)| (source_title.clone(), text)),
            );
            continue;
        }
        crate::authdb::audit_resource(
            app_db,
            actor,
            "merge",
            "book",
            Some(&target.to_string()),
            &format!("Merged book {source} into {target}"),
            ip,
        );
        result.sources.push(source);
        result.count += 1;
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn book_paths_must_be_two_real_directories_under_the_library() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("author/book")).unwrap();
        assert!(book_folder(dir.path(), "author/book").is_ok());
        for invalid in [
            "../outside/book",
            "author/../../outside",
            "author\\book",
            "/author/book",
        ] {
            assert!(book_folder(dir.path(), invalid).is_err(), "{invalid}");
        }
        std::fs::remove_dir_all(dir.path().join("author/book")).unwrap();
        std::fs::create_dir(dir.path().join("outside")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.path().join("outside"), dir.path().join("author/book"))
            .unwrap();
        #[cfg(unix)]
        assert!(book_folder(dir.path(), "author/book").is_err());
    }

    #[test]
    fn format_sources_are_confined_to_regular_files_in_the_book_folder() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("book");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("safe.epub"), b"source").unwrap();
        assert_eq!(
            source_file(&folder, "safe", "epub").unwrap(),
            folder.join("safe.epub")
        );
        for (name, ext) in [
            ("../outside", "epub"),
            ("/outside", "epub"),
            ("safe", "../pdf"),
            ("safe", ""),
        ] {
            assert!(source_file(&folder, name, ext).is_err());
        }
    }

    #[test]
    fn copy_does_not_overwrite_an_existing_target() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.epub");
        let target = dir.path().join("target.epub");
        std::fs::write(&source, b"new source").unwrap();
        std::fs::write(&target, b"keep existing").unwrap();
        assert_eq!(
            copy_to(&source, &target).unwrap_err().kind(),
            std::io::ErrorKind::AlreadyExists
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"keep existing");
    }
}
