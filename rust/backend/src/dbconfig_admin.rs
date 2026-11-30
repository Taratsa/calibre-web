//! `/admin/dbconfig`: where the Calibre library lives. Port of `db_configuration` and `_db_configuration_update_helper`
//! in `cps/admin.py`, with `CalibreDB.check_valid_db`.
//!
//! The one destructive action in this admin: pointing the site at a DIFFERENT library (its `library_id` uuid differs
//! from the stored one) deletes the app.db state that belongs to the old catalogue — downloads, shelves' contents,
//! read marks, bookmarks, Kobo state, thumbnail rows and the thumbnail cache — and clears the tag/column restrictions,
//! exactly as Flask does. Because Rust does not write Flask's session, the page does not flash a result but asks first:
//! the first POST renders a confirmation page, and only `confirm=yes` writes. The library is never touched.
//!
//! What changed on purpose: the thumbnail cache is cleared inline (Flask queues `TaskClearCoverThumbnailCache` on the
//! worker); the Google Drive branch is not offered (`use_google_drive` libraries stay on Flask), because downloading
//! `metadata.db` from Drive is `gdriveutils`' job.

use crate::admin::{Admin, csrf_value, require_admin};
use crate::download::escape_html as e;
use crate::twofa::{client_ip, csrf_ok, now, parse_form, redirect};
use crate::{AppState, auth_page, authdb};
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use rusqlite::OptionalExtension;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const FORBIDDEN: (&str, &str) = (
    "Only administrators can change the library location.",
    "Hanya administrator yang dapat mengubah lokasi perpustakaan.",
);

pub fn routes() -> Router<Arc<AppState>> {
    Router::new().route("/admin/dbconfig", get(show).post(save))
}

fn t(locale: &str, en: &'static str, id: &'static str) -> &'static str {
    if locale.starts_with("en") { en } else { id }
}

async fn blocking<T: Send + 'static>(job: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(job).await.expect("db task")
}

fn redirect_303(location: &str) -> Response {
    let mut response = redirect(location, None);
    *response.status_mut() = StatusCode::SEE_OTHER;
    response
}

fn html(body: String, status: StatusCode) -> Response {
    let mut response = (status, body).into_response();
    response.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("text/html; charset=utf-8"),
    );
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("private, no-store"),
    );
    response
}

#[derive(Debug, Clone)]
struct Stored {
    dir: String,
    split: bool,
    split_dir: String,
    uuid: String,
    use_google_drive: bool,
}

fn load(app_db: &Path) -> rusqlite::Result<Option<Stored>> {
    let conn = crate::settings::open_read_only(app_db)?;
    conn.query_row(
        "SELECT config_calibre_dir, config_calibre_split, config_calibre_split_dir, config_calibre_uuid,
                config_use_google_drive
         FROM settings LIMIT 1",
        [],
        |row| {
            Ok(Stored {
                dir: row.get::<_, Option<String>>(0)?.unwrap_or_default(),
                split: row.get::<_, Option<i64>>(1)?.unwrap_or(0) != 0,
                split_dir: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                uuid: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                use_google_drive: row.get::<_, Option<i64>>(4)?.unwrap_or(0) != 0,
            })
        },
    )
    .optional()
}

