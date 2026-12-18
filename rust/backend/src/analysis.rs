//! `GET /api/analysis/corpus`: the stored corpus statistics of all analysed books, public and read-only.
//!
//! Reads `<OCR cache dir>/../analysis/corpus.json`, a `{version, built_at, result}` snapshot, without recomputing it.
//! Compatible snapshots return `200 {built_at, corpus: result}` (`Cache-Control: public, max-age=300`);
//! read, parse, unsupported version or empty result problems return `202 {"state":"pending"}` (`Cache-Control: no-store`).
//! The supported version window lives in `rust/taratsa_text/src/constants.rs`. Optional fields added in v14 need not
//! exist in v13 snapshots, which remain available while newer analyses are built.

use crate::AppState;
use axum::Router;
use axum::extract::State;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::{Map, Value, json};
use std::path::Path;
use std::sync::Arc;

/// `taratsa_text::ANALYSIS_VERSION`, the single definition (bump it in `rust/taratsa_text/src/constants.rs`).
const ANALYSIS_VERSION: u64 = taratsa_text::ANALYSIS_VERSION as u64;
/// `taratsa_text::MIN_SUPPORTED_ANALYSIS_VERSION`, the oldest compatible snapshot.
const MIN_SUPPORTED_ANALYSIS_VERSION: u64 =
    taratsa_text::constants::MIN_SUPPORTED_ANALYSIS_VERSION as u64;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new().route("/api/analysis/corpus", get(corpus))
}

async fn corpus(State(state): State<Arc<AppState>>) -> Response {
    let Some(directory) = state.ocr_cache_directory.parent() else {
        return pending();
    };
    let path = directory.join("analysis").join("corpus.json");
    let loaded = tokio::task::spawn_blocking(move || load(&path)).await;
    match loaded {
        Ok(Some(body)) => body,
        _ => pending(),
    }
}

/// The 200 response for a compatible stored corpus, or `None` when none is available.
fn load(path: &Path) -> Option<Response> {
    let bytes = std::fs::read(path).ok()?;
    let Value::Object(mut payload) = serde_json::from_slice::<Value>(&bytes).ok()? else {
        return None;
    };
    if !version_matches(payload.get("version")?) {
        return None;
    }
    let result = payload.remove("result").filter(truthy)?;
    let built_at = payload.remove("built_at").unwrap_or(Value::Null);
    let mut body = Map::new();
    body.insert("built_at".into(), built_at);
    body.insert("corpus".into(), result);
    Some(json_response(
        StatusCode::OK,
        &Value::Object(body),
        "public, max-age=300",
    ))
}

/// Accept integral JSON numbers in the supported window, including `13.0`, but not strings or booleans.
fn version_matches(value: &Value) -> bool {
    match value {
        Value::Number(number) => number.as_u64().map_or_else(
            || {
                number.as_f64().is_some_and(|f| {
                    f.fract() == 0.0
                        && (MIN_SUPPORTED_ANALYSIS_VERSION as f64..=ANALYSIS_VERSION as f64)
                            .contains(&f)
                })
            },
            |n| (MIN_SUPPORTED_ANALYSIS_VERSION..=ANALYSIS_VERSION).contains(&n),
        ),
        _ => false,
    }
}

