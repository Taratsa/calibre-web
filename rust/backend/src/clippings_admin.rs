//! `/admin/clippings`: the administrator's dashboard for newsletter and press clippings, a port of
//! `cps/clippings.py`. The files are the source of truth (`crate::clippings`); this module is the pages.
//!
//! Server-rendered forms, no framework. Identity and CSRF are the session cookie Flask verifies, as on `/admin/authors`;
//! the role check is Flask's `ROLE_ADMIN` bit. Flask's `flash()` has no counterpart here (Rust does not write the
//! session cookie), so a result is carried in the redirect's query string (`?saved=1`) and shown once.
//!
//! The Markdown PREVIEW (`POST /admin/clippings/preview`) renders with `pulldown-cmark` (tables, strikethrough, a
//! newline is a `<br>`) and the same sanitiser as book comments (`ocr_epub::clean_string`, ammonia with Flask's
//! `clean_html` tag list). Flask used `markdown2` with the same extras; the differences are listed on [`render_markdown`].

use crate::admin::{Admin, csrf_value, require_admin};
use crate::clippings::{self, Clipping, Error as StoreError, Meta, STATUSES, Store, Summary};
use crate::download::escape_html as e;
use crate::twofa::{client_ip, csrf_ok, now, page, parse_form, redirect};
use crate::{AppState, auth_page, authdb};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Multipart, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};

const PER_PAGE: usize = 50;
/// A Markdown file is at most 1 MiB; the form around it adds a little.
const MAX_IMPORT_BODY: usize = 16 * 1024 * 1024;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/admin/clippings", get(list))
        .route("/admin/clippings/new", get(new_form).post(new_save))
        .route("/admin/clippings/preview", post(preview))
        .route(
            "/admin/clippings/media",
            post(upload_media).layer(DefaultBodyLimit::max(
                crate::clipping_media::MAX_UPLOAD_BYTES + 64 * 1024,
            )),
        )
        .route("/api/clippings/media/{name}", get(media))
        .route(
            "/admin/clippings/import",
            post(import).layer(DefaultBodyLimit::max(MAX_IMPORT_BODY)),
        )
        .route("/admin/clippings/{id}", get(edit_form).post(edit_save))
        .route("/admin/clippings/{id}/delete", post(delete))
        .route("/admin/clippings/{id}/raw", get(raw))
}

/// What a signed-in account without `ROLE_ADMIN` is told.
const FORBIDDEN: (&str, &str) = (
    "Only administrators can manage clippings.",
    "Hanya administrator yang dapat mengelola kliping.",
);

/// `en` or `id` text for one label.
fn t(locale: &str, en: &'static str, id: &'static str) -> &'static str {
    if locale.starts_with("en") { en } else { id }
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

fn not_found(admin: &Admin) -> Response {
    page(
        auth_page::notice_page(
            &admin.settings.title,
            admin.locale,
            "404",
            t(
                admin.locale,
                "No such clipping.",
                "Kliping tidak ditemukan.",
            ),
            Some((
                "/admin/clippings",
                t(admin.locale, "All clippings", "Semua kliping"),
            )),
        ),
        StatusCode::NOT_FOUND,
    )
}

/// One store per directory, so its parse cache survives between requests (as `_stores` does in Flask).
static STORES: LazyLock<Mutex<HashMap<PathBuf, Store>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Run a job against the store on a blocking thread.
async fn with_store<T: Send + 'static>(
    state: &Arc<AppState>,
    job: impl FnOnce(&mut Store) -> T + Send + 'static,
) -> T {
    let root = crate::clipping_media::root(&state.app_db);
    tokio::task::spawn_blocking(move || locked(root, job))
        .await
        .expect("store task")
}

/// Run a job against the one store of `root`, so two writers cannot take the same clipping number.
pub(crate) fn locked<T>(root: PathBuf, job: impl FnOnce(&mut Store) -> T) -> T {
    let mut stores = STORES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let store = stores
        .entry(root.clone())
        .or_insert_with(|| Store::new(root));
    job(store)
}

// --------------------------------------------------------------------------- list

fn notice_html(locale: &str, query: &HashMap<String, String>) -> String {
    let mut out = String::new();
    let flash = |class: &str, message: &str| {
        format!(
            "<p class=\"flash flash-{class}\" role=\"status\">{}</p>\n",
            e(message)
        )
    };
    if query.contains_key("saved") {
        out.push_str(&flash(
            "success",
            t(locale, "Clipping saved", "Kliping disimpan"),
        ));
    }
    if query.contains_key("deleted") {
        out.push_str(&flash(
            "success",
            t(
                locale,
                "Clipping moved to trash",
                "Kliping dipindahkan ke tempat sampah",
            ),
        ));
    }
    if let Some(n) = query
        .get("imported")
        .and_then(|value| value.parse::<u32>().ok())
    {
        out.push_str(&flash(
            "success",
            &format!(
                "{} {n} {}",
                t(locale, "Imported", "Diimpor"),
                t(locale, "clipping(s)", "kliping")
            ),
        ));
    }
    if query.contains_key("nofile") {
        out.push_str(&flash(
            "error",
            t(locale, "No file selected", "Tidak ada berkas dipilih"),
        ));
    }
    if let Some(error) = query.get("error") {
        out.push_str(&flash("error", error));
    }
    out
}

fn filter_rows<'a>(
    rows: &'a [Summary],
    status: &str,
    publication: &str,
    query: &str,
) -> Vec<&'a Summary> {
    let terms: Vec<String> = query
        .to_lowercase()
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    rows.iter()
        .filter(|row| !STATUSES.contains(&status) || row.meta.status == status)
        .filter(|row| publication.is_empty() || row.meta.publication == publication)
        .filter(|row| {
            terms
                .iter()
                .all(|term| row.haystack.contains(term.as_str()))
        })
        .collect()
}

