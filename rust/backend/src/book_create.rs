//! Creating a book from one uploaded PDF or EPUB: the metadata, ONE transaction over `metadata.db`, the folder, the file
//! and the cover. Port of `file_handling_on_upload` + `create_book_on_upload` + `update_dir_structure` from
//! `cps/editbooks.py`; shared by the upload bot (`webhook_upload`) and the Upload button (`upload_admin`).
//!
//! The folder, file and cover are written inside the transaction and removed again when the commit fails, so a failed
//! upload never leaves a half-made book. The comment is stored as uploaded (Flask sanitises it with nh3 at write time;
//! the book page sanitises on render) and the duplicate index is only marked pending (the debounced scan belongs to
//! Flask's worker until the queue is ported).

use crate::bookedit::title_regex;
use crate::meta::{self, UNKNOWN_AUTHOR};
use crate::{authors, filename, settings};
use rusqlite::{OptionalExtension, params};
use std::path::Path;

/// The categories of an uploaded file: the metadata's tag string split on `,` and `;`, as the book editor does.
pub(crate) fn tag_names(tags: &str) -> Vec<String> {
    tags.split([',', ';'])
        .map(|tag| filename::strip_whitespaces(tag).to_owned())
        .filter(|tag| !tag.is_empty())
        .collect()
}

/// `prepare_authors`: `&` separates, `,` is stored as `|`, duplicates dropped (whitespace collapsed), empty means
/// Unknown. `file_handling` keeps the first author's STORED form for the folder name.
pub(crate) fn author_names(author: &str, unknown: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for part in author.split('&') {
        let name = filename::strip_whitespaces(part).replace(',', "|");
        let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
        if !out.contains(&name) {
            out.push(name);
        }
    }
    if out == [String::new()] || out.is_empty() {
        return vec![unknown.to_owned()];
    }
    out
}

pub(crate) struct Created {
    pub(crate) book_id: i64,
    pub(crate) title: String,
    pub(crate) author: String,
    pub(crate) description: String,
    /// What the metadata reader found, for the upload response.
    pub(crate) meta: meta::Meta,
}

