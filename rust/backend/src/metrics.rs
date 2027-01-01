//! `/metrics`: Prometheus text exposition of the `calibre_*` series Flask's `cps/web.py` defined.
//!
//! Every `calibre_*` series is a counter or histogram that lives in the serving process's memory and is fed by the
//! requests that process handles (`after_request_metrics`, the SQLAlchemy cursor hooks and the cover helpers); none of
//! them is derived from `metadata.db` or `app.db`. This process computes them the same way, over the requests it
//! handles itself: [`track`] is the `after_request` hook (a `from_fn_with_state` layer the router must wrap around the
//! routes) and [`observe_db_query`], [`cover_request`] and [`observe_cover_conversion`] are the other feeders.
//!
//! Output matches `prometheus_client.generate_latest()`: the same names, label names, help texts, histogram buckets,
//! `_created` gauges, label ordering (sorted by name), float formatting (`floatToGoString`) and family order
//! (`REQUEST_COUNT`, `REQUEST_LATENCY`, `DB_QUERY_TIME`, `DB_QUERY_COUNT`, `COVER_REQUESTS`, `SLOW_REQUEST_COUNT`,
//! `COVER_CONVERSION_TIME`, `RESPONSE_SIZE`, `SLOW_DB_QUERY_COUNT`). Differences, all forced by the runtime:
//! the `endpoint` label is the matched route pattern (`/book/{id}`) because Rust has no Flask endpoint names, and the
//! `python_*` collectors do not exist (the `process_*` collector is reproduced from `/proc`). The extra
//! `taratsa_backend_*` series describe this process only.

use crate::AppState;
use crate::pyjson::{Py, dumps};
use crate::scan_metrics::ScanMetrics;
use axum::Router;
use axum::body::Body;
use axum::extract::{MatchedPath, Request, State};
use axum::http::{HeaderValue, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tracing::Instrument;

/// `prometheus_client.CONTENT_TYPE_LATEST`, which Flask's `/metrics` sends.
const CONTENT_TYPE_LATEST: &str = "text/plain; version=0.0.4; charset=utf-8";

/// `Histogram(..., buckets=[...])` of each family, plus the implicit `+Inf`.
const REQUEST_LATENCY_BUCKETS: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0,
];
const DB_QUERY_BUCKETS: &[f64] = &[0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5];
const COVER_CONVERSION_BUCKETS: &[f64] = &[0.01, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5];
const THUMBNAIL_LABELS: &[&str] = &["resolution", "format"];
const RESPONSE_SIZE_BUCKETS: &[f64] = &[
    100.0,
    1000.0,
    10000.0,
    100_000.0,
    500_000.0,
    1_000_000.0,
    5_000_000.0,
];

/// `after_request_metrics`: a request slower than this is a slow request (`threshold_ms="500"`).
const SLOW_REQUEST_MS: f64 = 500.0;
/// `after_cursor_execute`: a query slower than this is a slow query (`threshold_ms="100"`).
const SLOW_DB_QUERY_SECONDS: f64 = 0.1;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Counter,
    Histogram,
    Gauge,
}

struct Series {
    labels: Vec<(&'static str, String)>,
    created: f64,
    /// Counter value, or the histogram's observation sum.
    value: f64,
    /// Histogram only: observations per bucket (not cumulative), `+Inf` last.
    buckets: Vec<f64>,
}

struct Family {
    /// The family name as `prometheus_client` stores it (a counter loses its `_total`); output adds it back.
    name: &'static str,
    help: &'static str,
    kind: Kind,
    label_names: &'static [&'static str],
    bounds: &'static [f64],
    series: Vec<Series>,
}

