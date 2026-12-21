//! Source loader for the derived video full-text index.
//!
//! The checked-in frontend snapshot is read-only in the backend container. A rebuild replaces the separate Luxir
//! `video_chunks` collection; it never touches the Calibre library, the book index or `/tasks` history.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoRecord {
    pub id: String,
    /// Stable positive key from the catalogue sorted by id, independent of input file ordering.
    pub key: i64,
    pub title: String,
    /// Subtitle start time in seconds and one transcript paragraph.
    pub transcript: Vec<(i64, String)>,
}

fn title(video: &serde_json::Value) -> String {
    let first = video
        .get("title")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim();
    let provider = video
        .get("providerTitle")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim();
    let first = html_escape::decode_html_entities(first);
    let provider = html_escape::decode_html_entities(provider);
    match (first.is_empty(), provider.is_empty(), first == provider) {
        (true, true, _) => String::new(),
        (true, false, _) => provider.into_owned(),
        (false, true, _) | (false, false, true) => first.into_owned(),
        (false, false, false) => format!("{first}. {provider}"),
    }
}

fn transcript(path: &Path) -> Result<Vec<(i64, String)>, String> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("read {}: {error}", path.display())),
    };
    let data: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|error| format!("parse {}: {error}", path.display()))?;
    let lines = data
        .get("lines")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| format!("{} has no lines array", path.display()))?;
    lines
        .iter()
        .map(|line| {
            let fields = line
                .as_array()
                .ok_or_else(|| format!("{} has an invalid subtitle line", path.display()))?;
            let seconds = fields
                .first()
                .and_then(serde_json::Value::as_i64)
                .ok_or_else(|| format!("{} has an invalid subtitle timestamp", path.display()))?;
            let text = fields
                .get(1)
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| format!("{} has an invalid subtitle text", path.display()))?
                .trim();
            Ok((seconds.max(0), text.to_owned()))
        })
        .filter(|line| !matches!(line, Ok((_, text)) if text.is_empty()))
        .collect()
}

/// Load and sort the current video catalogue and every matching transcript. Missing caption files mean title-only
/// records; malformed catalogue JSON is an error so a rebuild cannot silently erase the existing search index.
pub fn load(data_directory: &Path) -> Result<Vec<VideoRecord>, String> {
    let catalogue = std::fs::read(data_directory.join("wordpress-videos.json"))
        .map_err(|error| format!("read video catalogue: {error}"))?;
    let value: serde_json::Value = serde_json::from_slice(&catalogue)
        .map_err(|error| format!("parse video catalogue: {error}"))?;
    let videos = value
        .get("videos")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "video catalogue has no videos array".to_owned())?;

    let mut entries = Vec::with_capacity(videos.len());
    for video in videos {
        let Some(id) = video.get("id").and_then(serde_json::Value::as_str) else {
            continue;
        };
        if id.is_empty()
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        {
            continue;
        }
        let text = title(video);
        if !text.is_empty() {
            entries.push((id.to_owned(), text));
        }
    }
    entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    if !videos.is_empty() && entries.is_empty() {
        return Err("video catalogue has no searchable titles".to_owned());
    }

    let transcript_directory = data_directory.join("video-transcripts");
    let mut seen = HashSet::with_capacity(entries.len());
    let mut records = Vec::with_capacity(entries.len());
    for (index, (id, title)) in entries.into_iter().enumerate() {
        if !seen.insert(id.clone()) {
            continue;
        }
        let key = i64::try_from(index + 1).map_err(|error| error.to_string())?;
        let transcript = transcript(&transcript_directory.join(format!("{id}.json")))?;
        let passages: usize = transcript
            .iter()
            .map(|(_, text)| {
                text.chars()
                    .count()
                    .div_ceil(crate::fulltext::VIDEO_CHUNK_CHARS)
            })
            .sum();
        if passages > crate::fulltext::VIDEO_TRANSCRIPT_STRIDE as usize {
            return Err(format!("video {id} has too many subtitle passages"));
        }
        records.push(VideoRecord {
            id,
            key,
            title,
            transcript,
        });
    }
    Ok(records)
}

/// Resolve the snapshot path from an explicit setting, or the existing book-slug mount.
pub fn data_directory() -> PathBuf {
    std::env::var("VIDEO_DATA_DIR")
        .ok()
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("BOOK_SLUGS_PATH")
                .and_then(|path| PathBuf::from(path).parent().map(Path::to_path_buf))
        })
        .unwrap_or_else(|| PathBuf::from("/app/calibre-web/seed-data"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_sorted_titles_and_matching_transcripts_deterministically() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("video-transcripts")).unwrap();
        std::fs::write(
            dir.path().join("wordpress-videos.json"),
            r#"{"videos":[{"id":"z-video","title":"Zulu","providerTitle":"Zulu: Provider"},{"id":"a-video","title":"Alpha","providerTitle":"Alpha"},{"id":"no-title","title":""}]}"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("video-transcripts/a-video.json"),
            r#"{"lang":"id","lines":[[5,"subtitle one"],[10,"  "]] }"#,
        )
        .unwrap();

        let records = load(dir.path()).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].id, "a-video");
        assert_eq!(records[0].key, 1);
        assert_eq!(records[0].title, "Alpha");
        assert_eq!(records[0].transcript, [(5, "subtitle one".to_owned())]);
        assert_eq!(records[1].id, "z-video");
        assert_eq!(records[1].key, 2);
        assert_eq!(records[1].title, "Zulu. Zulu: Provider");
        assert!(records[1].transcript.is_empty());
    }

    #[test]
    fn malformed_catalogue_is_rejected_before_index_replacement() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("wordpress-videos.json"), "{").unwrap();
        assert!(
            load(dir.path())
                .unwrap_err()
                .contains("parse video catalogue")
        );
    }
}
