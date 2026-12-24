//! `/admin/user/<id>`, `/admin/user/new`, `/admin/resetpassword/<id>` and the restriction forms: a port of
//! `edit_user`, `new_user`, `_handle_edit_user`, `_handle_new_user`, `_delete_user` and `reset_user_password` in
//! `cps/admin.py`. Server-rendered forms that POST and redirect; no script. Flask's `flash()` has no counterpart (Rust
//! does not write the session cookie), so a result travels in the redirect's query string and is shown once.
//!
//! What changed on purpose, and why:
//! - the restriction lists are forms (one per row, one to add) instead of a `fetch` loop; the form names the list and
//!   the index, so nothing infers it from an `a0`/`d1` id and "Remove" works (Flask's plain editor never sent the
//!   `submit_allow`/`submit_deny` field `delete_restriction` requires, so removing did nothing);
//! - an account's own tags are edited here only; the new-account template lists stay with the UI-config page;
//! - the password mail is sent by `mailer` (SMTP, same text); the Gmail transport is not, and says so.

use crate::admin::{Admin, csrf_value, require_admin};
use crate::download::escape_html as e;
use crate::restrictions;
use crate::twofa::{client_ip, csrf_ok, now, page, parse_form, redirect};
use crate::userrules::{self, DETAIL_RANDOM, ROLE_ANONYMOUS, ROLE_FIELDS, SIDEBAR};
use crate::users_db::{self, Column, EditorSettings, NewUser, Update, User};
use crate::{AppState, auth_page, authdb, mailer, password};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use std::collections::HashMap;
use std::sync::Arc;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/admin/user/new", get(new_form).post(new_save))
        .route("/admin/user/{id}", get(edit_form).post(edit_save))
        .route("/admin/user/{id}/restrictions", post(restriction_save))
        .route("/admin/resetpassword/{id}", post(reset_password))
}

const FORBIDDEN: (&str, &str) = (
    "Only administrators can manage users.",
    "Hanya administrator yang dapat mengelola pengguna.",
);

fn t(locale: &str, en: &'static str, id: &'static str) -> &'static str {
    if locale.starts_with("en") { en } else { id }
}

/// Run a blocking database job.
async fn blocking<T: Send + 'static>(job: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(job).await.expect("db task")
}

fn render(admin: &Admin, title: &str, body: &str) -> String {
    auth_page::layout(
        &admin.settings.title,
        admin.locale,
        title,
        body,
        None,
        Some(&admin.name),
    )
}

fn redirect_302(location: &str) -> Response {
    let mut response = redirect(location, None);
    *response.status_mut() = StatusCode::FOUND;
    response
}

fn notice(admin: &Admin, code: &str, message: &str, status: StatusCode) -> Response {
    page(
        auth_page::notice_page(
            &admin.settings.title,
            admin.locale,
            code,
            message,
            Some(("/admin/view", t(admin.locale, "Admin", "Admin"))),
        ),
        status,
    )
}

fn csrf_failed(admin: &Admin) -> Response {
    notice(
        admin,
        "400",
        t(
            admin.locale,
            "The form expired. Reload the page and try again.",
            "Formulir kedaluwarsa. Muat ulang halaman dan coba lagi.",
        ),
        StatusCode::BAD_REQUEST,
    )
}

fn not_found(admin: &Admin) -> Response {
    notice(
        admin,
        "404",
        t(admin.locale, "User not found.", "Pengguna tidak ditemukan."),
        StatusCode::NOT_FOUND,
    )
}

/// `form[name]`, last value wins, as `request.form.to_dict()` keeps the first but a browser sends one.
fn value<'a>(form: &'a [(String, String)], name: &str) -> Option<&'a str> {
    crate::twofa::field(form, name)
}

fn has(form: &[(String, String)], name: &str) -> bool {
    form.iter().any(|(key, _)| key == name)
}

/// Why a save was refused: the message shown above the form (English; the page translates the common ones).
#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    Message(&'static str),
    Text(String),
}

fn refuse(text: &'static str) -> Refusal {
    Refusal::Message(text)
}

// --- the page --------------------------------------------------------------------------------------------------------

/// `<app dir>/translations`: the directory the `.mo` catalogs live in, a sibling of `static/`.
fn translations(state: &AppState) -> std::path::PathBuf {
    state.assets_directory.join("translations")
}

/// What the editor shows.
struct View<'a> {
    user: &'a User,
    is_new: bool,
    settings: &'a EditorSettings,
    /// Locales the app ships catalogs for, `(code, display name)`.
    locales: &'a [(String, String)],
    /// Language codes of the library plus their names in the viewer's locale.
    languages: &'a [(String, String)],
    error: Option<String>,
    note: Option<&'static str>,
    csrf: &'a str,
    admin_id: i64,
}

fn checked(on: bool) -> &'static str {
    if on { " checked" } else { "" }
}

fn selected(on: bool) -> &'static str {
    if on { " selected" } else { "" }
}

fn labels_html(admin: &Admin, labels: &crate::opds::Labels, view: &View<'_>) -> String {
    let l = |msgid: &'static str| e(labels.get(msgid));
    let user = view.user;
    let anonymous = userrules::has_flag(user.role, ROLE_ANONYMOUS);
    let guest = user.name == "Guest";
    let mut out = String::new();
    // Account
    out.push_str("<div>\n");
    if view.is_new || (!guest) {
        out.push_str(&format!(
            "<label for=\"name\">{}</label><input id=\"name\" name=\"name\" value=\"{}\" autocomplete=\"off\" required>\n",
            l("Username"),
            e(&user.name)
        ));
    }
    out.push_str(&format!(
        "<label for=\"email\">{}</label><input id=\"email\" name=\"email\" type=\"email\" value=\"{}\" autocomplete=\"off\">\n",
        l("Email"),
        e(&user.email)
    ));
    if !anonymous {
        let hint = if view.is_new {
            String::new()
        } else {
            format!(
                " <span class=\"plain-muted\">({})</span>",
                e(t(
                    admin.locale,
                    "leave blank to keep the current password",
                    "kosongkan untuk mempertahankan kata sandi"
                ))
            )
        };
        if !view.is_new && view.settings.mail_configured && !user.email.is_empty() {
            out.push_str(&format!(
                "<button type=\"submit\" formaction=\"/admin/resetpassword/{}\" formmethod=\"post\" id=\"resend_password\">{}</button>\n",
                user.id,
                l("Reset user Password")
            ));
        }
        out.push_str(&format!(
            "<label for=\"password\">{}{}</label><input id=\"password\" name=\"password\" type=\"password\" autocomplete=\"new-password\">\n",
            l("Password"),
            hint
        ));
    }
    out.push_str(&format!(
        "<label for=\"kindle_mail\">{}</label><input id=\"kindle_mail\" name=\"kindle_mail\" value=\"{}\">\n",
        e(t(
            admin.locale,
            "Send to eReader Email Address. Use comma to separate emails for multiple eReaders",
            "Alamat email eReader untuk kirim buku. Pisahkan dengan koma untuk beberapa eReader"
        )),
        e(&user.kindle_mail)
    ));
    if !anonymous {
        out.push_str(&format!(
            "<label for=\"locale\">{}</label><select name=\"locale\" id=\"locale\">",
            l("Language")
        ));
        for (code, name) in view.locales {
            out.push_str(&format!(
                "<option value=\"{}\"{}>{}</option>",
                e(code),
                selected(*code == user.locale),
                e(name)
            ));
        }
        out.push_str("</select>\n");
    }
    out.push_str(&format!(
        "<label for=\"default_language\">{}</label><select name=\"default_language\" id=\"default_language\"><option value=\"all\"{}>{}</option>",
        l("Language of Books"),
        selected(user.default_language == "all"),
        l("Show All")
    ));
    for (code, name) in view.languages {
        out.push_str(&format!(
            "<option value=\"{}\"{}>{}</option>",
            e(code),
            selected(*code == user.default_language),
            e(name)
        ));
    }
    out.push_str("</select>\n</div>\n");
    out
}

