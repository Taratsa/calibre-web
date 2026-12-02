//! `POST /admin/rebuild`: the admin dashboard's "Reseed and rebuild" button.
//!
//! The button drops a request file into the app's directory (`/config/rebuild-request`, the host's
//! `data/rebuild-request`); `pustaka-rebuildd` watches it, labels the run `request` and runs `build-frontend.sh`. No
//! network is opened and no token is stored in the container: the file is the whole protocol.
//!
//! The result travels in the redirect (`/admin/view?rebuild=queued|error|csrf`) because Rust does not write Flask's
//! session cookie, so `flash()` has no counterpart; the dashboard reads the query string.

use crate::admin::{Admin, require_admin};
use crate::twofa::{client_ip, csrf_ok, now, parse_form, redirect};
use crate::{AppState, authdb};
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::post;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const FORBIDDEN: (&str, &str) = (
    "Only administrators can rebuild the frontend.",
    "Hanya administrator yang dapat membangun ulang frontend.",
);

pub fn routes() -> Router<Arc<AppState>> {
    Router::new().route("/admin/rebuild", post(request))
}

/// The file `pustaka-rebuildd` watches (`REBUILD_REQUEST_FILE` in `rust/rebuildd/src/lib.rs`).
const REQUEST_FILE: &str = "rebuild-request";

fn request_path(app_db: &Path) -> PathBuf {
    app_db
        .parent()
        .map_or_else(|| PathBuf::from("/config"), |dir| dir.to_path_buf())
        .join(REQUEST_FILE)
}

/// Where `pustaka-rebuildd` reports its progress (`REBUILD_STATE_FILE`); the compose file mounts the host's `run/`
/// directory read-only at this path.
fn status_path() -> PathBuf {
    std::env::var_os("REBUILD_STATUS_FILE").map_or_else(
        || PathBuf::from("/rebuild-run/rebuild-status.json"),
        PathBuf::from,
    )
}

/// How long a click may wait for the daemon to say anything before the task gives up. The daemon polls every 5 s and
/// debounces 90 s, so a healthy one answers well inside this.
const NO_ANSWER: Duration = Duration::from_secs(180);
/// A rebuild is ~80 s; the daemon's own timeout is 30 min.
const RUN_LIMIT: Duration = Duration::from_secs(35 * 60);

/// One reading of the daemon's status file for the request the click wrote.
#[derive(Debug, PartialEq, Eq)]
enum Daemon {
    /// Nothing for this request yet.
    Silent,
    Queued(String),
    Running(String),
    Done(String),
    Failed(String),
}

fn read_status(path: &Path, request: &str) -> Daemon {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Daemon::Silent;
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Daemon::Silent;
    };
    // A status about an OLDER request (or one with no request: a data change) is not this click's.
    if value["request"].as_str() != Some(request) {
        return Daemon::Silent;
    }
    let message = value["message"].as_str().unwrap_or_default().to_owned();
    match value["state"].as_str() {
        Some("queued") => Daemon::Queued(message),
        Some("running") => Daemon::Running(message),
        Some("done") => Daemon::Done(message),
        Some("failed" | "skipped") => Daemon::Failed(message),
        _ => Daemon::Silent,
    }
}

/// Follow the daemon until it finishes this request, reporting into the task list. Polling is cheap (one small file);
/// it runs on the async runtime and never holds the job worker.
async fn follow(tracker: crate::jobs::Tracker, path: PathBuf, request: String) {
    let began = tokio::time::Instant::now();
    let mut started_at: Option<tokio::time::Instant> = None;
    tracker.message("Request sent to the rebuild daemon");
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let reading = {
            let (path, request) = (path.clone(), request.clone());
            tokio::task::spawn_blocking(move || read_status(&path, &request))
                .await
                .unwrap_or(Daemon::Silent)
        };
        match reading {
            Daemon::Done(message) => {
                tracker.message(message);
                tracker.finish(Ok(()));
                return;
            }
            Daemon::Failed(message) => {
                tracker.message(message.clone());
                tracker.finish(Err(message));
                return;
            }
            Daemon::Running(message) => {
                let since = *started_at.get_or_insert_with(tokio::time::Instant::now);
                tracker.message(message);
                // The build gives no fraction; show elapsed time against the ~80 s a rebuild takes, capped below 100 %.
                tracker.progress((since.elapsed().as_secs_f64() / 90.0).min(0.95));
                if since.elapsed() > RUN_LIMIT {
                    tracker.finish(Err("The rebuild did not finish in time".to_owned()));
                    return;
                }
            }
            Daemon::Queued(message) => {
                tracker.message(message);
                if began.elapsed() > RUN_LIMIT {
                    tracker.finish(Err("The rebuild never started".to_owned()));
                    return;
                }
            }
            Daemon::Silent => {
                if began.elapsed() > NO_ANSWER {
                    tracker.finish(Err(
                        "The rebuild daemon did not answer; is scripts/rebuildd.sh running?"
                            .to_owned(),
                    ));
                    return;
                }
            }
        }
    }
}