impl Family {
    const fn new(
        name: &'static str,
        help: &'static str,
        kind: Kind,
        label_names: &'static [&'static str],
        bounds: &'static [f64],
    ) -> Self {
        Self {
            name,
            help,
            kind,
            label_names,
            bounds,
            series: Vec::new(),
        }
    }

    /// `family.labels(**values)`: the series for these label values, created (and timestamped) on first use.
    fn series_for(&mut self, values: &[&str]) -> &mut Series {
        debug_assert_eq!(values.len(), self.label_names.len());
        let found = self.series.iter().position(|series| {
            series
                .labels
                .iter()
                .map(|(_, value)| value.as_str())
                .eq(values.iter().copied())
        });
        let index = found.unwrap_or_else(|| {
            let buckets = if self.kind == Kind::Histogram {
                vec![0.0; self.bounds.len() + 1]
            } else {
                Vec::new()
            };
            self.series.push(Series {
                labels: self
                    .label_names
                    .iter()
                    .copied()
                    .zip(values.iter().map(|value| (*value).to_owned()))
                    .collect(),
                created: unix_now(),
                value: 0.0,
                buckets,
            });
            self.series.len() - 1
        });
        &mut self.series[index]
    }

    fn inc(&mut self, values: &[&str]) {
        self.series_for(values).value += 1.0;
    }

    fn observe(&mut self, values: &[&str], amount: f64) {
        let bounds = self.bounds;
        let series = self.series_for(values);
        series.value += amount;
        let slot = bounds
            .iter()
            .position(|bound| amount <= *bound)
            .unwrap_or(bounds.len());
        series.buckets[slot] += 1.0;
    }
}

/// The metric objects of `cps/web.py` in definition order, followed by Rust thumbnail metrics.
struct Registry {
    request_count: Family,
    request_latency: Family,
    db_query_time: Family,
    db_query_count: Family,
    cover_requests: Family,
    slow_request_count: Family,
    cover_conversion_time: Family,
    response_size: Family,
    slow_db_query_count: Family,
    thumbnail_hits: Family,
    thumbnail_misses: Family,
    thumbnail_conversions: Family,
    thumbnail_errors: Family,
    thumbnail_conversion_time: Family,
    thumbnail_queue_wait: Family,
    thumbnail_inflight: Family,
}

impl Registry {
    const fn new() -> Self {
        Self {
            request_count: Family::new(
                "calibre_http_requests",
                "Total HTTP requests",
                Kind::Counter,
                &["method", "endpoint", "status"],
                &[],
            ),
            request_latency: Family::new(
                "calibre_http_request_duration_seconds",
                "HTTP request latency",
                Kind::Histogram,
                &["method", "endpoint"],
                REQUEST_LATENCY_BUCKETS,
            ),
            db_query_time: Family::new(
                "calibre_db_query_duration_seconds",
                "Database query latency",
                Kind::Histogram,
                &["query_type"],
                DB_QUERY_BUCKETS,
            ),
            db_query_count: Family::new(
                "calibre_db_query",
                "Database queries executed",
                Kind::Counter,
                &["query_type"],
                &[],
            ),
            cover_requests: Family::new(
                "calibre_cover_requests",
                "Total cover image requests",
                Kind::Counter,
                &["resolution", "converted_to_webp"],
                &[],
            ),
            slow_request_count: Family::new(
                "calibre_slow_requests",
                "Requests exceeding latency threshold",
                Kind::Counter,
                &["endpoint", "threshold_ms"],
                &[],
            ),
            cover_conversion_time: Family::new(
                "calibre_cover_conversion_duration_seconds",
                "Cover image WebP conversion latency",
                Kind::Histogram,
                &["resolution"],
                COVER_CONVERSION_BUCKETS,
            ),
            response_size: Family::new(
                "calibre_http_response_size_bytes",
                "HTTP response size in bytes",
                Kind::Histogram,
                &["endpoint"],
                RESPONSE_SIZE_BUCKETS,
            ),
            slow_db_query_count: Family::new(
                "calibre_slow_db_queries",
                "Database queries exceeding threshold",
                Kind::Counter,
                &["query_type", "threshold_ms"],
                &[],
            ),
            thumbnail_hits: Family::new(
                "taratsa_thumbnail_cache_hits",
                "Thumbnail requests served from the initial cache lookup",
                Kind::Counter,
                THUMBNAIL_LABELS,
                &[],
            ),
            thumbnail_misses: Family::new(
                "taratsa_thumbnail_cache_misses",
                "Thumbnail requests missing the cache, including concurrent misses",
                Kind::Counter,
                THUMBNAIL_LABELS,
                &[],
            ),
            thumbnail_conversions: Family::new(
                "taratsa_thumbnail_conversions",
                "Completed thumbnail conversion attempts, including failures",
                Kind::Counter,
                THUMBNAIL_LABELS,
                &[],
            ),
            thumbnail_errors: Family::new(
                "taratsa_thumbnail_generation_errors",
                "Failed thumbnail conversion attempts",
                Kind::Counter,
                THUMBNAIL_LABELS,
                &[],
            ),
            thumbnail_conversion_time: Family::new(
                "taratsa_thumbnail_conversion_seconds",
                "Thumbnail generation time excluding queue wait",
                Kind::Histogram,
                THUMBNAIL_LABELS,
                REQUEST_LATENCY_BUCKETS,
            ),
            thumbnail_queue_wait: Family::new(
                "taratsa_thumbnail_queue_wait_seconds",
                "Time waiting to start an actual thumbnail conversion",
                Kind::Histogram,
                THUMBNAIL_LABELS,
                REQUEST_LATENCY_BUCKETS,
            ),
            thumbnail_inflight: Family::new(
                "taratsa_thumbnail_inflight",
                "Thumbnail conversions currently running",
                Kind::Gauge,
                THUMBNAIL_LABELS,
                &[],
            ),
        }
    }

