//! `/api/admin/v1/*`: the read-only bearer-token API. One test owns the whole sequence because `ADMIN_API_TOKEN` is
//! process-wide.

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use rusqlite::Connection;
use std::net::SocketAddr;
use std::sync::Arc;
use taratsa_backend::{AppState, router};
use tempfile::TempDir;
use tower::ServiceExt;

const TOKEN: &str = "0123456789abcdef0123456789abcdef-test-token";
const HASH: &str = "scrypt:32768:8:1$secretsalt$deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef";

async fn call(
    app: &axum::Router,
    method: &str,
    uri: &str,
    bearer: Option<&str>,
    port: u16,
) -> (StatusCode, axum::http::HeaderMap, String) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "internal");
    if let Some(token) = bearer {
        request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let mut request = request.body(Body::empty()).unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([10, 0, 0, 9], port))));
    let response = app.clone().oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    let text = String::from_utf8_lossy(&body.collect().await.unwrap().to_bytes()).into_owned();
    (parts.status, parts.headers, text)
}

#[tokio::test]
async fn the_api_is_off_without_a_token_and_read_only_and_secret_free_with_one() {
    let dir = TempDir::new().unwrap();
    std::fs::write(
        dir.path().join(".key"),
        "Rk5GdE1hb0l5bFZaS3pXT0h6bFFqS2VWbU9Pc0pYc0k=",
    )
    .unwrap();
    let app_db = dir.path().join("app.db");
    let conn = Connection::open(&app_db).unwrap();
    conn.execute_batch(include_str!("data/app_schema.sql"))
        .unwrap();
    conn.execute_batch(&format!(
        "INSERT INTO settings (id, mail_server, config_calibre_dir, config_calibre_web_title, config_anonbrowse,
             config_default_role, config_default_show, config_default_locale, config_default_language, config_uploading,
             config_allowed_tags, config_denied_tags, config_allowed_column_value, config_denied_column_value,
             config_books_per_page, config_random_books, config_authors_max, config_theme, config_columns_to_ignore,
             config_read_column, config_restricted_column, config_title_regex, config_login_type,
             config_calibre_split, config_calibre_split_dir, config_trustedhosts, config_binariesdir, config_kepubifypath,
             config_use_google_drive, config_embed_metadata, config_unicode_filename, config_remote_login,
             config_allow_reverse_proxy_header_login, config_reverse_proxy_login_header_name)
           VALUES (1, 'mail.example.org', '{lib}', 'Pustaka', 1, 262, 4217, 'id', 'all', 1,
                   '', '', '', '', 30, 10, 0, 1, '', 0, 0, '', 0, 0, '', '', '', '', 0, 0, 0, 0, 0, '');
         INSERT INTO flask_settings (flask_session_key) VALUES (x'0707070707070707070707070707070707070707070707070707070707070707');
         INSERT INTO user (id, name, email, role, password, locale, sidebar_view, default_language, view_settings, kobo_only_shelves_sync)
           VALUES (1, 'adminzxc', 'a@example.org', 479, '{HASH}', 'en', 4217, 'all', '{{}}', 0),
                  (2, 'Guest', 'no@email', 290, '', 'id', 20553, 'all', '{{}}', 0);
         INSERT INTO audit_log (id, user_id, action, resource_type, resource_id, details, ip_address, created)
           VALUES (1, 1, 'rebuild', 'frontend', '', 'queued', '203.0.113.7', '2026-12-20 01:02:03');
         CREATE TABLE scans (book INTEGER, format TEXT, source TEXT, done INTEGER, pages INTEGER);
         CREATE TABLE photos (id INTEGER PRIMARY KEY, book INTEGER, page INTEGER);
         INSERT INTO scans VALUES (7, 'pdf', 's', 4, 4), (8, 'pdf', 's', 1, 9);
         INSERT INTO photos (book, page) VALUES (7, 1), (7, 3);
         CREATE TABLE fixity_file (book_id INTEGER, format TEXT, status TEXT, kind TEXT, verified_at TEXT);
         INSERT INTO fixity_file VALUES (1, 'PDF', 'ok', 'ok', '2026-12-16'), (2, 'PDF', 'corrupt', 'ok', '2026-12-17');",
        lib = dir.path().join("library").display(),
    ))
    .unwrap();
    drop(conn);
    taratsa_backend::authdb::ensure_schema(&app_db);
    std::fs::create_dir_all(dir.path().join("library")).unwrap();
    Connection::open(dir.path().join("library/metadata.db"))
        .unwrap()
        .execute_batch(
            "CREATE TABLE books (id INTEGER PRIMARY KEY); CREATE TABLE authors (id INTEGER PRIMARY KEY);
             CREATE TABLE tags (id INTEGER PRIMARY KEY); CREATE TABLE series (id INTEGER PRIMARY KEY);
             CREATE TABLE data (id INTEGER PRIMARY KEY, format TEXT);
             INSERT INTO books VALUES (1), (2); INSERT INTO data (format) VALUES ('PDF'), ('EPUB'), ('PDF');",
        )
        .unwrap();
    let mut state = Arc::new(AppState::new(app_db.clone(), 1));
    Arc::get_mut(&mut state).unwrap().secret_key_override =
        Some(b"admin-api-test-secret-key-0123456789".to_vec());
    let app = router(state);

    // SAFETY: this is the only test in this binary, so nothing else reads the environment concurrently.
    unsafe { std::env::remove_var("ADMIN_API_TOKEN") };
    for method in ["GET", "POST"] {
        let (status, _, _) = call(&app, method, "/api/admin/v1/health", Some(TOKEN), 1).await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "{method} while the API is off"
        );
    }
    unsafe { std::env::set_var("ADMIN_API_TOKEN", TOKEN) };

    let (status, headers, _) = call(&app, "GET", "/api/admin/v1/health", None, 2).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(headers[header::WWW_AUTHENTICATE], "Bearer");
    let (status, ..) = call(&app, "GET", "/api/admin/v1/health", Some("wrong-token"), 2).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let mut seen = String::new();
    for path in [
        "",
        "/health",
        "/tasks?limit=5",
        "/queue",
        "/users",
        "/audit?action=rebuild",
        "/ocr",
        "/entities",
        "/gallery",
        "/fixity",
        "/library",
    ] {
        let (status, headers, body) =
            call(&app, "GET", &format!("/api/admin/v1{path}"), Some(TOKEN), 3).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        assert_eq!(
            headers[header::CACHE_CONTROL],
            "private, no-store",
            "{path}"
        );
        serde_json::from_str::<serde_json::Value>(&body)
            .unwrap_or_else(|_| panic!("{path} is not JSON"));
        seen.push_str(&body);
    }
    assert!(
        !seen.contains("scrypt") && !seen.contains("secretsalt"),
        "a password hash leaked"
    );
    assert!(!seen.to_lowercase().contains("twofa_secret") && !seen.contains(TOKEN));

    let (_, _, users) = call(&app, "GET", "/api/admin/v1/users", Some(TOKEN), 3).await;
    let users: serde_json::Value = serde_json::from_str(&users).unwrap();
    assert_eq!(users["users"][0]["name"], "adminzxc");
    assert_eq!(users["users"].as_array().unwrap().len(), 2);
    assert_eq!(users["users"][0]["two_factor"], false);
    let (_, _, gallery) = call(&app, "GET", "/api/admin/v1/gallery", Some(TOKEN), 3).await;
    let gallery: serde_json::Value = serde_json::from_str(&gallery).unwrap();
    assert_eq!(
        (
            gallery["photos"].as_i64(),
            gallery["files_complete"].as_i64(),
            gallery["pages_scanned"].as_i64()
        ),
        (Some(2), Some(1), Some(5))
    );
    let (_, _, fixity) = call(&app, "GET", "/api/admin/v1/fixity", Some(TOKEN), 3).await;
    let fixity: serde_json::Value = serde_json::from_str(&fixity).unwrap();
    assert_eq!(fixity["by_status"]["corrupt"], 1);
    assert_eq!(fixity["problems"][0]["book"], 2);
    let (_, _, library) = call(&app, "GET", "/api/admin/v1/library", Some(TOKEN), 3).await;
    let library: serde_json::Value = serde_json::from_str(&library).unwrap();
    assert_eq!(
        (
            library["books"].as_i64(),
            library["pdf_files"].as_i64(),
            library["epub_files"].as_i64()
        ),
        (Some(2), Some(2), Some(1))
    );

    // Read-only: every other method is refused, with the token, and changes nothing.
    for method in ["POST", "PUT", "PATCH", "DELETE"] {
        for path in [
            "/api/admin/v1/tasks",
            "/api/admin/v1/users",
            "/api/admin/v1/nope",
        ] {
            let (status, ..) = call(&app, method, path, Some(TOKEN), 3).await;
            assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{method} {path}");
        }
    }
    let (status, ..) = call(&app, "GET", "/api/admin/v1/nope", Some(TOKEN), 3).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let conn = Connection::open(&app_db).unwrap();
    assert_eq!(
        conn.query_row("SELECT count(*) FROM audit_log", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        conn.query_row("SELECT count(*) FROM user", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        2
    );

    // Sixty wrong tokens from one address lock that address out (internal use: 60/min), even for the right token; another
    // address is unaffected.
    for _ in 0..60 {
        call(&app, "GET", "/api/admin/v1/health", Some("guess"), 4).await;
    }
    let (status, headers, _) = call(&app, "GET", "/api/admin/v1/health", Some(TOKEN), 4).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(headers.contains_key(header::RETRY_AFTER));
    let mut other = Request::builder()
        .uri("/api/admin/v1/health")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .body(Body::empty())
        .unwrap();
    other
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([10, 0, 0, 77], 1))));
    assert_eq!(
        app.clone().oneshot(other).await.unwrap().status(),
        StatusCode::OK
    );
}
