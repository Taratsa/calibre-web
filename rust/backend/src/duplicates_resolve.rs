//! Duplicate preview, resolution and settings routes.
//!
//! The resolver deliberately delegates catalogue and application cleanup to `books_delete` and `books_merge`.
//! This module only selects a winner, makes a copy of each losing book folder, and records the resolution audit row.

use crate::books_admin::{Editor, editor};
use crate::books_delete;
use crate::books_merge;
use crate::duplicate_index::groups;
use crate::jobs::{Ctx, Job};
use crate::twofa::{client_ip, csrf_ok, now, parse_form};
use crate::{AppState, authdb};
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chrono::Utc;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::collections::HashSet;
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
const VALID_STRATEGIES: [&str; 6] = [
    "newest",
    "oldest",
    "merge",
    "highest_quality_format",
    "most_metadata",
    "largest_file_size",
];
const RESOLUTION_NAME: &str = "Duplicate resolution";
const DEFAULT_FORMAT_PRIORITY: [(&str, i64); 14] = [
    ("EPUB", 100),
    ("KEPUB", 95),
    ("MOBI", 80),
    ("AZW3", 80),
    ("AZW", 70),
    ("PDF", 60),
    ("CBZ", 50),
    ("CBR", 50),
    ("FB2", 60),
    ("DJVU", 50),
    ("TXT", 30),
    ("HTML", 30),
    ("RTF", 30),
    ("OTHER", 10),
];

static ACTIVE: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

fn active_set() -> &'static Mutex<HashSet<PathBuf>> {
    &ACTIVE
}
fn reserve(app_db: &Path) -> bool {
    active_set()
        .lock()
        .expect("duplicate resolution reservation lock")
        .insert(app_db.to_owned())
}

fn release(app_db: &Path) {
    active_set()
        .lock()
        .expect("duplicate resolution reservation lock")
        .remove(app_db);
}

fn reserved(app_db: &Path) -> bool {
    active_set()
        .lock()
        .expect("duplicate resolution reservation lock")
        .contains(app_db)
}

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/duplicates/resolving", get(resolving))
        .route("/duplicates/preview-resolution", post(preview))
        .route("/duplicates/execute-resolution", post(execute))
        .route(
            "/duplicates/settings",
            get(settings_get).post(settings_post),
        )
}

fn json_response(status: StatusCode, value: Value) -> Response {
    let mut response = (status, value.to_string()).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response
}

fn active(state: &Arc<AppState>) -> bool {
    if reserved(&state.app_db) {
        return true;
    }
    state
        .queue()
        .tasks()
        .iter()
        .any(|task| task.name == RESOLUTION_NAME && !task.stat.dead())
}

fn resolving_fragment() -> Response {
    let body = "<p id=\"dup_resolving\" class=\"flash\" role=\"status\" aria-live=\"polite\" hx-get=\"/duplicates/resolving\" hx-trigger=\"every 2s\" hx-swap=\"outerHTML\">Resolving duplicates in the background. This page reloads when it finishes; progress is also on the Tasks page. <a href=\"/tasks\">View Background Tasks</a></p>";
    let mut response = body.into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    response
}

async fn resolving(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let editor = match editor(&state, &headers, "/duplicates/resolving").await {
        Ok(editor) => editor,
        Err(response) => return *response,
    };
    let _ = editor;
    if active(&state) {
        return resolving_fragment();
    }
    let mut response = "".into_response();
    response
        .headers_mut()
        .insert("hx-refresh", HeaderValue::from_static("true"));
    response
}

fn payload(headers: &HeaderMap, body: &Bytes) -> (Vec<(String, String)>, Option<Value>) {
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/json"));
    if is_json {
        let value = serde_json::from_slice::<Value>(body).ok();
        let form = value
            .as_ref()
            .and_then(Value::as_object)
            .map(|object| {
                object
                    .iter()
                    .map(|(key, value)| {
                        let value = match value {
                            Value::String(value) => value.clone(),
                            _ => value.to_string(),
                        };
                        (key.clone(), value)
                    })
                    .collect()
            })
            .unwrap_or_default();
        (form, value)
    } else {
        (parse_form(&String::from_utf8_lossy(body)), None)
    }
}

fn with_header_csrf(headers: &HeaderMap, mut form: Vec<(String, String)>) -> Vec<(String, String)> {
    if let Some(token) = headers
        .get("x-csrftoken")
        .and_then(|value| value.to_str().ok())
        .filter(|token| !token.is_empty())
    {
        form.push(("csrf_token".to_owned(), token.to_owned()));
    }
    form
}

fn form_value<'a>(form: &'a [(String, String)], name: &str) -> &'a str {
    form.iter()
        .rev()
        .find(|(key, _)| key == name)
        .map_or("", |(_, value)| value.as_str())
}

