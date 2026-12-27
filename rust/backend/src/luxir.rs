//! Luxir client for the full-text index: schema, replace/delete per book format, passage and video search.
//!
//! The index is derived data (rebuilt from the OCR/EPUB cache by the admin button), so nothing here is a source of
//! truth and every failure is a [`LuxirError`], never a panic. Luxir has no authentication and is only reachable on
//! the internal `search_net`. Two listeners are used: the data listener (`LUXIR_URL`: update, search) and the admin
//! listener (`LUXIR_ADMIN_URL`: create, swap and delete collections; defaults to the data port + 2).
//!
//! Differences from the Manticore writer this replaces (`manticore.rs`):
//! - A chunk's id is still `book * 1_000_000 + format * 500_000 + seq` (`fulltext::chunk_id`), but Luxir cannot delete
//!   an id range, so a replace first lists the ids that book format holds (`book` and `fmt` filter) and deletes them in
//!   the same update request that writes the new chunks.
//! - Every chunk carries `last`, the highest `seq` of its book format, so "where in the book" needs no second query.
//! - There is no engine-side highlighter: a hit returns the whole chunk `body` and the reader cuts the snippet.
//! - The video index is rebuilt into a staging collection and swapped in, so searches never see a half-built index.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use regex::Regex;
use serde_json::{Value, json};

use crate::fulltext::{self, TABLE, VIDEO_TABLE};

pub const BULK_DOCUMENTS: usize = 1000;
pub const PAGE_SIZE: usize = 20;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const QUERY_TIMEOUT: Duration = Duration::from_secs(8);
const WRITE_TIMEOUT: Duration = Duration::from_secs(120);
/// Ids per delete request: a 7-digit-plus id is ~14 bytes of JSON, so this stays far below the 32 MB body limit.
const DELETE_BATCH: usize = 50_000;
/// A pasted sentence rarely has every word in one passage: from this many plain words on only [`QUORUM`] must match.
const QUORUM_FROM_WORDS: usize = 7;
const QUORUM: f64 = 0.6;
const MAX_FUZZY_WORDS: usize = 6;
pub const MAX_QUERY_CHARS: usize = 200;
const MAX_QUERY_WORDS: usize = 12;

#[derive(Debug, Clone)]
pub struct LuxirError(pub String);

impl std::fmt::Display for LuxirError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for LuxirError {}

fn fail<T>(message: impl Into<String>) -> Result<T, LuxirError> {
    Err(LuxirError(message.into()))
}

fn short(text: &str) -> String {
    text.chars().take(300).collect()
}

// ------------------------------------------------------------------------------------------------ query syntax

/// A search box read the way `frontend/src/utils/fulltext.ts` reads it: plain words are all required, `"phrases"` are
/// word sequences, `-word` and `-"phrase"` exclude. Phrases are stored without their quotes.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ParsedQuery {
    pub plain: Vec<String>,
    pub phrases: Vec<String>,
    pub excluded_words: Vec<String>,
    pub excluded_phrases: Vec<String>,
}

static STRIP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"[^\p{L}\p{N}_\s"-]"#).expect("strip pattern"));
static TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(-?)"([^"]*)"|(-?)(\S+)"#).expect("token pattern"));

impl ParsedQuery {
    /// `None` when nothing searchable is left.
    pub fn parse(raw: &str) -> Option<Self> {
        let mut text: String = raw.trim().chars().take(MAX_QUERY_CHARS).collect();
        if text.matches('"').count() % 2 == 1 {
            text = text.replace('"', " ");
        }
        let text = STRIP.replace_all(&text, " ");
        let mut parsed = Self::default();
        for captures in TOKEN.captures_iter(&text).take(MAX_QUERY_WORDS) {
            let negative = captures
                .get(1)
                .or_else(|| captures.get(3))
                .is_some_and(|value| value.as_str() == "-");
            if let Some(phrase) = captures.get(2) {
                let inner = phrase
                    .as_str()
                    .replace('-', " ")
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                if inner.is_empty() {
                    continue;
                }
                if negative {
                    parsed.excluded_phrases.push(inner);
                } else {
                    parsed.phrases.push(inner);
                }
            } else if let Some(word) = captures.get(4) {
                let word = word.as_str().replace('"', "");
                let word = word.trim_matches('-').to_owned();
                if word.is_empty() {
                    continue;
                }
                if negative {
                    parsed.excluded_words.push(word);
                } else {
                    parsed.plain.push(word);
                }
            }
        }
        (!parsed.plain.is_empty() || !parsed.phrases.is_empty()).then_some(parsed)
    }

