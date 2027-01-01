//! The OCR result files under `OCR_CACHE_DIR`: one per book and format, named `<book id>-<sha256 of the request>.json`.
//!
//! Since 2026-12-18 a file is stored zstd-compressed as `<name>.zst`. The logical name, the one
//! `ocr_status::cache_file_name` computes and the corpus manifest records, stays `.json`: it is the identity of the
//! entry, and `.zst` is only how the bytes sit on disk. A plain `.json` file is still read (an older build wrote it,
//! or it is not migrated yet), so nothing has to be converted before the new code runs. Every reader and writer of
//! these files goes through this module.
//!
//! Measured on the real cache (30,539 files, 2.157 GB): zstd level 9 gives 0.672 GB (3.2x) against 0.730 GB at
//! level 3, and reading one book costs about 0.1 ms more than the plain file (0.29 ms against 0.19 ms with the parse).

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

/// zstd level for new files. A write is one document per OCR run, so the slower level costs nothing that matters.
pub const LEVEL: i32 = 9;

/// A decoded file larger than this is refused instead of allocated. The largest real file is 14.7 MB.
const MAX_DECODED: u64 = 512 << 20;

const SUFFIX: &str = ".zst";

/// The logical name (`....json`) of a cache file, or `None` for anything else: a dotfile (a temporary file), another
/// extension, or a `.zst` of something that is not `.json`.
pub fn logical_name(file: &str) -> Option<&str> {
    if file.starts_with('.') {
        return None;
    }
    let name = file.strip_suffix(SUFFIX).unwrap_or(file);
    name.ends_with(".json").then_some(name)
}

pub fn compressed_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}{SUFFIX}"))
}

/// The file that holds `name`: the compressed one, else a plain legacy one.
pub fn locate(dir: &Path, name: &str) -> Option<PathBuf> {
    let compressed = compressed_path(dir, name);
    if compressed.is_file() {
        return Some(compressed);
    }
    let plain = dir.join(name);
    plain.is_file().then_some(plain)
}

pub fn exists(dir: &Path, name: &str) -> bool {
    locate(dir, name).is_some()
}

pub fn is_compressed(path: &Path) -> bool {
    path.extension().is_some_and(|extension| extension == "zst")
}

pub fn decode(bytes: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    zstd::Decoder::new(bytes)?
        .take(MAX_DECODED + 1)
        .read_to_end(&mut out)?;
    if out.len() as u64 > MAX_DECODED {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "decoded OCR cache file is too large",
        ));
    }
    Ok(out)
}

pub fn encode(bytes: &[u8]) -> std::io::Result<Vec<u8>> {
    zstd::bulk::compress(bytes, LEVEL)
}

/// The JSON bytes of a cache file, decompressing when it is a `.zst`.
pub fn read_bytes(path: &Path) -> std::io::Result<Vec<u8>> {
    let bytes = std::fs::read(path)?;
    if is_compressed(path) {
        decode(&bytes)
    } else {
        Ok(bytes)
    }
}

/// The JSON bytes of the entry `name`, from whichever file holds it.
pub fn read_named(dir: &Path, name: &str) -> std::io::Result<Vec<u8>> {
    match locate(dir, name) {
        Some(path) => read_bytes(&path),
        None => Err(std::io::ErrorKind::NotFound.into()),
    }
}

/// Write `json` as `<name>.zst` through a temporary file and a rename, then drop a plain file of the same name, so a
/// reader sees the old entry or the new one and never half of either. Returns the path written.
pub fn write(dir: &Path, name: &str, json: &[u8]) -> std::io::Result<PathBuf> {
    let path = compressed_path(dir, name);
    let temporary = dir.join(format!(".{name}{SUFFIX}.{}.tmp", std::process::id()));
    let result =
        std::fs::write(&temporary, encode(json)?).and_then(|()| std::fs::rename(&temporary, &path));
    if let Err(error) = result {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    let _ = std::fs::remove_file(dir.join(name));
    Ok(path)
}

/// Delete the entry `name` in both of its forms.
pub fn remove(dir: &Path, name: &str) -> std::io::Result<()> {
    let mut outcome = Ok(());
    for path in [compressed_path(dir, name), dir.join(name)] {
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => outcome = Err(error),
        }
    }
    outcome
}

/// Every entry of the directory as `(logical name, file)`, one per name. When a name has both forms (an interrupted
/// migration) the compressed file wins, so a reader never counts a book twice.
pub fn files(dir: &Path) -> Vec<(String, PathBuf)> {
    files_with_prefix(dir, "")
}