fn sections_html(admin: &Admin, labels: &crate::opds::Labels, view: &View<'_>) -> String {
    let l = |msgid: &'static str| e(labels.get(msgid));
    let user = view.user;
    let anonymous = userrules::has_flag(user.role, ROLE_ANONYMOUS);
    let mut out = String::from("<div>\n");
    out.push_str(&format!(
        "<fieldset class=\"plain-section\"><legend>{}</legend>\n",
        e(t(admin.locale, "Visible sections", "Bagian yang terlihat"))
    ));
    for (bit, msgid) in SIDEBAR {
        // "Downloaded" and "Archived" are per-account lists; an anonymous account has no such list (`config_show`).
        let own_only = matches!(bit, 0x10000 | 0x8000 | 0x100);
        if anonymous && own_only {
            continue;
        }
        out.push_str(&format!(
            "<label class=\"plain-inline\"><input type=\"checkbox\" name=\"show_{bit}\"{}> {}</label>\n",
            checked(userrules::has_flag(user.sidebar_view, bit)),
            e(labels.text(msgid))
        ));
    }
    out.push_str(&format!(
        "<label class=\"plain-inline\"><input type=\"checkbox\" name=\"Show_detail_random\"{}> {}</label>\n</fieldset>\n",
        checked(userrules::has_flag(user.sidebar_view, DETAIL_RANDOM)),
        l("Show Random Books in Detail View")
    ));
    out.push_str(&format!(
        "<fieldset class=\"plain-section\"><legend>{}</legend>\n",
        e(t(admin.locale, "Permissions", "Izin"))
    ));
    let role_label = |name: &str| -> &'static str {
        match name {
            "admin_role" => "Admin User",
            "download_role" => "Allow Downloads",
            "viewer_role" => "Allow eBook Viewer",
            "upload_role" => "Allow Uploads",
            "edit_role" => "Allow Edit",
            "delete_role" => "Allow Delete Books",
            "passwd_role" => "Allow Changing Password",
            _ => "Allow Editing Public Shelves",
        }
    };
    for (name, bit) in ROLE_FIELDS {
        // Anonymous accounts cannot be admins, change passwords or edit shelves; uploads need the library option.
        if anonymous && matches!(name, "admin_role" | "passwd_role" | "edit_shelf_role") {
            continue;
        }
        if name == "upload_role" && !view.settings.uploading {
            continue;
        }
        out.push_str(&format!(
            "<label class=\"plain-inline\"><input type=\"checkbox\" name=\"{name}\"{}> {}</label>\n",
            checked(userrules::has_flag(user.role, bit)),
            e(labels.text(role_label(name)))
        ));
    }
    out.push_str("</fieldset>\n");
    if view.settings.kobo_sync && !anonymous {
        out.push_str(&format!(
            "<label class=\"plain-inline\"><input type=\"checkbox\" name=\"kobo_only_shelves_sync\"{}> {}</label>\n",
            checked(user.kobo_only_shelves_sync),
            l("Sync only books in selected shelves with Kobo")
        ));
    }
    out.push_str("</div>\n");
    out
}

/// One list of one kind: what `restriction_block` renders.
struct Block<'a> {
    /// `tags` or `columns`: the form field that names the list.
    kind: &'a str,
    heading: &'a str,
    allowed: &'a str,
    denied: &'a str,
}

/// One list of one kind: its rows (each its own form) and the form that adds a value.
fn restriction_block(
    admin: &Admin,
    labels: &crate::opds::Labels,
    user: &User,
    csrf: &str,
    block: &Block<'_>,
) -> String {
    let (kind, heading, allowed, denied) = (block.kind, block.heading, block.allowed, block.denied);
    let mut out = String::new();
    for (side, value, label) in [
        ("allow", allowed, labels.text("Allow")),
        ("deny", denied, labels.text("Deny")),
    ] {
        out.push_str(&format!(
            "<section class=\"plain-section\"><h3>{} · {}</h3>\n",
            e(heading),
            e(label)
        ));
        let items = restrictions::list(Some(value));
        for (index, element) in restrictions::shown(&items) {
            let hidden = format!(
                "<input type=\"hidden\" name=\"csrf_token\" value=\"{csrf}\"><input type=\"hidden\" name=\"kind\" value=\"{kind}\"><input type=\"hidden\" name=\"side\" value=\"{side}\"><input type=\"hidden\" name=\"index\" value=\"{index}\">"
            );
            out.push_str(&format!(
                "<form class=\"restriction-row\" method=\"post\" action=\"/admin/user/{id}/restrictions\">{hidden}<input name=\"element\" value=\"{value}\" required aria-label=\"{aria}\"><button type=\"submit\" name=\"op\" value=\"save\">{save}</button><button type=\"submit\" name=\"op\" value=\"remove\">{remove}</button></form>\n",
                id = user.id,
                value = e(element),
                aria = e(t(admin.locale, "Restriction value", "Nilai batasan")),
                save = e(labels.text("Save")),
                remove = e(labels.text("Remove")),
            ));
        }
        if items.iter().all(String::is_empty) {
            out.push_str(&format!(
                "<p class=\"plain-muted\">{}</p>\n",
                e(t(admin.locale, "No restrictions.", "Tidak ada batasan."))
            ));
        }
        out.push_str(&format!(
            "<form class=\"restriction-add\" method=\"post\" action=\"/admin/user/{id}/restrictions\"><input type=\"hidden\" name=\"csrf_token\" value=\"{csrf}\"><input type=\"hidden\" name=\"kind\" value=\"{kind}\"><input type=\"hidden\" name=\"side\" value=\"{side}\"><label>{add}<input name=\"element\" required></label><button type=\"submit\" name=\"op\" value=\"add\">{button}</button></form>\n</section>\n",
            id = user.id,
            add = e(labels.text("Add View Restriction")),
            button = e(labels.text("Add")),
        ));
    }
    out
}

