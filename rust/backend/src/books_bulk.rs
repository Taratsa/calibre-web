//! Bulk actions of the book manager, ported from `cps/editbooks.py`.
//!
//! Rust handles archive/unarchive, set, delete and merge. Read/unread are retired (400, like any unknown action): they
//! only wrote per-account read state and Kobo reading state, neither of which this public build keeps, and the bar no
//! longer offers them. A library with custom columns is answered 501 (see `books_admin`). Set, delete and merge
//! require confirmation; merge copies only missing formats, then deletes each source through the shared delete path.
//! Delete also takes a pasted list of numeric IDs: a malformed or over-limit list is refused, never truncated.

use crate::bookedit::Field;
use crate::books_admin::{
    Editor, ReadFailure, audit_edit, editor, field_label, read_connection, run_save, supported,
    text, visibility,
};
use crate::download::escape_html as e;
use crate::twofa::{client_ip, csrf_ok, now, page, parse_form};
use crate::{AppState, authdb};
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use rusqlite::params_from_iter;
use std::sync::Arc;

const BULK_MAX_BOOKS: usize = 200;
const SHOWN: usize = 10;
const SET_FIELDS: [Field; 5] = [
    Field::Authors,
    Field::Tags,
    Field::Series,
    Field::Publishers,
    Field::Languages,
];

/// The bar above the table: ticked-row counter, direct actions, and the set-a-field form.
pub fn bar(locale: &str, can_delete: bool) -> String {
    let direct: String = [("archive", "archive"), ("unarchive", "unarchive")]
    .iter()
    .map(|(action, key)| {
        format!(
            "<button type=\"button\" hx-post=\"/admin/books/bulk/run\" hx-vals='{{\"action\": \"{action}\"}}' \
             hx-include=\"#booklist input[name=ids]:checked\" hx-target=\"#bulk-result\" hx-swap=\"innerHTML\">{}</button>",
            e(text(locale, key))
        )
    })
    .collect();
    let options: String = SET_FIELDS
        .iter()
        .map(|field| {
            format!(
                "<option value=\"{}\">{}</option>",
                field.key(),
                e(field_label(locale, *field))
            )
        })
        .collect();
    let sel = "#booklist input[name=ids]:checked";
    let by_ids = if can_delete {
        format!("\n  {}", by_ids_html(locale))
    } else {
        String::new()
    };
    let dangerous = if can_delete {
        format!(
            "\n    <button type=\"button\" hx-post=\"/admin/books/bulk/preview\" hx-vals='{{\"action\": \"merge\"}}' hx-include=\"{sel}\" hx-target=\"#bulk-result\" hx-swap=\"innerHTML\">{merge}</button>\n    \
             <button type=\"button\" class=\"plain-danger\" hx-post=\"/admin/books/bulk/preview\" hx-vals='{{\"action\": \"delete\"}}' hx-include=\"{sel}\" hx-target=\"#bulk-result\" hx-swap=\"innerHTML\">{delete}</button>",
            merge = e(text(locale, "merge")),
            delete = e(text(locale, "delete")),
        )
    } else {
        String::new()
    };
    format!(
        "<fieldset id=\"bulk-bar\" class=\"plain-section\">\n  <legend>{selected} <span id=\"bulk-count\" class=\"plain-badge\">0</span></legend>\n  \
         <div class=\"plain-actions\">\n    {direct}\n  </div>\n  <div class=\"plain-actions\">\n    \
         <label class=\"sr-only\" for=\"bulk-field\">{field}</label>\n    <select id=\"bulk-field\" name=\"field\">{options}</select>\n    \
         <label class=\"sr-only\" for=\"bulk-value\">{value}</label>\n    \
         <input id=\"bulk-value\" type=\"text\" name=\"value\" placeholder=\"{placeholder}\" autocomplete=\"off\">\n    \
         <button type=\"button\" hx-post=\"/admin/books/bulk/preview\" hx-vals='{{\"action\": \"set\"}}' hx-include=\"{sel}, #bulk-field, #bulk-value\" \
         hx-target=\"#bulk-result\" hx-swap=\"innerHTML\">{set}</button>\n    \
         <button type=\"button\" hx-post=\"/admin/books/bulk/preview\" hx-vals='{{\"action\": \"remove_tags\"}}' hx-include=\"{sel}, #bulk-value\" \
         hx-target=\"#bulk-result\" hx-swap=\"innerHTML\">{remove_tags}</button>{dangerous}\n  </div>{by_ids}\n</fieldset>\n",
        selected = e(text(locale, "selected")),
        field = e(text(locale, "field")),
        value = e(text(locale, "new_value")),
        placeholder = e(text(locale, "new_value_ph")),
        set = e(text(locale, "set")),
        remove_tags = e(remove_tags_label(locale)),
    )
}

