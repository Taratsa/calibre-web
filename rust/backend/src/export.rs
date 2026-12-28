//! Read one Calibre snapshot through the `calibre` crate and embed it in a new file. Never open the library for
//! writing.
mod epub;
mod pdf;

use crate::oai::escape;
use crate::{AppState, export_cache, settings, signing};
use anyhow::{Context, Result, bail, ensure};
use calibre::{BookId, Library, OpenOptions};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tempfile::TempDir;

#[derive(Default, Debug, PartialEq)]
struct Book {
    id: i64,
    title: String,
    title_sort: String,
    author_sort: String,
    uuid: String,
    pubdate: String,
    timestamp: String,
    modified: String,
    comments: String,
    publisher: String,
    series: String,
    series_index: f64,
    rating: i64,
    authors: Vec<String>,
    tags: Vec<String>,
    languages: Vec<String>,
    identifiers: Vec<(String, String)>,
    has_cover: bool,
}

fn date(value: Option<&str>) -> String {
    value
        .filter(|value| !value.starts_with("0101-01-01"))
        .and_then(|value| signing::epoch(value).ok())
        .and_then(|seconds| chrono::DateTime::from_timestamp(seconds, 0))
        .map(|date| date.to_rfc3339())
        .unwrap_or_default()
}

fn convert(catalog: &calibre::Book) -> Book {
    Book {
        id: catalog.id.get(),
        title: catalog.title.clone(),
        title_sort: catalog.sort.clone().unwrap_or_default(),
        author_sort: catalog.author_sort.clone().unwrap_or_default(),
        uuid: catalog.uuid.clone().unwrap_or_default(),
        pubdate: date(catalog.publication_date.as_deref()),
        timestamp: date(catalog.timestamp.as_deref()),
        modified: date(Some(&catalog.last_modified)),
        comments: catalog.comments.clone().unwrap_or_default(),
        publisher: catalog
            .publisher
            .as_ref()
            .map(|publisher| publisher.name.clone())
            .unwrap_or_default(),
        series: catalog
            .series
            .as_ref()
            .map(|series| series.name.clone())
            .unwrap_or_default(),
        series_index: catalog.series.as_ref().map_or(1.0, |series| series.index),
        rating: catalog.rating.map_or(0, |rating| i64::from(rating.get())),
        authors: catalog
            .authors
            .iter()
            .map(|author| author.name.clone())
            .collect(),
        tags: catalog.tags.iter().map(|tag| tag.name.clone()).collect(),
        languages: catalog
            .languages
            .iter()
            .map(|language| {
                isolang::Language::from_639_3(&language.code)
                    .and_then(|language| language.to_639_1())
                    .map_or_else(|| language.code.clone(), str::to_owned)
            })
            .collect(),
        identifiers: catalog
            .identifiers
            .iter()
            .filter_map(|identifier| {
                let kind = identifier.kind.trim().to_ascii_lowercase();
                let value = identifier.value.trim().replace(',', "|");
                (!kind.is_empty() && !value.is_empty()).then_some((kind, value))
            })
            .collect(),
        has_cover: catalog.cover_path.is_some(),
    }
}

type FileIdentity = (u64, u64, u64, i64, i64, i64, i64);

#[derive(PartialEq)]
struct Snapshot {
    book: Book,
    source: PathBuf,
    identity: FileIdentity,
    cover: Option<(PathBuf, FileIdentity)>,
    stored_size: u64,
    last_modified: String,
}

fn fingerprint(metadata: &std::fs::Metadata) -> FileIdentity {
    (
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        metadata.mtime(),
        metadata.mtime_nsec(),
        metadata.ctime(),
        metadata.ctime_nsec(),
    )
}

fn snapshot(
    library: &Library,
    metadata_dir: &Path,
    files: &Path,
    id: i64,
    format: &str,
) -> Result<Snapshot> {
    let mut catalog = library.books().get(BookId::new(id))?;
    // The crate resolves book files beside metadata.db; Calibre's "separate book files" setting puts them elsewhere.
    if files != metadata_dir {
        let root = metadata_dir.canonicalize()?;
        let paths = catalog.formats.iter_mut().map(|entry| &mut entry.path);
        for path in paths.chain(catalog.cover_path.iter_mut()) {
            *path = files.join(path.strip_prefix(&root)?);
        }
    }
    let entry = catalog
        .formats
        .iter()
        .find(|entry| entry.format.eq_ignore_ascii_case(format))
        .with_context(|| format!("book {id} has no {format} format"))?;
    let metadata = std::fs::metadata(&entry.path)
        .with_context(|| format!("cannot read {}", entry.path.display()))?;
    ensure!(
        metadata.is_file(),
        "{} is not a regular file",
        entry.path.display()
    );
    ensure!(
        metadata.len() == entry.stored_size,
        "{} size does not match metadata.db",
        entry.path.display()
    );
    let cover = match &catalog.cover_path {
        None => None,
        Some(path) => match std::fs::metadata(path) {
            Ok(metadata) if metadata.is_file() => Some((path.clone(), fingerprint(&metadata))),
            Ok(_) => bail!("cover {} is not a regular file", path.display()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error).with_context(|| format!("cannot inspect {}", path.display()));
            }
        },
    };
    Ok(Snapshot {
        book: convert(&catalog),
        source: entry.path.clone(),
        identity: fingerprint(&metadata),
        cover,
        stored_size: entry.stored_size,
        last_modified: catalog.last_modified,
    })
}

