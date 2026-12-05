//! `/me`: the signed-in user's local profile.
//!
//! LDAP/OAuth, reverse-proxy authentication and Kobo shelf synchronisation are inactive in this build: a library that
//! turns one on answers 501 (`no-store`) instead of the profile. The local-login path uses the same plain form and
//! database fields as `plain_user_edit.html`. Any other method is `405 Method Not Allowed`.

use crate::AppState;
use crate::auth_page;
use crate::authdb;
use crate::password;
use crate::session;
use crate::settings::Settings;
use crate::twofa::{self, client_ip, csrf_ok, now, page, parse_form, redirect};
use crate::userrules::{self, DETAIL_RANDOM, ROLE_ADMIN, ROLE_ANONYMOUS, ROLE_PASSWD, SIDEBAR};
use crate::users_admin;
use crate::users_db::{self, EditorSettings, Update, User};
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use std::path::PathBuf;
use std::sync::Arc;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new().route("/me", get(show).post(save).fallback(other_method))
}

/// Flask's `/me` accepts GET (and HEAD/OPTIONS) and POST only.
async fn other_method() -> Response {
    let mut response = (StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed\n").into_response();
    response.headers_mut().insert(
        header::ALLOW,
        HeaderValue::from_static("GET, HEAD, OPTIONS, POST"),
    );
    response
}

/// 501: LDAP/OAuth login, reverse-proxy login or Kobo shelf sync is switched on, and this build serves none of them.
fn not_supported() -> Response {
    let mut response = (
        StatusCode::NOT_IMPLEMENTED,
        "This library's login or Kobo configuration is not supported by this build\n",
    )
        .into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// The settings and editor flags of a plain local-login library; `Err` is the 501 for any other kind.
async fn local_profile(
    state: &Arc<AppState>,
) -> Result<(Arc<Settings>, EditorSettings), Box<Response>> {
    let settings = state.settings().await.map_err(|error| {
        tracing::error!("profile settings unavailable: {error}");
        Box::new(StatusCode::SERVICE_UNAVAILABLE.into_response())
    })?;
    if settings.login_type != 0 || settings.reverse_proxy_login {
        return Err(Box::new(not_supported()));
    }
    let app_db = state.app_db.clone();
    let editor = tokio::task::spawn_blocking(move || users_db::editor_settings(&app_db))
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or_else(|| Box::new(StatusCode::SERVICE_UNAVAILABLE.into_response()))?;
    if editor.kobo_sync {
        return Err(Box::new(not_supported()));
    }
    Ok((settings, editor))
}

async fn current_user(
    state: &Arc<AppState>,
    settings: &Settings,
    headers: &HeaderMap,
) -> Option<(User, Vec<u8>)> {
    let access = match session::identify(state, settings, headers).await.ok()? {
        session::Who::User(access) => access,
        session::Who::Anonymous(_) => return None,
    };
    let app_db = state.app_db.clone();
    let user = tokio::task::spawn_blocking(move || users_db::find(&app_db, access.id))
        .await
        .ok()?
        .ok()??;
    Some((user, state.secret(settings)))
}

fn login_redirect() -> Response {
    redirect("/login?next=%2Fme", None)
}

fn csrf_value(headers: &HeaderMap, secret: &[u8]) -> String {
    session::session_csrf(headers, secret, now())
        .ok()
        .flatten()
        .map(|value| session::csrf_token(secret, &value, now()))
        .unwrap_or_default()
}

fn translations(state: &AppState) -> PathBuf {
    state.static_directory.parent().map_or_else(
        || PathBuf::from("translations"),
        |dir| dir.join("translations"),
    )
}

fn e(value: &str) -> String {
    crate::download::escape_html(value)
}

fn checked(value: bool) -> &'static str {
    if value { " checked" } else { "" }
}

fn selected(value: bool) -> &'static str {
    if value { " selected" } else { "" }
}