/// [`files`], limited to logical names starting with `prefix` (`"<book id>-"` for one book): other entries are
/// skipped before anything is allocated or indexed for them.
pub fn files_with_prefix(dir: &Path, prefix: &str) -> Vec<(String, PathBuf)> {
    let Ok(read) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: BTreeMap<String, PathBuf> = BTreeMap::new();
    for entry in read.flatten() {
        let file = entry.file_name();
        let Some(name) = file
            .to_str()
            .and_then(logical_name)
            .filter(|name| name.starts_with(prefix))
        else {
            continue;
        };
        let path = entry.path();
        match found.get(name) {
            Some(existing) if is_compressed(existing) => {}
            _ => {
                found.insert(name.to_owned(), path);
            }
        }
    }
    found.into_iter().collect()
}

/// What `migrate` did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Migration {
    /// Plain files turned into `.zst` (or that would be, in a dry run).
    pub converted: usize,
    /// A `.zst` of the same name already held identical bytes; the plain file was removed.
    pub already: usize,
    /// A `.zst` of the same name differs from the plain file: both are kept and need a look.
    pub conflicts: usize,
    /// Could not be read, compressed, verified or replaced; the plain file is untouched unless said otherwise.
    pub failed: usize,
    pub bytes_before: u64,
    pub bytes_after: u64,
}

/// Convert every plain `.json` entry to `.zst` in place. Each file is compressed, decompressed again and compared
/// with the original before anything is written; the new file keeps the old file's modification time (the reader
/// pages, the sitemap's `lastmod` and the OCR statistics all use it) and the plain file is removed only after the
/// rename. `dry_run` does everything except write and delete. `progress(done, total)` runs after every file.
pub fn migrate(
    dir: &Path,
    dry_run: bool,
    mut progress: impl FnMut(usize, usize),
) -> std::io::Result<Migration> {
    let mut plain: Vec<String> = Vec::new();
    for entry in std::fs::read_dir(dir)?.flatten() {
        let file = entry.file_name();
        if let Some(name) = file.to_str()
            && logical_name(name) == Some(name)
        {
            plain.push(name.to_owned());
        }
    }
    plain.sort();
    let total = plain.len();
    let mut report = Migration::default();
    for (index, name) in plain.iter().enumerate() {
        migrate_one(dir, name, dry_run, &mut report);
        progress(index + 1, total);
    }
    Ok(report)
}