fn strategy(form: &[(String, String)]) -> String {
    let value = form_value(form, "strategy");
    if value.is_empty() {
        "newest".to_owned()
    } else {
        value.to_owned()
    }
}

fn check_csrf<'a>(
    state: &'a Arc<AppState>,
    headers: &'a HeaderMap,
    form: &'a [(String, String)],
    editor: &'a Editor,
) -> impl Future<Output = bool> + 'a {
    csrf_ok(state, headers, form, &editor.secret, now())
}

fn invalid_strategy(strategy: &str) -> Value {
    json!({
        "success": false,
        "resolved_count": 0,
        "deleted_count": 0,
        "kept_count": 0,
        "errors": [format!("Invalid strategy: {strategy}")],
    })
}

fn valid_strategy(strategy: &str) -> bool {
    VALID_STRATEGIES.contains(&strategy)
}

async fn preview(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    let editor = match editor(&state, &headers, "/duplicates/preview-resolution").await {
        Ok(editor) => editor,
        Err(response) => return *response,
    };
    let (raw_form, _) = payload(&headers, &body);
    let form = with_header_csrf(&headers, raw_form);
    if !check_csrf(&state, &headers, &form, &editor).await {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({"success":false,"error":"csrf"}),
        );
    }
    let selected = strategy(&form);
    if !valid_strategy(&selected) {
        return json_response(StatusCode::OK, invalid_strategy(&selected));
    }
    let app_db = state.app_db.clone();
    let metadata_db = editor.settings.metadata_db();
    let user = editor.access.id;
    let result =
        tokio::task::spawn_blocking(move || preview_inner(&app_db, &metadata_db, user, &selected))
            .await;
    match result {
        Ok(Ok(value)) => json_response(StatusCode::OK, value),
        Ok(Err(error)) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"success":false,"error":error}),
        ),
        Err(error) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"success":false,"error":error.to_string()}),
        ),
    }
}

fn queue_active(state: &Arc<AppState>) -> bool {
    active(state)
}

async fn execute(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    let editor = match editor(&state, &headers, "/duplicates/execute-resolution").await {
        Ok(editor) => editor,
        Err(response) => return *response,
    };
    let (raw_form, _) = payload(&headers, &body);
    let form = with_header_csrf(&headers, raw_form);
    if !check_csrf(&state, &headers, &form, &editor).await {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({"success":false,"error":"csrf"}),
        );
    }
    let selected = strategy(&form);
    if !valid_strategy(&selected) {
        return json_response(StatusCode::OK, invalid_strategy(&selected));
    }
    if !editor.can_delete() {
        return json_response(
            StatusCode::FORBIDDEN,
            json!({"success":false,"error":"Missing permission to delete books"}),
        );
    }
    if queue_active(&state) || !reserve(&state.app_db) {
        return json_response(
            StatusCode::CONFLICT,
            json!({"success":false,"error":"A duplicate resolution is already running"}),
        );
    }
    let settings = editor.settings.clone();
    let job = DuplicateResolutionJob {
        app_db: state.app_db.clone(),
        metadata_db: settings.metadata_db(),
        library: settings.book_path().to_path_buf(),
        strategy: selected,
        actor: editor.access.id,
        ip: client_ip(&headers),
        luxir: std::env::var("LUXIR_URL")
            .ok()
            .filter(|value| !value.is_empty()),
        unicode: settings.unicode_filename,
    };
    let id = state.queue().add(Some(&editor.name), job, false);
    json_response(
        StatusCode::OK,
        json!({"success":true,"queued":true,"task_id":id,"message":"Duplicate resolution queued"}),
    )
}

struct DuplicateResolutionJob {
    app_db: PathBuf,
    metadata_db: PathBuf,
    library: PathBuf,
    strategy: String,
    actor: i64,
    ip: String,
    luxir: Option<String>,
    unicode: bool,
}

impl Job for DuplicateResolutionJob {
    fn name(&self) -> String {
        RESOLUTION_NAME.to_owned()
    }

    fn cancellable(&self) -> bool {
        // A resolution can have copied some formats and deleted some books; stopping in the middle is unsafe.
        false
    }

    fn run(self: Box<Self>, ctx: &Ctx) -> Result<(), String> {
        let result = resolve_all(&self, ctx);
        release(&self.app_db);
        result
    }
}

#[derive(Clone, Debug)]
struct Format {
    format: String,
    size: i64,
}

#[derive(Clone, Debug)]
struct ResolutionBook {
    id: i64,
    title: String,
    path: String,
    timestamp: Option<String>,
    author_sort: String,
    comments: bool,
    isbn: bool,
    publisher: bool,
    series_index: bool,
    pubdate: bool,
    tags: i64,
    languages: i64,
    formats: Vec<Format>,
}

