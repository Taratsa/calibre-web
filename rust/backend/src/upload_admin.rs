//! `POST /upload/books`: the header Upload button. Port of the `btn-upload` branch of `cps/editbooks.py: upload` plus
//! `file_handling_on_upload`, creating one book per file through the same core as the upload bot (`book_create`).
//!
//! Each file is streamed to a temporary file (a 300 MB PDF never sits in memory), checked, turned into a book in one
//! transaction and answered in a per-file result, so one bad file does not stop the rest. The page script sends one
//! request per file to draw a progress bar for each; the endpoint itself accepts several files in one request.
//!
//! Differences from Flask, on purpose (AGENTS.md): the content check is a table of magic bytes instead of libmagic
//! (`validate_mime_type`), a format without a metadata reader keeps the file name as its title (Flask does the same for
//! formats whose optional readers are missing), and nothing is queued on the worker (`TaskUpload` only listed the
//! upload on `/tasks`; thumbnails warm on a separate worker). Adding a FORMAT to an existing
//! book (`btn-upload-format`) stays on Flask's `/upload`.

use crate::book_create::create_book;
use crate::webhook_upload::{failure, json_response};
use crate::{AppState, authdb, session, twofa};
use axum::Router;
use axum::extract::{DefaultBodyLimit, Multipart, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::post;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::AsyncWriteExt;

const ROLE_ADMIN: i64 = 1;
const ROLE_UPLOAD: i64 = 1 << 2;
const ROLE_EDIT: i64 = 1 << 3;

/// Caddy's `request_body max_size`; the whole request, framing included.
const MAX_BODY: usize = 500 * 1024 * 1024;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/upload/books", post(upload))
        .layer(DefaultBodyLimit::max(MAX_BODY))
}

fn t(locale: &str, en: &'static str, id: &'static str) -> &'static str {
    if locale.starts_with("en") { en } else { id }
}

/// Flask's `validate_mime_type` asks libmagic whether the content matches an allowed type. There is no libmagic here, so
/// the content is checked against the signature of the format its extension names; an extension with no entry is refused.
pub(crate) fn content_matches(extension: &str, head: &[u8]) -> bool {
    let starts = |prefix: &[u8]| head.starts_with(prefix);
    let at = |offset: usize, tag: &[u8]| head.get(offset..offset + tag.len()) == Some(tag);
    match extension {
        "pdf" => head.windows(5).take(1024).any(|window| window == b"%PDF-"),
        "epub" | "kepub" | "cbz" | "docx" | "odt" => starts(b"PK\x03\x04"),
        "cbr" => starts(b"Rar!"),
        "cb7" => starts(b"7z\xbc\xaf\x27\x1c"),
        "cbt" => at(257, b"ustar"),
        "mp3" => starts(b"ID3") || (head.len() > 1 && head[0] == 0xFF && head[1] & 0xE0 == 0xE0),
        "ogg" | "opus" => starts(b"OggS"),
        "flac" => starts(b"fLaC"),
        "wav" => starts(b"RIFF") && at(8, b"WAVE"),
        "mp4" | "m4a" | "m4b" => at(4, b"ftyp"),
        "mobi" | "azw" | "azw3" | "prc" => at(60, b"BOOKMOBI") || at(60, b"TEXtREAd"),
        "fb2" => {
            let text = String::from_utf8_lossy(head);
            text.contains("<FictionBook") || text.trim_start().starts_with("<?xml")
        }
        "rtf" => starts(b"{\\rtf"),
        "djvu" | "djv" => starts(b"AT&TFORM"),
        "lit" => starts(b"ITOLITLS"),
        "doc" => starts(b"\xD0\xCF\x11\xE0"),
        "html" => head.contains(&b'<'),
        "txt" => !head.contains(&0),
        _ => false,
    }
}

