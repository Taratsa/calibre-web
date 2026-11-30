//! `/admin/scheduledtasks`: scheduled-task settings owned by the Rust queue.
//!
//! Port of `edit_scheduledtasks` / `update_scheduledtasks` in `cps/admin.py`. The form is deliberately server-rendered:
//! values are validated and committed in one transaction, `touch_external` tells Flask to reload its cached config, and
//! the in-process queue's scheduler generation is bumped so the next scheduler wiring sees the new window. Timed task
//! dispatch is implemented in the next queue slice; this page never claims that a task ran.

use crate::admin::{csrf_value, require_admin};
use crate::twofa::{client_ip, csrf_ok, now, parse_form, redirect};
use crate::{AppState, auth_page, authdb};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use std::collections::HashMap;
use std::sync::Arc;

const FORBIDDEN: (&str, &str) = (
    "Only administrators can change scheduled tasks.",
    "Hanya administrator yang dapat mengubah tugas terjadwal.",
);

pub fn routes() -> Router<Arc<AppState>> {
    Router::new().route("/admin/scheduledtasks", get(show).post(save))
}

fn t(locale: &str, en: &'static str, id: &'static str) -> &'static str {
    if locale.starts_with("en") { en } else { id }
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

fn option(value: i64, label: &str, selected: bool) -> String {
    format!(
        "<option value=\"{value}\"{}>{}</option>",
        if selected { " selected" } else { "" },
        crate::download::escape_html(label)
    )
}

fn body(
    title: &str,
    locale: &str,
    csrf: &str,
    settings: &crate::settings::Settings,
    notice: Option<(&str, bool)>,
) -> String {
    let mut out = format!(
        "<h1 class=\"plain-title\">{}</h1>\n",
        crate::download::escape_html(t(
            locale,
            "Edit Scheduled Tasks Settings",
            "Ubah Pengaturan Tugas Terjadwal"
        ))
    );
    if let Some((message, error)) = notice {
        out.push_str(&format!(
            "<p class=\"flash flash-{}\" role=\"{}\" id=\"schedule-result\">{}</p>\n",
            if error { "error" } else { "success" },
            if error { "alert" } else { "status" },
            crate::download::escape_html(message)
        ));
    }
    let start_options: String = (0..24)
        .map(|hour| {
            let label = format!("{hour:02}:00");
            option(hour, &label, hour == settings.schedule_start_time)
        })
        .collect();
    let duration_options: String = (5..=60)
        .step_by(5)
        .map(|minutes| {
            let label = if minutes < 60 {
                format!("{minutes} minutes")
            } else {
                "1 hour".to_owned()
            };
            option(minutes, &label, minutes == settings.schedule_duration)
        })
        .collect();
    let checked = |value: bool| if value { " checked" } else { "" };
    out.push_str(&format!(
        "<form method=\"post\" action=\"/admin/scheduledtasks\" class=\"plain-section\" autocomplete=\"off\">\
         <input type=\"hidden\" name=\"csrf_token\" value=\"{}\">\n\
         <label for=\"schedule_start_time\">{}</label><select id=\"schedule_start_time\" name=\"schedule_start_time\">{}</select>\n\
         <label for=\"schedule_duration\">{}</label><select id=\"schedule_duration\" name=\"schedule_duration\">{}</select>\n\
         <p><label class=\"plain-inline\"><input type=\"checkbox\" name=\"schedule_generate_book_covers\"{}> {}</label></p>\n\
         <p><label class=\"plain-inline\"><input type=\"checkbox\" name=\"schedule_reconnect\"{}> {}</label></p>\n\
         <p><label class=\"plain-inline\"><input type=\"checkbox\" name=\"schedule_metadata_backup\"{}> {}</label></p>\n\
         <p><label class=\"plain-inline\"><input type=\"checkbox\" name=\"schedule_ocr_scan\"{}> {}</label></p>\n\
         <div class=\"plain-actions\"><button type=\"submit\">{}</button><a class=\"button\" href=\"/admin/view\">{}</a></div>\n</form>",
        crate::download::escape_html(csrf),
        crate::download::escape_html(t(locale, "Start Time", "Waktu Mulai")),
        start_options,
        crate::download::escape_html(t(locale, "Maximum Duration", "Durasi Maksimum")),
        duration_options,
        checked(settings.schedule_generate_book_covers),
        crate::download::escape_html(t(locale, "Generate Thumbnails", "Buat Thumbnail")),
        checked(settings.schedule_reconnect),
        crate::download::escape_html(t(locale, "Reconnect Calibre Database", "Hubungkan Ulang Basis Data Calibre")),
        checked(settings.schedule_metadata_backup),
        crate::download::escape_html(t(locale, "Generate Metadata Backup Files", "Buat Berkas Cadangan Metadata")),
        checked(settings.schedule_ocr_scan),
        crate::download::escape_html(t(locale, "Precompute OCR Cache", "Proses Cache OCR")),
        crate::download::escape_html(t(locale, "Save", "Simpan")),
        crate::download::escape_html(t(locale, "Cancel", "Batal")),
    ));
    let _ = title;
    out
}

