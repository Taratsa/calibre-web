//! Cover-thumbnail jobs for the Rust queue.
//!
//! Port of `cps/tasks/thumbnail.py::TaskGenerateCoverThumbnails` for local libraries. Rows live in `app.db`'s
//! `thumbnail` table (for `generated_at`, the resolution set and delete bookkeeping), while the bytes live below
//! `CACHE_DIRECTORY/thumbnails` under the names `/cover_thumb` serves: `cover_<book>_r<resolution>.webp` is
//! pre-generated; a `.jpg` with the same stem is generated on demand by `cover.rs` for clients without WebP support.
//! Cache misses and nightly refreshes use the same encoder.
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
use std::sync::{Arc, Mutex, mpsc};
use std::time::Instant;
use uuid::Uuid;

const RESOLUTIONS: [i64; 3] = [1, 2, 4];

// One background decode at a time across the scheduled job and post-upload worker.
static BACKGROUND: Mutex<()> = Mutex::new(());

pub(crate) struct Worker {
    sender: mpsc::SyncSender<GenerateCoverThumbnails>,
    pending: Arc<Mutex<HashSet<i64>>>,
}

impl Worker {
    fn start() -> Self {
        let (sender, receiver) = mpsc::sync_channel::<GenerateCoverThumbnails>(512);
        let pending = Arc::new(Mutex::new(HashSet::new()));
        let ids = pending.clone();
        let runtime = tokio::runtime::Handle::current();
        let result = std::thread::Builder::new()
            .name("cover-warmer".into())
            .spawn(move || {
                let _runtime = runtime.enter();
                #[cfg(target_os = "linux")]
                // SAFETY: changes only this dedicated thread's nice value.
                unsafe {
                    libc::nice(10);
                }
                for job in receiver {
                    // A replacement while decoding needs a second pass, not a discarded notification.
                    ids.lock().unwrap().remove(&job.book_id);
                    if let Err(error) = job.warm_one() {
                        tracing::warn!(book = job.book_id, %error, "cannot warm cover");
                    }
                }
            });
        if let Err(error) = result {
            tracing::warn!(%error, "cannot start cover warmer");
        }
        Self { sender, pending }
    }
}

pub(crate) fn enqueue(state: &crate::AppState, settings: &Settings, id: i64) {
    if settings.use_google_drive || !settings.schedule_generate_book_covers {
        return;
    }
    let worker = state.thumbnail_worker.get_or_init(Worker::start);
    let mut pending = worker.pending.lock().unwrap();
    if pending.insert(id) {
        let job = GenerateCoverThumbnails::from_settings(
            state.app_db.clone(),
            settings,
            state.cache_directory.clone(),
            id,
        );
        if worker.sender.try_send(job).is_err() {
            pending.remove(&id);
            tracing::warn!(
                book = id,
                "cover warmer unavailable; deferring to scheduled pass"
            );
        }
    }
}

/// Cache-only backfill: no thumbnail rows, source files or existing cached images are modified.
pub fn warm_missing(app_db: &Path, cache: &Path) -> Result<(), String> {
    let settings = crate::settings::load(app_db).map_err(|e| e.to_string())?;
    if settings.use_google_drive || settings.book_path().as_os_str().is_empty() {
        return Err("requires a local library".into());
    }
    let books = load_books(&settings.metadata_db(), -1)?;
    let mut generated = 0;
    let mut failed = 0;
    for (index, book) in books.iter().enumerate() {
        let source = settings.book_path().join(&book.path).join("cover.jpg");
        match generate(&source, cache, book.id, &[], false) {
            Ok(count) => generated += count,
            Err(error) => {
                failed += 1;
                tracing::warn!(book = book.id, %error, "thumbnail backfill failed");
            }
        }
        if (index + 1) % 500 == 0 || index + 1 == books.len() {
            eprintln!(
                "{}/{} books, {generated} thumbnails, {failed} failures",
                index + 1,
                books.len()
            );
        }
    }
    if failed > 0 {
        return Err(format!("{failed} books failed"));
    }
    Ok(())
}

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
    fn warm_one(&self) -> Result<(), String> {
        if let Some(book) = load_books(&self.metadata_db, self.book_id)?.first() {
            let source = self.book_path.join(&book.path).join("cover.jpg");
            generate(&source, &self.cache_directory, book.id, &[], false)?;
        }
        Ok(())
    }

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
            "SELECT id, path, last_modified FROM books WHERE has_cover = 1 ORDER BY id DESC",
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
    let stale: Vec<_> = rows
        .iter()
        .filter(|row| book.last_modified > row.generated_at)
        .map(|row| row.resolution)
        .collect();
    generated += generate(&source, cache_directory, book.id, &stale, true)?;
    if generated > 0 {
        for row in rows {
            if RESOLUTIONS.contains(&row.resolution) {
                app.execute(
                    "UPDATE thumbnail SET generated_at = ?1 WHERE uuid = ?2",
                    params![now_string(), row.uuid],
                )
                .map_err(|error| error.to_string())?;
            }
        }
    }
    Ok(generated)
}

