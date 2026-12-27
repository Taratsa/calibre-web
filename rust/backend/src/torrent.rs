//! BitTorrent metainfo for the library and its catalogue (`/admin/torrent`, `taratsa_backend torrent`), as APPEND-ONLY
//! BATCHES. The first build carries every book file; each later build carries only the book files no earlier batch
//! holds (identified by `(book id, FORMAT, size)`, read from the kept `<name>.files.tsv` of every batch), so a
//! magnet that was shared once stays valid and its seeders keep seeding. Every batch also carries `metadata.db`, a
//! `VACUUM INTO` snapshot (the live file is in WAL mode and changes under a fixed hash), and `batches.json`, the
//! list of the batches before it. A batch is never retired: the collection is the union of all of them. Each
//! update also builds a torrent of the WHOLE collection (`full.json`), and the
//! stable BEP 46 magnet that always names the newest of those is published by the `mutable` sidecar
//! (`docker/mutable`), which this module only reads (`mutable_feed`).
//!
//! Read-only on `library/`: files are only opened for reading. The torrent does NOT name library paths (a metadata
//! edit renames `<author>/<title> (<id>)`); it names a staging tree `<TORRENT_DIR>/stage/<root>/<book id>/<file>`
//! whose entries are hard links to the stored files, or symlinks when a hard link is impossible (another mount, as
//! in the container, or `fs.protected_hardlinks`). A hard link keeps its bytes across a rename or an atomic replace;
//! a symlink does not, so `relink` re-points symlinks after a rename and reports files whose size no longer matches
//! the torrent. The torrent itself is v1 (SHA-1 pieces, multi-file). What it carries is the stored bytes, not the
//! native export with embedded metadata that `/files` serves.
//!
//! Output in `<TORRENT_DIR>`: `<name>.torrent`, `<name>.files.tsv` (`book<TAB>FORMAT<TAB>size<TAB>path` per book file,
//! what `relink` checks and what the next batch subtracts), `index.json` (what the dashboard lists) and
//! `mutable/feed.json` (written by the sidecar).

use crate::fixity;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

pub const LIBRARY_PIECE: usize = 16 * 1024 * 1024;
const INDEX: &str = "index.json";
/// The complete-collection torrents, one per update; the mutable magnet names the newest one.
const FULL_INDEX: &str = "full.json";
const OCR_INDEX: &str = "ocr.json";
const METADATA_INDEX: &str = "metadata.json";

/// Bencode value; dictionary keys are kept sorted, as the format requires.
pub enum Value {
    Int(i64),
    Bytes(Vec<u8>),
    List(Vec<Value>),
    Dict(BTreeMap<Vec<u8>, Value>),
}

impl Value {
    pub fn text(text: &str) -> Self {
        Self::Bytes(text.as_bytes().to_vec())
    }

    pub fn dict<const N: usize>(pairs: [(&str, Self); N]) -> Self {
        Self::Dict(
            pairs
                .into_iter()
                .map(|(key, value)| (key.as_bytes().to_vec(), value))
                .collect(),
        )
    }

    pub fn encode(&self, out: &mut Vec<u8>) {
        match self {
            Self::Int(value) => out.extend_from_slice(format!("i{value}e").as_bytes()),
            Self::Bytes(bytes) => {
                out.extend_from_slice(format!("{}:", bytes.len()).as_bytes());
                out.extend_from_slice(bytes);
            }
            Self::List(items) => {
                out.push(b'l');
                for item in items {
                    item.encode(out);
                }
                out.push(b'e');
            }
            Self::Dict(map) => {
                out.push(b'd');
                for (key, value) in map {
                    Self::Bytes(key.clone()).encode(out);
                    value.encode(out);
                }
                out.push(b'e');
            }
        }
    }
}

/// Streams bytes through fixed-size pieces; a piece may span file boundaries (v1 has no padding).
///
/// Pieces are independent, so the caller only fills piece-sized buffers (a sequential read of the library) and a
/// small pool hashes them: one core hashes SHA-1 at ~760 MB/s (SHA-NI) while the disk reads ~1.2 GB/s, so a serial
/// read-then-hash loop was bound by the hash, not by the disk. The queue is bounded, so memory stays at about
/// `(2 x workers + 1)` pieces. One core is always left for the web loop, as the corpus rebuild does.
pub struct Pieces {
    size: usize,
    buffer: Vec<u8>,
    next: usize,
    jobs: Option<std::sync::mpsc::SyncSender<(usize, Vec<u8>)>>,
    done: std::sync::mpsc::Receiver<(usize, Vec<u8>)>,
    workers: Vec<std::thread::JoinHandle<()>>,
}

fn hash_workers() -> usize {
    std::thread::available_parallelism()
        .map_or(2, std::num::NonZero::get)
        .saturating_sub(1)
        .clamp(1, 6)
}

impl Pieces {
    pub fn new(size: usize) -> Self {
        let threads = hash_workers();
        let (jobs, queue) = std::sync::mpsc::sync_channel::<(usize, Vec<u8>)>(threads * 2);
        let queue = std::sync::Arc::new(std::sync::Mutex::new(queue));
        let (finished, done) = std::sync::mpsc::channel();
        let workers = (0..threads)
            .map(|_| {
                let (queue, finished) = (queue.clone(), finished.clone());
                std::thread::spawn(move || {
                    loop {
                        let job = queue.lock().expect("piece queue").recv();
                        let Ok((index, data)) = job else { break };
                        let digest = Sha1::digest(&data).as_slice().to_vec();
                        if finished.send((index, digest)).is_err() {
                            break;
                        }
                    }
                })
            })
            .collect();
        Self {
            size,
            buffer: Vec::with_capacity(size),
            next: 0,
            jobs: Some(jobs),
            done,
            workers,
        }
    }

    fn submit(&mut self) {
        let piece = std::mem::replace(&mut self.buffer, Vec::with_capacity(self.size));
        if let Some(jobs) = &self.jobs {
            // Blocks while the pool is behind: that is the memory bound.
            let _ = jobs.send((self.next, piece));
        }
        self.next += 1;
    }

    pub fn update(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let take = (self.size - self.buffer.len()).min(data.len());
            self.buffer.extend_from_slice(&data[..take]);
            data = &data[take..];
            if self.buffer.len() == self.size {
                self.submit();
            }
        }
    }

    pub fn finish(mut self) -> Vec<u8> {
        if !self.buffer.is_empty() {
            self.submit();
        }
        self.jobs = None; // closes the queue; the workers drain it and stop
        for worker in std::mem::take(&mut self.workers) {
            let _ = worker.join();
        }
        let mut hashes = vec![0u8; self.next * 20];
        while let Ok((index, digest)) = self.done.try_recv() {
            hashes[index * 20..index * 20 + 20].copy_from_slice(&digest);
        }
        hashes
    }
}