#[derive(Debug)]
struct Group {
    hash: String,
    title: String,
    author: String,
    ids: Vec<i64>,
}

fn text_value(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<String> {
    match row.get_ref(index)? {
        ValueRef::Null => Ok(String::new()),
        ValueRef::Integer(value) => Ok(value.to_string()),
        ValueRef::Real(value) => Ok(value.to_string()),
        ValueRef::Text(value) | ValueRef::Blob(value) => {
            Ok(String::from_utf8_lossy(value).into_owned())
        }
    }
}

fn scalar_count(conn: &Connection, sql: &str, id: i64) -> i64 {
    conn.query_row(sql, [id], |row| row.get::<_, i64>(0))
        .unwrap_or(0)
}

fn truthy(value: &str) -> bool {
    let value = value.trim();
    !value.is_empty() && value != "0" && value != "0.0"
}

fn load_book(conn: &Connection, id: i64) -> rusqlite::Result<Option<ResolutionBook>> {
    let row = conn
        .query_row(
            "SELECT title, path, CAST(timestamp AS TEXT), COALESCE(author_sort, '') FROM books WHERE id = ?1",
            [id],
            |row| {
                Ok((
                    text_value(row, 0)?,
                    text_value(row, 1)?,
                    text_value(row, 2)?,
                    text_value(row, 3)?,
                ))
            },
        )
        .optional()?;
    let Some((title, path, timestamp, author_sort)) = row else {
        return Ok(None);
    };
    let comments = scalar_count(
        conn,
        "SELECT COUNT(*) FROM comments WHERE book = ?1 AND COALESCE(text, '') <> ''",
        id,
    ) > 0;
    let isbn = scalar_count(
        conn,
        "SELECT COUNT(*) FROM identifiers WHERE book = ?1 AND lower(type) = 'isbn' AND COALESCE(val, '') <> ''",
        id,
    ) > 0;
    let publisher = scalar_count(
        conn,
        "SELECT COUNT(*) FROM books_publishers_link WHERE book = ?1",
        id,
    ) > 0;
    let tags = scalar_count(
        conn,
        "SELECT COUNT(*) FROM books_tags_link WHERE book = ?1",
        id,
    );
    let languages = scalar_count(
        conn,
        "SELECT COUNT(*) FROM books_languages_link WHERE book = ?1",
        id,
    );
    let series_index = conn
        .query_row(
            "SELECT CAST(series_index AS TEXT) FROM books WHERE id = ?1",
            [id],
            |row| text_value(row, 0),
        )
        .map(|value| truthy(&value))
        .unwrap_or(false);
    let pubdate = conn
        .query_row(
            "SELECT CAST(pubdate AS TEXT) FROM books WHERE id = ?1",
            [id],
            |row| text_value(row, 0),
        )
        .map(|value| truthy(&value))
        .unwrap_or(false);
    let mut formats = Vec::new();
    if let Ok(mut statement) = conn.prepare(
        "SELECT format, COALESCE(uncompressed_size, 0) FROM data WHERE book = ?1 ORDER BY id",
    ) {
        let rows = statement.query_map([id], |row| {
            Ok(Format {
                format: text_value(row, 0)?,
                size: row.get::<_, Option<i64>>(1)?.unwrap_or(0),
            })
        })?;
        for row in rows {
            formats.push(row?);
        }
    }
    Ok(Some(ResolutionBook {
        id,
        title,
        path,
        timestamp: (!timestamp.trim().is_empty()).then_some(timestamp),
        author_sort,
        comments,
        isbn,
        publisher,
        series_index,
        pubdate,
        tags,
        languages,
        formats,
    }))
}

fn load_group_books(metadata_db: &Path, ids: &[i64]) -> Result<Vec<ResolutionBook>, String> {
    let conn = crate::settings::open_read_only(metadata_db).map_err(|error| error.to_string())?;
    let mut books = Vec::new();
    for id in ids {
        if let Some(book) = load_book(&conn, *id).map_err(|error| error.to_string())? {
            books.push(book);
        }
    }
    Ok(books)
}

fn parse_group(value: &Value) -> Option<Group> {
    let ids = value
        .get("book_ids")?
        .as_array()?
        .iter()
        .filter_map(Value::as_i64)
        .collect::<Vec<_>>();
    Some(Group {
        hash: value.get("group_hash")?.as_str()?.to_owned(),
        title: value.get("title")?.as_str()?.to_owned(),
        author: value.get("author")?.as_str()?.to_owned(),
        ids,
    })
}

fn ensure_duplicate_settings(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO duplicate_settings
         (id, detection_enabled, use_title, use_author, use_language, use_series, use_publisher, use_format,
          scan_method, schedule_enabled, schedule_cron, auto_resolve_enabled, auto_resolve_strategy,
          auto_resolve_cooldown_minutes, format_priority)
         VALUES (1, 1, 1, 1, 1, 0, 0, 0, 'hybrid', 0, '', 0, 'newest', 0, '{}')",
        [],
    )?;
    Ok(())
}