/// Acquire target locks before the decoder permit, just like HTTP misses. Never wait for a
/// second target while holding a permit needed by its owner. All batches use resolution order.
fn generate(
    source: &Path,
    cache: &Path,
    id: i64,
    stale: &[i64],
    original: bool,
) -> Result<usize, String> {
    let original_path = source.with_extension("webp");
    let targets = RESOLUTIONS.map(|r| (r, public_thumbnail(cache, id, r, "webp")));
    if stale.is_empty()
        && (!original || original_path.is_file())
        && targets.iter().all(|(_, path)| path.is_file())
    {
        return Ok(0);
    }
    let _background = BACKGROUND.lock().unwrap_or_else(|e| e.into_inner());
    let runtime = tokio::runtime::Handle::current();
    let start = Instant::now();
    let mut needed = Vec::new();
    for (r, target) in targets {
        let guard = runtime.block_on(crate::rasters::single_flight(&target));
        if stale.contains(&r) || !target.is_file() {
            needed.push((r, target, guard));
        }
    }
    let full_guard = if original && !original_path.is_file() {
        Some(runtime.block_on(crate::rasters::single_flight(&original_path)))
    } else {
        None
    };
    let full = full_guard.is_some() && !original_path.is_file();
    if needed.is_empty() && !full {
        return Ok(0);
    }
    fs::create_dir_all(cache.join("thumbnails")).map_err(|e| e.to_string())?;
    let _permit = runtime.block_on(crate::rasters::cover_permit(source));
    let waited = start.elapsed().as_secs_f64();
    let mut rgb = None;
    let count = needed.len() + usize::from(full);
    use std::os::unix::fs::MetadataExt;
    let identity = || fs::metadata(source).map(|m| (m.dev(), m.ino(), m.mtime(), m.mtime_nsec()));
    let before = identity().map_err(|e| e.to_string())?;
    for (r, target, _guard) in needed {
        if stale.contains(&r) {
            let _ = fs::remove_file(target.with_extension("jpg"));
        }
        crate::metrics::thumbnail_queue_wait(r, true, waited);
        crate::metrics::thumbnail_conversion(r, true, || {
            if rgb.is_none() {
                rgb = Some(crate::rasters::open(source).map_err(|e| e.to_string())?);
            }
            resize_and_publish(rgb.as_ref().unwrap(), &target, r, false)?;
            // The editor atomically replaces cover.jpg and invalidates the old files. Never
            // leave an old decode behind if that happened while this batch was rendering.
            if identity().ok() != Some(before) {
                let _ = fs::remove_file(&target);
                return Err("cover changed during thumbnail generation".into());
            }
            Ok(())
        })?;
    }
    if full {
        match rgb {
            Some(image) => publish(&image, &original_path, false)?,
            None => convert_webp(source, &original_path)?,
        }
        if identity().ok() != Some(before) {
            let _ = fs::remove_file(&original_path);
            return Err("cover changed during WebP generation".into());
        }
    }
    Ok(count)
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
    let jpeg = format.eq_ignore_ascii_case("jpeg") || format.eq_ignore_ascii_case("jpg");
    if jpeg && identify_size(source)?.1 <= height {
        return atomically(target, |temporary| {
            fs::copy(source, temporary)?;
            Ok(())
        });
    }
    let rgb = crate::rasters::open(source).map_err(|error| error.to_string())?;
    resize_and_publish(&rgb, target, resolution, jpeg)
}

fn resize_and_publish(
    rgb: &image::RgbImage,
    target: &Path,
    resolution: i64,
    jpeg: bool,
) -> Result<(), String> {
    let height = 255 * resolution;
    let source_height = i64::from(rgb.height());
    if source_height > height {
        let width = (i64::from(rgb.width()) * height / source_height).max(1);
        let even = (width + width % 2) as u32;
        let resized = image::imageops::resize(
            rgb,
            even,
            height as u32,
            image::imageops::FilterType::Lanczos3,
        );
        return publish(&resized, target, jpeg);
    }
    publish(rgb, target, jpeg)
}

const WEBP_QUALITY: f32 = 80.0;

