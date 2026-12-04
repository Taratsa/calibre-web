//! Manticore Search writer for the full-text index: create the table, replace or delete one book format, list books.
//!
//! A port of `cps/fulltext_store.py` (deleted 2026-11-30). The index is derived data (rebuilt from the OCR/EPUB cache
//! by the admin button), so nothing here is a source of truth and every failure is a [`FulltextError`] rather than a
//! panic. Manticore has no authentication; it is only reachable on the internal `search_net` network.
//!
//! Timeouts follow Flask's: a hung socket must never hold a request, so connecting is capped at 2 s, a query at 8 s and
//! a write at 120 s (a bulk of 1,000 chunks is the slow case).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::fulltext::{self, TABLE};

pub const BULK_DOCUMENTS: usize = 1000;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const QUERY_TIMEOUT: Duration = Duration::from_secs(8);
const WRITE_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone)]
pub struct FulltextError(pub String);

impl std::fmt::Display for FulltextError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for FulltextError {}

fn unavailable<T>(message: impl Into<String>) -> Result<T, FulltextError> {
    Err(FulltextError(message.into()))
}

pub struct Manticore {
    base: String,
    client: reqwest::Client,
    table_ready: AtomicBool,
    video_table_ready: AtomicBool,
    /// One lock per book: two writers replacing the same book must not interleave their delete and insert, while
    /// different books are written in parallel (the full reindex does exactly that).
    book_locks: Mutex<HashMap<i64, Arc<tokio::sync::Mutex<()>>>>,
}

impl Manticore {
    /// `None` when `MANTICORE_URL` is unset or empty: full-text search is then not configured.
    pub fn from_env() -> Option<Arc<Self>> {
        let base = std::env::var("MANTICORE_URL")
            .ok()?
            .trim()
            .trim_end_matches('/')
            .to_owned();
        if base.is_empty() {
            return None;
        }
        let client = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
            .ok()?;
        Some(Arc::new(Self {
            base,
            client,
            table_ready: AtomicBool::new(false),
            video_table_ready: AtomicBool::new(false),
            book_locks: Mutex::new(HashMap::new()),
        }))
    }
    fn book_lock(&self, book_id: i64) -> Arc<tokio::sync::Mutex<()>> {
        self.book_locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(book_id)
            .or_default()
            .clone()
    }
    /// One SQL statement; returns its rows. `total` is unused here (the reindex counts locally).
    async fn sql(
        &self,
        query: &str,
        timeout: Duration,
    ) -> Result<Vec<serde_json::Value>, FulltextError> {
        let response = self
            .client
            .post(format!("{}/sql?mode=raw", self.base))
            .form(&[("query", query)])
            .timeout(timeout)
            .send()
            .await
            .map_err(|error| FulltextError(error.to_string()))?;
        let payload: serde_json::Value = match response.json().await {
            Ok(value) => value,
            Err(error) => {
                self.table_ready.store(false, Ordering::Relaxed);
                return unavailable(error.to_string());
            }
        };
        let result = match payload {
            serde_json::Value::Array(mut answers) if !answers.is_empty() => answers.remove(0),
            other => other,
        };
        if !result.is_object() {
            return unavailable(format!("unexpected answer: {result}"));
        }
        // Manticore answers `"error": ""` on success; only a non-empty string is a failure (Python's `if result.get("error")`).
        if let Some(error) = result
            .get("error")
            .and_then(|value| value.as_str())
            .filter(|text| !text.is_empty())
        {
            self.table_ready.store(false, Ordering::Relaxed);
            return unavailable(error.chars().take(200).collect::<String>());
        }
        Ok(result
            .get("data")
            .and_then(|value| value.as_array())
            .cloned()
            .unwrap_or_default())
    }

    async fn bulk(&self, lines: &[String]) -> Result<(), FulltextError> {
        let mut body = lines.join("\n");
        body.push('\n');
        let response = self
            .client
            .post(format!("{}/bulk", self.base))
            .header(reqwest::header::CONTENT_TYPE, "application/x-ndjson")
            .body(body)
            .timeout(WRITE_TIMEOUT)
            .send()
            .await
            .map_err(|error| FulltextError(error.to_string()))?;
        let payload: serde_json::Value = response
            .json()
            .await
            .map_err(|error| FulltextError(error.to_string()))?;
        // Manticore versions report per-document errors either as a boolean or as a non-empty list.
        let failed = payload.get("errors").is_some_and(|value| {
            value.as_bool() == Some(true)
                || value.as_array().is_some_and(|errors| !errors.is_empty())
        }) || payload
            .get("error")
            .and_then(|value| value.as_str())
            .is_some_and(|error| !error.is_empty());
        if failed {
            return unavailable(payload.to_string().chars().take(300).collect::<String>());
        }
        Ok(())
    }

    pub async fn ensure_table(&self) -> Result<(), FulltextError> {
        if self.table_ready.load(Ordering::Relaxed) {
            return Ok(());
        }
        self.sql(&fulltext::create_table_sql(), QUERY_TIMEOUT)
            .await?;
        self.table_ready.store(true, Ordering::Relaxed);
        Ok(())
    }

    pub async fn ensure_video_table(&self) -> Result<(), FulltextError> {
        if self.video_table_ready.load(Ordering::Relaxed) {
            return Ok(());
        }
        self.sql(&fulltext::create_video_table_sql(), QUERY_TIMEOUT)
            .await?;
        self.video_table_ready.store(true, Ordering::Relaxed);
        Ok(())
    }

