//! Redirects for Calibre-Web's old simple-theme `/basic` pages.
//!
//! The canonical public search and book pages are Astro. A valid anonymous `/basic?query=` request redirects to the
//! canonical `/search/?q=` shape; `/basic_book/<id>` redirects through the existing book slug map. Cookies, credentials,
//! malformed parameters and unknown IDs remain Flask fallback cases.

use crate::{AppState, proxy};
use axum::Router;
use axum::extract::{OriginalUri, Path, State};
use axum::http::{HeaderMap, Method};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use std::sync::Arc;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/basic", any(basic))
        .route("/basic_book/{id}", any(basic_book))
}

fn identity(headers: &HeaderMap) -> bool {
    headers.contains_key(axum::http::header::COOKIE)
        || headers.contains_key(axum::http::header::AUTHORIZATION)
}

async fn basic(
    State(state): State<Arc<AppState>>,
    uri: OriginalUri,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let path = uri
        .0
        .path_and_query()
        .map_or_else(|| uri.0.path().to_owned(), |v| v.as_str().to_owned());
    if !matches!(method, Method::GET | Method::HEAD) || identity(&headers) {
        return proxy::fallback_reconstructed(state, &path, method, headers).await;
    }
    let query = uri.0.query().unwrap_or("");
    let mut term = None;
    let mut page = None;
    for (key, value) in form_urlencoded::parse(query.as_bytes()) {
        match key.as_ref() {
            "query" if !value.is_empty() => term = Some(value.into_owned()),
            "page" => page = value.parse::<u64>().ok().filter(|n| *n >= 1),
            _ => {}
        }
    }
    let Some(term) = term else {
        return redirect("/search/");
    };
    let encoded: String = form_urlencoded::byte_serialize(term.as_bytes()).collect();
    let target = match page.filter(|n| *n > 1) {
        Some(page) => format!("/search/?q={encoded}&page={page}"),
        None => format!("/search/?q={encoded}"),
    };
    redirect(&target)
}

async fn basic_book(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    uri: OriginalUri,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let path = uri
        .0
        .path_and_query()
        .map_or_else(|| uri.0.path().to_owned(), |v| v.as_str().to_owned());
    if !matches!(method, Method::GET | Method::HEAD) || identity(&headers) {
        return proxy::fallback_reconstructed(state, &path, method, headers).await;
    }
    let Some(id) = id
        .strip_prefix("+")
        .or(Some(&id))
        .and_then(|v| v.parse::<i64>().ok())
    else {
        return proxy::fallback_reconstructed(state, &path, method, headers).await;
    };
    let open = state
        .settings()
        .await
        .is_ok_and(|s| s.anonymous_browse && !s.reverse_proxy_login);
    match open.then(|| state.book_slug(id)).flatten() {
        Some(slug) => redirect(&format!("/book/{slug}/")),
        None => proxy::fallback_reconstructed(state, &path, method, headers).await,
    }
}

fn redirect(location: &str) -> Response {
    let body = format!(
        "<!doctype html>\n<html lang=en>\n<title>Redirecting...</title>\n<h1>Redirecting...</h1>\n<p>You should be redirected automatically to the target URL: <a href=\"{location}\">{location}</a>. If not, click the link.\n"
    );
    let mut response = (axum::http::StatusCode::MOVED_PERMANENTLY, body).into_response();
    response
        .headers_mut()
        .insert(axum::http::header::LOCATION, location.parse().unwrap());
    response.headers_mut().insert(
        axum::http::header::VARY,
        axum::http::HeaderValue::from_static("Cookie"),
    );
    response.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("text/html; charset=utf-8"),
    );
    response
}
