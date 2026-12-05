//! `/admin/config`: the basic configuration page. Port of `configuration` and `_configuration_update_helper` in
//! `cps/admin.py`, minus the login-type switch and the LDAP/OAuth credential forms, which stay on Flask until those
//! flows are ported (a POST that changes `config_login_type` is refused with a message).
//!
//! What changed on purpose:
//! - a normal form that POSTs and redirects (`?done=1`, `?restart=1` when the server port or log settings moved,
//!   `?error=…`) instead of the page's AJAX call and the automatic `web_server.stop()` restart: Rust does not restart the
//!   Flask process under it, so the page says a restart is needed and the operator does it;
//! - the Calibre binaries directory is checked the way `helper.check_calibre` does (a directory holding the supported
//!   binaries, each executable) but the version probe is not run; the unrar path only must exist, like `check_unrar`'s
//!   first check (running `/usr/bin/unrar` on every save is not worth it).

use crate::admin::{Admin, require_admin};
use crate::download::escape_html as e;
use crate::twofa::{client_ip, csrf_ok, now, parse_form, redirect};
use crate::{AppState, auth_page, authdb};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

const FORBIDDEN: (&str, &str) = (
    "Only administrators can change the configuration.",
    "Hanya administrator yang dapat mengubah konfigurasi.",
);

/// `SUPPORTED_CALIBRE_BINARIES`: the two programs `helper.check_calibre` requires (`ebook-meta` is not in that list).
const CALIBRE_BINARIES: [&str; 2] = ["ebook-convert", "calibredb"];

pub fn routes() -> Router<Arc<AppState>> {
    Router::new().route("/admin/config", get(show).post(save))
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

/// One row of the settings table, read as text or as a flag.
type Row = HashMap<&'static str, String>;

const STRINGS: [&str; 26] = [
    "config_certfile",
    "config_keyfile",
    "config_trustedhosts",
    "config_logfile",
    "config_access_logfile",
    "config_upload_formats",
    "config_goodreads_api_key",
    "config_googlebooks_api_key",
    "config_reverse_proxy_login_header_name",
    "config_binariesdir",
    "config_calibre",
    "config_kepubifypath",
    "config_rarfile_location",
    "config_limiter_uri",
    "config_limiter_options",
    "config_calibre_web_title",
    "config_updatechannel",
    "config_port",
    "config_external_port",
    "config_log_level",
    "config_session",
    "config_password_min_length",
    "config_login_type",
    "config_access_log",
    "config_uploading",
    "config_anonbrowse",
];
const FLAGS: [&str; 13] = [
    "config_unicode_filename",
    "config_embed_metadata",
    "config_public_reg",
    "config_register_email",
    "config_remote_login",
    "config_kobo_sync",
    "config_kobo_proxy",
    "config_use_goodreads",
    "config_allow_reverse_proxy_header_login",
    "config_ratelimiter",
    "config_check_extensions",
    "config_password_policy",
    "config_password_number",
];
const PASSWORD_FLAGS: [&str; 3] = [
    "config_password_lower",
    "config_password_upper",
    "config_password_character",
];

fn load(app_db: &Path) -> rusqlite::Result<Row> {
    let conn = crate::settings::open_read_only(app_db)?;
    let mut columns: Vec<&'static str> = Vec::new();
    columns.extend(STRINGS);
    columns.extend(FLAGS);
    columns.extend(PASSWORD_FLAGS);
    columns.push("config_password_special");
    let sql = format!("SELECT {} FROM settings LIMIT 1", columns.join(", "));
    let mut row = HashMap::new();
    conn.query_row(&sql, [], |result| {
        for (index, name) in columns.iter().enumerate() {
            // The columns are a mix of TEXT, INTEGER and BOOLEAN; SQLite hands each back as it was stored.
            let value = match result.get_ref(index)? {
                rusqlite::types::ValueRef::Null => String::new(),
                rusqlite::types::ValueRef::Integer(number) => number.to_string(),
                rusqlite::types::ValueRef::Real(number) => number.to_string(),
                rusqlite::types::ValueRef::Text(bytes) | rusqlite::types::ValueRef::Blob(bytes) => {
                    String::from_utf8_lossy(bytes).into_owned()
                }
            };
            row.insert(*name, value);
        }
        Ok(())
    })?;
    Ok(row)
}

fn flag(row: &Row, name: &str) -> bool {
    row.get(name)
        .map(String::as_str)
        .is_some_and(|v| v == "1" || !v.is_empty() && v != "0")
}

fn number(row: &Row, name: &str) -> i64 {
    row.get(name)
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0)
}

