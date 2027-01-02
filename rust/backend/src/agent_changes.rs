//! Book metadata changes proposed by bots/AI agents through the admin API and applied only after a real
//! administrator approves them in the dashboard (`/admin/agent-changes`).
//!
//! Agents authenticate with `ADMIN_API_TOKEN` on `/api/admin/v1/...`: they can read book metadata and submit a
//! proposal (`POST /api/admin/v1/books/<id>/changes`) with a JSON object of field -> new value. Nothing is written to
//! `metadata.db` until a signed-in administrator approves the proposal. Agents cannot delete books, formats or
//! metadata: there is no delete endpoint and a proposal that would clear a field (empty string/list) is refused.
//!
//! The proposal rows live in `app.db` (`agent_change`). States: `pending` -> `applying` -> `applied` | `failed`, or
//! `pending` -> `rejected`. The `applying` claim is atomic so two administrators cannot apply one proposal twice; a
//! restart turns a row left in `applying` into `failed`.

use crate::{authdb, bookedit, description, settings, suggest};
use chrono::{Datelike, NaiveDate};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};
use std::path::Path;

/// The editable fields a proposal may set, in the editor's vocabulary.
pub const FIELDS: [&str; 10] = [
    "title",
    "authors",
    "tags",
    "series",
    "series_index",
    "publisher",
    "languages",
    "pubdate",
    "rating",
    "comments",
];
/// A rejected or applied note is shown in the dashboard; keep it short enough to read.
pub const MAX_NOTE_CHARS: usize = 500;
/// Bounds on the JSON body of `POST /api/admin/v1/books/<id>/changes`.
pub const MAX_BODY_BYTES: usize = 64 * 1024;
/// Statuses accepted by the proposal list endpoint.
pub const STATUSES: [&str; 5] = ["pending", "applying", "applied", "rejected", "failed"];

const DDL: &str = "CREATE TABLE IF NOT EXISTS agent_change (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    book_id INTEGER NOT NULL,
    changes TEXT NOT NULL,
    note TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL DEFAULT 'pending',
    created_at TEXT NOT NULL,
    decided_by INTEGER,
    decided_at TEXT,
    applied_at TEXT,
    error TEXT
);
CREATE INDEX IF NOT EXISTS ix_agent_change_status ON agent_change (status, id);";

/// Create the proposal table (idempotent) and fail rows interrupted mid-apply by a restart. Called from
/// `authdb::ensure_schema` at start-up.
pub fn ensure_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(DDL)?;
    conn.execute(
        "UPDATE agent_change SET status = 'failed',
                error = COALESCE(error, 'Interrupted by backend restart')
         WHERE status = 'applying'",
        [],
    )?;
    Ok(())
}

/// A stored proposal. `changes` is the canonical JSON object validated at proposal time.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Proposal {
    pub id: i64,
    pub book_id: i64,
    pub changes: Value,
    pub note: String,
    pub status: String,
    pub created_at: String,
    pub decided_by: Option<i64>,
    pub decided_at: Option<String>,
    pub applied_at: Option<String>,
    pub error: Option<String>,
}

fn stamp() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%d %H:%M:%S%.6f")
        .to_string()
}

fn has_forbidden_control(text: &str, allow_whitespace: bool) -> bool {
    text.chars()
        .any(|c| c.is_control() && !(allow_whitespace && matches!(c, '\n' | '\r' | '\t')))
}

fn text_value(value: &Value, field: &str, max: usize) -> Result<String, String> {
    let Some(text) = value.as_str() else {
        return Err(format!("{field} must be a string"));
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(format!(
            "{field} must not be empty (agents cannot clear metadata)"
        ));
    }
    if trimmed.chars().count() > max {
        return Err(format!("{field} must be at most {max} characters"));
    }
    if has_forbidden_control(trimmed, field == "comments") {
        return Err(format!("{field} contains control characters"));
    }
    Ok(trimmed.to_owned())
}

