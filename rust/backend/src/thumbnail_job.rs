//! Cover-thumbnail jobs for the Rust queue.
//!
//! Port of `cps/tasks/thumbnail.py::TaskGenerateCoverThumbnails` for local libraries. Rows live in `app.db`'s
//! `thumbnail` table (for `generated_at`, the resolution set and delete bookkeeping), while the bytes live below
//! `CACHE_DIRECTORY/thumbnails` under the names `/cover_thumb` serves: `cover_<book>_r<resolution>.webp` is
//! pre-generated; a `.jpg` with the same stem is generated on demand by `cover.rs` for clients without WebP support.
//! The legacy UUID-named files Flask wrote are no longer produced. Files are made by the same ImageMagick `convert`
//! binary; the `jpeg:preserve-settings` define matches Wand's save operation.
//!
//! Google Drive and series thumbnails stay Flask-owned. Production has a local library and cover rows only; a configured
//! Drive returns a job error instead of pretending a local file exists.

use crate::jobs::{Ctx, Job};
use crate::settings::Settings;
use chrono::Utc;
use rusqlite::{Connection, params};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use uuid::Uuid;

const RESOLUTIONS: [i64; 3] = [1, 2, 4];

#[derive(Debug, Clone)]
struct Book {
    id: i64,
    path: String,
    last_modified: String,
}

#[derive(Debug, Clone)]
struct Thumbnail {
    uuid: String,
    resolution: i64,
    generated_at: String,
}

/// A full cache pass (`book_id = -1`) or one book after an upload/edit.
pub struct GenerateCoverThumbnails {
    pub app_db: PathBuf,
    pub metadata_db: PathBuf,
    pub book_path: PathBuf,
    pub cache_directory: PathBuf,
    pub book_id: i64,
}

impl GenerateCoverThumbnails {
    pub fn from_settings(
        app_db: PathBuf,
        settings: &Settings,
        cache_directory: PathBuf,
        book_id: i64,
    ) -> Self {
        Self {
            app_db,
            metadata_db: settings.metadata_db(),
            book_path: settings.book_path().to_owned(),
            cache_directory,
            book_id,
        }
    }
}

impl Job for GenerateCoverThumbnails {
    fn name(&self) -> String {
        "Cover Thumbnails".to_owned()
    }

    fn cancellable(&self) -> bool {
        true
    }

    fn run(self: Box<Self>, ctx: &Ctx) -> Result<(), String> {
        if self.book_path.as_os_str().is_empty() {
            return Err("Calibre library path is empty".to_owned());
        }
        let books = load_books(&self.metadata_db, self.book_id)?;
        if books.is_empty() {
            ctx.progress(1.0);
            ctx.forget_when_done();
            return Ok(());
        }
        let mut app = Connection::open(&self.app_db).map_err(|error| error.to_string())?;
        app.busy_timeout(std::time::Duration::from_secs(30))
            .map_err(|error| error.to_string())?;
        let mut first_error = None;
        let total = books.len() as f64;
        let mut generated = 0usize;
        for (index, book) in books.iter().enumerate() {
            if ctx.cancelled() {
                return Ok(());
            }
            ctx.message(format!("Scanning books ({}/{})", index + 1, books.len()));
            match process_book(&mut app, &self.book_path, &self.cache_directory, book) {
                Ok(count) => generated += count,
                Err(error) => {
                    if first_error.is_none() {
                        first_error = Some(error.clone());
                    }
                    ctx.message(error);
                }
            }
            ctx.progress((index as f64 + 1.0) / total);
        }
        if generated == 0 && first_error.is_none() {
            ctx.forget_when_done();
        }
        first_error.map_or(Ok(()), Err)
    }
}

fn load_books(metadata_db: &Path, book_id: i64) -> Result<Vec<Book>, String> {
    let connection =
        Connection::open_with_flags(metadata_db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|error| error.to_string())?;
    let (sql, values): (&str, Vec<i64>) = if book_id > 0 {
        (
            "SELECT id, path, last_modified FROM books WHERE has_cover = 1 AND id = ?1",
            vec![book_id],
        )
    } else {
        (
            "SELECT id, path, last_modified FROM books WHERE has_cover = 1 ORDER BY id",
            Vec::new(),
        )
    };
    let mut statement = connection.prepare(sql).map_err(|error| error.to_string())?;
    let rows = if values.is_empty() {
        statement
            .query_map([], book_row)
            .map_err(|error| error.to_string())?
            .collect::<Result<Vec<_>, _>>()
    } else {
        statement
            .query_map([values[0]], book_row)
            .map_err(|error| error.to_string())?
            .collect::<Result<Vec<_>, _>>()
    };
    rows.map_err(|error| error.to_string())
}