    fn families(&self) -> [&Family; 16] {
        [
            &self.request_count,
            &self.request_latency,
            &self.db_query_time,
            &self.db_query_count,
            &self.cover_requests,
            &self.slow_request_count,
            &self.cover_conversion_time,
            &self.response_size,
            &self.slow_db_query_count,
            &self.thumbnail_hits,
            &self.thumbnail_misses,
            &self.thumbnail_conversions,
            &self.thumbnail_errors,
            &self.thumbnail_conversion_time,
            &self.thumbnail_queue_wait,
            &self.thumbnail_inflight,
        ]
    }
}

static REGISTRY: Mutex<Registry> = Mutex::new(Registry::new());
static SCANS: LazyLock<Mutex<ScanMetrics>> = LazyLock::new(Mutex::default);
static MCP_CALLS: LazyLock<Mutex<BTreeMap<(String, String), f64>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

fn registry() -> std::sync::MutexGuard<'static, Registry> {
    REGISTRY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn unix_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// Count one MCP `tools/call` outcome (`tool` is one of the fixed tool names, `status` is `ok`, `error` or
/// `rate_limited`). These are deliberately outside the Flask-parity `calibre_*` families.
pub fn mcp_tool_call(tool: &str, status: &str) {
    let mut calls = MCP_CALLS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *calls
        .entry((tool.to_owned(), status.to_owned()))
        .or_insert(0.0) += 1.0;
}

fn render_mcp(out: &mut String) {
    let calls = MCP_CALLS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if calls.is_empty() {
        return;
    }
    let _ = writeln!(
        out,
        "# HELP taratsa_mcp_tool_calls_total MCP tool calls by tool and status."
    );
    let _ = writeln!(out, "# TYPE taratsa_mcp_tool_calls_total counter");
    for ((tool, status), count) in calls.iter() {
        sample(
            out,
            "taratsa_mcp_tool_calls_total",
            &[("tool", tool.clone()), ("status", status.clone())],
            *count,
        );
    }
}

/// `after_request_metrics`: count the response, observe its latency and size, count it as slow past 500 ms.
pub fn record_request(
    method: &str,
    endpoint: &str,
    status: u16,
    seconds: f64,
    content_length: u64,
) {
    let mut registry = registry();
    registry
        .request_count
        .inc(&[method, endpoint, &status.to_string()]);
    registry
        .request_latency
        .observe(&[method, endpoint], seconds);
    if content_length > 0 {
        registry
            .response_size
            .observe(&[endpoint], content_length as f64);
    }
    if seconds * 1000.0 > SLOW_REQUEST_MS {
        registry.slow_request_count.inc(&[endpoint, "500"]);
    }
}