/// `get_available_locale()`: English plus the shipped catalogs, sorted by display name like Babel's
/// `list_translations`, with the template's `|capitalize` (first letter up, the rest down).
const LOCALES: [(&str, &str); 29] = [
    ("ar", "العربية"),
    ("cs", "čeština"),
    ("de", "Deutsch"),
    ("el", "Ελληνικά"),
    ("en", "English"),
    ("es", "español"),
    ("fi", "suomi"),
    ("fr", "français"),
    ("gl", "galego"),
    ("hu", "magyar"),
    ("id", "Indonesia"),
    ("it", "italiano"),
    ("ja", "日本語"),
    ("km", "ខ្មែរ"),
    ("ko", "한국어"),
    ("nl", "Nederlands"),
    ("no", "norsk"),
    ("pl", "polski"),
    ("pt", "português"),
    ("pt_BR", "português (Brasil)"),
    ("ru", "русский"),
    ("sk", "slovenčina"),
    ("sl", "slovenščina"),
    ("sv", "svenska"),
    ("tr", "Türkçe"),
    ("uk", "українська"),
    ("vi", "Tiếng Việt"),
    ("zh_Hans_CN", "中文 (简体, 中国)"),
    ("zh_Hant_TW", "中文 (繁體, 台灣)"),
];

fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase()
    })
}

pub(crate) fn locale_options() -> Vec<(String, String)> {
    let mut list: Vec<(String, String)> = LOCALES
        .iter()
        .map(|(code, name)| ((*code).to_owned(), capitalize(name)))
        .collect();
    list.sort_by_key(|(_, name)| name.to_lowercase());
    list
}

/// The languages the library has books in (`speaking_language`), named in `locale` and sorted by name.
pub(crate) fn library_languages(
    settings: &crate::settings::Settings,
    locale: &str,
) -> Vec<(String, String)> {
    let Ok(conn) = crate::settings::open_read_only(&settings.metadata_db()) else {
        return Vec::new();
    };
    let Ok(mut statement) = conn.prepare(
        "SELECT DISTINCT g.lang_code FROM languages g JOIN books_languages_link l ON l.lang_code = g.id \
         JOIN books b ON b.id = l.book",
    ) else {
        return Vec::new();
    };
    let codes: Vec<String> = statement
        .query_map([], |row| row.get::<_, String>(0))
        .map(|rows| rows.filter_map(Result::ok).collect())
        .unwrap_or_default();
    let names = crate::suggest::names_for(locale);
    let mut out: Vec<(String, String)> = codes
        .into_iter()
        .map(|code| {
            let name = names
                .iter()
                .find(|(known, _)| *known == code)
                .map_or_else(|| code.clone(), |(_, name)| (*name).to_owned());
            (code, name)
        })
        .collect();
    out.sort_by(|a, b| a.1.cmp(&b.1));
    out
}

fn message_html(view: &View<'_>) -> String {
    let mut out = String::new();
    if let Some(error) = &view.error {
        out.push_str(&format!(
            "<div class=\"flash flash-error\" role=\"alert\">{}</div>\n",
            e(error)
        ));
    }
    if let Some(note) = view.note {
        out.push_str(&format!(
            "<div class=\"flash flash-success\" role=\"status\">{}</div>\n",
            e(note)
        ));
    }
    out
}

fn editor_page(state: &AppState, admin: &Admin, view: &View<'_>) -> String {
    let labels = crate::opds::Labels::for_locale(&translations(state), admin.locale);
    let user = view.user;
    let anonymous = userrules::has_flag(user.role, ROLE_ANONYMOUS);
    let title = if view.is_new {
        labels.text("Add New User").to_owned()
    } else {
        t(admin.locale, "Edit User ", "Edit pengguna ").to_owned() + &user.name
    };
    let mut body = format!(
        "<h1 class=\"plain-title\">{}</h1>\n{}",
        e(&title),
        message_html(view)
    );
    let action = if view.is_new {
        "/admin/user/new".to_owned()
    } else {
        format!("/admin/user/{}", user.id)
    };
    body.push_str(&format!(
        "<form method=\"post\" action=\"{action}\" autocomplete=\"off\" class=\"plain-section\">\n<input type=\"hidden\" name=\"csrf_token\" value=\"{}\">\n<div class=\"plain-grid\">\n",
        e(view.csrf)
    ));
    body.push_str(&labels_html(admin, &labels, view));
    body.push_str(&sections_html(admin, &labels, view));
    body.push_str("</div>\n<div class=\"plain-actions\">");
    body.push_str(&format!(
        "<button type=\"submit\" id=\"user_submit\">{}</button><a class=\"button\" id=\"back\" href=\"/admin/view\">{}</a>",
        e(labels.text("Save")),
        e(labels.text("Cancel"))
    ));
    if !view.is_new && !anonymous {
        body.push_str(&format!(
            "<button class=\"plain-danger\" type=\"submit\" name=\"delete\" value=\"1\" onclick=\"return confirm('{}?')\">{}</button>",
            e(labels.text("Delete User")),
            e(labels.text("Delete User"))
        ));
    }
    body.push_str("</div>\n</form>\n");
    if !view.is_new {
        body.push_str(&format!(
            "<section class=\"plain-section\"><h2>{}</h2><p class=\"plain-muted\">{}</p><div class=\"plain-grid\">\n",
            e(t(admin.locale, "View Restrictions", "Batasan Tampilan")),
            e(t(
                admin.locale,
                "Manage tags and custom-column values this user may or may not see.",
                "Atur tag dan nilai kolom kustom yang boleh atau tidak boleh dilihat pengguna ini."
            ))
        ));
        body.push_str(&restriction_block(
            admin,
            &labels,
            user,
            view.csrf,
            &Block {
                kind: "tags",
                heading: labels.text("Tags"),
                allowed: &user.allowed_tags,
                denied: &user.denied_tags,
            },
        ));
        body.push_str(&restriction_block(
            admin,
            &labels,
            user,
            view.csrf,
            &Block {
                kind: "columns",
                heading: t(admin.locale, "Custom Column Values", "Nilai Kolom Kustom"),
                allowed: &user.allowed_column_value,
                denied: &user.denied_column_value,
            },
        ));
        body.push_str("</div></section>\n");
    }
    let _ = view.admin_id;
    render(admin, &title, &body)
}