/// Python truthiness of a JSON value (`not payload.get("result")`).
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_none_or(|f| f != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

fn pending() -> Response {
    json_response(
        StatusCode::ACCEPTED,
        &json!({"state": "pending"}),
        "no-store",
    )
}

/// Compact JSON with Flask's trailing newline.
fn json_response(status: StatusCode, value: &Value, cache_control: &'static str) -> Response {
    let mut body =
        serde_json::to_vec(value).unwrap_or_else(|_| b"{\"state\":\"pending\"}".to_vec());
    body.push(b'\n');
    (
        status,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            ),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static(cache_control),
            ),
        ],
        body,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    fn app(root: &Path) -> Router {
        let mut state = AppState::new(root.join("app.db"), 1);
        state.ocr_cache_directory = root.join("ocr-cache").join("results");
        Router::new().merge(routes()).with_state(Arc::new(state))
    }

    fn write_corpus(root: &Path, text: &str) {
        let directory = root.join("ocr-cache").join("analysis");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("corpus.json"), text).unwrap();
    }

    async fn get_corpus(root: &Path) -> (StatusCode, String, String) {
        let response = app(root)
            .oneshot(
                Request::builder()
                    .uri("/api/analysis/corpus")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let cache = response.headers()[header::CACHE_CONTROL]
            .to_str()
            .unwrap()
            .to_owned();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, cache, String::from_utf8(body.to_vec()).unwrap())
    }

    async fn assert_pending(text: Option<&str>) {
        let dir = tempfile::tempdir().unwrap();
        if let Some(text) = text {
            write_corpus(dir.path(), text);
        }
        let (status, cache, body) = get_corpus(dir.path()).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{text:?}");
        assert_eq!(cache, "no-store");
        assert_eq!(body, "{\"state\":\"pending\"}\n");
    }

    #[tokio::test]
    async fn pending_when_missing_or_unusable() {
        let current = ANALYSIS_VERSION;
        assert_pending(None).await;
        assert_pending(Some("not json")).await;
        assert_pending(Some("[]")).await;
        assert_pending(Some("{}")).await;
        assert_pending(Some(&format!(
            "{{\"version\":{},\"result\":{{\"documents\":3}}}}",
            MIN_SUPPORTED_ANALYSIS_VERSION - 1
        )))
        .await;
        assert_pending(Some(&format!(
            "{{\"version\":{},\"result\":{{\"a\":1}}}}",
            current + 1
        )))
        .await;
        assert_pending(Some(&format!(
            "{{\"version\":\"{current}\",\"result\":{{\"a\":1}}}}"
        )))
        .await;
        assert_pending(Some(&format!("{{\"version\":{current}}}"))).await;
        assert_pending(Some(&format!("{{\"version\":{current},\"result\":null}}"))).await;
        assert_pending(Some(&format!("{{\"version\":{current},\"result\":{{}}}}"))).await;
        assert_pending(Some(&format!("{{\"version\":{current},\"result\":[]}}"))).await;
    }

    #[tokio::test]
    async fn serves_legacy_and_current_corpora_without_optional_fields() {
        for version in [13, ANALYSIS_VERSION] {
            let dir = tempfile::tempdir().unwrap();
            write_corpus(
                dir.path(),
                &format!(
                    "{{\"version\":{version},\"built_at\":\"2026-12-01T00:00:00+00:00\",\"result\":{{\"documents\":3,\"words\":[\"kata\"]}}}}"
                ),
            );
            let (status, cache, body) = get_corpus(dir.path()).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(cache, "public, max-age=300");
            assert_eq!(
                body,
                "{\"built_at\":\"2026-12-01T00:00:00+00:00\",\"corpus\":{\"documents\":3,\"words\":[\"kata\"]}}\n"
            );
        }
    }

    #[test]
    fn version_and_truthiness_follow_python() {
        assert!(version_matches(&json!(ANALYSIS_VERSION)));
        assert!(version_matches(&json!(ANALYSIS_VERSION as f64)));
        assert!(version_matches(&json!(13)));
        assert!(version_matches(&json!(13.0)));
        assert!(!version_matches(&json!(12)));
        assert!(!version_matches(&json!(
            (MIN_SUPPORTED_ANALYSIS_VERSION - 1) as f64
        )));
        assert!(!version_matches(&json!((ANALYSIS_VERSION + 1) as f64)));
        assert!(!version_matches(&json!(13.5)));
        assert!(!version_matches(&json!(true)));
        assert!(!version_matches(&json!("12")));
        assert!(truthy(&json!({"a": 0})));
        assert!(truthy(&json!(1)));
        assert!(!truthy(&json!(0)));
        assert!(!truthy(&json!("")));
        assert!(!truthy(&json!(false)));
    }
}