fn list_value(
    value: &Value,
    field: &str,
    max_items: usize,
    max_len: usize,
) -> Result<Vec<String>, String> {
    let Some(items) = value.as_array() else {
        return Err(format!("{field} must be an array of strings"));
    };
    if items.is_empty() {
        return Err(format!(
            "{field} must not be empty (agents cannot clear metadata)"
        ));
    }
    if items.len() > max_items {
        return Err(format!("{field} must have at most {max_items} entries"));
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(text) = item.as_str() else {
            return Err(format!("{field} entries must be strings"));
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(format!("{field} entries must not be empty"));
        }
        if trimmed.chars().count() > max_len {
            return Err(format!(
                "{field} entries must be at most {max_len} characters"
            ));
        }
        if has_forbidden_control(trimmed, false) {
            return Err(format!("{field} entries contain control characters"));
        }
        out.push(trimmed.to_owned());
    }
    Ok(out)
}

fn number_value(value: &Value, field: &str) -> Result<f64, String> {
    let Some(number) = value.as_f64() else {
        return Err(format!("{field} must be a number"));
    };
    if !number.is_finite() {
        return Err(format!("{field} must be a finite number"));
    }
    Ok(number)
}

/// ISO 639-2 code -> English name, the table `bookedit::save_full` parses language names against when its env locale
/// is `en` (the locale [`approve`] uses).
fn language_name(code: &str) -> Option<&'static str> {
    suggest::names_for("en")
        .iter()
        .find(|(candidate, _)| *candidate == code)
        .map(|(_, name)| *name)
}

/// Validate and normalise a proposed `changes` object: only editable fields, no empty values (deleting metadata is
/// reserved to people in the full editor), types and bounds checked. The returned object is what gets stored.
pub fn canonicalize(changes: &Value) -> Result<Value, String> {
    let Some(object) = changes.as_object() else {
        return Err("changes must be a JSON object".to_owned());
    };
    if object.is_empty() {
        return Err("changes must name at least one field".to_owned());
    }
    let mut out = Map::new();
    for (field, value) in object {
        let canonical = match field.as_str() {
            "title" => Value::String(text_value(value, "title", 500)?),
            "authors" => {
                let items = list_value(value, "authors", 50, 200)?;
                if items.iter().any(|item| item.contains('&')) {
                    return Err(
                        "authors entries must not contain '&' (send one name per entry)".to_owned(),
                    );
                }
                Value::Array(items.into_iter().map(Value::String).collect())
            }
            "tags" => {
                let items = list_value(value, "tags", 100, 100)?;
                if items.iter().any(|item| item.contains([',', ';'])) {
                    return Err("tags entries must not contain ',' or ';'".to_owned());
                }
                Value::Array(items.into_iter().map(Value::String).collect())
            }
            "series" => Value::String(text_value(value, "series", 300)?),
            "series_index" => {
                let number = number_value(value, "series_index")?;
                if !(0.0..=100_000.0).contains(&number) {
                    return Err("series_index must be between 0 and 100000".to_owned());
                }
                json!(number)
            }
            "publisher" => Value::String(text_value(value, "publisher", 300)?),
            "languages" => {
                let items = list_value(value, "languages", 20, 12)?;
                for code in &items {
                    if language_name(code).is_none() {
                        return Err(format!(
                            "unknown language code '{code}' (use ISO 639-2 codes such as 'ind', 'eng')"
                        ));
                    }
                }
                Value::Array(items.into_iter().map(Value::String).collect())
            }
            "pubdate" => {
                let text = text_value(value, "pubdate", 10)?;
                let date = NaiveDate::parse_from_str(&text, "%Y-%m-%d")
                    .map_err(|_| "pubdate must be YYYY-MM-DD".to_owned())?;
                let formatted = date.format("%Y-%m-%d").to_string();
                if formatted == "0101-01-01" {
                    return Err("pubdate must not be the 'no date' placeholder".to_owned());
                }
                if !(1000..=2999).contains(&date.year()) {
                    return Err("pubdate year must be between 1000 and 2999".to_owned());
                }
                Value::String(formatted)
            }
            "rating" => {
                let number = number_value(value, "rating")?;
                if !(0.5..=5.0).contains(&number) || (number * 2.0).fract().abs() > f64::EPSILON {
                    return Err("rating must be between 0.5 and 5 in steps of 0.5".to_owned());
                }
                json!(number)
            }
            "comments" => Value::String(text_value(value, "comments", 20_000)?),
            other => {
                return Err(format!(
                    "field '{other}' cannot be changed (allowed: {})",
                    FIELDS.join(", ")
                ));
            }
        };
        out.insert(field.clone(), canonical);
    }
    Ok(Value::Object(out))
}