fn list_url(q: &str, status: &str, publication: &str, page: usize) -> String {
    let mut pairs = form_urlencoded::Serializer::new(String::new());
    pairs
        .append_pair("q", q)
        .append_pair("status", status)
        .append_pair("publication", publication);
    pairs.append_pair("page", &page.to_string());
    format!("/admin/clippings?{}", pairs.finish())
}

async fn list(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let admin = match require_admin(&state, &headers, "/admin/clippings", FORBIDDEN).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let l = admin.locale;
    let (all, broken) = with_store(&state, |store| store.summaries()).await;
    let q = query.get("q").map_or("", String::as_str).trim().to_owned();
    let status = query.get("status").cloned().unwrap_or_default();
    let publication = query.get("publication").cloned().unwrap_or_default();
    let counts: Vec<usize> = STATUSES
        .iter()
        .map(|name| all.iter().filter(|row| row.meta.status == *name).count())
        .collect();
    let mut publications: Vec<&str> = all
        .iter()
        .map(|row| row.meta.publication.as_str())
        .filter(|name| !name.is_empty())
        .collect();
    publications.sort_by_key(|name| name.to_lowercase());
    publications.dedup();
    let rows = filter_rows(&all, &status, &publication, &q);
    let pages = rows.len().div_ceil(PER_PAGE).max(1);
    let number = query
        .get("page")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(1)
        .clamp(1, pages);
    let shown = &rows[(number - 1) * PER_PAGE..(number * PER_PAGE).min(rows.len())];

    let mut body = notice_html(l, &query);
    body.push_str(&format!(
        "<h1 class=\"plain-title\">{title}</h1>\n<p class=\"plain-subtitle\">{sub} {total} {tot} &middot; {published} {pub_} &middot; {draft} {dr}</p>\n",
        title = e(t(l, "Clippings", "Kliping")),
        sub = e(t(l, "Newsletter and press clippings stored as Markdown files with YAML frontmatter.", "Kliping buletin dan pers yang disimpan sebagai berkas Markdown dengan frontmatter YAML.")),
        total = all.len(), tot = e(t(l, "total", "total")),
        published = counts[1], pub_ = e(t(l, "published", "terbit")),
        draft = counts[0], dr = e(t(l, "draft", "draf")),
    ));
    if !broken.is_empty() {
        let items: String = broken
            .iter()
            .map(|(id, error)| {
                format!(
                    "    <li><code>{}.md</code> &mdash; {}</li>\n",
                    e(id),
                    e(error)
                )
            })
            .collect();
        body.push_str(&format!(
            "<div class=\"alert\" id=\"clippings_broken\" role=\"alert\">\n  <strong>{} {}</strong>\n  <ul>\n{items}  </ul>\n</div>\n",
            broken.len(), e(t(l, "file(s) could not be read:", "berkas tidak dapat dibaca:")),
        ));
    }
    let options: String = publications
        .iter()
        .map(|name| {
            format!(
                "<option value=\"{n}\"{sel}>{n}</option>",
                n = e(name),
                sel = if publication == *name {
                    " selected"
                } else {
                    ""
                }
            )
        })
        .collect();
    let status_option = |value: &str, label: &str| {
        format!(
            "<option value=\"{value}\"{}>{}</option>",
            if status == value { " selected" } else { "" },
            e(label)
        )
    };
    body.push_str(&format!(
        "<form class=\"plain-actions\" method=\"get\" action=\"/admin/clippings\" role=\"search\">\n  \
         <label class=\"sr-only\" for=\"clippings-q\">{search}</label>\n  \
         <input type=\"search\" id=\"clippings-q\" name=\"q\" value=\"{q}\" placeholder=\"{search}\" style=\"width:min(100%,18rem);min-height:42px\">\n  \
         <label class=\"sr-only\" for=\"clippings-status\">{status_label}</label>\n  \
         <select id=\"clippings-status\" name=\"status\" style=\"width:auto\">\n    <option value=\"\">{any_status}</option>\n    {published}\n    {draft}\n  </select>\n  \
         <label class=\"sr-only\" for=\"clippings-publication\">{pub_label}</label>\n  \
         <select id=\"clippings-publication\" name=\"publication\" style=\"width:auto\">\n    <option value=\"\">{any_pub}</option>\n    {options}\n  </select>\n  \
         <button type=\"submit\">{filter}</button>\n  <a class=\"button\" id=\"new_clipping\" href=\"/admin/clippings/new\">+ {new}</a>\n</form>\n",
        search = e(t(l, "Search title, text, tags…", "Cari judul, teks, tag…")),
        q = e(&q),
        status_label = e(t(l, "Status", "Status")),
        any_status = e(t(l, "Any status", "Semua status")),
        published = status_option("published", t(l, "published", "terbit")),
        draft = status_option("draft", t(l, "draft", "draf")),
        pub_label = e(t(l, "Publication", "Terbitan")),
        any_pub = e(t(l, "Any publication", "Semua terbitan")),
        filter = e(t(l, "Filter", "Saring")),
        new = e(t(l, "New clipping", "Kliping baru")),
    ));
    body.push_str(&rows_html(l, shown));
    if pages > 1 {
        let prev = if number > 1 {
            format!(
                "<a class=\"button\" rel=\"prev\" href=\"{}\">&laquo; {}</a>",
                e(&list_url(&q, &status, &publication, number - 1)),
                e(t(l, "Previous", "Sebelumnya"))
            )
        } else {
            String::new()
        };
        let next = if number < pages {
            format!(
                "<a class=\"button\" rel=\"next\" href=\"{}\">{} &raquo;</a>",
                e(&list_url(&q, &status, &publication, number + 1)),
                e(t(l, "Next", "Berikutnya"))
            )
        } else {
            String::new()
        };
        body.push_str(&format!(
            "<nav class=\"plain-actions\" aria-label=\"{}\">\n  {prev}\n  <span>{number} / {pages} ({})</span>\n  {next}\n</nav>\n",
            e(t(l, "Pagination", "Halaman")), rows.len()
        ));
    }
    body.push_str(&import_html(l, &csrf_value(&admin, &headers)));
    page(
        render(&admin, t(l, "Clippings", "Kliping"), &body),
        StatusCode::OK,
    )
}