/// `after_cursor_execute`: one database query on behalf of `query_type` (the request's endpoint).
pub fn observe_db_query(query_type: &str, seconds: f64) {
    let mut registry = registry();
    registry.db_query_time.observe(&[query_type], seconds);
    registry.db_query_count.inc(&[query_type]);
    if seconds > SLOW_DB_QUERY_SECONDS {
        registry.slow_db_query_count.inc(&[query_type, "100"]);
    }
}

/// `COVER_REQUESTS.labels(resolution=..., converted_to_webp="true"|"false").inc()`.
pub fn cover_request(resolution: &str, converted_to_webp: bool) {
    registry()
        .cover_requests
        .inc(&[resolution, if converted_to_webp { "true" } else { "false" }]);
}

/// `COVER_CONVERSION_TIME.labels(resolution=...).observe(seconds)`.
pub fn observe_cover_conversion(resolution: &str, seconds: f64) {
    registry()
        .cover_conversion_time
        .observe(&[resolution], seconds);
}

fn thumbnail_labels(resolution: i64, webp: bool) -> [&'static str; 2] {
    let size = match resolution {
        1 => "sm",
        2 => "md",
        4 => "lg",
        _ => "other",
    };
    [size, if webp { "webp" } else { "jpeg" }]
}

pub(crate) fn thumbnail_cache(resolution: i64, webp: bool, hit: bool) {
    let labels = thumbnail_labels(resolution, webp);
    if hit {
        registry().thumbnail_hits.inc(&labels);
    } else {
        registry().thumbnail_misses.inc(&labels);
    }
}

pub(crate) fn thumbnail_queue_wait(resolution: i64, webp: bool, seconds: f64) {
    registry()
        .thumbnail_queue_wait
        .observe(&thumbnail_labels(resolution, webp), seconds);
}