fn number_text(number: f64) -> String {
    if number.fract() == 0.0 {
        format!("{}", number as i64)
    } else {
        let mut text = format!("{number}");
        if text.contains('.') {
            while text.ends_with('0') {
                text.pop();
            }
            if text.ends_with('.') {
                text.pop();
            }
        }
        text
    }
}

/// Turn the stored canonical `changes` into the full-editor form fields `bookedit::save_full` accepts. The `&` and
/// `,` separators are the editor's own (validated names/labels cannot contain them).
pub fn full_edit(changes: &Value) -> Result<bookedit::FullEdit, String> {
    let Some(object) = changes.as_object() else {
        return Err("changes must be a JSON object".to_owned());
    };
    let mut edit = bookedit::FullEdit::default();
    for (field, value) in object {
        match field.as_str() {
            "title" => {
                edit.title = Some(value.as_str().ok_or("title must be a string")?.to_owned());
            }
            "authors" => {
                let items = value.as_array().ok_or("authors must be an array")?;
                let mut names = Vec::with_capacity(items.len());
                for item in items {
                    names.push(item.as_str().ok_or("authors entries must be strings")?);
                }
                edit.authors = Some(names.join(" & "));
            }
            "tags" => {
                let items = value.as_array().ok_or("tags must be an array")?;
                let mut names = Vec::with_capacity(items.len());
                for item in items {
                    names.push(item.as_str().ok_or("tags entries must be strings")?);
                }
                edit.tags = Some(names.join(", "));
            }
            "series" => {
                edit.series = Some(value.as_str().ok_or("series must be a string")?.to_owned());
            }
            "series_index" => {
                edit.series_index = Some(number_text(number_value(value, "series_index")?));
            }
            "publisher" => {
                edit.publisher = Some(
                    value
                        .as_str()
                        .ok_or("publisher must be a string")?
                        .to_owned(),
                );
            }
            "languages" => {
                let items = value.as_array().ok_or("languages must be an array")?;
                let mut names = Vec::with_capacity(items.len());
                for item in items {
                    let code = item.as_str().ok_or("languages entries must be strings")?;
                    names.push(
                        language_name(code)
                            .ok_or_else(|| format!("unknown language code '{code}'"))?,
                    );
                }
                edit.languages = Some(names.join(", "));
            }
            "pubdate" => {
                edit.pubdate = Some(value.as_str().ok_or("pubdate must be a string")?.to_owned());
            }
            "rating" => {
                edit.rating = Some(number_text(number_value(value, "rating")?));
            }
            "comments" => {
                edit.comments = Some(
                    value
                        .as_str()
                        .ok_or("comments must be a string")?
                        .to_owned(),
                );
            }
            other => return Err(format!("unknown field '{other}'")),
        }
    }
    Ok(edit)
}

fn read_proposal(row: &rusqlite::Row<'_>) -> rusqlite::Result<Proposal> {
    let raw: String = row.get(2)?;
    let changes = serde_json::from_str(&raw).unwrap_or(Value::Null);
    Ok(Proposal {
        id: row.get(0)?,
        book_id: row.get(1)?,
        changes,
        note: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
        status: row.get(4)?,
        created_at: row.get::<_, Option<String>>(5)?.unwrap_or_default(),
        decided_by: row.get(6)?,
        decided_at: row.get(7)?,
        applied_at: row.get(8)?,
        error: row.get(9)?,
    })
}

const SELECT: &str = "SELECT id, book_id, changes, note, status, created_at, decided_by, decided_at, applied_at, error FROM agent_change";

/// Insert a validated proposal. The caller checks that the book exists and canonicalizes `changes`.
pub fn create(app_db: &Path, book_id: i64, changes: &Value, note: &str) -> rusqlite::Result<i64> {
    let conn = authdb::open(app_db)?;
    insert(&conn, book_id, changes, note)
}