fn rows_html(l: &str, rows: &[&Summary]) -> String {
    let mut out = format!(
        "<div class=\"plain-table-wrap\">\n  <table id=\"table_clippings\">\n    <thead>\n      <tr>\n        <th>{}</th>\n        <th>{}</th>\n        <th>{}</th>\n        <th>{}</th>\n        <th>{}</th>\n        <th><span class=\"sr-only\">{}</span></th>\n      </tr>\n    </thead>\n    <tbody>\n",
        e(t(l, "Title", "Judul")),
        e(t(l, "Publication", "Terbitan")),
        e(t(l, "Date", "Tanggal")),
        e(t(l, "Tags", "Tag")),
        e(t(l, "Status", "Status")),
        e(t(l, "Download .md", "Unduh .md")),
    );
    if rows.is_empty() {
        out.push_str(&format!(
            "      <tr><td colspan=\"6\" class=\"plain-muted\">{}</td></tr>\n",
            e(t(l, "No clippings found.", "Tidak ada kliping."))
        ));
    }
    for row in rows {
        let issue = if row.meta.issue.is_empty() {
            String::new()
        } else {
            format!(
                " <span class=\"plain-muted\">({})</span>",
                e(&row.meta.issue)
            )
        };
        let tags: String = row
            .meta
            .tags
            .iter()
            .map(|tag| format!("<span class=\"plain-badge\">{}</span> ", e(tag)))
            .collect();
        let status = if row.meta.status == "published" {
            t(l, "published", "terbit")
        } else {
            t(l, "draft", "draf")
        };
        out.push_str(&format!(
            "      <tr>\n        <td><a href=\"/admin/clippings/{id}\">{title}</a></td>\n        <td>{publication}{issue}</td>\n        <td>{date}</td>\n        <td>{tags}</td>\n        <td><span class=\"plain-badge\">{status}</span></td>\n        <td><a href=\"/admin/clippings/{id}/raw\">{download}</a></td>\n      </tr>\n",
            id = e(&row.id), title = e(&row.meta.title), publication = e(&row.meta.publication), date = e(&row.meta.date),
            status = e(status), download = e(t(l, "Download .md", "Unduh .md")),
        ));
    }
    out.push_str("    </tbody>\n  </table>\n</div>\n");
    out
}

fn import_html(l: &str, csrf: &str) -> String {
    format!(
        "<section class=\"plain-section\">\n  <h2>{title}</h2>\n  \
         <form method=\"post\" enctype=\"multipart/form-data\" action=\"/admin/clippings/import\" class=\"plain-actions\">\n    \
         <input type=\"hidden\" name=\"csrf_token\" value=\"{csrf}\">\n    \
         <label class=\"sr-only\" for=\"clippings-files\">{title}</label>\n    \
         <input id=\"clippings-files\" type=\"file\" name=\"files\" accept=\".md,text/markdown,text/plain\" multiple required>\n    \
         <button type=\"submit\">{import}</button>\n  </form>\n  <p class=\"plain-muted\">{help}</p>\n</section>\n",
        title = e(t(l, "Import Markdown files", "Impor berkas Markdown")),
        csrf = e(csrf),
        import = e(t(l, "Import", "Impor")),
        help = e(t(
            l,
            "Each file needs a \"title\" in its frontmatter (the file name is used when missing).",
            "Setiap berkas memerlukan \"title\" di frontmatter (nama berkas dipakai bila kosong)."
        )),
    )
}

// --------------------------------------------------------------------------- editor

/// What the editor form shows: the saved meta, or the submitted text after an error.
struct FormValues {
    fields: HashMap<String, String>,
    body: String,
}

impl FormValues {
    fn of(clipping: Option<&Clipping>) -> Self {
        let mut fields = HashMap::new();
        if let Some(clipping) = clipping {
            for key in [
                "title",
                "publication",
                "date",
                "issue",
                "page",
                "language",
                "source_url",
                "status",
                "authors",
                "tags",
            ] {
                fields.insert(key.to_owned(), clipping.meta.field(key));
            }
            return Self {
                fields,
                body: clipping.body.clone(),
            };
        }
        fields.insert("status".to_owned(), "draft".to_owned());
        Self {
            fields,
            body: String::new(),
        }
    }

    fn submitted(form: &[(String, String)]) -> Self {
        let fields = form
            .iter()
            .filter(|(key, _)| key != "body" && key != "csrf_token")
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        let body = form
            .iter()
            .rev()
            .find(|(key, _)| key == "body")
            .map(|(_, value)| value.clone())
            .unwrap_or_default();
        Self { fields, body }
    }

    fn get(&self, key: &str) -> &str {
        self.fields.get(key).map_or("", String::as_str)
    }
}