/// Hash one file into `pieces`; returns the bytes read (the length the torrent must record), or `None` on cancel.
pub fn hash_file(
    path: &Path,
    pieces: &mut Pieces,
    buffer: &mut [u8],
    cancelled: &dyn Fn() -> bool,
) -> std::io::Result<Option<u64>> {
    let mut file = File::open(path)?;
    let mut total = 0u64;
    loop {
        if cancelled() {
            return Ok(None);
        }
        let read = file.read(buffer)?;
        if read == 0 {
            return Ok(Some(total));
        }
        pieces.update(&buffer[..read]);
        total += read as u64;
    }
}

/// One finished torrent, as the dashboard lists it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct Entry {
    pub name: String,
    pub created: String,
    pub infohash: String,
    pub magnet: String,
    pub torrent_file: String,
    pub bytes: u64,
    pub files: usize,
    pub piece_length: usize,
    pub pieces: usize,
    /// Catalogue files that were not on disk and are not in the torrent.
    pub skipped: usize,
}

/// The batches. Complete-collection torrents are separate ([`load_full`]): they never count as "already published".
pub fn load_index(dir: &Path) -> Vec<Entry> {
    load_entries(dir, INDEX)
}

pub fn load_full(dir: &Path) -> Vec<Entry> {
    load_entries(dir, FULL_INDEX)
}

pub fn load_ocr(dir: &Path) -> Vec<Entry> {
    let mut entries = load_entries(dir, OCR_INDEX);
    // Earlier metadata+OCR torrents stay seeded but are not an OCR-only collection.
    entries.retain(|entry| entry.files == 1);
    entries
}

pub fn load_metadata(dir: &Path) -> Vec<Entry> {
    load_entries(dir, METADATA_INDEX)
}

fn load_entries(dir: &Path, file: &str) -> Vec<Entry> {
    std::fs::read(dir.join(file))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save_index(dir: &Path, file: &str, entries: &[Entry]) -> Result<(), String> {
    write_atomic(
        &dir.join(file),
        &serde_json::to_vec_pretty(entries).map_err(|e| e.to_string())?,
    )
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let temporary = path.with_extension("tmp");
    let mut file = File::create(&temporary).map_err(|e| format!("{}: {e}", temporary.display()))?;
    file.write_all(bytes).map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())?;
    std::fs::rename(&temporary, path).map_err(|e| format!("{}: {e}", path.display()))
}

/// `TORRENT_DIR`, else `torrents` beside `app.db`.
pub fn torrent_dir(app_db: &Path) -> PathBuf {
    std::env::var_os("TORRENT_DIR").map_or_else(
        || {
            app_db
                .parent()
                .map_or_else(|| PathBuf::from("/config"), Path::to_path_buf)
                .join("torrents")
        },
        PathBuf::from,
    )
}

fn trackers() -> Vec<String> {
    std::env::var("TORRENT_TRACKERS")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|tracker| !tracker.is_empty())
        .map(str::to_owned)
        .collect()
}