fn delete_ids_label(locale: &str) -> &'static str {
    if locale.starts_with("en") {
        "Delete by book ID"
    } else {
        "Hapus berdasarkan ID buku"
    }
}

fn delete_ids_action(locale: &str) -> &'static str {
    if locale.starts_with("en") {
        "Delete these IDs…"
    } else {
        "Hapus ID ini…"
    }
}

fn delete_ids_hint(locale: &str) -> String {
    if locale.starts_with("en") {
        format!("Paste IDs separated by commas or spaces; at most {BULK_MAX_BOOKS} at once.")
    } else {
        format!("Tempel ID dipisah koma atau spasi; paling banyak {BULK_MAX_BOOKS} sekaligus.")
    }
}

/// The pasted-ID row shown to deleters: a textarea and the preview button that opens the shared confirmation.
fn by_ids_html(locale: &str) -> String {
    format!(
        "<div class=\"plain-actions\">\n    <label for=\"bulk-ids\">{label}</label>\n    \
         <textarea id=\"bulk-ids\" name=\"ids_text\" rows=\"2\" placeholder=\"10, 11, 12\" \
         aria-describedby=\"bulk-ids-hint\" autocomplete=\"off\" spellcheck=\"false\"></textarea>\n    \
         <button type=\"button\" class=\"plain-danger\" hx-post=\"/admin/books/bulk/preview\" \
         hx-vals='{{\"action\": \"delete_ids\"}}' hx-include=\"#bulk-ids\" hx-target=\"#bulk-result\" \
         hx-swap=\"innerHTML\">{action}</button>\n    \
         <span id=\"bulk-ids-hint\" class=\"plain-muted\">{hint}</span>\n  </div>",
        label = e(delete_ids_label(locale)),
        action = e(delete_ids_action(locale)),
        hint = e(&delete_ids_hint(locale)),
    )
}

fn lines_html(lines: &[(&str, String)]) -> String {
    lines
        .iter()
        .map(|(kind, message)| {
            format!(
                "<div class=\"flash flash-{kind}\" role=\"{}\">{}</div>",
                if *kind == "error" { "alert" } else { "status" },
                e(message)
            )
        })
        .collect()
}

fn message(locale: &str, kind: &'static str, key: &str) -> Response {
    let _ = locale;
    page(lines_html(&[(kind, key.to_owned())]), StatusCode::OK)
}

fn ids_of(form: &[(String, String)]) -> Vec<i64> {
    let mut seen = Vec::new();
    for (key, value) in form {
        if key == "ids"
            && let Ok(id) = value.parse::<i64>()
            && !seen.contains(&id)
        {
            seen.push(id);
        }
    }
    seen.truncate(BULK_MAX_BOOKS);
    seen
}

/// Why a pasted ID list was refused. Every bad input is reported: a delete never acts on part of a paste.
enum IdListError {
    Empty,
    Malformed(String),
    TooMany,
}

/// Parse comma/whitespace-separated numeric IDs from the delete-by-ID box.
///
/// The checkbox form keeps its own route (`ids_of`): a stale checkbox or an id past the cap is dropped there. A
/// paste is different: a malformed token or a list over `BULK_MAX_BOOKS` is refused whole, because silently
/// deleting a prefix could delete a book the user pasted by mistake.
fn parse_pasted_ids(raw: &str) -> Result<Vec<i64>, IdListError> {
    let mut ids: Vec<i64> = Vec::new();
    for token in raw.split(|c: char| c == ',' || c.is_whitespace()) {
        if token.is_empty() {
            continue;
        }
        if !token.chars().all(|c| c.is_ascii_digit()) {
            return Err(IdListError::Malformed(token.to_owned()));
        }
        let Ok(id) = token.parse::<i64>() else {
            return Err(IdListError::Malformed(token.to_owned()));
        };
        if !ids.contains(&id) {
            ids.push(id);
        }
        if ids.len() > BULK_MAX_BOOKS {
            return Err(IdListError::TooMany);
        }
    }
    if ids.is_empty() {
        return Err(IdListError::Empty);
    }
    Ok(ids)
}

/// A short, safe echo of a bad token for the error flash.
fn token_preview(token: &str) -> String {
    const MAX: usize = 24;
    let mut preview: String = token.chars().take(MAX).collect();
    if token.chars().nth(MAX).is_some() {
        preview.push('…');
    }
    preview
}

