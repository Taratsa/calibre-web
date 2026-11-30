//! `/admin/viewconfig`: the UI configuration page. Port of `view_configuration` and `update_view_configuration` in
//! `cps/admin.py`, including the four new-account restriction template lists that page edits (Flask's `fetch`-driven
//! `/ajax/*restriction*` endpoints for user 0, here plain forms).
//!
//! What changed on purpose, and why:
//! - one server-rendered form posting to `/admin/viewconfig`, then a redirect with `?done=1` or `?error=…` (Rust does
//!   not write Flask's session cookie, so `flash()` has no counterpart);
//! - an integer field that is not a number is refused with a message instead of Flask's 500;
//! - the restriction template lists are forms per row plus one add form, posting to `/admin/viewconfig/restrictions`.

use crate::admin::{Admin, csrf_value, require_admin};
use crate::download::escape_html as e;
use crate::restrictions;
use crate::twofa::{client_ip, csrf_ok, now, parse_form, redirect};
use crate::userrules::{DETAIL_RANDOM, ROLE_FIELDS, ROLE_UPLOAD, SIDEBAR, selected_roles};
use crate::{AppState, auth_page, authdb, suggest};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const FORBIDDEN: (&str, &str) = (
    "Only administrators can change the configuration.",
    "Hanya administrator yang dapat mengubah konfigurasi.",
);

/// The UI languages Flask offers, `value<TAB>display name`, from `tools/gen_locale_names.py`.
const LOCALES: &str = include_str!("locale_names.tsv");

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/admin/viewconfig", get(show).post(save))
        .route("/admin/viewconfig/restrictions", post(restriction_save))
}

fn t(locale: &str, en: &'static str, id: &'static str) -> &'static str {
    if locale.starts_with("en") { en } else { id }
}

async fn blocking<T: Send + 'static>(job: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(job).await.expect("db task")
}

fn translations(state: &AppState) -> PathBuf {
    state
        .static_directory
        .parent()
        .map_or_else(|| "translations".into(), |dir| dir.join("translations"))
}

fn redirect_303(location: &str) -> Response {
    let mut response = redirect(location, None);
    *response.status_mut() = StatusCode::SEE_OTHER;
    response
}

fn html(body: String, status: StatusCode) -> Response {
    let mut response = (status, body).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/html; charset=utf-8"),
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("private, no-store"),
    );
    response.headers_mut().insert(
        header::HeaderName::from_static("cloudflare-cdn-cache-control"),
        header::HeaderValue::from_static("no-store"),
    );
    response
}

/// The settings columns this page reads and writes.
#[derive(Debug, Clone)]
struct Config {
    title: String,
    books_per_page: i64,
    random_books: i64,
    authors_max: i64,
    theme: i64,
    columns_to_ignore: String,
    read_column: i64,
    restricted_column: i64,
    title_regex: String,
    default_role: i64,
    default_show: i64,
    default_locale: String,
    default_language: String,
    allowed_tags: String,
    denied_tags: String,
    allowed_columns: String,
    denied_columns: String,
    /// `config_uploading`: Flask hides the upload role when uploads are off.
    uploading: bool,
}

fn text(row: &rusqlite::Row, index: usize) -> rusqlite::Result<String> {
    Ok(row.get::<_, Option<String>>(index)?.unwrap_or_default())
}

fn flag(row: &rusqlite::Row, index: usize) -> rusqlite::Result<bool> {
    Ok(row.get::<_, Option<i64>>(index)?.unwrap_or(0) != 0)
}

fn number(row: &rusqlite::Row, index: usize) -> rusqlite::Result<i64> {
    Ok(row.get::<_, Option<i64>>(index)?.unwrap_or(0))
}