    /// Whether the sentence-quorum rule applies (a pasted sentence: many plain words, nothing else).
    pub fn is_quorum(&self) -> bool {
        self.plain.len() >= QUORUM_FROM_WORDS
            && self.phrases.is_empty()
            && self.excluded_words.is_empty()
            && self.excluded_phrases.is_empty()
    }

    fn word_count(&self) -> usize {
        let split = |text: &String| text.split_whitespace().count();
        self.plain.len()
            + self.phrases.iter().map(split).sum::<usize>()
            + self.excluded_words.len()
            + self.excluded_phrases.iter().map(split).sum::<usize>()
    }

    /// Whether a typo-tolerance retry is worth its cost: expanding every term of a long query is slow, and a long
    /// query's quorum already tolerates a missing word.
    pub fn fuzzy_eligible(&self) -> bool {
        self.word_count() <= MAX_FUZZY_WORDS
    }

    /// The words and phrases a snippet should mark.
    pub fn highlight_terms(&self) -> Vec<String> {
        self.plain
            .iter()
            .chain(self.phrases.iter())
            .cloned()
            .collect()
    }

    /// The Luxir query tree. `fuzzy` makes each plain word match terms one edit away; phrases stay exact.
    pub fn to_query(&self, field: &str, fuzzy: bool) -> Value {
        let word_match = |text: &str, with_fuzzy: bool| {
            let mut inner = json!({"field": field, "val": text, "operator": "and"});
            if with_fuzzy {
                inner["fuzziness"] = json!("1");
            }
            json!({"match": inner})
        };
        if self.is_quorum() {
            let minimum = ((self.plain.len() as f64) * QUORUM).floor().max(1.0) as u64;
            let mut inner =
                json!({"field": field, "val": self.plain.join(" "), "min_match": minimum});
            if fuzzy {
                inner["fuzziness"] = json!("1");
            }
            return json!({"match": inner});
        }
        let mut required: Vec<Value> = Vec::new();
        if !self.plain.is_empty() {
            required.push(word_match(&self.plain.join(" "), fuzzy));
        }
        for phrase in &self.phrases {
            required.push(json!({"phrase": {"field": field, "text": phrase}}));
        }
        let mut prohibited: Vec<Value> = self
            .excluded_words
            .iter()
            .map(|word| word_match(word, false))
            .collect();
        for phrase in &self.excluded_phrases {
            prohibited.push(json!({"phrase": {"field": field, "text": phrase}}));
        }
        if prohibited.is_empty() && required.len() == 1 {
            return required.remove(0);
        }
        json!({"boolean": {"required": required, "prohibited": prohibited}})
    }
}

// ------------------------------------------------------------------------------------------------ results

