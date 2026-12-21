//! Public discovery documents under `/.well-known`.
//!
//! These are the read-only discovery documents Flask publishes for agents and API clients.  The
//! JSON is rendered with Python's insertion order and escaping so that the Rust answers retain
//! the shape (and bytes) of the Flask `json.dumps(..., indent=2)` responses.

use crate::{AppState, pyjson};
use axum::Router;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use std::sync::Arc;

const JSON_CONTENT_TYPE: &str = "application/json";
const LINKSET_CONTENT_TYPE: &str =
    "application/linkset+json; profile=\"https://www.rfc-editor.org/info/rfc9727\"";

/// Register the two public discovery documents.
///
/// Flask's routes are GET routes with Werkzeug's automatic HEAD/OPTIONS handling, which Rust reproduces: GET and HEAD
/// render the document, OPTIONS answers 200 with `Allow`, and every other method is `405` with `Allow`.
pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/.well-known/api-catalog", any(api_catalog))
        .route("/.well-known/ard.json", any(ai_catalog))
}

#[derive(Debug)]
enum JsonNode {
    String(String),
    Array(Vec<JsonNode>),
    Object(Vec<(&'static str, JsonNode)>),
}

fn text(value: impl Into<String>) -> JsonNode {
    JsonNode::String(value.into())
}

fn array(values: impl IntoIterator<Item = JsonNode>) -> JsonNode {
    JsonNode::Array(values.into_iter().collect())
}

fn object(values: impl IntoIterator<Item = (&'static str, JsonNode)>) -> JsonNode {
    JsonNode::Object(values.into_iter().collect())
}

/// `json.dumps(value, indent=2)` for the string/array/object subset used by these documents.
fn pretty_json(value: &JsonNode) -> String {
    let mut output = String::new();
    write_pretty(&mut output, value, 0);
    output
}

fn write_pretty(output: &mut String, value: &JsonNode, level: usize) {
    match value {
        JsonNode::String(value) => output.push_str(&pyjson::dumps_string(value)),
        JsonNode::Array(values) => {
            if values.is_empty() {
                output.push_str("[]");
                return;
            }
            output.push('[');
            output.push('\n');
            for (index, value) in values.iter().enumerate() {
                write_indent(output, level + 1);
                write_pretty(output, value, level + 1);
                if index + 1 < values.len() {
                    output.push(',');
                }
                output.push('\n');
            }
            write_indent(output, level);
            output.push(']');
        }
        JsonNode::Object(values) => {
            if values.is_empty() {
                output.push_str("{}");
                return;
            }
            output.push('{');
            output.push('\n');
            for (index, (key, value)) in values.iter().enumerate() {
                write_indent(output, level + 1);
                output.push_str(&pyjson::dumps_string(key));
                output.push_str(": ");
                write_pretty(output, value, level + 1);
                if index + 1 < values.len() {
                    output.push(',');
                }
                output.push('\n');
            }
            write_indent(output, level);
            output.push('}');
        }
    }
}

fn write_indent(output: &mut String, level: usize) {
    output.extend(std::iter::repeat_n(' ', level * 2));
}

fn first_header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').next())
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// The public origin used by Flask's `_external=True` URLs, with the forwarded scheme accepted
/// by the production reverse proxy.  `X-Scheme` is Flask's own middleware convention; Caddy's
/// standard `X-Forwarded-Proto` is accepted as the fallback used by the Rust service.
fn origin(headers: &HeaderMap) -> String {
    let scheme = first_header(headers, "x-scheme")
        .or_else(|| first_header(headers, "x-forwarded-proto"))
        .filter(|value| value.eq_ignore_ascii_case("http") || value.eq_ignore_ascii_case("https"))
        .unwrap_or("http");
    let host = first_header(headers, "x-forwarded-host")
        .or_else(|| first_header(headers, header::HOST.as_str()))
        .unwrap_or("localhost");
    format!("{scheme}://{host}")
}

fn response(body: String, content_type: &'static str, cors: bool) -> Response {
    let mut response = (StatusCode::OK, body).into_response();
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    if cors {
        response.headers_mut().insert(
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            HeaderValue::from_static("*"),
        );
    }
    response
}

async fn serve(method: Method, headers: HeaderMap, render: fn(&str) -> Response) -> Response {
    const ALLOW: HeaderValue = HeaderValue::from_static("GET, HEAD, OPTIONS");
    match method {
        Method::GET | Method::HEAD => render(&origin(&headers)),
        Method::OPTIONS => {
            let mut response = (StatusCode::OK, "").into_response();
            response.headers_mut().insert(header::ALLOW, ALLOW);
            response
        }
        _ => {
            let mut response =
                (StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed\n").into_response();
            response.headers_mut().insert(header::ALLOW, ALLOW);
            response
        }
    }
}

async fn api_catalog(method: Method, headers: HeaderMap) -> Response {
    serve(method, headers, render_api_catalog).await
}

async fn ai_catalog(method: Method, headers: HeaderMap) -> Response {
    serve(method, headers, render_ai_catalog).await
}

fn render_api_catalog(base_url: &str) -> Response {
    let body = object([(
        "linkset",
        array([object([
            ("anchor", text(format!("{base_url}/opds/"))),
            (
                "service-desc",
                array([object([
                    ("href", text(format!("{base_url}/opds/osd"))),
                    ("type", text("application/atom+xml")),
                ])]),
            ),
            (
                "service-doc",
                array([object([
                    ("href", text(format!("{base_url}/llms.txt"))),
                    ("type", text("text/plain")),
                ])]),
            ),
        ])]),
    )]);
    response(pretty_json(&body), LINKSET_CONTENT_TYPE, false)
}

fn opds_queries() -> JsonNode {
    array([
        text("give me the OPDS acquisition feed for the ebook library"),
        text("download the OPDS catalog as Atom XML"),
        text("list ebook formats available on this OPDS endpoint"),
    ])
}

fn api_queries() -> JsonNode {
    array([
        text("find the API linkset describing this service"),
        text("show me the RFC 9727 service description for the ebook API"),
    ])
}

fn mcp_queries() -> JsonNode {
    array([
        text("search the Pustaka catalog for Sukarno"),
        text("find passages about reformasi inside the book text"),
        text("read the cached text of book 9036"),
    ])
}

fn render_ai_catalog(base_url: &str) -> Response {
    let body = object([
        ("specVersion", text("1.0")),
        (
            "host",
            object([
                ("displayName", text("Pustaka Taratsa")),
                ("identifier", text("did:web:taratsa.id")),
            ]),
        ),
        (
            "entries",
            array([
                object([
                    ("identifier", text("urn:air:taratsa.id:opds:catalog")),
                    ("displayName", text("Pustaka Taratsa OPDS Catalog")),
                    ("type", text("application/atom+xml;profile=opds-catalog")),
                    ("url", text(format!("{base_url}/opds/"))),
                    (
                        "description",
                        text(
                            "OPDS catalog feed for ebook reader apps and other OPDS clients, exposing navigation, search, and acquisition of books in EPUB and PDF.",
                        ),
                    ),
                    ("representativeQueries", opds_queries()),
                ]),
                object([
                    ("identifier", text("urn:air:taratsa.id:api:linkset")),
                    ("displayName", text("Calibre-Web API Linkset")),
                    ("type", text("application/linkset+json")),
                    ("url", text(format!("{base_url}/.well-known/api-catalog"))),
                    (
                        "description",
                        text(
                            "RFC 9727 linkset describing the service-description and service-doc URLs for the OPDS API of this Calibre-Web instance.",
                        ),
                    ),
                    ("representativeQueries", api_queries()),
                ]),
                object([
                    ("identifier", text("urn:air:taratsa.id:mcp:server")),
                    ("displayName", text("Pustaka Taratsa MCP Server")),
                    ("type", text("application/json")),
                    ("url", text(format!("{base_url}/mcp"))),
                    (
                        "description",
                        text(
                            "Read-only Model Context Protocol server (Streamable HTTP JSON-RPC, POST) for searching the public catalog and book text, fetching book metadata and reading cached book text.",
                        ),
                    ),
                    ("representativeQueries", mcp_queries()),
                ]),
            ]),
        ),
    ]);
    response(pretty_json(&body), JSON_CONTENT_TYPE, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use serde_json::Value;
    const API_FIXTURE: &str = include_str!("../tests/data/discovery_api.json");
    const AI_FIXTURE: &str = include_str!("../tests/data/discovery_ai.json");

    use tower::ServiceExt;

    fn app() -> Router {
        let state = AppState::new("/nonexistent/app.db".into(), 1);
        routes().with_state(Arc::new(state))
    }

    async fn get(
        app: &Router,
        path: &str,
        headers: &[(&str, &str)],
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let mut request = Request::builder()
            .method(Method::GET)
            .uri(path)
            .header(header::HOST, "pustaka.example");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = app
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let (parts, body) = response.into_parts();
        (
            parts.status,
            parts.headers,
            body.collect().await.unwrap().to_bytes().to_vec(),
        )
    }

    #[tokio::test]
    async fn all_documents_are_public_get_json_with_expected_urls() {
        let app = app();
        let (status, headers, body) = get(
            &app,
            "/.well-known/api-catalog",
            &[("x-forwarded-proto", "https")],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], LINKSET_CONTENT_TYPE);
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body, API_FIXTURE.as_bytes());
        assert_eq!(
            value["linkset"][0]["anchor"],
            "https://pustaka.example/opds/"
        );
        assert_eq!(
            value["linkset"][0]["service-desc"][0]["href"],
            "https://pustaka.example/opds/osd"
        );
        assert_eq!(
            value["linkset"][0]["service-doc"][0]["href"],
            "https://pustaka.example/llms.txt"
        );

        let (status, headers, body) = get(
            &app,
            "/.well-known/ard.json",
            &[("x-forwarded-proto", "https")],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], JSON_CONTENT_TYPE);
        assert_eq!(headers[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body, AI_FIXTURE.as_bytes());
        assert_eq!(value["entries"][0]["url"], "https://pustaka.example/opds/");
        assert_eq!(
            value["entries"][1]["url"],
            "https://pustaka.example/.well-known/api-catalog"
        );
        assert_eq!(value["entries"][2]["url"], "https://pustaka.example/mcp");
    }

    #[tokio::test]
    async fn retired_discovery_documents_return_not_found() {
        let app = app();
        for path in [
            "/.well-known/ai-catalog.json",
            "/.well-known/agent-skills/index.json",
            "/.well-known/agent-skills/agent-skills/SKILL.md",
            "/.well-known/mcp/server-card.json",
        ] {
            let (status, _, _) = get(&app, path, &[]).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        }
    }

    #[tokio::test]
    async fn other_methods_are_answered_without_flask() {
        let app = app();
        let response = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/.well-known/ard.json?x=1")
                    .header(header::HOST, "pustaka.example")
                    .body(Body::from("payload"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(response.headers()[header::ALLOW], "GET, HEAD, OPTIONS");
    }

    #[tokio::test]
    async fn pretty_output_matches_python_indentation_shape() {
        let body = render_ai_catalog("https://pustaka.example");
        let bytes = body.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(text.starts_with("{\n  \"specVersion\": "));
        assert!(text.ends_with("\n}"));
        assert!(!text.ends_with('\n'));
    }
}