// --- handlers --------------------------------------------------------------------------------------------------------

async fn gate(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    next: &str,
) -> Result<Admin, Box<Response>> {
    require_admin(state, headers, next, FORBIDDEN).await
}

fn note_for(query: &HashMap<String, String>) -> Option<&'static str> {
    match query.get("done").map(String::as_str) {
        Some("saved") => Some("User updated"),
        Some("created") => Some("User created"),
        Some("restriction") => Some("Restriction saved"),
        Some("reset") => Some("Password reset and mailed"),
        _ => None,
    }
}

/// Indonesian for the notes above (the app's catalog has no entry for the last three).
fn note_text(locale: &str, note: &'static str) -> &'static str {
    match (locale.starts_with("en"), note) {
        (true, other) => other,
        (false, "User updated") => "Pengguna diperbarui",
        (false, "User created") => "Pengguna telah dibuat",
        (false, "Restriction saved") => "Batasan disimpan",
        (false, "Password reset and mailed") => "Kata sandi diatur ulang dan dikirim lewat email",
        (false, other) => other,
    }
}

/// The user a request names. Flask hides the Guest account when anonymous browsing is off, and never lists id 0.
async fn load_user(state: &Arc<AppState>, id: i64, settings: &EditorSettings) -> Option<User> {
    if id == 0 {
        return None;
    }
    let app_db = state.app_db.clone();
    let user = blocking(move || users_db::find(&app_db, id)).await.ok()??;
    (settings.anonymous_browse || user.name != "Guest").then_some(user)
}

async fn editor_settings(state: &Arc<AppState>) -> Option<EditorSettings> {
    let app_db = state.app_db.clone();
    blocking(move || users_db::editor_settings(&app_db))
        .await
        .ok()
}

async fn edit_form(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let admin = match gate(&state, &headers, &format!("/admin/user/{id}")).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let Some(settings) = editor_settings(&state).await else {
        return notice(
            &admin,
            "500",
            "Settings unavailable.",
            StatusCode::INTERNAL_SERVER_ERROR,
        );
    };
    let Some(user) = load_user(&state, id, &settings).await else {
        return not_found(&admin);
    };
    let csrf = csrf_value(&admin, &headers);
    let locales = locale_options();
    let languages = library_languages(&admin.settings, admin.locale);
    let view = View {
        user: &user,
        is_new: false,
        settings: &settings,
        locales: &locales,
        languages: &languages,
        error: query.get("error").cloned(),
        note: note_for(&query).map(|note| note_text(admin.locale, note)),
        csrf: &csrf,
        admin_id: admin.id,
    };
    page(editor_page(&state, &admin, &view), StatusCode::OK)
}

async fn new_form(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let admin = match gate(&state, &headers, "/admin/user/new").await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let Some(settings) = editor_settings(&state).await else {
        return notice(
            &admin,
            "500",
            "Settings unavailable.",
            StatusCode::INTERNAL_SERVER_ERROR,
        );
    };
    let user = User {
        role: settings.defaults.role,
        sidebar_view: settings.defaults.sidebar_view,
        locale: settings.defaults.locale.clone(),
        default_language: settings.defaults.default_language.clone(),
        ..User::default()
    };
    render_new(&state, &admin, &headers, &settings, &user, None)
}

fn render_new(
    state: &AppState,
    admin: &Admin,
    headers: &HeaderMap,
    settings: &EditorSettings,
    user: &User,
    error: Option<String>,
) -> Response {
    let csrf = csrf_value(admin, headers);
    let locales = locale_options();
    let languages = library_languages(&admin.settings, admin.locale);
    let view = View {
        user,
        is_new: true,
        settings,
        locales: &locales,
        languages: &languages,
        error,
        note: None,
        csrf: &csrf,
        admin_id: admin.id,
    };
    page(editor_page(state, admin, &view), StatusCode::OK)
}

// --- POST handlers -------------------------------------------------------------------------------------------------

fn audit(
    state: &Arc<AppState>,
    admin: &Admin,
    headers: &HeaderMap,
    action: &'static str,
    id: i64,
    details: String,
) {
    let (app_db, user_id, ip) = (state.app_db.clone(), admin.id, client_ip(headers));
    tokio::task::spawn_blocking(move || {
        authdb::audit_resource(
            &app_db,
            user_id,
            action,
            "user",
            Some(&id.to_string()),
            &details,
            &ip,
        );
    });
}

fn back(id: i64, query: &str) -> Response {
    redirect_302(&format!("/admin/user/{id}?{query}"))
}

fn error_query(text: &str) -> String {
    let encoded: String = form_urlencoded::byte_serialize(text.as_bytes()).collect();
    format!("error={encoded}")
}

/// The Flask text for a refusal, in the admin's language where the catalog has it.
fn refusal_text(state: &AppState, admin: &Admin, refusal: &Refusal) -> String {
    let labels = crate::opds::Labels::for_locale(&translations(state), admin.locale);
    match refusal {
        Refusal::Message(text) => labels.text(text).to_owned(),
        Refusal::Text(text) => text.clone(),
    }
}

async fn edit_save(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    body: Bytes,
) -> Response {
    let admin = match gate(&state, &headers, &format!("/admin/user/{id}")).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let form = parse_form(&String::from_utf8_lossy(&body));
    if !csrf_ok(&state, &headers, &form, &admin.secret, now()).await {
        return csrf_failed(&admin);
    }
    let Some(settings) = editor_settings(&state).await else {
        return notice(
            &admin,
            "500",
            "Settings unavailable.",
            StatusCode::INTERNAL_SERVER_ERROR,
        );
    };
    let Some(user) = load_user(&state, id, &settings).await else {
        return not_found(&admin);
    };
    if value(&form, "delete").is_some_and(|v| !v.is_empty()) {
        return delete_user(&state, &admin, &headers, &user).await;
    }
    // `for element in get_sidebar_config()[0]`: EVERY entry, the always-visible "recent" one included.
    let bits: Vec<i64> = std::iter::once(userrules::SIDEBAR_RECENT)
        .chain(SIDEBAR.iter().map(|(bit, _)| *bit))
        .collect();
    let (app_db, uid, email, name) = (
        state.app_db.clone(),
        user.id,
        value(&form, "email").unwrap_or(&user.email).to_owned(),
        value(&form, "name").unwrap_or(&user.name).to_owned(),
    );
    let facts = blocking(move || -> rusqlite::Result<Facts> {
        let normalized = userrules::valid_email(&email).unwrap_or_default();
        Ok(Facts {
            other_admins: users_db::other_admins(&app_db, uid)?,
            email_taken: !normalized.is_empty()
                && users_db::email_taken(&app_db, &normalized, Some(uid))?,
            name_taken: users_db::name_taken(
                &app_db,
                crate::filename::strip_whitespaces(&name),
                Some(uid),
            )?,
        })
    })
    .await;
    let Ok(facts) = facts else {
        return notice(
            &admin,
            "500",
            "Database error.",
            StatusCode::INTERNAL_SERVER_ERROR,
        );
    };
    let edit = match plan_edit(
        &user,
        &form,
        &bits,
        &facts,
        &settings.policy,
        settings.kobo_sync,
    ) {
        Ok(edit) => edit,
        Err(refusal) => return back(id, &error_query(&refusal_text(&state, &admin, &refusal))),
    };
    let hash = edit.new_password.as_deref().map(password_hash);
    let hash = match hash {
        Some(task) => Some(task.await),
        None => None,
    };
    let (app_db, edit_for_db) = (state.app_db.clone(), edit);
    let written = blocking(move || {
        users_db::update(
            &app_db,
            id,
            &Update {
                name: &edit_for_db.name,
                email: &edit_for_db.email,
                kindle_mail: &edit_for_db.kindle_mail,
                role: edit_for_db.role,
                sidebar_view: edit_for_db.sidebar_view,
                locale: &edit_for_db.locale,
                default_language: &edit_for_db.default_language,
                kobo_only_shelves_sync: edit_for_db.kobo_only_shelves_sync,
                password_hash: hash.as_deref(),
            },
        )?;
        // A changed password must invalidate every existing session of that account (cookies are validated against
        // `user_session` only, never against the password hash).
        if hash.is_some() {
            authdb::delete_sessions(&app_db, id)?;
        }
        Ok::<(), rusqlite::Error>(())
    })
    .await;
    match written {
        Ok(()) => {
            audit(
                &state,
                &admin,
                &headers,
                "edit",
                id,
                format!("Edited user: {}", user.name),
            );
            back(id, "done=saved")
        }
        Err(error) => {
            tracing::error!("user {id} not saved: {error}");
            let text = if error.to_string().contains("UNIQUE") {
                "Oops! An account already exists for this Email. or name."
            } else {
                "Oops! An unknown error occurred. Please try again later."
            };
            back(
                id,
                &error_query(&refusal_text(&state, &admin, &Refusal::Message(text))),
            )
        }
    }
}

/// scrypt is CPU-heavy (about 100 ms): never on the async workers.
fn password_hash(plain: &str) -> impl std::future::Future<Output = String> + use<> {
    let plain = plain.to_owned();
    async move { blocking(move || password::generate(&plain)).await }
}

async fn delete_user(
    state: &Arc<AppState>,
    admin: &Admin,
    headers: &HeaderMap,
    user: &User,
) -> Response {
    let (app_db, id) = (state.app_db.clone(), user.id);
    let others = blocking(move || users_db::other_admins(&app_db, id))
        .await
        .unwrap_or(0);
    let refusal = if others == 0 {
        Some("No admin user remaining, can't delete user")
    } else if user.name == "Guest" {
        Some("Can't delete Guest User")
    } else if user.name == "__anonymous__" {
        Some("Can't delete the anonymous downloads counter user")
    } else {
        None
    };
    if let Some(message) = refusal {
        return redirect_302(&format!(
            "/admin/view?{}",
            error_query(&refusal_text(state, admin, &Refusal::Message(message)))
        ));
    }
    let app_db = state.app_db.clone();
    match blocking(move || users_db::delete(&app_db, id)).await {
        Ok(()) => {
            audit(
                state,
                admin,
                headers,
                "delete",
                id,
                format!("Deleted user: {}", user.name),
            );
            redirect_302("/admin/view?done=user-deleted")
        }
        Err(error) => {
            tracing::error!("user {id} not deleted: {error}");
            redirect_302(&format!(
                "/admin/view?{}",
                error_query(&refusal_text(
                    state,
                    admin,
                    &Refusal::Message("Oops! An unknown error occurred. Please try again later.")
                ))
            ))
        }
    }
}

async fn new_save(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    let admin = match gate(&state, &headers, "/admin/user/new").await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let form = parse_form(&String::from_utf8_lossy(&body));
    if !csrf_ok(&state, &headers, &form, &admin.secret, now()).await {
        return csrf_failed(&admin);
    }
    let Some(settings) = editor_settings(&state).await else {
        return notice(
            &admin,
            "500",
            "Settings unavailable.",
            StatusCode::INTERNAL_SERVER_ERROR,
        );
    };
    // The form again, with what was typed, and the reason.
    let again = |user: &User, text: &str| {
        render_new(
            &state,
            &admin,
            &headers,
            &settings,
            user,
            Some(text.to_owned()),
        )
    };
    let mut user = User {
        name: value(&form, "name").unwrap_or("").to_owned(),
        email: value(&form, "email").unwrap_or("").to_owned(),
        kindle_mail: value(&form, "kindle_mail").unwrap_or("").to_owned(),
        default_language: value(&form, "default_language").unwrap_or("all").to_owned(),
        locale: value(&form, "locale")
            .unwrap_or(&settings.defaults.locale)
            .to_owned(),
        role: userrules::selected_roles(|name| has(&form, name)),
        kobo_only_shelves_sync: value(&form, "kobo_only_shelves_sync") == Some("on"),
        allowed_tags: settings.defaults.allowed_tags.clone(),
        denied_tags: settings.defaults.denied_tags.clone(),
        allowed_column_value: settings.defaults.allowed_column_value.clone(),
        denied_column_value: settings.defaults.denied_column_value.clone(),
        ..User::default()
    };
    user.sidebar_view = form
        .iter()
        .filter_map(|(key, _)| {
            key.strip_prefix("show_")
                .and_then(|n| n.parse::<i64>().ok())
        })
        .sum();
    // Flask tests the lowercase `show_detail_random`, which the form never sends, so the box was ignored on create.
    if value(&form, "Show_detail_random").is_some_and(|v| !v.is_empty()) {
        user.sidebar_view |= DETAIL_RANDOM;
    }
    let refuse_with =
        |message: &'static str| refusal_text(&state, &admin, &Refusal::Message(message));
    let plain = value(&form, "password").unwrap_or("").to_owned();
    if user.name.is_empty() || user.email.is_empty() || plain.is_empty() {
        return again(&user, &refuse_with("Oops! Please complete all fields."));
    }
    if !settings.policy.accepts(&plain) {
        return again(
            &user,
            &refuse_with("Password doesn't comply with password validation rules"),
        );
    }
    let email = match userrules::valid_email(&user.email) {
        Ok(email) => email,
        Err(message) => return again(&user, &refuse_with(message)),
    };
    let name = crate::filename::strip_whitespaces(&user.name).to_owned();
    let (app_db, check_email, check_name) = (state.app_db.clone(), email.clone(), name.clone());
    let taken = blocking(move || -> rusqlite::Result<(bool, bool)> {
        Ok((
            users_db::email_taken(&app_db, &check_email, None)?,
            users_db::name_taken(&app_db, &check_name, None)?,
        ))
    })
    .await;
    match taken {
        Ok((true, _)) => {
            return again(
                &user,
                &refuse_with("Found an existing account for this Email address"),
            );
        }
        Ok((_, true)) => return again(&user, &refuse_with("This username is already taken")),
        Ok(_) => {}
        Err(_) => {
            return notice(
                &admin,
                "500",
                "Database error.",
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    }
    let kindle = if user.kindle_mail.is_empty() {
        String::new()
    } else {
        match userrules::valid_email(&user.kindle_mail) {
            Ok(text) => text,
            Err(message) => return again(&user, &refuse_with(message)),
        }
    };
    if settings.public_registration {
        let (app_db, domain_email) = (state.app_db.clone(), email.clone());
        if !blocking(move || users_db::domain_allowed(&app_db, &domain_email))
            .await
            .unwrap_or(false)
        {
            return again(&user, &refuse_with("E-mail is not from valid domain"));
        }
    }
    let hash = password_hash(&plain).await;
    let (app_db, row) = (state.app_db.clone(), user.clone());
    let created = blocking(move || {
        users_db::create(
            &app_db,
            &NewUser {
                name: &name,
                email: &email,
                password_hash: &hash,
                kindle_mail: &kindle,
                role: row.role,
                sidebar_view: row.sidebar_view,
                locale: &row.locale,
                default_language: &row.default_language,
                allowed_tags: &row.allowed_tags,
                denied_tags: &row.denied_tags,
                allowed_column_value: &row.allowed_column_value,
                denied_column_value: &row.denied_column_value,
                kobo_only_shelves_sync: row.kobo_only_shelves_sync,
            },
        )
    })
    .await;
    match created {
        Ok(id) => {
            audit(
                &state,
                &admin,
                &headers,
                "create",
                id,
                format!("Created user: {}", user.name),
            );
            back(id, "done=created")
        }
        Err(error) if error.to_string().contains("UNIQUE") => again(
            &user,
            &refuse_with("Oops! An account already exists for this Email. or name."),
        ),
        Err(error) => {
            tracing::error!("user not created: {error}");
            again(
                &user,
                &refuse_with("Oops! An unknown error occurred. Please try again later."),
            )
        }
    }
}

/// `POST /admin/user/<id>/restrictions`: add, save or remove one value of one list.
async fn restriction_save(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    body: Bytes,
) -> Response {
    let admin = match gate(&state, &headers, &format!("/admin/user/{id}")).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let form = parse_form(&String::from_utf8_lossy(&body));
    if !csrf_ok(&state, &headers, &form, &admin.secret, now()).await {
        return csrf_failed(&admin);
    }
    let Some(settings) = editor_settings(&state).await else {
        return notice(
            &admin,
            "500",
            "Settings unavailable.",
            StatusCode::INTERNAL_SERVER_ERROR,
        );
    };
    let Some(user) = load_user(&state, id, &settings).await else {
        return not_found(&admin);
    };
    let column = match (value(&form, "kind"), value(&form, "side")) {
        (Some("tags"), Some("allow")) => Column::AllowedTags,
        (Some("tags"), Some("deny")) => Column::DeniedTags,
        (Some("columns"), Some("allow")) => Column::AllowedColumns,
        (Some("columns"), Some("deny")) => Column::DeniedColumns,
        _ => return back(id, &error_query("Unknown restriction list")),
    };
    let current = restrictions::list(Some(match column {
        Column::AllowedTags => &user.allowed_tags,
        Column::DeniedTags => &user.denied_tags,
        Column::AllowedColumns => &user.allowed_column_value,
        Column::DeniedColumns => &user.denied_column_value,
    }));
    let element =
        crate::filename::strip_whitespaces(value(&form, "element").unwrap_or("")).to_owned();
    let index = value(&form, "index").and_then(|v| v.parse::<usize>().ok());
    let updated = match (value(&form, "op"), index) {
        (Some("add"), _) if !element.is_empty() => Some(restrictions::add(&current, &element)),
        (Some("save"), Some(index)) if !element.is_empty() => {
            restrictions::replace_at(&current, index, &element)
        }
        (Some("remove"), Some(index)) => restrictions::remove_at(&current, index),
        _ => None,
    };
    let Some(updated) = updated else {
        return back(id, &error_query("Nothing to change"));
    };
    let (app_db, op) = (
        state.app_db.clone(),
        value(&form, "op").unwrap_or("").to_owned(),
    );
    match blocking(move || users_db::set_restriction(&app_db, id, column, &updated)).await {
        Ok(()) => {
            let action = match op.as_str() {
                "add" => "create",
                "remove" => "delete",
                _ => "edit",
            };
            let kind = value(&form, "kind").unwrap_or("");
            let side = value(&form, "side").unwrap_or("");
            audit(
                &state,
                &admin,
                &headers,
                action,
                id,
                format!("Restriction {op}: {kind}/{side} of {}", user.name),
            );
            back(id, "done=restriction")
        }
        Err(error) => {
            tracing::error!("restriction not saved: {error}");
            back(
                id,
                &error_query("Oops! An unknown error occurred. Please try again later."),
            )
        }
    }
}

/// `POST /admin/resetpassword/<id>`: a new random password, mailed to the account.
async fn reset_password(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    body: Bytes,
) -> Response {
    let admin = match gate(&state, &headers, &format!("/admin/user/{id}")).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let form = parse_form(&String::from_utf8_lossy(&body));
    if !csrf_ok(&state, &headers, &form, &admin.secret, now()).await {
        return csrf_failed(&admin);
    }
    let Some(settings) = editor_settings(&state).await else {
        return notice(
            &admin,
            "500",
            "Settings unavailable.",
            StatusCode::INTERNAL_SERVER_ERROR,
        );
    };
    let Some(user) = load_user(&state, id, &settings).await else {
        return not_found(&admin);
    };
    let fail = |text: &'static str| {
        back(
            id,
            &error_query(&refusal_text(&state, &admin, &Refusal::Message(text))),
        )
    };
    if !settings.mail_configured {
        return fail("Oops! Please configure the SMTP mail settings.");
    }
    let app_db = state.app_db.clone();
    let Ok(Some(mail)) = blocking(move || mailer::load(&app_db)).await else {
        return fail("Oops! An unknown error occurred. Please try again later.");
    };
    if mail.server_type != 0 {
        return fail("Oops! Please configure the SMTP mail settings.");
    }
    let plain =
        password::generate_random(usize::try_from(settings.password_min_length).unwrap_or(8));
    let hash = password_hash(&plain).await;
    // Mail first, write second: a message that never left must not strand the account on a password nobody knows
    // (Flask changes the password and queues the mail, so a failed delivery there locks the person out silently).
    let text = mailer::registration_text(&user.name, &plain, true);
    if let Err(error) = mailer::send(&mail, &user.email, "Get Started with Calibre-Web", text).await
    {
        tracing::error!("password mail for user {id} failed: {error}");
        return back(id, &error_query(&error));
    }
    let (app_db, uid) = (state.app_db.clone(), user.id);
    if blocking(move || {
        users_db::set_password(&app_db, uid, &hash)?;
        authdb::delete_sessions(&app_db, uid)
    })
    .await
    .is_err()
    {
        // The mail is out but the row did not change: say so, the old password still works.
        return fail("Oops! An unknown error occurred. Please try again later.");
    }
    audit(
        &state,
        &admin,
        &headers,
        "edit",
        id,
        format!("Password reset for user: {}", user.name),
    );
    back(id, "done=reset")
}

// --- saving ----------------------------------------------------------------------------------------------------------

/// What a validated edit changes.
#[derive(Debug, PartialEq, Eq)]
pub struct Edit {
    pub name: String,
    pub email: String,
    pub kindle_mail: String,
    pub role: i64,
    pub sidebar_view: i64,
    pub locale: String,
    pub default_language: String,
    pub kobo_only_shelves_sync: bool,
    pub new_password: Option<String>,
}

/// The facts a save is checked against, read once.
pub struct Facts {
    pub other_admins: i64,
    pub email_taken: bool,
    pub name_taken: bool,
}

/// `_handle_edit_user` minus the database: the checks in Flask's order, the same first failure. `form` is the posted
/// fields; `sidebar_bits` the bits the editor can show for this account (a bit not shown is left alone, like
/// `for element in sidebar`).
pub fn plan_edit(
    user: &User,
    form: &[(String, String)],
    sidebar_bits: &[i64],
    facts: &Facts,
    policy: &password::Policy,
    settings_kobo: bool,
) -> Result<Edit, Refusal> {
    if facts.other_admins == 0 && !has(form, "admin_role") {
        return Err(refuse("No admin user remaining, can't remove admin role"));
    }
    let mut sidebar = user.sidebar_view;
    for bit in sidebar_bits {
        let want = has(form, &format!("show_{bit}"));
        if want {
            sidebar |= bit;
        } else {
            sidebar &= !bit;
        }
    }
    if has(form, "Show_detail_random")
        && value(form, "Show_detail_random").is_some_and(|v| !v.is_empty())
    {
        sidebar |= DETAIL_RANDOM;
    } else {
        sidebar &= !DETAIL_RANDOM;
    }
    let kobo = settings_kobo && value(form, "kobo_only_shelves_sync") == Some("on");
    if kobo && !user.kobo_only_shelves_sync {
        // Kobo is retired in this build (Flask archived the account's synced books and shelves here).
        return Err(refuse("Kobo shelf sync is not supported by this build"));
    }
    let default_language = value(form, "default_language")
        .filter(|v| !v.is_empty())
        .unwrap_or(&user.default_language)
        .to_owned();
    let locale = value(form, "locale")
        .filter(|v| !v.is_empty())
        .unwrap_or(&user.locale)
        .to_owned();
    let anonymous = userrules::has_flag(user.role, ROLE_ANONYMOUS);
    let mut role = userrules::selected_roles(|name| has(form, name));
    let mut new_password = None;
    if anonymous {
        role |= ROLE_ANONYMOUS;
    } else {
        role &= !ROLE_ANONYMOUS;
        if let Some(text) = value(form, "password").filter(|v| !v.is_empty()) {
            if !policy.accepts(text) {
                return Err(refuse(
                    "Password doesn't comply with password validation rules",
                ));
            }
            new_password = Some(text.to_owned());
        }
    }
    let posted_email = value(form, "email").unwrap_or(&user.email);
    let email = userrules::valid_email(posted_email).map_err(refuse)?;
    if email.is_empty() {
        return Err(refuse("Email can't be empty and has to be a valid Email"));
    }
    if email != user.email {
        let checked = userrules::valid_email(&email).map_err(refuse)?;
        if facts.email_taken {
            return Err(refuse("Found an existing account for this Email address"));
        }
        debug_assert_eq!(checked, email);
    }
    let mut name = user.name.clone();
    if let Some(posted) = value(form, "name")
        && posted != user.name
    {
        if posted == "Guest" {
            return Err(refuse("Guest Name can't be changed"));
        }
        let stripped = crate::filename::strip_whitespaces(posted);
        if facts.name_taken {
            return Err(refuse("This username is already taken"));
        }
        name = stripped.to_owned();
    }
    let mut kindle_mail = user.kindle_mail.clone();
    if let Some(posted) = value(form, "kindle_mail")
        && posted != user.kindle_mail
    {
        kindle_mail = if posted.is_empty() {
            String::new()
        } else {
            userrules::valid_email(posted).map_err(refuse)?
        };
    }
    Ok(Edit {
        name,
        email,
        kindle_mail,
        role,
        sidebar_view: sidebar,
        locale,
        default_language,
        kobo_only_shelves_sync: kobo,
        new_password,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    fn user() -> User {
        User {
            id: 5,
            name: "AAA".into(),
            email: "aaa@example.org".into(),
            role: 274,
            locale: "id".into(),
            default_language: "all".into(),
            sidebar_view: 4168,
            ..User::default()
        }
    }

    fn facts(other_admins: i64) -> Facts {
        Facts {
            other_admins,
            email_taken: false,
            name_taken: false,
        }
    }

    const SIDEBAR_BITS: [i64; 3] = [1 << 3, 1 << 6, 1 << 12];

    #[test]
    fn the_last_admin_cannot_lose_the_role() {
        let result = plan_edit(
            &user(),
            &form(&[("email", "aaa@example.org")]),
            &SIDEBAR_BITS,
            &facts(0),
            &password::Policy::default(),
            false,
        );
        assert_eq!(
            result,
            Err(refuse("No admin user remaining, can't remove admin role"))
        );
        let ok = plan_edit(
            &user(),
            &form(&[("email", "aaa@example.org")]),
            &SIDEBAR_BITS,
            &facts(1),
            &password::Policy::default(),
            false,
        );
        assert!(ok.is_ok());
    }

    #[test]
    fn roles_are_the_checked_boxes_and_anonymous_is_preserved() {
        let f = form(&[
            ("email", "aaa@example.org"),
            ("download_role", "on"),
            ("edit_role", "on"),
        ]);
        let edit = plan_edit(
            &user(),
            &f,
            &SIDEBAR_BITS,
            &facts(1),
            &password::Policy::default(),
            false,
        )
        .unwrap();
        assert_eq!(edit.role, userrules::ROLE_DOWNLOAD | userrules::ROLE_EDIT);
        let mut guest = user();
        guest.role = ROLE_ANONYMOUS | userrules::ROLE_DOWNLOAD;
        let edit = plan_edit(
            &guest,
            &f,
            &SIDEBAR_BITS,
            &facts(1),
            &password::Policy::default(),
            false,
        )
        .unwrap();
        assert_eq!(edit.role & ROLE_ANONYMOUS, ROLE_ANONYMOUS);
        assert!(
            edit.new_password.is_none(),
            "an anonymous account takes no password"
        );
    }

    #[test]
    fn sidebar_bits_follow_the_boxes_and_leave_hidden_bits_alone() {
        let f = form(&[("email", "aaa@example.org"), ("show_8", "on")]);
        let edit = plan_edit(
            &user(),
            &f,
            &SIDEBAR_BITS,
            &facts(1),
            &password::Policy::default(),
            false,
        )
        .unwrap();
        // 4168 = 4096 + 64 + 8: bits 8 (category) and 64 (author) and 4096 (publisher); only 8 stays on
        assert_eq!(edit.sidebar_view & (1 << 3), 1 << 3);
        assert_eq!(edit.sidebar_view & (1 << 6), 0);
        assert_eq!(edit.sidebar_view & (1 << 12), 0);
    }

    #[test]
    fn a_bad_email_or_password_is_refused_with_flasks_message() {
        let policy = password::Policy {
            enabled: true,
            min_length: 8,
            ..password::Policy::default()
        };
        let weak = form(&[("email", "aaa@example.org"), ("password", "short")]);
        assert_eq!(
            plan_edit(&user(), &weak, &SIDEBAR_BITS, &facts(1), &policy, false),
            Err(refuse(
                "Password doesn't comply with password validation rules"
            ))
        );
        let bad_email = form(&[("email", "not an email")]);
        assert_eq!(
            plan_edit(
                &user(),
                &bad_email,
                &SIDEBAR_BITS,
                &facts(1),
                &password::Policy::default(),
                false
            ),
            Err(refuse("Invalid Email address format"))
        );
        let blank = form(&[("email", " , ")]);
        assert_eq!(
            plan_edit(
                &user(),
                &blank,
                &SIDEBAR_BITS,
                &facts(1),
                &password::Policy::default(),
                false
            ),
            Err(refuse("Email can't be empty and has to be a valid Email"))
        );
    }

    #[test]
    fn turning_on_kobo_shelf_sync_is_refused_but_off_and_unchanged_are_fine() {
        let policy = password::Policy::default();
        let on = form(&[
            ("email", "aaa@example.org"),
            ("kobo_only_shelves_sync", "on"),
        ]);
        assert_eq!(
            plan_edit(&user(), &on, &SIDEBAR_BITS, &facts(1), &policy, true),
            Err(refuse("Kobo shelf sync is not supported by this build"))
        );
        // library with Kobo sync off: the box is not shown, a posted value is ignored
        assert!(plan_edit(&user(), &on, &SIDEBAR_BITS, &facts(1), &policy, false).is_ok());
        let mut syncing = user();
        syncing.kobo_only_shelves_sync = true;
        let kept = plan_edit(&syncing, &on, &SIDEBAR_BITS, &facts(1), &policy, true).unwrap();
        assert!(kept.kobo_only_shelves_sync, "already on stays on");
        let off = form(&[("email", "aaa@example.org")]);
        assert!(
            !plan_edit(&syncing, &off, &SIDEBAR_BITS, &facts(1), &policy, true)
                .unwrap()
                .kobo_only_shelves_sync
        );
    }

    #[test]
    fn names_and_taken_addresses_follow_flask() {
        let rename_guest = form(&[("email", "aaa@example.org"), ("name", "Guest")]);
        assert_eq!(
            plan_edit(
                &user(),
                &rename_guest,
                &SIDEBAR_BITS,
                &facts(1),
                &password::Policy::default(),
                false
            ),
            Err(refuse("Guest Name can't be changed"))
        );
        let taken = Facts {
            email_taken: true,
            ..facts(1)
        };
        let change = form(&[("email", "other@example.org")]);
        assert_eq!(
            plan_edit(
                &user(),
                &change,
                &SIDEBAR_BITS,
                &taken,
                &password::Policy::default(),
                false
            ),
            Err(refuse("Found an existing account for this Email address"))
        );
        let same = form(&[("email", "aaa@example.org")]);
        assert!(
            plan_edit(
                &user(),
                &same,
                &SIDEBAR_BITS,
                &taken,
                &password::Policy::default(),
                false
            )
            .is_ok(),
            "an unchanged address is never 'taken'"
        );
    }
}