fn book_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Book> {
    Ok(Book {
        id: row.get(0)?,
        path: row.get(1)?,
        last_modified: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
    })
}

fn load_thumbnails(connection: &Connection, book_id: i64) -> rusqlite::Result<Vec<Thumbnail>> {
    let mut statement = connection.prepare(
        "SELECT uuid, resolution, generated_at FROM thumbnail
         WHERE type = 1 AND entity_id = ?1 AND (expiration IS NULL OR expiration > datetime('now'))",
    )?;
    statement
        .query_map([book_id], |row| {
            Ok(Thumbnail {
                uuid: row.get(0)?,
                resolution: row.get(1)?,
                generated_at: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
            })
        })?
        .collect()
}

fn process_book(
    app: &mut Connection,
    book_path: &Path,
    cache_directory: &Path,
    book: &Book,
) -> Result<usize, String> {
    let source = book_path.join(&book.path).join("cover.jpg");
    if !source.is_file() {
        return Err(format!("Book {} cover file not found", book.id));
    }
    let mut rows = load_thumbnails(app, book.id).map_err(|error| error.to_string())?;
    let present: HashSet<i64> = rows.iter().map(|row| row.resolution).collect();
    let mut generated = 0usize;
    for resolution in RESOLUTIONS {
        if !present.contains(&resolution) {
            let uuid = Uuid::new_v4().to_string();
            let filename = format!("{uuid}.jpg");
            let now = now_string();
            app.execute(
                "INSERT INTO thumbnail (entity_id, uuid, format, type, resolution, filename, generated_at)
                 VALUES (?1, ?2, 'jpeg', 1, ?3, ?4, ?5)",
                params![book.id, uuid, resolution, filename, now],
            )
            .map_err(|error| error.to_string())?;
            rows.push(Thumbnail {
                uuid,
                resolution,
                generated_at: now,
            });
            generated += 1;
        }
    }
    for row in rows {
        if !RESOLUTIONS.contains(&row.resolution) {
            continue;
        }
        let jpeg = public_thumbnail(cache_directory, book.id, row.resolution, "jpg");
        let webp = public_thumbnail(cache_directory, book.id, row.resolution, "webp");
        let stale = book.last_modified > row.generated_at || !webp.is_file();
        if stale {
            // WebP is what every client gets for `Accept: */*`; the JPEG fallback is generated on demand by
            // `cover.rs` for clients that do not accept WebP. A stale fallback is removed, never pre-written.
            let _ = fs::remove_file(&jpeg);
            let temporary = cache_directory.join("thumbnails").join(format!(
                ".cover_{}_r{}.{}.jpg",
                book.id,
                row.resolution,
                Uuid::new_v4().simple()
            ));
            write_thumbnail(&source, &temporary, row.resolution, "jpeg")?;
            let converted = convert_webp(&temporary, &webp);
            let _ = fs::remove_file(&temporary);
            converted?;
            app.execute(
                "UPDATE thumbnail SET generated_at = ?1 WHERE uuid = ?2",
                params![now_string(), row.uuid],
            )
            .map_err(|error| error.to_string())?;
            generated += 1;
        }
    }
    let original_webp = book_path.join(&book.path).join("cover.webp");
    if !original_webp.is_file() {
        convert_webp(&source, &original_webp)?;
        generated += 1;
    }
    Ok(generated)
}

/// The public thumbnail name `/cover_thumb/<id>/<size>` serves: `cover_<book>_r<resolution>.<ext>`.
fn public_thumbnail(
    cache_directory: &Path,
    book: i64,
    resolution: i64,
    extension: &str,
) -> PathBuf {
    cache_directory
        .join("thumbnails")
        .join(format!("cover_{book}_r{resolution}.{extension}"))
}

pub(crate) fn thumbnail_path(cache_directory: &Path, filename: &str) -> PathBuf {
    let prefix = filename.get(..2).unwrap_or("__");
    cache_directory
        .join("thumbnails")
        .join(prefix)
        .join(filename)
}

fn now_string() -> String {
    Utc::now().format("%Y-%m-%d %H:%M:%S%.6f").to_string()
}