fn id_list_error(locale: &str, error: &IdListError) -> String {
    let english = locale.starts_with("en");
    match error {
        IdListError::Empty if english => "Paste at least one numeric book ID.".to_owned(),
        IdListError::Empty => "Tempel setidaknya satu ID buku berupa angka.".to_owned(),
        IdListError::Malformed(token) => {
            let shown = token_preview(token);
            if english {
                format!(
                    "“{shown}” is not a numeric book ID. Separate the IDs with commas or spaces."
                )
            } else {
                format!("“{shown}” bukan ID buku berupa angka. Pisahkan ID dengan koma atau spasi.")
            }
        }
        IdListError::TooMany if english => {
            format!("Delete at most {BULK_MAX_BOOKS} books at once; paste a shorter list.")
        }
        IdListError::TooMany => {
            format!(
                "Hapus paling banyak {BULK_MAX_BOOKS} buku sekaligus; tempel daftar yang lebih pendek."
            )
        }
    }
}

fn value_of<'a>(form: &'a [(String, String)], name: &str) -> &'a str {
    form.iter()
        .rev()
        .find(|(key, _)| key == name)
        .map_or("", |(_, v)| v.as_str())
}

/// The posted books this account may see, in the order posted, with titles; `skipped` counts the rest.
async fn selection(
    state: &Arc<AppState>,
    editor: &Editor,
    ids: Vec<i64>,
) -> Result<(Vec<(i64, String)>, usize), ReadFailure> {
    supported(state, editor).await?;
    let access = editor.access.clone();
    let settings = editor.settings.clone();
    let asked = ids.len();
    let found = tokio::task::spawn_blocking(move || {
        let conn = read_connection(&settings).ok()?;
        let (visible, args) = visibility(&access);
        let mut books = Vec::new();
        for id in ids {
            let mut all = args.clone();
            all.push(id.to_string());
            let title: Option<String> = conn
                .query_row(
                    &format!(
                        "SELECT b.title FROM books b WHERE {visible} AND b.id = CAST(? AS INTEGER)"
                    ),
                    params_from_iter(all.iter()),
                    |row| row.get(0),
                )
                .ok();
            if let Some(title) = title {
                books.push((id, title));
            }
        }
        Some(books)
    })
    .await
    .ok()
    .flatten()
    .ok_or(ReadFailure::Failed)?;
    let skipped = asked - found.len();
    Ok((found, skipped))
}

pub async fn preview(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let editor = match editor(&state, &headers, "/admin/books").await {
        Ok(editor) => editor,
        Err(response) => return *response,
    };
    let form = parse_form(&String::from_utf8_lossy(&body));
    let action = value_of(&form, "action").to_owned();
    if !matches!(
        action.as_str(),
        "set" | "merge" | "delete" | "remove_tags" | "delete_ids"
    ) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let l = editor.locale;
    let pasted = action == "delete_ids";
    if pasted && !editor.can_delete() {
        return message(l, "error", missing_delete_permission(l));
    }
    let ids = if pasted {
        match parse_pasted_ids(value_of(&form, "ids_text")) {
            Ok(ids) => ids,
            Err(error) => return message(l, "error", &id_list_error(l, &error)),
        }
    } else {
        ids_of(&form)
    };
    let (books, skipped) = match selection(&state, &editor, ids).await {
        Ok(found) => found,
        Err(failure) => return failure.response(),
    };
    if books.is_empty() {
        return message(l, "error", select_one(l));
    }
    if matches!(action.as_str(), "merge" | "delete" | "delete_ids") && !editor.can_delete() {
        return message(l, "error", missing_delete_permission(l));
    }
    if action == "remove_tags" {
        let names = crate::tags_remove::names_of(value_of(&form, "value"));
        if names.is_empty() {
            return message(l, "error", remove_tags_empty(l));
        }
        let (settings, ids) = (
            editor.settings.clone(),
            books.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        );
        let asked = names.clone();
        let preview = tokio::task::spawn_blocking(move || {
            let conn = read_connection(&settings).ok()?;
            crate::tags_remove::preview(&conn, &ids, &asked).ok()
        })
        .await
        .ok()
        .flatten();
        let Some(preview) = preview else {
            return message(l, "error", "Error");
        };
        return page(
            remove_tags_confirm_html(&editor, &books, skipped, &names, &preview),
            StatusCode::OK,
        );
    }
    if action == "delete" || pasted {
        return page(
            delete_confirm_html(&editor, &books, skipped),
            StatusCode::OK,
        );
    }
    if action == "merge" {
        if books.len() < 2 {
            return message(l, "error", select_two(l));
        }
        return page(
            merge_confirm_html(&editor, &books, skipped).await,
            StatusCode::OK,
        );
    }
    let Some(field) = Field::parse(value_of(&form, "field")).filter(|f| SET_FIELDS.contains(f))
    else {
        return message(l, "error", choose_field(l));
    };
    let value = value_of(&form, "value");
    page(
        confirm_html(&editor, field, value, &books, skipped),
        StatusCode::OK,
    )
}