fn editor_html(
    admin: &Admin,
    csrf: &str,
    clipping: Option<&Clipping>,
    values: &FormValues,
    error: Option<&str>,
) -> String {
    let l = admin.locale;
    let action = clipping.map_or_else(
        || "/admin/clippings/new".to_owned(),
        |c| format!("/admin/clippings/{}", c.id),
    );
    let heading = if clipping.is_some() {
        t(l, "Edit clipping", "Sunting kliping")
    } else {
        t(l, "New clipping", "Kliping baru")
    };
    let mut out = format!(
        "<h1 class=\"plain-title\">{}</h1>\n<p class=\"plain-links\">\n  <a href=\"/admin/clippings\">&laquo; {}</a>\n",
        e(heading),
        e(t(l, "All clippings", "Semua kliping"))
    );
    if let Some(clipping) = clipping {
        out.push_str(&format!(
            "  <span class=\"plain-muted\"><code>{id}.md</code></span>\n  <a href=\"/admin/clippings/{id}/raw\">{}</a>\n",
            e(t(l, "Download .md", "Unduh .md")), id = e(&clipping.id)
        ));
    }
    out.push_str("</p>\n");
    if let Some(error) = error {
        out.push_str(&format!(
            "<div class=\"alert plain-danger\" id=\"clipping_error\" role=\"alert\">{}</div>\n",
            e(error)
        ));
    }
    let input = |id: &str, label: &str, extra: &str| {
        format!(
            "      <div>\n        <label for=\"{id}\">{label}</label>\n        <input type=\"text\" id=\"{id}\" name=\"{id}\" value=\"{}\"{extra}>\n      </div>\n",
            e(values.get(id)),
            label = e(label)
        )
    };
    let number = clipping
        .filter(|c| c.meta.number > 0)
        .map(|c| c.meta.number.to_string())
        .unwrap_or_default();
    let status_options: String = STATUSES
        .iter()
        .map(|name| {
            format!(
                "<option value=\"{name}\"{}>{name}</option>",
                if values.get("status") == *name
                    || (values.get("status").is_empty() && *name == "draft")
                {
                    " selected"
                } else {
                    ""
                }
            )
        })
        .collect();
    out.push_str(&format!(
        "<form method=\"post\" id=\"clipping_form\" action=\"{action}\">\n  <input type=\"hidden\" name=\"csrf_token\" value=\"{csrf}\">\n  <section class=\"plain-section\">\n    <div class=\"plain-grid\">\n",
        action = e(&action), csrf = e(csrf)
    ));
    out.push_str(&input(
        "title",
        &format!("{} *", t(l, "Title", "Judul")),
        " maxlength=\"300\" required",
    ));
    out.push_str(&format!(
        "      <div>\n        <label for=\"number\">{}</label>\n        <input type=\"text\" id=\"number\" value=\"{number}\" placeholder=\"{}\" readonly>\n      </div>\n      <div>\n        <label for=\"status\">{}</label>\n        <select id=\"status\" name=\"status\">{status_options}</select>\n      </div>\n",
        e(t(l, "Number", "Nomor")),
        e(if clipping.is_some() { t(l, "assigned on save", "diberikan saat disimpan") } else { t(l, "auto", "otomatis") }),
        e(t(l, "Status", "Status")),
    ));
    out.push_str(&input(
        "publication",
        t(l, "Publication", "Terbitan"),
        " maxlength=\"200\"",
    ));
    out.push_str(&input(
        "date",
        t(l, "Date", "Tanggal"),
        " placeholder=\"YYYY-MM-DD\"",
    ));
    out.push_str(&input(
        "issue",
        t(l, "Issue", "Edisi"),
        " maxlength=\"100\"",
    ));
    out.push_str(&input("page", t(l, "Page", "Halaman"), " maxlength=\"50\""));
    out.push_str(&input(
        "authors",
        t(l, "Authors", "Penulis"),
        &format!(
            " placeholder=\"{}\"",
            e(t(l, "comma separated", "pisahkan dengan koma"))
        ),
    ));
    out.push_str(&input(
        "tags",
        t(l, "Tags", "Tag"),
        &format!(
            " placeholder=\"{}\"",
            e(t(l, "comma separated", "pisahkan dengan koma"))
        ),
    ));
    out.push_str(&input(
        "language",
        t(l, "Lang", "Bahasa"),
        " placeholder=\"id\" maxlength=\"35\"",
    ));
    out.push_str(&input(
        "source_url",
        t(l, "Source URL", "URL sumber"),
        " maxlength=\"2000\"",
    ));
    out.push_str(&format!(
        "    </div>\n  </section>\n  <div class=\"plain-grid\">\n    <div>\n      <label for=\"body\">{}</label>\n      <textarea id=\"body\" name=\"body\" rows=\"28\" style=\"max-width:none;font-family:ui-monospace,SFMono-Regular,Menlo,Consolas,monospace\">{}</textarea>\n    </div>\n    <div>\n      <label for=\"clipping_preview\">{}</label>\n      <div id=\"clipping_preview\" class=\"plain-section\" style=\"margin:0;min-height:12rem;max-height:40rem;overflow:auto\" aria-live=\"polite\"></div>\n    </div>\n  </div>\n  <p class=\"plain-actions\">\n    <button type=\"submit\" id=\"save_clipping\">{}</button>\n    <a class=\"button\" href=\"/admin/clippings\">{}</a>\n  </p>\n</form>\n",
        e(t(l, "Text (Markdown)", "Teks (Markdown)")), e(&values.body), e(t(l, "Preview", "Pratinjau")),
        e(t(l, "Save", "Simpan")), e(t(l, "Cancel", "Batal")),
    ));
    if let Some(clipping) = clipping {
        out.push_str(&format!(
            "<details class=\"plain-section\">\n  <summary>{del}</summary>\n  <form method=\"post\" action=\"/admin/clippings/{id}/delete\">\n    <input type=\"hidden\" name=\"csrf_token\" value=\"{csrf}\">\n    <p>{ask}</p>\n    <button type=\"submit\" id=\"delete_clipping\" class=\"plain-danger\">{del}</button>\n  </form>\n</details>\n",
            del = e(t(l, "Delete", "Hapus")), ask = e(t(l, "Move this clipping to the trash?", "Pindahkan kliping ini ke tempat sampah?")), id = e(&clipping.id), csrf = e(csrf)
        ));
    }
    out.push_str(&format!(
        "<section class=\"plain-section\">\n  <label for=\"clipping_image\">{}</label>\n  \
         <input type=\"file\" id=\"clipping_image\" accept=\"image/jpeg,image/png,image/webp,image/bmp\" multiple>\n  \
         <p class=\"plain-muted\" id=\"clipping_image_status\" role=\"status\">{}</p>\n</section>\n\
         <style>#clipping_preview img{{max-width:100%;height:auto}}</style>\n",
        e(t(l, "Add images", "Tambah gambar")),
        e(t(
            l,
            "Stored as WebP and inserted at the cursor. JPEG, PNG, WebP or BMP, up to 10 MiB each.",
            "Disimpan sebagai WebP dan disisipkan di posisi kursor. JPEG, PNG, WebP, atau BMP, maksimal 10 MiB."
        )),
    ));
    out.push_str(PREVIEW_SCRIPT);
    out
}

