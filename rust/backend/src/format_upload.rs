//! `POST /upload`: add a PDF or EPUB to an existing book from the editor's "Upload Format" form.
//!
//! This is deliberately separate from [`crate::upload_admin`], which creates new books.  The editor form has a
//! different contract: it receives `book_id`, uses Calibre's existing file stem, and writes one `data` row without
//! replacing a format already in the catalogue.  Requests this port does not model are answered here: a file that is
//! not a PDF or EPUB is `415`, a Google Drive library is `501`, and the `btn-upload` (new book) field of Flask's same
//! route is retired with `410` because the supported path is `POST /upload/books` ([`crate::upload_admin`]), which
//! every upload control on the pages posts to.

use crate::upload_admin::content_matches;
use crate::webhook_upload::{failure, json_response};
use crate::{AppState, authdb, authors, bookedit, library, session, settings, twofa};
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, FromRequest, Multipart, State};
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::response::Response;
use axum::routing::post;
use rusqlite::{OptionalExtension, params};
use serde_json::json;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::AsyncWriteExt;

const ROLE_UPLOAD: i64 = 1 << 2;
/// Keep this in line with the other upload endpoint.  Files are spooled to the temporary filesystem before the DB write.
const MAX_BODY: usize = 500 * 1024 * 1024;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/upload", post(upload))
        .layer(DefaultBodyLimit::max(MAX_BODY))
}

struct Uploaded {
    extension: String,
    temporary: PathBuf,
    size: i64,
}

struct ParsedForm {
    book_id: Option<i64>,
    csrf_token: Option<String>,
    files: Vec<Uploaded>,
}

/// The marker `parse_form` returns when the form carries the new-book field.
const NEW_BOOK_FIELD: &str = "new-book upload";

/// `btn-upload` on `/upload` created a book in Flask. The Upload button posts to `/upload/books` instead, so this
/// spelling is retired rather than reimplemented a second time.
fn retired_new_book() -> Response {
    failure(
        StatusCode::GONE,
        "New books are uploaded with POST /upload/books",
    )
}

fn csrf_failure() -> Response {
    failure(
        StatusCode::BAD_REQUEST,
        "The CSRF token is missing or invalid.",
    )
}

fn temporary_path(extension: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "pustaka-format-upload-{}.{}",
        crate::random::hex(8),
        extension
    ))
}

async fn spool(
    field: &mut axum::extract::multipart::Field<'_>,
    path: &Path,
) -> Result<u64, String> {
    let mut file = tokio::fs::File::create(path)
        .await
        .map_err(|error| error.to_string())?;
    let mut written = 0u64;
    loop {
        match field.chunk().await {
            Ok(Some(chunk)) => {
                written += chunk.len() as u64;
                file.write_all(&chunk)
                    .await
                    .map_err(|error| error.to_string())?;
            }
            Ok(None) => break,
            Err(error) => return Err(error.to_string()),
        }
    }
    file.flush().await.map_err(|error| error.to_string())?;
    Ok(written)
}

fn remove_temporaries(files: &[Uploaded]) {
    for file in files {
        let _ = std::fs::remove_file(&file.temporary);
    }
}