fn remove_tags_label(locale: &str) -> &'static str {
    if locale.starts_with("en") {
        "Remove categories…"
    } else {
        "Hapus kategori…"
    }
}

fn remove_tags_empty(locale: &str) -> &'static str {
    if locale.starts_with("en") {
        "Type the categories to remove in the value box, separated by commas or semicolons."
    } else {
        "Ketik kategori yang akan dihapus pada kolom nilai, dipisah koma atau titik koma."
    }
}

/// The confirm panel: which categories exist, how many books actually lose one, and what is deleted outright.
fn remove_tags_confirm_html(
    editor: &Editor,
    books: &[(i64, String)],
    skipped: usize,
    names: &[String],
    preview: &crate::tags_remove::Removed,
) -> String {
    let l = editor.locale;
    let english = l.starts_with("en");
    let ids: String = books
        .iter()
        .map(|(id, _)| format!("<input type=\"hidden\" name=\"ids\" value=\"{id}\">"))
        .collect();
    let typed: String = names
        .iter()
        .map(|name| {
            format!(
                "<input type=\"hidden\" name=\"names\" value=\"{}\">",
                e(name)
            )
        })
        .collect();
    let missing: Vec<&String> = names
        .iter()
        .filter(|name| {
            !preview
                .found
                .iter()
                .any(|found| found.to_lowercase() == name.to_lowercase())
        })
        .collect();
    let list = |items: &[String]| {
        items
            .iter()
            .map(|n| format!("“{n}”"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let nothing = preview.links == 0;
    let question = if nothing {
        if english {
            "None of the selected books has these categories, so nothing would change.".to_owned()
        } else {
            "Tidak ada buku terpilih yang memiliki kategori ini, sehingga tidak ada yang berubah."
                .to_owned()
        }
    } else if english {
        format!(
            "Remove {} from {} of {} selected books?",
            list(&preview.found),
            preview.books.len(),
            books.len()
        )
    } else {
        format!(
            "Hapus {} dari {} dari {} buku terpilih?",
            list(&preview.found),
            preview.books.len(),
            books.len()
        )
    };
    let effects = if nothing {
        String::new()
    } else if english {
        format!(
            "<p>{} category links will be removed; {} categories nobody else uses will be deleted. Other categories of these books stay.</p>",
            preview.links, preview.deleted
        )
    } else {
        format!(
            "<p>{} tautan kategori akan dihapus; {} kategori yang tidak dipakai buku lain akan dihapus. Kategori lain pada buku ini tetap ada.</p>",
            preview.links, preview.deleted
        )
    };
    let unknown = if missing.is_empty() {
        String::new()
    } else {
        let names: Vec<String> = missing.iter().map(|n| (*n).clone()).collect();
        format!(
            "<p class=\"plain-muted\">{}</p>",
            e(&if english {
                format!("Not found in the library, ignored: {}.", list(&names))
            } else {
                format!("Tidak ada di perpustakaan, diabaikan: {}.", list(&names))
            })
        )
    };
    let skipped = if skipped > 0 {
        format!(
            "<p class=\"plain-muted\">{}</p>",
            e(&if english {
                format!("{skipped} selected books are not available and were left out.")
            } else {
                format!("{skipped} buku terpilih tidak tersedia dan dilewati.")
            })
        )
    } else {
        String::new()
    };
    let submit = if nothing {
        String::new()
    } else {
        format!(
            "<button type=\"submit\" class=\"plain-danger\">{}</button>\n    ",
            if english { "Remove" } else { "Hapus" }
        )
    };
    format!(
        "<form class=\"flash flash-warning\" hx-post=\"/admin/books/bulk/run\" hx-target=\"#bulk-result\" hx-swap=\"innerHTML\" hx-disabled-elt=\"find button\">\n  \
         <input type=\"hidden\" name=\"action\" value=\"remove_tags\">\n  <input type=\"hidden\" name=\"confirm\" value=\"yes\">\n  {ids}{typed}\n  \
         <p><strong>{question}</strong></p>\n  {effects}\n  {unknown}{skipped}\n  \
         <div class=\"plain-actions\">\n    {submit}<button type=\"button\" onclick=\"this.closest('form').remove()\">{cancel}</button>\n  </div>\n</form>",
        question = e(&question),
        cancel = e(text(l, "cancel")),
    )
}
fn select_one(locale: &str) -> &'static str {
    if locale.starts_with("en") {
        "Select at least one book."
    } else {
        "Pilih setidaknya satu buku."
    }
}

fn choose_field(locale: &str) -> &'static str {
    if locale.starts_with("en") {
        "Choose a field to change."
    } else {
        "Pilih kolom yang akan diubah."
    }
}

fn confirm_html(
    editor: &Editor,
    field: Field,
    value: &str,
    books: &[(i64, String)],
    skipped: usize,
) -> String {
    let l = editor.locale;
    let english = l.starts_with("en");
    let label = field_label(l, field);
    let ids: String = books
        .iter()
        .map(|(id, _)| format!("<input type=\"hidden\" name=\"ids\" value=\"{id}\">"))
        .collect();
    let shown: String = books
        .iter()
        .take(SHOWN)
        .map(|(id, title)| format!("<li>#{id} {}</li>", e(title)))
        .collect();
    let more = books.len().saturating_sub(SHOWN);
    let more = if more > 0 {
        format!(
            "<li class=\"plain-muted\">{}</li>",
            if english {
                format!("… and {more} more")
            } else {
                format!("… dan {more} lainnya")
            }
        )
    } else {
        String::new()
    };
    let question = if english {
        format!("Set {label} to “{value}” on {} books?", books.len())
    } else {
        format!("Ubah {label} menjadi “{value}” pada {} buku?", books.len())
    };
    let empty = if value.is_empty() {
        if english {
            format!(" The value is empty, so the existing {label} is removed.")
        } else {
            format!(" Nilainya kosong, sehingga {label} yang ada dihapus.")
        }
    } else {
        String::new()
    };
    let skipped = if skipped > 0 {
        format!(
            "<p class=\"plain-muted\">{}</p>",
            if english {
                format!("{skipped} selected books are not available and were left out.")
            } else {
                format!("{skipped} buku terpilih tidak tersedia dan dilewati.")
            }
        )
    } else {
        String::new()
    };
    format!(
        "<form class=\"flash flash-warning\" hx-post=\"/admin/books/bulk/run\" hx-target=\"#bulk-result\" hx-swap=\"innerHTML\" hx-disabled-elt=\"find button\">\n  \
         <input type=\"hidden\" name=\"action\" value=\"set\">\n  <input type=\"hidden\" name=\"confirm\" value=\"yes\">\n  \
         <input type=\"hidden\" name=\"field\" value=\"{key}\"><input type=\"hidden\" name=\"value\" value=\"{value_attr}\">\n  {ids}\n  \
         <p><strong>{question}</strong>{empty}</p>\n  <ul>{shown}{more}</ul>\n  {skipped}\n  \
         <div class=\"plain-actions\">\n    <button type=\"submit\" class=\"plain-danger\">{apply}</button>\n    \
         <button type=\"button\" onclick=\"this.closest('form').remove()\">{cancel}</button>\n  </div>\n</form>",
        key = field.key(),
        value_attr = e(value),
        question = e(&question),
        empty = e(&empty),
        apply = if english { "Apply" } else { "Terapkan" },
        cancel = e(text(l, "cancel")),
    )
}

fn missing_delete_permission(locale: &str) -> &'static str {
    if locale.starts_with("en") {
        "You are missing permissions to delete books"
    } else {
        "Anda tidak memiliki izin menghapus buku"
    }
}

