use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use rusqlite::Connection;
use std::sync::Arc;
use taratsa_backend::{AppState, router};
use tempfile::TempDir;
use tower::ServiceExt;

const KEY: &[u8] = b"fixture-secret-key-32-bytes-long";
const BODY: &[u8] = b"%PDF-1.4 fixture body, long enough to range over";

/// Book 7 has a PDF on disk, a TXT row whose file exists, and an EPUB row whose file is missing.
fn fixture() -> (TempDir, axum::Router) {
    let dir = TempDir::new().unwrap();
    let library = dir.path().join("library");
    let book_dir = library.join("Author/Book (7)");
    std::fs::create_dir_all(&book_dir).unwrap();
    std::fs::write(book_dir.join("Book.pdf"), BODY).unwrap();
    std::fs::write(book_dir.join("Book.txt"), b"plain").unwrap();

    let meta = Connection::open(library.join("metadata.db")).unwrap();
    meta.execute_batch(
        "CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT, path TEXT, last_modified TIMESTAMP, has_cover INTEGER);
         CREATE TABLE data (id INTEGER PRIMARY KEY, book INTEGER, format TEXT, uncompressed_size INTEGER, name TEXT);
         CREATE TABLE authors (id INTEGER PRIMARY KEY, name TEXT);
         CREATE TABLE books_authors_link (id INTEGER PRIMARY KEY, book INTEGER, author INTEGER);
         CREATE TABLE books_languages_link (id INTEGER PRIMARY KEY, book INTEGER, lang_code INTEGER);
         CREATE TABLE languages (id INTEGER PRIMARY KEY, lang_code TEXT);
         CREATE TABLE books_tags_link (id INTEGER PRIMARY KEY, book INTEGER, tag INTEGER);
         CREATE TABLE tags (id INTEGER PRIMARY KEY, name TEXT);
         INSERT INTO books VALUES (7, 'Book', 'Author/Book (7)', '2023-10-27 07:56:53.123456', 0);
         INSERT INTO data VALUES (1, 7, 'PDF', 48, 'Book'), (2, 7, 'TXT', 5, 'Book'), (3, 7, 'EPUB', 9, 'Book');",
    )
    .unwrap();

    let app_db = dir.path().join("app.db");
    let app = Connection::open(&app_db).unwrap();
    app.execute_batch(
        "CREATE TABLE settings (config_use_google_drive INTEGER, config_embed_metadata INTEGER,
            config_unicode_filename INTEGER, config_binariesdir TEXT, config_kepubifypath TEXT,
            config_calibre_dir TEXT, config_calibre_split INTEGER, config_calibre_split_dir TEXT,
            config_trustedhosts TEXT, config_calibre_web_title TEXT, config_anonbrowse INTEGER,
            config_restricted_column INTEGER, config_allow_reverse_proxy_header_login INTEGER,
            config_reverse_proxy_login_header_name TEXT, config_login_type INTEGER,
            config_remote_login INTEGER, mail_server TEXT, config_books_per_page INTEGER);
         CREATE TABLE user (id INTEGER PRIMARY KEY, name TEXT, role INTEGER, default_language TEXT, denied_tags TEXT, allowed_tags TEXT, sidebar_view INTEGER, locale TEXT);
         CREATE TABLE archived_book (id INTEGER PRIMARY KEY, user_id INTEGER, book_id INTEGER, is_archived INTEGER);
         CREATE TABLE flask_settings (id INTEGER PRIMARY KEY, flask_session_key BLOB);",
    )
    .unwrap();
    app.execute(
        "INSERT INTO settings VALUES (0, 0, 0, '', '', ?1, 0, '', '', 'Fixture', 1, 0, 0, '', 0, 0, '', 30)",
        [library.to_str().unwrap()],
    )
    .unwrap();
    app.execute(
        "INSERT INTO flask_settings (flask_session_key) VALUES (?1)",
        [KEY],
    )
    .unwrap();
    // 288 = anonymous (32) + viewer (256)
    app.execute(
        "INSERT INTO user VALUES (1, 'Guest', 288, 'all', '', '', 0, '')",
        [],
    )
    .unwrap();

    let mut state = AppState::new(app_db, 1);
    state.umami_url = None;
    (dir, router(Arc::new(state)))
}