fn text(row: &Row, name: &str) -> String {
    row.get(name).cloned().unwrap_or_default()
}

/// `logger.is_valid_logfile`: stdout/stderr, empty, or a path inside an existing directory.
fn valid_logfile(path: &str) -> bool {
    if path.is_empty() || path == "/dev/stdout" || path == "/dev/stderr" {
        return true;
    }
    if Path::new(path).is_dir() {
        return false;
    }
    if crate::logs_admin::is_secret_like(Path::new(path)) {
        return false;
    }
    match Path::new(path).parent() {
        Some(parent) => parent.as_os_str().is_empty() || parent.is_dir(),
        None => true,
    }
}

/// `helper.check_calibre`'s filesystem half: a directory holding the supported, executable binaries.
fn valid_calibre_dir(dir: &str) -> bool {
    if dir.is_empty() {
        return true;
    }
    let path = Path::new(dir);
    if !path.exists() {
        return false;
    }
    if !path.is_dir() {
        return false;
    }
    CALIBRE_BINARIES.iter().all(|binary| {
        let candidate = path.join(binary);
        candidate.is_file() && is_executable(&candidate)
    })
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|meta| meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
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

fn checkbox(label: &str, name: &str, checked: bool) -> String {
    format!(
        "<label class=\"plain-inline\"><input type=\"checkbox\" id=\"{name}\" name=\"{name}\"{}> {label}</label>\n",
        if checked { " checked" } else { "" },
        name = e(name),
        label = e(label),
    )
}

fn select(label: &str, name: &str, options: String) -> String {
    format!(
        "<label for=\"{name}\">{label}<select id=\"{name}\" name=\"{name}\">{options}</select></label>\n",
        name = e(name),
        label = e(label),
    )
}

fn page_body(admin: &Admin, csrf: &str, row: &Row, notice: Option<(&str, bool)>) -> String {
    let locale = admin.locale;
    let mut body = format!(
        "<h1 class=\"plain-title\">{}</h1>\n",
        e(t(locale, "Basic Configuration", "Konfigurasi Dasar"))
    );
    if let Some((message, is_error)) = notice {
        body.push_str(&format!(
            "<p class=\"flash flash-{}\" role=\"{}\" id=\"config-result\">{}</p>\n",
            if is_error { "error" } else { "success" },
            if is_error { "alert" } else { "status" },
            e(message)
        ));
    }
    body.push_str(&format!(
        "<form method=\"post\" action=\"/admin/config\" class=\"plain-section\" autocomplete=\"off\">\
         <input type=\"hidden\" name=\"csrf_token\" value=\"{csrf}\">\n",
        csrf = e(csrf)
    ));
    body.push_str(&format!(
        "<fieldset><legend>{}</legend>\n",
        e(t(locale, "Server Configuration", "Konfigurasi Server"))
    ));
    body.push_str(&field(
        t(locale, "Server Port", "Port Server"),
        "config_port",
        &number(row, "config_port").to_string(),
        "number",
        " min=\"1\" max=\"65535\" required",
    ));
    body.push_str(&field(
        t(
            locale,
            "SSL certfile location (leave it empty for non-SSL Servers)",
            "Lokasi certfile SSL (kosongkan untuk server non-SSL)",
        ),
        "config_certfile",
        &text(row, "config_certfile"),
        "text",
        "",
    ));
    body.push_str(&field(
        t(
            locale,
            "SSL Keyfile location (leave it empty for non-SSL Servers)",
            "Lokasi keyfile SSL (kosongkan untuk server non-SSL)",
        ),
        "config_keyfile",
        &text(row, "config_keyfile"),
        "text",
        "",
    ));
    body.push_str(&select(
        t(locale, "Update Channel", "Kanal Pembaruan"),
        "config_updatechannel",
        option(
            "0",
            t(locale, "Stable", "Stabil"),
            number(row, "config_updatechannel") == 0,
        ) + &option(
            "2",
            t(locale, "Nightly", "Malam"),
            number(row, "config_updatechannel") == 2,
        ),
    ));
    body.push_str(&field(
        t(
            locale,
            "Trusted Hosts (Comma Separated)",
            "Host Tepercaya (Dipisah Koma)",
        ),
        "config_trustedhosts",
        &text(row, "config_trustedhosts"),
        "text",
        "",
    ));
    body.push_str("</fieldset>\n");
    body.push_str(&format!(
        "<fieldset><legend>{}</legend>\n",
        e(t(locale, "Logfile Configuration", "Konfigurasi Berkas Log"))
    ));
    body.push_str(&select(
        t(locale, "Log Level", "Level Log"),
        "config_log_level",
        ["10", "20", "30", "40"]
            .iter()
            .zip(["DEBUG", "INFO", "WARNING", "ERROR"])
            .map(|(value, label)| {
                option(
                    value,
                    label,
                    number(row, "config_log_level") == value.parse::<i64>().unwrap_or(20)
                        || (value == &"20"
                            && row.get("config_log_level").is_none_or(|v| v.is_empty())),
                )
            })
            .collect(),
    ));
    body.push_str(&field(
        t(
            locale,
            "Location and name of logfile (calibre-web.log for no entry)",
            "Lokasi dan nama berkas log (calibre-web.log bila kosong)",
        ),
        "config_logfile",
        &text(row, "config_logfile"),
        "text",
        "",
    ));
    body.push_str(&checkbox(
        t(locale, "Enable Access Log", "Aktifkan Log Akses"),
        "config_access_log",
        number(row, "config_access_log") != 0,
    ));
    body.push_str(&field(
        t(
            locale,
            "Location and name of access logfile (access.log for no entry)",
            "Lokasi dan nama berkas log akses (access.log bila kosong)",
        ),
        "config_access_logfile",
        &text(row, "config_access_logfile"),
        "text",
        "",
    ));
    body.push_str("</fieldset>\n");
    body.push_str(&format!(
        "<fieldset><legend>{}</legend>\n",
        e(t(locale, "Feature Configuration", "Konfigurasi Fitur"))
    ));
    body.push_str(&checkbox(
        t(
            locale,
            "Convert non-English characters in title and author while saving to disk",
            "Ubah karakter non-Inggris pada judul dan penulis saat disimpan ke disk",
        ),
        "config_unicode_filename",
        flag(row, "config_unicode_filename"),
    ));
    body.push_str(&checkbox(
        t(
            locale,
            "Embed Metadata to Ebook File on Download/Conversion/e-mail (needs Calibre/Kepubify binaries)",
            "Sematkan metadata ke berkas ebook saat unduh/konversi/email (perlu biner Calibre/Kepubify)",
        ),
        "config_embed_metadata",
        flag(row, "config_embed_metadata"),
    ));
    body.push_str(&checkbox(
        t(locale, "Enable Uploads", "Aktifkan Unggahan"),
        "config_uploading",
        flag(row, "config_uploading"),
    ));
    body.push_str(&field(
        t(
            locale,
            "Allowed Upload Fileformats",
            "Format Berkas Unggahan yang Diizinkan",
        ),
        "config_upload_formats",
        &text(row, "config_upload_formats"),
        "text",
        "",
    ));
    body.push_str(&checkbox(
        t(
            locale,
            "Enable Anonymous Browsing",
            "Aktifkan Penjelajahan Anonim",
        ),
        "config_anonbrowse",
        flag(row, "config_anonbrowse"),
    ));
    body.push_str(&checkbox(
        t(
            locale,
            "Enable Public Registration",
            "Aktifkan Pendaftaran Publik",
        ),
        "config_public_reg",
        flag(row, "config_public_reg"),
    ));
    body.push_str(&checkbox(
        t(
            locale,
            "Use Email as Username",
            "Gunakan Email sebagai Nama Pengguna",
        ),
        "config_register_email",
        flag(row, "config_register_email"),
    ));
    body.push_str(&checkbox(
        t(
            locale,
            "Enable Magic Link Remote Login",
            "Aktifkan Login Jarak Jauh Tautan Ajaib",
        ),
        "config_remote_login",
        flag(row, "config_remote_login"),
    ));
    body.push_str(&checkbox(
        t(locale, "Enable Kobo sync", "Aktifkan sinkronisasi Kobo"),
        "config_kobo_sync",
        flag(row, "config_kobo_sync"),
    ));
    body.push_str(&checkbox(
        t(
            locale,
            "Proxy unknown requests to Kobo Store",
            "Proksikan permintaan tak dikenal ke Kobo Store",
        ),
        "config_kobo_proxy",
        flag(row, "config_kobo_proxy"),
    ));
    body.push_str(&field(
        t(
            locale,
            "Server External Port (for port forwarded API calls)",
            "Port Eksternal Server (untuk panggilan API yang diteruskan)",
        ),
        "config_external_port",
        &number(row, "config_external_port").to_string(),
        "number",
        " min=\"1\" max=\"65535\" required",
    ));
    body.push_str(&checkbox(
        t(locale, "Use Goodreads", "Gunakan Goodreads"),
        "config_use_goodreads",
        flag(row, "config_use_goodreads"),
    ));
    body.push_str(&field(
        t(locale, "Goodreads API Key", "Kunci API Goodreads"),
        "config_goodreads_api_key",
        &text(row, "config_goodreads_api_key"),
        "text",
        "",
    ));
    body.push_str(&field(
        t(locale, "Google Books API Key", "Kunci API Google Books"),
        "config_googlebooks_api_key",
        &text(row, "config_googlebooks_api_key"),
        "text",
        "",
    ));
    body.push_str(&checkbox(
        t(
            locale,
            "Allow Reverse Proxy Authentication",
            "Izinkan Autentikasi Reverse Proxy",
        ),
        "config_allow_reverse_proxy_header_login",
        flag(row, "config_allow_reverse_proxy_header_login"),
    ));
    body.push_str(&field(
        t(
            locale,
            "Reverse Proxy Header Name",
            "Nama Header Reverse Proxy",
        ),
        "config_reverse_proxy_login_header_name",
        &text(row, "config_reverse_proxy_login_header_name"),
        "text",
        "",
    ));
    body.push_str(&format!(
        "<p class=\"plain-muted\">{}</p>\n",
        e(t(
            locale,
            "LDAP and OAuth sign-in are configured on the Flask page (/admin/config there); this page keeps the login type unchanged.",
            "Login LDAP dan OAuth diatur di halaman Flask; halaman ini tidak mengubah jenis login."
        ))
    ));
    body.push_str(&format!(
        "<input type=\"hidden\" name=\"config_login_type\" value=\"{}\">\n",
        number(row, "config_login_type")
    ));
    body.push_str("</fieldset>\n");
    body.push_str(&format!(
        "<fieldset><legend>{}</legend>\n",
        e(t(locale, "External binaries", "Biner eksternal"))
    ));
    body.push_str(&field(
        t(locale, "Path to Calibre Binaries", "Lokasi Biner Calibre"),
        "config_binariesdir",
        &text(row, "config_binariesdir"),
        "text",
        "",
    ));
    body.push_str(&field(
        t(
            locale,
            "Calibre E-Book Converter Settings",
            "Pengaturan Konverter E-Book Calibre",
        ),
        "config_calibre",
        &text(row, "config_calibre"),
        "text",
        "",
    ));
    body.push_str(&field(
        t(
            locale,
            "Path to Kepubify E-Book Converter",
            "Lokasi Konverter E-Book Kepubify",
        ),
        "config_kepubifypath",
        &text(row, "config_kepubifypath"),
        "text",
        "",
    ));
    body.push_str(&field(
        t(locale, "Location of Unrar binary", "Lokasi biner Unrar"),
        "config_rarfile_location",
        &text(row, "config_rarfile_location"),
        "text",
        "",
    ));
    body.push_str("</fieldset>\n");
    body.push_str(&format!(
        "<fieldset><legend>{}</legend>\n",
        e(t(locale, "Security Settings", "Pengaturan Keamanan"))
    ));
    body.push_str(&checkbox(
        t(
            locale,
            "Limit failed login attempts",
            "Batasi percobaan login gagal",
        ),
        "config_ratelimiter",
        flag(row, "config_ratelimiter"),
    ));
    body.push_str(&field(
        t(
            locale,
            "Configure Backend for Limiter",
            "Konfigurasi Backend untuk Limiter",
        ),
        "config_limiter_uri",
        &text(row, "config_limiter_uri"),
        "text",
        "",
    ));
    body.push_str(&field(
        t(
            locale,
            "Options for Limiter Backend",
            "Opsi Backend untuk Limiter",
        ),
        "config_limiter_options",
        &text(row, "config_limiter_options"),
        "text",
        "",
    ));
    body.push_str(&checkbox(
        t(
            locale,
            "Check if file extensions matches file content on upload",
            "Periksa kecocokan ekstensi berkas dengan isinya saat unggah",
        ),
        "config_check_extensions",
        flag(row, "config_check_extensions"),
    ));
    body.push_str(&select(
        t(locale, "Session protection", "Perlindungan sesi"),
        "config_session",
        option(
            "0",
            t(locale, "Basic", "Dasar"),
            number(row, "config_session") == 0,
        ) + &option(
            "1",
            t(locale, "Strong", "Kuat"),
            number(row, "config_session") == 1,
        ),
    ));
    body.push_str(&checkbox(
        t(
            locale,
            "User Password policy",
            "Kebijakan kata sandi pengguna",
        ),
        "config_password_policy",
        flag(row, "config_password_policy"),
    ));
    body.push_str(&field(
        t(
            locale,
            "Minimum password length",
            "Panjang kata sandi minimum",
        ),
        "config_password_min_length",
        &number(row, "config_password_min_length").to_string(),
        "number",
        " min=\"1\" max=\"40\" required",
    ));
    for (name, en, id) in [
        ("config_password_number", "Enforce number", "Wajib angka"),
        (
            "config_password_lower",
            "Enforce lowercase characters",
            "Wajib huruf kecil",
        ),
        (
            "config_password_upper",
            "Enforce uppercase characters",
            "Wajib huruf besar",
        ),
        (
            "config_password_character",
            "Enforce characters (needed For Chinese/Japanese/Korean Characters)",
            "Wajib karakter (perlu untuk aksara CJK)",
        ),
        (
            "config_password_special",
            "Enforce special characters",
            "Wajib karakter khusus",
        ),
    ] {
        body.push_str(&checkbox(t(locale, en, id), name, flag(row, name)));
    }
    body.push_str("</fieldset>\n");
    body.push_str(&format!(
        "<div class=\"plain-actions\"><button type=\"submit\">{save}</button>\
         <a class=\"button\" href=\"/admin/view\">{cancel}</a></div>\n</form>\n",
        save = e(t(locale, "Save", "Simpan")),
        cancel = e(t(locale, "Cancel", "Batal")),
    ));
    body
}

async fn show(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let admin = match require_admin(&state, &headers, "/admin/config", FORBIDDEN).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let app_db = state.app_db.clone();
    let row = match blocking(move || load(&app_db)).await {
        Ok(row) => row,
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
                    &error.to_string(),
                    Some(("/admin/view", t(admin.locale, "Admin", "Admin"))),
                ),
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    };
    let csrf = crate::admin::csrf_value(&admin, &headers);
    let notice = match (query.get("error"), query.get("done"), query.get("restart")) {
        (Some(error), _, _) => Some((error.as_str(), true)),
        (_, _, Some(_)) => Some((
            t(
                admin.locale,
                "Configuration saved. Restart the container so the port and log settings take effect.",
                "Konfigurasi disimpan. Mulai ulang kontainer agar pengaturan port dan log berlaku.",
            ),
            false,
        )),
        (_, Some(_), _) => Some((
            t(
                admin.locale,
                "Calibre-Web configuration updated",
                "Konfigurasi Calibre-Web diperbarui",
            ),
            false,
        )),
        (None, None, None) => None,
    };
    let body = page_body(&admin, &csrf, &row, notice);
    let page = auth_page::layout(
        &admin.settings.title,
        admin.locale,
        t(admin.locale, "Basic Configuration", "Konfigurasi Dasar"),
        &body,
        None,
        Some(&admin.name),
    );
    html(page, StatusCode::OK)
}