/// The live preview: posts the body to `/admin/clippings/preview` and shows the server-sanitised HTML.
const PREVIEW_SCRIPT: &str = r#"<script>
(() => {
  const body = document.getElementById('body');
  const preview = document.getElementById('clipping_preview');
  const token = document.querySelector('#clipping_form input[name="csrf_token"]').value;
  let timer = 0, controller = null;
  async function render() {
    if (controller) controller.abort();
    controller = new AbortController();
    try {
      const response = await fetch('/admin/clippings/preview', {
        method: 'POST', credentials: 'same-origin', signal: controller.signal, headers: {'Accept': 'application/json'},
        body: new URLSearchParams({csrf_token: token, body: body.value})
      });
      if (!response.ok) throw new Error(response.status);
      const data = await response.json();
      const doc = new DOMParser().parseFromString(data.html, 'text/html');
      preview.replaceChildren(...doc.body.childNodes);
    } catch (error) {
      if (error.name !== 'AbortError') preview.textContent = 'Preview failed (' + error.message + ')';
    }
  }
  body.addEventListener('input', () => { clearTimeout(timer); timer = setTimeout(render, 400); });
  const picker = document.getElementById('clipping_image');
  const status = document.getElementById('clipping_image_status');
  picker.addEventListener('change', async () => {
    for (const file of picker.files) {
      status.textContent = file.name + '…';
      const form = new FormData();
      form.append('file', file);
      try {
        const response = await fetch('/admin/clippings/media', {
          method: 'POST', credentials: 'same-origin', headers: {'X-CSRFToken': token}, body: form
        });
        const data = await response.json();
        if (!response.ok) throw new Error(data.error);
        body.setRangeText('\n![](' + data.url + ')\n', body.selectionStart, body.selectionEnd, 'end');
        status.textContent = file.name + ' ✓';
        render();
      } catch (error) {
        status.textContent = file.name + ': ' + error.message;
        break;
      }
    }
    picker.value = '';
  });
  render();
})();
</script>
"#;

/// The editor form's fields as the raw frontmatter map `normalize_meta` validates (`_form_document`).
fn form_meta(form: &[(String, String)]) -> Result<(Meta, String), StoreError> {
    let get = |key: &str| {
        form.iter()
            .rev()
            .find(|(name, _)| name == key)
            .map_or("", |(_, value)| value.as_str())
            .to_owned()
    };
    let mut raw = serde_json::Map::new();
    for key in [
        "title",
        "publication",
        "date",
        "issue",
        "page",
        "language",
        "source_url",
        "status",
        "authors",
        "tags",
    ] {
        raw.insert(key.to_owned(), serde_json::Value::String(get(key)));
    }
    let (meta, _) = clippings::normalize_meta(&raw)?;
    Ok((meta, get("body").replace("\r\n", "\n")))
}

async fn new_form(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let admin = match require_admin(&state, &headers, "/admin/clippings/new", FORBIDDEN).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let csrf = csrf_value(&admin, &headers);
    let body = editor_html(&admin, &csrf, None, &FormValues::of(None), None);
    page(
        render(
            &admin,
            t(admin.locale, "New clipping", "Kliping baru"),
            &body,
        ),
        StatusCode::OK,
    )
}

fn csrf_failed(admin: &Admin) -> Response {
    page(
        auth_page::notice_page(
            &admin.settings.title,
            admin.locale,
            "400",
            t(
                admin.locale,
                "The form expired. Reload the page and try again.",
                "Formulir kedaluwarsa. Muat ulang halaman dan coba lagi.",
            ),
            Some((
                "/admin/clippings",
                t(admin.locale, "All clippings", "Semua kliping"),
            )),
        ),
        StatusCode::BAD_REQUEST,
    )
}

