//! Data and Flask-compatible anonymous session token for the Astro EPUB reader shell.
use crate::{AppState, library, plain, session};
use axum::Router;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

const STRINGS: &str = include_str!("reader_strings.json");
static CATALOGS: LazyLock<HashMap<String, HashMap<String, String>>> =
    LazyLock::new(|| serde_json::from_str(STRINGS).expect("reader_strings.json is generated JSON"));

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReaderData {
    pub book_id: i64,
    pub title: String,
    pub locale: String,
    pub csrf_token: String,
    pub strings: HashMap<String, String>,
    pub reader_csp: String,
}

pub fn routes() -> Router<Arc<AppState>> {
    Router::new().route("/api/read/{book_id}/epub", get(data))
}

pub async fn data(
    State(state): State<Arc<AppState>>,
    Path(raw_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if raw_id.is_empty() || !raw_id.bytes().all(|byte| byte.is_ascii_digit()) {
        return plain::not_found();
    }
    let Ok(book_id) = raw_id.parse::<i64>() else {
        return plain::not_found();
    };
    let settings = match state.settings().await {
        Ok(settings) => settings,
        Err(error) => {
            tracing::error!("EPUB reader settings unavailable: {error}");
            return plain::internal_error();
        }
    };
    if settings.reverse_proxy_login || settings.restricted_column != 0 || settings.use_google_drive
    {
        return plain::not_supported("This library setting is not supported\\n");
    }
    let Some((access, signed_in)) = crate::download::identity(&state, &settings, &headers).await
    else {
        return plain::internal_error();
    };
    if !signed_in && !settings.anonymous_browse {
        return plain::basic_challenge();
    }
    // Role bits do not gate reading or downloading; per-book archive and catalog visibility still apply.
    if crate::show::archived(&state, access.id, book_id).await != Some(false) {
        return plain::not_found();
    }
    let secret = state.secret(&settings);
    let Ok(now) = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|e| e.as_secs())
    else {
        return plain::internal_error();
    };
    let metadata_db = settings.metadata_db();
    let language = access.language;
    let denied = access.denied;
    let allowed = access.allowed;
    let title = match tokio::task::spawn_blocking(move || {
        library::find_visible_title(&metadata_db, book_id, &language, &denied, &allowed)
    })
    .await
    {
        Ok(Ok(Some(title))) => title,
        Ok(Ok(None)) => return plain::not_found(),
        _ => return plain::internal_error(),
    };
    let locale = crate::locale::select(
        headers
            .get(header::ACCEPT_LANGUAGE)
            .and_then(|v| v.to_str().ok()),
    )
    .unwrap_or("en");
    let (csrf_value, cookie) = match session::session_csrf(&headers, &secret, now).unwrap_or(None) {
        Some(value) => (value, None),
        None => {
            let value = session::new_csrf_value();
            (
                value.clone(),
                Some(session::new_session_cookie(&secret, &value, now)),
            )
        }
    };
    let mut response = axum::Json(ReaderData {
        book_id,
        title,
        locale: locale.to_owned(),
        csrf_token: session::csrf_token(&secret, &csrf_value, now),
        strings: CATALOGS.get(locale).cloned().unwrap_or_default(),
        reader_csp: crate::security::reader_content_security_policy(&settings.trusted_hosts),
    })
    .into_response();
    let out = response.headers_mut();
    out.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    out.insert(header::VARY, HeaderValue::from_static("Cookie"));
    out.insert(
        header::HeaderName::from_static("x-reader-csp"),
        HeaderValue::from_static("1"),
    );
    out.insert(
        header::HeaderName::from_static("x-robots-tag"),
        HeaderValue::from_static("noindex"),
    );
    if let Some(cookie) = cookie
        && let Ok(value) = HeaderValue::from_str(&format!(
            "session={cookie}; HttpOnly; Secure; Path=/; SameSite=Lax"
        ))
    {
        out.insert(header::SET_COOKIE, value);
    }
    response
}