fn select_two(locale: &str) -> &'static str {
    if locale.starts_with("en") {
        "Select at least two books to merge."
    } else {
        "Pilih setidaknya dua buku untuk digabungkan."
    }
}

fn choose_keep(locale: &str) -> &'static str {
    if locale.starts_with("en") {
        "Choose the book to keep."
    } else {
        "Pilih buku yang akan dipertahankan."
    }
}

fn merge_gdrive(locale: &str) -> &'static str {
    if locale.starts_with("en") {
        "Merging is not supported for Google Drive libraries."
    } else {
        "Penggabungan tidak didukung untuk pustaka Google Drive."
    }
}

fn delete_confirm_html(editor: &Editor, books: &[(i64, String)], skipped: usize) -> String {
    let l = editor.locale;
    let english = l.starts_with("en");
    let ids: String = books
        .iter()
        .map(|(id, _)| format!("<input type=\"hidden\" name=\"ids\" value=\"{id}\">"))
        .collect();
    let shown: String = books
        .iter()
        .take(SHOWN)
        .map(|(id, title)| format!("<li>#{id} {}</li>", e(title)))
        .collect();
    let more = books.len().saturating_sub(SHOWN);
    let more = if more > 0 {
        format!(
            "<li class=\"plain-muted\">{}</li>",
            e(&if english {
                format!("… and {more} more")
            } else {
                format!("… dan {more} lainnya")
            })
        )
    } else {
        String::new()
    };
    let skipped = if skipped > 0 {
        format!(
            "<p class=\"plain-muted\">{}</p>",
            e(&if english {
                format!("{skipped} selected books are not available and were left out.")
            } else {
                format!("{skipped} buku terpilih tidak tersedia dan dilewati.")
            })
        )
    } else {
        String::new()
    };
    let question = if english {
        format!(
            "Delete {} books and their files? This cannot be undone.",
            books.len()
        )
    } else {
        format!(
            "Hapus {} buku beserta berkasnya? Tindakan ini tidak dapat dibatalkan.",
            books.len()
        )
    };
    format!(
        "<form class=\"flash flash-warning\" hx-post=\"/admin/books/bulk/run\" hx-target=\"#bulk-result\" hx-swap=\"innerHTML\" hx-disabled-elt=\"find button\">\n  \
         <input type=\"hidden\" name=\"action\" value=\"delete\">\n  <input type=\"hidden\" name=\"confirm\" value=\"yes\">\n  {ids}\n  \
         <p><strong>{question}</strong></p>\n  <ul>{shown}{more}</ul>\n  {skipped}\n  \
         <div class=\"plain-actions\">\n    <button type=\"submit\" class=\"plain-danger\">{delete}</button>\n    \
         <button type=\"button\" onclick=\"this.closest('form').remove()\">{cancel}</button>\n  </div>\n</form>",
        question = e(&question),
        delete = e(text(l, "delete")),
        cancel = e(text(l, "cancel")),
    )
}