/// Write the request atomically (a reader never sees a half-written file) and return the stamp it carries.
fn write_request(path: &Path, who: &str) -> std::io::Result<String> {
    let stamp = format!("{} {who}\n", chrono::Utc::now().to_rfc3339());
    let temporary = path.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&temporary, &stamp)?;
    std::fs::rename(&temporary, path)?;
    Ok(stamp)
}

fn redirect_303(location: &str) -> Response {
    let mut response = redirect(location, None);
    *response.status_mut() = StatusCode::SEE_OTHER;
    response
}

async fn request(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    let admin: Admin = match require_admin(&state, &headers, "/admin/view", FORBIDDEN).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let form = parse_form(&String::from_utf8_lossy(&body));
    let secret = state.secret(&admin.settings);
    if !csrf_ok(&state, &headers, &form, &secret, now()).await {
        return redirect_303("/admin/view?rebuild=csrf");
    }
    let path = request_path(&state.app_db);
    let who = admin.name.clone();
    let written = tokio::task::spawn_blocking(move || write_request(&path, &who))
        .await
        .unwrap_or_else(|error| Err(std::io::Error::other(error.to_string())));
    match written {
        Ok(stamp) => {
            let tracker = state.queue().track(Some(&admin.name), "Frontend rebuild");
            tokio::spawn(follow(tracker, status_path(), stamp.trim().to_owned()));
            tracing::info!(
                "frontend rebuild requested by {} ({})",
                admin.name,
                stamp.trim()
            );
            let (app_db, user, ip) = (state.app_db.clone(), admin.id, client_ip(&headers));
            let _ = tokio::task::spawn_blocking(move || {
                authdb::audit_resource(
                    &app_db,
                    user,
                    "rebuild",
                    "frontend",
                    None,
                    "Frontend rebuild requested from the dashboard",
                    &ip,
                );
            })
            .await;
            redirect_303("/admin/view?rebuild=queued")
        }
        Err(error) => {
            tracing::error!("cannot write the rebuild request: {error}");
            redirect_303("/admin/view?rebuild=error")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status_file(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("rebuild-status.json");
        std::fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn only_a_status_about_this_request_counts() {
        let dir = tempfile::tempdir().unwrap();
        let path = status_file(
            dir.path(),
            r#"{"state":"done","message":"ok","request":"2026-12-02 admin"}"#,
        );
        assert_eq!(
            read_status(&path, "2026-12-02 admin"),
            Daemon::Done("ok".into())
        );
        // an older click, a data-change run (no request) and a missing file say nothing about this one
        assert_eq!(read_status(&path, "2026-12-03 admin"), Daemon::Silent);
        let path = status_file(
            dir.path(),
            r#"{"state":"done","message":"ok","request":null}"#,
        );
        assert_eq!(read_status(&path, "2026-12-02 admin"), Daemon::Silent);
        assert_eq!(
            read_status(&dir.path().join("none.json"), "x"),
            Daemon::Silent
        );
        let path = status_file(dir.path(), "{half a file");
        assert_eq!(read_status(&path, "x"), Daemon::Silent);
    }

    #[test]
    fn a_skipped_run_is_a_failure_with_the_reason() {
        let dir = tempfile::tempdir().unwrap();
        let path = status_file(
            dir.path(),
            r#"{"state":"skipped","message":"frontend/ has 2 uncommitted change(s)","request":"r"}"#,
        );
        assert_eq!(
            read_status(&path, "r"),
            Daemon::Failed("frontend/ has 2 uncommitted change(s)".into())
        );
    }

    #[test]
    fn the_request_file_sits_beside_the_app_database() {
        assert_eq!(
            request_path(Path::new("/config/app.db")),
            PathBuf::from("/config/rebuild-request")
        );
    }

    #[test]
    fn a_request_is_written_atomically_with_its_stamp() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("rebuild-request");
        let stamp = write_request(&path, "adminzxc").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), stamp);
        assert!(stamp.contains("adminzxc"));
        // No temporary file is left behind.
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name != "rebuild-request")
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }
}
