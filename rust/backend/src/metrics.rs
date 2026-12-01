//! `/metrics`: Prometheus text exposition of what this process itself owns.
//!
//! Flask's `/metrics` (`cps/web.py`) exposes `calibre_*` counters that live in Flask's own process and are only updated
//! by requests Flask handled. This process has no equivalent counters, so none are invented: the series here are
//! prefixed `taratsa_backend_` and describe only the Rust process. Pointing a scraper at this route therefore does NOT
//! replace Flask's series; keep `/metrics` on Flask (Caddy) until the `calibre_*` dashboards are retired or a second
//! scrape target is added.

use crate::AppState;
use axum::Router;
use axum::extract::State;
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// `prometheus_client.CONTENT_TYPE_LATEST`, which Flask's `/metrics` sends.
const CONTENT_TYPE_LATEST: &str = "text/plain; version=0.0.4; charset=utf-8";

pub fn routes() -> Router<Arc<AppState>> {
    Router::new().route("/metrics", get(metrics))
}

fn render(uptime_seconds: f64, now_seconds: f64) -> String {
    format!(
        "# HELP taratsa_backend_info Rust backend build information.\n\
         # TYPE taratsa_backend_info gauge\n\
         taratsa_backend_info{{version=\"{}\"}} 1.0\n\
         # HELP taratsa_backend_start_time_seconds Start time of the Rust backend process since the Unix epoch.\n\
         # TYPE taratsa_backend_start_time_seconds gauge\n\
         taratsa_backend_start_time_seconds {:?}\n\
         # HELP taratsa_backend_uptime_seconds Seconds since the Rust backend process started.\n\
         # TYPE taratsa_backend_uptime_seconds gauge\n\
         taratsa_backend_uptime_seconds {:?}\n",
        env!("CARGO_PKG_VERSION"),
        ((now_seconds - uptime_seconds) * 1000.0).round() / 1000.0,
        (uptime_seconds * 1000.0).round() / 1000.0,
    )
}

async fn metrics(State(state): State<Arc<AppState>>) -> Response {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64());
    let body = render(state.started.elapsed().as_secs_f64(), now);
    let mut response = body.into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(CONTENT_TYPE_LATEST),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::render;

    #[test]
    fn exposition_is_well_formed() {
        let text = render(12.3456, 1_700_000_100.0);
        assert!(text.ends_with('\n'));
        assert!(text.contains("taratsa_backend_uptime_seconds 12.346\n"));
        assert!(text.contains("taratsa_backend_start_time_seconds 1700000087.654\n"));
        assert!(text.contains(&format!(
            "taratsa_backend_info{{version=\"{}\"}} 1.0\n",
            env!("CARGO_PKG_VERSION")
        )));
        for line in text.lines().filter(|l| !l.starts_with('#')) {
            let (name, value) = line.rsplit_once(' ').unwrap();
            assert!(name.starts_with("taratsa_backend_"), "{line}");
            assert!(value.parse::<f64>().is_ok(), "{line}");
        }
        assert!(!text.contains("calibre_"));
    }
}
