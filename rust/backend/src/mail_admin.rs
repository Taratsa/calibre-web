//! `/admin/mailsettings`: the SMTP settings page. Port of `edit_mailsettings` and `update_mailsettings` in
//! `cps/admin.py`.
//!
//! What changed on purpose, and why:
//! - "Save and Send Test Email" sends the message here (60 s SMTP timeout) and reports the result, instead of queuing a
//!   task on Flask's worker and telling the administrator to watch `/tasks`;
//! - the Gmail transport is not edited here: switching to it needs Google's OAuth flow (`services.gmail`), so a page for
//!   an account that already uses it stays on Flask and the form says so;
//! - an empty password field keeps the stored one (Flask's behaviour), and a new password is sealed with the app's
//!   `.key` exactly as `config_sql` seals it, so Flask reads it back.

use crate::admin::{Admin, require_admin};
use crate::download::escape_html as e;
use crate::twofa::{client_ip, csrf_ok, now, parse_form, redirect};
use crate::{AppState, auth_page, authdb, mailer, secretbox};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use rusqlite::OptionalExtension;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

const FORBIDDEN: (&str, &str) = (
    "Only administrators can change the mail settings.",
    "Hanya administrator yang dapat mengubah pengaturan email.",
);

pub fn routes() -> Router<Arc<AppState>> {
    Router::new().route("/admin/mailsettings", get(show).post(save))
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
    server: String,
    port: i64,
    use_ssl: i64,
    login: String,
    /// The sealed column; `None` when no password is stored.
    password_sealed: Option<String>,
    from: String,
    /// Bytes.
    size: i64,
    server_type: i64,
}

fn load(app_db: &Path) -> rusqlite::Result<Option<Stored>> {
    let conn = crate::settings::open_read_only(app_db)?;
    conn.query_row(
        "SELECT mail_server, mail_port, mail_use_ssl, mail_login, mail_password_e, mail_from, mail_size,
                mail_server_type
         FROM settings LIMIT 1",
        [],
        |row| {
            Ok(Stored {
                server: row.get::<_, Option<String>>(0)?.unwrap_or_default(),
                port: row.get::<_, Option<i64>>(1)?.unwrap_or(25),
                use_ssl: row.get::<_, Option<i64>>(2)?.unwrap_or(0),
                login: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                password_sealed: row
                    .get::<_, Option<String>>(4)?
                    .filter(|value| !value.is_empty()),
                from: row.get::<_, Option<String>>(5)?.unwrap_or_default(),
                size: row.get::<_, Option<i64>>(6)?.unwrap_or(25 * 1024 * 1024),
                server_type: row.get::<_, Option<i64>>(7)?.unwrap_or(0),
            })
        },
    )
    .optional()
}