pub(crate) fn convert_webp(source: &Path, target: &Path) -> Result<(), String> {
    let rgb = crate::rasters::open(source).map_err(|error| error.to_string())?;
    publish(&rgb, target, false)
}

fn publish(rgb: &image::RgbImage, target: &Path, jpeg: bool) -> Result<(), String> {
    atomically(target, |temporary| {
        if jpeg {
            crate::rasters::jpeg(rgb, temporary)
        } else {
            let bytes = crate::rasters::webp(rgb, rgb.width(), rgb.height(), WEBP_QUALITY)?;
            Ok(fs::write(temporary, &*bytes)?)
        }
    })
}

/// Write beside `target` and rename, so a reader never sees a partial file.
fn atomically(
    target: &Path,
    write: impl FnOnce(&Path) -> anyhow::Result<()>,
) -> Result<(), String> {
    let temporary = target.with_extension(format!("{}.tmp", Uuid::new_v4().simple()));
    let result = write(&temporary).and_then(|()| Ok(fs::rename(&temporary, target)?));
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result.map_err(|error| error.to_string())
}

fn identify_size(path: &Path) -> Result<(i64, i64), String> {
    image::image_dimensions(path)
        .map(|(width, height)| (i64::from(width), i64::from(height)))
        .map_err(|error| format!("failed to read dimensions for {}: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn committed_covers_warm_and_replacements_use_the_new_pixels() {
        let dir = tempfile::tempdir().unwrap();
        let settings = Settings {
            calibre_dir: dir.path().to_owned(),
            schedule_generate_book_covers: true,
            ..Settings::default()
        };
        Connection::open(settings.metadata_db()).unwrap().execute_batch(
            "CREATE TABLE books(id INTEGER PRIMARY KEY, path TEXT, last_modified TEXT, has_cover INTEGER);
             INSERT INTO books VALUES(7, 'book', '', 1);"
        ).unwrap();
        let folder = dir.path().join("book");
        fs::create_dir(&folder).unwrap();
        let mut state = crate::AppState::new(dir.path().join("app.db"), 1);
        state.cache_directory = dir.path().join("cache");
        for height in [60, 120] {
            crate::rasters::jpeg(&image::RgbImage::new(40, height), &folder.join("cover.jpg"))
                .unwrap();
            let paths = RESOLUTIONS.map(|r| public_thumbnail(&state.cache_directory, 7, r, "webp"));
            if height == 120 {
                for path in &paths {
                    fs::remove_file(path).unwrap();
                }
            }
            enqueue(&state, &settings, 7);
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while !paths[2].exists() {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            for path in paths {
                assert_eq!(image::image_dimensions(path).unwrap(), (40, height));
            }
        }
    }

    #[tokio::test]
    async fn backfill_preserves_existing_sizes_and_does_not_write_into_the_book_folder() {
        tokio::task::spawn_blocking(|| {
            let dir = tempfile::tempdir().unwrap();
            let source = dir.path().join("cover.jpg");
            let cache = dir.path().join("cache");
            fs::create_dir_all(cache.join("thumbnails")).unwrap();
            let medium = public_thumbnail(&cache, 7, 2, "webp");
            fs::write(&medium, b"existing").unwrap();
            crate::rasters::jpeg(&image::RgbImage::new(200, 300), &source).unwrap();
            assert_eq!(generate(&source, &cache, 7, &[], false).unwrap(), 2);
            assert_eq!(fs::read(medium).unwrap(), b"existing");
            assert_eq!(
                image::image_dimensions(public_thumbnail(&cache, 7, 1, "webp")).unwrap(),
                (170, 255)
            );
            assert_eq!(
                image::image_dimensions(public_thumbnail(&cache, 7, 4, "webp")).unwrap(),
                (200, 300)
            );
            assert!(!source.with_extension("webp").exists());
            assert_eq!(generate(&source, &cache, 7, &[], false).unwrap(), 0);
        })
        .await
        .unwrap();
    }

    #[test]
    fn cache_paths_use_the_first_two_filename_bytes() {
        assert_eq!(
            thumbnail_path(Path::new("/cache"), "20abcdef.jpg"),
            PathBuf::from("/cache/thumbnails/20/20abcdef.jpg")
        );
    }

    #[test]
    fn a_small_jpeg_becomes_lossy_webp_without_enlargement() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("cover.jpg");
        let target = dir.path().join("thumb.webp");
        crate::rasters::jpeg(&image::RgbImage::new(40, 60), &source).unwrap();
        write_thumbnail(&source, &target, 1, "webp").unwrap();
        assert_eq!(&fs::read(&target).unwrap()[12..16], b"VP8 ");
        assert_eq!(image::image_dimensions(target).unwrap(), (40, 60));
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