fn audit(
    state: &Arc<AppState>,
    admin: &Admin,
    headers: &HeaderMap,
    action: &'static str,
    id: String,
    details: String,
) {
    let (app_db, user_id, ip) = (state.app_db.clone(), admin.id, client_ip(headers));
    tokio::task::spawn_blocking(move || {
        authdb::audit_resource(
            &app_db,
            user_id,
            action,
            "clipping",
            Some(&id),
            &details,
            &ip,
        );
    });
}

async fn new_save(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    let admin = match require_admin(&state, &headers, "/admin/clippings/new", FORBIDDEN).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let form = parse_form(&String::from_utf8_lossy(&body));
    if !csrf_ok(&state, &headers, &form, &admin.secret, now()).await {
        return csrf_failed(&admin);
    }
    let saved = match form_meta(&form) {
        Ok((meta, text)) => with_store(&state, move |store| store.create(&meta, &text, &[])).await,
        Err(error) => Err(error),
    };
    match saved {
        Ok(saved) => {
            audit(
                &state,
                &admin,
                &headers,
                "clipping_created",
                saved.id.clone(),
                saved.meta.title.clone(),
            );
            redirect_302(&format!("/admin/clippings/{}?saved=1", saved.id))
        }
        Err(error) => {
            let csrf = csrf_value(&admin, &headers);
            let html = editor_html(
                &admin,
                &csrf,
                None,
                &FormValues::submitted(&form),
                Some(&error.to_string()),
            );
            page(
                render(
                    &admin,
                    t(admin.locale, "New clipping", "Kliping baru"),
                    &html,
                ),
                StatusCode::BAD_REQUEST,
            )
        }
    }
}