async fn call(
    app: &axum::Router,
    method: Method,
    uri: &str,
    extra: &[(header::HeaderName, &str)],
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "pustaka.example");
    for (name, value) in extra {
        request = request.header(name, *value);
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::from("payload")).unwrap())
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
async fn serves_a_local_file_inline_with_the_flask_header_policy() {
    let (_dir, app) = fixture();
    let (status, headers, body) = call(&app, Method::GET, "/show/7/pdf", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, BODY);
    assert_eq!(headers[header::CONTENT_TYPE], "application/pdf");
    assert_eq!(
        headers[header::CONTENT_DISPOSITION],
        "inline; filename=Book.pdf"
    );
    assert_eq!(headers[header::CACHE_CONTROL], "no-cache");
    assert_eq!(headers[header::VARY], "Cookie");
    assert_eq!(headers[header::ACCEPT_RANGES], "bytes");
    assert!(headers.contains_key(header::ETAG));
    assert!(headers.contains_key(header::LAST_MODIFIED));
    assert!(
        headers["link"]
            .to_str()
            .unwrap()
            .starts_with("<https://pustaka.example/files/7/pdf/1698393413-48-r1/")
    );
}

#[tokio::test]
async fn the_trailing_name_and_format_suffix_are_ignored() {
    let (_dir, app) = fixture();
    let (status, _, body) = call(&app, Method::GET, "/show/7/pdf.x/whatever", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, BODY);
}

#[tokio::test]
async fn head_ranges_and_conditionals() {
    let (_dir, app) = fixture();
    let (status, headers, body) = call(&app, Method::HEAD, "/show/7/pdf", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty());
    assert_eq!(headers[header::CONTENT_LENGTH], "48");

    let (status, headers, body) = call(
        &app,
        Method::GET,
        "/show/7/pdf",
        &[(header::RANGE, "bytes=5-8")],
    )
    .await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body, &BODY[5..9]);
    assert_eq!(headers[header::CONTENT_RANGE], "bytes 5-8/48");

    let (status, headers, body) = call(
        &app,
        Method::GET,
        "/show/7/pdf",
        &[(header::IF_NONE_MATCH, "*")],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(body.is_empty());
    assert_eq!(headers[header::CACHE_CONTROL], "no-cache");
}

/// Unsupported formats, missing files/books, and identity headers are answered without a Flask hop.
#[tokio::test]
async fn unsupported_and_odd_requests_are_plain_answers() {
    let (_dir, app) = fixture();
    for (method, uri, extra, expected) in [
        (Method::GET, "/show/7/txt", vec![], StatusCode::NOT_FOUND),
        (Method::GET, "/show/7/epub", vec![], StatusCode::NOT_FOUND),
        (Method::GET, "/show/8/pdf", vec![], StatusCode::NOT_FOUND),
        (Method::GET, "/show/07x/pdf", vec![], StatusCode::NOT_FOUND),
        (Method::GET, "/show/7/mobi", vec![], StatusCode::NOT_FOUND),
        (
            Method::GET,
            "/show/7/pdf",
            vec![(header::COOKIE, "session=x")],
            StatusCode::OK,
        ),
        (
            Method::GET,
            "/show/7/pdf",
            vec![(header::AUTHORIZATION, "Basic eA==")],
            StatusCode::OK,
        ),
        (
            Method::POST,
            "/show/7/pdf",
            vec![],
            StatusCode::METHOD_NOT_ALLOWED,
        ),
        (
            Method::OPTIONS,
            "/show/7/pdf?x=1",
            vec![],
            StatusCode::METHOD_NOT_ALLOWED,
        ),
    ] {
        let (status, _, body) = call(&app, method.clone(), uri, &extra).await;
        assert_eq!(status, expected, "{method} {uri}");
        assert!(!body.windows(3).any(|w| w == b"PDF") || expected == StatusCode::OK);
    }
}
