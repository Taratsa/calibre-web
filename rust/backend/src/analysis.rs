//! `GET /api/analysis/corpus`: the stored corpus statistics of all analysed books, public and read-only.
//!
//! Flask (`analysis_corpus_api` / `load_corpus`) reads `<OCR cache dir>/../analysis/corpus.json`, a
//! `{version, built_at, result}` object the corpus build writes, and never computes anything. It answers
//! `200 {built_at, corpus: result}` (`Cache-Control: public, max-age=300`) when the file parses, its `version` equals
//! `ANALYSIS_VERSION` and `result` is truthy, and `202 {"state":"pending"}` (`Cache-Control: no-store`) otherwise. This
//! module does the same; any read, parse, version or result problem is the pending answer.
//!
//! The version is `ANALYSIS_VERSION` in `rust/taratsa_text/src/constants.rs` (13); bump it there, otherwise this route keeps
//! answering pending for a corpus Flask would serve, or the reverse.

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

/// The 200 response for the stored corpus, or `None` when none was built for this version.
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

/// Python's `payload.get("version") != ANALYSIS_VERSION`: `12` and `12.0` match, a boolean or string does not.
fn version_matches(value: &Value) -> bool {
    match value {
        Value::Number(number) => number.as_u64().map_or_else(
            || {
                number
                    .as_f64()
                    .is_some_and(|f| f == ANALYSIS_VERSION as f64)
            },
            |n| n == ANALYSIS_VERSION,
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
    async fn serves_the_current_corpus_without_its_version() {
        let dir = tempfile::tempdir().unwrap();
        write_corpus(
            dir.path(),
            &format!(
                "{{\"version\":{ANALYSIS_VERSION},\"built_at\":\"2026-12-01T00:00:00+00:00\",\"result\":{{\"documents\":3,\"words\":[\"kata\"]}}}}"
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

    #[test]
    fn version_and_truthiness_follow_python() {
        assert!(version_matches(&json!(ANALYSIS_VERSION)));
        assert!(version_matches(&json!(ANALYSIS_VERSION as f64)));
        assert!(!version_matches(&json!(true)));
        assert!(!version_matches(&json!("12")));
        assert!(truthy(&json!({"a": 0})));
        assert!(truthy(&json!(1)));
        assert!(!truthy(&json!(0)));
        assert!(!truthy(&json!("")));
        assert!(!truthy(&json!(false)));
    }
}
