//! `/admin/logfile`, `/admin/logdownload/<n>` and `/admin/debug`: a port of `view_logfile`, `download_log`,
//! `send_logfile` and `debug_info.send_debug`. Administrator only, read only.
//!
//! Differences from Flask, on purpose:
//! - the viewer is server-rendered (`?log=0|1`, the last `TAIL_BYTES` of the file) instead of a script that fetched
//!   `/ajax/log/<n>`; that route is gone;
//! - `/dev/stdout` and `/dev/stderr` are not files: Flask's download globbed and then read them (a read of the process's
//!   own stdout), this answers 404;
//! - the debug pack's `libs.txt` listed Python packages; here `versions.txt` names the backend build instead.
//!
//! Path rules are `cps/logger.py`'s: an empty name is the default file in the config directory, a bare name lives in
//! the config directory, anything else is made absolute. The download concatenates `<file>*` (rotated copies) sorted
//! by path, newest name last-to-first, exactly `assemble_logfiles`.

use crate::admin::{Admin, require_admin};
use crate::download::escape_html as e;
use crate::twofa::page;
use crate::{AppState, auth_page, authdb};
use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use rusqlite::OptionalExtension;
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;

/// How much of a log the viewer shows (Flask sent the whole file and let the browser cope).
const TAIL_BYTES: u64 = 1024 * 1024;
const STDOUT: &str = "/dev/stdout";
const STDERR: &str = "/dev/stderr";

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/admin/logfile", get(viewer))
        .route("/admin/logdownload/{kind}", get(download))
        .route("/admin/debug", get(debug_pack))
}

const FORBIDDEN: (&str, &str) = (
    "Only administrators can read the logs.",
    "Hanya administrator yang dapat membaca log.",
);

/// The three settings the log pages read.
#[derive(Debug, Clone, Default)]
pub struct LogSettings {
    pub logfile: String,
    pub access_log: bool,
    pub access_logfile: String,
}

pub fn read_settings(app_db: &FsPath) -> rusqlite::Result<LogSettings> {
    let conn = authdb::open(app_db)?;
    let row = conn
        .query_row(
            "SELECT config_logfile, config_access_log, config_access_logfile FROM settings LIMIT 1",
            [],
            |row| {
                Ok(LogSettings {
                    logfile: row.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    access_log: row.get::<_, Option<i64>>(1)?.unwrap_or(0) != 0,
                    access_logfile: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                })
            },
        )
        .optional()?;
    Ok(row.unwrap_or_default())
}

/// A configured "log" must not become a way to read the database or the app key. Refuse the file types that carry
/// credentials or user data, both when the setting is saved and when it is resolved for viewing/download.
pub fn is_secret_like(path: &FsPath) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    if lower.starts_with('.') {
        return true;
    }
    let extension = lower
        .rsplit_once('.')
        .map_or("", |(_, extension)| extension);
    matches!(
        extension,
        "db" | "sqlite" | "sqlite3" | "key" | "pem" | "p12" | "pfx" | "env" | "toml" | "json"
    )
}

/// `logger._absolute_log_file`: `configured` made absolute, or `default` when empty.
pub fn absolute(configured: &str, config_dir: &FsPath, default: &str) -> PathBuf {
    if configured.is_empty() {
        return config_dir.join(default);
    }
    let path = PathBuf::from(configured);
    let joined = if path.parent().is_none_or(|p| p.as_os_str().is_empty()) {
        config_dir.join(&path)
    } else {
        path
    };
    // `os.path.abspath`: collapse `.` and `..` without touching the disk.
    let mut out = PathBuf::new();
    for part in joined.components() {
        match part {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    if is_secret_like(&out) {
        return config_dir.join(default);
    }
    out
}

/// The configured log and access log paths.
pub fn paths(settings: &LogSettings, config_dir: &FsPath) -> (PathBuf, PathBuf) {
    (
        absolute(&settings.logfile, config_dir, "calibre-web.log"),
        absolute(&settings.access_logfile, config_dir, "access.log"),
    )
}

fn is_stream(path: &FsPath) -> bool {
    path == FsPath::new(STDOUT) || path == FsPath::new(STDERR)
}

/// `logger.is_valid_logfile`.
pub fn is_valid(path: &FsPath) -> bool {
    if is_stream(path) || path.as_os_str().is_empty() {
        return true;
    }
    if path.is_dir() {
        return false;
    }
    path.parent()
        .is_none_or(|dir| dir.as_os_str().is_empty() || dir.is_dir())
}

/// `sorted(glob.glob(file_name + "*"), reverse=True)`: the file and its rotated copies, plain files only.
pub fn with_rotations(file: &FsPath) -> Vec<PathBuf> {
    let (Some(dir), Some(name)) = (file.parent(), file.file_name().and_then(|n| n.to_str())) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .filter(|entry| entry.file_name().to_string_lossy().starts_with(name))
                .map(|entry| entry.path())
                .filter(|path| path.is_file())
                .collect()
        })
        .unwrap_or_default();
    found.sort_by(|a, b| b.cmp(a));
    found
}