fn error_html(labels: &crate::opds::Labels, error: Option<&str>, success: Option<&str>) -> String {
    let mut output = String::new();
    if let Some(error) = error {
        output.push_str(&format!(
            "<p class=\"flash flash-error\" role=\"alert\">{}</p>\n",
            e(labels.text(error))
        ));
    }
    if let Some(success) = success {
        output.push_str(&format!(
            "<p class=\"flash flash-success\" role=\"status\">{}</p>\n",
            e(labels.text(success))
        ));
    }
    output
}

fn sidebar_html(labels: &crate::opds::Labels, user: &User) -> String {
    let mut output = format!(
        "<fieldset class=\"plain-section\"><legend>{}</legend>\n",
        e(labels.text("Visible sections"))
    );
    for (bit, text) in SIDEBAR {
        output.push_str(&format!(
            "<label class=\"plain-inline\"><input type=\"checkbox\" name=\"show_{bit}\"{}> {}</label>\n",
            checked(userrules::has_flag(user.sidebar_view, bit)),
            e(labels.text(text)),
        ));
    }
    output.push_str(&format!(
        "<label class=\"plain-inline\"><input type=\"checkbox\" name=\"Show_detail_random\"{}> {}</label>\n</fieldset>\n",
        checked(userrules::has_flag(user.sidebar_view, DETAIL_RANDOM)),
        e(labels.text("Show Random Books in Detail View")),
    ));
    output
}

fn profile_page(
    state: &AppState,
    settings: &Settings,
    user: &User,
    secret: &[u8],
    headers: &HeaderMap,
    error: Option<&str>,
    success: Option<&str>,
) -> String {
    let locale = if user.locale.is_empty() {
        "en"
    } else {
        &user.locale
    };
    let labels = crate::opds::Labels::for_locale(&translations(state), locale);
    let anonymous = userrules::has_flag(user.role, ROLE_ANONYMOUS);
    let csrf = csrf_value(headers, secret);
    let title = format!("{}'s Profile", user.name);
    let name_field = if userrules::has_flag(user.role, ROLE_ADMIN) && user.name != "Guest" {
        format!(
            "<label for=\"name\">{}</label><input id=\"name\" name=\"name\" value=\"{}\" autocomplete=\"off\" required>\n",
            e(labels.text("Username")),
            e(&user.name),
        )
    } else {
        String::new()
    };
    let password_field = if !anonymous
        && (userrules::has_flag(user.role, ROLE_PASSWD)
            || userrules::has_flag(user.role, ROLE_ADMIN))
    {
        format!(
            "<label for=\"current_password\">Password saat ini</label><input id=\"current_password\" name=\"current_password\" type=\"password\" autocomplete=\"current-password\">\n<label for=\"password\">{} <span class=\"plain-muted\">({})</span></label><input id=\"password\" name=\"password\" type=\"password\" autocomplete=\"new-password\">\n<p><a href=\"/me/2fa\">{}</a></p>\n",
            e(labels.text("Password")),
            e(labels.text("leave blank to keep the current password")),
            e(labels.text("Two-Step Verification (2FA)")),
        )
    } else {
        String::new()
    };
    let locale_field = if anonymous {
        String::new()
    } else {
        let options = users_admin::locale_options()
            .into_iter()
            .map(|(code, name)| {
                format!(
                    "<option value=\"{}\"{}>{}</option>",
                    e(&code),
                    selected(code == user.locale),
                    e(&name),
                )
            })
            .collect::<String>();
        format!(
            "<label for=\"locale\">{}</label><select name=\"locale\" id=\"locale\">{options}</select>\n",
            e(labels.text("Language")),
        )
    };
    let language_options = users_admin::library_languages(settings, locale)
        .into_iter()
        .map(|(code, name)| {
            format!(
                "<option value=\"{}\"{}>{}</option>",
                e(&code),
                selected(code == user.default_language),
                e(&name),
            )
        })
        .collect::<String>();
    let body = format!(
        "<h1 class=\"plain-title\">{}</h1>\n{}<form method=\"post\" action=\"/me\" autocomplete=\"off\" class=\"plain-section\">\n<input type=\"hidden\" name=\"csrf_token\" value=\"{}\">\n<div class=\"plain-grid\">\n<div>\n{}<label for=\"email\">{}</label><input id=\"email\" name=\"email\" type=\"email\" value=\"{}\" autocomplete=\"off\">\n{}<label for=\"kindle_mail\">{}</label><input id=\"kindle_mail\" name=\"kindle_mail\" value=\"{}\">\n{}<label for=\"default_language\">{}</label><select name=\"default_language\" id=\"default_language\"><option value=\"all\"{}>{}</option>{language_options}</select>\n</div>\n<div>\n{}<label class=\"plain-inline\"><input type=\"checkbox\" name=\"Show_detail_random\"{}> {}</label>\n</div>\n</div>\n<div class=\"plain-actions\"><button type=\"submit\" id=\"user_submit\">{}</button></div>\n</form>\n",
        e(&title),
        error_html(&labels, error, success),
        e(&csrf),
        name_field,
        e(labels.text("Email")),
        e(&user.email),
        password_field,
        e(labels.text(
            "Send to eReader Email Address. Use comma to separate emails for multiple eReaders"
        )),
        e(&user.kindle_mail),
        locale_field,
        e(labels.text("Language of Books")),
        selected(user.default_language == "all"),
        e(labels.text("Show All")),
        sidebar_html(&labels, user),
        checked(userrules::has_flag(user.sidebar_view, DETAIL_RANDOM)),
        e(labels.text("Show Random Books in Detail View")),
        e(labels.text("Save")),
    );
    auth_page::layout(
        &settings.title,
        locale,
        &title,
        &body,
        None,
        Some(&user.name),
    )
}