fn load(app_db: &Path) -> rusqlite::Result<Config> {
    let conn = crate::settings::open_read_only(app_db)?;
    conn.query_row(
        "SELECT config_calibre_web_title, config_books_per_page, config_random_books, config_authors_max,
                config_theme, config_columns_to_ignore, config_read_column, config_restricted_column,
                config_title_regex, config_default_role, config_default_show, config_default_locale,
                config_default_language, config_allowed_tags, config_denied_tags, config_allowed_column_value,
                config_denied_column_value, config_uploading
         FROM settings LIMIT 1",
        [],
        |row| {
            Ok(Config {
                title: text(row, 0)?,
                books_per_page: number(row, 1)?,
                random_books: number(row, 2)?,
                authors_max: number(row, 3)?,
                theme: number(row, 4)?,
                columns_to_ignore: text(row, 5)?,
                read_column: number(row, 6)?,
                restricted_column: number(row, 7)?,
                title_regex: text(row, 8)?,
                default_role: number(row, 9)?,
                default_show: number(row, 10)?,
                default_locale: text(row, 11)?,
                default_language: text(row, 12)?,
                allowed_tags: text(row, 13)?,
                denied_tags: text(row, 14)?,
                allowed_columns: text(row, 15)?,
                denied_columns: text(row, 16)?,
                uploading: flag(row, 17)?,
            })
        },
    )
}

#[derive(Debug, Clone)]
struct Column {
    id: i64,
    name: String,
}

/// `check_valid_read_column` / `check_valid_restricted_column`: the custom columns the two selects offer, filtered the
/// way those functions accept them (`datatype`, `mark_for_delete = 0`).
fn custom_columns(metadata: &Path) -> (Vec<Column>, Vec<Column>) {
    let read = |datatype: &str| -> Vec<Column> {
        let Ok(conn) = crate::settings::open_read_only(metadata) else {
            return Vec::new();
        };
        let Ok(mut statement) = conn.prepare(
            "SELECT id, name FROM custom_columns WHERE datatype = ?1 AND mark_for_delete = 0 ORDER BY name",
        ) else {
            return Vec::new();
        };
        statement
            .query_map([datatype], |row| {
                Ok(Column {
                    id: row.get(0)?,
                    name: row.get(1)?,
                })
            })
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default()
    };
    (read("bool"), read("text"))
}

/// `speaking_language()`: the languages of the library's books, named in the admin's language, plus "None" for books
/// without one (the template offers it only when such books exist).
fn languages(metadata: &Path, locale: &str) -> Vec<(String, String)> {
    let Ok(conn) = crate::settings::open_read_only(metadata) else {
        return Vec::new();
    };
    let mut codes: Vec<String> = conn
        .prepare(
            "SELECT l.lang_code FROM languages l JOIN books_languages_link bl ON bl.lang_code = l.id
             GROUP BY l.lang_code",
        )
        .and_then(|mut statement| {
            statement
                .query_map([], |row| row.get::<_, String>(0))
                .map(|rows| rows.flatten().collect())
        })
        .unwrap_or_default();
    let without: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM books b LEFT JOIN books_languages_link bl ON bl.book = b.id
             WHERE bl.book IS NULL",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);
    codes.sort();
    codes.dedup();
    let names = suggest::names_for(locale);
    let name_of = |code: &str| -> String {
        names
            .iter()
            .find(|(candidate, _)| *candidate == code)
            .map(|(_, name)| (*name).to_owned())
            .unwrap_or_else(|| code.to_owned())
    };
    let mut list: Vec<(String, String)> = codes
        .into_iter()
        .map(|code| {
            let name = name_of(&code);
            (code, name)
        })
        .collect();
    if without > 0 {
        list.push(("None".to_owned(), "None".to_owned()));
    }
    list.sort_by_key(|(_, name)| name.to_lowercase());
    list
}

/// Jinja's `|capitalize`: first character up, the rest down ("Português (Brasil)" -> "Português (brasil)").
fn capitalize(value: &str) -> String {
    let mut characters = value.chars();
    match characters.next() {
        Some(first) => {
            first.to_uppercase().collect::<String>() + &characters.as_str().to_lowercase()
        }
        None => String::new(),
    }
}