/// The last `limit` bytes of a file, cut at a character boundary, and whether anything was left out.
pub fn tail(path: &FsPath, limit: u64) -> std::io::Result<(String, bool)> {
    let mut file = std::fs::File::open(path)?;
    let length = file.metadata()?.len();
    let cut = length > limit;
    if cut {
        file.seek(SeekFrom::Start(length - limit))?;
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    // a cut can land inside a line: start after its first newline
    let text = if cut {
        text.split_once('\n')
            .map_or(text.clone(), |(_, rest)| rest.to_owned())
    } else {
        text
    };
    Ok((text, cut))
}

fn config_dir(state: &AppState) -> PathBuf {
    state
        .app_db
        .parent()
        .map_or_else(|| PathBuf::from("."), FsPath::to_path_buf)
}

async fn gate(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    next: &str,
) -> Result<Admin, Box<Response>> {
    require_admin(state, headers, next, FORBIDDEN).await
}

fn labels(state: &AppState, admin: &Admin) -> crate::opds::Labels {
    crate::opds::Labels::for_locale(
        &state
            .static_directory
            .parent()
            .map_or_else(|| "translations".into(), |dir| dir.join("translations")),
        admin.locale,
    )
}

async fn viewer(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let admin = match gate(&state, &headers, "/admin/logfile").await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let app_db = state.app_db.clone();
    let Ok(Ok(settings)) = tokio::task::spawn_blocking(move || read_settings(&app_db)).await else {
        return page(
            auth_page::notice_page(
                &admin.settings.title,
                admin.locale,
                "500",
                "The settings cannot be read.",
                Some(("/admin/view", "Admin")),
            ),
            StatusCode::INTERNAL_SERVER_ERROR,
        );
    };
    let (log_path, access_path) = paths(&settings, &config_dir(&state));
    let log_enabled = settings.logfile != STDOUT;
    let access_enabled = settings.access_log;
    // `?log=1` is the access log; the first available log is the default.
    let want_access = match query.get("log").map(String::as_str) {
        Some("1") => access_enabled,
        Some("0") => !log_enabled && access_enabled,
        _ => !log_enabled && access_enabled,
    };
    let shown = if want_access {
        access_path.clone()
    } else {
        log_path.clone()
    };
    let (content, cut) = if (want_access && access_enabled) || (!want_access && log_enabled) {
        let target = shown.clone();
        tokio::task::spawn_blocking(move || {
            if is_stream(&target) {
                Ok((String::new(), false))
            } else {
                tail(&target, TAIL_BYTES)
            }
        })
        .await
        .expect("log read")
        .unwrap_or_default()
    } else {
        (String::new(), false)
    };
    let l = labels(&state, &admin);
    let t = |msgid: &str| e(l.text(msgid));
    let mut body = String::from("<h1 class=\"plain-title\">");
    body.push_str(&t("Logfile viewer"));
    body.push_str("</h1>\n<div class=\"plain-links\">");
    if log_enabled {
        body.push_str(&format!(
            "<a class=\"button\" href=\"/admin/logfile?log=0\"{}>{}</a> <span class=\"plain-muted\">{}</span> <a class=\"button\" href=\"/admin/logdownload/0\" id=\"log_file_0\">{}</a>",
            if !want_access { " aria-current=\"page\"" } else { "" },
            t("Show Calibre-Web Log: ").trim_end_matches([':', ' ']),
            e(&log_path.display().to_string()),
            t("Download Calibre-Web Log"),
        ));
    } else {
        body.push_str(&format!(
            "<span class=\"plain-muted\">{} {}</span>",
            t("Calibre-Web Log: "),
            e(l.text("Stream output, can't be displayed"))
        ));
    }
    if access_enabled {
        body.push_str(&format!(
            " <a class=\"button\" href=\"/admin/logfile?log=1\"{}>{}</a> <span class=\"plain-muted\">{}</span> <a class=\"button\" href=\"/admin/logdownload/1\" id=\"log_file_1\">{}</a>",
            if want_access { " aria-current=\"page\"" } else { "" },
            t("Show Access Log: ").trim_end_matches([':', ' ']),
            e(&access_path.display().to_string()),
            t("Download Access Log"),
        ));
    }
    body.push_str("</div>\n");
    if cut {
        body.push_str(&format!(
            "<p class=\"plain-muted\">{}</p>\n",
            e(if admin.locale.starts_with("en") {
                "Showing the last 1 MiB; the download has everything."
            } else {
                "Menampilkan 1 MiB terakhir; unduhan berisi seluruhnya."
            })
        ));
    }
    body.push_str(&format!(
        "<pre class=\"log\" style=\"overflow-x:auto;white-space:pre\">{}</pre>\n",
        e(&content)
    ));
    page(
        auth_page::layout(
            &admin.settings.title,
            admin.locale,
            l.text("Logfile viewer"),
            &body,
            None,
            Some(&admin.name),
        ),
        StatusCode::OK,
    )
}

fn attachment(name: &str, content_type: &'static str, body: Vec<u8>) -> Response {
    let mut response = (StatusCode::OK, body).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    if let Ok(value) = HeaderValue::from_str(&format!("attachment; filename=\"{name}\"")) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response
}

fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "Not Found").into_response()
}