fn load_groups(app_db: &Path, metadata_db: &Path, user: i64) -> Result<Vec<Group>, String> {
    let conn = authdb::open(app_db).map_err(|error| error.to_string())?;
    ensure_duplicate_settings(&conn).map_err(|error| error.to_string())?;
    drop(conn);
    let values = groups(app_db, metadata_db, Some(user))?;
    Ok(values.iter().filter_map(parse_group).collect())
}

fn timestamp_cmp(left: &ResolutionBook, right: &ResolutionBook) -> Ordering {
    match (&left.timestamp, &right.timestamp) {
        (Some(left), Some(right)) => left.cmp(right),
        (Some(_), None) => Ordering::Greater,
        (None, Some(_)) => Ordering::Less,
        (None, None) => Ordering::Equal,
    }
}

fn format_priority(value: &str) -> std::collections::HashMap<String, i64> {
    let mut priority = DEFAULT_FORMAT_PRIORITY
        .into_iter()
        .map(|(format, score)| (format.to_owned(), score))
        .collect::<std::collections::HashMap<_, _>>();
    if let Ok(Value::Object(values)) = serde_json::from_str::<Value>(value) {
        for (format, score) in values {
            if let Some(score) = score.as_i64() {
                priority.insert(format, score);
            }
        }
    }
    priority
}

fn best_format_score(
    book: &ResolutionBook,
    priority: &std::collections::HashMap<String, i64>,
) -> i64 {
    book.formats
        .iter()
        .map(|format| {
            priority
                .get(&format.format.trim().to_uppercase())
                .or_else(|| priority.get("OTHER"))
                .copied()
                .unwrap_or(10)
        })
        .max()
        .unwrap_or(0)
}

fn metadata_count(book: &ResolutionBook) -> i64 {
    i64::from(!book.title.is_empty())
        + i64::from(!book.author_sort.is_empty())
        + i64::from(book.comments)
        + i64::from(book.publisher)
        + i64::from(book.isbn)
        + i64::from(book.series_index)
        + i64::from(book.pubdate)
        + book.tags
        + book.languages
}

fn file_size(book: &ResolutionBook) -> i64 {
    book.formats.iter().map(|format| format.size).sum()
}

fn select_book<'a>(
    books: &'a [ResolutionBook],
    strategy: &str,
    priority: &std::collections::HashMap<String, i64>,
) -> Option<&'a ResolutionBook> {
    let first = books.first()?;
    let mut best = first;
    for candidate in books.iter().skip(1) {
        let better = match strategy {
            "oldest" => timestamp_cmp(candidate, best) == Ordering::Less,
            "highest_quality_format" => {
                (
                    best_format_score(candidate, priority),
                    timestamp_cmp(candidate, best),
                ) > (best_format_score(best, priority), Ordering::Equal)
            }
            "most_metadata" => {
                (metadata_count(candidate), timestamp_cmp(candidate, best))
                    > (metadata_count(best), Ordering::Equal)
            }
            "largest_file_size" => {
                (file_size(candidate), timestamp_cmp(candidate, best))
                    > (file_size(best), Ordering::Equal)
            }
            _ => timestamp_cmp(candidate, best) == Ordering::Greater,
        };
        if better {
            best = candidate;
        }
    }
    Some(best)
}

fn timestamp_display(timestamp: &Option<String>) -> String {
    let Some(timestamp) = timestamp else {
        return "Unknown".to_owned();
    };
    let timestamp = timestamp.replace('T', " ");
    timestamp.get(..16).unwrap_or(&timestamp).to_owned()
}

