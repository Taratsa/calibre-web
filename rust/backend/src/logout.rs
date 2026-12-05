//! `GET /logout`: revoke the current Flask session and clear the browser's authentication cookies.
//!
//! Only a session that Rust can verify and resolve through `user_session` reaches the logout write. Anonymous,
//! malformed and revoked cookies are sent to Flask's login page with the logout URL as the next target.

use crate::{AppState, authdb, login, session};
use axum::Router;
use axum::extract::{OriginalUri, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::Value;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

const SESSION_COOKIE: &str = "session";
const REMEMBER_COOKIE: &str = "remember_token";

pub fn routes() -> Router<Arc<AppState>> {
    Router::new().route("/logout", get(logout))
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

fn cookie_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value)
}

fn client_ip(headers: &HeaderMap) -> String {
    for name in ["cf-connecting-ip", "x-forwarded-for"] {
        if let Some(value) = headers.get(name).and_then(|v| v.to_str().ok()) {
            let first = value.split(',').next().unwrap_or("").trim();
            if !first.is_empty() {
                return first.to_owned();
            }
        }
    }
    String::new()
}

fn redirect(location: &str) -> Response {
    let mut response = (StatusCode::FOUND, "").into_response();
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(location) {
        headers.insert(header::LOCATION, value);
    }
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    headers.insert(header::VARY, HeaderValue::from_static("Cookie"));
    response
}

fn clear_cookie(name: &str, same_site: &str) -> String {
    format!("{name}=; Max-Age=0; HttpOnly; Path=/; SameSite={same_site}; Secure")
}

fn query_value(uri: &axum::http::Uri, name: &str) -> Option<String> {
    let values: Vec<_> = form_urlencoded::parse(uri.query().unwrap_or("").as_bytes()).collect();
    values
        .into_iter()
        .rev()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

fn login_redirect() -> Response {
    redirect("/login?next=%2Flogout")
}

async fn logout(
    State(state): State<Arc<AppState>>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
) -> Response {
    let Ok(settings) = state.settings().await else {
        return login_redirect();
    };
    let session_cookie = cookie_value(&headers, SESSION_COOKIE).unwrap_or("");
    let identity = session::identify(&state, &settings, &headers).await;
    let user_id = match identity {
        Ok(session::Who::User(access)) => access.id,
        _ => return login_redirect(),
    };

    // `identify` has already verified this signed cookie and its revocation row. Decode it once more only to obtain the
    // exact Flask `_id` that `delete_user_session` uses; the account id comes from the verified identity above.
    let payload = match session::decode(session_cookie, &[state.secret(&settings)], now()) {
        Some(payload) => payload,
        None => return login_redirect(),
    };
    let session_key = payload
        .get("_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let app_db = state.app_db.clone();
    let ip = client_ip(&headers);
    let deletion = tokio::task::spawn_blocking(move || {
        let result = authdb::delete_session(&app_db, user_id, &session_key);
        if result.is_ok() {
            authdb::audit_resource(
                &app_db,
                user_id,
                "logout",
                "user",
                None,
                "User logged out",
                &ip,
            );
        }
        result
    })
    .await;
    match deletion {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            tracing::warn!("cannot revoke logout session for user {user_id}: {error}");
        }
        Err(error) => {
            tracing::warn!("logout write task failed for user {user_id}: {error}");
        }
    }

    let location = if settings.anonymous_browse {
        login::next_target_or(query_value(&uri, "next").as_deref(), "/login")
    } else {
        "/login".to_owned()
    };
    let mut response = redirect(&location);
    response.headers_mut().append(
        header::SET_COOKIE,
        HeaderValue::from_static("session=; Max-Age=0; HttpOnly; Path=/; SameSite=Lax; Secure"),
    );
    if cookie_value(&headers, REMEMBER_COOKIE).is_some()
        && let Ok(value) = HeaderValue::from_str(&clear_cookie(REMEMBER_COOKIE, "Strict"))
    {
        response.headers_mut().append(header::SET_COOKIE, value);
    }
    response.headers_mut().insert(
        HeaderName::from_static("clear-site-data"),
        HeaderValue::from_static("\"cache\", \"cookies\", \"storage\""),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::clear_cookie;
    use crate::login::next_target_or;

    #[test]
    fn logout_cookies_match_flask_cookie_policy() {
        assert_eq!(
            clear_cookie("session", "Lax"),
            "session=; Max-Age=0; HttpOnly; Path=/; SameSite=Lax; Secure"
        );
        assert_eq!(
            clear_cookie("remember_token", "Strict"),
            "remember_token=; Max-Age=0; HttpOnly; Path=/; SameSite=Strict; Secure"
        );
    }

    #[test]
    fn unsafe_next_falls_back_to_login() {
        assert_eq!(
            next_target_or(Some("https://evil.example/logout"), "/login"),
            "/login"
        );
        assert_eq!(next_target_or(Some("/library"), "/login"), "/library");
    }
}