/// Parse the form, spooling every file to a temporary path.
async fn parse_form(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    body: Bytes,
) -> Result<ParsedForm, String> {
    let mut builder = Request::builder().method(Method::POST).uri("/upload");
    if let Some(content_type) = headers.get(header::CONTENT_TYPE) {
        builder = builder.header(header::CONTENT_TYPE, content_type);
    }
    let mut request = builder
        .body(Body::from(body))
        .map_err(|error| format!("cannot build upload form: {error}"))?;
    // The rebuilt request lost the router's DefaultBodyLimit extension, so Multipart would fall back to
    // axum's 2 MiB default and reject every larger PDF after the body was already read.
    DefaultBodyLimit::max(MAX_BODY).apply(&mut request);
    let mut form = Multipart::from_request(request, state)
        .await
        .map_err(|error| format!("cannot read the upload form: {error}"))?;
    let mut parsed = ParsedForm {
        book_id: None,
        csrf_token: None,
        files: Vec::new(),
    };
    loop {
        let Some(mut field) = form
            .next_field()
            .await
            .map_err(|error| format!("cannot read the upload form: {error}"))?
        else {
            break;
        };
        match field.name() {
            Some("book_id") => {
                let value = field
                    .text()
                    .await
                    .map_err(|error| format!("cannot read book id: {error}"))?;
                parsed.book_id = value.trim().parse::<i64>().ok();
            }
            Some("csrf_token") => {
                parsed.csrf_token = Some(
                    field
                        .text()
                        .await
                        .map_err(|error| format!("cannot read CSRF token: {error}"))?,
                );
            }
            Some("btn-upload-format") => {
                let name = field.file_name().unwrap_or_default().to_owned();
                let extension = name
                    .rsplit_once('.')
                    .map(|(_, extension)| extension.to_lowercase())
                    .unwrap_or_default();
                // Spool first: the CSRF form field may follow the file, and the check runs once the form is read.
                let temporary = temporary_path(&extension);
                let size = match spool(&mut field, &temporary).await {
                    Ok(size) => size,
                    Err(error) => {
                        let _ = std::fs::remove_file(&temporary);
                        remove_temporaries(&parsed.files);
                        return Err(format!("cannot store the upload: {error}"));
                    }
                };
                parsed.files.push(Uploaded {
                    extension,
                    temporary,
                    size: i64::try_from(size).unwrap_or(i64::MAX),
                });
            }
            Some("btn-upload") => {
                while field
                    .chunk()
                    .await
                    .map_err(|error| format!("cannot read the upload form: {error}"))?
                    .is_some()
                {}
                remove_temporaries(&parsed.files);
                return Err(NEW_BOOK_FIELD.to_owned());
            }
            _ => {
                // Drain unknown fields so multipart parsing can continue.
                while field
                    .chunk()
                    .await
                    .map_err(|error| format!("cannot read the upload form: {error}"))?
                    .is_some()
                {}
            }
        }
    }
    Ok(parsed)
}

async fn upload(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    let Ok(settings) = state.settings().await else {
        return failure(StatusCode::INTERNAL_SERVER_ERROR, "Settings unavailable");
    };
    let access = match session::identify(&state, &settings, &headers).await {
        Ok(session::Who::User(access)) => access,
        Ok(session::Who::Anonymous(_)) => {
            return failure(StatusCode::UNAUTHORIZED, "Authentication required");
        }
        Err(_) => return failure(StatusCode::UNAUTHORIZED, "Authentication required"),
    };
    if access.role & ROLE_UPLOAD == 0 {
        return failure(StatusCode::FORBIDDEN, "Upload permission required");
    }

    let secret = state.secret(&settings);
    let header_token = headers
        .get("x-csrftoken")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    if let Some(token) = &header_token {
        let form = vec![("csrf_token".to_owned(), token.clone())];
        if !twofa::csrf_ok(&state, &headers, &form, &secret, twofa::now()).await {
            return csrf_failure();
        }
    }

    let parsed = match parse_form(&state, &headers, body).await {
        Ok(parsed) => parsed,
        Err(error) if error == NEW_BOOK_FIELD => return retired_new_book(),
        Err(error) => return failure(StatusCode::BAD_REQUEST, error),
    };
    if header_token.is_none() {
        let Some(token) = parsed.csrf_token.as_deref() else {
            remove_temporaries(&parsed.files);
            return csrf_failure();
        };
        let form = vec![("csrf_token".to_owned(), token.to_owned())];
        if !twofa::csrf_ok(&state, &headers, &form, &secret, twofa::now()).await {
            remove_temporaries(&parsed.files);
            return csrf_failure();
        }
    }

    // Done after auth and CSRF, so an unauthenticated request learns nothing about the library's configuration.
    if settings.use_google_drive {
        remove_temporaries(&parsed.files);
        return failure(
            StatusCode::NOT_IMPLEMENTED,
            "Google Drive libraries are not supported",
        );
    }
    if parsed
        .files
        .iter()
        .any(|file| !matches!(file.extension.as_str(), "pdf" | "epub"))
    {
        remove_temporaries(&parsed.files);
        return failure(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Only PDF and EPUB files are allowed",
        );
    }
    // The extension is only a claim: the stored bytes must be the format they name (a ZIP bomb or an HTML/XHTML
    // payload renamed `.epub` would otherwise reach the reader's sanitizer and the OCR extractor).
    for file in &parsed.files {
        use std::io::Read;
        let mut head = vec![0u8; 4096];
        let read = match std::fs::File::open(&file.temporary)
            .and_then(|mut source| source.read(&mut head))
        {
            Ok(read) => read,
            Err(error) => {
                remove_temporaries(&parsed.files);
                return failure(
                    StatusCode::BAD_REQUEST,
                    format!("cannot read upload: {error}"),
                );
            }
        };
        if !content_matches(&file.extension, &head[..read]) {
            remove_temporaries(&parsed.files);
            return failure(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "The file content does not match its extension",
            );
        }
    }
    let Some(book_id) = parsed.book_id else {
        remove_temporaries(&parsed.files);
        return failure(StatusCode::BAD_REQUEST, "Book id is required");
    };
    if parsed.files.is_empty() {
        return failure(StatusCode::BAD_REQUEST, "No file provided");
    }

    let (settings, app_db, locale, user, ip, language, denied, allowed) = (
        (*settings).clone(),
        state.app_db.clone(),
        access.locale.clone(),
        access.id,
        twofa::client_ip(&headers),
        access.language.clone(),
        access.denied.clone(),
        access.allowed.clone(),
    );
    let result = tokio::task::spawn_blocking(move || {
        let result = add_formats(
            &settings,
            &app_db,
            &locale,
            book_id,
            parsed.files,
            (&language, &denied, &allowed),
        );
        if let Ok(()) = result {
            authdb::audit_resource(
                &app_db,
                user,
                "upload",
                "book_format",
                Some(&book_id.to_string()),
                "New format uploaded for book",
                &ip,
            );
        }
        result
    })
    .await;
    match result {
        Ok(Ok(())) => json_response(
            StatusCode::OK,
            json!({ "location": format!("/admin/book/{book_id}") }),
        ),
        Ok(Err(error)) if error == "Book not found" => failure(StatusCode::NOT_FOUND, error),
        Ok(Err(error)) => failure(StatusCode::BAD_REQUEST, error),
        Err(error) => {
            tracing::error!("format upload task failed: {error}");
            failure(StatusCode::INTERNAL_SERVER_ERROR, "Upload failed")
        }
    }
}