async fn download(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(kind): Path<i64>,
) -> Response {
    if let Err(response) = gate(&state, &headers, &format!("/admin/logdownload/{kind}")).await {
        return *response;
    }
    let app_db = state.app_db.clone();
    let Ok(Ok(settings)) = tokio::task::spawn_blocking(move || read_settings(&app_db)).await else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "settings unavailable").into_response();
    };
    let (log_path, access_path) = paths(&settings, &config_dir(&state));
    let file = match kind {
        0 => log_path,
        1 => access_path,
        _ => return not_found(),
    };
    if !is_valid(&file) || is_stream(&file) {
        return not_found();
    }
    let name = file
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("log")
        .to_owned();
    let built = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
        let mut out = Vec::new();
        for part in with_rotations(&file) {
            out.extend(std::fs::read(part)?);
        }
        Ok(out)
    })
    .await
    .expect("log read");
    match built {
        Ok(bytes) => attachment(&name, "application/octet-stream", bytes),
        Err(_) => not_found(),
    }
}

/// `settings.txt`: the settings row without secrets, as `json.dumps(config.to_dict(), sort_keys=True, indent=2)` shows
/// it (a column ending `_e`, or naming `api`, `token` or `secret`, is left out, like `to_dict`).
pub fn settings_text(app_db: &FsPath) -> rusqlite::Result<String> {
    let conn = authdb::open(app_db)?;
    let mut statement = conn.prepare("SELECT * FROM settings LIMIT 1")?;
    let names: Vec<String> = statement.column_names().map(str::to_owned).collect();
    let mut map = std::collections::BTreeMap::<String, serde_json::Value>::new();
    let mut rows = statement.query([])?;
    if let Some(row) = rows.next()? {
        for (index, name) in names.iter().enumerate() {
            let lower = name.to_lowercase();
            if name.ends_with("_e")
                || lower.contains("api")
                || lower.contains("token")
                || lower.contains("secret")
            {
                continue;
            }
            let value = match row.get_ref(index)? {
                rusqlite::types::ValueRef::Null => serde_json::Value::Null,
                rusqlite::types::ValueRef::Integer(n) => serde_json::Value::from(n),
                rusqlite::types::ValueRef::Real(f) => serde_json::Value::from(f),
                rusqlite::types::ValueRef::Text(t) => {
                    serde_json::Value::from(String::from_utf8_lossy(t).into_owned())
                }
                rusqlite::types::ValueRef::Blob(_) => serde_json::Value::Null,
            };
            map.insert(name.clone(), value);
        }
    }
    Ok(serde_json::to_string_pretty(&map).unwrap_or_default())
}