    /// Rebuild the independent derived video table wholesale; its source is the checked-in catalogue/transcripts.
    pub async fn rebuild_videos(
        &self,
        records: &[crate::video_index::VideoRecord],
    ) -> Result<(usize, usize), FulltextError> {
        self.ensure_video_table().await?;
        self.sql(
            &format!("truncate table {}", fulltext::VIDEO_TABLE),
            WRITE_TIMEOUT,
        )
        .await?;
        let mut batch = Vec::with_capacity(BULK_DOCUMENTS);
        let mut passages = 0;
        for record in records {
            let (video_id, video_key, title, transcript) = (
                &record.id,
                &record.key,
                record.title.as_str(),
                &record.transcript,
            );
            let mut sequence = [0_usize; 2];
            for (kind, text, timestamp) in std::iter::once((0_usize, title, 0_i64)).chain(
                transcript
                    .iter()
                    .map(|(ts, text)| (1_usize, text.as_str(), *ts)),
            ) {
                for body in fulltext::chunk_video_text(text, fulltext::VIDEO_CHUNK_CHARS) {
                    let seq = sequence[kind];
                    let id = fulltext::video_chunk_id(*video_key, kind as i64, seq).ok_or_else(
                        || FulltextError(format!("video {video_id} has too many passages")),
                    )?;
                    batch.push(
                        serde_json::json!({"insert": {"index": fulltext::VIDEO_TABLE, "id": id,
                        "doc": {"body": body, "video_id": video_id, "video_key": video_key,
                                "kind": kind, "ts": timestamp, "seq": seq}}})
                        .to_string(),
                    );
                    sequence[kind] += 1;
                    passages += 1;
                    if batch.len() == BULK_DOCUMENTS {
                        self.bulk(&batch).await?;
                        batch.clear();
                    }
                }
            }
        }
        if !batch.is_empty() {
            self.bulk(&batch).await?;
        }
        Ok((records.len(), passages))
    }

    async fn delete_range(&self, low: i64, high: i64) -> Result<(), FulltextError> {
        self.ensure_table().await?;
        self.sql(
            &format!("delete from {TABLE} where id >= {low} and id <= {high}"),
            WRITE_TIMEOUT,
        )
        .await
        .map(|_| ())
    }

    /// Remove every chunk of a book (an id range, so no scan).
    pub async fn delete_book(&self, book_id: i64) -> Result<(), FulltextError> {
        let lock = self.book_lock(book_id);
        let _guard = lock.lock().await;
        let (low, high) = fulltext::id_range(book_id, None)
            .ok_or_else(|| FulltextError("unknown book range".to_owned()))?;
        self.delete_range(low, high).await
    }

    pub async fn delete_format(
        &self,
        book_id: i64,
        book_format: &str,
    ) -> Result<(), FulltextError> {
        let lock = self.book_lock(book_id);
        let _guard = lock.lock().await;
        let (low, high) = fulltext::id_range(book_id, Some(book_format))
            .ok_or_else(|| FulltextError(format!("unknown format {book_format}")))?;
        self.delete_range(low, high).await
    }

    /// Replace the chunks of one format of a book; returns the number of chunks written.
    #[tracing::instrument(
        level = "debug",
        skip(self, markup),
        fields(book_id, format = %book_format, markup_bytes = markup.len())
    )]
    pub async fn replace_format(
        &self,
        book_id: i64,
        book_format: &str,
        markup: &str,
    ) -> Result<usize, FulltextError> {
        let index = fulltext::format_index(book_format)
            .ok_or_else(|| FulltextError(format!("unknown format {book_format}")))?;
        let chunks = fulltext::chunk_text(markup, fulltext::CHUNK_CHARS);
        let lines: Vec<String> = chunks
            .iter()
            .enumerate()
            .map(|(sequence, body)| {
                let id =
                    fulltext::chunk_id(book_id, book_format, sequence as i64).unwrap_or_default();
                serde_json::json!({"insert": {"index": TABLE, "id": id,
                    "doc": {"body": body, "book": book_id, "fmt": index, "seq": sequence}}})
                .to_string()
            })
            .collect();
        let lock = self.book_lock(book_id);
        let _guard = lock.lock().await;
        let (low, high) = fulltext::id_range(book_id, Some(book_format))
            .ok_or_else(|| FulltextError(format!("unknown format {book_format}")))?;
        self.delete_range(low, high).await?;
        for batch in lines.chunks(BULK_DOCUMENTS) {
            self.bulk(batch).await?;
        }
        Ok(lines.len())
    }

    /// Every book id that has chunks in the index (empty when the table does not exist yet).
    pub async fn indexed_book_ids(&self) -> std::collections::HashSet<i64> {
        if self.ensure_table().await.is_err() {
            return std::collections::HashSet::new();
        }
        let query = format!(
            "select book from {TABLE} group by book limit 100000 option max_matches=100000"
        );
        match self.sql(&query, QUERY_TIMEOUT).await {
            Ok(rows) => rows
                .iter()
                .filter_map(|row| {
                    row.get("book").and_then(|value| {
                        value
                            .as_i64()
                            .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
                    })
                })
                .collect(),
            Err(_) => std::collections::HashSet::new(),
        }
    }
}
