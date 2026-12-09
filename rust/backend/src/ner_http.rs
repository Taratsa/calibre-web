//! Remote NER service: `POST /v1/ner` runs the entity model out of process, like TurboOCR does for OCR.
//!
//! The app's entity job calls it (`NER_URL`, see `entity_job::Remote`) so the model's CPU and memory stay out of the
//! web process and a heavier checkpoint can be swapped without rebuilding the backend. The service returns raw model
//! spans only; the gazetteer, the aggregation and the store stay in the app, so this endpoint is model-agnostic.
//!
//! Contract: `{"sentences": ["..."]}` -> `{"mentions": [[{"start":0,"end":7,"category":"person"}, ...], ...]}`, one
//! inner list per sentence in the request order, byte offsets into that sentence. `category` is one of `person`,
//! `location`, `organization`, `event`, `law` or `date` (`entities::Category::ALL`). A service built before `event`,
//! `law` and `date` existed sends only the first three, which the app accepts, but then no event, law or year is ever
//! found: redeploy the remote image with this version. 400 for an invalid body, 503 when the model files or ONNX
//! Runtime are absent, 500 for an inference error.

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use taratsa_text::entities;

/// A request is one book's sample; anything larger is a caller error, not a book.
const MAX_SENTENCES: usize = 256;
const MAX_BYTES: usize = 1_000_000;

#[derive(Clone)]
struct NerState {
    model_root: PathBuf,
    /// One inference at a time: the model is 110 MB per loaded thread, and the batch job sends books sequentially.
    permits: Arc<tokio::sync::Semaphore>,
}

#[derive(Deserialize)]
struct NerRequest {
    sentences: Vec<String>,
}

/// The service router. Configures the model directory once; loading happens on the first request.
pub fn router(model_root: PathBuf) -> Router {
    entities::configure(&model_root.to_string_lossy());
    let state = NerState {
        model_root,
        permits: Arc::new(tokio::sync::Semaphore::new(1)),
    };
    Router::new()
        .route("/healthz/live", get(|| async { "ok" }))
        .route("/healthz/ready", get(ready))
        .route("/v1/ner", post(ner))
        .with_state(state)
}

async fn ready(State(state): State<NerState>) -> Response {
    if entities::available(&state.model_root) {
        // The files being there is not enough: until the session exists the next request still waits for it.
        if entities::loaded() {
            (StatusCode::OK, "ready\n").into_response()
        } else {
            (StatusCode::SERVICE_UNAVAILABLE, "model loading\n").into_response()
        }
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            format!("model not available in {}\n", state.model_root.display()),
        )
            .into_response()
    }
}

async fn ner(State(state): State<NerState>, Json(request): Json<NerRequest>) -> Response {
    let sentences = request.sentences;
    let bytes: usize = sentences.iter().map(String::len).sum();
    if sentences.len() > MAX_SENTENCES || bytes > MAX_BYTES {
        return error(
            StatusCode::BAD_REQUEST,
            format!("at most {MAX_SENTENCES} sentences and {MAX_BYTES} bytes per request"),
        );
    }
    if !entities::available(&state.model_root) {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("model not available in {}", state.model_root.display()),
        );
    }
    let permit = match state.permits.acquire().await {
        Ok(permit) => permit,
        Err(_) => return error(StatusCode::INTERNAL_SERVER_ERROR, "service shutting down"),
    };
    let inference = tokio::task::spawn_blocking(move || entities::spans(&sentences)).await;
    drop(permit);
    match inference {
        Ok(Ok(mentions)) => {
            let rows: Vec<Value> = mentions
                .iter()
                .map(|spans| {
                    Value::Array(
                        spans
                            .iter()
                            .map(|mention| {
                                json!({
                                    "start": mention.start,
                                    "end": mention.end,
                                    "category": mention.category.as_str(),
                                })
                            })
                            .collect(),
                    )
                })
                .collect();
            (StatusCode::OK, Json(json!({ "mentions": rows }))).into_response()
        }
        Ok(Err(message)) => error(StatusCode::INTERNAL_SERVER_ERROR, message),
        Err(join) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("inference task failed: {join}"),
        ),
    }
}

fn error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    fn app() -> Router {
        router(PathBuf::from("/nonexistent/ner-model"))
    }

    async fn call(request: Request<Body>) -> (StatusCode, String) {
        let response = app().oneshot(request).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    fn post(body: &str) -> Request<Body> {
        Request::post("/v1/ner")
            .header("content-type", "application/json")
            .body(Body::from(body.to_owned()))
            .unwrap()
    }

    #[tokio::test]
    async fn health_is_live_and_readiness_reports_the_missing_model() {
        let live = Request::get("/healthz/live").body(Body::empty()).unwrap();
        assert_eq!(call(live).await.0, StatusCode::OK);
        let ready = Request::get("/healthz/ready").body(Body::empty()).unwrap();
        let (status, body) = call(ready).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(body.contains("model not available"), "{body}");
    }

    #[tokio::test]
    async fn invalid_bodies_and_batches_are_refused() {
        assert!(call(post("{}")).await.0.is_client_error());
        assert!(call(post("not json")).await.0.is_client_error());
        let many = serde_json::json!({ "sentences": vec!["x"; MAX_SENTENCES + 1] }).to_string();
        let (status, body) = call(post(&many)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.contains("at most"), "{body}");
    }

    #[tokio::test]
    async fn a_valid_request_without_a_model_is_a_clear_503() {
        let (status, body) = call(post(r#"{"sentences":["Soekarno di Jakarta."]}"#)).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(body.contains("model not available"), "{body}");
    }
}