async fn merge_confirm_html(editor: &Editor, books: &[(i64, String)], skipped: usize) -> String {
    let locale = editor.locale;
    let english = locale.starts_with("en");
    let ids: String = books
        .iter()
        .map(|(id, _)| format!("<input type=\"hidden\" name=\"ids\" value=\"{id}\">"))
        .collect();
    let mut rows = String::new();
    let settings = editor.settings.clone();
    let ids_only: Vec<i64> = books.iter().map(|(id, _)| *id).collect();
    let formats: std::collections::BTreeMap<i64, Vec<String>> =
        tokio::task::spawn_blocking(move || {
            let conn = crate::settings::open_read_only(&settings.metadata_db()).ok()?;
            let mut out = std::collections::BTreeMap::new();
            for id in ids_only {
                let mut st = conn
                    .prepare("SELECT format FROM data WHERE book = ?1 ORDER BY format")
                    .ok()?;
                let fmts = st
                    .query_map([id], |r| r.get::<_, String>(0))
                    .ok()?
                    .filter_map(Result::ok)
                    .collect::<Vec<_>>();
                out.insert(id, fmts);
            }
            Some(out)
        })
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    for (index, (id, title)) in books.iter().enumerate() {
        let fmts = formats.get(id).cloned().unwrap_or_default().join(", ");
        rows.push_str(&format!(
            "<label class=\"plain-inline\"><input type=\"radio\" name=\"keep\" value=\"{id}\"{} required> #{} {}{}</label><br>",
            if index == 0 { " checked" } else { "" }, id, e(title),
            if fmts.is_empty() { String::new() } else { format!(" ({})", e(&fmts)) }
        ));
    }
    let skipped_text = if skipped == 0 {
        String::new()
    } else {
        format!(
            "<p class=\"plain-muted\">{}</p>",
            if english {
                format!("{skipped} selected books are not available and were left out.")
            } else {
                format!("{skipped} buku terpilih tidak tersedia dan dilewati.")
            }
        )
    };
    format!(
        "<form class=\"flash flash-warning\" hx-post=\"/admin/books/bulk/run\" hx-target=\"#bulk-result\" hx-swap=\"innerHTML\" hx-disabled-elt=\"find button\">
  \
         <input type=\"hidden\" name=\"action\" value=\"merge\">
  <input type=\"hidden\" name=\"confirm\" value=\"yes\">
  {ids}
  \
         <p><strong>{}</strong></p>
  <fieldset><legend>{}</legend>{rows}</fieldset>
  {skipped_text}
  \
         <div class=\"plain-actions\"><button type=\"submit\" class=\"plain-danger\">{}</button> \
         <button type=\"button\" onclick=\"this.closest('form').remove()\">{}</button></div>
</form>",
        e(&if english { format!("Merge {} books into one. The other books are deleted after their formats are copied over.",books.len()) }
        else { format!("Gabungkan {} buku menjadi satu. Buku lain dihapus setelah formatnya disalin.", books.len()) }),
        e(if english { "Keep this book" } else { "Pertahankan buku ini" }),
        if english { "Merge" } else { "Gabungkan" },
        e(text(locale,"cancel")),
    )
}

