//! Explicit 404s for public features retired from this product build.
//!
//! Registration, magic-link remote login and Kobo are inactive even if an old
//! `app.db` has one of their feature flags enabled. Keeping these routes in the
//! Rust router prevents an unmatched request from falling through to Astro.

use crate::AppState;
use axum::Router;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use std::sync::Arc;

const BODY: &str = "Not found\n";

/// Routes for public features that this build deliberately no longer exposes.
pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/register", any(retired))
        .route("/register/", any(retired))
        .route("/remote/login", any(retired))
        .route("/remote/login/", any(retired))
        .route("/verify/{token}", any(retired))
        .route("/ajax/verify_token", any(retired))
        // Axum wildcards do not match the empty segment, so keep the base path
        // alongside each catchall. Both spellings are used by old clients.
        .route("/kobo", any(retired))
        .route("/kobo/", any(retired))
        .route("/kobo/{*path}", any(retired))
        .route("/kobo_auth", any(retired))
        .route("/kobo_auth/", any(retired))
        .route("/kobo_auth/{*path}", any(retired))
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

    async fn call(app: &axum::Router, method: Method, uri: &str) -> (StatusCode, String, String) {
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
            String::from_utf8(body.collect().await.unwrap().to_bytes().to_vec()).unwrap(),
        )
    }

    fn app() -> axum::Router {
        routes().with_state(Arc::new(AppState::new("/nonexistent/app.db".into(), 1)))
    }

    #[tokio::test]
    async fn registration_catches_get_and_post() {
        for method in [Method::GET, Method::POST] {
            let (status, cache, body) = call(&app(), method, "/register").await;
            assert_eq!(status, StatusCode::NOT_FOUND);
            assert_eq!(cache, "no-store");
            assert_eq!(body, "Not found\n");
        }
    }

    #[tokio::test]
    async fn remote_login_and_verify_paths_are_not_public() {
        for (method, uri) in [
            (Method::GET, "/remote/login"),
            (Method::POST, "/remote/login"),
            (Method::GET, "/verify/example-token"),
            (Method::POST, "/verify/example-token"),
            (Method::POST, "/ajax/verify_token"),
        ] {
            let (status, cache, body) = call(&app(), method, uri).await;
            assert_eq!(status, StatusCode::NOT_FOUND);
            assert_eq!(cache, "no-store");
            assert_eq!(body, "Not found\n");
        }
    }

    #[tokio::test]
    async fn kobo_base_and_catchall_paths_are_not_public() {
        for method in [Method::GET, Method::POST] {
            for uri in [
                "/kobo",
                "/kobo/",
                "/kobo/v1/library/sync",
                "/kobo_auth",
                "/kobo_auth/token",
            ] {
                let (status, cache, body) = call(&app(), method.clone(), uri).await;
                assert_eq!(status, StatusCode::NOT_FOUND);
                assert_eq!(cache, "no-store");
                assert_eq!(body, "Not found\n");
            }
        }
    }
}