/// Keep the gauge tied to the blocking work, even on unwind or client disconnect.
struct ThumbnailConversion {
    labels: [&'static str; 2],
    started: Instant,
    succeeded: bool,
}

impl Drop for ThumbnailConversion {
    fn drop(&mut self) {
        let seconds = self.started.elapsed().as_secs_f64();
        let mut metrics = registry();
        metrics.thumbnail_inflight.series_for(&self.labels).value -= 1.0;
        metrics.thumbnail_conversions.inc(&self.labels);
        metrics
            .thumbnail_conversion_time
            .observe(&self.labels, seconds);
        if !self.succeeded {
            metrics.thumbnail_errors.inc(&self.labels);
        }
    }
}

pub(crate) fn thumbnail_conversion(
    resolution: i64,
    webp: bool,
    convert: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let labels = thumbnail_labels(resolution, webp);
    registry().thumbnail_inflight.inc(&labels);
    let mut attempt = ThumbnailConversion {
        labels,
        started: Instant::now(),
        succeeded: false,
    };
    let result = convert();
    attempt.succeeded = result.is_ok();
    result
}

/// The `after_request` hook: wrap the router with `axum::middleware::from_fn(metrics::track)`.
pub async fn track(request: Request, next: Next) -> Response {
    let started = Instant::now();
    // HTTP method tokens are client-controlled: an arbitrary token would create a new series per request.
    let method = match request.method().as_str() {
        known @ ("GET" | "HEAD" | "POST" | "PUT" | "PATCH" | "DELETE" | "OPTIONS") => {
            known.to_owned()
        }
        _ => "other".to_owned(),
    };
    let endpoint = request
        .extensions()
        .get::<MatchedPath>()
        .map_or_else(|| "unknown".to_owned(), |path| path.as_str().to_owned());
    let span = tracing::debug_span!("http.request", method = %method, endpoint = %endpoint);
    let response = next.run(request).instrument(span).await;
    // `response.content_length`: the declared `Content-Length`, absent for streamed bodies.
    let content_length = response
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    record_request(
        &method,
        &endpoint,
        response.status().as_u16(),
        started.elapsed().as_secs_f64(),
        content_length,
    );
    response
}

pub fn routes() -> Router<Arc<AppState>> {
    Router::new().route("/metrics", get(metrics))
}

/// `prometheus_client.utils.floatToGoString`.
fn go_float(value: f64) -> String {
    if value.is_infinite() {
        return if value > 0.0 { "+Inf" } else { "-Inf" }.to_owned();
    }
    if value.is_nan() {
        return "NaN".to_owned();
    }
    // `repr(float)` is what `json.dumps` prints for a finite float.
    let text = dumps(&Py::Float(value));
    let dot = text.find('.').map_or(-1, |index| index as i64);
    if value > 0.0 && dot > 6 {
        let dot = dot as usize;
        let mantissa = format!("{}.{}{}", &text[..1], &text[1..dot], &text[dot + 1..]);
        let mantissa = mantissa.trim_end_matches(['0', '.']);
        return format!("{mantissa}e+{:02}", dot - 1);
    }
    text
}

fn escape_help(help: &str) -> String {
    help.replace('\\', "\\\\").replace('\n', "\\n")
}

fn escape_label(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('"', "\\\"")
}

fn sample(out: &mut String, name: &str, labels: &[(&str, String)], value: f64) {
    let mut sorted: Vec<&(&str, String)> = labels.iter().collect();
    sorted.sort_by_key(|(key, _)| *key);
    out.push_str(name);
    if !sorted.is_empty() {
        let body: Vec<String> = sorted
            .iter()
            .map(|(key, value)| format!("{key}=\"{}\"", escape_label(value)))
            .collect();
        let _ = write!(out, "{{{}}}", body.join(","));
    }
    let _ = writeln!(out, " {}", go_float(value));
}

fn render_family(out: &mut String, family: &Family) {
    let (exposed, kind) = match family.kind {
        Kind::Counter => (format!("{}_total", family.name), "counter"),
        Kind::Histogram => (family.name.to_owned(), "histogram"),
        Kind::Gauge => (family.name.to_owned(), "gauge"),
    };
    let help = escape_help(family.help);
    let _ = writeln!(out, "# HELP {exposed} {help}");
    let _ = writeln!(out, "# TYPE {exposed} {kind}");
    for series in &family.series {
        match family.kind {
            Kind::Counter | Kind::Gauge => sample(out, &exposed, &series.labels, series.value),
            Kind::Histogram => {
                let mut cumulative = 0.0;
                let mut total = 0.0;
                for (index, count) in series.buckets.iter().enumerate() {
                    cumulative += count;
                    total = cumulative;
                    let bound = family.bounds.get(index).copied().unwrap_or(f64::INFINITY);
                    let mut labels = series.labels.clone();
                    labels.push(("le", go_float(bound)));
                    sample(out, &format!("{exposed}_bucket"), &labels, cumulative);
                }
                sample(out, &format!("{exposed}_count"), &series.labels, total);
                sample(out, &format!("{exposed}_sum"), &series.labels, series.value);
            }
        }
    }
    // `generate_latest` moves the `_created` samples into a gauge of their own after the family (only when it has samples).
    if family.kind == Kind::Gauge || family.series.is_empty() {
        return;
    }
    let _ = writeln!(out, "# HELP {}_created {help}", family.name);
    let _ = writeln!(out, "# TYPE {}_created gauge", family.name);
    for series in &family.series {
        sample(
            out,
            &format!("{}_created", family.name),
            &series.labels,
            series.created,
        );
    }
}

/// `ProcessCollector` over `/proc`, in `prometheus_client`'s order. Clock ticks (100) and page size (4096) are the
/// Linux defaults it assumes when `os.sysconf` is unavailable; absent `/proc` files simply drop their series.
fn render_process(out: &mut String) {
    const TICKS: f64 = 100.0;
    const PAGE: f64 = 4096.0;
    let mut gauge = |name: &str, help: &str, kind: &str, value: f64| {
        let _ = writeln!(out, "# HELP {name} {help}");
        let _ = writeln!(out, "# TYPE {name} {kind}");
        let _ = writeln!(out, "{name} {}", go_float(value));
    };
    let Ok(stat) = std::fs::read_to_string("/proc/self/stat") else {
        return;
    };
    // Fields after the parenthesised command name; index 0 is the state (field 3 of proc(5)).
    let Some(rest) = stat.rsplit_once(')').map(|(_, rest)| rest) else {
        return;
    };
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let field = |number: usize| {
        fields
            .get(number - 3)
            .and_then(|text| text.parse::<f64>().ok())
    };
    if let Some(virtual_bytes) = field(23) {
        gauge(
            "process_virtual_memory_bytes",
            "Virtual memory size in bytes.",
            "gauge",
            virtual_bytes,
        );
    }
    if let Some(pages) = field(24) {
        gauge(
            "process_resident_memory_bytes",
            "Resident memory size in bytes.",
            "gauge",
            pages * PAGE,
        );
    }
    let boot = std::fs::read_to_string("/proc/stat").ok().and_then(|text| {
        text.lines()
            .find_map(|line| line.strip_prefix("btime "))
            .and_then(|value| value.trim().parse::<f64>().ok())
    });
    if let (Some(boot), Some(start)) = (boot, field(22)) {
        gauge(
            "process_start_time_seconds",
            "Start time of the process since unix epoch in seconds.",
            "gauge",
            boot + start / TICKS,
        );
    }
    if let (Some(user), Some(system)) = (field(14), field(15)) {
        gauge(
            "process_cpu_seconds_total",
            "Total user and system CPU time spent in seconds.",
            "counter",
            (user + system) / TICKS,
        );
    }
    if let Ok(entries) = std::fs::read_dir("/proc/self/fd") {
        gauge(
            "process_open_fds",
            "Number of open file descriptors.",
            "gauge",
            entries.count().saturating_sub(1) as f64,
        );
    }
    let limit = std::fs::read_to_string("/proc/self/limits")
        .ok()
        .and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("Max open files"))
                .and_then(|rest| rest.split_whitespace().next().map(str::to_owned))
        });
    if let Some(limit) = limit {
        let value = limit.parse::<f64>().unwrap_or(f64::INFINITY);
        gauge(
            "process_max_fds",
            "Maximum number of open file descriptors.",
            "gauge",
            value,
        );
    }
}