pub(crate) fn insert(
    conn: &Connection,
    book_id: i64,
    changes: &Value,
    note: &str,
) -> rusqlite::Result<i64> {
    conn.execute(
        "INSERT INTO agent_change (book_id, changes, note, status, created_at)
         VALUES (?1, ?2, ?3, 'pending', ?4)",
        params![book_id, changes.to_string(), note, stamp()],
    )?;
    Ok(conn.last_insert_rowid())
}

pub fn pending_count(app_db: &Path) -> rusqlite::Result<i64> {
    let conn = crate::settings::open_read_only(app_db)?;
    conn.query_row(
        "SELECT count(*) FROM agent_change WHERE status = 'pending'",
        [],
        |row| row.get(0),
    )
}

/// Proposals, newest first, optionally filtered by status and/or book.
pub fn list(
    app_db: &Path,
    status: Option<&str>,
    book_id: Option<i64>,
    limit: usize,
) -> rusqlite::Result<Vec<Proposal>> {
    list_page(app_db, status, book_id, limit, 0)
}

/// One page of [`list`], skipping `offset` rows from the newest.
pub fn list_page(
    app_db: &Path,
    status: Option<&str>,
    book_id: Option<i64>,
    limit: usize,
    offset: usize,
) -> rusqlite::Result<Vec<Proposal>> {
    let conn = authdb::open(app_db)?;
    let mut statement = conn.prepare(&format!(
        "{SELECT} WHERE (?1 IS NULL OR status = ?1) AND (?2 IS NULL OR book_id = ?2) \
         ORDER BY id DESC LIMIT ?3 OFFSET ?4"
    ))?;
    let rows = statement.query_map(
        params![status, book_id, limit as i64, offset as i64],
        read_proposal,
    )?;
    rows.collect()
}

pub fn get(app_db: &Path, id: i64) -> rusqlite::Result<Option<Proposal>> {
    let conn = authdb::open(app_db)?;
    conn.query_row(&format!("{SELECT} WHERE id = ?1"), [id], read_proposal)
        .optional()
}

/// Ids of every proposal still waiting for a decision, oldest first (bulk apply order).
pub fn pending_ids(app_db: &Path) -> rusqlite::Result<Vec<i64>> {
    let conn = authdb::open(app_db)?;
    let mut statement =
        conn.prepare("SELECT id FROM agent_change WHERE status = 'pending' ORDER BY id")?;
    let rows = statement.query_map([], |row| row.get(0))?;
    rows.collect()
}

/// Decided proposals (anything no longer pending), most recently decided first.
pub fn recent_decided(app_db: &Path, limit: usize) -> rusqlite::Result<Vec<Proposal>> {
    let conn = authdb::open(app_db)?;
    let mut statement = conn.prepare(&format!(
        "{SELECT} WHERE status != 'pending' ORDER BY decided_at DESC, id DESC LIMIT ?1"
    ))?;
    let rows = statement.query_map([limit as i64], read_proposal)?;
    rows.collect()
}

/// Outcomes of a decision on a proposal.
#[derive(Debug, PartialEq)]
pub enum Decision {
    Done,
    NotFound,
    Conflict,
}

pub fn reject(app_db: &Path, id: i64, admin: i64) -> rusqlite::Result<Decision> {
    let conn = authdb::open(app_db)?;
    let changed = conn.execute(
        "UPDATE agent_change SET status = 'rejected', decided_by = ?2, decided_at = ?3
         WHERE id = ?1 AND status = 'pending'",
        params![id, admin, stamp()],
    )?;
    if changed == 1 {
        crate::agent_files::discard(app_db, id);
        return Ok(Decision::Done);
    }
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM agent_change WHERE id = ?1)",
        [id],
        |row| row.get(0),
    )?;
    Ok(if exists {
        Decision::Conflict
    } else {
        Decision::NotFound
    })
}

/// What [`approve`] did.
#[derive(Debug, PartialEq)]
pub enum ApproveOutcome {
    Applied { book_id: i64 },
    Failed(String),
    NotFound,
    Conflict,
}

