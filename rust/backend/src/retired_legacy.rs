//! Explicit 404s for legacy and account-only routes outside the public product.
//!
//! Anonymous visitors use the public catalogue and readers; these compatibility endpoints only served the old
//! account-facing UI or its metadata helpers.  Keep their retirement explicit in the Rust router so they cannot fall
//! through to a public frontend or a Flask compatibility handler.  The active thumbnail admin endpoint and the already
//! retired remote-login token endpoint are deliberately registered elsewhere.

use crate::AppState;
use axum::Router;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use std::sync::Arc;

const BODY: &str = "Not found\n";

/// Routes for old account-only and legacy compatibility endpoints that are no longer part of the product.
pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        // Stale root XML and AJAX helpers are explicit so malformed suffixes cannot fall through to Flask or Astro.
        .route("/feed.xml", any(retired))
        .route("/feed.xml/", any(retired))
        .route("/feed.xml/{*path}", any(retired))
        .route("/osd.xml", any(retired))
        .route("/osd.xml/", any(retired))
        .route("/osd.xml/{*path}", any(retired))
        .route("/index.xml", any(retired))
        .route("/index.xml/", any(retired))
        .route("/index.xml/{*path}", any(retired))
        .route("/opensearch.xml", any(retired))
        .route("/opensearch.xml/", any(retired))
        .route("/opensearch.xml/{*path}", any(retired))
        .route("/ajax/emailstat", any(retired))
        .route("/ajax/emailstat/", any(retired))
        .route("/ajax/emailstat/{*path}", any(retired))
        .route("/ajax/getcomic", any(retired))
        .route("/ajax/getcomic/", any(retired))
        .route("/ajax/getcomic/{*path}", any(retired))
        // The wildcard base and slash routes are explicit because Axum's wildcard does not match an empty segment.
        .route("/send", any(retired))
        .route("/send/", any(retired))
        .route("/send/{*path}", any(retired))
        .route("/downloadlist", any(retired))
        .route("/downloadlist/", any(retired))
        .route("/table", any(retired))
        .route("/table/", any(retired))
        .route("/ajax/listbooks", any(retired))
        .route("/ajax/listbooks/", any(retired))
        .route("/ajax/listusers", any(retired))
        .route("/ajax/listusers/", any(retired))
        .route("/ajax/bookmark", any(retired))
        .route("/ajax/bookmark/", any(retired))
        .route("/ajax/bookmark/{*path}", any(retired))
        .route("/ajax/toggleread", any(retired))
        .route("/ajax/toggleread/", any(retired))
        .route("/ajax/toggleread/{*path}", any(retired))
        .route("/ajax/togglearchived", any(retired))
        .route("/ajax/togglearchived/", any(retired))
        .route("/ajax/togglearchived/{*path}", any(retired))
        .route("/ajax/view", any(retired))
        .route("/ajax/view/", any(retired))
        .route("/ajax/deletebook", any(retired))
        .route("/ajax/deletebook/", any(retired))
        .route("/ajax/editselectedbooks", any(retired))
        .route("/ajax/editselectedbooks/", any(retired))
        .route("/ajax/book", any(retired))
        .route("/ajax/book/", any(retired))
        .route("/ajax/book/{*path}", any(retired))
        .route("/get_authors_json", any(retired))
        .route("/get_authors_json/", any(retired))
        .route("/get_publishers_json", any(retired))
        .route("/get_publishers_json/", any(retired))
        .route("/get_tags_json", any(retired))
        .route("/get_tags_json/", any(retired))
        .route("/get_series_json", any(retired))
        .route("/get_series_json/", any(retired))
        .route("/get_languages_json", any(retired))
        .route("/get_languages_json/", any(retired))
        .route("/get_matching_tags", any(retired))
        .route("/get_matching_tags/", any(retired))
        .route("/metadata", any(retired))
        .route("/metadata/", any(retired))
        .route("/metadata/{*path}", any(retired))
        // Account read-state OPDS feeds: the public-only product has no per-user read state, and the anonymous guest (user 0)
        // must not stand in for one. Every other `/opds/*` route keeps its Rust handler or the 2FA guard.
        .route("/opds/readbooks", any(retired))
        .route("/opds/readbooks/", any(retired))
        .route("/opds/readbooks/{*path}", any(retired))
        .route("/opds/unreadbooks", any(retired))
        .route("/opds/unreadbooks/", any(retired))
        .route("/opds/unreadbooks/{*path}", any(retired))
}