fn preview_inner(
    app_db: &Path,
    metadata_db: &Path,
    user: i64,
    strategy: &str,
) -> Result<Value, String> {
    let groups = load_groups(app_db, metadata_db, user)?;
    let no_groups = groups.is_empty();
    let priority = load_settings(app_db)?.format_priority;
    let priority = format_priority(&priority);
    let mut preview = Vec::new();
    let mut resolved_count = 0usize;
    let mut deleted_count = 0usize;
    let mut kept_count = 0usize;
    let mut errors = Vec::new();
    for group in groups {
        let books = load_group_books(metadata_db, &group.ids)?;
        let Some(kept) = select_book(&books, strategy, &priority) else {
            errors.push(format!(
                "Could not select book to keep for group: {}",
                group.title
            ));
            continue;
        };
        let deleted = books
            .iter()
            .filter(|book| book.id != kept.id)
            .collect::<Vec<_>>();
        if deleted.is_empty() {
            continue;
        }
        let mut kept_formats = kept
            .formats
            .iter()
            .map(|format| format.format.clone())
            .collect::<Vec<_>>();
        if strategy == "merge" {
            for book in &deleted {
                for format in &book.formats {
                    if !kept_formats.contains(&format.format) {
                        kept_formats.push(format.format.clone());
                    }
                }
            }
        }
        preview.push(json!({
            "group_hash": group.hash,
            "title": group.title,
            "author": group.author,
            "kept_book_id": kept.id,
            "kept_book_timestamp": timestamp_display(&kept.timestamp),
            "kept_book_formats": kept_formats,
            "deleted_book_ids": deleted.iter().map(|book| book.id).collect::<Vec<_>>(),
            "deleted_books_info": deleted.iter().map(|book| json!({
                "id": book.id,
                "timestamp": timestamp_display(&book.timestamp),
                "formats": book.formats.iter().map(|format| format.format.clone()).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
        }));
        resolved_count += 1;
        kept_count += 1;
        deleted_count += deleted.len();
    }
    let mut result = json!({
        "success": errors.is_empty(),
        "resolved_count": resolved_count,
        "deleted_count": deleted_count,
        "kept_count": kept_count,
        "errors": errors,
        "preview": preview,
    });
    if no_groups {
        result["message"] = Value::String("No unresolved duplicates found".to_owned());
    }
    Ok(result)
}

fn safe_book_folder(library: &Path, stored_path: &str) -> Result<Option<PathBuf>, String> {
    if stored_path.contains('\\') {
        return Err(format!("invalid book path: {stored_path}"));
    }
    let components = Path::new(stored_path).components().collect::<Vec<_>>();
    if components.len() != 2
        || components
            .iter()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(format!("invalid book path: {stored_path}"));
    }
    let root = std::fs::canonicalize(library).map_err(|error| error.to_string())?;
    let mut folder = root;
    for component in components {
        let Component::Normal(name) = component else {
            unreachable!("validated above")
        };
        folder.push(name);
    }
    if !folder.exists() {
        return Ok(None);
    }
    let metadata = std::fs::symlink_metadata(&folder).map_err(|error| error.to_string())?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(format!("book path is not a real directory: {stored_path}"));
    }
    let entries = std::fs::read_dir(&folder).map_err(|error| error.to_string())?;
    for entry in entries {
        let entry = entry.map_err(|error| error.to_string())?;
        let file_type = entry.file_type().map_err(|error| error.to_string())?;
        if file_type.is_dir() || file_type.is_symlink() {
            return Err(format!("path has subfolders: {stored_path}"));
        }
    }
    Ok(Some(folder))
}

fn copy_book_folder(source: &Path, destination: &Path) -> Result<(), String> {
    std::fs::create_dir_all(destination).map_err(|error| error.to_string())?;
    for entry in std::fs::read_dir(source).map_err(|error| error.to_string())? {
        let entry = entry.map_err(|error| error.to_string())?;
        let file_type = entry.file_type().map_err(|error| error.to_string())?;
        if !file_type.is_file() || file_type.is_symlink() {
            return Err(format!(
                "book folder contains a non-regular file: {}",
                entry.path().display()
            ));
        }
        std::fs::copy(entry.path(), destination.join(entry.file_name()))
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn backup_dir(app_db: &Path, hash: &str) -> Result<PathBuf, String> {
    let base = app_db.parent().unwrap_or_else(|| Path::new("."));
    let suffix = hash
        .chars()
        .take(8)
        .filter(|character| character.is_ascii_alphanumeric())
        .collect::<String>();
    let directory = base
        .join("processed_books")
        .join("duplicate_resolutions")
        .join(format!(
            "{}_group_{suffix}",
            Utc::now().format("%Y%m%d_%H%M%S")
        ));
    std::fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
    Ok(directory)
}

fn audit_resolution(
    app_db: &Path,
    actor: i64,
    ip: &str,
    group: &Group,
    kept: i64,
    deleted: &[i64],
    strategy: &str,
) {
    let details = json!({
        "group_title": group.title,
        "group_author": group.author,
        "kept_book_id": kept,
        "deleted_book_ids": deleted,
        "strategy": strategy,
        "trigger_type": "manual",
        "notes": format!("Resolved {} duplicate(s) using {strategy} strategy", deleted.len()),
    })
    .to_string();
    authdb::audit_resource(
        app_db,
        actor,
        "duplicate_resolution",
        "book_group",
        Some(&group.hash),
        &details,
        ip,
    );
}

fn resolve_all(job: &DuplicateResolutionJob, ctx: &Ctx) -> Result<(), String> {
    if !valid_strategy(&job.strategy) {
        return Err(format!("Invalid strategy: {}", job.strategy));
    }
    ctx.message("Loading duplicate groups");
    let groups = load_groups(&job.app_db, &job.metadata_db, job.actor)?;
    if groups.is_empty() {
        ctx.message("No duplicates to resolve");
        ctx.progress(1.0);
        return Ok(());
    }
    let priority = load_settings(&job.app_db)?;
    let priority = format_priority(&priority.format_priority);
    let total = groups.len();
    let mut failures = Vec::new();
    for (index, group) in groups.iter().enumerate() {
        let books = load_group_books(&job.metadata_db, &group.ids)?;
        let Some(kept) = select_book(&books, &job.strategy, &priority).cloned() else {
            failures.push(format!(
                "Could not select book to keep for group: {}",
                group.title
            ));
            continue;
        };
        let sources = books
            .iter()
            .filter(|book| book.id != kept.id)
            .cloned()
            .collect::<Vec<_>>();
        if sources.is_empty() {
            continue;
        }
        let directory = backup_dir(&job.app_db, &group.hash)?;
        let mut preflight_failed = false;
        for source in &sources {
            if let Err(error) = safe_book_folder(&job.library, &source.path).and_then(|folder| {
                if let Some(folder) = folder {
                    copy_book_folder(&folder, &directory.join(format!("book_{}", source.id)))?;
                }
                Ok(())
            }) {
                failures.push(format!(
                    "Group '{}': backup failed for book {}: {error}",
                    group.title, source.id
                ));
                preflight_failed = true;
                break;
            }
        }
        if preflight_failed {
            continue;
        }
        let mut deleted = Vec::new();
        if job.strategy == "merge" {
            let metadata_db = job.metadata_db.clone();
            let context = books_merge::Context {
                library: &job.library,
                metadata_db: &metadata_db,
                app_db: &job.app_db,
                luxir: job.luxir.as_deref(),
                unicode: job.unicode,
                actor: job.actor,
                ip: &job.ip,
            };
            match books_merge::merge_books(
                &context,
                kept.id,
                &sources.iter().map(|book| book.id).collect::<Vec<_>>(),
            ) {
                Ok(result) => {
                    deleted = result.sources;
                    failures.extend(result.errors.into_iter().map(|(title, error)| {
                        format!("Group '{}': {title}: {error}", group.title)
                    }));
                }
                Err(error) => {
                    failures.push(format!("Group '{}': merge failed: {error}", group.title))
                }
            }
        } else {
            for source in &sources {
                match books_delete::delete_books(
                    &job.library,
                    &job.metadata_db,
                    &job.app_db,
                    job.luxir.as_deref(),
                    &[source.id],
                ) {
                    Ok(result) => {
                        if result.deleted.contains(&source.id) {
                            deleted.push(source.id);
                        }
                        failures.extend(
                            result
                                .lines
                                .into_iter()
                                .map(|(_, error)| format!("Group '{}': {error}", group.title)),
                        );
                    }
                    Err(error) => failures.push(format!(
                        "Group '{}': failed to delete book {}: {error}",
                        group.title, source.id
                    )),
                }
            }
        }
        if !deleted.is_empty() {
            audit_resolution(
                &job.app_db,
                job.actor,
                &job.ip,
                group,
                kept.id,
                &deleted,
                &job.strategy,
            );
        }
        ctx.progress((index + 1) as f64 / total as f64);
    }
    ctx.message("Duplicate resolution completed");
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("; "))
    }
}

#[derive(Clone, Debug)]
struct DuplicateSettings {
    detection_enabled: bool,
    use_title: bool,
    use_author: bool,
    use_language: bool,
    use_series: bool,
    use_publisher: bool,
    use_format: bool,
    scan_method: String,
    schedule_enabled: bool,
    schedule_cron: String,
    auto_resolve_enabled: bool,
    auto_resolve_strategy: String,
    auto_resolve_cooldown_minutes: i64,
    format_priority: String,
}

fn bool_column(row: &rusqlite::Row<'_>, index: usize, default: bool) -> rusqlite::Result<bool> {
    Ok(row
        .get::<_, Option<i64>>(index)?
        .map_or(default, |value| value != 0))
}

fn load_settings(app_db: &Path) -> Result<DuplicateSettings, String> {
    let conn = authdb::open(app_db).map_err(|error| error.to_string())?;
    ensure_duplicate_settings(&conn).map_err(|error| error.to_string())?;
    conn.query_row(
        "SELECT detection_enabled, use_title, use_author, use_language, use_series, use_publisher, use_format,
                COALESCE(scan_method, 'hybrid'), COALESCE(schedule_enabled, 0), COALESCE(schedule_cron, ''),
                COALESCE(auto_resolve_enabled, 0), COALESCE(auto_resolve_strategy, 'newest'),
                COALESCE(auto_resolve_cooldown_minutes, 0), COALESCE(format_priority, '{}')
         FROM duplicate_settings WHERE id = 1",
        [],
        |row| {
            Ok(DuplicateSettings {
                detection_enabled: bool_column(row, 0, true)?,
                use_title: bool_column(row, 1, true)?,
                use_author: bool_column(row, 2, true)?,
                use_language: bool_column(row, 3, true)?,
                use_series: bool_column(row, 4, false)?,
                use_publisher: bool_column(row, 5, false)?,
                use_format: bool_column(row, 6, false)?,
                scan_method: row.get(7)?,
                schedule_enabled: bool_column(row, 8, false)?,
                schedule_cron: row.get(9)?,
                auto_resolve_enabled: bool_column(row, 10, false)?,
                auto_resolve_strategy: row.get(11)?,
                auto_resolve_cooldown_minutes: row.get(12)?,
                format_priority: row.get(13)?,
            })
        },
    )
    .map_err(|error| error.to_string())
}

fn settings_value(settings: &DuplicateSettings) -> Value {
    json!({
        "duplicate_detection_enabled": i64::from(settings.detection_enabled),
        "duplicate_detection_title": i64::from(settings.use_title),
        "duplicate_detection_author": i64::from(settings.use_author),
        "duplicate_detection_language": i64::from(settings.use_language),
        "duplicate_detection_series": i64::from(settings.use_series),
        "duplicate_detection_publisher": i64::from(settings.use_publisher),
        "duplicate_detection_format": i64::from(settings.use_format),
        "duplicate_detection_use_sql": 1,
        "duplicate_scan_method": settings.scan_method,
        "duplicate_scan_enabled": i64::from(settings.schedule_enabled),
        "duplicate_scan_cron": settings.schedule_cron,
        "duplicate_auto_resolve_enabled": i64::from(settings.auto_resolve_enabled),
        "duplicate_auto_resolve_strategy": settings.auto_resolve_strategy,
        "duplicate_auto_resolve_cooldown_minutes": settings.auto_resolve_cooldown_minutes,
        "duplicate_format_priority": settings.format_priority,
    })
}

async fn settings_get(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    match editor(&state, &headers, "/duplicates/settings").await {
        Ok(_) => {}
        Err(response) => return *response,
    }
    let app_db = state.app_db.clone();
    match tokio::task::spawn_blocking(move || load_settings(&app_db)).await {
        Ok(Ok(settings)) => {
            let value = settings_value(&settings);
            json_response(StatusCode::OK, json!({"success":true,"settings":value}))
        }
        Ok(Err(error)) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"success":false,"error":error}),
        ),
        Err(error) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"success":false,"error":error.to_string()}),
        ),
    }
}