fn safe_book_path(path: &str) -> bool {
    let path = Path::new(path);
    !path.is_absolute()
        && path
            .components()
            .all(|component| !matches!(component, std::path::Component::ParentDir))
}

fn move_upload(source: &Path, target: &Path) -> Result<(), String> {
    match std::fs::rename(source, target) {
        Ok(()) => Ok(()),
        Err(rename_error) => {
            std::fs::copy(source, target).map_err(|copy_error| {
                format!("cannot store file: {rename_error}; copy failed: {copy_error}")
            })?;
            std::fs::remove_file(source)
                .map_err(|error| format!("cannot remove temporary upload: {error}"))
        }
    }
}

/// Add all formats in one metadata transaction.  The destination files are written before commit and removed on every
/// error, including an integrity/trigger failure, so a successful response is the only state in which a new file can
/// remain in the library.
fn add_formats(
    settings: &settings::Settings,
    app_db: &Path,
    locale: &str,
    book_id: i64,
    files: Vec<Uploaded>,
    visibility: (&str, &str, &str),
) -> Result<(), String> {
    let mut written = Vec::<PathBuf>::new();
    let mut created_folder: Option<PathBuf> = None;
    let result = (|| {
        let metadata_db = settings.metadata_db();
        let (language, denied, allowed) = visibility;
        if !library::book_visible(&metadata_db, book_id, language, denied, allowed)
            .map_err(|error| error.to_string())?
        {
            return Err("Book not found".to_owned());
        }
        let mut conn = authors::open_library(&metadata_db, Some(bookedit::title_regex(app_db)))
            .map_err(|error| error.to_string())?;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let (title, path): (String, String) = tx
            .query_row(
                "SELECT title, path FROM books WHERE id = ?1",
                [book_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "Book not found".to_owned())?;
        if !safe_book_path(&path) {
            return Err("Book path is invalid".to_owned());
        }
        let folder = settings.book_path().join(&path);
        if !folder.is_dir() {
            std::fs::create_dir_all(&folder)
                .map_err(|error| format!("cannot create book folder: {error}"))?;
            created_folder = Some(folder.clone());
        }

        let primary_author: Option<String> = tx
            .query_row(
                "SELECT a.name FROM authors a JOIN books_authors_link l ON l.author = a.id
                 WHERE l.book = ?1 ORDER BY l.id LIMIT 1",
                [book_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let existing_stem: Option<String> = tx
            .query_row(
                "SELECT name FROM data WHERE book = ?1 ORDER BY id LIMIT 1",
                [book_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let stem = existing_stem
            .filter(|value| !value.is_empty())
            .or_else(|| {
                let author = primary_author
                    .as_deref()
                    .unwrap_or_else(|| bookedit::unknown_word(locale));
                let title = crate::filename::library_name(&title, 42, settings.unicode_filename)?;
                let author = crate::filename::library_name(author, 42, settings.unicode_filename)?;
                Some(format!("{title} - {author}"))
            })
            .ok_or_else(|| "Book title or author leaves no file name".to_owned())?;
        if stem.contains('/') || stem.contains('\\') || stem == "." || stem == ".." {
            return Err("Book file name is invalid".to_owned());
        }
        let mut formats = HashSet::new();
        {
            let mut statement = tx
                .prepare("SELECT format FROM data WHERE book = ?1")
                .map_err(|error| error.to_string())?;
            let rows = statement
                .query_map([book_id], |row| row.get::<_, String>(0))
                .map_err(|error| error.to_string())?;
            for row in rows {
                formats.insert(row.map_err(|error| error.to_string())?.to_uppercase());
            }
        }
        for file in &files {
            let format = file.extension.to_uppercase();
            if !matches!(format.as_str(), "PDF" | "EPUB") {
                return Err("Only PDF and EPUB files are allowed".to_owned());
            }
            let target = folder.join(format!("{stem}.{}", file.extension));
            if target.exists() {
                let replacement = target.with_file_name(format!(
                    "{}.upload",
                    target
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("format")
                ));
                move_upload(&file.temporary, &replacement)?;
                std::fs::rename(&replacement, &target)
                    .map_err(|error| format!("cannot replace format file: {error}"))?;
                tx.execute(
                    "UPDATE data SET uncompressed_size = ?3 WHERE book = ?1 AND format = ?2",
                    params![book_id, format, file.size],
                )
                .map_err(|error| error.to_string())?;
                written.push(target);
                continue;
            }
            if !formats.insert(format.clone()) {
                return Err(format!("Format {format} already exists for this book"));
            }
            move_upload(&file.temporary, &target)?;
            written.push(target);
            tx.execute(
                "INSERT INTO data (book, format, uncompressed_size, name) VALUES (?1, ?2, ?3, ?4)",
                params![book_id, format, file.size, stem],
            )
            .map_err(|error| error.to_string())?;
        }
        tx.execute(
            "UPDATE books SET last_modified = ?2 WHERE id = ?1",
            params![book_id, authors::now_stamp()],
        )
        .map_err(|error| error.to_string())?;
        tx.execute(
            "INSERT OR IGNORE INTO metadata_dirtied (book) VALUES (?1)",
            [book_id],
        )
        .map_err(|error| error.to_string())?;
        let app = authdb::open(app_db).map_err(|error| error.to_string())?;
        app.execute(
            "INSERT INTO duplicate_index_cache (id, scan_pending) VALUES (1, 1)
             ON CONFLICT(id) DO UPDATE SET scan_pending = 1",
            [],
        )
        .map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())?;
        for (file, target) in files.iter().zip(written.iter()) {
            crate::fixity::record_path(
                app_db,
                settings.book_path(),
                book_id,
                &file.extension,
                target,
            );
        }
        Ok(())
    })();

    if result.is_err() {
        for path in written.iter().rev() {
            let _ = std::fs::remove_file(path);
        }
        if let Some(folder) = created_folder {
            let _ = std::fs::remove_dir_all(folder);
        }
    }
    remove_temporaries(&files);
    result
}

#[cfg(test)]
mod tests {
    use super::safe_book_path;

    #[test]
    fn rejects_parent_directory_book_paths() {
        assert!(safe_book_path("Author/Book (1)"));
        assert!(!safe_book_path("../outside"));
        assert!(!safe_book_path("/absolute"));
    }
}