fn option(value: &str, label: &str, selected: bool) -> String {
    format!(
        "<option value=\"{}\"{}>{}</option>",
        e(value),
        if selected { " selected" } else { "" },
        e(label)
    )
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

fn checkbox(name: &str, label: &str, checked: bool) -> String {
    format!(
        "<label class=\"plain-inline\"><input type=\"checkbox\" id=\"{name}\" name=\"{name}\"{}> {label}</label>\n",
        if checked { " checked" } else { "" },
        name = e(name),
        label = e(label),
    )
}

/// One list of one kind, with the row and add forms `restrictions` needs.
fn restriction_block(locale: &str, csrf: &str, block: &Block<'_>) -> String {
    let mut body = format!(
        "<h3>{}</h3>\n",
        e(t(locale, block.heading.0, block.heading.1))
    );
    for (side, value) in [("allow", block.allowed), ("deny", block.denied)] {
        let items = restrictions::list(Some(value));
        let shown = restrictions::shown(&items);
        body.push_str(&format!(
            "<p class=\"plain-muted\">{}</p>\n",
            e(t(
                locale,
                if side == "allow" { "Allowed" } else { "Denied" },
                if side == "allow" {
                    "Diizinkan"
                } else {
                    "Ditolak"
                },
            ))
        ));
        if shown.is_empty() {
            body.push_str(&format!(
                "<p class=\"plain-muted\">{}</p>\n",
                e(t(locale, "No restrictions.", "Tidak ada batasan."))
            ));
        }
        for (index, element) in shown {
            body.push_str(&format!(
                "<form class=\"plain-inline\" method=\"post\" action=\"/admin/viewconfig/restrictions\">\
                 <input type=\"hidden\" name=\"csrf_token\" value=\"{csrf}\">\
                 <input type=\"hidden\" name=\"kind\" value=\"{kind}\"><input type=\"hidden\" name=\"side\" value=\"{side}\">\
                 <input type=\"hidden\" name=\"index\" value=\"{index}\">\
                 <input name=\"element\" value=\"{value}\" required aria-label=\"{label}\">\
                 <button type=\"submit\" name=\"op\" value=\"save\">{save}</button>\
                 <button type=\"submit\" name=\"op\" value=\"remove\">{remove}</button></form>\n",
                csrf = e(csrf),
                kind = block.kind,
                side = side,
                index = index,
                value = e(element),
                label = e(t(locale, "Value", "Nilai")),
                save = e(t(locale, "Save", "Simpan")),
                remove = e(t(locale, "Remove", "Hapus")),
            ));
        }
        body.push_str(&format!(
            "<form class=\"plain-inline\" method=\"post\" action=\"/admin/viewconfig/restrictions\">\
             <input type=\"hidden\" name=\"csrf_token\" value=\"{csrf}\">\
             <input type=\"hidden\" name=\"kind\" value=\"{kind}\"><input type=\"hidden\" name=\"side\" value=\"{side}\">\
             <label>{add}<input name=\"element\" required></label>\
             <button type=\"submit\" name=\"op\" value=\"add\">{button}</button></form>\n",
            csrf = e(csrf),
            kind = block.kind,
            side = side,
            add = e(t(locale, "Add", "Tambah")),
            button = e(t(locale, "Add", "Tambah")),
        ));
    }
    body
}

struct Block<'a> {
    kind: &'static str,
    heading: (&'static str, &'static str),
    allowed: &'a str,
    denied: &'a str,
}