async fn debug_pack(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(response) = gate(&state, &headers, "/admin/debug").await {
        return *response;
    }
    let (app_db, dir) = (state.app_db.clone(), config_dir(&state));
    let built = tokio::task::spawn_blocking(move || -> Result<Vec<u8>, String> {
        let settings = read_settings(&app_db).map_err(|e| e.to_string())?;
        let (log_path, access_path) = paths(&settings, &dir);
        let mut files: Vec<PathBuf> = with_rotations(&log_path);
        files.extend(with_rotations(&access_path));
        files.retain(|p| !is_stream(p));
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        zip.start_file("settings.txt", options)
            .map_err(|e| e.to_string())?;
        zip.write_all(
            settings_text(&app_db)
                .map_err(|e| e.to_string())?
                .as_bytes(),
        )
        .map_err(|e| e.to_string())?;
        zip.start_file("versions.txt", options)
            .map_err(|e| e.to_string())?;
        zip.write_all(
            format!(
                "{{\n  \"taratsa_backend\": \"{}\"\n}}",
                env!("CARGO_PKG_VERSION")
            )
            .as_bytes(),
        )
        .map_err(|e| e.to_string())?;
        for file in files {
            let name = file
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("log")
                .to_owned();
            zip.start_file(name, options).map_err(|e| e.to_string())?;
            zip.write_all(&std::fs::read(&file).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        }
        Ok(zip.finish().map_err(|e| e.to_string())?.into_inner())
    })
    .await
    .expect("debug pack");
    match built {
        Ok(bytes) => attachment("Calibre-Web-debug-pack.zip", "application/zip", bytes),
        Err(error) => {
            tracing::error!("debug pack failed: {error}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "The debug pack could not be built.",
            )
                .into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_follow_logger_py() {
        let dir = FsPath::new("/config");
        assert_eq!(
            absolute("", dir, "access.log"),
            PathBuf::from("/config/access.log")
        );
        assert_eq!(
            absolute("my.log", dir, "x"),
            PathBuf::from("/config/my.log")
        );
        assert_eq!(
            absolute("/var/log/cw.log", dir, "x"),
            PathBuf::from("/var/log/cw.log")
        );
        assert_eq!(
            absolute("/var/log/../cw.log", dir, "x"),
            PathBuf::from("/var/cw.log")
        );
        assert_eq!(absolute(STDOUT, dir, "x"), PathBuf::from(STDOUT));
    }

    #[test]
    fn a_log_directory_is_not_a_valid_log_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        assert!(!is_valid(tmp.path()), "a directory");
        assert!(
            is_valid(&tmp.path().join("new.log")),
            "a new file in an existing directory"
        );
        assert!(
            !is_valid(&tmp.path().join("missing/new.log")),
            "its directory is missing"
        );
        assert!(is_valid(FsPath::new(STDOUT)) && is_valid(FsPath::new(STDERR)));
    }

    #[test]
    fn rotated_copies_sort_like_glob_reverse() {
        let tmp = tempfile::TempDir::new().unwrap();
        for name in [
            "access.log",
            "access.log.1",
            "access.log.2",
            "access.logger",
            "other.log",
        ] {
            std::fs::write(tmp.path().join(name), name).unwrap();
        }
        std::fs::create_dir(tmp.path().join("access.log.d")).unwrap();
        let names: Vec<String> = with_rotations(&tmp.path().join("access.log"))
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            [
                "access.logger",
                "access.log.2",
                "access.log.1",
                "access.log"
            ]
        );
    }

    #[test]
    fn the_tail_starts_on_a_whole_line() {
        let tmp = tempfile::TempDir::new().unwrap();
        let file = tmp.path().join("a.log");
        std::fs::write(&file, "one\ntwo\nthree\nfour\n").unwrap();
        assert_eq!(
            tail(&file, 1000).unwrap(),
            ("one\ntwo\nthree\nfour\n".to_owned(), false)
        );
        let (text, cut) = tail(&file, 9).unwrap();
        assert!(cut);
        assert_eq!(text, "four\n", "the partial line is dropped");
    }

    #[test]
    fn the_settings_file_leaves_out_secrets() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = tmp.path().join("app.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE settings (config_title TEXT, mail_password_e TEXT, config_hardcover_token TEXT, config_goodreads_api_key TEXT, mail_port INTEGER);
             INSERT INTO settings VALUES ('Pustaka', 'sealed', 'tok', 'key', 25);",
        )
        .unwrap();
        drop(conn);
        let text = settings_text(&db).unwrap();
        assert!(
            text.contains("\"config_title\": \"Pustaka\"") && text.contains("\"mail_port\": 25")
        );
        assert!(
            !text.contains("sealed") && !text.contains("tok") && !text.contains("mail_password_e")
        );
        assert!(
            text.find("config_title").unwrap() < text.find("mail_port").unwrap(),
            "keys sorted"
        );
    }
}
