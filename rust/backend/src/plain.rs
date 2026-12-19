//! Plain, explicit answers for requests this backend does not serve. Flask used to answer these; with no Flask behind
//! the router every such request gets a definite response here instead of a proxy hop.
//!
//! All of them carry `Cache-Control: no-store` (Cloudflare's own TTL by status code must never keep an error).

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};

fn answer(status: StatusCode, body: &'static str, content_type: &'static str) -> Response {
    let mut response = (status, body).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// `404 Not Found`, plain text.
pub fn not_found() -> Response {
    answer(
        StatusCode::NOT_FOUND,
        "Not Found\n",
        "text/plain; charset=utf-8",
    )
}

/// `405 Method Not Allowed` with the `Allow` header of the route.
pub fn method_not_allowed(allow: &'static str) -> Response {
    let mut response = answer(
        StatusCode::METHOD_NOT_ALLOWED,
        "Method Not Allowed\n",
        "text/plain; charset=utf-8",
    );
    response
        .headers_mut()
        .insert(header::ALLOW, HeaderValue::from_static(allow));
    response
}

/// `501 Not Implemented`: the setting or feature behind this request is not supported by this build.
pub fn not_supported(message: &'static str) -> Response {
    answer(
        StatusCode::NOT_IMPLEMENTED,
        message,
        "text/plain; charset=utf-8",
    )
}

/// `500 Internal Server Error` for a failure that has no better answer (a database that cannot be opened).
pub fn internal_error() -> Response {
    answer(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Internal Server Error\n",
        "text/plain; charset=utf-8",
    )
}

/// `401` asking for HTTP Basic credentials (the OPDS clients' scheme), for a site with anonymous browsing off.
pub fn basic_challenge() -> Response {
    let mut response = answer(
        StatusCode::UNAUTHORIZED,
        "Unauthorized\n",
        "text/plain; charset=utf-8",
    );
    response.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static("Basic realm=\"Calibre-Web\""),
    );
    response
}

/// A bodiless-looking error answer: no-store, plus `Content-Range: bytes */<size>` for a 416.
pub fn status_with_range(status: StatusCode, size: Option<u64>) -> Response {
    let mut response = Response::new(axum::body::Body::from(format!(
        "{}\n",
        status.canonical_reason().unwrap_or("Error")
    )));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Some(value) =
        size.and_then(|size| HeaderValue::from_str(&format!("bytes */{size}")).ok())
    {
        headers.insert(header::CONTENT_RANGE, value);
    }
    response
}
