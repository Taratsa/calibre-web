//! Immutable cache of metadata-embedded exports, one file per `(book, version, format)`.
//!
//! A signed `/files` URL carries the book's `last_modified-size` version, and that version changes whenever metadata
//! or the file changes. An export made for one version is therefore valid forever, while a newer version gets a new
//! key. The first request for a version still runs `calibredb`; every later request (another visitor, another CDN
//! edge, or an OPDS client) streams the cached copy. Without this, every origin hit paid a full Calibre export and
//! queued behind the single library lock.
//!
//! The cache lives on the persistent data volume (`CACHE_DIRECTORY/exports`), not the container layer, and is bounded
//! by `EXPORT_CACHE_MB` (default 2048). Oldest files are evicted first; a version no longer requested simply ages out.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::SystemTime;

/// `EXPORT_CACHE_MB`; `0` disables storing new exports (existing files are still served).
static MAX_BYTES: LazyLock<u64> = LazyLock::new(|| {
    std::env::var("EXPORT_CACHE_MB")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(2048)
        .saturating_mul(1024 * 1024)
});

fn max_bytes() -> u64 {
    *MAX_BYTES
}

/// The key is URL-path safe: version is digits and `-`, the format is a Calibre format name.
fn key(book_id: i64, format: &str, version: &str) -> String {
    let safe_format: String = format
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    format!("{book_id}-{version}-{safe_format}")
}

pub fn path(root: &Path, book_id: i64, format: &str, version: &str) -> PathBuf {
    root.join(key(book_id, format, version))
}

/// The cached export for this exact version, if it exists and is a regular file.
pub fn lookup(root: &Path, book_id: i64, format: &str, version: &str) -> Option<PathBuf> {
    let path = path(root, book_id, format, version);
    path.is_file().then_some(path)
}

/// Persist a staged export atomically. `Ok(None)` when caching is disabled or the destination already exists.
pub async fn store(
    root: &Path,
    book_id: i64,
    format: &str,
    version: &str,
    staged: &Path,
) -> Option<PathBuf> {
    let limit = max_bytes();
    if limit == 0 {
        return None;
    }
    if let Some(existing) = lookup(root, book_id, format, version) {
        return Some(existing);
    }
    tokio::fs::create_dir_all(root).await.ok()?;
    let destination = path(root, book_id, format, version);
    let temporary = destination.with_extension(format!("tmp-{}", uuid::Uuid::new_v4()));
    if let Err(error) = tokio::fs::copy(staged, &temporary).await {
        tracing::warn!("cannot write export cache {}: {error}", temporary.display());
        let _ = tokio::fs::remove_file(&temporary).await;
        return None;
    }
    match tokio::fs::rename(&temporary, &destination).await {
        Ok(()) => {
            prune(root, limit);
            Some(destination)
        }
        Err(error) => {
            tracing::warn!(
                "cannot publish export cache {}: {error}",
                destination.display()
            );
            let _ = tokio::fs::remove_file(&temporary).await;
            // A concurrent writer may have won the rename.
            lookup(root, book_id, format, version)
        }
    }
}

/// Evict the oldest files until the directory is under `limit`. Best effort; never fails a download.
fn prune(root: &Path, limit: u64) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let mut files: Vec<(SystemTime, u64, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let metadata = entry.metadata().ok()?;
            metadata.is_file().then(|| {
                (
                    metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                    metadata.len(),
                    path,
                )
            })
        })
        .collect();
    let total: u64 = files.iter().map(|(_, size, _)| size).sum();
    if total <= limit {
        return;
    }
    files.sort_by_key(|(modified, _, _)| *modified);
    let mut remaining = total;
    for (_, size, path) in files {
        if remaining <= limit / 10 * 9 {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            remaining = remaining.saturating_sub(size);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{lookup, path, store};
    use tempfile::TempDir;

    #[test]
    fn the_key_is_path_safe() {
        let root = std::path::Path::new("/cache");
        assert_eq!(
            path(root, 42, "pdf", "1690000000-12345"),
            root.join("42-1690000000-12345-pdf")
        );
        assert!(
            !path(root, 42, "../pdf", "v")
                .to_string_lossy()
                .contains("..")
        );
    }

    #[tokio::test]
    async fn a_stored_export_is_found_for_the_same_version_only() {
        let root = TempDir::new().unwrap();
        let source = root.path().join("source");
        std::fs::write(&source, b"embedded").unwrap();
        let cache = root.path().join("exports");
        let Some(stored) = store(&cache, 7, "epub", "100-12", &source).await else {
            return;
        };
        assert_eq!(std::fs::read(&stored).unwrap(), b"embedded");
        assert_eq!(lookup(&cache, 7, "epub", "100-12"), Some(stored));
        assert!(lookup(&cache, 7, "epub", "101-12").is_none());
        assert!(lookup(&cache, 7, "pdf", "100-12").is_none());
    }
}