fn percent(value: &str) -> String {
    form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

/// Assemble the metainfo, write it and describe it. `info` is the finished `info` dictionary.
fn finish(
    dir: &Path,
    name: &str,
    info: Value,
    stats: (u64, usize, usize, usize),
) -> Result<Entry, String> {
    let (bytes, files, piece_length, skipped) = stats;
    let mut encoded = Vec::new();
    info.encode(&mut encoded);
    let pieces = match &info {
        Value::Dict(map) => match map.get(b"pieces".as_slice()) {
            Some(Value::Bytes(hashes)) => hashes.len() / 20,
            _ => 0,
        },
        _ => 0,
    };
    let infohash = hex::encode(Sha1::digest(&encoded));
    let tracker_list = trackers();
    let mut root = BTreeMap::new();
    root.insert(b"info".to_vec(), info);
    root.insert(b"created by".to_vec(), Value::text("taratsa_backend"));
    root.insert(
        b"creation date".to_vec(),
        Value::Int(chrono::Utc::now().timestamp()),
    );
    if let Some(first) = tracker_list.first() {
        root.insert(b"announce".to_vec(), Value::text(first));
        root.insert(
            b"announce-list".to_vec(),
            Value::List(
                tracker_list
                    .iter()
                    .map(|tracker| Value::List(vec![Value::text(tracker)]))
                    .collect(),
            ),
        );
    }
    let mut out = Vec::new();
    Value::Dict(root).encode(&mut out);
    let torrent_file = format!("{name}.torrent");
    write_atomic(&dir.join(&torrent_file), &out)?;
    let mut magnet = format!("magnet:?xt=urn:btih:{infohash}&dn={}", percent(name));
    for tracker in &tracker_list {
        magnet.push_str("&tr=");
        magnet.push_str(&percent(tracker));
    }
    Ok(Entry {
        name: name.to_owned(),
        created: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        infohash,
        magnet,
        torrent_file,
        bytes,
        files,
        piece_length,
        pieces,
        skipped,
    })
}

fn write_whitelist(dir: &Path, entries: &[Entry]) -> Result<(), String> {
    let mut whitelist = String::new();
    for known in entries {
        whitelist.push_str(&known.infohash);
        whitelist.push('\n');
    }
    write_atomic(&dir.join("tracker-whitelist.txt"), whitelist.as_bytes())
}

/// Record a finished torrent and hand it to the services beside this process: the tracker only announces info
/// hashes listed in `tracker-whitelist.txt` (so nobody can use it as a public tracker), and the seeder adds whatever
/// `.torrent` lands in `watch/` (Transmission renames it afterwards, which is why it is a copy).
fn push_entry(dir: &Path, index: &str, entry: Entry) -> Result<(), String> {
    let mut entries = load_entries(dir, index);
    entries.retain(|old| old.name != entry.name);
    entries.push(entry.clone());
    save_index(dir, index, &entries)?;
    let mut all = load_index(dir);
    all.extend(load_full(dir));
    all.extend(load_entries(dir, OCR_INDEX));
    all.extend(load_metadata(dir));
    write_whitelist(dir, &all)?;
    let watch = dir.join("watch");
    std::fs::create_dir_all(&watch).map_err(|e| format!("{}: {e}", watch.display()))?;
    std::fs::copy(
        dir.join(&entry.torrent_file),
        watch.join(&entry.torrent_file),
    )
    .map_err(|e| format!("cannot hand the torrent to the seeder: {e}"))?;
    Ok(())
}

fn stamp() -> String {
    chrono::Utc::now().format("%Y%m%d").to_string()
}

/// `pustaka-<date>`, or `pustaka-<date>-2`, `-3`, ... when one with that name exists in the index or on disk: a second
/// build the same day must not delete the staging tree of the first, which is still being seeded.
fn next_name(dir: &Path, index: &str, prefix: &str) -> String {
    let known: std::collections::HashSet<String> = load_entries(dir, index)
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    let base = format!("{prefix}-{}", stamp());
    let taken = |name: &str| known.contains(name) || dir.join("stage").join(name).exists();
    if !taken(&base) {
        return base;
    }
    (2..)
        .map(|n| format!("{base}-{n}"))
        .find(|name| !taken(name))
        .expect("an unused name exists")
}

/// `VACUUM INTO` a consistent copy of `metadata.db` (it is live, in WAL mode, so the file's own bytes are not a
/// database a downloader could open).
fn snapshot_db(metadata_db: &Path, snapshot: &Path) -> Result<(), String> {
    let _ = std::fs::remove_file(snapshot);
    let connection = Connection::open_with_flags(
        metadata_db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("cannot open {}: {e}", metadata_db.display()))?;
    connection
        .busy_timeout(std::time::Duration::from_secs(30))
        .map_err(|e| e.to_string())?;
    connection
        .execute("VACUUM INTO ?1", [snapshot.to_string_lossy().as_ref()])
        .map_err(|e| format!("snapshot failed: {e}"))?;
    Ok(())
}

struct Row {
    book: i64,
    format: String,
    folder: String,
    name: String,
}

fn catalogue(metadata_db: &Path) -> Result<Vec<Row>, String> {
    let connection = Connection::open_with_flags(
        metadata_db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| e.to_string())?;
    let mut statement = connection
        .prepare("SELECT b.id, upper(d.format), b.path, d.name FROM data d JOIN books b ON b.id = d.book ORDER BY b.id, d.format")
        .map_err(|e| e.to_string())?;
    let rows = statement
        .query_map([], |row| {
            Ok(Row {
                book: row.get(0)?,
                format: row.get(1)?,
                folder: row.get(2)?,
                name: row.get(3)?,
            })
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<_, _>>().map_err(|e| e.to_string())
}

/// What a staged entry points at: the library path, as the SEEDER sees it (`TORRENT_LINK_ROOT` replaces the
/// library directory when the seeder runs outside this container).
fn link_target(library: &Path, real: &Path) -> PathBuf {
    match (
        std::env::var_os("TORRENT_LINK_ROOT"),
        real.strip_prefix(library),
    ) {
        (Some(root), Ok(relative)) => PathBuf::from(root).join(relative),
        _ => real.to_path_buf(),
    }
}

/// Hard link when the filesystem and permissions allow it; otherwise a symlink. Returns true for a hard link.
fn link(real: &Path, target: &Path, staged: &Path) -> std::io::Result<bool> {
    if std::fs::hard_link(real, staged).is_ok() {
        return Ok(true);
    }
    std::os::unix::fs::symlink(target, staged)?;
    Ok(false)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope<'a> {
    /// Only the files no earlier batch holds.
    Batch,
    /// Every file: what the mutable magnet points at.
    Full,
    Ocr(&'a Path),
    Metadata,
}

/// Freeze reader text, never cache internals or links to files that a later scan can prune.
fn write_text_zip(
    path: &Path,
    rows: &[Row],
    library: &Path,
    cache: &Path,
    progress: &mut dyn FnMut(f64, &str),
    cancelled: &dyn Fn() -> bool,
) -> anyhow::Result<usize> {
    use crate::ocr_status::{CacheKey, load_ready, mtime_ns};
    let mut zip = zip::ZipWriter::new(std::io::BufWriter::new(File::create(path)?));
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .compression_level(Some(1));
    let mut count = 0;
    for (i, row) in rows.iter().enumerate() {
        anyhow::ensure!(!cancelled(), "cancelled");
        if i % 100 == 0 {
            progress(
                i as f64 / rows.len() as f64,
                &format!("{count} texts archived, checked {i}/{} files", rows.len()),
            );
        }
        if !matches!(row.format.as_str(), "PDF" | "EPUB") {
            continue;
        }
        let Some(file) = fixity::find_file(library, &row.folder, &row.name, &row.format) else {
            continue;
        };
        let meta = file.metadata()?;
        let key = CacheKey {
            book_id: row.book,
            format: &row.format,
            name: &row.name,
            size: meta.len(),
            mtime_ns: mtime_ns(&meta).ok_or_else(|| anyhow::anyhow!("missing file timestamp"))?,
        };
        let Some(ready) = load_ready(cache, &key) else {
            continue;
        };
        let blocks = text_html::html_to_blocks(&ready.markdown_html);
        if blocks.is_empty() {
            continue;
        }
        zip.start_file(
            format!("{}/{}.txt", row.book, row.format.to_ascii_lowercase()),
            options,
        )?;
        for block in blocks {
            writeln!(zip, "{block}")?;
        }
        count += 1;
    }
    anyhow::ensure!(count > 0, "no current cached texts to publish");
    zip.finish()?.flush()?;
    Ok(count)
}

pub fn build_ocr(
    dir: &Path,
    metadata_db: &Path,
    library: &Path,
    cache: &Path,
    progress: &mut dyn FnMut(f64, &str),
    cancelled: &dyn Fn() -> bool,
) -> Result<Entry, String> {
    build(
        Scope::Ocr(cache),
        dir,
        metadata_db,
        library,
        progress,
        cancelled,
    )
}

pub fn build_metadata(
    dir: &Path,
    metadata_db: &Path,
    library: &Path,
    progress: &mut dyn FnMut(f64, &str),
    cancelled: &dyn Fn() -> bool,
) -> Result<Entry, String> {
    build(
        Scope::Metadata,
        dir,
        metadata_db,
        library,
        progress,
        cancelled,
    )
}

/// Build the next append-only batch.
pub fn build_library(
    dir: &Path,
    metadata_db: &Path,
    library: &Path,
    progress: &mut dyn FnMut(f64, &str),
    cancelled: &dyn Fn() -> bool,
) -> Result<Entry, String> {
    build(Scope::Batch, dir, metadata_db, library, progress, cancelled)
}

/// Build a torrent of the whole collection (`pustaka-lengkap-<date>`). Earlier ones stay seeded.
pub fn build_full(
    dir: &Path,
    metadata_db: &Path,
    library: &Path,
    progress: &mut dyn FnMut(f64, &str),
    cancelled: &dyn Fn() -> bool,
) -> Result<Entry, String> {
    build(Scope::Full, dir, metadata_db, library, progress, cancelled)
}

/// Stage the chosen files, hash them in `(book, format)` order and write the torrent.
fn build(
    scope: Scope<'_>,
    dir: &Path,
    metadata_db: &Path,
    library: &Path,
    progress: &mut dyn FnMut(f64, &str),
    cancelled: &dyn Fn() -> bool,
) -> Result<Entry, String> {
    let (index, prefix) = match scope {
        Scope::Batch => (INDEX, "pustaka"),
        Scope::Full => (FULL_INDEX, "pustaka-lengkap"),
        Scope::Ocr(_) => (OCR_INDEX, "pustaka-ocr"),
        Scope::Metadata => (METADATA_INDEX, "pustaka-metadata"),
    };
    let name = next_name(dir, index, prefix);
    let root = dir.join("stage").join(&name);
    // The name is unused, so nothing from an earlier batch can be here. A batch keeps its staging tree, its
    // `.torrent`, its whitelist entry and its seeder entry for good.
    let staging = if matches!(scope, Scope::Ocr(_) | Scope::Metadata) {
        std::fs::create_dir_all(dir.join("stage")).map_err(|e| e.to_string())?;
        Some(tempfile::tempdir_in(dir.join("stage")).map_err(|e| e.to_string())?)
    } else {
        std::fs::create_dir_all(&root).map_err(|e| format!("{}: {e}", root.display()))?;
        None
    };
    progress(0.0, "Copying metadata.db");
    let snapshot = staging
        .as_ref()
        .map_or(root.as_path(), |s| s.path())
        .join("metadata.db");
    snapshot_db(metadata_db, &snapshot)?;
    // The book list comes from the snapshot, so the torrent's catalogue and its files agree even when Calibre
    // edits the live database while this runs.
    let mut rows = if scope == Scope::Metadata {
        Vec::new()
    } else {
        catalogue(&snapshot)?
    };
    let mut fixed_files = vec![snapshot];
    let mut texts = 0;
    let (mut skipped, mut already, mut hard) = (0usize, 0usize, 0usize);
    let held = match scope {
        Scope::Batch => covered(dir)?,
        Scope::Full | Scope::Metadata => HashSet::new(),
        Scope::Ocr(cache) => {
            let archive = fixed_files[0].with_file_name("ocr.zip");
            texts = write_text_zip(&archive, &rows, library, cache, progress, cancelled)
                .map_err(|e| format!("ocr.zip: {e}"))?;
            skipped = rows.len() - texts;
            fixed_files = vec![archive];
            rows.clear();
            HashSet::new()
        }
    };
    let mut picked: Vec<(&Row, PathBuf, String)> = Vec::new();
    for row in &rows {
        let found = fixity::find_file(library, &row.folder, &row.name, &row.format);
        let Some((real, file_name, size)) = found.and_then(|real| {
            let name = real.file_name()?.to_string_lossy().into_owned();
            let size = std::fs::metadata(&real).ok()?.len();
            Some((real, name, size))
        }) else {
            skipped += 1;
            continue;
        };
        if held.contains(&(row.book, row.format.clone(), size)) {
            already += 1;
            continue;
        }
        picked.push((row, real, file_name));
    }
    if picked.is_empty() && texts == 0 && scope != Scope::Metadata {
        let _ = std::fs::remove_dir_all(&root);
        return Err(format!(
            "nothing new: the {already} book files on disk are all in an earlier batch"
        ));
    }
    let total = picked.len();
    if scope == Scope::Batch {
        let mut earlier = load_index(dir);
        earlier.sort_by(|a, b| a.created.cmp(&b.created).then_with(|| a.name.cmp(&b.name)));
        let earlier: Vec<serde_json::Value> = earlier
            .iter()
            .map(|entry| {
                serde_json::json!({
                    "name": entry.name,
                    "infohash": entry.infohash,
                    "created": entry.created,
                    "files": entry.files,
                    "bytes": entry.bytes,
                })
            })
            .collect();
        let batches_json = root.join("batches.json");
        write_atomic(
            &batches_json,
            &serde_json::to_vec_pretty(&earlier).map_err(|e| e.to_string())?,
        )?;
        fixed_files.push(batches_json);
    }
    let mut pieces = Pieces::new(LIBRARY_PIECE);
    let mut buffer = vec![0u8; 4 << 20];
    let mut files = Vec::with_capacity(total + 2);
    let mut listing = String::new();
    let mut bytes = 0u64;
    for fixed in &fixed_files {
        let length = hash_file(fixed, &mut pieces, &mut buffer, cancelled)
            .map_err(|e| format!("{}: {e}", fixed.display()))?
            .ok_or("cancelled")?;
        bytes += length;
        files.push(Value::dict([
            ("length", Value::Int(length as i64)),
            (
                "path",
                Value::List(vec![Value::text(
                    &fixed.file_name().unwrap_or_default().to_string_lossy(),
                )]),
            ),
        ]));
    }
    for (index, (row, real, file_name)) in picked.iter().enumerate() {
        if cancelled() {
            return Err("cancelled".to_owned());
        }
        progress(
            index as f64 / total as f64,
            &format!(
                "{name} {}/{total}: book {} {} ({:.1} GB hashed)",
                index + 1,
                row.book,
                row.format,
                bytes as f64 / 1e9
            ),
        );
        let book_dir = root.join(row.book.to_string());
        std::fs::create_dir_all(&book_dir).map_err(|e| e.to_string())?;
        let staged = book_dir.join(file_name);
        let target = link_target(library, real);
        hard += usize::from(
            link(real, &target, &staged).map_err(|e| format!("{}: {e}", staged.display()))?,
        );
        let length = match hash_file(real, &mut pieces, &mut buffer, cancelled) {
            Ok(Some(length)) => length,
            Ok(None) => return Err("cancelled".to_owned()),
            Err(error) => return Err(format!("{}: {error}", real.display())),
        };
        bytes += length;
        let relative = real.strip_prefix(library).unwrap_or(real).to_string_lossy();
        listing.push_str(&format!(
            "{}\t{}\t{length}\t{relative}\n",
            row.book, row.format
        ));
        files.push(Value::dict([
            ("length", Value::Int(length as i64)),
            (
                "path",
                Value::List(vec![
                    Value::text(&row.book.to_string()),
                    Value::text(file_name),
                ]),
            ),
        ]));
    }
    let count = files.len() - fixed_files.len();
    let info = Value::dict([
        ("files", Value::List(files)),
        ("name", Value::text(&name)),
        ("piece length", Value::Int(LIBRARY_PIECE as i64)),
        ("pieces", Value::Bytes(pieces.finish())),
    ]);
    if let Some(staging) = staging {
        std::fs::rename(staging.path(), &root).map_err(|e| e.to_string())?;
    } else {
        write_atomic(&dir.join(format!("{name}.files.tsv")), listing.as_bytes())?;
    }
    let entry = finish(
        dir,
        &name,
        info,
        (bytes, count + fixed_files.len(), LIBRARY_PIECE, skipped),
    )?;
    push_entry(dir, index, entry.clone())?;
    if texts > 0 {
        progress(1.0, &format!("{name} written: {texts} texts in ocr.zip"));
        return Ok(entry);
    }
    if scope == Scope::Metadata {
        progress(1.0, &format!("{name} written: metadata.db"));
        return Ok(entry);
    }
    progress(
        1.0,
        &format!(
            "{name} written: {count} book files ({already} already in earlier batches), {hard} hard-linked, {} symlinked",
            count - hard,
        ),
    );
    Ok(entry)
}

/// `(book, FORMAT, size)` of every book file the earlier batches carry, from their kept `<name>.files.tsv`. A batch
/// whose listing is gone is an error: guessing would re-include (or drop) a whole batch worth of files.
fn covered(dir: &Path) -> Result<HashSet<(i64, String, u64)>, String> {
    let mut held = HashSet::new();
    for entry in load_index(dir) {
        let path = dir.join(format!("{}.files.tsv", entry.name));
        let listing =
            std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        for line in listing.lines() {
            let mut parts = line.splitn(4, '\t');
            if let (Some(book), Some(format), Some(size)) =
                (parts.next(), parts.next(), parts.next())
                && let (Ok(book), Ok(size)) = (book.parse::<i64>(), size.parse::<u64>())
            {
                held.insert((book, format.to_owned(), size));
            }
        }
    }
    Ok(held)
}

/// The stable BEP 46 pointer as the `mutable` sidecar last published it (`<TORRENT_DIR>/mutable/feed.json`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mutable {
    pub public_key: String,
    /// The info hash the pointer named at its last put.
    pub infohash: String,
    pub seq: i64,
    pub published_at: String,
    /// The last put is younger than [`MUTABLE_FRESH_SECONDS`]: BEP 44 nodes drop an item after about two hours.
    pub fresh: bool,
    pub magnet: String,
}

/// Two hours of DHT lifetime plus an hour of republish slack.
pub const MUTABLE_FRESH_SECONDS: i64 = 3 * 3600;

#[derive(Deserialize)]
struct FeedFile {
    public_key: String,
    infohash: Option<String>,
    seq: Option<i64>,
    published_at: Option<String>,
}

fn is_hex(text: &str, len: usize) -> bool {
    text.len() == len
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `magnet:?xs=urn:btpk:<key>`: it names a publisher, not a torrent, so no `xt`. Trackers carry over onto each
/// resolved batch, as BEP 46 clients do.
pub fn mutable_magnet(public_key: &str) -> String {
    let mut magnet = format!("magnet:?xs=urn:btpk:{public_key}&dn=pustaka-taratsa");
    for tracker in trackers() {
        magnet.push_str("&tr=");
        magnet.push_str(&percent(&tracker));
    }
    magnet
}

/// `None` until the sidecar has published once, or when its file is unreadable or malformed.
pub fn mutable_feed(dir: &Path, now: chrono::DateTime<chrono::Utc>) -> Option<Mutable> {
    let bytes = std::fs::read(dir.join("mutable").join("feed.json")).ok()?;
    let feed: FeedFile = serde_json::from_slice(&bytes).ok()?;
    let (infohash, seq, published_at) = (feed.infohash?, feed.seq?, feed.published_at?);
    if !is_hex(&feed.public_key, 64) || !is_hex(&infohash, 40) {
        return None;
    }
    let at = chrono::DateTime::parse_from_rfc3339(&published_at).ok()?;
    Some(Mutable {
        magnet: mutable_magnet(&feed.public_key),
        public_key: feed.public_key,
        infohash,
        seq,
        fresh: (now - at.with_timezone(&chrono::Utc)).num_seconds() < MUTABLE_FRESH_SECONDS,
        published_at,
    })
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Relink {
    pub intact: usize,
    pub repointed: usize,
    pub recreated: usize,
    /// The library file no longer has the size the torrent recorded: the torrent is stale for it.
    pub changed: usize,
    pub missing: usize,
}

/// Re-point the links of EVERY batch (each has its own staging tree).
pub fn relink_all(
    dir: &Path,
    metadata_db: &Path,
    library: &Path,
) -> Result<Vec<(String, Relink)>, String> {
    let mut entries = load_index(dir);
    entries.extend(load_full(dir));
    entries.sort_by(|a, b| b.created.cmp(&a.created).then_with(|| b.name.cmp(&a.name)));
    entries
        .into_iter()
        .map(|entry| {
            relink(dir, &entry.name, metadata_db, library).map(|result| (entry.name, result))
        })
        .collect()
}

/// Re-point the symlinks of one library torrent after metadata edits renamed folders, and count what drifted.
/// A hard link follows its inode and needs nothing.
pub fn relink(
    dir: &Path,
    name: &str,
    metadata_db: &Path,
    library: &Path,
) -> Result<Relink, String> {
    let listing = std::fs::read_to_string(dir.join(format!("{name}.files.tsv")))
        .map_err(|e| format!("{name}.files.tsv: {e}"))?;
    let root = dir.join("stage").join(name);
    let rows: BTreeMap<(i64, String), Row> = catalogue(metadata_db)?
        .into_iter()
        .map(|row| ((row.book, row.format.clone()), row))
        .collect();
    let mut result = Relink::default();
    for line in listing.lines() {
        let mut parts = line.splitn(4, '\t');
        let (Some(book), Some(format), Some(size), Some(old)) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let (Ok(book), Ok(size)) = (book.parse::<i64>(), size.parse::<u64>()) else {
            continue;
        };
        let file_name = Path::new(old)
            .file_name()
            .map(PathBuf::from)
            .unwrap_or_default();
        let staged = root.join(book.to_string()).join(&file_name);
        let Some(row) = rows.get(&(book, format.to_owned())) else {
            result.missing += 1;
            continue;
        };
        let Some(real) = fixity::find_file(library, &row.folder, &row.name, &row.format) else {
            result.missing += 1;
            continue;
        };
        let is_link = std::fs::symlink_metadata(&staged).is_ok_and(|m| m.file_type().is_symlink());
        if !is_link && staged.exists() {
            // A hard link: it keeps the bytes the torrent hashed whatever happened to the library path.
            result.intact += 1;
            continue;
        }
        if std::fs::metadata(&real).map(|m| m.len()).ok() != Some(size) {
            result.changed += 1;
            continue;
        }
        let target = link_target(library, &real);
        if std::fs::read_link(&staged).ok().as_deref() == Some(target.as_path()) && staged.exists()
        {
            result.intact += 1;
            continue;
        }
        let existed = is_link;
        let _ = std::fs::remove_file(&staged);
        std::fs::create_dir_all(staged.parent().unwrap_or(&root)).map_err(|e| e.to_string())?;
        std::os::unix::fs::symlink(&target, &staged)
            .map_err(|e| format!("{}: {e}", staged.display()))?;
        if existed {
            result.repointed += 1;
        } else {
            result.recreated += 1;
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Minimal bencode reader, only for these tests.
    fn parse(data: &[u8], at: &mut usize) -> Value {
        match data[*at] {
            b'i' => {
                let end = data[*at..].iter().position(|b| *b == b'e').unwrap() + *at;
                let n = std::str::from_utf8(&data[*at + 1..end])
                    .unwrap()
                    .parse()
                    .unwrap();
                *at = end + 1;
                Value::Int(n)
            }
            b'l' => {
                *at += 1;
                let mut items = Vec::new();
                while data[*at] != b'e' {
                    items.push(parse(data, at));
                }
                *at += 1;
                Value::List(items)
            }
            b'd' => {
                *at += 1;
                let mut map = BTreeMap::new();
                while data[*at] != b'e' {
                    let Value::Bytes(key) = parse(data, at) else {
                        panic!()
                    };
                    map.insert(key, parse(data, at));
                }
                *at += 1;
                Value::Dict(map)
            }
            _ => {
                let colon = data[*at..].iter().position(|b| *b == b':').unwrap() + *at;
                let len: usize = std::str::from_utf8(&data[*at..colon])
                    .unwrap()
                    .parse()
                    .unwrap();
                *at = colon + 1 + len;
                Value::Bytes(data[colon + 1..colon + 1 + len].to_vec())
            }
        }
    }

    fn get<'a>(value: &'a Value, key: &str) -> &'a Value {
        let Value::Dict(map) = value else { panic!() };
        map.get(key.as_bytes()).unwrap()
    }

    fn library(dir: &Path) -> (PathBuf, PathBuf) {
        let metadata = dir.join("metadata.db");
        let lib = dir.join("lib");
        Connection::open(&metadata)
            .unwrap()
            .execute_batch(
                "CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT, path TEXT);
                 CREATE TABLE data (book INTEGER, format TEXT, uncompressed_size INTEGER, name TEXT);
                 INSERT INTO books VALUES (1,'A','x/A (1)'),(2,'B','y/B (2)'),(3,'C','z/C (3)');
                 INSERT INTO data VALUES (1,'PDF',0,'A'),(1,'EPUB',0,'A'),(2,'PDF',0,'B'),(3,'PDF',0,'C');",
            )
            .unwrap();
        for (folder, name, body) in [
            ("x/A (1)", "A.pdf", vec![1u8; 100]),
            ("x/A (1)", "A.epub", vec![2u8; 70]),
            ("y/B (2)", "B.pdf", vec![3u8; 30]),
        ] {
            std::fs::create_dir_all(lib.join(folder)).unwrap();
            std::fs::write(lib.join(folder).join(name), body).unwrap();
        }
        (metadata, lib)
    }

    #[test]
    fn pieces_hash_across_file_boundaries_like_one_stream() {
        let mut split = Pieces::new(8);
        split.update(&[7u8; 5]);
        split.update(&[9u8; 14]);
        let mut whole = Pieces::new(8);
        let mut all = vec![7u8; 5];
        all.extend_from_slice(&[9u8; 14]);
        whole.update(&all);
        let (a, b) = (split.finish(), whole.finish());
        assert_eq!(a.len(), 60); // 19 bytes -> 3 pieces
        assert_eq!(a, b);
        assert_eq!(&a[..20], Sha1::digest([7, 7, 7, 7, 7, 9, 9, 9]).as_slice());
    }

    #[test]
    fn parallel_hashing_matches_a_serial_reference_over_many_uneven_updates() {
        let data: Vec<u8> = (0..1_000_003u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        let mut pieces = Pieces::new(4096);
        for chunk in data.chunks(777) {
            pieces.update(chunk);
        }
        let mut expected = Vec::new();
        for piece in data.chunks(4096) {
            expected.extend_from_slice(Sha1::digest(piece).as_slice());
        }
        let got = pieces.finish();
        assert_eq!(got.len(), 245 * 20);
        assert_eq!(got, expected);
    }

    #[test]
    fn a_library_torrent_names_staged_ids_and_hashes_the_stored_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let (metadata, lib) = library(dir.path());
        let out = dir.path().join("t");
        std::fs::create_dir_all(&out).unwrap();
        let entry = build_library(&out, &metadata, &lib, &mut |_, _| {}, &|| false).unwrap();
        let snapshot = out.join("stage").join(&entry.name).join("metadata.db");
        let snapshot_len = std::fs::metadata(&snapshot).unwrap().len();
        let batches = out.join("stage").join(&entry.name).join("batches.json");
        let batches_len = std::fs::metadata(&batches).unwrap().len();
        // metadata.db + batches.json + 3 book files; book 3 has no file: skipped, not an error.
        assert_eq!(
            (entry.files, entry.skipped, entry.bytes),
            (5, 1, 200 + snapshot_len + batches_len)
        );
        assert_eq!(std::fs::read(&batches).unwrap(), b"[]");
        let data = std::fs::read(out.join(&entry.torrent_file)).unwrap();
        let root = parse(&data, &mut 0);
        let info = get(&root, "info");
        let Value::List(files) = get(info, "files") else {
            panic!()
        };
        let Value::List(head) = get(&files[0], "path") else {
            panic!()
        };
        assert!(matches!(&head[0], Value::Bytes(name) if name == b"metadata.db"));
        let Value::List(path) = get(&files[2], "path") else {
            panic!()
        };
        let Value::Bytes(first) = &path[0] else {
            panic!()
        };
        assert_eq!(first, b"1"); // the book id, never an author or title folder
        // v1 info hash = SHA-1 of the bencoded info dict, which is what the entry advertises.
        let start = data.windows(6).position(|w| w == b"4:info").unwrap() + 6;
        let mut end = start;
        parse(&data, &mut end);
        assert_eq!(entry.infohash, hex::encode(Sha1::digest(&data[start..end])));
        // The single piece is the SHA-1 of metadata.db, batches.json and the three files back to back in (book, format) order: EPUB < PDF.
        let mut stream = std::fs::read(&snapshot).unwrap();
        stream.extend(std::fs::read(&batches).unwrap());
        stream.extend(vec![2u8; 70]);
        stream.extend(vec![1u8; 100]);
        stream.extend(vec![3u8; 30]);
        let Value::Bytes(pieces) = get(info, "pieces") else {
            panic!()
        };
        assert_eq!(pieces.as_slice(), Sha1::digest(&stream).as_slice());
        assert_eq!(load_index(&out), vec![entry]);
    }

    #[test]
    fn relink_follows_a_renamed_folder_and_flags_a_changed_file() {
        let dir = tempfile::tempdir().unwrap();
        let (metadata, lib) = library(dir.path());
        let out = dir.path().join("t");
        std::fs::create_dir_all(&out).unwrap();
        let entry = build_library(&out, &metadata, &lib, &mut |_, _| {}, &|| false).unwrap();
        let stage = out.join("stage").join(&entry.name).join("2").join("B.pdf");
        // Force a symlink as in the container (another mount): replace the hard link made on this filesystem.
        std::fs::remove_file(&stage).unwrap();
        std::os::unix::fs::symlink(lib.join("y/B (2)/B.pdf"), &stage).unwrap();
        // A metadata edit renames the folder; the symlink dangles.
        std::fs::rename(lib.join("y/B (2)"), lib.join("y/B renamed (2)")).unwrap();
        Connection::open(&metadata)
            .unwrap()
            .execute("UPDATE books SET path='y/B renamed (2)' WHERE id=2", [])
            .unwrap();
        assert!(!stage.exists());
        // Book 1's PDF is replaced by a different-size file at the same path (atomic replace).
        std::fs::write(lib.join("x/A (1)/A.pdf.new"), vec![5u8; 11]).unwrap();
        std::fs::rename(lib.join("x/A (1)/A.pdf.new"), lib.join("x/A (1)/A.pdf")).unwrap();
        let result = relink(&out, &entry.name, &metadata, &lib).unwrap();
        assert!(stage.exists());
        assert_eq!(std::fs::read(&stage).unwrap(), vec![3u8; 30]);
        assert_eq!(result.repointed, 1);
        // The hard links of books 1 keep the hashed bytes after the replace.
        assert_eq!(result.intact, 2);
        assert_eq!(
            std::fs::read(out.join("stage").join(&entry.name).join("1").join("A.pdf")).unwrap(),
            vec![1u8; 100]
        );
    }

    #[test]
    fn one_torrent_carries_a_consistent_catalogue_snapshot_and_one_magnet() {
        let dir = tempfile::tempdir().unwrap();
        let (metadata, lib) = library(dir.path());
        let out = dir.path().join("t");
        std::fs::create_dir_all(&out).unwrap();
        let entry = build_library(&out, &metadata, &lib, &mut |_, _| {}, &|| false).unwrap();
        // The snapshot is a database a downloader can open, and it is what the book list came from.
        let copy =
            Connection::open(out.join("stage").join(&entry.name).join("metadata.db")).unwrap();
        let books: i64 = copy
            .query_row("SELECT count(*) FROM books", [], |r| r.get(0))
            .unwrap();
        assert_eq!(books, 3);
        assert!(
            entry
                .magnet
                .starts_with(&format!("magnet:?xt=urn:btih:{}", entry.infohash))
        );
        // Only one torrent file and one index entry exist.
        let torrents = std::fs::read_dir(&out)
            .unwrap()
            .flatten()
            .filter(|f| f.file_name().to_string_lossy().ends_with(".torrent"))
            .count();
        assert_eq!((torrents, load_index(&out).len()), (1, 1));
    }
}

#[cfg(test)]
mod batch_tests {
    use super::*;

    fn library(dir: &Path) -> (PathBuf, PathBuf) {
        let metadata = dir.join("metadata.db");
        let lib = dir.join("lib");
        Connection::open(&metadata)
            .unwrap()
            .execute_batch(
                "CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT, path TEXT);
                 CREATE TABLE data (book INTEGER, format TEXT, uncompressed_size INTEGER, name TEXT);
                 INSERT INTO books VALUES (1,'A','x/A (1)'),(2,'B','y/B (2)');
                 INSERT INTO data VALUES (1,'PDF',0,'A'),(2,'PDF',0,'B');",
            )
            .unwrap();
        for (folder, name, body) in [("x/A (1)", "A.pdf", 50usize), ("y/B (2)", "B.pdf", 30)] {
            std::fs::create_dir_all(lib.join(folder)).unwrap();
            std::fs::write(lib.join(folder).join(name), vec![1u8; body]).unwrap();
        }
        (metadata, lib)
    }

    fn files_of(out: &Path, entry: &Entry) -> Vec<String> {
        let data = std::fs::read(out.join(&entry.torrent_file)).unwrap();
        let text = String::from_utf8_lossy(&data).into_owned();
        [
            "metadata.db",
            "ocr.zip",
            "batches.json",
            "A.pdf",
            "B.pdf",
            "C.pdf",
        ]
        .into_iter()
        .filter(|name| text.contains(&format!("{}:{name}", name.len())))
        .map(str::to_owned)
        .collect()
    }

    #[test]
    fn ocr_snapshot_only_contains_current_text_and_catalogue() {
        use crate::ocr_status::{CacheKey, cache_file_name, mtime_ns};
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path();
        let (db, lib) = library(out);
        let cache = out.join("cache");
        std::fs::create_dir(&cache).unwrap();
        let build = || build_ocr(out, &db, &lib, &cache, &mut |_, _| {}, &|| false);
        assert!(build().is_err());
        assert!(load_ocr(out).is_empty());
        for (book_id, name, file) in [(1, "A", "x/A (1)/A.pdf"), (2, "B", "y/B (2)/B.pdf")] {
            let meta = lib.join(file).metadata().unwrap();
            let key = CacheKey {
                book_id,
                format: "PDF",
                name,
                size: meta.len(),
                mtime_ns: mtime_ns(&meta).unwrap() + u128::from(book_id == 2),
            };
            crate::ocr_cache::write(&cache, &cache_file_name(&key), br#"{"result":{"status":"ready","markdown_html":"<p>A &amp; B</p>","page_count":1,"pages_routed_to_ocr":1,"processing_time_ms":5}}"#).unwrap();
        }
        std::fs::write(
            out.join(OCR_INDEX),
            br#"[{"name":"pustaka-ocr-old","created":"2026-12-26T00:00:00Z","infohash":"legacy","magnet":"old","torrent_file":"old.torrent","bytes":1,"files":2,"piece_length":1,"pieces":1,"skipped":0}]"#,
        )
        .unwrap();
        assert!(load_ocr(out).is_empty());
        let entry = build().unwrap();
        assert_eq!(entry.files, 1);
        assert_eq!(entry.skipped, 1);
        assert_eq!(files_of(out, &entry), ["ocr.zip"]);
        assert_eq!(load_ocr(out), [entry.clone()]);
        let root = out.join("stage").join(&entry.name);
        let mut zip = zip::ZipArchive::new(File::open(root.join("ocr.zip")).unwrap()).unwrap();
        assert_eq!(zip.len(), 1);
        let mut text = String::new();
        zip.by_name("1/pdf.txt")
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "A & B\n");
        assert!(load_full(out).is_empty() && load_index(out).is_empty());
        assert!(out.join("watch").join(&entry.torrent_file).is_file());
        let metadata_entry = build_metadata(out, &db, &lib, &mut |_, _| {}, &|| false).unwrap();
        assert_eq!(metadata_entry.files, 1);
        assert_eq!(metadata_entry.skipped, 0);
        assert_eq!(files_of(out, &metadata_entry), ["metadata.db"]);
        assert_eq!(load_metadata(out), [metadata_entry.clone()]);
        let snapshot = Connection::open(
            out.join("stage")
                .join(&metadata_entry.name)
                .join("metadata.db"),
        )
        .unwrap();
        let books: i64 = snapshot
            .query_row("SELECT COUNT(*) FROM books", [], |row| row.get(0))
            .unwrap();
        assert_eq!(books, 2);
        build_library(out, &db, &lib, &mut |_, _| {}, &|| false).unwrap();
        assert!(
            std::fs::read_to_string(out.join("tracker-whitelist.txt"))
                .unwrap()
                .contains(&entry.infohash)
        );
        let allowed = std::fs::read_to_string(out.join("tracker-whitelist.txt")).unwrap();
        assert!(allowed.contains("legacy") && allowed.contains(&metadata_entry.infohash));
    }

    #[test]
    fn a_later_batch_holds_only_files_no_earlier_batch_has_and_old_batches_stay() {
        let dir = tempfile::tempdir().unwrap();
        let (metadata, lib) = library(dir.path());
        let out = dir.path().join("t");
        std::fs::create_dir_all(&out).unwrap();
        let first = build_library(&out, &metadata, &lib, &mut |_, _| {}, &|| false).unwrap();
        assert_eq!(
            files_of(&out, &first),
            ["metadata.db", "batches.json", "A.pdf", "B.pdf"]
        );
        // Nothing changed: no empty batch.
        let error = build_library(&out, &metadata, &lib, &mut |_, _| {}, &|| false).unwrap_err();
        assert!(error.starts_with("nothing new"), "{error}");
        assert_eq!(load_index(&out).len(), 1);
        assert!(!out.join("stage").join("pustaka-x").exists());
        // A new book (C) and book 2's PDF replaced by a file of another size.
        Connection::open(&metadata)
            .unwrap()
            .execute_batch(
                "INSERT INTO books VALUES (3,'C','z/C (3)'); INSERT INTO data VALUES (3,'PDF',0,'C');",
            )
            .unwrap();
        std::fs::create_dir_all(lib.join("z/C (3)")).unwrap();
        std::fs::write(lib.join("z/C (3)/C.pdf"), vec![9u8; 20]).unwrap();
        std::fs::write(lib.join("y/B (2)/B.pdf.new"), vec![7u8; 31]).unwrap();
        std::fs::rename(lib.join("y/B (2)/B.pdf.new"), lib.join("y/B (2)/B.pdf")).unwrap();
        let second = build_library(&out, &metadata, &lib, &mut |_, _| {}, &|| false).unwrap();
        assert_eq!(second.name, format!("{}-2", first.name));
        // Book 1 is already in the first batch, so it is not carried again.
        assert_eq!(
            files_of(&out, &second),
            ["metadata.db", "batches.json", "B.pdf", "C.pdf"]
        );
        assert_eq!(second.files, 4);
        // `batches.json` lists the batch before it.
        let listed: serde_json::Value = serde_json::from_slice(
            &std::fs::read(out.join("stage").join(&second.name).join("batches.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(listed[0]["name"], first.name);
        assert_eq!(listed[0]["infohash"], first.infohash);
        // The first batch's torrent, staging tree, watch copy and whitelist line all survive.
        assert!(out.join(&first.torrent_file).exists());
        assert!(
            out.join("stage")
                .join(&first.name)
                .join("1")
                .join("A.pdf")
                .exists()
        );
        assert!(out.join("watch").join(&first.torrent_file).exists());
        let whitelist = std::fs::read_to_string(out.join("tracker-whitelist.txt")).unwrap();
        assert!(whitelist.contains(&first.infohash) && whitelist.contains(&second.infohash));
        assert_eq!(load_index(&out).len(), 2);
        // Relink reaches both trees.
        assert_eq!(relink_all(&out, &metadata, &lib).unwrap().len(), 2);
    }

    #[test]
    fn a_batch_whose_file_listing_is_gone_stops_the_build_instead_of_guessing() {
        let dir = tempfile::tempdir().unwrap();
        let (metadata, lib) = library(dir.path());
        let out = dir.path().join("t");
        std::fs::create_dir_all(&out).unwrap();
        let first = build_library(&out, &metadata, &lib, &mut |_, _| {}, &|| false).unwrap();
        std::fs::remove_file(out.join(format!("{}.files.tsv", first.name))).unwrap();
        assert!(build_library(&out, &metadata, &lib, &mut |_, _| {}, &|| false).is_err());
        assert_eq!(load_index(&out).len(), 1);
    }

    #[test]
    fn the_full_torrent_holds_every_file_and_leaves_batches_alone() {
        let dir = tempfile::tempdir().unwrap();
        let (metadata, lib) = library(dir.path());
        let out = dir.path().join("t");
        std::fs::create_dir_all(&out).unwrap();
        let batch = build_library(&out, &metadata, &lib, &mut |_, _| {}, &|| false).unwrap();
        let full = build_full(&out, &metadata, &lib, &mut |_, _| {}, &|| false).unwrap();
        assert!(full.name.starts_with("pustaka-lengkap-"));
        assert_eq!(files_of(&out, &full), ["metadata.db", "A.pdf", "B.pdf"]);
        assert_eq!(full.files, 3);
        assert_eq!(load_index(&out), std::slice::from_ref(&batch));
        assert_eq!(load_full(&out), std::slice::from_ref(&full));
        let whitelist = std::fs::read_to_string(out.join("tracker-whitelist.txt")).unwrap();
        assert!(whitelist.contains(&batch.infohash) && whitelist.contains(&full.infohash));
        assert!(out.join("watch").join(&full.torrent_file).exists());
        // A second update keeps the first full torrent seeding, and a full torrent never counts as published.
        let again = build_full(&out, &metadata, &lib, &mut |_, _| {}, &|| false).unwrap();
        assert_eq!(again.name, format!("{}-2", full.name));
        assert!(
            out.join("stage")
                .join(&full.name)
                .join("1")
                .join("A.pdf")
                .exists()
        );
        assert_eq!(covered(&out).unwrap().len(), 2);
        assert_eq!(relink_all(&out, &metadata, &lib).unwrap().len(), 3);
    }

    fn write_feed(out: &Path, body: &str) {
        std::fs::create_dir_all(out.join("mutable")).unwrap();
        std::fs::write(out.join("mutable").join("feed.json"), body).unwrap();
    }

    #[test]
    fn the_mutable_pointer_is_read_from_the_sidecars_file_and_goes_stale_after_three_hours() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path();
        let key = "ab".repeat(32);
        let hash = "cd".repeat(20);
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-22T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert!(mutable_feed(out, now).is_none(), "no file yet");
        write_feed(
            out,
            &format!(
                r#"{{"public_key":"{key}","infohash":null,"seq":null,"published_at":null,"stored_on":null}}"#
            ),
        );
        assert!(mutable_feed(out, now).is_none(), "nothing published yet");
        write_feed(
            out,
            &format!(
                r#"{{"public_key":"{key}","infohash":"{hash}","seq":7,"published_at":"2026-12-22T10:00:00Z","stored_on":9}}"#
            ),
        );
        let fresh = mutable_feed(out, now).unwrap();
        assert!(fresh.fresh && fresh.seq == 7 && fresh.infohash == hash);
        assert!(
            fresh
                .magnet
                .starts_with(&format!("magnet:?xs=urn:btpk:{key}"))
        );
        assert!(!fresh.magnet.contains("xt="));
        write_feed(
            out,
            &format!(
                r#"{{"public_key":"{key}","infohash":"{hash}","seq":7,"published_at":"2026-12-22T08:00:00Z","stored_on":9}}"#
            ),
        );
        assert!(!mutable_feed(out, now).unwrap().fresh);
        // A key that is not 64 lower-case hex digits is never turned into a link.
        write_feed(
            out,
            &format!(
                r#"{{"public_key":"{}","infohash":"{hash}","seq":7,"published_at":"2026-12-22T10:00:00Z"}}"#,
                key.to_uppercase()
            ),
        );
        assert!(mutable_feed(out, now).is_none());
    }
}