/// Why `file_handling_on_upload` would refuse this name, or the lower-case extension.
fn check_name(name: &str, allowed: &str, locale: &str) -> Result<String, String> {
    let Some((_, extension)) = name.rsplit_once('.') else {
        return Err(t(
            locale,
            "File to be uploaded must have an extension",
            "File yang diunggah harus memiliki ekstensi",
        )
        .to_owned());
    };
    let extension = extension.to_lowercase();
    let allowed: Vec<&str> = allowed.split(',').collect();
    if !allowed.contains(&extension.as_str()) && !allowed.contains(&"") {
        let message = t(
            locale,
            "File extension '%s' is not allowed to be uploaded to this server",
            "Ekstensi file '%s' tidak diizinkan untuk diunggah ke server ini",
        );
        return Err(message.replace("%s", &extension));
    }
    Ok(extension)
}

struct Outcome {
    name: String,
    result: Result<Value, String>,
}

fn temporary_path(extension: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "pustaka-upload-{}.{}",
        crate::random::hex(8),
        extension
    ))
}

/// Stream one multipart file into `path`; the bytes written.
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

async fn upload(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    mut form: Multipart,
) -> Response {
    let Ok(settings) = state.settings().await else {
        return failure(StatusCode::INTERNAL_SERVER_ERROR, "Settings unavailable");
    };
    let access = match session::identify(&state, &settings, &headers).await {
        Ok(session::Who::User(access)) => access,
        _ => return failure(StatusCode::UNAUTHORIZED, "Authentication required"),
    };
    let locale = access.locale.clone();
    if access.role & ROLE_UPLOAD == 0 {
        return failure(
            StatusCode::FORBIDDEN,
            t(
                &locale,
                "Upload permission required",
                "Izin mengunggah diperlukan",
            ),
        );
    }
    let secret = state.secret(&settings);
    let csrf_failure = || {
        failure(
            StatusCode::BAD_REQUEST,
            t(
                &locale,
                "The CSRF token is missing or invalid.",
                "Token CSRF hilang atau tidak valid.",
            ),
        )
    };
    // The token travels in the `X-CSRFToken` header or in a `csrf_token` field that precedes every file.
    let mut verified = false;
    if let Some(token) = headers.get("x-csrftoken").and_then(|v| v.to_str().ok()) {
        let pair = vec![("csrf_token".to_owned(), token.to_owned())];
        verified = twofa::csrf_ok(&state, &headers, &pair, &secret, twofa::now()).await;
        if !verified {
            return csrf_failure();
        }
    }

    let mut outcomes: Vec<Outcome> = Vec::new();
    loop {
        let mut field = match form.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(error) => {
                return failure(
                    StatusCode::BAD_REQUEST,
                    format!("cannot read the form: {error}"),
                );
            }
        };
        match field.name() {
            Some("csrf_token") => {
                let token = field.text().await.unwrap_or_default();
                let pair = vec![("csrf_token".to_owned(), token)];
                verified = twofa::csrf_ok(&state, &headers, &pair, &secret, twofa::now()).await;
                if !verified {
                    return csrf_failure();
                }
            }
            Some("btn-upload") => {
                if !verified {
                    return csrf_failure();
                }
                let name = field.file_name().unwrap_or("").to_owned();
                let extension = match check_name(&name, &settings.upload_formats, &locale) {
                    Ok(extension) => extension,
                    Err(message) => {
                        // Drain the field so the next one can be read.
                        while let Ok(Some(_)) = field.chunk().await {}
                        outcomes.push(Outcome {
                            name,
                            result: Err(message),
                        });
                        continue;
                    }
                };
                let temporary = temporary_path(&extension);
                let stored = spool(&mut field, &temporary).await;
                let outcome = match stored {
                    Err(error) => {
                        let _ = std::fs::remove_file(&temporary);
                        Err(format!("cannot store the upload: {error}"))
                    }
                    Ok(0) => {
                        let _ = std::fs::remove_file(&temporary);
                        Err(t(&locale, "The file is empty", "File kosong").to_owned())
                    }
                    Ok(_) => {
                        add_book(
                            &state, &settings, &access, &headers, &name, extension, temporary,
                        )
                        .await
                    }
                };
                outcomes.push(Outcome {
                    name,
                    result: outcome,
                });
            }
            _ => {}
        }
    }
    if outcomes.is_empty() {
        return failure(
            StatusCode::BAD_REQUEST,
            t(&locale, "No file provided", "Tidak ada file"),
        );
    }
    let can_edit = access.role & (ROLE_ADMIN | ROLE_EDIT) != 0;
    let location = match outcomes.as_slice() {
        [only] => match &only.result {
            Ok(book) => {
                let id = book["book_id"].as_i64().unwrap_or(0);
                if can_edit {
                    format!("/admin/book/{id}")
                } else {
                    format!("/book/{id}")
                }
            }
            Err(_) => "/".to_owned(),
        },
        _ => "/".to_owned(),
    };
    let results: Vec<Value> = outcomes
        .into_iter()
        .map(|outcome| match outcome.result {
            Ok(mut book) => {
                book["name"] = json!(outcome.name);
                book["ok"] = json!(true);
                book
            }
            Err(error) => json!({ "name": outcome.name, "ok": false, "error": error }),
        })
        .collect();
    json_response(
        StatusCode::OK,
        json!({ "location": location, "results": results }),
    )
}