fn open(library: &Path) -> calibre::Result<Library> {
    Library::open_with(
        library,
        OpenOptions::new().busy_timeout(Duration::from_secs(5)),
    )
}

struct Input {
    /// Holds `metadata.db`.
    library: PathBuf,
    /// Holds the book folders; the same directory unless the split setting is on.
    files: PathBuf,
    id: i64,
    format: String,
    version: Option<String>,
}

impl Input {
    fn render(&self, target: &Path) -> Result<()> {
        let library = open(&self.library)?;
        let before = snapshot(&library, &self.library, &self.files, self.id, &self.format)?;
        if let Some(version) = &self.version {
            let size = i64::try_from(before.stored_size).ok();
            ensure!(
                signing::version(Some(&before.last_modified), size)
                    .as_ref()
                    .ok()
                    == Some(version),
                "book changed before export"
            );
        }
        match self.format.as_str() {
            "pdf" => pdf::write(&before.source, target, &before.book)?,
            "epub" => epub::write(
                &before.source,
                target,
                &before.book,
                before.cover.as_ref().map(|(path, _)| path.as_path()),
            )?,
            _ => bail!("expected pdf or epub"),
        }
        let after = snapshot(&library, &self.library, &self.files, self.id, &self.format)?;
        ensure!(before == after, "book changed during export");
        Ok(())
    }
}

/// Operator export; publish only complete output and never overwrite an existing file.
pub fn to_file(
    library: &Path,
    files: &Path,
    id: i64,
    format: &str,
    destination: &Path,
) -> Result<()> {
    let parent = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    ensure!(
        !parent.canonicalize()?.starts_with(library.canonicalize()?)
            && !parent.canonicalize()?.starts_with(files.canonicalize()?),
        "choose a destination outside the library"
    );
    let tmp = TempDir::new_in(parent)?;
    let target = tmp.path().join("export");
    Input {
        library: library.into(),
        files: files.into(),
        id,
        format: format.to_ascii_lowercase(),
        version: None,
    }
    .render(&target)?;
    std::fs::hard_link(target, destination)?;
    Ok(())
}

pub(crate) struct Prepared {
    pub path: PathBuf,
    _staging: Option<TempDir>,
}

pub(crate) enum Outcome {
    Ready(Prepared),
    Busy,
    Failed,
}

/// Return free heap pages to the OS after a large export. Linux/glibc only; no-op elsewhere.
pub(crate) fn release_unused_heap() {
    #[cfg(target_env = "gnu")]
    {
        // SAFETY: `malloc_trim` takes no pointers and is safe to call at any time from any thread.
        unsafe {
            libc::malloc_trim(0);
        }
    }
}

fn is_busy(error: &anyhow::Error) -> bool {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<calibre::Error>())
        .any(|cause| {
            matches!(
                cause,
                calibre::Error::Database { message, .. }
                    if message.contains("database is locked")
                        || message.contains("database table is locked")
                        || message.contains("database is busy")
            )
        })
}

#[tracing::instrument(level = "debug", skip(state, settings))]
pub(crate) async fn prepare(
    state: &std::sync::Arc<AppState>,
    settings: &settings::Settings,
    id: i64,
    format: &str,
    version: Option<&str>,
) -> Outcome {
    let root = state.cache_directory.join("exports");
    let cached = || version.and_then(|value| export_cache::lookup(&root, id, format, value));
    if let Some(path) = cached() {
        return Outcome::Ready(Prepared {
            path,
            _staging: None,
        });
    }
    let permit = state
        .exports
        .clone()
        .acquire_owned()
        .await
        .expect("export semaphore open");
    if let Some(path) = cached() {
        return Outcome::Ready(Prepared {
            path,
            _staging: None,
        });
    }
    let input = Input {
        library: settings.calibre_dir.clone(),
        files: settings.book_path().into(),
        id,
        format: format.to_owned(),
        version: version.map(str::to_owned),
    };
    let result = tokio::task::spawn_blocking(move || -> Result<_> {
        let tmp = TempDir::new()?;
        let path = tmp.path().join(format!("book.{}", input.format));
        let rendered = input.render(&path);
        // lopdf holds a parsed document and then drops it; glibc keeps the freed pages in its arenas, so a single
        // 189 MB PDF can leave the server RSS hundreds of MB above its earlier level until the next restart.
        release_unused_heap();
        rendered?;
        Ok((permit, tmp, path))
    })
    .await;
    let (_permit, tmp, path) = match result {
        Ok(Ok(done)) => done,
        Ok(Err(error)) => {
            tracing::warn!(id, format, "metadata export: {error:#}");
            if is_busy(&error) {
                return Outcome::Busy;
            }
            return Outcome::Failed;
        }
        Err(error) => {
            tracing::error!(id, "export worker: {error}");
            return Outcome::Failed;
        }
    };
    if let Some(version) = version
        && let Some(path) = export_cache::store(&root, id, format, version, &path).await
    {
        return Outcome::Ready(Prepared {
            path,
            _staging: None,
        });
    }
    Outcome::Ready(Prepared {
        path,
        _staging: Some(tmp),
    })
}
