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
