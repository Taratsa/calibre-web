//! Server-side Umami events shared by the backend integrations (downloads, OPDS feeds and the MCP endpoint).
//!
//! Both events are sent asynchronously with the same payload shape to `/api/send`; a failed request is logged and
//! never affects the response. `DNT: 1` skips the event and `UMAMI_URL=off` disables it for the process.

use crate::AppState;
use axum::http::{HeaderMap, header};
use serde_json::{Value, json};
use std::sync::Arc;

/// The website id of `pustaka.taratsa.id` in Umami.
const UMAMI_WEBSITE_ID: &str = "0b57aeb6-d996-4d88-89fc-59ada511cd9c";

/// The first value of a header, empty when absent or not UTF-8.
pub(crate) fn header_text(headers: &HeaderMap, name: impl header::AsHeaderName) -> String {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned()
}

/// The first client address Cloudflare or a proxy forwarded.
pub(crate) fn client_ip(headers: &HeaderMap) -> String {
    let cloudflare = header_text(headers, "cf-connecting-ip");
    let cloudflare = cloudflare.trim();
    if !cloudflare.is_empty() {
        return cloudflare.to_owned();
    }
    header_text(headers, "x-forwarded-for")
        .split(',')
        .next()
        .unwrap_or("")
        .trim()
        .to_owned()
}

/// The country code Cloudflare adds to the request, empty when absent.
pub(crate) fn country(headers: &HeaderMap) -> String {
    header_text(headers, "cf-ipcountry")
}

/// Send one server-side Umami event. The caller owns any request logging; this only sends the event.
pub(crate) fn send_event(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    path: &str,
    name: &str,
    data: Value,
    fallback_agent: &str,
) {
    if header_text(headers, "dnt") == "1" {
        return;
    }
    let Some(url) = state.umami_url.clone() else {
        return;
    };
    let host = header_text(headers, header::HOST);
    let payload = json!({
        "payload": {
            "hostname": host.split(':').next().unwrap_or(""),
            "language": header_text(headers, header::ACCEPT_LANGUAGE),
            "url": path,
            "referrer": header_text(headers, header::REFERER),
            "website": UMAMI_WEBSITE_ID,
            "name": name,
            "data": data,
        },
        "type": "event",
    });
    let client = state.http_client.clone();
    let ua = header_text(headers, header::USER_AGENT);
    let agent = if ua.is_empty() {
        fallback_agent.to_owned()
    } else {
        ua
    };
    tokio::spawn(async move {
        let sent = client
            .post(url)
            .timeout(std::time::Duration::from_secs(5))
            .header(header::USER_AGENT, agent)
            .header(header::CONTENT_TYPE, "application/json")
            .body(payload.to_string())
            .send()
            .await;
        if let Err(error) = sent {
            tracing::error!("Umami tracking failed: {error}");
        }
    });
}