/// Check the content, create the book and write the audit row.
async fn add_book(
    state: &Arc<AppState>,
    settings: &crate::settings::Settings,
    access: &crate::settings::Access,
    headers: &HeaderMap,
    name: &str,
    extension: String,
    temporary: PathBuf,
) -> Result<Value, String> {
    let stem = name
        .rsplit_once('.')
        .map_or_else(|| name.to_owned(), |(stem, _)| stem.to_owned());
    let (app_db, assets_dir, locale, check) = (
        state.app_db.clone(),
        state.assets_directory.clone(),
        access.locale.clone(),
        settings.check_extensions,
    );
    let settings = settings.clone();
    let user = access.id;
    let warmer = state.clone();
    let ip = twofa::client_ip(headers);
    let task = tokio::task::spawn_blocking(move || {
        let result = (|| {
            if check {
                let mut head = vec![0u8; 4096];
                let read = {
                    use std::io::Read;
                    std::fs::File::open(&temporary)
                        .and_then(|mut file| file.read(&mut head))
                        .map_err(|error| error.to_string())?
                };
                head.truncate(read);
                if !content_matches(&extension, &head) {
                    return Err(t(
                        &locale,
                        "File type isn't allowed to be uploaded to this server",
                        "Jenis file tidak diizinkan untuk diunggah ke server ini",
                    )
                    .to_owned());
                }
            }
            create_book(
                &settings,
                &app_db,
                &locale,
                &temporary,
                &extension,
                &stem,
                &assets_dir,
            )
        })();
        let _ = std::fs::remove_file(&temporary);
        let created = result?;
        if created.has_cover {
            crate::thumbnail_job::enqueue(&warmer, &settings, created.book_id);
        }
        authdb::audit_resource(
            &app_db,
            user,
            "upload",
            "book",
            Some(&created.book_id.to_string()),
            &format!("New book uploaded: {}", created.title),
            &ip,
        );
        Ok::<_, String>(json!({
            "book_id": created.book_id,
            "title": created.title,
            "author": created.author,
            "url": format!("/book/{}", created.book_id),
        }))
    })
    .await;
    match task {
        Ok(result) => result,
        Err(error) => Err(format!("upload task failed: {error}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_follow_the_upload_formats_setting() {
        assert_eq!(check_name("A.PDF", "epub,pdf", "en"), Ok("pdf".to_owned()));
        assert!(check_name("noext", "epub,pdf", "en").is_err());
        assert!(
            check_name("a.exe", "epub,pdf", "en")
                .unwrap_err()
                .contains("'exe'")
        );
        assert_eq!(check_name("a.exe", "epub,", "en"), Ok("exe".to_owned()));
    }

    #[test]
    fn content_is_checked_against_the_named_format() {
        assert!(content_matches("pdf", b"junk\n%PDF-1.7 ..."));
        assert!(!content_matches("pdf", b"PK\x03\x04"));
        assert!(content_matches("epub", b"PK\x03\x04rest"));
        assert!(!content_matches("epub", b"%PDF-1.4"));
        assert!(!content_matches("exe", b"MZ"));
        assert!(!content_matches("txt", b"a\0b"));
    }
}
