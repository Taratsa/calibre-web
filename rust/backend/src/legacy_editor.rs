//! The full book editor: `GET`/`POST /admin/book/<id>`.
//!
//! One form with every metadata field of a book (title, authors, categories, series and index, publication date,
//! publisher, languages, rating, description, identifiers, cover), saved in ONE transaction and ONE folder move
//! (`bookedit::save_full`). A field the form does not carry is left alone, so a partial post never wipes data.
//!
//! The manager at `/admin/books` stays the place for searching and for bulk work; this page is for one book.
//!
//! Not supported, and answered explicitly (never handed to Flask): converting formats (no converter is configured),
//! a cover fetched from a URL (it needs an SSRF-safe fetcher), the metadata search box, custom columns (the manager's
//! 501 guard) and Google Drive libraries.

use crate::books_admin::{Editor, editor, not_found, read, text, visible_book};
use crate::{AppState, auth_page, authdb, authors, bookedit, books_delete, twofa};
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, FromRequest, Multipart, Path, State};
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use rusqlite::{OptionalExtension, params};
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;

const ROLE_UPLOAD: i64 = 1 << 2;
/// The form carries at most a cover image; a book file goes through `POST /upload`.
const MAX_BODY: usize = 20 * 1024 * 1024;
/// A cover larger than this is refused instead of being handed to ImageMagick.
const MAX_COVER: usize = 10 * 1024 * 1024;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/admin/book/convert/{id}", post(convert))
        .route("/admin/book/{id}/delete", post(delete_book))
        .route("/admin/book/{id}/delete/{format}", post(delete_format))
        .route(
            "/admin/book/{id}",
            get(show)
                .post(update)
                .layer(DefaultBodyLimit::max(MAX_BODY)),
        )
}

// --- the form ---------------------------------------------------------------------------------------------------------

/// Everything the page shows, read in one go.
struct BookView {
    title: String,
    authors: String,
    tags: String,
    series: String,
    series_index: String,
    pubdate: String,
    publisher: String,
    languages: String,
    rating: String,
    comments: String,
    identifiers: Vec<(String, String)>,
    formats: Vec<String>,
    has_cover: bool,
}

/// `title, series_index, pubdate, has_cover` of one book.
type BookRow = (String, Option<f64>, Option<String>, Option<i64>);