/// The raw value of a field, or `None` when the form does not carry it.
fn raw<'a>(form: &'a [(String, String)], name: &str) -> Option<&'a str> {
    form.iter()
        .rev()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

fn string(form: &[(String, String)], name: &str) -> Option<String> {
    raw(form, name).map(|value| crate::filename::strip_whitespaces(value).to_owned())
}

fn checked(form: &[(String, String)], name: &str) -> bool {
    raw(form, name).is_some_and(|value| value == "on" || value == "1")
}

fn integer(form: &[(String, String)], name: &str, default: i64) -> Result<i64, String> {
    match raw(form, name) {
        None => Ok(default),
        Some(value) => value
            .trim()
            .parse::<i64>()
            .map_err(|_| format!("{name} must be a number")),
    }
}

/// `helper.uniq([x.strip().lower() for x in value.split(",")])`.
fn formats(value: &str) -> String {
    let mut seen: Vec<String> = Vec::new();
    for part in value.split(',') {
        let part = part.trim().to_lowercase();
        if !seen.contains(&part) {
            seen.push(part);
        }
    }
    seen.join(",")
}

struct Update {
    column: &'static str,
    value: String,
}

async fn save(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    let admin = match require_admin(&state, &headers, "/admin/config", FORBIDDEN).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let form = parse_form(&String::from_utf8_lossy(&body));
    let secret = state.secret(&admin.settings);
    if !csrf_ok(&state, &headers, &form, &secret, now()).await {
        return redirect_303("/admin/config?error=csrf");
    }
    let locale = admin.locale;
    let fail = |message: String| {
        let encoded: String = form_urlencoded::byte_serialize(message.as_bytes()).collect();
        redirect_303(&format!("/admin/config?error={encoded}"))
    };
    let app_db = state.app_db.clone();
    let stored = match blocking({
        let app_db = app_db.clone();
        move || load(&app_db)
    })
    .await
    {
        Ok(row) => row,
        Err(error) => return fail(error.to_string()),
    };
    let mut updates: Vec<Update> = Vec::new();
    let mut restart = false;
    let mut check = |name: &'static str, value: String| -> bool {
        // A NULL column reads back as "" and means 0 for a flag or number: it has not moved when the form says "0".
        let was = stored.get(name).map(String::as_str).unwrap_or("");
        let moved = !(was == value || (was.is_empty() && value == "0"));
        updates.push(Update {
            column: name,
            value,
        });
        moved
    };
    // Server
    let port = match integer(&form, "config_port", number(&stored, "config_port")) {
        Ok(port) if (1..=65535).contains(&port) => port,
        _ => return fail(t(locale, "Invalid Server Port", "Port server tidak valid").to_owned()),
    };
    restart |= check("config_port", port.to_string());
    let certfile = string(&form, "config_certfile").unwrap_or_default();
    if !certfile.is_empty() && !Path::new(&certfile).is_file() {
        return fail(
            t(
                locale,
                "Certfile Location is not Valid, Please Enter Correct Path",
                "Lokasi certfile tidak valid, masukkan lokasi yang benar",
            )
            .to_owned(),
        );
    }
    restart |= check("config_certfile", certfile);
    let keyfile = string(&form, "config_keyfile").unwrap_or_default();
    if !keyfile.is_empty() && !Path::new(&keyfile).is_file() {
        return fail(
            t(
                locale,
                "Keyfile Location is not Valid, Please Enter Correct Path",
                "Lokasi keyfile tidak valid, masukkan lokasi yang benar",
            )
            .to_owned(),
        );
    }
    restart |= check("config_keyfile", keyfile);
    let channel = integer(
        &form,
        "config_updatechannel",
        number(&stored, "config_updatechannel"),
    )
    .unwrap_or(0);
    if channel != 0 && channel != 2 {
        return fail(
            t(
                locale,
                "Invalid Update Channel",
                "Kanal pembaruan tidak valid",
            )
            .to_owned(),
        );
    }
    check("config_updatechannel", channel.to_string());
    check(
        "config_trustedhosts",
        string(&form, "config_trustedhosts").unwrap_or_default(),
    );
    // Logfile
    let level = integer(
        &form,
        "config_log_level",
        number(&stored, "config_log_level").max(20),
    )
    .unwrap_or(20);
    if ![10, 20, 30, 40].contains(&level) {
        return fail(t(locale, "Invalid Log Level", "Level log tidak valid").to_owned());
    }
    restart |= check("config_log_level", level.to_string());
    let logfile = string(&form, "config_logfile").unwrap_or_default();
    if !valid_logfile(&logfile) {
        return fail(
            t(
                locale,
                "Logfile Location is not Valid, Please Enter Correct Path",
                "Lokasi berkas log tidak valid, masukkan lokasi yang benar",
            )
            .to_owned(),
        );
    }
    restart |= check("config_logfile", logfile);
    restart |= check(
        "config_access_log",
        i64::from(checked(&form, "config_access_log")).to_string(),
    );
    let access_logfile = string(&form, "config_access_logfile").unwrap_or_default();
    if !valid_logfile(&access_logfile) {
        return fail(
            t(
                locale,
                "Access Logfile Location is not Valid, Please Enter Correct Path",
                "Lokasi berkas log akses tidak valid, masukkan lokasi yang benar",
            )
            .to_owned(),
        );
    }
    restart |= check("config_access_logfile", access_logfile);
    // Features
    check(
        "config_unicode_filename",
        i64::from(checked(&form, "config_unicode_filename")).to_string(),
    );
    check(
        "config_embed_metadata",
        i64::from(checked(&form, "config_embed_metadata")).to_string(),
    );
    check(
        "config_uploading",
        i64::from(checked(&form, "config_uploading")).to_string(),
    );
    check(
        "config_upload_formats",
        formats(&string(&form, "config_upload_formats").unwrap_or_default()),
    );
    check(
        "config_anonbrowse",
        i64::from(checked(&form, "config_anonbrowse")).to_string(),
    );
    check(
        "config_public_reg",
        i64::from(checked(&form, "config_public_reg")).to_string(),
    );
    check(
        "config_register_email",
        i64::from(checked(&form, "config_register_email")).to_string(),
    );
    let remote_login = checked(&form, "config_remote_login");
    check("config_remote_login", i64::from(remote_login).to_string());
    restart |= check(
        "config_kobo_sync",
        i64::from(checked(&form, "config_kobo_sync")).to_string(),
    );
    check(
        "config_kobo_proxy",
        i64::from(checked(&form, "config_kobo_proxy")).to_string(),
    );
    let external = match integer(
        &form,
        "config_external_port",
        number(&stored, "config_external_port"),
    ) {
        Ok(port) if (1..=65535).contains(&port) => port,
        _ => {
            return fail(
                t(
                    locale,
                    "Invalid External Port",
                    "Port eksternal tidak valid",
                )
                .to_owned(),
            );
        }
    };
    check("config_external_port", external.to_string());
    check(
        "config_use_goodreads",
        i64::from(checked(&form, "config_use_goodreads")).to_string(),
    );
    check(
        "config_goodreads_api_key",
        string(&form, "config_goodreads_api_key").unwrap_or_default(),
    );
    check(
        "config_googlebooks_api_key",
        string(&form, "config_googlebooks_api_key").unwrap_or_default(),
    );
    check(
        "config_allow_reverse_proxy_header_login",
        i64::from(checked(&form, "config_allow_reverse_proxy_header_login")).to_string(),
    );
    check(
        "config_reverse_proxy_login_header_name",
        string(&form, "config_reverse_proxy_login_header_name").unwrap_or_default(),
    );
    // The login type is not this page's to change yet.
    if let Some(requested) = integer(
        &form,
        "config_login_type",
        number(&stored, "config_login_type"),
    )
    .ok()
    .filter(|value| *value != number(&stored, "config_login_type"))
    {
        let _ = requested;
        return fail(
            t(
                locale,
                "LDAP and OAuth sign-in are configured on the Flask page; the login type cannot be changed here.",
                "Login LDAP dan OAuth diatur di halaman Flask; jenis login tidak dapat diubah di sini.",
            )
            .to_owned(),
        );
    }
    // Binaries
    let binaries = string(&form, "config_binariesdir").unwrap_or_default();
    if !valid_calibre_dir(&binaries) {
        return fail(
            t(
                locale,
                "Could not find the specified directory",
                "Tidak dapat menemukan direktori tersebut",
            )
            .to_owned(),
        );
    }
    check("config_binariesdir", binaries);
    check(
        "config_calibre",
        string(&form, "config_calibre").unwrap_or_default(),
    );
    let kepubify = string(&form, "config_kepubifypath").unwrap_or_default();
    if !kepubify.is_empty() && !Path::new(&kepubify).is_file() {
        return fail(
            t(
                locale,
                "Kepubify Path is not Valid",
                "Lokasi kepubify tidak valid",
            )
            .to_owned(),
        );
    }
    check("config_kepubifypath", kepubify);
    let rar = string(&form, "config_rarfile_location").unwrap_or_default();
    if !rar.is_empty() && !Path::new(&rar).exists() {
        return fail(
            t(
                locale,
                "UnRar binary file not found",
                "Biner UnRar tidak ditemukan",
            )
            .to_owned(),
        );
    }
    check("config_rarfile_location", rar);
    // Security
    restart |= check(
        "config_ratelimiter",
        i64::from(checked(&form, "config_ratelimiter")).to_string(),
    );
    restart |= check(
        "config_limiter_uri",
        string(&form, "config_limiter_uri").unwrap_or_default(),
    );
    restart |= check(
        "config_limiter_options",
        string(&form, "config_limiter_options").unwrap_or_default(),
    );
    check(
        "config_check_extensions",
        i64::from(checked(&form, "config_check_extensions")).to_string(),
    );
    let session = integer(&form, "config_session", number(&stored, "config_session")).unwrap_or(0);
    if session != 0 && session != 1 {
        return fail(
            t(
                locale,
                "Invalid Session Protection",
                "Perlindungan sesi tidak valid",
            )
            .to_owned(),
        );
    }
    restart |= check("config_session", session.to_string());
    check(
        "config_password_policy",
        i64::from(checked(&form, "config_password_policy")).to_string(),
    );
    let length = integer(
        &form,
        "config_password_min_length",
        number(&stored, "config_password_min_length").max(8),
    )
    .unwrap_or(0);
    if !(1..=40).contains(&length) {
        return fail(
            t(
                locale,
                "Password length has to be between 1 and 40",
                "Panjang kata sandi harus antara 1 dan 40",
            )
            .to_owned(),
        );
    }
    check("config_password_min_length", length.to_string());
    for name in [
        "config_password_number",
        "config_password_lower",
        "config_password_upper",
        "config_password_character",
        "config_password_special",
    ] {
        check(name, i64::from(checked(&form, name)).to_string());
    }
    let (user, ip) = (admin.id, client_ip(&headers));
    let outcome = blocking(move || {
        let mut conn = authdb::open(&app_db).map_err(|error| error.to_string())?;
        let tx = conn.transaction().map_err(|error| error.to_string())?;
        for update in &updates {
            tx.execute(
                &format!(
                    "UPDATE settings SET {} = ?1 WHERE id = (SELECT id FROM settings LIMIT 1)",
                    update.column
                ),
                [&update.value],
            )
            .map_err(|error| error.to_string())?;
        }
        if !remote_login {
            // Flask deletes the pending magic-link tokens when remote login is switched off.
            tx.execute("DELETE FROM remote_auth_token WHERE token_type = 0", [])
                .map_err(|error| error.to_string())?;
        }
        authdb::touch_external(&tx).map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())?;
        authdb::audit_resource(
            &app_db,
            user,
            "edit",
            "config",
            Some("basic"),
            "Basic configuration updated",
            &ip,
        );
        Ok::<_, String>(())
    })
    .await;
    match outcome {
        Ok(()) if restart => redirect_303("/admin/config?restart=1"),
        Ok(()) => redirect_303("/admin/config?done=1"),
        Err(message) => fail(message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_are_lower_cased_and_deduplicated() {
        assert_eq!(formats("EPUB, pdf ,epub"), "epub,pdf");
        assert_eq!(formats(""), "");
    }

    #[test]
    fn logfile_paths_follow_flasks_check() {
        assert!(valid_logfile("/dev/stdout"));
        assert!(valid_logfile(""));
        assert!(!valid_logfile("/tmp"));
        assert!(valid_logfile("calibre-web.log"));
        assert!(!valid_logfile("/definitely/not/here/x.log"));
    }

    #[test]
    fn a_calibre_directory_needs_the_supported_executables() {
        let dir = tempfile::TempDir::new().unwrap();
        assert!(!valid_calibre_dir(dir.path().to_str().unwrap()));
        for binary in CALIBRE_BINARIES {
            let path = dir.path().join(binary);
            std::fs::write(&path, b"#!/bin/sh\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        assert!(valid_calibre_dir(dir.path().to_str().unwrap()));
        assert!(valid_calibre_dir(""));
    }
}