/// Create the book, its folder, its file and its cover. `temporary` is the uploaded file on disk.
pub(crate) fn create_book(
    settings: &settings::Settings,
    app_db: &Path,
    locale: &str,
    temporary: &Path,
    extension: &str,
    stem: &str,
    assets_dir: &Path,
) -> Result<Created, String> {
    // `uploader.process`: PDF and EPUB/KEPUB have readers; every other format keeps `default_meta` (the file name is the
    // title, the author is Unknown), exactly as Flask does for the formats whose optional readers are not installed.
    let parsed = match extension {
        "pdf" => meta::pdf(temporary),
        "epub" | "kepub" => meta::epub(temporary),
        _ => Ok(meta::Meta::default()),
    }
    .map_err(|error| format!("cannot read the file: {error}"))?;
    let unknown = if locale.starts_with("id") {
        "Tidak diketahui"
    } else {
        UNKNOWN_AUTHOR
    };
    let title = {
        let title = filename::strip_whitespaces(&parsed.title).to_owned();
        if title.is_empty() {
            stem.to_owned()
        } else {
            title
        }
    };
    let author = {
        let author = filename::strip_whitespaces(&parsed.author).to_owned();
        if author.is_empty() || author.to_lowercase() == "unknown" {
            unknown.to_owned()
        } else {
            author
        }
    };
    let names = author_names(&author, unknown);
    // Rendering a large scanned page takes minutes: do it before the write lock, which every export and upload needs.
    let staging = Staging::new().map_err(|error| format!("cannot stage the cover: {error}"))?;
    let real_cover = write_cover(&parsed.cover, temporary, extension, &staging.0, assets_dir);
    let library = settings.book_path();
    let mut conn = authors::open_library(&settings.metadata_db(), Some(title_regex(app_db)))
        .map_err(|error| error.to_string())?;
    // Immediate: take the write lock before the first read. A deferred transaction that reads and then writes fails at
    // once with "database is locked" when Calibre's export commits in between, and busy_timeout does not retry that.
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;

    // Author rows first (sorted like `prepare_authors_on_upload`).
    let mut sorts = Vec::new();
    let mut author_ids = Vec::new();
    for name in &names {
        let stored: Option<(i64, Option<String>)> = tx
            .query_row(
                "SELECT id, sort FROM authors WHERE name = ?1 COLLATE NOCASE",
                [name],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        match stored {
            Some((id, sort)) => {
                author_ids.push(id);
                sorts.push(sort.unwrap_or_else(|| authors::sorted_author(&name.replace('|', ","))));
            }
            None => {
                tx.execute(
                    "INSERT INTO authors (name, sort) VALUES (?1, ?2)",
                    params![name, authors::sorted_author(&name.replace('|', ","))],
                )
                .map_err(|error| error.to_string())?;
                author_ids.push(tx.last_insert_rowid());
                sorts.push(authors::sorted_author(&name.replace('|', ",")));
            }
        }
    }
    let author_sort = sorts.join(" & ");
    let author_dir = names[0].replace('|', ",");
    let author_dir = filename::library_name(&author_dir, 96, settings.unicode_filename)
        .ok_or("the author name leaves no folder name")?;
    let title_dir = filename::library_name(&title, 96, settings.unicode_filename)
        .ok_or("the title leaves no folder name")?;

    let stamp = authors::now_stamp();
    let pubdate = {
        let normalized = meta::normalize_pubdate(&parsed.pubdate);
        if normalized.is_empty() {
            "0101-01-01 00:00:00.000000".to_owned()
        } else {
            format!("{normalized} 00:00:00.000000")
        }
    };
    let series_index: f64 = parsed.series_id.trim().parse().unwrap_or(1.0);
    tx.execute(
        "INSERT INTO books (title, author_sort, timestamp, pubdate, series_index, last_modified, path, has_cover)
         VALUES (?1, ?2, ?3, ?4, ?5, ?3, '', 0)",
        params![title, author_sort, stamp, pubdate, series_index],
    )
    .map_err(|error| error.to_string())?;
    let book_id = tx.last_insert_rowid();
    let path = format!("{author_dir}/{title_dir} ({book_id})");
    let file_stem = format!(
        "{} - {}",
        filename::library_name(&title, 42, settings.unicode_filename)
            .ok_or("the title leaves no file name")?,
        filename::library_name(&names[0], 42, settings.unicode_filename)
            .ok_or("the author leaves no file name")?
    );
    for id in &author_ids {
        tx.execute(
            "INSERT INTO books_authors_link (book, author) VALUES (?1, ?2)",
            params![book_id, id],
        )
        .map_err(|error| error.to_string())?;
    }
    // The same object logic the manager uses: one row per name, reused case-insensitively.
    fn linked(
        tx: &rusqlite::Transaction,
        link_table: &str,
        link_column: &str,
        table: &str,
        table_column: &str,
        book: i64,
        values: &[String],
    ) -> rusqlite::Result<()> {
        // "Majalah" and "majalah" resolve to ONE row (NOCASE), and the link tables are UNIQUE(book, x), so a row is linked
        // once however many spellings the file's metadata carries.
        let mut linked_ids: Vec<i64> = Vec::new();
        for value in values.iter().filter(|value| !value.is_empty()) {
            let existing: Option<i64> = tx
                .query_row(
                    &format!("SELECT id FROM {table} WHERE {table_column} = ?1 COLLATE NOCASE"),
                    [value],
                    |row| row.get(0),
                )
                .optional()?;
            let id = match existing {
                Some(id) => id,
                None => {
                    tx.execute(
                        &format!("INSERT INTO {table} ({table_column}) VALUES (?1)"),
                        [value],
                    )?;
                    tx.last_insert_rowid()
                }
            };
            if linked_ids.contains(&id) {
                continue;
            }
            linked_ids.push(id);
            tx.execute(
                &format!("INSERT INTO {link_table} (book, {link_column}) VALUES (?1, ?2)"),
                params![book, id],
            )?;
        }
        Ok(())
    }
    linked(
        &tx,
        "books_series_link",
        "series",
        "series",
        "name",
        book_id,
        std::slice::from_ref(&parsed.series),
    )
    .map_err(|e| e.to_string())?;
    let tags = tag_names(&parsed.tags);
    linked(
        &tx,
        "books_tags_link",
        "tag",
        "tags",
        "name",
        book_id,
        &tags,
    )
    .map_err(|e| e.to_string())?;
    linked(
        &tx,
        "books_publishers_link",
        "publisher",
        "publishers",
        "name",
        book_id,
        &[filename::strip_whitespaces(&parsed.publisher).to_owned()],
    )
    .map_err(|e| e.to_string())?;
    linked(
        &tx,
        "books_languages_link",
        "lang_code",
        "languages",
        "lang_code",
        book_id,
        &parsed.languages,
    )
    .map_err(|e| e.to_string())?;
    for (kind, value) in &parsed.identifiers {
        tx.execute(
            "INSERT OR IGNORE INTO identifiers (book, type, val) VALUES (?1, ?2, ?3)",
            params![book_id, kind, value],
        )
        .map_err(|error| error.to_string())?;
    }
    // EPUB `dc:description` and PDF metadata can contain markup; `comments.text` is plain text.
    let description = crate::description::normalize(&parsed.description);
    if !description.is_empty() {
        tx.execute(
            "INSERT INTO comments (book, text) VALUES (?1, ?2)",
            params![book_id, description],
        )
        .map_err(|error| error.to_string())?;
    }
    // The file and its cover; written before the commit, removed again if anything after this fails.
    let folder =
        filename::safe_join(library, &path).ok_or("the book folder path escapes the library")?;
    let final_file = folder.join(format!("{file_stem}.{extension}"));
    let mut written: Vec<std::path::PathBuf> = Vec::new();
    let write = (|| -> std::io::Result<()> {
        std::fs::create_dir_all(&folder)?;
        written.push(folder.clone());
        // The upload lives on the container's temporary filesystem, the library on a bind mount: a cross-device rename
        // fails (EXDEV), so fall back to copy + delete, which is what Flask's `shutil.move` does.
        if std::fs::rename(temporary, &final_file).is_err() {
            std::fs::copy(temporary, &final_file)?;
            let _ = std::fs::remove_file(temporary);
        }
        written.push(final_file.clone());
        Ok(())
    })();
    if let Err(error) = write {
        for path in written.iter().rev() {
            let _ = std::fs::remove_dir_all(path);
        }
        return Err(format!("cannot store the file: {error}"));
    }
    let size = std::fs::metadata(&final_file)
        .map(|m| m.len() as i64)
        .unwrap_or(0);
    tx.execute(
        "INSERT INTO data (book, format, uncompressed_size, name) VALUES (?1, ?2, ?3, ?4)",
        params![book_id, extension.to_uppercase(), size, file_stem],
    )
    .map_err(|error| error.to_string())?;
    // `move_coverfile`: an extracted cover, else the generic one, is copied to `cover.jpg`. `has_cover` stays 0, exactly
    // as the Flask route leaves it (the file is there for the folder layout; the cover endpoint uses its card).
    for name in ["cover.jpg", "cover.webp"] {
        let staged = staging.0.join(name);
        if staged.is_file()
            && let Err(error) = std::fs::copy(&staged, folder.join(name))
        {
            tracing::warn!("cannot write {name} into {}: {error}", folder.display());
        }
    }
    if real_cover {
        tx.execute("UPDATE books SET has_cover = 1 WHERE id = ?1", [book_id])
            .map_err(|error| error.to_string())?;
    }
    tx.execute(
        "UPDATE books SET path = ?2 WHERE id = ?1",
        params![book_id, path],
    )
    .map_err(|error| error.to_string())?;
    tx.execute(
        "INSERT OR IGNORE INTO metadata_dirtied (book) VALUES (?1)",
        [book_id],
    )
    .map_err(|error| error.to_string())?;
    tx.commit().map_err(|error| error.to_string())?;
    crate::fixity::record_path(
        app_db,
        library,
        book_id,
        &extension.to_uppercase(),
        &final_file,
    );
    mark_duplicates_pending(app_db);
    crate::fulltext_index::description_changed(&settings.metadata_db(), book_id);
    let _ = std::fs::remove_file(temporary);
    Ok(Created {
        book_id,
        title,
        author,
        description,
        meta: parsed,
    })
}

/// A private directory for the rendered cover, removed on drop.
struct Staging(std::path::PathBuf);

impl Staging {
    fn new() -> std::io::Result<Self> {
        let path = std::env::temp_dir().join(format!("pustaka-cover-{}", crate::random::hex(8)));
        std::fs::create_dir(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Cover for the new book, Flask's `move_coverfile`: an EPUB's embedded image (converted when it is not a JPEG), the
/// first page of a PDF rendered by Poppler (`pdftoppm`), or the generic cover. `has_cover` stays 0 exactly as the Flask
/// route leaves it; the file is there for the folder layout, and the cover endpoint uses its card.
fn write_cover(
    embedded: &Option<meta::Cover>,
    file: &Path,
    extension: &str,
    folder: &Path,
    assets_dir: &Path,
) -> bool {
    let target = folder.join("cover.jpg");
    let written = if let Some(cover) = embedded {
        if crate::rasters::oversized(&cover.bytes) {
            false
        } else if cover.extension == "jpg" || cover.extension == "jpeg" {
            std::fs::write(&target, &cover.bytes).is_ok()
        } else {
            crate::rasters::from_bytes(&cover.bytes)
                .and_then(|rgb| crate::rasters::jpeg(&rgb, &target))
                .is_ok()
        }
    } else if extension == "pdf" {
        pdf_cover(file, folder, &target)
    } else {
        false
    };
    if !written {
        let generic = assets_dir.join("generic_cover.jpg");
        if let Err(error) = std::fs::copy(&generic, &target) {
            tracing::warn!(
                "cannot write the generic cover into {}: {error}",
                folder.display()
            );
        }
        return false;
    }
    // The nightly Flask task also leaves a `cover.webp` in the folder (`create_original_cover_webp`); writing it here
    // means the folder is complete without waiting for that task.
    let webp = folder.join("cover.webp");
    if let Err(error) = crate::thumbnail_job::convert_webp(&target, &webp) {
        tracing::warn!("cannot write {}: {error}", webp.display());
    }
    true
}

/// Prefer Poppler: Ghostscript can render ICCBased Quartz scans blank. Retry with Ghostscript
/// when Poppler fails or produces a uniform page. A uniform result from both is treated as
/// failure, so a genuinely blank page gets the generic card and `has_cover` stays 0 instead of a white cover.
fn pdf_cover(file: &Path, folder: &Path, target: &Path) -> bool {
    render_pdf_cover(file, folder, target, first_page_long_edge(file))
}

fn render_pdf_cover(file: &Path, folder: &Path, target: &Path, long_edge: Option<f64>) -> bool {
    let dpi = cover_dpi(long_edge);
    // Without a page size no resolution is known to stay within the cap, so Poppler scales to it directly.
    let max_edge = format!("{COVER_MAX_EDGE:.0}");
    let size = match long_edge {
        Some(_) => ["-r", &dpi],
        None => ["-scale-to", &max_edge],
    };
    let prefix = folder.join(".cover-first-page");
    let rendered = folder.join(".cover-first-page.jpg");
    let _ = std::fs::remove_file(&rendered);
    let poppler = std::process::Command::new("pdftoppm")
        .args([
            "-f",
            "1",
            "-l",
            "1",
            "-singlefile",
            "-jpeg",
            "-jpegopt",
            "quality=88",
        ])
        .args(size)
        .arg(file)
        .arg(&prefix)
        .status()
        .map(|status| status.success() && rendered.is_file())
        .unwrap_or(false);
    if poppler && !cover_is_blank(&rendered) {
        let moved = std::fs::rename(&rendered, target).is_ok();
        let _ = std::fs::remove_file(&rendered);
        return moved;
    }
    let _ = std::fs::remove_file(&rendered);
    let converted = std::process::Command::new("gs")
        .args([
            "-q",
            "-dSAFER",
            "-dBATCH",
            "-dNOPAUSE",
            "-dFirstPage=1",
            "-dLastPage=1",
            "-sDEVICE=jpeg",
            "-dJPEGQ=88",
        ])
        .arg(format!("-r{dpi}"))
        .arg("-o")
        .arg(target)
        .arg("-f")
        .arg(file)
        .status()
        .map(|status| status.success() && target.is_file())
        .unwrap_or(false);
    if converted && !cover_is_blank(target) && (long_edge.is_some() || cap_cover(target)) {
        return true;
    }
    let _ = std::fs::remove_file(target);
    false
}

/// Longest side of a rendered PDF cover. Scans with huge page boxes otherwise render at 8667x13000, which takes
/// minutes and over 1 GB to check and convert.
const COVER_MAX_EDGE: f64 = 2000.0;

/// 150 dpi, lowered when the page would exceed [`COVER_MAX_EDGE`]; small pages are not enlarged. An unreadable size
/// (`None`) gets 72 dpi, which keeps even the largest legal page (14400 pt) to 14400 px instead of 30000.
fn cover_dpi(long_edge_points: Option<f64>) -> String {
    let dpi = long_edge_points.map_or(72.0, |points| (COVER_MAX_EDGE * 72.0 / points).min(150.0));
    // Rounded down: rounding up renders 2001 pixels on some page sizes.
    format!("{:.3}", (dpi * 1000.0).floor() / 1000.0)
}

/// Downscale a Ghostscript render that was made without knowing the page size.
fn cap_cover(path: &Path) -> bool {
    let Ok(rgb) = crate::rasters::open(path) else {
        return false;
    };
    let edge = COVER_MAX_EDGE as u32;
    if rgb.width().max(rgb.height()) <= edge {
        return true;
    }
    let scaled = image::DynamicImage::ImageRgb8(rgb)
        .resize(edge, edge, image::imageops::FilterType::Lanczos3)
        .into_rgb8();
    crate::rasters::jpeg(&scaled, path).is_ok()
}

/// Longer side of page 1 in points, from the MediaBox Poppler renders.
fn first_page_long_edge(file: &Path) -> Option<f64> {
    let output = std::process::Command::new("pdfinfo")
        .args(["-f", "1", "-l", "1", "-box"])
        .arg(file)
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text
        .lines()
        .find(|line| line.starts_with("Page ") && line.contains("MediaBox:"))?;
    let mut values = line
        .split_once("MediaBox:")?
        .1
        .split_whitespace()
        .map(|value| value.parse::<f64>().ok());
    let mut next = || values.next().flatten();
    let (x0, y0, x1, y1) = (next()?, next()?, next()?, next()?);
    let long = (x1 - x0).abs().max((y1 - y0).abs());
    (long > 0.0).then_some(long)
}

/// A rendered page with a pixel standard deviation near zero is a uniform sheet (blank scan or failed render).
fn cover_is_blank(path: &Path) -> bool {
    let Ok(rgb) = crate::rasters::open(path) else {
        return true;
    };
    let mut sums = [0u64; 3];
    let mut squares = [0u64; 3];
    for pixel in rgb.pixels() {
        for (i, sample) in pixel.0.into_iter().enumerate() {
            let value = u64::from(sample);
            sums[i] += value;
            squares[i] += value * value;
        }
    }
    let n = rgb.pixels().len() as f64;
    let deviation: f64 = (0..3)
        .map(|i| {
            (squares[i] as f64 / n - (sums[i] as f64 / n).powi(2))
                .max(0.0)
                .sqrt()
        })
        .sum();
    deviation <= 3.0 * 255.0 * 0.002
}

/// `mark_duplicate_index_pending`: the next scan (Flask's scheduler, or the startup check) picks the new book up.
fn mark_duplicates_pending(app_db: &Path) {
    if let Ok(conn) = rusqlite::Connection::open(app_db) {
        let _ = conn.execute(
            "INSERT INTO duplicate_index_cache (id, scan_pending) VALUES (1, 1)
             ON CONFLICT(id) DO UPDATE SET scan_pending = 1",
            [],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pdf_covers_are_capped_but_small_pages_are_not_enlarged() {
        use lopdf::dictionary;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("page.pdf");
        let target = dir.path().join("cover.jpg");
        // Page size in points and the expected cover size in pixels.
        for (page, expected) in [
            ((4160, 6240), (1334, 2000)),
            ((612, 792), (1275, 1650)),
            ((14400, 7200), (2000, 1000)),
        ] {
            let mut document = lopdf::Document::with_version("1.5");
            let pages = document.new_object_id();
            let content = document.add_object(lopdf::Stream::new(
                lopdf::Dictionary::new(),
                format!("0 0 {} {} re f", page.0 / 2, page.1 / 2).into_bytes(),
            ));
            let first = document.add_object(lopdf::dictionary! {
                "Type" => "Page",
                "Parent" => pages,
                "Contents" => content,
                "MediaBox" => vec![0.into(), 0.into(), page.0.into(), page.1.into()],
            });
            document.objects.insert(
                pages,
                lopdf::dictionary! { "Type" => "Pages", "Kids" => vec![first.into()], "Count" => 1 }
                    .into(),
            );
            let catalog =
                document.add_object(lopdf::dictionary! { "Type" => "Catalog", "Pages" => pages });
            document.trailer.set("Root", catalog);
            document.save(&file).unwrap();

            assert!(pdf_cover(&file, dir.path(), &target), "{page:?}");
            let (width, height) = image::image_dimensions(&target).unwrap();
            // Poppler rounds partial pixels up.
            assert!(
                width.abs_diff(expected.0) <= 1 && height.abs_diff(expected.1) <= 1,
                "{page:?} rendered {width}x{height}"
            );
        }
        // The last page is huge: with no readable size both renderers must still stay within the cap.
        assert!(render_pdf_cover(&file, dir.path(), &target, None));
        assert_eq!(image::image_dimensions(&target).unwrap(), (2000, 1000));
        std::fs::write(&file, b"not a pdf").unwrap();
        assert_eq!(first_page_long_edge(&file), None);
        assert!(!pdf_cover(&file, dir.path(), &target));
    }

    #[test]
    fn author_names_follow_prepare_authors() {
        assert_eq!(author_names("Doe, John", "Unknown"), vec!["Doe| John"]);
        assert_eq!(author_names("A & B", "Unknown"), vec!["A", "B"]);
        assert_eq!(author_names("  ", "Unknown"), vec!["Unknown"]);
        assert_eq!(
            author_names("unknown", "Unknown"),
            vec!["unknown"],
            "the caller decides the Unknown fallback"
        );
        assert_eq!(author_names("A & A", "Unknown"), vec!["A"]);
    }

    #[test]
    fn upload_tags_split_on_commas_and_semicolons() {
        assert_eq!(tag_names("a; b, c ;d"), vec!["a", "b", "c", "d"]);
        assert_eq!(tag_names(" ;, ; "), Vec::<String>::new());
        assert_eq!(tag_names("solo"), vec!["solo"]);
    }

    /// The race behind "database is locked" on parallel uploads: a `calibredb export` commits to `metadata.db` (WAL)
    /// while an upload's transaction has already read. A deferred `BEGIN` cannot upgrade to a write and fails at once,
    /// whatever `busy_timeout` says. Taking the write lock first (`create_book`) must wait instead.
    #[test]
    fn an_upload_survives_a_calibre_write_that_commits_during_its_read() {
        use std::sync::{Arc, Barrier};
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("metadata.db");
        {
            let setup = rusqlite::Connection::open(&path).unwrap();
            setup.pragma_update(None, "journal_mode", "WAL").unwrap();
            setup
                .execute_batch("CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT);")
                .unwrap();
        }
        let barrier = Arc::new(Barrier::new(2));
        let export = {
            let path = path.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                let writer = rusqlite::Connection::open(&path).unwrap();
                writer.busy_timeout(Duration::from_secs(30)).unwrap();
                barrier.wait();
                // Give the upload time to take its read snapshot, then commit under it.
                std::thread::sleep(Duration::from_millis(200));
                writer
                    .execute(
                        "INSERT INTO books (title) VALUES ('calibredb metadata embed')",
                        [],
                    )
                    .unwrap();
            })
        };
        let mut upload = rusqlite::Connection::open(&path).unwrap();
        upload.busy_timeout(Duration::from_secs(30)).unwrap();
        let tx = upload
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        barrier.wait();
        let existing: i64 = tx
            .query_row("SELECT count(*) FROM books", [], |row| row.get(0))
            .unwrap();
        // The export's write is waiting on our lock now; wait for it to finish first, as the real upload does.
        std::thread::sleep(Duration::from_millis(400));
        tx.execute("INSERT INTO books (title) VALUES (?1)", ["upload"])
            .unwrap();
        tx.commit().unwrap();
        export.join().unwrap();
        assert_eq!(existing, 0);
        let total: i64 = rusqlite::Connection::open(&path)
            .unwrap()
            .query_row("SELECT count(*) FROM books", [], |row| row.get(0))
            .unwrap();
        assert_eq!(total, 2, "both the export and the upload are stored");
    }
}