fn load_view(
    conn: &rusqlite::Connection,
    locale: &str,
    id: i64,
) -> rusqlite::Result<Option<BookView>> {
    use crate::bookedit::Field;
    use crate::books_admin::cell_text;
    let row: Option<BookRow> = conn
        .query_row(
            "SELECT title, series_index, pubdate, has_cover FROM books WHERE id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let Some((title, series_index, pubdate, has_cover)) = row else {
        return Ok(None);
    };
    let one = |sql: &str| -> rusqlite::Result<Option<String>> {
        conn.query_row(sql, [id], |row| row.get(0)).optional()
    };
    let rating = one(
        "SELECT r.rating FROM books_ratings_link l JOIN ratings r ON r.id = l.rating WHERE l.book = ?1",
    );
    // A library without these tables (a fixture) simply shows empty values.
    let rating = rating
        .ok()
        .flatten()
        .and_then(|value| value.parse::<f64>().ok())
        .map(|stored| format!("{}", stored / 2.0))
        .unwrap_or_default();
    // The editor shows the description as plain text: stored Calibre HTML is reduced to its text (`description.rs`).
    let comments = one("SELECT text FROM comments WHERE book = ?1")
        .ok()
        .flatten()
        .map(|stored| crate::description::to_plain(&stored))
        .unwrap_or_default();
    let identifiers = conn
        .prepare("SELECT type, val FROM identifiers WHERE book = ?1 ORDER BY id")
        .and_then(|mut statement| {
            statement
                .query_map([id], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<Vec<(String, String)>>>()
        })
        .unwrap_or_default();
    let formats = conn
        .prepare("SELECT format FROM data WHERE book = ?1 ORDER BY id")?
        .query_map([id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let date = pubdate
        .as_deref()
        .and_then(|stored| stored.get(..10))
        // Calibre's "no date" is 0101-01-01: the date input shows it empty.
        .filter(|day| *day != "0101-01-01")
        .unwrap_or("")
        .to_owned();
    Ok(Some(BookView {
        title,
        authors: cell_text(conn, locale, id, Field::Authors)?,
        tags: cell_text(conn, locale, id, Field::Tags)?,
        series: cell_text(conn, locale, id, Field::Series)?,
        series_index: format!("{:.2}", series_index.unwrap_or(1.0)),
        pubdate: date,
        publisher: cell_text(conn, locale, id, Field::Publishers)?,
        languages: cell_text(conn, locale, id, Field::Languages)?,
        rating,
        comments,
        identifiers,
        formats,
        has_cover: has_cover.unwrap_or(0) != 0,
    }))
}

fn label<'a>(english: bool, en: &'a str, id: &'a str) -> &'a str {
    if english { en } else { id }
}

/// A message above the form: `(is_error, text)`.
type Notice = Option<(bool, String)>;

fn render(
    editor: &Editor,
    headers: &HeaderMap,
    id: i64,
    view: &BookView,
    notice: &Notice,
) -> String {
    use crate::download::escape_html as e;
    let en = editor.locale.starts_with("en");
    let csrf = crate::books_admin::csrf_value(editor, headers);
    let can_upload = editor.access.role & ROLE_UPLOAD != 0 && !editor.settings.use_google_drive;
    let l = |a: &str, b: &str| e(label(en, a, b));

    // `/admin/pdf-audit/book/compress` is admin-only (`require_admin`), so an edit-role account gets no button.
    let pdf_compress = if view
        .formats
        .iter()
        .any(|format| format.eq_ignore_ascii_case("pdf"))
        && editor.access.role & crate::books_admin::ROLE_ADMIN != 0
    {
        format!(
            "<section class=\"plain-section\"><h2>{heading}</h2><p>{hint}</p>\
             <form method=\"post\" action=\"/admin/pdf-audit/book/compress\" \
             onsubmit=\"return confirm('{confirm}')\">\
             <input type=\"hidden\" name=\"csrf_token\" value=\"{csrf}\">\
             <input type=\"hidden\" name=\"book\" value=\"{id}\">\
             <input type=\"hidden\" name=\"replace\" value=\"1\">\
             <p><label><input type=\"checkbox\" name=\"lossy\" value=\"1\"> {lossy}</label></p>\
             <div class=\"plain-actions\"><button type=\"submit\">{button}</button>\
             <a class=\"button\" href=\"/admin/pdf-audit?book={id}\">{audit}</a></div></form></section>\n",
            heading = l("PDF compression", "Kompresi PDF"),
            hint = l(
                "Replacement deletes the original. Compression protects 2500 px on the long edge or the original size if smaller. OCR accuracy is not checked.",
                "Penggantian menghapus berkas asli. Kompresi mempertahankan 2500 piksel pada sisi panjang atau ukuran asli bila lebih kecil. Akurasi OCR tidak diuji."
            ),
            confirm = l(
                "Replace the library PDF with the compressed one? The original is deleted and cannot be recovered from this server.",
                "Ganti PDF di perpustakaan dengan yang terkompresi? Berkas asli dihapus dan tidak dapat dipulihkan dari server ini."
            ),
            lossy = l(
                "Also shrink large page images (long edge 3000 px). Re-encodes pixels: text edges get softer. Use for oversized scans.",
                "Perkecil juga gambar halaman besar (sisi panjang 3000 px). Piksel dikodekan ulang: tepi teks lebih lembut. Untuk pindaian berukuran besar."
            ),
            button = l("Compress and replace PDF", "Kompres dan ganti PDF"),
            audit = l("Compression audit", "Audit kompresi"),
            csrf = e(&csrf),
            id = id,
        )
    } else {
        String::new()
    };
    let banner = notice.as_ref().map_or(String::new(), |(error, message)| {
        format!(
            "<p class=\"plain-notice{}\" role=\"{}\">{}</p>",
            if *error { " plain-error" } else { "" },
            if *error { "alert" } else { "status" },
            e(message)
        )
    });
    let rating_options: String = std::iter::once(String::new())
        .chain((1..=10).map(|half| format!("{}", f64::from(half) / 2.0)))
        .map(|value| {
            let shown = if value.is_empty() {
                label(en, "No rating", "Tanpa nilai").to_owned()
            } else {
                value.clone()
            };
            format!(
                "<option value=\"{v}\"{s}>{t}</option>",
                v = e(&value),
                s = if value == view.rating {
                    " selected"
                } else {
                    ""
                },
                t = e(&shown)
            )
        })
        .collect();
    let identifier_rows: String = view
        .identifiers
        .iter()
        .chain(std::iter::once(&(String::new(), String::new())))
        .enumerate()
        .map(|(index, (kind, value))| {
            format!(
                "<tr><td><input type=\"text\" name=\"identifier-type-{index}\" value=\"{k}\" placeholder=\"{pk}\"></td>\
                 <td><input type=\"text\" name=\"identifier-val-{index}\" value=\"{v}\" placeholder=\"{pv}\"></td></tr>",
                k = e(kind),
                v = e(value),
                pk = l("Identifier type", "Jenis pengenal"),
                pv = l("Identifier value", "Nilai pengenal"),
            )
        })
        .collect();
    let cover = if view.has_cover {
        format!(
            "<img src=\"/cover_thumb/{id}/md\" alt=\"{}\" width=\"195\" height=\"285\" \
             style=\"aspect-ratio:195/285;width:100%;max-width:195px;height:auto\">",
            e(&view.title)
        )
    } else {
        format!(
            "<p class=\"plain-muted\">{}</p>",
            l("This book has no cover.", "Buku ini belum punya sampul.")
        )
    };
    let delete_formats = editor.can_delete() && view.formats.len() > 1;
    let format_rows: String = view
        .formats
        .iter()
        .map(|format| {
            let remove = if delete_formats {
                format!(
                    "<form method=\"post\" action=\"/admin/book/{id}/delete/{f}\" style=\"display:inline\" \
                     onsubmit=\"return confirm('{c}')\"><input type=\"hidden\" name=\"csrf_token\" value=\"{csrf}\">\
                     <button type=\"submit\">{b}</button></form>",
                    f = e(&format.to_lowercase()),
                    csrf = e(&csrf),
                    c = l("Delete this format?", "Hapus format ini?"),
                    b = l("Delete", "Hapus"),
                )
            } else {
                String::new()
            };
            format!(
                "<tr><td>{}</td><td><a href=\"/download/{id}/{lc}\">{}</a> {remove}</td></tr>",
                e(format),
                l("Download", "Unduh"),
                lc = e(&format.to_lowercase()),
            )
        })
        .collect();
    let upload_form = if can_upload {
        format!(
            "<form method=\"post\" action=\"/upload\" enctype=\"multipart/form-data\" class=\"plain-actions\">\
             <input type=\"hidden\" name=\"csrf_token\" value=\"{csrf}\"><input type=\"hidden\" name=\"book_id\" value=\"{id}\">\
             <input type=\"file\" name=\"btn-upload-format\" accept=\".pdf,.epub\" required>\
             <button type=\"submit\">{}</button></form>",
            l("Upload format", "Unggah format"),
            csrf = e(&csrf),
        )
    } else {
        String::new()
    };
    let cover_input = if can_upload {
        format!(
            "<label for=\"btn-upload-cover\">{}</label>\
             <input id=\"btn-upload-cover\" name=\"btn-upload-cover\" type=\"file\" accept=\".jpg,.jpeg,.png,.webp\">",
            l(
                "Replace cover (JPEG, PNG or WebP)",
                "Ganti sampul (JPEG, PNG atau WebP)"
            )
        )
    } else {
        String::new()
    };
    let delete_book = if editor.can_delete() {
        format!(
            "<section class=\"plain-section\"><h2>{h}</h2><form method=\"post\" action=\"/admin/book/{id}/delete\" \
             onsubmit=\"return confirm('{c}')\"><input type=\"hidden\" name=\"csrf_token\" value=\"{csrf}\">\
             <button type=\"submit\">{b}</button></form></section>",
            h = l("Delete book", "Hapus buku"),
            c = l(
                "Delete this book and all of its files? This cannot be undone.",
                "Hapus buku ini beserta semua berkasnya? Tindakan ini tidak dapat dibatalkan."
            ),
            b = l("Delete book and files", "Hapus buku dan berkas"),
            csrf = e(&csrf),
        )
    } else {
        String::new()
    };

    let field = |name: &str, caption: &str, value: &str, extra: &str| {
        format!(
            "<label for=\"{name}\">{caption}</label>\
             <input type=\"text\" id=\"{name}\" name=\"{name}\" value=\"{}\" {extra}>",
            e(value)
        )
    };
    let body = format!(
        "{banner}<p class=\"plain-subtitle\"><a href=\"/book/{id}/\">{view_book}</a> · \
         <a href=\"/admin/books?q={id}\">{manager}</a></p>\n\
         <section class=\"plain-section\">{cover}<h2>{formats}</h2>\
         <table><tbody>{format_rows}</tbody></table>{upload_form}</section>\n\
         <form method=\"post\" action=\"/admin/book/{id}\" enctype=\"multipart/form-data\" class=\"plain-section\" id=\"book_edit_frm\">\
         <input type=\"hidden\" name=\"csrf_token\" value=\"{csrf}\">\
         {title}{authors}{tags}{series}\
         <label for=\"series_index\">{series_index}</label>\
         <input type=\"number\" step=\"0.01\" min=\"0\" id=\"series_index\" name=\"series_index\" value=\"{si}\">\
         <label for=\"pubdate\">{pubdate}</label>\
         <input type=\"date\" id=\"pubdate\" name=\"pubdate\" value=\"{pd}\">\
         {publisher}{languages}\
         <label for=\"rating\">{rating}</label><select id=\"rating\" name=\"rating\">{rating_options}</select>\
         <label for=\"comments\">{comments}</label>\
         <textarea id=\"comments\" name=\"comments\" rows=\"7\">{comment_text}</textarea>\
         <h2>{identifiers}</h2><table><tbody>{identifier_rows}</tbody></table>\
         {cover_input}\
         <p><label class=\"plain-inline\"><input name=\"detail_view\" type=\"checkbox\"> {view_on_save}</label></p>\
         <div class=\"plain-actions\"><button type=\"submit\" id=\"submit\">{save}</button>\
         <a href=\"/book/{id}/\" class=\"button\">{cancel}</a></div></form>\n\
        {delete_book}{pdf_compress}\
         <script src=\"/static/js/edit-suggest.js\" defer></script>\n",
        view_book = l("View book", "Lihat buku"),
        manager = l("Book manager", "Pengelola buku"),
        formats = l("Formats", "Format"),
        title = field("title", &l("Title", "Judul"), &view.title, ""),
        authors = field(
            "authors",
            &l("Author", "Penulis"),
            &view.authors,
            "autocomplete=\"off\""
        ),
        tags = field(
            "tags",
            &l("Categories", "Kategori"),
            &view.tags,
            "autocomplete=\"off\""
        ),
        series = field(
            "series",
            &l("Series", "Seri"),
            &view.series,
            "autocomplete=\"off\""
        ),
        series_index = l("Series index", "Nomor seri"),
        si = e(&view.series_index),
        pubdate = l("Publication date", "Tanggal terbit"),
        pd = e(&view.pubdate),
        publisher = field(
            "publisher",
            &l("Publisher", "Penerbit"),
            &view.publisher,
            "autocomplete=\"off\""
        ),
        languages = field(
            "languages",
            &l("Languages", "Bahasa"),
            &view.languages,
            "autocomplete=\"off\""
        ),
        rating = l("Rating", "Nilai"),
        comments = l("Description", "Deskripsi"),
        comment_text = e(&view.comments),
        identifiers = l("Identifiers", "Pengenal"),
        view_on_save = l("View book on save", "Lihat buku setelah disimpan"),
        save = l("Save", "Simpan"),
        cancel = l("Cancel", "Batal"),
        csrf = e(&csrf),
        pdf_compress = pdf_compress,
    );
    auth_page::layout_htmx(
        &editor.settings.title,
        editor.locale,
        &format!("{} #{id}", l("Edit book", "Sunting buku")),
        &body,
        &editor.name,
        &csrf,
        editor.access.role & crate::books_admin::ROLE_ADMIN != 0,
    )
}

async fn show(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    let editor = match editor(&state, &headers, &format!("/admin/book/{id}")).await {
        Ok(editor) => editor,
        Err(response) => return *response,
    };
    render_page(&state, &editor, &headers, id, None, StatusCode::OK).await
}

async fn render_page(
    state: &Arc<AppState>,
    editor: &Editor,
    headers: &HeaderMap,
    id: i64,
    notice: Notice,
    status: StatusCode,
) -> Response {
    match visible_book(state, editor, id).await {
        Ok(true) => {}
        Ok(false) => return not_found(),
        Err(failure) => return failure.response(),
    }
    let user_locale = editor.user_locale.clone();
    let view = read(state, editor, move |conn, _| {
        load_view(conn, &user_locale, id)
    })
    .await;
    match view {
        Ok(Some(view)) => twofa::page(render(editor, headers, id, &view, &notice), status),
        Ok(None) => not_found(),
        Err(failure) => failure.response(),
    }
}

// --- saving -----------------------------------------------------------------------------------------------------------

#[derive(Default)]
struct Posted {
    fields: Vec<(String, String)>,
    cover: Option<Vec<u8>>,
}

impl Posted {
    fn get(&self, name: &str) -> Option<&str> {
        twofa::field(&self.fields, name)
    }
}

/// Read the multipart form. The cover is kept in memory (it is capped); the CSRF token may come after it.
async fn read_form(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    body: Bytes,
) -> Result<Posted, String> {
    let mut builder = Request::builder().method(Method::POST).uri("/admin/book");
    if let Some(kind) = headers.get(header::CONTENT_TYPE) {
        builder = builder.header(header::CONTENT_TYPE, kind);
    }
    let mut request = builder
        .body(Body::from(body))
        .map_err(|error| error.to_string())?;
    // Keep the route's body limit on the rebuilt request; without it Multipart enforces axum's 2 MiB default.
    DefaultBodyLimit::max(MAX_BODY).apply(&mut request);
    let kind = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let mut posted = Posted::default();
    if kind.starts_with("multipart/form-data") {
        let mut form = Multipart::from_request(request, state)
            .await
            .map_err(|error| error.to_string())?;
        while let Some(mut field) = form.next_field().await.map_err(|e| e.to_string())? {
            let name = field.name().unwrap_or("").to_owned();
            if name == "btn-upload-cover" {
                let mut bytes = Vec::new();
                while let Some(chunk) = field.chunk().await.map_err(|e| e.to_string())? {
                    if bytes.len() + chunk.len() > MAX_COVER {
                        return Err("The cover image is too large".to_owned());
                    }
                    bytes.extend_from_slice(&chunk);
                }
                if !bytes.is_empty() {
                    posted.cover = Some(bytes);
                }
            } else {
                let value = field.text().await.map_err(|e| e.to_string())?;
                posted.fields.push((name, value));
            }
        }
    } else {
        let bytes = axum::body::to_bytes(request.into_body(), MAX_BODY)
            .await
            .map_err(|error| error.to_string())?;
        posted.fields = twofa::parse_form(&String::from_utf8_lossy(&bytes));
    }
    Ok(posted)
}

fn full_edit(posted: &Posted) -> bookedit::FullEdit {
    let text = |name: &str| posted.get(name).map(str::to_owned);
    // `identifier-type-<k>` pairs with `identifier-val-<k>` by the suffix, not by position.
    let mut identifiers: Vec<(String, String)> = Vec::new();
    let mut any = false;
    for (name, kind) in &posted.fields {
        if let Some(suffix) = name.strip_prefix("identifier-type-") {
            any = true;
            let value = posted
                .get(&format!("identifier-val-{suffix}"))
                .unwrap_or("");
            identifiers.push((kind.clone(), value.to_owned()));
        }
    }
    bookedit::FullEdit {
        title: text("title"),
        authors: text("authors"),
        tags: text("tags"),
        series: text("series"),
        series_index: text("series_index"),
        pubdate: text("pubdate"),
        publisher: text("publisher"),
        languages: text("languages"),
        rating: text("rating"),
        comments: text("comments"),
        identifiers: any.then_some(identifiers),
    }
}

async fn update(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    body: Bytes,
) -> Response {
    let editor = match editor(&state, &headers, &format!("/admin/book/{id}")).await {
        Ok(editor) => editor,
        Err(response) => return *response,
    };
    let posted = match read_form(&state, &headers, body).await {
        Ok(posted) => posted,
        Err(message) => {
            return render_page(
                &state,
                &editor,
                &headers,
                id,
                Some((true, message)),
                StatusCode::BAD_REQUEST,
            )
            .await;
        }
    };
    let mut form = posted.fields.clone();
    if let Some(token) = headers.get("x-csrftoken").and_then(|v| v.to_str().ok()) {
        form.push(("csrf_token".to_owned(), token.to_owned()));
    }
    if !twofa::csrf_ok(&state, &headers, &form, &editor.secret, twofa::now()).await {
        return (StatusCode::BAD_REQUEST, text(editor.locale, "csrf")).into_response();
    }
    match visible_book(&state, &editor, id).await {
        Ok(true) => {}
        Ok(false) => return not_found(),
        Err(failure) => return failure.response(),
    }
    // A cover needs the upload role, like the format upload does.
    if posted.cover.is_some() && editor.access.role & ROLE_UPLOAD == 0 {
        return render_page(
            &state,
            &editor,
            &headers,
            id,
            Some((true, "User has no rights to upload a cover".to_owned())),
            StatusCode::FORBIDDEN,
        )
        .await;
    }
    if posted
        .get("cover_url")
        .is_some_and(|url| !url.trim().is_empty())
    {
        return render_page(
            &state,
            &editor,
            &headers,
            id,
            Some((
                true,
                "Fetching a cover from a URL is not supported; upload the image instead".to_owned(),
            )),
            StatusCode::NOT_IMPLEMENTED,
        )
        .await;
    }

    let edit = full_edit(&posted);
    let cover = posted.cover.clone();
    let (settings, app_db, user_locale) = (
        editor.settings.clone(),
        state.app_db.clone(),
        editor.user_locale.clone(),
    );
    let metadata_db = settings.metadata_db();
    let cache = state.cache_directory.clone();
    let saved = tokio::task::spawn_blocking(move || -> Result<(), bookedit::SaveError> {
        let mut conn = authors::open_library(
            &settings.metadata_db(),
            Some(bookedit::title_regex(&app_db)),
        )?;
        let env = bookedit::Env {
            library: settings.book_path(),
            unicode: settings.unicode_filename,
            locale: &user_locale,
        };
        bookedit::save_full(&mut conn, &env, id, &edit)?;
        if let Some(bytes) = cover {
            replace_cover(&conn, settings.book_path(), &app_db, &cache, id, &bytes)
                .map_err(bookedit::SaveError::Files)?;
        }
        mark_duplicates_pending(&app_db);
        Ok(())
    })
    .await;
    match saved {
        Ok(Ok(())) => {
            crate::fulltext_index::description_changed(&metadata_db, id);
            let (app_db, user, ip) = (
                state.app_db.clone(),
                editor.access.id,
                twofa::client_ip(&headers),
            );
            let _ = tokio::task::spawn_blocking(move || {
                authdb::audit_resource(
                    &app_db,
                    user,
                    "edit",
                    "book",
                    Some(&id.to_string()),
                    "Edited book",
                    &ip,
                );
            })
            .await;
            if posted.get("detail_view").is_some() {
                return twofa::redirect(&format!("/book/{id}/"), None);
            }
            let done = label(
                editor.locale.starts_with("en"),
                "Metadata successfully updated",
                "Metadata berhasil diperbarui",
            );
            render_page(
                &state,
                &editor,
                &headers,
                id,
                Some((false, done.to_owned())),
                StatusCode::OK,
            )
            .await
        }
        Ok(Err(bookedit::SaveError::NotFound)) => not_found(),
        Ok(Err(error)) => {
            tracing::warn!("full editor: book {id} not saved: {}", error.message());
            render_page(
                &state,
                &editor,
                &headers,
                id,
                Some((true, error.message())),
                StatusCode::BAD_REQUEST,
            )
            .await
        }
        Err(error) => {
            tracing::error!("full editor task failed: {error}");
            render_page(
                &state,
                &editor,
                &headers,
                id,
                Some((true, "Error".to_owned())),
                StatusCode::INTERNAL_SERVER_ERROR,
            )
            .await
        }
    }
}

fn mark_duplicates_pending(app_db: &FsPath) {
    if let Ok(conn) = authdb::open(app_db) {
        let _ = conn.execute(
            "INSERT INTO duplicate_index_cache (id, scan_pending) VALUES (1, 1)
             ON CONFLICT(id) DO UPDATE SET scan_pending = 1",
            [],
        );
    }
}

/// Replace `<book folder>/cover.jpg` (and `cover.webp`) with the uploaded image, set `has_cover`, and drop the
/// thumbnails made from the old cover. ImageMagick decides the format from the bytes, not from the file name.
fn replace_cover(
    conn: &rusqlite::Connection,
    library: &FsPath,
    app_db: &FsPath,
    cache: &FsPath,
    id: i64,
    bytes: &[u8],
) -> Result<(), String> {
    let path: String = conn
        .query_row("SELECT path FROM books WHERE id = ?1", [id], |row| {
            row.get(0)
        })
        .map_err(|error| error.to_string())?;
    let folder = library.join(&path);
    if !folder.is_dir() {
        return Err("The book folder is missing, so the cover cannot be stored".to_owned());
    }
    let staged = folder.join(format!(".cover-upload-{}", crate::random::hex(6)));
    std::fs::write(&staged, bytes).map_err(|error| error.to_string())?;
    let target = folder.join("cover.jpg");
    let converted = folder.join(format!(".cover-new-{}.jpg", crate::random::hex(6)));
    let status = std::process::Command::new("convert")
        .arg(format!("{}[0]", staged.display()))
        .args([
            "-colorspace",
            "sRGB",
            "-background",
            "white",
            "-alpha",
            "remove",
            "-alpha",
            "off",
            "-quality",
            "92",
        ])
        .arg(&converted)
        .status();
    let _ = std::fs::remove_file(&staged);
    if !status.is_ok_and(|status| status.success()) || !converted.is_file() {
        let _ = std::fs::remove_file(&converted);
        return Err("The file is not a usable image (JPEG, PNG or WebP expected)".to_owned());
    }
    std::fs::rename(&converted, &target).map_err(|error| error.to_string())?;
    let _ = std::fs::remove_file(folder.join("cover.webp"));
    // A replaced cover is a modified book: stamping last_modified changes the catalog's `?v=<last_modified>` cover URL
    // (and the OG cache key), so the CDN and browsers fetch the new image instead of the old one.
    conn.execute(
        "UPDATE books SET has_cover = 1, last_modified = ?2 WHERE id = ?1",
        rusqlite::params![id, crate::authors::now_stamp()],
    )
    .map_err(|error| error.to_string())?;
    forget_thumbnails(app_db, cache, id);
    Ok(())
}

/// The thumbnail rows of a book's cover and the files they name, plus the public `cover_<id>_r*` copies.
fn forget_thumbnails(app_db: &FsPath, cache: &FsPath, id: i64) {
    if let Ok(conn) = authdb::open(app_db) {
        let files: Vec<String> = conn
            .prepare("SELECT filename FROM thumbnail WHERE entity_id = ?1 AND type = 1")
            .and_then(|mut statement| {
                statement
                    .query_map([id], |row| row.get::<_, Option<String>>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .unwrap_or_default()
            .into_iter()
            .flatten()
            .collect();
        for file in files {
            let _ = std::fs::remove_file(crate::thumbnail_job::thumbnail_path(cache, &file));
        }
        let _ = conn.execute(
            "DELETE FROM thumbnail WHERE entity_id = ?1 AND type = 1",
            [id],
        );
    }
    for resolution in [1, 2, 4] {
        for extension in ["jpg", "webp"] {
            let _ = std::fs::remove_file(
                cache
                    .join("thumbnails")
                    .join(format!("cover_{id}_r{resolution}.{extension}")),
            );
        }
    }
}

// --- delete -----------------------------------------------------------------------------------------------------------

async fn delete_gate(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    id: i64,
    body: &Bytes,
) -> Result<Editor, Box<Response>> {
    let editor = editor(state, headers, &format!("/admin/book/{id}")).await?;
    let form = twofa::parse_form(&String::from_utf8_lossy(body));
    if !twofa::csrf_ok(state, headers, &form, &editor.secret, twofa::now()).await {
        return Err(Box::new(
            (StatusCode::BAD_REQUEST, text(editor.locale, "csrf")).into_response(),
        ));
    }
    if !editor.can_delete() {
        return Err(Box::new(
            (
                StatusCode::FORBIDDEN,
                "You are missing permissions to delete books",
            )
                .into_response(),
        ));
    }
    match visible_book(state, &editor, id).await {
        Ok(true) => Ok(editor),
        Ok(false) => Err(Box::new(not_found())),
        Err(failure) => Err(Box::new(failure.response())),
    }
}

async fn delete_book(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    body: Bytes,
) -> Response {
    let editor = match delete_gate(&state, &headers, id, &body).await {
        Ok(editor) => editor,
        Err(response) => return *response,
    };
    let (settings, app_db) = (editor.settings.clone(), state.app_db.clone());
    let luxir = std::env::var("LUXIR_URL")
        .ok()
        .filter(|url| !url.is_empty());
    let user = editor.access.id;
    let ip = twofa::client_ip(&headers);
    let outcome = tokio::task::spawn_blocking(move || {
        let result = books_delete::delete_books(
            settings.book_path(),
            &settings.metadata_db(),
            &app_db,
            luxir.as_deref(),
            &[id],
        );
        if let Ok(done) = &result {
            books_delete::audit(&app_db, user, &ip, &done.deleted);
        }
        result
    })
    .await;
    match outcome {
        Ok(Ok(done)) if done.deleted.contains(&id) => twofa::redirect("/admin/books", None),
        Ok(Ok(done)) => {
            let message = done
                .lines
                .iter()
                .map(|(_, text)| text.clone())
                .collect::<Vec<_>>()
                .join("; ");
            render_page(
                &state,
                &editor,
                &headers,
                id,
                Some((true, message)),
                StatusCode::CONFLICT,
            )
            .await
        }
        Ok(Err(message)) => {
            render_page(
                &state,
                &editor,
                &headers,
                id,
                Some((true, message)),
                StatusCode::INTERNAL_SERVER_ERROR,
            )
            .await
        }
        Err(error) => {
            tracing::error!("book delete task failed: {error}");
            render_page(
                &state,
                &editor,
                &headers,
                id,
                Some((true, "Error".to_owned())),
                StatusCode::INTERNAL_SERVER_ERROR,
            )
            .await
        }
    }
}

/// Remove one format: its file and `data` row. The last format of a book is never removed here (delete the book).
async fn delete_format(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((id, format)): Path<(i64, String)>,
    body: Bytes,
) -> Response {
    let editor = match delete_gate(&state, &headers, id, &body).await {
        Ok(editor) => editor,
        Err(response) => return *response,
    };
    let (settings, app_db) = (editor.settings.clone(), state.app_db.clone());
    let wanted = format.to_uppercase();
    let (user, ip) = (editor.access.id, twofa::client_ip(&headers));
    let luxir = crate::luxir::Luxir::from_env();
    let outcome = tokio::task::spawn_blocking(move || -> Result<(), String> {
        let mut conn =
            authors::open_library(&settings.metadata_db(), None).map_err(|e| e.to_string())?;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let rows: Vec<(String, String)> = tx
            .prepare("SELECT format, name FROM data WHERE book = ?1")
            .and_then(|mut s| {
                s.query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<rusqlite::Result<_>>()
            })
            .map_err(|e| e.to_string())?;
        if rows.len() < 2 {
            return Err("A book keeps at least one format; delete the book instead".to_owned());
        }
        let Some((stored, name)) = rows
            .iter()
            .find(|(f, _)| f.eq_ignore_ascii_case(&wanted))
            .cloned()
        else {
            return Err("This book has no such format".to_owned());
        };
        let path: String = tx
            .query_row("SELECT path FROM books WHERE id = ?1", [id], |r| r.get(0))
            .map_err(|e| e.to_string())?;
        let file: PathBuf = settings
            .book_path()
            .join(&path)
            .join(format!("{name}.{}", stored.to_lowercase()));
        tx.execute(
            "DELETE FROM data WHERE book = ?1 AND format = ?2",
            params![id, stored],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "UPDATE books SET last_modified = ?2 WHERE id = ?1",
            params![id, authors::now_stamp()],
        )
        .map_err(|e| e.to_string())?;
        let _ = tx.execute(
            "INSERT OR IGNORE INTO metadata_dirtied (book) VALUES (?1)",
            [id],
        );
        if file.is_file() {
            std::fs::remove_file(&file).map_err(|e| format!("Deleting the file failed: {e}"))?;
        }
        tx.commit().map_err(|e| e.to_string())?;
        crate::fixity::forget(&app_db, id, Some(&stored));
        crate::gallery::forget(&app_db, id, Some(&stored));
        mark_duplicates_pending(&app_db);
        authdb::audit_resource(
            &app_db,
            user,
            "delete",
            "book_format",
            Some(&id.to_string()),
            &format!("Deleted format {stored}"),
            &ip,
        );
        if let Some(luxir) = luxir
            && let Ok(handle) = tokio::runtime::Handle::try_current()
            && let Err(error) = handle.block_on(luxir.delete_format(id, &stored))
        {
            tracing::warn!("[fulltext] could not remove {stored} of book {id}: {error:?}");
        }
        Ok(())
    })
    .await;
    match outcome {
        Ok(Ok(())) => twofa::redirect(&format!("/admin/book/{id}"), None),
        Ok(Err(message)) => {
            render_page(
                &state,
                &editor,
                &headers,
                id,
                Some((true, message)),
                StatusCode::CONFLICT,
            )
            .await
        }
        Err(error) => {
            tracing::error!("format delete task failed: {error}");
            render_page(
                &state,
                &editor,
                &headers,
                id,
                Some((true, "Error".to_owned())),
                StatusCode::INTERNAL_SERVER_ERROR,
            )
            .await
        }
    }
}

// --- conversion -------------------------------------------------------------------------------------------------------

async fn convert(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    let editor = match editor(&state, &headers, &format!("/admin/book/convert/{id}")).await {
        Ok(editor) => editor,
        Err(response) => return *response,
    };
    let en = editor.locale.starts_with("en");
    let body = auth_page::notice_page(
        &editor.settings.title,
        editor.locale,
        label(en, "Conversion unavailable", "Konversi tidak tersedia"),
        label(
            en,
            "Format conversion is not available on this server. Nothing was changed; upload the format you need instead.",
            "Konversi format tidak tersedia di server ini. Tidak ada yang diubah; unggah format yang Anda perlukan.",
        ),
        Some((
            &format!("/admin/book/{id}"),
            label(en, "Back to the editor", "Kembali ke editor"),
        )),
    );
    twofa::page(body, StatusCode::NOT_IMPLEMENTED)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn editor(role: i64) -> Editor {
        Editor {
            settings: crate::settings::Settings::default(),
            access: crate::settings::Access {
                id: 1,
                language: "eng".to_owned(),
                role,
                denied: String::new(),
                allowed: String::new(),
                sidebar_view: 0,
                locale: "en".to_owned(),
                has_archived: false,
            },
            name: "adminzxc".to_owned(),
            secret: b"0123456789abcdef0123456789abcdef".to_vec(),
            locale: "en",
            user_locale: "en".to_owned(),
        }
    }

    fn view(formats: &[&str]) -> BookView {
        BookView {
            title: "T".to_owned(),
            authors: String::new(),
            tags: String::new(),
            series: String::new(),
            series_index: "1.00".to_owned(),
            pubdate: String::new(),
            publisher: String::new(),
            languages: String::new(),
            rating: String::new(),
            comments: String::new(),
            identifiers: Vec::new(),
            formats: formats.iter().map(|format| (*format).to_owned()).collect(),
            has_cover: false,
        }
    }

    // The compress route is admin-only; the editor is also served to the edit role.
    #[test]
    fn an_admin_sees_the_compress_button_for_a_pdf() {
        let page = render(
            &editor(crate::books_admin::ROLE_ADMIN),
            &HeaderMap::new(),
            28274,
            &view(&["PDF"]),
            &None,
        );
        assert!(
            page.contains("action=\"/admin/pdf-audit/book/compress\""),
            "{page}"
        );
        assert!(page.contains("name=\"book\" value=\"28274\""));
        assert!(page.contains("name=\"replace\" value=\"1\""));
        assert!(page.contains(">Compress and replace PDF<"));
    }

    #[test]
    fn no_compress_button_without_admin_or_without_a_pdf() {
        let edit_role = render(
            &editor(1 << 2),
            &HeaderMap::new(),
            1,
            &view(&["PDF"]),
            &None,
        );
        assert!(!edit_role.contains("/admin/pdf-audit/book/compress"));
        let epub = render(
            &editor(crate::books_admin::ROLE_ADMIN),
            &HeaderMap::new(),
            1,
            &view(&["EPUB"]),
            &None,
        );
        assert!(!epub.contains("/admin/pdf-audit/book/compress"));
    }
}