fn bool_form(form: &[(String, String)], name: &str) -> bool {
    matches!(
        form_value(form, name).to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn field_or_prefixed<'a>(form: &'a [(String, String)], plain: &str, prefixed: &str) -> &'a str {
    let value = form_value(form, plain);
    if value.is_empty() {
        form_value(form, prefixed)
    } else {
        value
    }
}

fn criteria_fingerprint(settings: &DuplicateSettings) -> String {
    let mut title = settings.use_title;
    let mut author = settings.use_author;
    if !(title
        || author
        || settings.use_language
        || settings.use_series
        || settings.use_publisher
        || settings.use_format)
    {
        title = true;
        author = true;
    }
    let mut text = String::from("{\"normalization_version\":\"duplicate-index-v1\",\"criteria\":{");
    for (index, (name, enabled)) in [
        ("title", title),
        ("author", author),
        ("language", settings.use_language),
        ("series", settings.use_series),
        ("publisher", settings.use_publisher),
        ("format", settings.use_format),
    ]
    .into_iter()
    .enumerate()
    {
        if index > 0 {
            text.push(',');
        }
        text.push_str(&format!(
            "\"{name}\":{}",
            if enabled { "true" } else { "false" }
        ));
    }
    text.push_str("}}");
    hex::encode(Sha256::digest(text.as_bytes()))
}