fn migrate_one(dir: &Path, name: &str, dry_run: bool, report: &mut Migration) {
    let path = dir.join(name);
    let (Ok(original), Ok(modified)) = (
        std::fs::read(&path),
        std::fs::metadata(&path).and_then(|meta| meta.modified()),
    ) else {
        report.failed += 1;
        return;
    };
    report.bytes_before += original.len() as u64;
    let target = compressed_path(dir, name);
    if target.is_file() {
        match read_bytes(&target) {
            Ok(existing) if existing == original => {
                report.already += 1;
                report.bytes_after += std::fs::metadata(&target).map_or(0, |meta| meta.len());
                if !dry_run && std::fs::remove_file(&path).is_err() {
                    report.failed += 1;
                }
            }
            _ => report.conflicts += 1,
        }
        return;
    }
    let Ok(compressed) = encode(&original) else {
        report.failed += 1;
        return;
    };
    if !decode(&compressed).is_ok_and(|back| back == original) {
        report.failed += 1;
        return;
    }
    report.bytes_after += compressed.len() as u64;
    if dry_run {
        report.converted += 1;
        return;
    }
    let temporary = dir.join(format!(".{name}{SUFFIX}.{}.tmp", std::process::id()));
    let written = std::fs::write(&temporary, &compressed).and_then(|()| {
        std::fs::File::options()
            .write(true)
            .open(&temporary)?
            .set_modified(modified)
    });
    if written.is_err() || std::fs::rename(&temporary, &target).is_err() {
        let _ = std::fs::remove_file(&temporary);
        report.failed += 1;
        return;
    }
    if std::fs::remove_file(&path).is_err() {
        report.failed += 1;
        return;
    }
    report.converted += 1;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    const JSON: &str = "{\"request\": {\"format\": \"PDF\"}, \"result\": {\"status\": \"ready\", \"markdown_html\": \"<p>Halaman \u{e9}</p>\"}}";

    #[test]
    fn only_json_and_json_zst_are_cache_entries() {
        assert_eq!(logical_name("7-ab.json"), Some("7-ab.json"));
        assert_eq!(logical_name("7-ab.json.zst"), Some("7-ab.json"));
        assert_eq!(logical_name(".7-ab.json.zst.123.tmp"), None);
        assert_eq!(logical_name(".7-ab.json"), None);
        assert_eq!(logical_name("7-ab.zst"), None);
        assert_eq!(logical_name("7-ab.txt"), None);
        assert_eq!(logical_name("broken.json.zst.bak"), None);
    }

    #[test]
    fn a_write_is_compressed_replaces_the_plain_file_and_reads_back_exactly() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("7-ab.json"), "old").unwrap();
        let path = write(dir.path(), "7-ab.json", JSON.as_bytes()).unwrap();
        assert_eq!(path, dir.path().join("7-ab.json.zst"));
        assert!(!dir.path().join("7-ab.json").exists());
        assert_eq!(
            read_named(dir.path(), "7-ab.json").unwrap(),
            JSON.as_bytes()
        );
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left, ["7-ab.json.zst"], "no temporary file is left");
    }

    #[test]
    fn a_plain_file_is_still_read_and_the_compressed_one_wins_when_both_exist() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("1-a.json"), "plain").unwrap();
        assert_eq!(read_named(dir.path(), "1-a.json").unwrap(), b"plain");
        std::fs::write(dir.path().join("1-a.json.zst"), encode(b"packed").unwrap()).unwrap();
        assert_eq!(read_named(dir.path(), "1-a.json").unwrap(), b"packed");
        std::fs::write(dir.path().join("2-b.json"), "only plain").unwrap();
        let listed = files(dir.path());
        let names: Vec<_> = listed.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["1-a.json", "2-b.json"], "one entry per name");
        assert!(is_compressed(&listed[0].1) && !is_compressed(&listed[1].1));
        assert_eq!(
            read_named(dir.path(), "3-c.json").unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
    }

    #[test]
    fn damaged_compressed_files_are_errors_not_panics() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("1-a.json.zst"), b"not zstd at all").unwrap();
        assert!(read_named(dir.path(), "1-a.json").is_err());
        let packed = encode(JSON.as_bytes()).unwrap();
        std::fs::write(dir.path().join("2-b.json.zst"), &packed[..packed.len() / 2]).unwrap();
        assert!(read_named(dir.path(), "2-b.json").is_err());
    }

    #[test]
    fn remove_deletes_both_forms() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("1-a.json"), "x").unwrap();
        std::fs::write(dir.path().join("1-a.json.zst"), "y").unwrap();
        remove(dir.path(), "1-a.json").unwrap();
        remove(dir.path(), "1-a.json").unwrap();
        assert!(files(dir.path()).is_empty());
    }

    #[test]
    fn migration_keeps_bytes_and_modification_time_and_removes_the_plain_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("5-x.json");
        std::fs::write(&path, JSON).unwrap();
        let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old)
            .unwrap();
        std::fs::write(dir.path().join(".5-x.json.1.tmp"), "ignored").unwrap();
        std::fs::write(dir.path().join("corpus.json.pre-v14"), "ignored").unwrap();

        let dry = migrate(dir.path(), true, |_, _| {}).unwrap();
        assert_eq!((dry.converted, dry.failed), (1, 0));
        assert!(path.exists(), "a dry run writes and deletes nothing");
        assert!(!dir.path().join("5-x.json.zst").exists());

        let mut seen = Vec::new();
        let report = migrate(dir.path(), false, |done, total| seen.push((done, total))).unwrap();
        assert_eq!(
            (
                report.converted,
                report.already,
                report.conflicts,
                report.failed
            ),
            (1, 0, 0, 0)
        );
        assert_eq!(seen, [(1, 1)]);
        assert!(!path.exists());
        let packed = dir.path().join("5-x.json.zst");
        assert_eq!(read_bytes(&packed).unwrap(), JSON.as_bytes());
        assert_eq!(std::fs::metadata(&packed).unwrap().modified().unwrap(), old);
        assert_eq!(report.bytes_before, JSON.len() as u64);

        let again = migrate(dir.path(), false, |_, _| {}).unwrap();
        assert_eq!(
            again,
            Migration::default(),
            "nothing plain is left to convert"
        );
    }

    #[test]
    fn migration_never_deletes_a_plain_file_whose_compressed_twin_differs() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("1-a.json"), "version one").unwrap();
        std::fs::write(
            dir.path().join("1-a.json.zst"),
            encode(b"version two").unwrap(),
        )
        .unwrap();
        std::fs::write(dir.path().join("2-b.json"), "same").unwrap();
        std::fs::write(dir.path().join("2-b.json.zst"), encode(b"same").unwrap()).unwrap();
        let report = migrate(dir.path(), false, |_, _| {}).unwrap();
        assert_eq!(
            (report.conflicts, report.already, report.converted),
            (1, 1, 0)
        );
        assert!(
            dir.path().join("1-a.json").exists(),
            "the conflict is left for a person"
        );
        assert!(
            !dir.path().join("2-b.json").exists(),
            "an identical twin is a safe delete"
        );
    }
}