async fn edit_form(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let admin = match require_admin(
        &state,
        &headers,
        &format!("/admin/clippings/{id}"),
        FORBIDDEN,
    )
    .await
    {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let lookup = id.clone();
    match with_store(&state, move |store| store.get(&lookup)).await {
        Ok(clipping) => {
            let csrf = csrf_value(&admin, &headers);
            let mut html = notice_html(admin.locale, &query);
            html.push_str(&editor_html(
                &admin,
                &csrf,
                Some(&clipping),
                &FormValues::of(Some(&clipping)),
                None,
            ));
            page(
                render(
                    &admin,
                    t(admin.locale, "Edit clipping", "Sunting kliping"),
                    &html,
                ),
                StatusCode::OK,
            )
        }
        Err(StoreError::NotFound) => not_found(&admin),
        Err(StoreError::Invalid(error)) => {
            let target: String = form_urlencoded::byte_serialize(
                format!("{id} cannot be parsed: {error}").as_bytes(),
            )
            .collect();
            redirect_302(&format!("/admin/clippings?error={target}"))
        }
    }
}

async fn edit_save(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let admin = match require_admin(
        &state,
        &headers,
        &format!("/admin/clippings/{id}"),
        FORBIDDEN,
    )
    .await
    {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let form = parse_form(&String::from_utf8_lossy(&body));
    if !csrf_ok(&state, &headers, &form, &admin.secret, now()).await {
        return csrf_failed(&admin);
    }
    let lookup = id.clone();
    let current = match with_store(&state, move |store| store.get(&lookup)).await {
        Ok(current) => current,
        Err(StoreError::NotFound) => return not_found(&admin),
        Err(StoreError::Invalid(error)) => {
            let target: String = form_urlencoded::byte_serialize(
                format!("{id} cannot be parsed: {error}").as_bytes(),
            )
            .collect();
            return redirect_302(&format!("/admin/clippings?error={target}"));
        }
    };
    let saved = match form_meta(&form) {
        Ok((meta, text)) => {
            let (target, extra) = (id.clone(), current.extra.clone());
            with_store(&state, move |store| {
                store.update(&target, &meta, &text, &extra)
            })
            .await
        }
        Err(error) => Err(error),
    };
    match saved {
        Ok(saved) => {
            audit(
                &state,
                &admin,
                &headers,
                "clipping_updated",
                saved.id.clone(),
                saved.meta.title.clone(),
            );
            redirect_302(&format!("/admin/clippings/{}?saved=1", saved.id))
        }
        Err(StoreError::NotFound) => not_found(&admin),
        Err(error) => {
            let csrf = csrf_value(&admin, &headers);
            let html = editor_html(
                &admin,
                &csrf,
                Some(&current),
                &FormValues::submitted(&form),
                Some(&error.to_string()),
            );
            page(
                render(
                    &admin,
                    t(admin.locale, "Edit clipping", "Sunting kliping"),
                    &html,
                ),
                StatusCode::BAD_REQUEST,
            )
        }
    }
}

async fn delete(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let admin = match require_admin(
        &state,
        &headers,
        &format!("/admin/clippings/{id}"),
        FORBIDDEN,
    )
    .await
    {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let form = parse_form(&String::from_utf8_lossy(&body));
    if !csrf_ok(&state, &headers, &form, &admin.secret, now()).await {
        return csrf_failed(&admin);
    }
    let target = id.clone();
    match with_store(&state, move |store| store.delete(&target)).await {
        Ok(()) => {
            audit(
                &state,
                &admin,
                &headers,
                "clipping_deleted",
                id,
                "moved to trash".to_owned(),
            );
            redirect_302("/admin/clippings?deleted=1")
        }
        Err(_) => not_found(&admin),
    }
}

async fn raw(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let admin = match require_admin(
        &state,
        &headers,
        &format!("/admin/clippings/{id}/raw"),
        FORBIDDEN,
    )
    .await
    {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let target = id.clone();
    match with_store(&state, move |store| store.read_raw(&target)).await {
        Ok(text) => {
            let mut response = (StatusCode::OK, text).into_response();
            let map = response.headers_mut();
            map.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/markdown; charset=utf-8"),
            );
            if let Ok(value) = HeaderValue::from_str(&format!("attachment; filename=\"{id}.md\"")) {
                map.insert(header::CONTENT_DISPOSITION, value);
            }
            map.insert(
                header::HeaderName::from_static("x-content-type-options"),
                HeaderValue::from_static("nosniff"),
            );
            response
        }
        Err(_) => not_found(&admin),
    }
}

// --------------------------------------------------------------------------- images

/// `GET /api/clippings/media/<name>`: a published image, proxied to the public as `/kliping/media/<name>`.
async fn media(State(state): State<Arc<AppState>>, Path(name): Path<String>) -> Response {
    let path = crate::clipping_media::find(&state.app_db, &name, false);
    crate::clipping_media::response(path, "public, max-age=31536000, immutable").await
}

fn json_reply(status: StatusCode, value: serde_json::Value) -> Response {
    (
        status,
        [(header::CACHE_CONTROL, "private, no-store")],
        axum::Json(value),
    )
        .into_response()
}

/// `POST /admin/clippings/media` (multipart `file`): store one image for the editor.
async fn upload_media(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    mut form: Multipart,
) -> Response {
    let admin = match require_admin(&state, &headers, "/admin/clippings", FORBIDDEN).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let token = headers
        .get("x-csrftoken")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let checked = vec![("csrf_token".to_owned(), token.to_owned())];
    let error = |status, message: &str| json_reply(status, serde_json::json!({ "error": message }));
    if !csrf_ok(&state, &headers, &checked, &admin.secret, now()).await {
        return error(
            StatusCode::BAD_REQUEST,
            "The form expired. Reload the page.",
        );
    }
    let mut data = None;
    while let Ok(Some(field)) = form.next_field().await {
        if field.name() == Some("file") {
            data = field.bytes().await.ok();
        }
    }
    let Some(data) = data else {
        return error(
            StatusCode::BAD_REQUEST,
            "No image, or it is larger than 10 MiB",
        );
    };
    let app_db = state.app_db.clone();
    let stored =
        tokio::task::spawn_blocking(move || crate::clipping_media::store(&app_db, &data, false))
            .await;
    match stored {
        Ok(Ok(name)) => {
            audit(
                &state,
                &admin,
                &headers,
                "clipping_image_uploaded",
                String::new(),
                name.clone(),
            );
            json_reply(
                StatusCode::CREATED,
                serde_json::json!({ "url": crate::clipping_media::url(&name) }),
            )
        }
        Ok(Err(crate::clipping_media::Refusal::Invalid(message))) => {
            error(StatusCode::BAD_REQUEST, message)
        }
        other => {
            tracing::warn!(?other, "clipping image could not be stored");
            error(
                StatusCode::SERVICE_UNAVAILABLE,
                "The image could not be stored",
            )
        }
    }
}

// --------------------------------------------------------------------------- import and preview

/// Create clippings from uploaded `.md` files; the frontmatter supplies the metadata (`import_clippings`).
async fn import(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    mut form: Multipart,
) -> Response {
    let admin = match require_admin(&state, &headers, "/admin/clippings", FORBIDDEN).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let mut token = String::new();
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    while let Ok(Some(field)) = form.next_field().await {
        let name = field.name().unwrap_or("").to_owned();
        let file_name = field.file_name().unwrap_or("file").to_owned();
        let Ok(data) = field.bytes().await else {
            continue;
        };
        match name.as_str() {
            "csrf_token" => token = String::from_utf8_lossy(&data).into_owned(),
            "files" if !file_name.is_empty() => files.push((file_name, data.to_vec())),
            _ => {}
        }
    }
    let checked = vec![("csrf_token".to_owned(), token)];
    if !csrf_ok(&state, &headers, &checked, &admin.secret, now()).await {
        return csrf_failed(&admin);
    }
    if files.is_empty() {
        return redirect_302("/admin/clippings?nofile=1");
    }
    let (created, problems) = with_store(&state, move |store| {
        let mut created = 0u32;
        let mut problems: Vec<String> = Vec::new();
        for (name, data) in files {
            match import_one(store, &name, &data) {
                Ok(()) => created += 1,
                Err(error) => problems.push(format!("{name}: {error}")),
            }
        }
        (created, problems)
    })
    .await;
    if created > 0 {
        audit(
            &state,
            &admin,
            &headers,
            "clipping_imported",
            String::new(),
            format!("{created} file(s)"),
        );
    }
    let mut location = format!("/admin/clippings?imported={created}");
    if let Some(first) = problems.first() {
        let more = if problems.len() > 1 {
            format!(" (+{} more)", problems.len() - 1)
        } else {
            String::new()
        };
        let encoded: String =
            form_urlencoded::byte_serialize(format!("{first}{more}").as_bytes()).collect();
        location.push_str(&format!("&error={encoded}"));
    }
    redirect_302(&location)
}

fn import_one(store: &mut Store, name: &str, data: &[u8]) -> Result<(), StoreError> {
    if data.len() > clippings::MAX_DOCUMENT_BYTES {
        return Err(StoreError::Invalid(format!(
            "file is larger than {} MiB",
            clippings::MAX_DOCUMENT_BYTES / 1024 / 1024
        )));
    }
    let text = std::str::from_utf8(data)
        .map_err(|_| StoreError::Invalid("file is not UTF-8 text".to_owned()))?;
    let (mut raw, body) = clippings::parse_document(text)?;
    let missing = raw
        .get("title")
        .is_none_or(|value| value.is_null() || value.as_str().is_some_and(str::is_empty));
    if missing {
        let stem = std::path::Path::new(name)
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default();
        raw.insert("title".to_owned(), serde_json::Value::String(stem));
    }
    let (meta, extra) = clippings::normalize_meta(&raw)?;
    store.create(&meta, &body, &extra).map(|_| ())
}

/// `render_markdown` of the old Flask blueprint: Markdown to sanitised HTML.
///
/// `markdown2` ran with `tables`, `fenced-code-blocks`, `strike`, `cuddled-lists` and `break-on-newline`; this does the
/// same with `pulldown-cmark` (CommonMark). Known differences, all cosmetic in a preview: a fenced block is a plain
/// `<pre><code>` (markdown2 wrapped it in a pygments `codehilite` div with token spans), `markdown2` separates blocks
/// with a blank line and indents table cells (the browser renders both alike), a line that starts with an HTML tag is a raw block
/// (not wrapped in `<p>`), and the other CommonMark edge rules apply; raw HTML passes through to the sanitiser as it
/// did in markdown2.
fn render_markdown(body: &str) -> String {
    use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd, html};
    let options = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH;
    let events = Parser::new_ext(body, options).map(|event| match event {
        Event::SoftBreak => Event::HardBreak,
        // markdown2 writes `<s>`, pulldown-cmark `<del>`.
        Event::Start(Tag::Strikethrough) => Event::Html("<s>".into()),
        Event::End(TagEnd::Strikethrough) => Event::Html("</s>".into()),
        other => other,
    });
    let mut out = String::new();
    html::push_html(&mut out, events);
    crate::ocr_epub::clean_string(&out)
}

/// `POST /admin/clippings/preview`: `{"html": ...}` for the editor's live preview, administrators only.
async fn preview(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    let admin = match require_admin(&state, &headers, "/admin/clippings", FORBIDDEN).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let mut form = parse_form(&String::from_utf8_lossy(&body));
    if let Some(token) = headers.get("x-csrftoken").and_then(|v| v.to_str().ok()) {
        form.push(("csrf_token".to_owned(), token.to_owned()));
    }
    if !csrf_ok(&state, &headers, &form, &admin.secret, now()).await {
        return (
            StatusCode::BAD_REQUEST,
            "The CSRF token is missing or invalid.\n",
        )
            .into_response();
    }
    let markdown = form
        .iter()
        .rev()
        .find(|(name, _)| name == "body")
        .map_or("", |(_, value)| value.as_str());
    let html = tokio::task::spawn_blocking({
        let markdown = markdown.to_owned();
        move || render_markdown(&markdown)
    })
    .await
    .unwrap_or_default();
    let mut response = (
        StatusCode::OK,
        format!("{{\"html\":{}}}\n", crate::pyjson::dumps_string(&html)),
    )
        .into_response();
    let out = response.headers_mut();
    out.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    out.insert(header::VARY, HeaderValue::from_static("Cookie"));
    out.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response
}

/// Flask's `redirect()` answers 302, which is what a browser expects from these forms.
fn redirect_302(location: &str) -> Response {
    let mut response = redirect(location, None);
    *response.status_mut() = StatusCode::FOUND;
    response
}

#[cfg(test)]
mod preview_tests {
    use super::render_markdown;

    /// Whitespace between tags is not significant in a browser; markdown2 and pulldown-cmark lay it out differently.
    fn squash(html: &str) -> String {
        html.replace(">\n", ">")
            .replace("\n<", "<")
            .replace("\n  ", "")
    }

    /// Inputs reconstructed from the expected HTML of the 12 `md_*` vectors in `tests/data/clippings.json` (the
    /// recorded markdown2 + nh3 output; the vector file keeps only the output). Same elements; markdown2 separates
    /// blocks with a blank line, which `squash` removes. The fenced-code vector is not repeated: pygments token spans
    /// are the one visible difference.
    #[test]
    fn the_preview_matches_markdown2_apart_from_layout_and_code_highlighting() {
        for (input, markdown2) in [
            ("Hello\n\nWorld", "<p>Hello</p><p>World</p>"),
            ("one\ntwo", "<p>one<br>two</p>"),
            (
                "**bold** *em* `code` ~~strike~~ [link](https://e.x)",
                "<p><strong>bold</strong> <em>em</em> <code>code</code> <s>strike</s> <a href=\"https://e.x\">link</a></p>",
            ),
            (
                "| a | b |\n|---|---|\n| 1 | 2 |",
                "<table><thead><tr><th>a</th><th>b</th></tr></thead><tbody><tr><td>1</td><td>2</td></tr></tbody></table>",
            ),
            ("text\n- a\n- b", "<p>text</p><ul><li>a</li><li>b</li></ul>"),
            ("<script>x</script>\n\nafter", "<p>after</p>"),
            // CommonMark: a line that starts with an HTML tag is a raw HTML block, so it is not wrapped in `<p>`.
            ("<img src=x onerror=alert(1)>", "<img src=\"x\">"),
            ("a <img src=x onerror=alert(1)>", "<p>a <img src=\"x\"></p>"),
            ("[x](javascript:alert(1))", "<p><a>x</a></p>"),
            (
                "# H1\n\n## H2\n\nplain",
                "<h1>H1</h1><h2>H2</h2><p>plain</p>",
            ),
            ("a & b &amp; c < d", "<p>a &amp; b &amp; c &lt; d</p>"),
        ] {
            let ours = squash(&render_markdown(input));
            assert_eq!(ours, markdown2, "{input:?}");
        }
    }
}