fn update_settings(app_db: &Path, form: &[(String, String)]) -> Result<(), String> {
    let old_fingerprint = authdb::open(app_db)
        .map_err(|error| error.to_string())?
        .query_row(
            "SELECT COALESCE(criteria_fingerprint, '') FROM duplicate_index_cache WHERE id = 1",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| error.to_string())?
        .unwrap_or_default();
    let scan_method = match field_or_prefixed(form, "scan_method", "duplicate_scan_method") {
        "python" | "sql" | "hybrid" => {
            field_or_prefixed(form, "scan_method", "duplicate_scan_method").to_owned()
        }
        _ => "hybrid".to_owned(),
    };
    let strategy = field_or_prefixed(
        form,
        "auto_resolve_strategy",
        "duplicate_auto_resolve_strategy",
    );
    let strategy = if valid_strategy(strategy) {
        strategy
    } else {
        "newest"
    };
    let cooldown = field_or_prefixed(
        form,
        "auto_resolve_cooldown_minutes",
        "duplicate_auto_resolve_cooldown_minutes",
    )
    .parse::<i64>()
    .unwrap_or(0);
    let priority_input = field_or_prefixed(form, "format_priority", "duplicate_format_priority");
    let priority = serde_json::from_str::<Value>(priority_input)
        .ok()
        .filter(Value::is_object)
        .map_or_else(|| "{}".to_owned(), |value| value.to_string());
    let settings = DuplicateSettings {
        detection_enabled: bool_form(form, "detection_enabled"),
        use_title: bool_form(form, "use_title"),
        use_author: bool_form(form, "use_author"),
        use_language: bool_form(form, "use_language"),
        use_series: bool_form(form, "use_series"),
        use_publisher: bool_form(form, "use_publisher"),
        use_format: bool_form(form, "use_format"),
        scan_method,
        schedule_enabled: bool_form(form, "schedule_enabled"),
        schedule_cron: field_or_prefixed(form, "schedule_cron", "duplicate_scan_cron")
            .trim()
            .to_owned(),
        auto_resolve_enabled: bool_form(form, "auto_resolve_enabled"),
        auto_resolve_strategy: strategy.to_owned(),
        auto_resolve_cooldown_minutes: cooldown,
        format_priority: priority,
    };
    let new_fingerprint = criteria_fingerprint(&settings);
    let conn = authdb::open(app_db).map_err(|error| error.to_string())?;
    ensure_duplicate_settings(&conn).map_err(|error| error.to_string())?;
    conn.execute(
        "UPDATE duplicate_settings SET detection_enabled=?1, use_title=?2, use_author=?3, use_language=?4,
         use_series=?5, use_publisher=?6, use_format=?7, scan_method=?8, schedule_enabled=?9, schedule_cron=?10,
         auto_resolve_enabled=?11, auto_resolve_strategy=?12, auto_resolve_cooldown_minutes=?13, format_priority=?14,
         updated_at=datetime('now') WHERE id=1",
        params![
            settings.detection_enabled,
            settings.use_title,
            settings.use_author,
            settings.use_language,
            settings.use_series,
            settings.use_publisher,
            settings.use_format,
            settings.scan_method,
            settings.schedule_enabled,
            settings.schedule_cron,
            settings.auto_resolve_enabled,
            settings.auto_resolve_strategy,
            settings.auto_resolve_cooldown_minutes,
            settings.format_priority,
        ],
    )
    .map_err(|error| error.to_string())?;
    if !old_fingerprint.is_empty() && old_fingerprint != new_fingerprint {
        conn.execute(
            "INSERT INTO duplicate_index_cache (id, scan_pending) VALUES (1,1)
             ON CONFLICT(id) DO UPDATE SET scan_pending=1",
            [],
        )
        .map_err(|error| error.to_string())?;
    }
    Ok(())
}