async fn show(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let (settings, _editor) = match local_profile(&state).await {
        Ok(found) => found,
        Err(response) => return *response,
    };
    let Some((user, secret)) = current_user(&state, &settings, &headers).await else {
        return login_redirect();
    };
    page(
        profile_page(&state, &settings, &user, &secret, &headers, None, None),
        StatusCode::OK,
    )
}

#[derive(Debug, PartialEq, Eq)]
struct ProfileEdit {
    name: String,
    email: String,
    kindle_mail: String,
    sidebar_view: i64,
    locale: String,
    default_language: String,
    kobo_only_shelves_sync: bool,
    new_password: Option<String>,
}

#[derive(Debug, Default)]
struct Facts {
    email_taken: bool,
    name_taken: bool,
}

fn value<'a>(form: &'a [(String, String)], name: &str) -> Option<&'a str> {
    twofa::field(form, name)
}

fn has(form: &[(String, String)], name: &str) -> bool {
    form.iter().any(|(key, _)| key == name)
}

fn plan_profile(
    user: &User,
    form: &[(String, String)],
    facts: &Facts,
    policy: &password::Policy,
) -> Result<ProfileEdit, &'static str> {
    let email = userrules::valid_email(value(form, "email").unwrap_or(&user.email))?;
    if email.is_empty() {
        return Err("Email can't be empty and has to be a valid Email");
    }
    if email != user.email && facts.email_taken {
        return Err("Found an existing account for this Email address");
    }
    let mut name = user.name.clone();
    if userrules::has_flag(user.role, ROLE_ADMIN)
        && let Some(posted) = value(form, "name")
        && posted != user.name
    {
        if facts.name_taken {
            return Err("This username is already taken");
        }
        name = crate::filename::strip_whitespaces(posted).to_owned();
    }
    let kindle_mail = match value(form, "kindle_mail") {
        Some(posted) if posted != user.kindle_mail => userrules::valid_email(posted)?,
        _ => user.kindle_mail.clone(),
    };
    let new_password = if (userrules::has_flag(user.role, ROLE_PASSWD)
        || userrules::has_flag(user.role, ROLE_ADMIN))
        && let Some(password) = value(form, "password").filter(|value| !value.is_empty())
    {
        if !policy.accepts(password) {
            return Err("Password doesn't comply with password validation rules");
        }
        Some(password.to_owned())
    } else {
        None
    };
    let mut sidebar_view = 0;
    for (key, _) in form {
        if let Some(suffix) = key.strip_prefix("show_") {
            sidebar_view += suffix
                .parse::<i64>()
                .map_err(|_| "Invalid sidebar setting")?;
        }
    }
    if has(form, "Show_detail_random") {
        sidebar_view += DETAIL_RANDOM;
    }
    Ok(ProfileEdit {
        name,
        email,
        kindle_mail,
        sidebar_view,
        locale: value(form, "locale").unwrap_or("en").to_owned(),
        default_language: value(form, "default_language").unwrap_or("all").to_owned(),
        kobo_only_shelves_sync: false,
        new_password,
    })
}