pub async fn run(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    let editor = match editor(&state, &headers, "/admin/books").await {
        Ok(editor) => editor,
        Err(response) => return *response,
    };
    let form = parse_form(&String::from_utf8_lossy(&body));
    let action = value_of(&form, "action").to_owned();
    if !matches!(
        action.as_str(),
        "archive" | "unarchive" | "set" | "delete" | "merge" | "remove_tags"
    ) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let header_token = headers
        .get("x-csrftoken")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let mut with_token = form.clone();
    if !header_token.is_empty() {
        with_token.push(("csrf_token".to_owned(), header_token));
    }
    let l = editor.locale;
    if !csrf_ok(&state, &headers, &with_token, &editor.secret, now()).await {
        return (StatusCode::BAD_REQUEST, text(l, "csrf")).into_response();
    }
    let english = l.starts_with("en");
    if matches!(action.as_str(), "set" | "delete" | "merge" | "remove_tags")
        && value_of(&form, "confirm") != "yes"
    {
        return message(
            l,
            "error",
            if english {
                "This action needs to be confirmed first."
            } else {
                "Tindakan ini perlu dikonfirmasi dulu."
            },
        );
    }
    let (books, skipped) = match selection(&state, &editor, ids_of(&form)).await {
        Ok(found) => found,
        Err(failure) => return failure.response(),
    };
    if books.is_empty() {
        return message(l, "error", select_one(l));
    }
    let ids: Vec<i64> = books.iter().map(|(id, _)| *id).collect();
    let mut lines: Vec<(&str, String)> = Vec::new();
    if action == "merge" {
        if !editor.can_delete() {
            return message(l, "error", missing_delete_permission(l));
        }
        let Some(keep) = value_of(&form, "keep").parse::<i64>().ok() else {
            return message(l, "error", choose_keep(l));
        };
        if !ids.contains(&keep) || ids.len() < 2 {
            return message(l, "error", choose_keep(l));
        }
        if editor.settings.use_google_drive {
            return message(l, "error", merge_gdrive(l));
        }
        let sources: Vec<i64> = ids.iter().copied().filter(|id| *id != keep).collect();
        let (settings, app_db) = (editor.settings.clone(), state.app_db.clone());
        let manticore = std::env::var("MANTICORE_URL")
            .ok()
            .filter(|url| !url.is_empty());
        let (ip, actor) = (client_ip(&headers), editor.access.id);
        let outcome = tokio::task::spawn_blocking(move || {
            let metadata_db = settings.metadata_db();
            let cx = crate::books_merge::Context {
                library: settings.book_path(),
                metadata_db: &metadata_db,
                app_db: &app_db,
                manticore: manticore.as_deref(),
                unicode: settings.unicode_filename,
                actor,
                ip: &ip,
            };
            crate::books_merge::merge_books(&cx, keep, &sources)
        })
        .await;
        match outcome {
            Ok(Ok(done)) => {
                let mut lines: Vec<(&str, String)> = Vec::new();
                if done.count > 0 {
                    lines.push((
                        "success",
                        if english {
                            format!("Merged {} books into #{}.", done.count, done.target)
                        } else {
                            format!("{} buku digabungkan ke #{}.", done.count, done.target)
                        },
                    ));
                }
                lines.extend(
                    done.errors
                        .into_iter()
                        .map(|(title, error)| ("error", format!("{title}: {error}"))),
                );
                if skipped > 0 {
                    lines.push((
                        "error",
                        if english {
                            format!("{skipped} selected books were not available and were skipped.")
                        } else {
                            format!("{skipped} buku terpilih tidak tersedia dan dilewati.")
                        },
                    ));
                }
                if !done.sources.is_empty() {
                    let mut response = page(lines_html(&lines), StatusCode::OK);
                    response
                        .headers_mut()
                        .insert("hx-trigger", HeaderValue::from_static("books-changed"));
                    return response;
                }
                return page(lines_html(&lines), StatusCode::OK);
            }
            Ok(Err(error)) => return message(l, "error", &error),
            Err(error) => {
                tracing::error!("bulk merge task failed: {error}");
                return message(l, "error", "Error");
            }
        }
    }
    if action == "delete" {
        if !editor.can_delete() {
            return message(
                l,
                "error",
                if english {
                    "You are missing permissions to delete books"
                } else {
                    "Anda tidak memiliki izin menghapus buku"
                },
            );
        }
        let (settings, app_db) = (editor.settings.clone(), state.app_db.clone());
        let manticore = std::env::var("MANTICORE_URL")
            .ok()
            .filter(|url| !url.is_empty());
        let todo = ids.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            crate::books_delete::delete_books(
                settings.book_path(),
                &settings.metadata_db(),
                &app_db,
                manticore.as_deref(),
                &todo,
            )
        })
        .await;
        match outcome {
            Ok(Ok(done)) => {
                if !done.deleted.is_empty() {
                    let (app_db, user, ip) =
                        (state.app_db.clone(), editor.access.id, client_ip(&headers));
                    let deleted = done.deleted.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        crate::books_delete::audit(&app_db, user, &ip, &deleted);
                    })
                    .await;
                    lines.push((
                        "success",
                        if english {
                            format!("Deleted {} books.", done.deleted.len())
                        } else {
                            format!("{} buku dihapus.", done.deleted.len())
                        },
                    ));
                }
                lines.extend(done.lines);
            }
            Ok(Err(error)) => {
                tracing::error!("bulk delete failed: {error}");
                lines.push(("error", error));
            }
            Err(error) => {
                tracing::error!("bulk delete task failed: {error}");
                lines.push(("error", "Error".to_owned()));
            }
        }
    } else if action == "remove_tags" {
        let names = crate::tags_remove::names_of(
            &form
                .iter()
                .filter(|(k, _)| k == "names")
                .map(|(_, v)| v.as_str())
                .collect::<Vec<_>>()
                .join(";"),
        );
        if names.is_empty() {
            return message(l, "error", remove_tags_empty(l));
        }
        let (settings, app_db) = (editor.settings.clone(), state.app_db.clone());
        let (todo, asked) = (ids.clone(), names.clone());
        let outcome = tokio::task::spawn_blocking(move || {
            let mut conn = crate::authors::open_library(
                &settings.metadata_db(),
                Some(crate::bookedit::title_regex(&app_db)),
            )?;
            crate::tags_remove::remove(&mut conn, &todo, &asked)
        })
        .await;
        match outcome {
            Ok(Ok(done)) => {
                if !done.books.is_empty() {
                    audit_edit(&state, &editor, &headers, Field::Tags, &done.books).await;
                }
                lines.push((
                    "success",
                    if english {
                        format!(
                            "Removed {} category links from {} books; {} unused categories deleted.",
                            done.links, done.books.len(), done.deleted
                        )
                    } else {
                        format!(
                            "{} tautan kategori dihapus dari {} buku; {} kategori yang tidak terpakai dihapus.",
                            done.links, done.books.len(), done.deleted
                        )
                    },
                ));
            }
            Ok(Err(error)) => {
                tracing::error!("bulk category removal failed: {error}");
                lines.push(("error", error.to_string()));
            }
            Err(error) => {
                tracing::error!("bulk category removal task failed: {error}");
                lines.push(("error", "Error".to_owned()));
            }
        }
    } else if action == "set" {
        let Some(field) = Field::parse(value_of(&form, "field")).filter(|f| SET_FIELDS.contains(f))
        else {
            return message(l, "error", choose_field(l));
        };
        let value = value_of(&form, "value").to_owned();
        let label = field_label(l, field);
        let mut failures: Vec<String> = Vec::new();
        for id in &ids {
            if let Err(error) = run_save(&state, &editor, *id, field, &value).await
                && !failures.contains(&error)
            {
                failures.push(error);
            }
        }
        if failures.is_empty() {
            audit_edit(&state, &editor, &headers, field, &ids).await;
            lines.push((
                "success",
                if english {
                    format!("Changed {label} on {} books.", ids.len())
                } else {
                    format!("{label} diubah pada {} buku.", ids.len())
                },
            ));
        } else {
            for failure in failures {
                lines.push((
                    "error",
                    if english {
                        format!("Could not change {label}: {failure}")
                    } else {
                        format!("Tidak dapat mengubah {label}: {failure}")
                    },
                ));
            }
        }
    } else {
        let archive = action == "archive";
        let (app_db, user, ip) = (state.app_db.clone(), editor.access.id, client_ip(&headers));
        let todo = ids.clone();
        let done = tokio::task::spawn_blocking(move || {
            for id in todo {
                authdb::set_archived(&app_db, user, id, archive)?;
                let details = format!(
                    "Book archive status set to: {}",
                    if archive { "True" } else { "False" }
                );
                authdb::audit_resource(
                    &app_db,
                    user,
                    "edit",
                    "book",
                    Some(&id.to_string()),
                    &details,
                    &ip,
                );
            }
            Ok::<(), rusqlite::Error>(())
        })
        .await;
        match done {
            Ok(Ok(())) => lines.push((
                "success",
                match (archive, english) {
                    (true, true) => format!("Archived {} books.", ids.len()),
                    (true, false) => format!("{} buku diarsipkan.", ids.len()),
                    (false, true) => format!("Unarchived {} books.", ids.len()),
                    (false, false) => format!("{} buku dikeluarkan dari arsip.", ids.len()),
                },
            )),
            _ => lines.push(("error", "Error".to_owned())),
        }
    }
    if skipped > 0 {
        lines.push((
            "error",
            if english {
                format!("{skipped} selected books were not available and were skipped.")
            } else {
                format!("{skipped} buku terpilih tidak tersedia dan dilewati.")
            },
        ));
    }
    let mut response = page(lines_html(&lines), StatusCode::OK);
    response
        .headers_mut()
        .insert("hx-trigger", HeaderValue::from_static("books-changed"));
    response
}