async fn settings_post(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let editor = match editor(&state, &headers, "/duplicates/settings").await {
        Ok(editor) => editor,
        Err(response) => return *response,
    };
    let (raw_form, _) = payload(&headers, &body);
    let form = with_header_csrf(&headers, raw_form);
    if !check_csrf(&state, &headers, &form, &editor).await {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({"success":false,"error":"csrf"}),
        );
    }
    let app_db = state.app_db.clone();
    match tokio::task::spawn_blocking(move || update_settings(&app_db, &form)).await {
        Ok(Ok(())) => json_response(
            StatusCode::OK,
            json!({"success":true,"message":"Duplicate settings saved"}),
        ),
        Ok(Err(error)) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"success":false,"error":error}),
        ),
        Err(error) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"success":false,"error":error.to_string()}),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strategy_ties_keep_the_first_book() {
        let first = ResolutionBook {
            id: 1,
            title: "same".to_owned(),
            path: "a/one".to_owned(),
            timestamp: Some("2020-01-01".to_owned()),
            author_sort: String::new(),
            comments: false,
            isbn: false,
            publisher: false,
            series_index: false,
            pubdate: false,
            tags: 0,
            languages: 0,
            formats: Vec::new(),
        };
        let second = ResolutionBook {
            id: 2,
            ..first.clone()
        };
        let priority = format_priority("{}");
        assert_eq!(
            select_book(&[first, second], "newest", &priority)
                .unwrap()
                .id,
            1
        );
    }

    #[test]
    fn invalid_book_paths_are_refused_before_delete() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("author/book/extra")).unwrap();
        let error = safe_book_folder(dir.path(), "author/book").unwrap_err();
        assert!(error.contains("subfolders"));
    }
}