async fn save(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    let (settings, editor) = match local_profile(&state).await {
        Ok(found) => found,
        Err(response) => return *response,
    };
    let Some((user, secret)) = current_user(&state, &settings, &headers).await else {
        return login_redirect();
    };
    let form = parse_form(&String::from_utf8_lossy(&body));
    if !csrf_ok(&state, &headers, &form, &secret, now()).await {
        return page(
            profile_page(
                &state,
                &settings,
                &user,
                &secret,
                &headers,
                Some("The form expired. Reload the page and try again."),
                None,
            ),
            StatusCode::BAD_REQUEST,
        );
    }
    let email = match userrules::valid_email(value(&form, "email").unwrap_or(&user.email)) {
        Ok(email) => email,
        Err(error) => {
            return page(
                profile_page(
                    &state,
                    &settings,
                    &user,
                    &secret,
                    &headers,
                    Some(error),
                    None,
                ),
                StatusCode::OK,
            );
        }
    };
    let posted_name = value(&form, "name").unwrap_or(&user.name).to_owned();
    let old_email = user.email.clone();
    let old_name = user.name.clone();
    let app_db = state.app_db.clone();
    let name_changed = userrules::has_flag(user.role, ROLE_ADMIN) && posted_name != old_name;
    let facts = tokio::task::spawn_blocking(move || -> rusqlite::Result<Facts> {
        Ok(Facts {
            email_taken: email != old_email && users_db::email_taken(&app_db, &email, None)?,
            name_taken: name_changed && users_db::name_taken(&app_db, &posted_name, None)?,
        })
    })
    .await;
    let facts = match facts {
        Ok(Ok(facts)) => facts,
        _ => {
            return page(
                profile_page(
                    &state,
                    &settings,
                    &user,
                    &secret,
                    &headers,
                    Some("Database error."),
                    None,
                ),
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    };
    let edit = match plan_profile(&user, &form, &facts, &editor.policy) {
        Ok(edit) => edit,
        Err(error) => {
            return page(
                profile_page(
                    &state,
                    &settings,
                    &user,
                    &secret,
                    &headers,
                    Some(error),
                    None,
                ),
                StatusCode::OK,
            );
        }
    };

    if edit.new_password.is_some() {
        let posted = value(&form, "current_password").unwrap_or("");
        let app_db = state.app_db.clone();
        let id = user.id;
        let stored = tokio::task::spawn_blocking(move || users_db::password_hash(&app_db, id))
            .await
            .ok()
            .and_then(Result::ok)
            .flatten();
        let current = posted.to_owned();
        let verified = match stored {
            Some(hash) if !current.is_empty() => {
                tokio::task::spawn_blocking(move || password::verify(&hash, &current))
                    .await
                    .unwrap_or(false)
            }
            _ => false,
        };
        if !verified {
            return page(
                profile_page(
                    &state,
                    &settings,
                    &user,
                    &secret,
                    &headers,
                    Some("Password lama salah. Masukkan kata sandi saat ini untuk mengubahnya."),
                    None,
                ),
                StatusCode::OK,
            );
        }
    }
    let password_changed = edit.new_password.is_some();
    let hash = match edit.new_password.clone() {
        Some(password) => {
            match tokio::task::spawn_blocking(move || password::generate(&password)).await {
                Ok(hash) => Some(hash),
                Err(_) => {
                    return page(
                        profile_page(
                            &state,
                            &settings,
                            &user,
                            &secret,
                            &headers,
                            Some("Database error."),
                            None,
                        ),
                        StatusCode::INTERNAL_SERVER_ERROR,
                    );
                }
            }
        }
        None => None,
    };
    let app_db = state.app_db.clone();
    let id = user.id;
    let role = user.role;
    let name = edit.name.clone();
    let email = edit.email.clone();
    let kindle_mail = edit.kindle_mail.clone();
    let locale = edit.locale.clone();
    let default_language = edit.default_language.clone();
    let sidebar_view = edit.sidebar_view;
    let kobo_only_shelves_sync = edit.kobo_only_shelves_sync;
    let written = tokio::task::spawn_blocking(move || {
        users_db::update(
            &app_db,
            id,
            &Update {
                name: &name,
                email: &email,
                kindle_mail: &kindle_mail,
                role,
                sidebar_view,
                locale: &locale,
                default_language: &default_language,
                kobo_only_shelves_sync,
                password_hash: hash.as_deref(),
            },
        )
    })
    .await;
    if !matches!(written, Ok(Ok(()))) {
        return page(
            profile_page(
                &state,
                &settings,
                &user,
                &secret,
                &headers,
                Some("Oops! An unknown error occurred. Please try again later."),
                None,
            ),
            StatusCode::OK,
        );
    }
    let app_db = state.app_db.clone();
    let updated = tokio::task::spawn_blocking(move || users_db::find(&app_db, id))
        .await
        .ok()
        .and_then(Result::ok)
        .flatten()
        .unwrap_or(user);
    let app_db = state.app_db.clone();
    let details = format!("Profile updated by user: {}", updated.name);
    let ip = client_ip(&headers);
    let _ = tokio::task::spawn_blocking(move || {
        authdb::audit_resource(
            &app_db,
            id,
            "edit",
            "user",
            Some(&id.to_string()),
            &details,
            &ip,
        )
    })
    .await;
    if password_changed {
        // A password change invalidates every session, including a stolen one.
        let app_db = state.app_db.clone();
        let _ = tokio::task::spawn_blocking(move || authdb::delete_sessions(&app_db, id)).await;
        return redirect("/login?next=%2Fme", None);
    }
    page(
        profile_page(
            &state,
            &settings,
            &updated,
            &secret,
            &headers,
            None,
            Some("Success! Profile Updated"),
        ),
        StatusCode::OK,
    )
}

#[cfg(test)]
mod tests {
    use super::{Facts, plan_profile};
    use crate::password::Policy;
    use crate::users_db::User;

    fn form(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn profile_sidebar_is_rebuilt_and_password_policy_applies() {
        let user = User {
            id: 1,
            name: "admin".into(),
            email: "admin@example.org".into(),
            role: 1,
            sidebar_view: 999,
            ..User::default()
        };
        let policy = Policy {
            enabled: true,
            min_length: 8,
            number: true,
            ..Policy::default()
        };
        let weak = form(&[("email", "admin@example.org"), ("password", "short")]);
        assert_eq!(
            plan_profile(&user, &weak, &Facts::default(), &policy),
            Err("Password doesn't comply with password validation rules")
        );
        let good = form(&[
            ("email", "admin@example.org"),
            ("password", "longpass1"),
            ("show_8", "on"),
            ("Show_detail_random", "on"),
        ]);
        let edit = plan_profile(&user, &good, &Facts::default(), &policy).unwrap();
        assert_eq!(edit.sidebar_view, 9);
    }
}