/// Claim a pending proposal and apply it through the full editor (`bookedit::save_full`), the same one-transaction
/// save (and folder move for title/author edits) the book editor uses. On a save failure the proposal becomes `failed`
/// with the editor's message and the catalogue is unchanged (save_full is transactional).
pub fn approve(
    app_db: &Path,
    settings: &settings::Settings,
    id: i64,
    admin: i64,
    ip: &str,
    confirm_file: bool,
) -> rusqlite::Result<ApproveOutcome> {
    let claimed = authdb::open(app_db)?;
    let changed = claimed.execute(
        "UPDATE agent_change SET status = 'applying', decided_by = ?2, decided_at = ?3
         WHERE id = ?1 AND status = 'pending' AND (?4 OR json_type(changes,'$.replacement') IS NULL)",
        params![id, admin, stamp(), confirm_file],
    )?;
    if changed == 0 {
        let exists: bool = claimed.query_row(
            "SELECT EXISTS(SELECT 1 FROM agent_change WHERE id = ?1)",
            [id],
            |row| row.get(0),
        )?;
        return Ok(if exists {
            ApproveOutcome::Conflict
        } else {
            ApproveOutcome::NotFound
        });
    }
    let row: Option<(i64, String)> = claimed
        .query_row(
            "SELECT book_id, changes FROM agent_change WHERE id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    drop(claimed);
    let Some((book_id, changes_json)) = row else {
        return Ok(ApproveOutcome::NotFound);
    };

    let fail = |message: String| -> rusqlite::Result<ApproveOutcome> {
        let conn = authdb::open(app_db)?;
        conn.execute(
            "UPDATE agent_change SET status = 'failed', error = ?2 WHERE id = ?1",
            params![id, message],
        )?;
        Ok(ApproveOutcome::Failed(message))
    };

    let changes: Value = match serde_json::from_str(&changes_json) {
        Ok(value) => value,
        Err(error) => return fail(format!("stored change is not valid JSON: {error}")),
    };
    let mut clipping_id = None;
    let result = if let Some(clipping) = changes.get("clipping") {
        crate::clipping_media::create(app_db, clipping).map(|id| clipping_id = Some(id))
    } else if let Some(file) = changes.get("replacement") {
        let result = crate::agent_files::apply(app_db, settings, id, book_id, file);
        crate::agent_files::discard(app_db, id);
        result.map_err(|e| e.to_string())
    } else {
        let edit = match full_edit(&changes) {
            Ok(edit) => edit,
            Err(message) => return fail(message),
        };
        let mut conn = match crate::authors::open_library(
            &settings.metadata_db(),
            Some(bookedit::title_regex(app_db)),
        ) {
            Ok(conn) => conn,
            Err(error) => return fail(format!("The catalogue could not be opened: {error}")),
        };
        let env = bookedit::Env {
            library: settings.book_path(),
            unicode: settings.unicode_filename,
            locale: "en",
        };
        bookedit::save_full(&mut conn, &env, book_id, &edit)
            .map(|_| ())
            .map_err(|error| error.message())
    };
    match result {
        Ok(()) => {
            let fields: Vec<String> = changes
                .as_object()
                .map(|object| object.keys().cloned().collect())
                .unwrap_or_default();
            let done = authdb::open(app_db)?;
            done.execute(
                "UPDATE agent_change SET status = 'applied', applied_at = ?2, error = NULL WHERE id = ?1",
                params![id, stamp()],
            )?;
            if let Some(clipping_id) = clipping_id {
                authdb::audit_resource(
                    app_db,
                    admin,
                    "agent_change",
                    "clipping",
                    Some(&clipping_id),
                    &format!("Approved agent change #{id}: new clipping"),
                    ip,
                );
                return Ok(ApproveOutcome::Applied { book_id });
            }
            let _ = done.execute(
                "INSERT INTO duplicate_index_cache (id, scan_pending) VALUES (1, 1)
                 ON CONFLICT(id) DO UPDATE SET scan_pending = 1",
                [],
            );
            if changes.get("replacement").is_none() {
                crate::fulltext_index::book_changed(&settings.metadata_db(), book_id);
            }
            let details = format!("Approved agent change #{id}: {}", fields.join(", "));
            authdb::audit_resource(
                app_db,
                admin,
                "agent_change",
                "book",
                Some(&book_id.to_string()),
                &details,
                ip,
            );
            Ok(ApproveOutcome::Applied { book_id })
        }
        Err(error) => fail(error),
    }
}

fn list_strings(conn: &Connection, sql: &str, id: i64) -> Vec<String> {
    conn.prepare(sql)
        .and_then(|mut statement| {
            let rows: rusqlite::Result<Vec<String>> =
                statement.query_map([id], |row| row.get(0))?.collect();
            rows
        })
        .unwrap_or_default()
}

/// The editable metadata of one book, as the API returns it (and the dashboard compares proposals against).
pub fn read_book(conn: &Connection, id: i64) -> rusqlite::Result<Option<Value>> {
    let row: Option<(String, Option<f64>, Option<String>)> = conn
        .query_row(
            "SELECT title, series_index, pubdate FROM books WHERE id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((title, series_index, pubdate)) = row else {
        return Ok(None);
    };
    let authors: Vec<String> = list_strings(
        conn,
        "SELECT a.name FROM books_authors_link l JOIN authors a ON a.id = l.author
         WHERE l.book = ?1 ORDER BY l.id",
        id,
    )
    .into_iter()
    .map(|name| name.replace('|', ", "))
    .collect();
    let tags = list_strings(
        conn,
        "SELECT t.name FROM books_tags_link l JOIN tags t ON t.id = l.tag WHERE l.book = ?1 ORDER BY t.name",
        id,
    );
    let publishers = list_strings(
        conn,
        "SELECT p.name FROM books_publishers_link l JOIN publishers p ON p.id = l.publisher
         WHERE l.book = ?1 ORDER BY l.id",
        id,
    );
    let series = list_strings(
        conn,
        "SELECT s.name FROM books_series_link l JOIN series s ON s.id = l.series
         WHERE l.book = ?1 ORDER BY l.id",
        id,
    )
    .into_iter()
    .next();
    let languages = list_strings(
        conn,
        "SELECT g.lang_code FROM books_languages_link l JOIN languages g ON g.id = l.lang_code
         WHERE l.book = ?1 ORDER BY l.id",
        id,
    );
    let rating: Option<f64> = conn
        .query_row(
            "SELECT r.rating FROM books_ratings_link l JOIN ratings r ON r.id = l.rating WHERE l.book = ?1",
            [id],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .map(|stored| stored as f64 / 2.0);
    let comments = conn
        .query_row("SELECT text FROM comments WHERE book = ?1", [id], |row| {
            row.get::<_, String>(0)
        })
        .optional()?
        .map(|stored| description::to_plain(&stored))
        .unwrap_or_default();
    let mut identifiers = Map::new();
    if let Ok(mut statement) =
        conn.prepare("SELECT type, val FROM identifiers WHERE book = ?1 ORDER BY id")
        && let Ok(rows) = statement.query_map([id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
    {
        for pair in rows.flatten() {
            identifiers.insert(pair.0, Value::String(pair.1));
        }
    }
    let formats: Vec<String> = list_strings(
        conn,
        "SELECT format FROM data WHERE book = ?1 ORDER BY id",
        id,
    );
    let series_index = series.as_ref().and(series_index);
    let date = pubdate
        .as_deref()
        .and_then(|stored| stored.get(..10))
        .filter(|day| *day != "0101-01-01")
        .map(str::to_owned);
    let publisher = if publishers.is_empty() {
        None
    } else {
        Some(publishers.join(", "))
    };
    Ok(Some(json!({
        "id": id,
        "title": title,
        "authors": authors,
        "tags": tags,
        "series": series,
        "series_index": series_index,
        "publisher": publisher,
        "languages": languages,
        "pubdate": date,
        "rating": rating,
        "comments": comments,
        "identifiers": identifiers,
        "formats": formats,
    })))
}

/// Search the catalogue read-only: a numeric query matches the book id; text matches the title or an author name
/// (case-insensitive substring). Empty returns the newest-added books. Returns the book ids in display order.
pub fn search(conn: &Connection, query: &str, limit: usize) -> rusqlite::Result<Vec<i64>> {
    let query = query.trim();
    if query.is_empty() {
        let mut statement =
            conn.prepare("SELECT id FROM books ORDER BY timestamp DESC, id DESC LIMIT ?1")?;
        let rows = statement.query_map([limit as i64], |row| row.get(0))?;
        return rows.collect();
    }
    let escaped = query
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    let pattern = format!("%{}%", escaped.to_lowercase());
    let numeric = query.parse::<i64>().ok();
    let mut statement = conn.prepare(
        "SELECT b.id FROM books b
         LEFT JOIN books_authors_link l ON l.book = b.id
         LEFT JOIN authors a ON a.id = l.author
         WHERE b.id = ?1
            OR lower(b.title) LIKE ?2 ESCAPE '\\'
            OR lower(COALESCE(a.name, '')) LIKE ?2 ESCAPE '\\'
         GROUP BY b.id
         ORDER BY MAX(b.timestamp) DESC, b.id DESC
         LIMIT ?3",
    )?;
    let rows = statement.query_map(params![numeric, pattern, limit as i64], |row| row.get(0))?;
    rows.collect()
}

/// The current value of every field a proposal wants to change, for the approval dashboard's before/after view.
pub fn current_values(book: &Value, changes: &Value) -> Value {
    let mut out = Map::new();
    if let (Some(book), Some(changes)) = (book.as_object(), changes.as_object()) {
        for field in changes.keys() {
            out.insert(
                field.clone(),
                book.get(field).cloned().unwrap_or(Value::Null),
            );
        }
    }
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn changed(field: &str, value: Value) -> Result<Value, String> {
        canonicalize(&json!({ field: value }))
    }

    #[test]
    fn a_proposal_cannot_clear_metadata() {
        for (field, value) in [
            ("title", json!("   ")),
            ("authors", json!([])),
            ("tags", json!([""])),
            ("comments", json!("")),
            ("series", json!("")),
            ("publisher", json!("")),
            ("languages", json!([])),
            ("rating", json!(0)),
            ("pubdate", json!("0101-01-01")),
        ] {
            assert!(
                changed(field, value).is_err(),
                "{field} clearing must be refused"
            );
        }
    }

    #[test]
    fn only_the_editable_fields_are_accepted() {
        assert!(changed("cover_url", json!("https://example.org/x.jpg")).is_err());
        assert!(changed("formats", json!(["PDF"])).is_err());
        assert!(canonicalize(&json!({})).is_err());
        assert!(canonicalize(&json!([])).is_err());
        let ok = canonicalize(&json!({
            "title": "  New title  ",
            "authors": ["Prabowo Subianto"],
            "tags": ["Sejarah"],
            "languages": ["ind"],
            "pubdate": "1999-11-01",
            "rating": 4.5,
            "series_index": 2
        }))
        .unwrap();
        assert_eq!(ok["title"], "New title");
        assert_eq!(ok["authors"], json!(["Prabowo Subianto"]));
        assert_eq!(ok["languages"], json!(["ind"]));
        assert_eq!(ok["rating"], json!(4.5));
    }

    #[test]
    fn bad_types_and_values_are_refused() {
        assert!(changed("rating", json!(0.3)).is_err());
        assert!(changed("rating", json!(6)).is_err());
        assert!(changed("series_index", json!(-1)).is_err());
        assert!(changed("pubdate", json!("2020-13-01")).is_err());
        assert!(changed("pubdate", json!("01/02/2020")).is_err());
        assert!(changed("languages", json!(["zzz"])).is_err());
        assert!(changed("authors", json!(["A & B"])).is_err());
        assert!(changed("tags", json!(["a,b"])).is_err());
        assert!(changed("title", json!(42)).is_err());
        assert!(changed("comments", json!("x".repeat(20_001))).is_err());
    }

    #[test]
    fn a_proposal_turns_into_full_editor_fields() {
        let changes = canonicalize(&json!({
            "title": "Madilog: Materialisme, Dialektika, dan Logika",
            "authors": ["Tan Malaka"],
            "languages": ["ind"],
            "rating": 4,
            "series_index": 2.5,
            "comments": "Line one\nLine two"
        }))
        .unwrap();
        let edit = full_edit(&changes).unwrap();
        assert_eq!(edit.authors.as_deref(), Some("Tan Malaka"));
        assert_eq!(edit.languages.as_deref(), Some("Indonesian"));
        assert_eq!(edit.rating.as_deref(), Some("4"));
        assert_eq!(edit.series_index.as_deref(), Some("2.5"));
        assert_eq!(edit.comments.as_deref(), Some("Line one\nLine two"));
    }
}