async fn retired() -> Response {
    let mut response = (StatusCode::NOT_FOUND, BODY).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[cfg(test)]
mod tests {
    use super::routes;
    use crate::AppState;
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode, header};
    use http_body_util::BodyExt;
    use std::sync::Arc;
    use tower::ServiceExt;

    const RETIRED_PATHS: &[&str] = &[
        "/feed.xml",
        "/feed.xml/",
        "/feed.xml/stale",
        "/osd.xml",
        "/osd.xml/",
        "/osd.xml/stale",
        "/index.xml",
        "/index.xml/",
        "/index.xml/stale",
        "/opensearch.xml",
        "/opensearch.xml/",
        "/opensearch.xml/stale",
        "/ajax/emailstat",
        "/ajax/emailstat/",
        "/ajax/emailstat/stale",
        "/ajax/getcomic",
        "/ajax/getcomic/",
        "/ajax/getcomic/7/epub/0",
        "/send",
        "/send/",
        "/send/7/epub/0",
        "/downloadlist",
        "/downloadlist/",
        "/table",
        "/table/",
        "/ajax/listbooks",
        "/ajax/listbooks/",
        "/ajax/listusers",
        "/ajax/listusers/",
        "/ajax/bookmark",
        "/ajax/bookmark/",
        "/ajax/bookmark/7/epub",
        "/ajax/toggleread",
        "/ajax/toggleread/",
        "/ajax/toggleread/7",
        "/ajax/togglearchived",
        "/ajax/togglearchived/",
        "/ajax/togglearchived/7",
        "/ajax/view",
        "/ajax/view/",
        "/ajax/deletebook",
        "/ajax/deletebook/",
        "/ajax/editselectedbooks",
        "/ajax/editselectedbooks/",
        "/ajax/book",
        "/ajax/book/",
        "/ajax/book/a-uuid/library",
        "/get_authors_json",
        "/get_authors_json/",
        "/get_publishers_json",
        "/get_publishers_json/",
        "/get_tags_json",
        "/get_tags_json/",
        "/get_series_json",
        "/get_series_json/",
        "/get_languages_json",
        "/get_languages_json/",
        "/get_matching_tags",
        "/get_matching_tags/",
        "/metadata",
        "/metadata/",
        "/metadata/provider",
        "/metadata/provider/google",
        "/metadata/search",
        "/opds/readbooks",
        "/opds/readbooks/",
        "/opds/readbooks/page/2",
        "/opds/unreadbooks",
        "/opds/unreadbooks/",
        "/opds/unreadbooks/page/2",
    ];

    fn app() -> axum::Router {
        routes().with_state(Arc::new(AppState::new("/nonexistent/app.db".into(), 1)))
    }

    async fn call(
        app: &axum::Router,
        method: Method,
        uri: &str,
    ) -> (StatusCode, String, String, String) {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let (parts, body) = response.into_parts();
        (
            parts.status,
            parts
                .headers
                .get(header::CACHE_CONTROL)
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned(),
            parts
                .headers
                .get(header::CONTENT_TYPE)
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned(),
            String::from_utf8(body.collect().await.unwrap().to_bytes().to_vec()).unwrap(),
        )
    }

    #[tokio::test]
    async fn every_retired_route_is_a_plain_no_store_404_for_all_methods() {
        let methods = [
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
            Method::HEAD,
            Method::CONNECT,
            Method::TRACE,
        ];
        for path in RETIRED_PATHS {
            for method in methods.iter().cloned() {
                let (status, cache, content_type, body) = call(&app(), method.clone(), path).await;
                assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}");
                assert_eq!(cache, "no-store", "{method} {path}");
                assert_eq!(content_type, "text/plain; charset=utf-8", "{method} {path}");
                if method != Method::HEAD {
                    assert_eq!(body, "Not found\n", "{method} {path}");
                }
            }
        }
    }

    #[tokio::test]
    async fn retirement_does_not_claim_active_or_astro_paths() {
        let ok = || async { StatusCode::IM_A_TEAPOT };
        let active = axum::Router::new()
            .route("/ajax/updateThumbnails", axum::routing::any(ok))
            .route("/opds", axum::routing::any(ok))
            .route("/opds/", axum::routing::any(ok))
            .route("/opds/osd", axum::routing::any(ok))
            .route("/sitemap.xml", axum::routing::any(ok))
            .route("/robots.txt", axum::routing::any(ok));
        let app = active
            .merge(routes())
            .with_state(Arc::new(AppState::new("/nonexistent/app.db".into(), 1)));
        for (method, uri) in [
            (Method::POST, "/ajax/updateThumbnails"),
            (Method::GET, "/opds"),
            (Method::GET, "/opds/"),
            (Method::GET, "/opds/osd"),
            (Method::GET, "/sitemap.xml"),
            (Method::GET, "/robots.txt"),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method.clone())
                        .uri(uri)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::IM_A_TEAPOT, "{method} {uri}");
        }
    }

    #[tokio::test]
    async fn opds_read_state_retirement_leaves_other_opds_routes_alone() {
        let other = axum::Router::new()
            .route(
                "/opds/shelfindex",
                axum::routing::any(|| async { StatusCode::IM_A_TEAPOT }),
            )
            .route(
                "/opds/{*rest}",
                axum::routing::any(|| async { StatusCode::ACCEPTED }),
            );
        let app = other
            .merge(routes())
            .with_state(Arc::new(AppState::new("/nonexistent/app.db".into(), 1)));
        for (uri, expected) in [
            ("/opds/shelfindex", StatusCode::IM_A_TEAPOT),
            ("/opds/readbooksx", StatusCode::ACCEPTED),
            ("/opds/new", StatusCode::ACCEPTED),
            ("/opds/readbooks", StatusCode::NOT_FOUND),
            ("/opds/unreadbooks/", StatusCode::NOT_FOUND),
        ] {
            let response = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), expected, "{uri}");
        }
    }
}