async fn show(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let admin = match require_admin(&state, &headers, "/admin/scheduledtasks", FORBIDDEN).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let csrf = csrf_value(&admin, &headers);
    let notice = query
        .get("error")
        .map(|error| (error.as_str(), true))
        .or_else(|| {
            query.get("done").map(|_| {
                (
                    t(
                        admin.locale,
                        "Scheduled tasks settings updated",
                        "Pengaturan tugas terjadwal diperbarui",
                    ),
                    false,
                )
            })
        });
    let page = auth_page::layout(
        &admin.settings.title,
        admin.locale,
        t(
            admin.locale,
            "Edit Scheduled Tasks Settings",
            "Ubah Pengaturan Tugas Terjadwal",
        ),
        &body(
            &admin.settings.title,
            admin.locale,
            &csrf,
            &admin.settings,
            notice,
        ),
        None,
        Some(&admin.name),
    );
    html(page, StatusCode::OK)
}

fn field<'a>(form: &'a [(String, String)], key: &str) -> Option<&'a str> {
    form.iter()
        .rev()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.as_str())
}

fn integer(form: &[(String, String)], key: &str) -> Option<i64> {
    field(form, key)?.parse().ok()
}

fn checked_field(form: &[(String, String)], key: &str) -> i64 {
    i64::from(field(form, key).is_some_and(|value| value == "on" || value == "1"))
}

async fn save(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    let admin = match require_admin(&state, &headers, "/admin/scheduledtasks", FORBIDDEN).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let form = parse_form(&String::from_utf8_lossy(&body));
    if !csrf_ok(&state, &headers, &form, &admin.secret, now()).await {
        return redirect_303("/admin/scheduledtasks?error=csrf");
    }
    let locale = admin.locale;
    let Some(start) =
        integer(&form, "schedule_start_time").filter(|value| (0..=23).contains(value))
    else {
        return redirect_303("/admin/scheduledtasks?error=Invalid+start+time");
    };
    let Some(duration) =
        integer(&form, "schedule_duration").filter(|value| (1..=60).contains(value))
    else {
        return redirect_303("/admin/scheduledtasks?error=Invalid+duration");
    };
    let app_db = state.app_db.clone();
    let user = admin.id;
    let ip = client_ip(&headers);
    let values = (
        start,
        duration,
        checked_field(&form, "schedule_generate_book_covers"),
        checked_field(&form, "schedule_generate_series_covers"),
        checked_field(&form, "schedule_reconnect"),
        checked_field(&form, "schedule_metadata_backup"),
        checked_field(&form, "schedule_ocr_scan"),
    );
    let result = tokio::task::spawn_blocking(move || {
        let mut connection = authdb::open(&app_db).map_err(|error| error.to_string())?;
        let tx = connection
            .transaction()
            .map_err(|error| error.to_string())?;
        tx.execute(
            "UPDATE settings SET schedule_start_time = ?1, schedule_duration = ?2,
                    schedule_generate_book_covers = ?3, schedule_generate_series_covers = ?4,
                    schedule_reconnect = ?5, schedule_metadata_backup = ?6, schedule_ocr_scan = ?7
             WHERE id = (SELECT id FROM settings LIMIT 1)",
            rusqlite::params![
                values.0, values.1, values.2, values.3, values.4, values.5, values.6
            ],
        )
        .map_err(|error| error.to_string())?;
        authdb::touch_external(&tx).map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())?;
        authdb::audit_resource(
            &app_db,
            user,
            "edit",
            "config",
            Some("scheduled_tasks"),
            "Scheduled tasks settings updated",
            &ip,
        );
        Ok::<(), String>(())
    })
    .await;
    match result {
        Ok(Ok(())) => {
            // Re-read settings on the next request; this is the queue's scheduler re-arm point.
            let _ = state.settings().await;
            redirect_303("/admin/scheduledtasks?done=1")
        }
        Ok(Err(_)) | Err(_) => {
            let message = t(
                locale,
                "Could not save scheduled tasks",
                "Tidak dapat menyimpan tugas terjadwal",
            );
            let encoded: String = form_urlencoded::byte_serialize(message.as_bytes()).collect();
            redirect_303(&format!("/admin/scheduledtasks?error={encoded}"))
        }
    }
}