pub(crate) fn write_thumbnail(
    source: &Path,
    target: &Path,
    resolution: i64,
    format: &str,
) -> Result<(), String> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let height = 255 * resolution;
    let (width, source_height) = identify_size(source)?;
    if source_height <= height {
        fs::copy(source, target).map_err(|error| error.to_string())?;
        return Ok(());
    }
    let width = if width * height / source_height % 2 == 0 {
        width * height / source_height
    } else {
        width * height / source_height + 1
    };
    let status = if format.eq_ignore_ascii_case("jpeg") || format.eq_ignore_ascii_case("jpg") {
        Command::new("convert")
            .arg(source)
            .args(["-filter", "Lanczos", "-resize"])
            .arg(format!("{width}x{height}!"))
            .args(["-define", "jpeg:preserve-settings"])
            .arg(target)
            .status()
    } else {
        Command::new("convert")
            .arg(source)
            .args(["-filter", "Lanczos", "-resize"])
            .arg(format!("{width}x{height}!"))
            .args(["-quality", WEBP_QUALITY])
            .arg(target)
            .status()
    };
    status
        .map_err(|error| error.to_string())?
        .success()
        .then_some(())
        .ok_or_else(|| format!("convert failed for {}", source.display()))
}

/// Lossy WebP quality for every cover copy. ImageMagick's default made files about 1.7x larger than q75 on real covers
/// (1.5x for quality-88 JPEG sources, 2.7x for quality-100 ones), with no visible gain on text-heavy covers.
pub(crate) const WEBP_QUALITY: &str = "80";

/// The `convert` arguments for a cover WebP: sRGB, an explicit quality, and the `webp:` coder prefix so an atomic
/// temporary name (`...tmp`) still encodes as WebP.
fn webp_args(source: &Path, target: &Path) -> Vec<std::ffi::OsString> {
    let mut output = std::ffi::OsString::from("webp:");
    output.push(target);
    vec![
        source.into(),
        "-colorspace".into(),
        "sRGB".into(),
        "-quality".into(),
        WEBP_QUALITY.into(),
        output,
    ]
}

/// Write `target` as a lossy WebP through a temporary file in the same folder, so a reader never sees a partial file
/// and a failed `convert` leaves nothing behind.
pub(crate) fn convert_webp(source: &Path, target: &Path) -> Result<(), String> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let temporary = target.with_extension(format!("webp.{}.tmp", Uuid::new_v4().simple()));
    let converted = Command::new("convert")
        .args(webp_args(source, &temporary))
        .status()
        .map_err(|error| error.to_string())
        .and_then(|status| {
            status
                .success()
                .then_some(())
                .ok_or_else(|| format!("convert failed for {}", source.display()))
        });
    let result =
        converted.and_then(|()| fs::rename(&temporary, target).map_err(|error| error.to_string()));
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn identify_size(path: &Path) -> Result<(i64, i64), String> {
    image::image_dimensions(path)
        .map(|(width, height)| (i64::from(width), i64::from(height)))
        .map_err(|error| format!("failed to read dimensions for {}: {error}", path.display()))
}

#[cfg(test)]
mod webp_args_tests {
    use super::*;

    #[test]
    fn webp_copies_are_lossy_with_an_explicit_quality_and_an_explicit_coder() {
        let args = webp_args(
            Path::new("/in/cover.jpg"),
            Path::new("/out/cover.webp.x.tmp"),
        );
        let args: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                "/in/cover.jpg",
                "-colorspace",
                "sRGB",
                "-quality",
                WEBP_QUALITY,
                "webp:/out/cover.webp.x.tmp"
            ]
        );
        assert!(
            WEBP_QUALITY
                .parse::<u8>()
                .is_ok_and(|q| (60..=90).contains(&q))
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_paths_use_the_first_two_filename_bytes() {
        assert_eq!(
            thumbnail_path(Path::new("/cache"), "20abcdef.jpg"),
            PathBuf::from("/cache/thumbnails/20/20abcdef.jpg")
        );
    }

    #[test]
    fn reads_jpeg_dimensions_without_decoding_pixels() {
        use image::ExtendedColorType;
        use image::codecs::jpeg::JpegEncoder;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cover.jpg");
        let mut bytes = Vec::new();
        JpegEncoder::new(&mut bytes)
            .encode(&[0; 3 * 2 * 3], 3, 2, ExtendedColorType::Rgb8)
            .unwrap();
        fs::write(&path, bytes).unwrap();

        assert_eq!(identify_size(&path).unwrap(), (3, 2));
    }
}