/// The signed-in account's address; the test mail goes there, as Flask's `current_user.email` does.
fn account_email(app_db: &Path, user: i64) -> Option<String> {
    crate::settings::open_read_only(app_db)
        .ok()?
        .query_row("SELECT email FROM user WHERE id = ?1", [user], |row| {
            row.get::<_, Option<String>>(0)
        })
        .ok()
        .flatten()
        .filter(|email| !email.trim().is_empty())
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

fn page_body(admin: &Admin, csrf: &str, stored: &Stored, notice: Option<(&str, bool)>) -> String {
    let locale = admin.locale;
    let mut body = format!(
        "<h1 class=\"plain-title\">{}</h1>\n",
        e(t(
            locale,
            "Edit Email Server Settings",
            "Ubah Pengaturan Server Email"
        ))
    );
    if let Some((message, is_error)) = notice {
        body.push_str(&format!(
            "<p class=\"flash flash-{}\" role=\"{}\" id=\"mail-result\">{}</p>\n",
            if is_error { "error" } else { "success" },
            if is_error { "alert" } else { "status" },
            e(message)
        ));
    }
    if stored.server_type != 0 {
        body.push_str(&format!(
            "<p class=\"flash flash-error\" role=\"alert\">{}</p>\n",
            e(t(
                locale,
                "This account sends mail through Gmail; those settings stay on the Flask page.",
                "Akun ini mengirim email lewat Gmail; pengaturannya tetap di halaman Flask."
            ))
        ));
        return body;
    }
    body.push_str(&format!(
        "<form method=\"post\" action=\"/admin/mailsettings\" class=\"plain-section\" autocomplete=\"off\">\
         <input type=\"hidden\" name=\"csrf_token\" value=\"{csrf}\">\n",
        csrf = e(csrf)
    ));
    body.push_str(&field(
        t(locale, "SMTP Hostname", "Nama Host SMTP"),
        "mail_server",
        &stored.server,
        "text",
        " required",
    ));
    body.push_str(&field(
        t(locale, "SMTP Port", "Port SMTP"),
        "mail_port",
        &stored.port.to_string(),
        "number",
        " min=\"1\" max=\"65535\" step=\"1\" required",
    ));
    body.push_str(&format!(
        "<label for=\"mail_use_ssl\">{label}<select id=\"mail_use_ssl\" name=\"mail_use_ssl\">{none}{starttls}{ssl}</select></label>\n",
        label = e(t(locale, "Encryption", "Enkripsi")),
        none = option("0", t(locale, "None", "Tidak ada"), stored.use_ssl == 0),
        starttls = option("1", "STARTTLS", stored.use_ssl == 1),
        ssl = option("2", "SSL/TLS", stored.use_ssl == 2),
    ));
    body.push_str(&field(
        t(locale, "SMTP Login", "Login SMTP"),
        "mail_login",
        &stored.login,
        "text",
        "",
    ));
    body.push_str(&format!(
        "<label for=\"mail_password_e\">{label}<input id=\"mail_password_e\" name=\"mail_password_e\" type=\"password\" value=\"\" autocomplete=\"new-password\"{placeholder}></label>\n",
        label = e(t(locale, "SMTP Password", "Kata Sandi SMTP")),
        placeholder = if stored.password_sealed.is_some() {
            format!(
                " placeholder=\"{}\"",
                e(t(locale, "(stored; leave blank to keep)", "(tersimpan; kosongkan untuk mempertahankan)"))
            )
        } else {
            String::new()
        },
    ));
    body.push_str(&field(
        t(locale, "From Email", "Email Pengirim"),
        "mail_from",
        &stored.from,
        "text",
        " required",
    ));
    body.push_str(&field(
        &format!(
            "{} (MB)",
            t(locale, "Attachment Size Limit", "Batas Ukuran Lampiran")
        ),
        "mail_size",
        &(stored.size / 1024 / 1024).to_string(),
        "number",
        " min=\"1\" max=\"600\" step=\"1\" required",
    ));
    body.push_str(&format!(
        "<div class=\"plain-actions\"><button type=\"submit\" name=\"submit\" value=\"submit\">{save}</button>\
         <button type=\"submit\" name=\"test\" value=\"test\">{test}</button>\
         <a class=\"button\" href=\"/admin/view\">{back}</a></div>\n</form>\n",
        save = e(t(locale, "Save", "Simpan")),
        test = e(t(locale, "Save and Send Test Email", "Simpan dan Kirim Email Uji")),
        back = e(t(locale, "Back", "Kembali")),
    ));
    body
}

async fn show(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let admin = match require_admin(&state, &headers, "/admin/mailsettings", FORBIDDEN).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let app_db = state.app_db.clone();
    let stored = match blocking(move || load(&app_db).map_err(|error| error.to_string())).await {
        Ok(Some(stored)) => stored,
        other => {
            let message = match other {
                Ok(None) | Ok(Some(_)) => "no settings row".to_owned(),
                Err(error) => error,
            };
            return html(
                auth_page::notice_page(
                    &admin.settings.title,
                    admin.locale,
                    t(
                        admin.locale,
                        "Cannot read the mail settings",
                        "Tidak dapat membaca pengaturan email",
                    ),
                    &message,
                    Some(("/admin/view", t(admin.locale, "Admin", "Admin"))),
                ),
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    };
    let csrf = crate::admin::csrf_value(&admin, &headers);
    let notice = match (query.get("error"), query.get("done"), query.get("sent")) {
        (Some(error), _, _) => Some((error.as_str(), true)),
        (_, Some(_), _) => Some((
            t(
                admin.locale,
                "Email server settings saved",
                "Pengaturan server email disimpan",
            ),
            false,
        )),
        (_, _, Some(_)) => Some((
            t(
                admin.locale,
                "Settings saved and the test email was sent",
                "Pengaturan disimpan dan email uji terkirim",
            ),
            false,
        )),
        (None, None, None) => None,
    };
    let body = page_body(&admin, &csrf, &stored, notice);
    let page = auth_page::layout(
        &admin.settings.title,
        admin.locale,
        t(
            admin.locale,
            "Edit Email Server Settings",
            "Ubah Pengaturan Server Email",
        ),
        &body,
        None,
        Some(&admin.name),
    );
    html(page, StatusCode::OK)
}

fn integer(form: &[(String, String)], name: &str) -> Option<i64> {
    form.iter()
        .rev()
        .find(|(key, _)| key == name)
        .and_then(|(_, value)| value.trim().parse().ok())
}

fn string(form: &[(String, String)], name: &str) -> Option<String> {
    form.iter()
        .rev()
        .find(|(key, _)| key == name)
        .map(|(_, value)| crate::filename::strip_whitespaces(value).to_owned())
}

async fn save(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    let admin = match require_admin(&state, &headers, "/admin/mailsettings", FORBIDDEN).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let form = parse_form(&String::from_utf8_lossy(&body));
    let secret = state.secret(&admin.settings);
    if !csrf_ok(&state, &headers, &form, &secret, now()).await {
        return redirect_303("/admin/mailsettings?error=csrf");
    }
    if form
        .iter()
        .any(|(key, _)| key == "gmail" || key == "invalidate")
    {
        return redirect_303("/admin/mailsettings?error=Gmail+is+managed+by+Flask");
    }
    let locale = admin.locale;
    let fail = |message: String| {
        let encoded: String = form_urlencoded::byte_serialize(message.as_bytes()).collect();
        redirect_303(&format!("/admin/mailsettings?error={encoded}"))
    };
    let Some(server) = string(&form, "mail_server").filter(|value| !value.is_empty()) else {
        return fail(
            t(
                locale,
                "SMTP hostname is required",
                "Nama host SMTP wajib diisi",
            )
            .to_owned(),
        );
    };
    let Some(port) = integer(&form, "mail_port").filter(|port| (1..=65535).contains(port)) else {
        return fail(t(locale, "Invalid SMTP port", "Port SMTP tidak valid").to_owned());
    };
    let Some(use_ssl) = integer(&form, "mail_use_ssl").filter(|value| (0..=2).contains(value))
    else {
        return fail(t(locale, "Invalid encryption", "Enkripsi tidak valid").to_owned());
    };
    let Some(from) = string(&form, "mail_from").filter(|value| !value.is_empty()) else {
        return fail(
            t(
                locale,
                "From email is required",
                "Email pengirim wajib diisi",
            )
            .to_owned(),
        );
    };
    let Some(size) = integer(&form, "mail_size").filter(|size| (1..=600).contains(size)) else {
        return fail(
            t(
                locale,
                "Invalid attachment size",
                "Ukuran lampiran tidak valid",
            )
            .to_owned(),
        );
    };
    let login = string(&form, "mail_login").unwrap_or_default();
    let password = string(&form, "mail_password_e").filter(|value| !value.is_empty());
    let app_db = state.app_db.clone();
    let user = admin.id;
    let ip = client_ip(&headers);
    let write = {
        let (server, from, login) = (server.clone(), from.clone(), login.clone());
        blocking(move || {
            let sealed = match &password {
                Some(password) => {
                    let box_seal = secretbox::SecretBox::from_app_db(&app_db)
                        .ok_or("cannot read the app's .key file")?;
                    Some(box_seal.seal(password))
                }
                None => None,
            };
            let mut conn = authdb::open(&app_db).map_err(|error| error.to_string())?;
            let tx = conn.transaction().map_err(|error| error.to_string())?;
            tx.execute(
                "UPDATE settings SET mail_server = ?1, mail_port = ?2, mail_use_ssl = ?3, mail_login = ?4,
                        mail_from = ?5, mail_size = ?6
                 WHERE id = (SELECT id FROM settings LIMIT 1)",
                rusqlite::params![server, port, use_ssl, login, from, size * 1024 * 1024],
            )
            .map_err(|error| error.to_string())?;
            if let Some(sealed) = sealed {
                tx.execute(
                    "UPDATE settings SET mail_password_e = ?1 WHERE id = (SELECT id FROM settings LIMIT 1)",
                    [&sealed],
                )
                .map_err(|error| error.to_string())?;
            }
            authdb::touch_external(&tx).map_err(|error| error.to_string())?;
            tx.commit().map_err(|error| error.to_string())?;
            authdb::audit_resource(
                &app_db,
                user,
                "edit",
                "config",
                Some("mail"),
                "Email server settings updated",
                &ip,
            );
            Ok::<_, String>(())
        })
        .await
    };
    if let Err(message) = write {
        return fail(message);
    }
    if form.iter().any(|(key, _)| key == "test") {
        let app_db = state.app_db.clone();
        let Some(recipient) = blocking(move || account_email(&app_db, user)).await else {
            return fail(
                t(
                    locale,
                    "This account has no email address to send the test to",
                    "Akun ini tidak punya alamat email untuk menerima uji",
                )
                .to_owned(),
            );
        };
        let settings = blocking({
            let app_db = state.app_db.clone();
            move || mailer::load(&app_db).ok().flatten()
        })
        .await;
        let Some(settings) = settings else {
            return fail(
                t(
                    locale,
                    "Cannot read the mail settings",
                    "Tidak dapat membaca pengaturan email",
                )
                .to_owned(),
            );
        };
        let sent = tokio::time::timeout(
            std::time::Duration::from_secs(70),
            mailer::send(
                &settings,
                &recipient,
                "Calibre-Web Test Email",
                "This Email has been sent via Calibre-Web.".to_owned(),
            ),
        )
        .await;
        return match sent {
            Ok(Ok(())) => {
                tracing::info!("test email sent to {recipient} by {}", admin.name);
                redirect_303("/admin/mailsettings?sent=1")
            }
            Ok(Err(error)) => fail(error),
            Err(_) => fail(
                t(
                    locale,
                    "The mail server did not answer in time",
                    "Server email tidak menjawab tepat waktu",
                )
                .to_owned(),
            ),
        };
    }
    redirect_303("/admin/mailsettings?done=1")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_and_strings_follow_the_form() {
        let form = vec![
            ("mail_port".to_owned(), "587".to_owned()),
            ("mail_size".to_owned(), "25".to_owned()),
            ("mail_server".to_owned(), "  smtp.example.org ".to_owned()),
            ("mail_port".to_owned(), "465".to_owned()),
        ];
        // The LAST value wins, as Flask's `request.form.to_dict()` does.
        assert_eq!(integer(&form, "mail_port"), Some(465));
        assert_eq!(
            string(&form, "mail_server").as_deref(),
            Some("smtp.example.org")
        );
        assert_eq!(integer(&form, "mail_use_ssl"), None);
    }
}