fn page_body(
    admin: &Admin,
    csrf: &str,
    view: &View,
    message: Option<&str>,
    is_error: bool,
    labels: &crate::opds::Labels,
) -> String {
    let locale = admin.locale;
    let mut body = format!(
        "<h1 class=\"plain-title\">{}</h1>\n",
        e(t(locale, "UI Configuration", "Konfigurasi Tampilan"))
    );
    if let Some(message) = message {
        body.push_str(&format!(
            "<p class=\"flash flash-{}\" role=\"{}\" id=\"viewconfig-result\">{}</p>\n",
            if is_error { "error" } else { "success" },
            if is_error { "alert" } else { "status" },
            e(message)
        ));
    }
    let config = &view.config;
    body.push_str(&format!(
        "<form method=\"post\" action=\"/admin/viewconfig\" class=\"plain-section\" autocomplete=\"off\">\
         <input type=\"hidden\" name=\"csrf_token\" value=\"{csrf}\">\n",
        csrf = e(csrf)
    ));
    // View configuration.
    body.push_str(&format!(
        "<fieldset><legend>{}</legend>\n",
        e(t(locale, "View Configuration", "Konfigurasi Tampilan"))
    ));
    body.push_str(&field(
        t(locale, "Title", "Judul"),
        "config_calibre_web_title",
        &config.title,
        "text",
        "",
    ));
    body.push_str(&field(
        t(locale, "Books per Page", "Buku per Halaman"),
        "config_books_per_page",
        &config.books_per_page.to_string(),
        "number",
        " min=\"1\" max=\"200\"",
    ));
    body.push_str(&field(
        t(
            locale,
            "No. of Random Books to Display",
            "Jumlah Buku Acak yang Ditampilkan",
        ),
        "config_random_books",
        &config.random_books.to_string(),
        "number",
        " min=\"1\" max=\"30\"",
    ));
    body.push_str(&field(
        t(
            locale,
            "No. of Authors to Display Before Hiding (0=Disable Hiding)",
            "Jumlah Penulis yang Ditampilkan Sebelum Disembunyikan (0=Nonaktifkan)",
        ),
        "config_authors_max",
        &config.authors_max.to_string(),
        "number",
        " min=\"0\" max=\"999\"",
    ));
    body.push_str(&format!(
        "<label for=\"config_theme\">{theme}<select id=\"config_theme\" name=\"config_theme\">{standard}{dark}</select></label>\n",
        theme = e(t(locale, "Theme", "Tema")),
        standard = option("0", t(locale, "Standard Theme", "Tema Standar"), config.theme == 0),
        dark = option("1", t(locale, "caliBlur! Dark Theme", "Tema Gelap caliBlur!"), config.theme == 1),
    ));
    body.push_str(&field(
        t(
            locale,
            "Regular Expression for Ignoring Columns",
            "Ekspresi Reguler untuk Mengabaikan Kolom",
        ),
        "config_columns_to_ignore",
        &config.columns_to_ignore,
        "text",
        "",
    ));
    let mut read_options = option("0", "", config.read_column == 0);
    for column in &view.read_columns {
        read_options.push_str(&option(
            &column.id.to_string(),
            &column.name,
            config.read_column == column.id,
        ));
    }
    body.push_str(&format!(
        "<label for=\"config_read_column\">{label}<select id=\"config_read_column\" name=\"config_read_column\">{options}</select></label>\n",
        label = e(t(
            locale,
            "Link Read/Unread Status to Calibre Column",
            "Hubungkan Status Dibaca/Belum ke Kolom Calibre"
        )),
        options = read_options,
    ));
    let mut restricted_options = option(
        "0",
        t(locale, "None", "Tidak ada"),
        config.restricted_column == 0,
    );
    for column in &view.restricted_columns {
        restricted_options.push_str(&option(
            &column.id.to_string(),
            &column.name,
            config.restricted_column == column.id,
        ));
    }
    body.push_str(&format!(
        "<label for=\"config_restricted_column\">{label}<select id=\"config_restricted_column\" name=\"config_restricted_column\">{options}</select></label>\n",
        label = e(t(
            locale,
            "View Restrictions based on Calibre column",
            "Batasan Tampilan berdasarkan Kolom Calibre"
        )),
        options = restricted_options,
    ));
    body.push_str(&field(
        t(
            locale,
            "Regular Expression for Title Sorting",
            "Ekspresi Reguler untuk Pengurutan Judul",
        ),
        "config_title_regex",
        &config.title_regex,
        "text",
        "",
    ));
    body.push_str("</fieldset>\n");
    // Defaults for new accounts.
    body.push_str(&format!(
        "<fieldset><legend>{}</legend>\n",
        e(t(
            locale,
            "Default Settings for New Users",
            "Pengaturan Bawaan untuk Pengguna Baru"
        ))
    ));
    for (name, bit) in ROLE_FIELDS {
        if bit == ROLE_UPLOAD && !config.uploading {
            continue;
        }
        let (en, id) = match name {
            "admin_role" => ("Admin User", "Pengguna Admin"),
            "download_role" => ("Allow Downloads", "Izinkan Unduhan"),
            "upload_role" => ("Allow Uploads", "Izinkan Unggahan"),
            "edit_role" => ("Allow Edit", "Izinkan Edit"),
            "passwd_role" => ("Allow Changing Password", "Izinkan Ganti Kata Sandi"),
            "edit_shelf_role" => (
                "Allow Editing Public Shelves",
                "Izinkan Mengedit Rak Publik",
            ),
            "delete_role" => ("Allow Delete Books", "Izinkan Hapus Buku"),
            "viewer_role" => ("Allow eBook Viewer", "Izinkan Pembaca eBook"),
            _ => ("", ""),
        };
        body.push_str(&checkbox(
            name,
            t(locale, en, id),
            config.default_role & bit != 0,
        ));
    }
    let mut locales = String::new();
    for line in LOCALES.lines() {
        if let Some((value, name)) = line.split_once('\t') {
            locales.push_str(&option(
                value,
                &capitalize(name),
                config.default_locale == value,
            ));
        }
    }
    body.push_str(&format!(
        "<label for=\"config_default_locale\">{label}<select id=\"config_default_locale\" name=\"config_default_locale\">{options}</select></label>\n",
        label = e(t(locale, "Default Language", "Bahasa Bawaan")),
        options = locales,
    ));
    let mut languages = option(
        "all",
        t(locale, "Show All", "Tampilkan Semua"),
        config.default_language == "all",
    );
    for (code, name) in &view.languages {
        languages.push_str(&option(code, name, config.default_language == *code));
    }
    body.push_str(&format!(
        "<label for=\"config_default_language\">{label}<select id=\"config_default_language\" name=\"config_default_language\">{options}</select></label>\n",
        label = e(t(
            locale,
            "Default Visible Language of Books",
            "Bahasa Buku yang Terlihat Secara Bawaan"
        )),
        options = languages,
    ));
    body.push_str("</fieldset>\n");
    // Default visibilities.
    body.push_str(&format!(
        "<fieldset><legend>{}</legend>\n",
        e(t(
            locale,
            "Default Visibilities for New Users",
            "Visibilitas Bawaan untuk Pengguna Baru"
        ))
    ));
    for (bit, msgid) in SIDEBAR {
        body.push_str(&checkbox(
            &format!("show_{bit}"),
            labels.text(msgid),
            config.default_show & bit != 0,
        ));
    }
    body.push_str(&checkbox(
        "Show_detail_random",
        t(
            locale,
            "Show Random Books in Detail View",
            "Tampilkan Buku Acak di Tampilan Detail",
        ),
        config.default_show & DETAIL_RANDOM != 0,
    ));
    body.push_str("</fieldset>\n");
    body.push_str(&format!(
        "<div class=\"plain-actions\"><button type=\"submit\">{save}</button>\
         <a class=\"button\" href=\"/admin/view\">{cancel}</a></div>\n</form>\n",
        save = e(t(locale, "Save", "Simpan")),
        cancel = e(t(locale, "Cancel", "Batal")),
    ));
    // The new-account restriction templates (Flask's `/ajax/*restriction*` with user 0).
    body.push_str(&format!(
        "<section class=\"plain-section\"><h2>{}</h2><p class=\"plain-muted\">{}</p>\n",
        e(t(
            locale,
            "New Account Restriction Templates",
            "Templat Batasan Akun Baru"
        )),
        e(t(
            locale,
            "Tags and custom-column values every new account starts with.",
            "Tag dan nilai kolom kustom yang dimiliki setiap akun baru."
        ))
    ));
    body.push_str(&restriction_block(
        locale,
        csrf,
        &Block {
            kind: "tags",
            heading: ("Tags", "Tag"),
            allowed: &config.allowed_tags,
            denied: &config.denied_tags,
        },
    ));
    body.push_str(&restriction_block(
        locale,
        csrf,
        &Block {
            kind: "columns",
            heading: ("Custom Column Values", "Nilai Kolom Kustom"),
            allowed: &config.allowed_columns,
            denied: &config.denied_columns,
        },
    ));
    body.push_str("</section>\n");
    body
}

