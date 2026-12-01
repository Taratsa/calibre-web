//! Redirects for Calibre-Web's old simple-theme `/basic` pages.
//!
//! The canonical public search and book pages are Astro. A valid anonymous `/basic?query=` request redirects to the
//! canonical `/search/?q=` shape (a malformed `page` is ignored); `/basic_book/<id>` redirects through the existing book
//! slug map, and an unknown id lands on `/search/`. A cookie or `Authorization` header does not change the redirect, a
//! non-numeric id is a 404 and any method but GET and HEAD is 405. The login gate is `legacy::gate`.

use crate::AppState;
use crate::legacy::{gate, method_not_allowed, not_found_page};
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

async fn basic(
    State(state): State<Arc<AppState>>,
    uri: OriginalUri,
    method: Method,
    headers: HeaderMap,
) -> Response {
    if !matches!(method, Method::GET | Method::HEAD) {
        return method_not_allowed();
    }
    let path = uri
        .0
        .path_and_query()
        .map_or_else(|| uri.0.path().to_owned(), |v| v.as_str().to_owned());
    if let Err(response) = gate(&state, &headers, &path).await {
        return *response;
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
    if !matches!(method, Method::GET | Method::HEAD) {
        return method_not_allowed();
    }
    // `<int:book_id>`: ASCII digits only.
    let Some(id) = Some(&id)
        .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|v| v.parse::<i64>().ok())
    else {
        return not_found_page(&state, &headers).await;
    };
    let path = uri
        .0
        .path_and_query()
        .map_or_else(|| uri.0.path().to_owned(), |v| v.as_str().to_owned());
    if let Err(response) = gate(&state, &headers, &path).await {
        return *response;
    }
    // An unknown book sends Flask's reader to the `/basic` index, which in turn lands on the search page.
    redirect(
        &state
            .book_slug(id)
            .map_or_else(|| "/search/".to_owned(), |slug| format!("/book/{slug}/")),
    )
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