/// `re.sub(r"[\\/]metadata\.db$", "", path, flags=IGNORECASE)` then `strip_whitespaces`.
fn normalize(path: &str) -> String {
    let mut path = path.trim();
    for suffix in [
        "/metadata.db",
        "\\metadata.db",
        "/METADATA.DB",
        "\\METADATA.DB",
    ] {
        if path.len() >= suffix.len()
            && path[path.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
        {
            path = &path[..path.len() - suffix.len()];
            break;
        }
    }
    crate::filename::strip_whitespaces(path).to_owned()
}

struct Library {
    uuid: String,
    writeable: bool,
}

/// `CalibreDB.check_valid_db`: the directory holds a readable `metadata.db` with a `library_id` row.
fn inspect(dir: &str) -> Result<Library, String> {
    if dir.is_empty() {
        return Err("empty".to_owned());
    }
    let metadata = Path::new(dir).join("metadata.db");
    if !metadata.is_file() {
        return Err("no metadata.db".to_owned());
    }
    let conn = rusqlite::Connection::open_with_flags(
        &metadata,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .map_err(|error| error.to_string())?;
    let uuid: String = conn
        .query_row("SELECT uuid FROM library_id LIMIT 1", [], |row| row.get(0))
        .map_err(|error| error.to_string())?;
    let writeable = std::fs::OpenOptions::new()
        .write(true)
        .open(&metadata)
        .is_ok();
    Ok(Library { uuid, writeable })
}

fn field(label: &str, name: &str, value: &str, kind: &str, extra: &str) -> String {
    format!(
        "<label for=\"{name}\">{label}<input id=\"{name}\" name=\"{name}\" type=\"{kind}\" value=\"{value}\"{extra}></label>\n",
        name = e(name),
        label = e(label),
        kind = kind,
        value = e(value),
        extra = extra,
    )
}

/// The rows a library switch throws away, with the table each one lives in, for the confirmation text.
const CLEARED: [(&str, &str); 8] = [
    ("downloads", "download counts"),
    ("archived_book", "archived books"),
    ("book_read_link", "read marks"),
    ("book_shelf_link", "shelf contents"),
    ("bookmark", "bookmarks"),
    ("kobo_reading_state", "Kobo reading state"),
    ("kobo_statistics", "Kobo statistics"),
    ("kobo_synced_books", "Kobo sync list"),
];

fn form_page(admin: &Admin, csrf: &str, stored: &Stored, notice: Option<(&str, bool)>) -> String {
    let locale = admin.locale;
    let mut body = format!(
        "<h1 class=\"plain-title\">{}</h1>\n",
        e(t(
            locale,
            "Database Configuration",
            "Konfigurasi Basis Data"
        ))
    );
    if let Some((message, is_error)) = notice {
        body.push_str(&format!(
            "<p class=\"flash flash-{}\" role=\"{}\" id=\"dbconfig-result\">{}</p>\n",
            if is_error { "error" } else { "success" },
            if is_error { "alert" } else { "status" },
            e(message)
        ));
    }
    if stored.use_google_drive {
        body.push_str(&format!(
            "<p class=\"flash flash-error\" role=\"alert\">{}</p>\n",
            e(t(
                locale,
                "This library is on Google Drive; its location stays on the Flask page.",
                "Perpustakaan ini ada di Google Drive; lokasinya tetap di halaman Flask."
            ))
        ));
        return body;
    }
    body.push_str(&format!(
        "<form method=\"post\" action=\"/admin/dbconfig\" class=\"plain-section\" autocomplete=\"off\">\
         <input type=\"hidden\" name=\"csrf_token\" value=\"{csrf}\">\n",
        csrf = e(csrf)
    ));
    body.push_str(&field(
        t(
            locale,
            "Location of Calibre Database",
            "Lokasi Basis Data Calibre",
        ),
        "config_calibre_dir",
        &stored.dir,
        "text",
        " required",
    ));
    body.push_str(&format!(
        "<p><label class=\"plain-inline\"><input type=\"checkbox\" id=\"config_calibre_split\" \
         name=\"config_calibre_split\"{}> {}</label></p>\n",
        if stored.split { " checked" } else { "" },
        e(t(
            locale,
            "Separate Book Files from Library",
            "Pisahkan Berkas Buku dari Perpustakaan"
        )),
    ));
    body.push_str(&field(
        t(locale, "Books Path", "Lokasi Berkas Buku"),
        "config_calibre_split_dir",
        &stored.split_dir,
        "text",
        "",
    ));
    body.push_str(&format!(
        "<div class=\"plain-actions\"><button type=\"submit\">{save}</button>\
         <a class=\"button\" href=\"/admin/view\">{cancel}</a></div>\n</form>\n",
        save = e(t(locale, "Save", "Simpan")),
        cancel = e(t(locale, "Cancel", "Batal")),
    ));
    body
}

fn confirm_page(
    admin: &Admin,
    csrf: &str,
    stored: &Stored,
    new_dir: &str,
    split: bool,
    split_dir: &str,
) -> String {
    let locale = admin.locale;
    let mut cleared = String::new();
    for (_, label) in CLEARED {
        cleared.push_str(&format!("<li>{}</li>", e(t(locale, label, label))));
    }
    let body = format!(
        "<h1 class=\"plain-title\">{title}</h1>\n\
         <p class=\"flash flash-error\" role=\"alert\">{ask}</p>\n\
         <p>{from} <code>{old}</code> {to} <code>{new}</code>.</p>\n\
         <p>{what}</p><ul>{cleared}<li>{thumbs}</li><li>{restrictions}</li></ul>\n\
         <form method=\"post\" action=\"/admin/dbconfig\" class=\"plain-section\">\
         <input type=\"hidden\" name=\"csrf_token\" value=\"{csrf}\">\
         <input type=\"hidden\" name=\"config_calibre_dir\" value=\"{new}\">\
         <input type=\"hidden\" name=\"config_calibre_split\" value=\"{split}\">\
         <input type=\"hidden\" name=\"config_calibre_split_dir\" value=\"{split_dir}\">\
         <input type=\"hidden\" name=\"confirm\" value=\"yes\">\
         <div class=\"plain-actions\"><button type=\"submit\">{confirm}</button>\
         <a class=\"button\" href=\"/admin/dbconfig\">{cancel}</a></div></form>\n",
        title = e(t(
            locale,
            "Change the Calibre library?",
            "Ubah perpustakaan Calibre?"
        )),
        ask = e(t(
            locale,
            "This points the site at a different library and throws away the state below.",
            "Ini mengarahkan situs ke perpustakaan lain dan menghapus data di bawah."
        )),
        from = e(t(locale, "From", "Dari")),
        to = e(t(locale, "to", "ke")),
        old = e(&stored.dir),
        new = e(new_dir),
        what = e(t(locale, "Will be deleted:", "Akan dihapus:")),
        cleared = cleared,
        thumbs = e(t(
            locale,
            "the cover thumbnail cache",
            "cache thumbnail sampul"
        )),
        restrictions = e(t(
            locale,
            "and the tag/column restrictions of the site",
            "dan batasan tag/kolom situs"
        )),
        csrf = e(csrf),
        split = if split { "on" } else { "" },
        split_dir = e(split_dir),
        confirm = e(t(locale, "Change the library", "Ganti perpustakaan")),
        cancel = e(t(locale, "Cancel", "Batal")),
    );
    auth_page::layout(
        &admin.settings.title,
        admin.locale,
        t(
            locale,
            "Change the Calibre library?",
            "Ubah perpustakaan Calibre?",
        ),
        &body,
        None,
        Some(&admin.name),
    )
}

async fn show(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let admin = match require_admin(&state, &headers, "/admin/dbconfig", FORBIDDEN).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let app_db = state.app_db.clone();
    let stored = blocking(move || load(&app_db)).await;
    let Ok(Some(stored)) = stored else {
        return html(
            auth_page::notice_page(
                &admin.settings.title,
                admin.locale,
                t(
                    admin.locale,
                    "Cannot read the settings",
                    "Tidak dapat membaca pengaturan",
                ),
                "the settings row is missing or unreadable",
                Some(("/admin/view", t(admin.locale, "Admin", "Admin"))),
            ),
            StatusCode::INTERNAL_SERVER_ERROR,
        );
    };
    let csrf = csrf_value(&admin, &headers);
    let body = form_page(&admin, &csrf, &stored, None);
    let page = auth_page::layout(
        &admin.settings.title,
        admin.locale,
        t(
            admin.locale,
            "Database Configuration",
            "Konfigurasi Basis Data",
        ),
        &body,
        None,
        Some(&admin.name),
    );
    html(page, StatusCode::OK)
}

fn string(form: &[(String, String)], name: &str) -> Option<String> {
    form.iter()
        .rev()
        .find(|(key, _)| key == name)
        .map(|(_, value)| crate::filename::strip_whitespaces(value).to_owned())
}

/// The rows a library switch clears, in one transaction.
fn clear_state(tx: &rusqlite::Transaction) -> rusqlite::Result<()> {
    for (table, _) in CLEARED {
        tx.execute(&format!("DELETE FROM {table}"), [])?;
    }
    tx.execute("DELETE FROM thumbnail WHERE type = 1", [])?;
    Ok(())
}

async fn save(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    let admin = match require_admin(&state, &headers, "/admin/dbconfig", FORBIDDEN).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let form = parse_form(&String::from_utf8_lossy(&body));
    let secret = state.secret(&admin.settings);
    if !csrf_ok(&state, &headers, &form, &secret, now()).await {
        return redirect_303("/admin/dbconfig?error=csrf");
    }
    let locale = admin.locale;
    let fail = |message: String| {
        let encoded: String = form_urlencoded::byte_serialize(message.as_bytes()).collect();
        redirect_303(&format!("/admin/dbconfig?error={encoded}"))
    };
    let Some(dir) = string(&form, "config_calibre_dir").map(|value| normalize(&value)) else {
        return fail(
            t(
                locale,
                "DB Location is not Valid, Please Enter Correct Path",
                "Lokasi basis data tidak valid, masukkan lokasi yang benar",
            )
            .to_owned(),
        );
    };
    let split = form
        .iter()
        .any(|(key, value)| key == "config_calibre_split" && (value == "on" || value == "1"));
    let split_dir = string(&form, "config_calibre_split_dir").unwrap_or_default();
    let library = match inspect(&dir) {
        Ok(library) => library,
        Err(_) => {
            return fail(
                t(
                    locale,
                    "DB Location is not Valid, Please Enter Correct Path",
                    "Lokasi basis data tidak valid, masukkan lokasi yang benar",
                )
                .to_owned(),
            );
        }
    };
    if split && !Path::new(&split_dir).is_dir() {
        return fail(
            t(
                locale,
                "Books path not valid",
                "Lokasi berkas buku tidak valid",
            )
            .to_owned(),
        );
    }
    let app_db = state.app_db.clone();
    let stored = match blocking(move || load(&app_db)).await {
        Ok(Some(stored)) => stored,
        _ => return fail("Cannot read the settings".to_owned()),
    };
    if stored.use_google_drive {
        return fail(
            t(
                locale,
                "This library is on Google Drive; it is changed on the Flask page",
                "Perpustakaan ini ada di Google Drive; ubah di halaman Flask",
            )
            .to_owned(),
        );
    }
    let change = !stored.uuid.is_empty() && stored.uuid != library.uuid;
    let confirmed = form
        .iter()
        .any(|(key, value)| key == "confirm" && value == "yes");
    if change && !confirmed {
        let csrf = csrf_value(&admin, &headers);
        return html(
            confirm_page(&admin, &csrf, &stored, &dir, split, &split_dir),
            StatusCode::OK,
        );
    }
    let (app_db, user, ip) = (state.app_db.clone(), admin.id, client_ip(&headers));
    let new_uuid = library.uuid.clone();
    let writeable = library.writeable;
    let outcome = blocking(move || {
        let mut conn = authdb::open(&app_db).map_err(|error| error.to_string())?;
        let tx = conn.transaction().map_err(|error| error.to_string())?;
        if change {
            clear_state(&tx).map_err(|error| error.to_string())?;
            tx.execute(
                "UPDATE settings SET config_restricted_column = 0, config_denied_tags = '', config_allowed_tags = '',
                        config_columns_to_ignore = '', config_denied_column_value = '',
                        config_allowed_column_value = '', config_read_column = 0
                 WHERE id = (SELECT id FROM settings LIMIT 1)",
                [],
            )
            .map_err(|error| error.to_string())?;
        }
        tx.execute(
            "UPDATE settings SET config_calibre_dir = ?1, config_calibre_split = ?2,
                    config_calibre_split_dir = ?3, config_calibre_uuid = ?4
             WHERE id = (SELECT id FROM settings LIMIT 1)",
            rusqlite::params![dir, i64::from(split), split_dir, new_uuid],
        )
        .map_err(|error| error.to_string())?;
        authdb::touch_external(&tx).map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())?;
        if change {
            // `TaskClearCoverThumbnailCache(-1)`: the cache directory goes, the next request recreates it.
            let cache = app_db
                .parent()
                .map_or_else(|| PathBuf::from("cache"), |parent| parent.to_path_buf())
                .join("cache/thumbnails");
            if let Err(error) = std::fs::remove_dir_all(&cache) {
                tracing::warn!("cannot clear {}: {error}", cache.display());
            }
        }
        authdb::audit_resource(
            &app_db,
            user,
            "edit",
            "config",
            Some("database"),
            if change {
                "Calibre library changed"
            } else {
                "Calibre library settings updated"
            },
            &ip,
        );
        Ok::<_, String>(())
    })
    .await;
    match outcome {
        Ok(()) => redirect_303(&format!(
            "/admin/dbconfig?done={}{}",
            if change { "changed" } else { "1" },
            if writeable { "" } else { "&readonly=1" }
        )),
        Err(message) => fail(message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_trailing_metadata_db_is_dropped_like_flask() {
        assert_eq!(
            normalize("/calibre-library/metadata.db"),
            "/calibre-library"
        );
        assert_eq!(
            normalize("/calibre-library/MetaData.DB"),
            "/calibre-library"
        );
        assert_eq!(normalize("  /calibre-library  "), "/calibre-library");
        assert_eq!(normalize("/a\\metadata.db"), "/a");
        assert_eq!(normalize("/a/metadata.dbx"), "/a/metadata.dbx");
    }
}