fn render(registry: &Registry, uptime_seconds: f64, now_seconds: f64) -> String {
    let mut out = String::new();
    render_process(&mut out);
    for family in registry.families() {
        render_family(&mut out, family);
    }
    let _ = write!(
        out,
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
    );
    render_mcp(&mut out);
    out
}

async fn metrics(State(state): State<Arc<AppState>>) -> Response {
    let uptime = state.started.elapsed().as_secs_f64();
    let mut body = render(&registry(), uptime, unix_now());
    let running = state.queue().running();
    if !running.is_empty() {
        body.push_str("# TYPE taratsa_task_progress gauge\n");
        for (name, progress) in running {
            sample(
                &mut body,
                "taratsa_task_progress",
                &[("task", name)],
                progress,
            );
        }
    }
    // The first scrape after a start reads both attempt logs whole.
    match tokio::task::spawn_blocking(move || {
        SCANS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .render(&crate::gallery_stats::default_cache_dir(), &mut body);
        body
    })
    .await
    {
        Ok(body) => text_response(body),
        Err(error) => {
            tracing::error!("[metrics] rendering failed: {error}");
            axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

fn text_response(body: String) -> Response {
    let mut response = Body::from(body).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(CONTENT_TYPE_LATEST),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_float_matches_prometheus_client() {
        for (value, expected) in [
            (1.0, "1.0"),
            (0.005, "0.005"),
            (100.0, "100.0"),
            (5_000_000.0, "5.0e+06"),
            (1_234_567.0, "1.234567e+06"),
            (100_000.0, "100000.0"),
            (500_000.0, "500000.0"),
            (1_000_000.0, "1.0e+06"),
            (1_796_130_255.142_755_3, "1.7961302551427553e+09"),
            (f64::INFINITY, "+Inf"),
        ] {
            // prometheus_client: `floatToGoString(5000000.0)` is '5e+06' (rstrip('0.') eats the fraction)
            let want = match expected {
                "5.0e+06" => "5e+06",
                "1.0e+06" => "1e+06",
                other => other,
            };
            assert_eq!(go_float(value), want, "{value}");
        }
    }

    #[test]
    fn counters_and_histograms_render_like_generate_latest() {
        let mut registry = Registry::new();
        registry.request_count.inc(&["GET", "web.index", "200"]);
        registry
            .request_latency
            .observe(&["GET", "web.index"], 0.03);
        registry.response_size.observe(&["a"], 1500.0);
        let text = render(&registry, 1.0, 100.0);
        for line in [
            "# HELP calibre_http_requests_total Total HTTP requests\n",
            "# TYPE calibre_http_requests_total counter\n",
            "calibre_http_requests_total{endpoint=\"web.index\",method=\"GET\",status=\"200\"} 1.0\n",
            "# HELP calibre_http_requests_created Total HTTP requests\n",
            "# TYPE calibre_http_requests_created gauge\n",
            "calibre_http_request_duration_seconds_bucket{endpoint=\"web.index\",le=\"0.025\",method=\"GET\"} 0.0\n",
            "calibre_http_request_duration_seconds_bucket{endpoint=\"web.index\",le=\"0.05\",method=\"GET\"} 1.0\n",
            "calibre_http_request_duration_seconds_bucket{endpoint=\"web.index\",le=\"+Inf\",method=\"GET\"} 1.0\n",
            "calibre_http_request_duration_seconds_count{endpoint=\"web.index\",method=\"GET\"} 1.0\n",
            "calibre_http_request_duration_seconds_sum{endpoint=\"web.index\",method=\"GET\"} 0.03\n",
            "calibre_http_response_size_bytes_bucket{endpoint=\"a\",le=\"1000.0\"} 0.0\n",
            "calibre_http_response_size_bytes_bucket{endpoint=\"a\",le=\"10000.0\"} 1.0\n",
            "calibre_http_response_size_bytes_sum{endpoint=\"a\"} 1500.0\n",
        ] {
            assert!(text.contains(line), "missing {line:?} in\n{text}");
        }
        // families without observations still print HELP/TYPE, but no `_created` gauge (no samples)
        assert!(text.contains("# TYPE calibre_cover_requests_total counter\n"));
        assert!(!text.contains("calibre_slow_db_queries_created"));
        assert!(text.ends_with('\n'));
    }

    #[test]
    fn failed_thumbnail_conversion_releases_gauge_and_counts_error() {
        // Non-route sizes share a bounded label and cannot overlap real conversions.
        let result = thumbnail_conversion(999, false, || {
            let text = render(&registry(), 1.0, 100.0);
            assert!(text.contains(
                "taratsa_thumbnail_inflight{format=\"jpeg\",resolution=\"other\"} 1.0\n"
            ));
            Err("decode failed".to_owned())
        });
        assert_eq!(result.unwrap_err(), "decode failed");
        let text = render(&registry(), 1.0, 100.0);
        for (name, value) in [
            ("inflight", 0),
            ("conversions_total", 1),
            ("generation_errors_total", 1),
            ("conversion_seconds_count", 1),
        ] {
            assert!(text.contains(&format!(
                "taratsa_thumbnail_{name}{{format=\"jpeg\",resolution=\"other\"}} {value}.0\n"
            )));
        }
        assert!(!text.contains("taratsa_thumbnail_inflight_created"));
    }

    #[test]
    fn slow_requests_and_queries_use_flasks_thresholds() {
        let mut registry = Registry::new();
        registry.slow_request_count.inc(&["x", "500"]);
        registry.slow_db_query_count.inc(&["x", "100"]);
        let text = render(&registry, 1.0, 100.0);
        assert!(
            text.contains("calibre_slow_requests_total{endpoint=\"x\",threshold_ms=\"500\"} 1.0\n")
        );
        assert!(text.contains(
            "calibre_slow_db_queries_total{query_type=\"x\",threshold_ms=\"100\"} 1.0\n"
        ));
    }

    #[tokio::test]
    async fn track_labels_requests_with_the_route_pattern() {
        use tower::ServiceExt;
        let app: Router = Router::new()
            .route("/book/{id}", get(|| async { "hello" }))
            .layer(axum::middleware::from_fn(track));
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/book/7")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let text = render(&registry(), 1.0, 100.0);
        assert!(text.contains(
            "calibre_http_requests_total{endpoint=\"/book/{id}\",method=\"GET\",status=\"200\"} 1.0\n"
        ));
    }
}