#[derive(Debug, Clone, PartialEq)]
pub struct PassageHit {
    pub book: i64,
    /// Index into [`fulltext::FORMATS`].
    pub fmt: i64,
    pub seq: i64,
    /// Highest `seq` of this book format, so `seq / last` is where in the book the passage sits.
    pub last: i64,
    pub score: f64,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PassagePage {
    /// Exact number of books with at least one matching passage.
    pub total_books: i64,
    pub hits: Vec<PassageHit>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VideoHit {
    pub video_id: String,
    /// 0 = title, 1 = subtitle paragraph.
    pub kind: i64,
    pub ts: i64,
    pub score: f64,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VideoPage {
    pub total_videos: i64,
    pub hits: Vec<VideoHit>,
}

fn int(doc: &Value, key: &str) -> Option<i64> {
    let value = doc.get(key)?;
    value
        .as_i64()
        .or_else(|| value.as_f64().map(|number| number as i64))
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
}

fn text(doc: &Value, key: &str) -> String {
    doc.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

// ------------------------------------------------------------------------------------------------ schema

fn text_field() -> Value {
    json!({"type": "text", "analyzer": {"tokenizer": "unicode_word", "filters": ["nfkc_cf"]}})
}

/// `body` is unstemmed Unicode words with case folding (the index is mostly Indonesian: an English stemmer would
/// only damage it). `book`/`video_key` are match-indexed because every replace, delete and collapse starts from them.
pub fn text_schema() -> Value {
    json!({"fields": {
        "body": text_field(),
        "book": {"type": "int", "index": "match"},
        "fmt": {"type": "int"},
        "seq": {"type": "int"},
        "last": {"type": "int"},
    }})
}

pub fn video_schema() -> Value {
    json!({"fields": {
        "body": text_field(),
        "video_id": {"type": "string"},
        "video_key": {"type": "int", "index": "match"},
        "kind": {"type": "int"},
        "ts": {"type": "int"},
        "seq": {"type": "int"},
    }})
}

// ------------------------------------------------------------------------------------------------ client

pub struct Luxir {
    data: String,
    admin: String,
    client: reqwest::Client,
    /// One lock per book: two writers replacing the same book must not interleave their id listing and update, while
    /// different books are written in parallel (the full reindex does exactly that).
    book_locks: Mutex<HashMap<i64, Arc<tokio::sync::Mutex<()>>>>,
    /// Serialises collection creation and the video rebuild's swap.
    admin_lock: tokio::sync::Mutex<()>,
    /// Set after the collection has been created/verified once; avoids an admin request per book format.
    table_ready: AtomicBool,
    video_table_ready: AtomicBool,
}

fn trim_url(url: &str) -> String {
    url.trim().trim_end_matches('/').to_owned()
}

/// `http://host:9400` -> `http://host:9402`: the admin listener is the data port + 2 unless configured.
fn default_admin(data: &str) -> String {
    match data.rsplit_once(':') {
        Some((head, port)) => match port.parse::<u16>() {
            Ok(port) if head.contains("//") => format!("{head}:{}", port.saturating_add(2)),
            _ => data.to_owned(),
        },
        None => data.to_owned(),
    }
}

impl Luxir {
    /// `None` when `LUXIR_URL` is unset or empty: full-text search is then not configured.
    pub fn from_env() -> Option<Arc<Self>> {
        let data = std::env::var("LUXIR_URL").ok()?;
        let admin = std::env::var("LUXIR_ADMIN_URL").ok();
        Self::for_base(&data, admin.as_deref())
    }

    /// One client for explicit URLs (tests and the process-wide shared instance).
    pub fn for_base(data: &str, admin: Option<&str>) -> Option<Arc<Self>> {
        let data = trim_url(data);
        if data.is_empty() {
            return None;
        }
        let admin = admin
            .map(trim_url)
            .filter(|url| !url.is_empty())
            .unwrap_or_else(|| default_admin(&data));
        let client = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
            .ok()?;
        Some(Arc::new(Self {
            data,
            admin,
            client,
            book_locks: Mutex::new(HashMap::new()),
            admin_lock: tokio::sync::Mutex::new(()),
            table_ready: AtomicBool::new(false),
            video_table_ready: AtomicBool::new(false),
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

    async fn post(
        &self,
        base: &str,
        path: &str,
        body: &Value,
        timeout: Duration,
    ) -> Result<(reqwest::StatusCode, Value), LuxirError> {
        let response = self
            .client
            .post(format!("{base}{path}"))
            .json(body)
            .timeout(timeout)
            .send()
            .await
            .map_err(|error| LuxirError(error.to_string()))?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|error| LuxirError(error.to_string()))?;
        let value = parse_response(&text)
            .ok_or_else(|| LuxirError(format!("HTTP {status}: {}", short(&text))))?;
        Ok((status, value))
    }

    /// An error object anywhere Luxir puts one: `{"error": {...}}` or an update's `{"status": "error", "errors": [...]}`.
    fn check(status: reqwest::StatusCode, value: &Value) -> Result<(), LuxirError> {
        let failed = value.get("error").is_some()
            || value.get("status").and_then(Value::as_str) == Some("error")
            || !status.is_success();
        if failed {
            return fail(short(&value.to_string()));
        }
        Ok(())
    }

    async fn search(&self, collection: &str, body: &Value) -> Result<Value, LuxirError> {
        let (status, value) = self
            .post(
                &self.data,
                &format!("/collections/{collection}/_search"),
                body,
                QUERY_TIMEOUT,
            )
            .await?;
        Self::check(status, &value)?;
        Ok(value)
    }

    /// One update: optional deletes, documents and a commit. `commit` is the whole commit object (`{}` commits now).
    async fn update(
        &self,
        collection: &str,
        delete_ids: &[String],
        docs: &[Value],
        commit: Option<Value>,
    ) -> Result<(), LuxirError> {
        let mut body = json!({});
        if !delete_ids.is_empty() {
            body["delete_ids"] = json!(delete_ids);
        }
        if !docs.is_empty() {
            body["docs"] = json!(docs);
        }
        if let Some(commit) = commit {
            body["commit"] = commit;
        }
        let (status, value) = self
            .post(
                &self.data,
                &format!("/collections/{collection}/_update"),
                &body,
                WRITE_TIMEOUT,
            )
            .await?;
        Self::check(status, &value)
    }

    /// Create `name` with `schema` unless it exists.
    async fn ensure_collection(&self, name: &str, schema: &Value) -> Result<(), LuxirError> {
        let _guard = self.admin_lock.lock().await;
        let (status, value) = self
            .post(
                &self.admin,
                "/collections/_create",
                &json!({"name": name, "schema": schema}),
                QUERY_TIMEOUT,
            )
            .await?;
        let exists = value
            .pointer("/error/code")
            .and_then(Value::as_str)
            .is_some_and(|code| code == "collection_exists");
        if exists {
            return Ok(());
        }
        Self::check(status, &value)
    }

    pub async fn ensure_table(&self) -> Result<(), LuxirError> {
        if self.table_ready.load(Ordering::Relaxed) {
            return Ok(());
        }
        self.ensure_collection(TABLE, &text_schema()).await?;
        self.table_ready.store(true, Ordering::Relaxed);
        Ok(())
    }

    pub async fn ensure_video_table(&self) -> Result<(), LuxirError> {
        if self.video_table_ready.load(Ordering::Relaxed) {
            return Ok(());
        }
        self.ensure_collection(VIDEO_TABLE, &video_schema()).await?;
        self.video_table_ready.store(true, Ordering::Relaxed);
        Ok(())
    }

    // ------------------------------------------------------------------------------------------ ids

    /// Every chunk id of one format of a book, or of the whole book when `book_format` is `None`.
    async fn chunk_ids(
        &self,
        book_id: i64,
        book_format: Option<&str>,
    ) -> Result<Vec<String>, LuxirError> {
        let book = json!({"match": {"field": "book", "val": book_id.to_string()}});
        let query = match book_format {
            None => book,
            Some(name) => {
                let index = fulltext::format_index(name)
                    .ok_or_else(|| LuxirError(format!("unknown format {name}")))?;
                json!({"boolean": {"required": [book,
                    {"match": {"field": "fmt", "val": index.to_string()}}]}})
            }
        };
        let answer = self
            .search(
                TABLE,
                &json!({"query": query, "fields": ["id"], "limit": -1}),
            )
            .await?;
        Ok(answer
            .get("docs")
            .and_then(Value::as_array)
            .map(|docs| {
                docs.iter()
                    .filter_map(|doc| doc.get("id").and_then(Value::as_str).map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default())
    }

    async fn delete_ids(&self, collection: &str, ids: &[String]) -> Result<(), LuxirError> {
        for batch in ids.chunks(DELETE_BATCH) {
            self.update(collection, batch, &[], Some(json!({}))).await?;
        }
        Ok(())
    }

    /// Remove every chunk of a book.
    pub async fn delete_book(&self, book_id: i64) -> Result<(), LuxirError> {
        let lock = self.book_lock(book_id);
        let _guard = lock.lock().await;
        self.ensure_table().await?;
        let ids = self.chunk_ids(book_id, None).await?;
        self.delete_ids(TABLE, &ids).await
    }

    pub async fn delete_format(&self, book_id: i64, book_format: &str) -> Result<(), LuxirError> {
        if !fulltext::formats_known(book_format) {
            return fail(format!("unknown format {book_format}"));
        }
        let lock = self.book_lock(book_id);
        let _guard = lock.lock().await;
        self.ensure_table().await?;
        let ids = self.chunk_ids(book_id, Some(book_format)).await?;
        self.delete_ids(TABLE, &ids).await
    }

    /// Replace the chunks of one format of a book; returns the number of chunks written. The old ids are deleted in
    /// the same request as the first batch of new chunks, and a commit publishes everything within a second.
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
    ) -> Result<usize, LuxirError> {
        let index = fulltext::format_index(book_format)
            .ok_or_else(|| LuxirError(format!("unknown format {book_format}")))?;
        let chunks = fulltext::chunks_for_format(book_format, markup);
        let last = chunks.len().saturating_sub(1);
        let docs: Vec<Value> = chunks
            .iter()
            .enumerate()
            .map(|(sequence, body)| {
                let id =
                    fulltext::chunk_id(book_id, book_format, sequence as i64).unwrap_or_default();
                json!({"id": id.to_string(), "body": body, "book": book_id, "fmt": index,
                    "seq": sequence, "last": last})
            })
            .collect();
        let lock = self.book_lock(book_id);
        let _guard = lock.lock().await;
        self.ensure_table().await?;
        let old = self.chunk_ids(book_id, Some(book_format)).await?;
        let commit = json!({"commit_within_ms": 1000});
        let mut batches = docs.chunks(BULK_DOCUMENTS);
        let first = batches.next().unwrap_or(&[]);
        // The deletes ride with the first batch; more than DELETE_BATCH old ids go in their own requests first.
        let (head, spill) = old.split_at(old.len().min(DELETE_BATCH));
        for extra in spill.chunks(DELETE_BATCH) {
            self.update(TABLE, extra, &[], None).await?;
        }
        let only_one = docs.len() <= BULK_DOCUMENTS;
        self.update(TABLE, head, first, only_one.then(|| commit.clone()))
            .await?;
        for (position, batch) in batches.enumerate() {
            let last_batch = (position + 1) * BULK_DOCUMENTS + first.len() >= docs.len();
            self.update(TABLE, &[], batch, last_batch.then(|| commit.clone()))
                .await?;
        }
        Ok(docs.len())
    }

    /// Every book id that has chunks in the index (empty when the collection does not exist yet).
    pub async fn indexed_book_ids(&self) -> HashSet<i64> {
        if self.ensure_table().await.is_err() {
            return HashSet::new();
        }
        let answer = self
            .search(
                TABLE,
                &json!({"query": {"all": true}, "limit": 0,
                    "ops": {"books": {"field_facet": {"field": "book", "limit": -1}}}}),
            )
            .await;
        facet_values(answer.as_ref().ok(), "books")
    }

    /// Every book id that has chunks of one format (empty when the collection does not exist yet).
    pub async fn indexed_books_for_format(&self, book_format: &str) -> HashSet<i64> {
        let Some(index) = fulltext::format_index(book_format) else {
            return HashSet::new();
        };
        if self.ensure_table().await.is_err() {
            return HashSet::new();
        }
        let answer = self
            .search(
                TABLE,
                &json!({"query": {"match": {"field": "fmt", "val": index.to_string()}},
                    "limit": 0,
                    "ops": {"books": {"field_facet": {"field": "book", "limit": -1}}}}),
            )
            .await;
        facet_values(answer.as_ref().ok(), "books")
    }

    /// Every book with a passage matching the query (for visibility filtering of the whole match set).
    pub async fn matching_books(
        &self,
        query: &ParsedQuery,
        fuzzy: bool,
    ) -> Result<HashSet<i64>, LuxirError> {
        let answer = self
            .search(
                TABLE,
                &json!({"query": query.to_query("body", fuzzy), "limit": 0,
                    "ops": {"books": {"field_facet": {"field": "book", "limit": -1}}}}),
            )
            .await?;
        Ok(facet_values(Some(&answer), "books"))
    }

    // ------------------------------------------------------------------------------------------ search

    /// The best passage of each matching book, 20 per page, best first. `page` starts at 1.
    pub async fn search_passages(
        &self,
        query: &ParsedQuery,
        page: u32,
        fuzzy: bool,
    ) -> Result<PassagePage, LuxirError> {
        let offset = page.saturating_sub(1) as usize * PAGE_SIZE;
        let answer = self
            .search(
                TABLE,
                &json!({"query": query.to_query("body", fuzzy), "collapse": "book",
                    "limit": PAGE_SIZE, "offset": offset, "count_limit": -1, "get_scores": true,
                    "fields": ["book", "fmt", "seq", "last", "body"]}),
            )
            .await?;
        let hits = answer
            .get("docs")
            .and_then(Value::as_array)
            .map(|docs| {
                docs.iter()
                    .filter_map(|doc| {
                        Some(PassageHit {
                            book: int(doc, "book")?,
                            fmt: int(doc, "fmt").unwrap_or(1),
                            seq: int(doc, "seq").unwrap_or(0),
                            last: int(doc, "last").unwrap_or(0),
                            score: doc.get("_score_").and_then(Value::as_f64).unwrap_or(0.0),
                            body: text(doc, "body"),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(PassagePage {
            total_books: answer.get("found").and_then(Value::as_i64).unwrap_or(0),
            hits,
        })
    }

    /// The best passage of each matching video (a title beats a subtitle of equal score).
    pub async fn search_videos(
        &self,
        query: &ParsedQuery,
        page: u32,
        fuzzy: bool,
    ) -> Result<VideoPage, LuxirError> {
        let offset = page.saturating_sub(1) as usize * PAGE_SIZE;
        let answer = self
            .search(
                VIDEO_TABLE,
                &json!({"query": query.to_query("body", fuzzy),
                    "collapse": {"field": "video_key", "head_sort": ["score desc", "kind asc"]},
                    "limit": PAGE_SIZE, "offset": offset, "count_limit": -1, "get_scores": true,
                    "fields": ["video_id", "kind", "ts", "body"]}),
            )
            .await?;
        let hits = answer
            .get("docs")
            .and_then(Value::as_array)
            .map(|docs| {
                docs.iter()
                    .filter_map(|doc| {
                        let kind = int(doc, "kind")?;
                        let video_id = text(doc, "video_id");
                        ((kind == 0 || kind == 1) && !video_id.is_empty()).then(|| VideoHit {
                            video_id,
                            kind,
                            ts: int(doc, "ts").unwrap_or(0),
                            score: doc.get("_score_").and_then(Value::as_f64).unwrap_or(0.0),
                            body: text(doc, "body"),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(VideoPage {
            total_videos: answer.get("found").and_then(Value::as_i64).unwrap_or(0),
            hits,
        })
    }

    /// Number of books that can be searched (`None` when the index cannot be read).
    pub async fn searchable_books(&self) -> Option<i64> {
        let answer = self
            .search(
                TABLE,
                &json!({"query": {"all": true}, "limit": 0,
                    "ops": {"books": {"field_facet": {"field": "book", "limit": -1}}}}),
            )
            .await
            .ok()?;
        Some(facet_values(Some(&answer), "books").len() as i64)
    }

    // ------------------------------------------------------------------------------------------ videos

    /// Rebuild the derived video collection wholesale from the checked-in catalogue and transcripts. The new data goes
    /// into a staging collection that replaces the live one in a single swap, so a failure leaves the old index intact.
    pub async fn rebuild_videos(
        &self,
        records: &[crate::video_index::VideoRecord],
    ) -> Result<(usize, usize), LuxirError> {
        self.ensure_video_table().await?;
        let staging = format!("{VIDEO_TABLE}_next");
        self.drop_collection(&staging).await?;
        self.ensure_collection(&staging, &video_schema()).await?;
        let mut batch: Vec<Value> = Vec::with_capacity(BULK_DOCUMENTS);
        let mut passages = 0;
        for record in records {
            let mut sequence = [0_usize; 2];
            let title = (0_usize, record.title.as_str(), 0_i64);
            for (kind, body_text, timestamp) in std::iter::once(title).chain(
                record
                    .transcript
                    .iter()
                    .map(|(ts, line)| (1_usize, line.as_str(), *ts)),
            ) {
                for body in fulltext::chunk_video_text(body_text, fulltext::VIDEO_CHUNK_CHARS) {
                    let seq = sequence[kind];
                    let id = fulltext::video_chunk_id(record.key, kind as i64, seq).ok_or_else(
                        || LuxirError(format!("video {} has too many passages", record.id)),
                    )?;
                    batch.push(json!({"id": id.to_string(), "body": body,
                        "video_id": record.id, "video_key": record.key,
                        "kind": kind, "ts": timestamp, "seq": seq}));
                    sequence[kind] += 1;
                    passages += 1;
                    if batch.len() == BULK_DOCUMENTS {
                        self.update(&staging, &[], &batch, None).await?;
                        batch.clear();
                    }
                }
            }
        }
        self.update(&staging, &[], &batch, Some(json!({}))).await?;
        let _guard = self.admin_lock.lock().await;
        let (status, value) = self
            .post(
                &self.admin,
                "/collections/_swap",
                &json!({"a": staging, "b": VIDEO_TABLE}),
                QUERY_TIMEOUT,
            )
            .await?;
        Self::check(status, &value)?;
        drop(_guard);
        self.drop_collection(&staging).await?;
        Ok((records.len(), passages))
    }

    /// Delete a collection; a missing one is fine.
    async fn drop_collection(&self, name: &str) -> Result<(), LuxirError> {
        let _guard = self.admin_lock.lock().await;
        let (status, value) = self
            .post(
                &self.admin,
                "/collections/_delete",
                &json!({"name": name}),
                QUERY_TIMEOUT,
            )
            .await?;
        let missing = value
            .pointer("/error/code")
            .and_then(Value::as_str)
            .is_some_and(|code| code == "collection_not_found");
        if missing {
            return Ok(());
        }
        Self::check(status, &value)
    }
}

/// The bucket values of a facet named `name` as ids.
fn facet_values(answer: Option<&Value>, name: &str) -> HashSet<i64> {
    answer
        .and_then(|value| value.pointer(&format!("/ops/{name}/buckets")))
        .and_then(Value::as_array)
        .map(|buckets| {
            buckets
                .iter()
                .filter_map(|bucket| int(bucket, "val"))
                .collect()
        })
        .unwrap_or_default()
}

/// Luxir streams a large result as several JSON objects, one per line (100 documents each): join their `docs`. An
/// `error` in any of them is kept, so a failure part way through is not read as a short result.
fn parse_response(text: &str) -> Option<Value> {
    let mut parts = serde_json::Deserializer::from_str(text).into_iter::<Value>();
    let mut answer = parts.next()?.ok()?;
    for part in parts {
        let mut part = part.ok()?;
        let object = answer.as_object_mut()?;
        if let Some(Value::Array(more)) = part.get_mut("docs").map(Value::take) {
            match object.entry("docs").or_insert_with(|| json!([])) {
                Value::Array(docs) => docs.extend(more),
                _ => return None,
            }
        }
        if let Some(error) = part.get_mut("error").map(Value::take) {
            object.insert("error".to_owned(), error);
        }
    }
    Some(answer)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_streamed_result_keeps_every_part() {
        let answer = super::parse_response(
            "{\"found\":3,\"docs\":[{\"id\":\"1\"}]}\n{\"docs\":[{\"id\":\"2\"},{\"id\":\"3\"}]}\n",
        )
        .unwrap();
        assert_eq!(answer["found"], 3);
        assert_eq!(answer["docs"].as_array().unwrap().len(), 3);
        let failed = super::parse_response("{\"docs\":[]}\n{\"error\":{\"code\":\"x\"}}").unwrap();
        assert!(failed.get("error").is_some());
        assert!(super::parse_response("{\"docs\":[]}\n{\"do").is_none());
    }

    use super::*;

    fn parse(raw: &str) -> ParsedQuery {
        ParsedQuery::parse(raw).expect("searchable")
    }

    #[test]
    fn the_search_box_reads_words_phrases_and_exclusions() {
        let parsed = parse("buruh mogok \"hak asasi\" -komunis -\"orde baru\"");
        assert_eq!(parsed.plain, ["buruh", "mogok"]);
        assert_eq!(parsed.phrases, ["hak asasi"]);
        assert_eq!(parsed.excluded_words, ["komunis"]);
        assert_eq!(parsed.excluded_phrases, ["orde baru"]);
        assert_eq!(ParsedQuery::parse("***"), None);
        assert_eq!(ParsedQuery::parse("-komunis"), None);
        // An unclosed quote is plain words, a lone dash is ignored.
        assert_eq!(parse("\"buruh mogok").plain, ["buruh", "mogok"]);
        assert_eq!(parse("buruh - mogok").plain, ["buruh", "mogok"]);
        // Operators are stripped, hyphens inside a phrase become spaces.
        assert_eq!(parse("buruh|mogok (x)").plain, ["buruh", "mogok", "x"]);
        assert_eq!(parse("\"sosial-ekonomi\"").phrases, ["sosial ekonomi"]);
    }

    #[test]
    fn a_pasted_sentence_needs_sixty_percent_of_its_words() {
        let sentence = parse("satu dua tiga empat lima enam tujuh");
        assert!(sentence.is_quorum());
        let query = sentence.to_query("body", false);
        assert_eq!(query["match"]["min_match"], 4);
        assert_eq!(query["match"]["val"], "satu dua tiga empat lima enam tujuh");
        // An exclusion or phrase turns the quorum off.
        assert!(!parse("satu dua tiga empat lima enam tujuh -delapan").is_quorum());
        assert!(!parse("satu dua tiga empat lima enam \"tujuh delapan\"").is_quorum());
    }

    #[test]
    fn typo_tolerance_is_for_short_queries_only() {
        assert!(parse("perburuhn").fuzzy_eligible());
        assert!(parse("\"hak asasi manusia\"").fuzzy_eligible());
        assert!(parse("satu dua tiga empat lima enam").fuzzy_eligible());
        assert!(!parse("satu dua tiga empat lima enam tujuh").fuzzy_eligible());
        assert!(!parse("\"satu dua tiga empat lima enam tujuh\"").fuzzy_eligible());
        assert!(!parse("satu dua tiga empat lima enam -tujuh -delapan").fuzzy_eligible());
    }

    #[test]
    fn the_query_tree_keeps_words_required_and_exclusions_out() {
        let tree = parse("reformasi -mahasiswa").to_query("body", false);
        assert_eq!(tree["boolean"]["required"][0]["match"]["val"], "reformasi");
        assert_eq!(tree["boolean"]["required"][0]["match"]["operator"], "and");
        assert_eq!(
            tree["boolean"]["prohibited"][0]["match"]["val"],
            "mahasiswa"
        );
        // One bare word is just a match, a phrase is a phrase, fuzziness reaches plain words only.
        assert_eq!(
            parse("reformasi").to_query("body", true)["match"]["fuzziness"],
            "1"
        );
        let phrase = parse("\"hak asasi\"").to_query("body", true);
        assert_eq!(phrase["phrase"]["text"], "hak asasi");
        assert!(phrase["phrase"].get("fuzziness").is_none());
        let mixed = parse("buruh \"hak asasi\"").to_query("body", true);
        assert_eq!(mixed["boolean"]["required"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn the_admin_listener_defaults_to_the_data_port_plus_two() {
        assert_eq!(default_admin("http://luxir:9400"), "http://luxir:9402");
        assert_eq!(
            default_admin("http://127.0.0.1:19520"),
            "http://127.0.0.1:19522"
        );
        assert_eq!(default_admin("http://luxir"), "http://luxir");
        assert!(Luxir::for_base("  ", None).is_none());
    }

    #[test]
    fn facet_buckets_become_book_ids() {
        let answer = json!({"ops": {"books": {"buckets": [
            {"val": 2, "count": 3}, {"val": "7", "count": 1}]}}});
        assert_eq!(facet_values(Some(&answer), "books"), HashSet::from([2, 7]));
        assert!(facet_values(None, "books").is_empty());
    }
}