struct View {
    config: Config,
    read_columns: Vec<Column>,
    restricted_columns: Vec<Column>,
    languages: Vec<(String, String)>,
}

async fn show(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let admin = match require_admin(&state, &headers, "/admin/viewconfig", FORBIDDEN).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let (app_db, metadata) = (state.app_db.clone(), admin.settings.metadata_db());
    let locale = admin.locale.to_owned();
    let loaded = blocking(move || {
        let config = load(&app_db).map_err(|error| error.to_string())?;
        let (read_columns, restricted_columns) = custom_columns(&metadata);
        let languages = languages(&metadata, &locale);
        Ok::<_, String>(View {
            config,
            read_columns,
            restricted_columns,
            languages,
        })
    })
    .await;
    let view = match loaded {
        Ok(view) => view,
        Err(error) => {
            return html(
                auth_page::notice_page(
                    &admin.settings.title,
                    admin.locale,
                    t(
                        admin.locale,
                        "Cannot read the settings",
                        "Tidak dapat membaca pengaturan",
                    ),
                    &error,
                    Some(("/admin/view", t(admin.locale, "Admin", "Admin"))),
                ),
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    };
    let csrf = csrf_value(&admin, &headers);
    let labels = crate::opds::Labels::for_locale(&translations(&state), admin.locale);
    // Flask flashes a result; without a session cookie it travels in the query string and is shown once.
    let (notice, is_error) = match (query.get("error"), query.get("done")) {
        (Some(error), _) => (
            Some(
                if error == "csrf" {
                    t(
                        admin.locale,
                        "The CSRF token is missing or invalid.",
                        "Token CSRF hilang atau tidak valid.",
                    )
                } else {
                    error.as_str()
                }
                .to_owned(),
            ),
            true,
        ),
        (None, Some(_)) => (
            Some(
                t(
                    admin.locale,
                    "Calibre-Web configuration updated",
                    "Konfigurasi Calibre-Web diperbarui",
                )
                .to_owned(),
            ),
            false,
        ),
        (None, None) => (None, false),
    };
    let body = page_body(&admin, &csrf, &view, notice.as_deref(), is_error, &labels);
    let page = auth_page::layout(
        &admin.settings.title,
        admin.locale,
        t(admin.locale, "UI Configuration", "Konfigurasi Tampilan"),
        &body,
        None,
        Some(&admin.name),
    );
    html(page, StatusCode::OK)
}

/// One integer field, or the message to show instead.
fn integer(form: &[(String, String)], name: &str, default: i64) -> Result<i64, String> {
    match form.iter().rev().find(|(key, _)| key == name) {
        None => Ok(default),
        Some((_, value)) => value
            .trim()
            .parse::<i64>()
            .map_err(|_| format!("{name} must be a number")),
    }
}

fn string(form: &[(String, String)], name: &str) -> Option<String> {
    form.iter()
        .rev()
        .find(|(key, _)| key == name)
        .map(|(_, value)| crate::filename::strip_whitespaces(value).to_owned())
}

async fn save(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    let admin = match require_admin(&state, &headers, "/admin/viewconfig", FORBIDDEN).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let form = parse_form(&String::from_utf8_lossy(&body));
    let secret = state.secret(&admin.settings);
    if !csrf_ok(&state, &headers, &form, &secret, now()).await {
        return redirect_303("/admin/viewconfig?error=csrf");
    }
    let (app_db, metadata) = (state.app_db.clone(), admin.settings.metadata_db());
    let user = admin.id;
    let ip = client_ip(&headers);
    let locale = admin.locale.to_owned();
    let outcome = blocking(move || apply(&app_db, &metadata, &locale, &form, user, &ip)).await;
    match outcome {
        Ok(()) => redirect_303("/admin/viewconfig?done=1"),
        Err(message) => {
            let encoded: String = form_urlencoded::byte_serialize(message.as_bytes()).collect();
            redirect_303(&format!("/admin/viewconfig?error={encoded}"))
        }
    }
}

fn apply(
    app_db: &Path,
    metadata: &Path,
    locale: &str,
    form: &[(String, String)],
    user: i64,
    ip: &str,
) -> Result<(), String> {
    let current = load(app_db).map_err(|error| error.to_string())?;
    let (read_columns, restricted_columns) = custom_columns(metadata);
    let read_column = integer(form, "config_read_column", current.read_column)?;
    if read_column != 0 && !read_columns.iter().any(|column| column.id == read_column) {
        return Err(t(locale, "Invalid Read Column", "Kolom Baca Tidak Valid").to_owned());
    }
    let restricted_column = integer(form, "config_restricted_column", current.restricted_column)?;
    if restricted_column != 0
        && !restricted_columns
            .iter()
            .any(|column| column.id == restricted_column)
    {
        return Err(t(
            locale,
            "Invalid Restricted Column",
            "Kolom Batasan Tidak Valid",
        )
        .to_owned());
    }
    let books_per_page = integer(form, "config_books_per_page", current.books_per_page)?.max(1);
    let random_books = integer(form, "config_random_books", current.random_books)?.max(1);
    let authors_max = integer(form, "config_authors_max", current.authors_max)?.max(0);
    let theme = integer(form, "config_theme", current.theme)?;
    if theme != 0 && theme != 1 {
        return Err(t(locale, "Invalid Theme", "Tema Tidak Valid").to_owned());
    }
    let default_role = selected_roles(|name| form.iter().any(|(key, _)| key == name))
        & !crate::userrules::ROLE_ANONYMOUS;
    let mut default_show: i64 = 0;
    for (key, _) in form {
        if let Some(bits) = key
            .strip_prefix("show_")
            .and_then(|bits| bits.parse::<i64>().ok())
        {
            default_show += bits;
        }
    }
    if form.iter().any(|(key, _)| key == "Show_detail_random") {
        default_show |= DETAIL_RANDOM;
    }
    let title = string(form, "config_calibre_web_title").unwrap_or(current.title);
    let columns_to_ignore =
        string(form, "config_columns_to_ignore").unwrap_or(current.columns_to_ignore);
    let title_regex = string(form, "config_title_regex").unwrap_or(current.title_regex);
    let default_locale = string(form, "config_default_locale").unwrap_or(current.default_locale);
    let default_language =
        string(form, "config_default_language").unwrap_or(current.default_language);
    let mut conn = authdb::open(app_db).map_err(|error| error.to_string())?;
    let tx = conn.transaction().map_err(|error| error.to_string())?;
    tx.execute(
        "UPDATE settings SET config_calibre_web_title = ?1, config_books_per_page = ?2,
            config_random_books = ?3, config_authors_max = ?4, config_theme = ?5,
            config_columns_to_ignore = ?6, config_read_column = ?7, config_restricted_column = ?8,
            config_title_regex = ?9, config_default_role = ?10, config_default_show = ?11,
            config_default_locale = ?12, config_default_language = ?13
         WHERE id = (SELECT id FROM settings LIMIT 1)",
        rusqlite::params![
            title,
            books_per_page,
            random_books,
            authors_max,
            theme,
            columns_to_ignore,
            read_column,
            restricted_column,
            title_regex,
            default_role,
            default_show,
            default_locale,
            default_language,
        ],
    )
    .map_err(|error| error.to_string())?;
    authdb::touch_external(&tx).map_err(|error| error.to_string())?;
    tx.commit().map_err(|error| error.to_string())?;
    authdb::audit_resource(
        app_db,
        user,
        "edit",
        "config",
        Some("ui"),
        "UI configuration updated",
        ip,
    );
    Ok(())
}

/// The four template lists and the settings column each one lives in.
fn column_for(kind: &str, side: &str) -> Option<&'static str> {
    match (kind, side) {
        ("tags", "allow") => Some("config_allowed_tags"),
        ("tags", "deny") => Some("config_denied_tags"),
        ("columns", "allow") => Some("config_allowed_column_value"),
        ("columns", "deny") => Some("config_denied_column_value"),
        _ => None,
    }
}

async fn restriction_save(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let admin = match require_admin(&state, &headers, "/admin/viewconfig", FORBIDDEN).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let form = parse_form(&String::from_utf8_lossy(&body));
    let secret = state.secret(&admin.settings);
    if !csrf_ok(&state, &headers, &form, &secret, now()).await {
        return redirect_303("/admin/viewconfig?error=csrf");
    }
    let field = |name: &str| -> String {
        form.iter()
            .rev()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
            .unwrap_or_default()
    };
    let (kind, side, operation) = (field("kind"), field("side"), field("op"));
    let Some(column) = column_for(&kind, &side) else {
        return redirect_303("/admin/viewconfig?error=Unknown+restriction+list");
    };
    let index: Option<usize> = field("index").parse().ok();
    let element = field("element");
    let app_db = state.app_db.clone();
    let user = admin.id;
    let ip = client_ip(&headers);

    let outcome = blocking(move || {
        let current = load(&app_db).map_err(|error| error.to_string())?;
        let value = match column {
            "config_allowed_tags" => &current.allowed_tags,
            "config_denied_tags" => &current.denied_tags,
            "config_allowed_column_value" => &current.allowed_columns,
            _ => &current.denied_columns,
        };
        let items = restrictions::list(Some(value));
        let next = match (operation.as_str(), index) {
            ("add", _) if !element.is_empty() => Some(restrictions::add(&items, &element)),
            ("save", Some(index)) if !element.is_empty() => {
                restrictions::replace_at(&items, index, &element)
            }
            ("remove", Some(index)) => restrictions::remove_at(&items, index),
            _ => None,
        };
        let Some(next) = next else {
            return Err("Unknown restriction operation".to_owned());
        };
        let mut conn = authdb::open(&app_db).map_err(|error| error.to_string())?;
        let tx = conn.transaction().map_err(|error| error.to_string())?;
        tx.execute(
            &format!(
                "UPDATE settings SET {column} = ?1 WHERE id = (SELECT id FROM settings LIMIT 1)"
            ),
            [&next],
        )
        .map_err(|error| error.to_string())?;
        authdb::touch_external(&tx).map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())?;
        authdb::audit_resource(
            &app_db,
            user,
            "edit",
            "restriction",
            Some(&format!("{kind}:0")),
            &format!("Edited restriction template: {column}"),
            &ip,
        );
        Ok(())
    })
    .await;
    match outcome {
        Ok(()) => redirect_303("/admin/viewconfig?done=1"),
        Err(message) => {
            let encoded: String = form_urlencoded::byte_serialize(message.as_bytes()).collect();
            redirect_303(&format!("/admin/viewconfig?error={encoded}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locales_capitalize_like_jinja() {
        assert_eq!(capitalize("Português (Brasil)"), "Português (brasil)");
        assert_eq!(capitalize("English"), "English");
        assert_eq!(capitalize("Tiếng Việt"), "Tiếng việt");
    }

    #[test]
    fn every_template_list_maps_to_its_column() {
        assert_eq!(column_for("tags", "allow"), Some("config_allowed_tags"));
        assert_eq!(column_for("tags", "deny"), Some("config_denied_tags"));
        assert_eq!(
            column_for("columns", "allow"),
            Some("config_allowed_column_value")
        );
        assert_eq!(
            column_for("columns", "deny"),
            Some("config_denied_column_value")
        );
        assert_eq!(column_for("tags", "other"), None);
    }
}
