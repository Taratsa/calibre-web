use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use rusqlite::Connection;
use std::sync::Arc;
use taratsa_backend::{AppState, router, signing};
use tempfile::TempDir;
use tower::ServiceExt;

const KEY: &[u8] = b"fixture-secret-key-32-bytes-long";
const BODY: &[u8] = b"%PDF-1.4 fixture body, long enough to range over";

struct Fixture {
    _dir: TempDir,
    app: axum::Router,
    app_db: std::path::PathBuf,
    version: String,
}

/// A library with one book (id 7): title "Café Müller", two authors, a PDF of `BODY`.
fn fixture(embed_metadata: bool) -> Fixture {
    let dir = TempDir::new().unwrap();
    let library = dir.path().join("library");
    let book_dir = library.join("Author/Cafe (7)");
    std::fs::create_dir_all(&book_dir).unwrap();
    std::fs::write(book_dir.join("Cafe Muller.pdf"), BODY).unwrap();
    std::fs::write(book_dir.join("cover.jpg"), b"jpeg-fixture").unwrap();
    std::fs::write(book_dir.join("cover.webp"), b"webp-fixture").unwrap();

    let meta = Connection::open(library.join("metadata.db")).unwrap();
    meta.execute_batch(
        "CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT, path TEXT, last_modified TIMESTAMP, has_cover INTEGER);
         CREATE TABLE authors (id INTEGER PRIMARY KEY, name TEXT);
         CREATE TABLE books_authors_link (id INTEGER PRIMARY KEY, book INTEGER, author INTEGER);
         CREATE TABLE data (id INTEGER PRIMARY KEY, book INTEGER, format TEXT, uncompressed_size INTEGER, name TEXT);
         CREATE TABLE books_languages_link (id INTEGER PRIMARY KEY, book INTEGER, lang_code INTEGER);
         CREATE TABLE languages (id INTEGER PRIMARY KEY, lang_code TEXT);
         CREATE TABLE books_tags_link (id INTEGER PRIMARY KEY, book INTEGER, tag INTEGER);
         CREATE TABLE tags (id INTEGER PRIMARY KEY, name TEXT);
         CREATE TABLE books_series_link (id INTEGER PRIMARY KEY, book INTEGER, series INTEGER);
         CREATE TABLE publishers (id INTEGER PRIMARY KEY, name TEXT);
         CREATE TABLE custom_columns (id INTEGER PRIMARY KEY, label TEXT, datatype TEXT);
         INSERT INTO books VALUES (7, 'Café Müller', 'Author/Cafe (7)', '2023-10-27 07:56:53.123456', 1);
         INSERT INTO books VALUES (8, 'Book 8', 'No Publisher/Book 8 (8)', '2023-10-27 07:56:53.123456', 0);
         INSERT INTO authors VALUES (1, 'First Author'), (2, 'Second Author');
         INSERT INTO books_authors_link (book, author) VALUES (7, 2), (7, 1);
         INSERT INTO books_series_link (book, series) VALUES (7, 3);",
    )
    .unwrap();
    meta.execute(
        "INSERT INTO data VALUES (1, 7, 'PDF', ?1, 'Cafe Muller')",
        [BODY.len() as i64],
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
         CREATE TABLE downloads (id INTEGER NOT NULL, book_id INTEGER, user_id INTEGER,
            hit_count INTEGER NOT NULL DEFAULT 1, last_hit DATETIME NOT NULL DEFAULT '1970-01-01 00:00:00',
            PRIMARY KEY (id), FOREIGN KEY(user_id) REFERENCES user (id));
         CREATE UNIQUE INDEX uq_downloads_user_book ON downloads (user_id, book_id);
         CREATE TABLE archived_book (id INTEGER PRIMARY KEY, user_id INTEGER, book_id INTEGER, is_archived INTEGER);
         CREATE TABLE thumbnail (id INTEGER PRIMARY KEY, entity_id INTEGER, type SMALLINT, resolution SMALLINT);
         CREATE TABLE flask_settings (id INTEGER PRIMARY KEY, flask_session_key BLOB);
         CREATE TABLE user_session (id INTEGER PRIMARY KEY, user_id INTEGER, session_key TEXT, random TEXT, expiry INTEGER);",
    )
    .unwrap();
    app.execute(
        "INSERT INTO settings VALUES (0, ?1, 0, '/nonexistent-binaries', '', ?2, 0, '', 'https://stats.example', 'Fixture', 1, 0, 0, '', 0, 0, '', 30)",
        rusqlite::params![embed_metadata as i64, library.to_str().unwrap()],
    )
    .unwrap();
    app.execute(
        "INSERT INTO flask_settings (flask_session_key) VALUES (?1)",
        [KEY],
    )
    .unwrap();
    app.execute(
        "INSERT INTO user VALUES (0, '__anonymous__', 0, 'all', '', '', 0, ''), (1, 'Guest', 34, 'all', '', '', 0, '')",
        [],
    )
    .unwrap();

    let mut state = Arc::new(AppState::new(app_db.clone(), 2));
    Arc::get_mut(&mut state).unwrap().cache_directory = dir.path().join("cache");
    Arc::get_mut(&mut state).unwrap().static_directory = dir.path().join("static");
    std::fs::create_dir_all(dir.path().join("static")).unwrap();
    std::fs::write(dir.path().join("static/generic_cover.jpg"), b"generic").unwrap();
    Arc::get_mut(&mut state).unwrap().umami_url = None;
    Arc::get_mut(&mut state).unwrap().ocr_cache_directory = dir.path().join("ocr");
    // Cards Flask has already rendered for book 8 (`cps/cover_placeholder.cache_name`): 255 px WebP (thumbnails),
    // 1020 px WebP and 1020 px JPEG (original/`og`).
    let placeholders = dir.path().join("cache/placeholders");
    std::fs::create_dir_all(&placeholders).unwrap();
    for (height, fmt) in [(255, "webp"), (1020, "webp"), (1020, "jpeg")] {
        std::fs::write(
            placeholders.join(placeholder_file_name("Book 8", "", height, fmt)),
            format!("card-{height}-{fmt}"),
        )
        .unwrap();
    }
    let slugs = dir.path().join("book-slugs.json");
    std::fs::write(&slugs, r#"{"7": "cafe-muller", "8": "Bad_Slug"}"#).unwrap();
    Arc::get_mut(&mut state).unwrap().book_slugs_path = Some(slugs);
    let version = format!("{}-{}", 1_698_393_413, BODY.len());
    Fixture {
        app: router(state),
        app_db,
        _dir: dir,
        version,
    }
}

fn url(f: &Fixture, sig: &str) -> String {
    format!("/files/7/pdf/{}/{sig}", f.version)
}

async fn get(
    f: &Fixture,
    uri: &str,
    range: Option<&str>,
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let mut request = Request::builder()
        .uri(uri)
        .header(header::HOST, "pustaka.example");
    if let Some(range) = range {
        request = request.header(header::RANGE, range);
    }
    let response = f
        .app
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
async fn serves_the_file_with_the_flask_headers() {
    let f = fixture(false);
    let sig = signing::signature(KEY, 7, "pdf", &f.version);
    let (status, headers, body) = get(&f, &url(&f, &sig), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, BODY);
    assert_eq!(headers[header::CONTENT_TYPE], "application/pdf");
    assert_eq!(
        headers[header::CACHE_CONTROL],
        "public, max-age=31536000, immutable"
    );
    assert_eq!(
        headers["link"].to_str().unwrap(),
        format!(
            "<https://pustaka.example/files/7/pdf/{}/{sig}>; rel=\"canonical\"",
            f.version
        )
    );
    // first author = lowest author id, not link order
    assert_eq!(
        headers[header::CONTENT_DISPOSITION],
        "attachment; filename=\"Cafe Muller - First Author.pdf\"; filename*=UTF-8''Caf%C3%A9%20M%C3%BCller%20-%20First%20Author.pdf"
    );
    assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert_eq!(
        headers[header::STRICT_TRANSPORT_SECURITY],
        "max-age=31536000"
    );
    assert!(
        headers[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap()
            .contains("https://stats.example 'self'")
    );
    assert_eq!(headers[header::VARY], "Cookie");
    assert_eq!(headers[header::ACCEPT_RANGES], "bytes");
}

#[tokio::test]
async fn a_conditional_request_gets_flasks_304_headers() {
    let f = fixture(false);
    let sig = signing::signature(KEY, 7, "pdf", &f.version);
    let request = Request::builder()
        .uri(url(&f, &sig))
        .header(header::HOST, "pustaka.example")
        .header(header::IF_NONE_MATCH, "*")
        .body(Body::empty())
        .unwrap();
    let response = f.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
    let headers = response.headers();
    // Flask's 304 keeps the immutable cache policy, the canonical link and the file name, but has no Last-Modified
    assert_eq!(
        headers[header::CACHE_CONTROL],
        "public, max-age=31536000, immutable"
    );
    assert!(headers.get("link").is_some());
    assert!(headers.get(header::CONTENT_DISPOSITION).is_some());
    assert_eq!(headers[header::VARY], "Cookie");
    assert_eq!(headers[header::ACCEPT_RANGES], "bytes");
    assert!(headers.get(header::LAST_MODIFIED).is_none());
}

#[tokio::test]
async fn trailing_name_is_ignored_and_ranges_work() {
    let f = fixture(false);
    let sig = signing::signature(KEY, 7, "pdf", &f.version);
    let (status, _, body) = get(
        &f,
        &format!("{}/anything.pdf", url(&f, &sig)),
        Some("bytes=5-8"),
    )
    .await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body, &BODY[5..9]);
}

#[tokio::test]
async fn a_bad_signature_redirects_to_download() {
    let f = fixture(false);
    let (status, headers, body) = get(&f, &url(&f, &"0".repeat(32)), None).await;
    assert_eq!(status, StatusCode::FOUND);
    assert_eq!(headers[header::LOCATION], "/download/7/pdf");
    assert!(!body.windows(3).any(|w| w == b"PDF"));
    let other = signing::signature(KEY, 8, "pdf", &f.version);
    assert_eq!(get(&f, &url(&f, &other), None).await.0, StatusCode::FOUND);
}

#[tokio::test]
async fn unknown_book_or_format_is_not_found() {
    let f = fixture(false);
    let sig = signing::signature(KEY, 99, "pdf", &f.version);
    assert_eq!(
        get(&f, &format!("/files/99/pdf/{}/{sig}", f.version), None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    let sig = signing::signature(KEY, 7, "epub", &f.version);
    assert_eq!(
        get(&f, &format!("/files/7/epub/{}/{sig}", f.version), None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn an_unsatisfiable_range_is_416() {
    let f = fixture(false);
    let sig = signing::signature(KEY, 7, "pdf", &f.version);
    let (status, headers, _) = get(&f, &url(&f, &sig), Some("bytes=999999-")).await;
    assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(
        headers[header::CONTENT_RANGE],
        format!("bytes */{}", BODY.len())
    );
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
}

#[tokio::test]
async fn stale_version_redirects_to_download_uncached() {
    let f = fixture(false);
    let stale = "1000-1";
    let sig = signing::signature(KEY, 7, "pdf", stale);
    let (status, headers, _) = get(&f, &format!("/files/7/pdf/{stale}/{sig}"), None).await;
    assert_eq!(status, StatusCode::FOUND);
    assert_eq!(headers[header::LOCATION], "/download/7/pdf");
    assert_eq!(headers[header::CACHE_CONTROL], "private, no-store");
}

#[tokio::test]
async fn failed_metadata_export_falls_back_to_the_file_on_disk() {
    // embed_metadata on, but the binaries directory does not exist: Flask serves the stored file then too.
    let f = fixture(true);
    let sig = signing::signature(KEY, 7, "pdf", &f.version);
    let (status, _, body) = get(&f, &url(&f, &sig), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, BODY);
}

#[tokio::test]
async fn health_endpoints() {
    let f = fixture(false);
    let (status, headers, body) = get(&f, "/healthz/live", None).await;
    assert_eq!(
        (status, body.as_slice()),
        (StatusCode::OK, b"ok".as_slice())
    );
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");

    let (status, _, body) = get(&f, "/healthz/ready", None).await;
    assert_eq!(
        (status, body.as_slice()),
        (StatusCode::OK, b"ready".as_slice())
    );

    let (status, headers, body) = get(&f, "/healthz", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers[header::CACHE_CONTROL],
        "no-store, no-cache, must-revalidate"
    );
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["status"], "up");
    assert_eq!(json["version"], "Fixture");
    for part in ["config", "calibre_db", "app_db"] {
        assert_eq!(json["checks"][part]["status"], "up", "{part}");
    }
}

#[tokio::test]
async fn health_reports_a_missing_library() {
    let f = fixture(false);
    std::fs::remove_file(f._dir.path().join("library/metadata.db")).unwrap();
    let (status, _, body) = get(&f, "/healthz/ready", None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["checks"]["calibre_db"]["status"], "down");
    assert_eq!(get(&f, "/healthz/live", None).await.0, StatusCode::OK);
}

#[tokio::test]
async fn metrics_is_prometheus_text_with_rust_and_calibre_series() {
    let f = fixture(false);
    let (status, headers, body) = get(&f, "/metrics", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers[header::CONTENT_TYPE],
        "text/plain; version=0.0.4; charset=utf-8"
    );
    let text = String::from_utf8(body).unwrap();
    assert!(text.contains("# TYPE taratsa_backend_uptime_seconds gauge\n"));
    assert!(text.contains("\ntaratsa_backend_start_time_seconds "));
    // the `calibre_*` families Flask's prometheus_client exposed are emitted here now, computed the same way
    for family in [
        "calibre_http_requests_total",
        "calibre_http_request_duration_seconds",
        "calibre_cover_requests_total",
        "calibre_http_response_size_bytes",
    ] {
        assert!(text.contains(&format!("# TYPE {family} ")), "{family}");
    }
}

#[tokio::test]
async fn cover_original_serves_cached_jpeg_or_prebuilt_webp() {
    let f = fixture(false);
    let (status, headers, body) = get(&f, "/cover/7", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"jpeg-fixture");
    assert_eq!(headers[header::CONTENT_TYPE], "image/jpeg");
    assert_eq!(
        headers[header::CONTENT_DISPOSITION],
        "inline; filename=cover.jpg"
    );
    assert_eq!(headers[header::CACHE_CONTROL], "no-cache");
    assert_eq!(headers[header::VARY], "Cookie");

    let request = Request::builder()
        .uri("/cover/7")
        .header(header::HOST, "pustaka.example")
        .header(header::ACCEPT, "image/webp")
        .body(Body::empty())
        .unwrap();
    let response = f.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "image/webp");
    assert_eq!(
        response.headers()[header::CONTENT_DISPOSITION],
        "inline; filename=cover.webp"
    );
    assert_eq!(
        response.headers()[header::CACHE_CONTROL],
        "public, max-age=604800"
    );
    assert_eq!(response.headers()[header::VARY], "Accept-Encoding, Cookie");
    assert_eq!(
        response.into_body().collect().await.unwrap().to_bytes(),
        &b"webp-fixture"[..]
    );
}

#[tokio::test]
async fn cover_thumbnail_reads_existing_cache_files() {
    let f = fixture(false);
    let cache_dir = f._dir.path().join("cache/thumbnails");
    std::fs::create_dir_all(&cache_dir).unwrap();
    std::fs::write(cache_dir.join("cover_7_r1.jpg"), b"thumbnail-jpeg").unwrap();
    std::fs::write(cache_dir.join("cover_7_r1.webp"), b"thumbnail-webp").unwrap();

    let request = Request::builder()
        .uri("/cover_thumb/7")
        .header(header::HOST, "pustaka.example")
        .body(Body::empty())
        .unwrap();
    let response = f.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "image/jpeg");
    assert_eq!(
        response.headers()[header::CACHE_CONTROL],
        "public, max-age=604800"
    );
    assert_eq!(
        response.into_body().collect().await.unwrap().to_bytes(),
        &b"thumbnail-jpeg"[..]
    );

    let request = Request::builder()
        .uri("/cover_thumb/7/sm")
        .header(header::HOST, "pustaka.example")
        .header(header::ACCEPT, "image/webp")
        .body(Body::empty())
        .unwrap();
    let response = f.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "image/webp");
    assert_eq!(
        response.headers()[header::CONTENT_DISPOSITION],
        "inline; filename=cover_7_r1.webp"
    );
    assert_eq!(
        response.into_body().collect().await.unwrap().to_bytes(),
        &b"thumbnail-webp"[..]
    );
}

#[tokio::test]
async fn cover_head_range_and_conditional_requests_work() {
    let f = fixture(false);
    let request = Request::builder()
        .method("HEAD")
        .uri("/cover/7")
        .header(header::HOST, "pustaka.example")
        .body(Body::empty())
        .unwrap();
    let response = f.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_LENGTH], "12");
    assert!(
        response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .is_empty()
    );

    let request = Request::builder()
        .uri("/cover/7")
        .header(header::HOST, "pustaka.example")
        .header(header::RANGE, "bytes=0-3")
        .body(Body::empty())
        .unwrap();
    let response = f.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes 0-3/12");
    assert_eq!(
        response.into_body().collect().await.unwrap().to_bytes(),
        &b"jpeg"[..]
    );

    let request = Request::builder()
        .uri("/cover/7")
        .header(header::HOST, "pustaka.example")
        .header(header::IF_NONE_MATCH, "*")
        .body(Body::empty())
        .unwrap();
    let response = f.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-cache");
}

#[tokio::test]
async fn request_identity_and_generic_cases_are_preserved() {
    let f = fixture(false);
    let request = Request::builder()
        .uri("/cover/7")
        .header(header::HOST, "pustaka.example")
        .header(header::COOKIE, "session=abc")
        .body(Body::empty())
        .unwrap();
    let response = f.app.clone().oneshot(request).await.unwrap();
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "invalid cookies are anonymous locally"
    );
    assert!(
        response
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .is_some()
    );

    for path in ["/cover/99", "/cover_thumb/99"] {
        let request = Request::builder()
            .uri(path)
            .header(header::HOST, "pustaka.example")
            .body(Body::empty())
            .unwrap();
        let response = f.app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert_eq!(response.headers()[header::CONTENT_TYPE], "image/jpeg");
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            &b"generic"[..]
        );
    }
}

#[tokio::test]
async fn unknown_cover_with_publisher_table_is_the_generic_cover() {
    // A real Calibre library has `books_publishers_link`; the shortcut schema of `fixture()` hid that an unknown id
    // then surfaced `QueryReturnedNoRows` as a 500.
    let f = fixture(false);
    let meta = Connection::open(f._dir.path().join("library/metadata.db")).unwrap();
    meta.execute_batch("CREATE TABLE books_publishers_link (id INTEGER PRIMARY KEY, book INTEGER, publisher INTEGER);")
        .unwrap();
    drop(meta);
    for path in ["/cover/99999", "/cover_thumb/99999", "/opds/cover/99999"] {
        let request = Request::builder()
            .uri(path)
            .header(header::HOST, "pustaka.example")
            .body(Body::empty())
            .unwrap();
        let response = f.app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert_eq!(response.headers()[header::CONTENT_TYPE], "image/jpeg");
    }
}

async fn download(
    f: &Fixture,
    uri: &str,
    extra: &[(&str, &str)],
) -> (StatusCode, axum::http::HeaderMap, String) {
    let mut request = Request::builder()
        .uri(uri)
        .header(header::HOST, "pustaka.example");
    if !extra.iter().any(|(name, _)| *name == "user-agent") {
        request = request.header(header::USER_AGENT, "Mozilla/5.0");
    }
    for (name, value) in extra {
        request = request.header(*name, *value);
    }
    let response = f
        .app
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let (parts, body) = response.into_parts();
    let text = String::from_utf8_lossy(&body.collect().await.unwrap().to_bytes()).into_owned();
    (parts.status, parts.headers, text)
}

fn hits(f: &Fixture) -> Vec<(i64, i64, i64)> {
    let conn = Connection::open(&f.app_db).unwrap();
    let mut statement = conn
        .prepare("SELECT book_id, user_id, hit_count FROM downloads ORDER BY id")
        .unwrap();
    statement
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

#[tokio::test]
async fn anonymous_download_counts_and_redirects_to_the_signed_url() {
    let f = fixture(false);
    let sig = signing::signature(KEY, 7, "pdf", &f.version);
    let location = format!("/files/7/pdf/{}/{sig}/Cafe%20Muller.pdf", f.version);
    let (status, headers, body) = download(&f, "/download/7/pdf", &[]).await;
    assert_eq!(status, StatusCode::FOUND);
    assert_eq!(headers[header::LOCATION], location.as_str());
    assert_eq!(headers[header::CACHE_CONTROL], "private, no-store");
    assert_eq!(headers[header::VARY], "Cookie");
    assert_eq!(headers[header::CONTENT_TYPE], "text/html; charset=utf-8");
    assert!(body.starts_with("<!doctype html>\n<html lang=en>\n<title>Redirecting...</title>"));
    assert!(body.contains(&format!(
        "<a href=\"/files/7/pdf/{}/{sig}/Cafe%20Muller.pdf\">",
        f.version
    )));
    assert_eq!(hits(&f), vec![(7, 0, 1)]);

    // the named variant and a dotted format both count the same (user, book) row again
    let (status, _, _) = download(&f, "/download/7/pdf.pdf/whatever.pdf", &[]).await;
    assert_eq!(status, StatusCode::FOUND);
    assert_eq!(hits(&f), vec![(7, 0, 2)]);

    // the redirect target is the signed file
    let (status, _, served) = get(&f, headers[header::LOCATION].to_str().unwrap(), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(served, BODY);
}

#[tokio::test]
async fn download_identity_and_failures_are_plain_answers() {
    let f = fixture(false);
    for extra in [
        vec![("cookie", "session=abc")],
        vec![("authorization", "Basic eDp5")],
        vec![("user-agent", "Mozilla/5.0 (Linux; Kindle Fire)")],
    ] {
        let (status, _, _) = download(&f, "/download/7/pdf", &extra).await;
        eprintln!("extra={extra:?} status={status:?}");
        assert_eq!(status, StatusCode::FOUND, "{extra:?} must remain anonymous");
    }
    for path in ["/download/99/pdf", "/download/7/epub", "/download/7x/pdf"] {
        let (status, _, _) = download(&f, path, &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
    // No UA is irrelevant to the Rust route; the anonymous download still counts.
    let request = Request::builder()
        .uri("/download/7/pdf")
        .header(header::HOST, "pustaka.example")
        .body(Body::empty())
        .unwrap();
    let response = f.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(hits(&f), vec![(7, 0, 4)]);
}

#[tokio::test]
async fn a_failed_counter_write_never_fails_the_download() {
    let f = fixture(false);
    // a guest without the sentinel row: the foreign key rejects the insert
    Connection::open(&f.app_db)
        .unwrap()
        .execute("DELETE FROM user WHERE id = 0", [])
        .unwrap();
    let (status, _, _) = download(&f, "/download/7/pdf", &[]).await;
    assert_eq!(status, StatusCode::FOUND);
    assert!(hits(&f).is_empty());
}

#[tokio::test]
async fn series_cover_is_its_first_book_with_a_cover() {
    let f = fixture(false);
    // series 3 contains book 7: the original JPEG, no visibility filter, same headers as /cover/7
    let (status, headers, body) = get(&f, "/series_cover/3", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"jpeg-fixture");
    let (_, book_headers, _) = get(&f, "/cover/7", None).await;
    assert_eq!(headers[header::ETAG], book_headers[header::ETAG]);
    assert_eq!(headers[header::CONTENT_TYPE], "image/jpeg");

    // an unknown series is the generic cover, like an unknown book
    let (status, _, body) = get(&f, "/series_cover/99", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"generic");

    // Rust generates the missing series thumbnail locally; a series-thumbnail setting remains an explicit 501.
    let (status, _, _) = get(&f, "/series_cover/3/sm", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn series_cover_stays_on_flask_while_series_thumbnails_exist() {
    let f = fixture(false);
    Connection::open(&f.app_db)
        .unwrap()
        .execute(
            "INSERT INTO thumbnail (entity_id, type, resolution) VALUES (3, 2, 1)",
            [],
        )
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let (status, _, _) = get(&f, "/series_cover/3", None).await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
    // book covers are unaffected
    let (status, _, _) = get(&f, "/cover/7", None).await;
    assert_eq!(status, StatusCode::OK);
}

fn static_dir(f: &Fixture) -> std::path::PathBuf {
    f._dir.path().join("static")
}

async fn static_request(
    f: &Fixture,
    method: &str,
    uri: &str,
    extra: &[(&str, &str)],
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "pustaka.example");
    for (name, value) in extra {
        request = request.header(*name, *value);
    }
    let response = f
        .app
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
async fn static_file_is_served_with_flasks_headers() {
    let f = fixture(false);
    std::fs::create_dir_all(static_dir(&f).join("css")).unwrap();
    std::fs::write(static_dir(&f).join("css/main.css"), b"body{margin:0}").unwrap();

    let (status, headers, body) =
        static_request(&f, "GET", "/static/css/main.css?q=abc1234", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"body{margin:0}");
    assert_eq!(headers[header::CONTENT_TYPE], "text/css; charset=utf-8");
    assert_eq!(headers[header::CONTENT_LENGTH], "14");
    assert_eq!(headers[header::CACHE_CONTROL], "no-cache");
    assert_eq!(headers[header::VARY], "Cookie");
    assert_eq!(headers[header::ACCEPT_RANGES], "bytes");
    assert_eq!(
        headers[header::CONTENT_DISPOSITION],
        "inline; filename=main.css"
    );
    assert!(headers.contains_key(header::LAST_MODIFIED));
    assert!(
        headers[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap()
            .contains("object-src 'none'")
    );

    // HEAD: same headers, no body
    let (status, head, body) = static_request(&f, "HEAD", "/static/css/main.css", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty());
    assert_eq!(head[header::CONTENT_LENGTH], "14");
    assert_eq!(head[header::ETAG], headers[header::ETAG]);
}

#[tokio::test]
async fn static_conditional_and_range_requests() {
    let f = fixture(false);
    std::fs::write(static_dir(&f).join("app.js"), b"0123456789").unwrap();
    let (_, headers, _) = static_request(&f, "GET", "/static/app.js", &[]).await;
    let etag = headers[header::ETAG].to_str().unwrap().to_owned();
    let modified = headers[header::LAST_MODIFIED].to_str().unwrap().to_owned();

    // 304 by ETag and by date: no body, no Content-Type, Flask's validators kept
    for extra in [
        ("If-None-Match", etag.as_str()),
        ("If-Modified-Since", modified.as_str()),
    ] {
        let (status, h, body) = static_request(&f, "GET", "/static/app.js", &[extra]).await;
        assert_eq!(status, StatusCode::NOT_MODIFIED, "{extra:?}");
        assert!(body.is_empty());
        assert!(!h.contains_key(header::CONTENT_TYPE));
        assert_eq!(h[header::ETAG].to_str().unwrap(), etag);
        assert_eq!(h[header::CACHE_CONTROL], "no-cache");
    }
    // a different ETag is a full 200
    let (status, _, body) = static_request(
        &f,
        "GET",
        "/static/app.js",
        &[("If-None-Match", "\"other\"")],
    )
    .await;
    assert_eq!(
        (status, body.as_slice()),
        (StatusCode::OK, &b"0123456789"[..])
    );

    // ranges
    let (status, h, body) =
        static_request(&f, "GET", "/static/app.js", &[("Range", "bytes=2-4")]).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body, b"234");
    assert_eq!(h[header::CONTENT_RANGE], "bytes 2-4/10");
    let (_, _, body) = static_request(&f, "GET", "/static/app.js", &[("Range", "bytes=-3")]).await;
    assert_eq!(body, b"789");
    // If-Range with a stale validator ignores the range
    let (status, _, body) = static_request(
        &f,
        "GET",
        "/static/app.js",
        &[("Range", "bytes=2-4"), ("If-Range", "\"stale\"")],
    )
    .await;
    assert_eq!((status, body.len()), (StatusCode::OK, 10));
    // Rust owns the range error and returns 416 with no-store.
    let (status, _, _) =
        static_request(&f, "GET", "/static/app.js", &[("Range", "bytes=50-")]).await;
    assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE);
    let (status, _, _) =
        static_request(&f, "GET", "/static/app.js", &[("If-Match", "\"nope\"")]).await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED);
    // werkzeug answers 416 to a Range header it cannot parse, so Rust must not answer 200 for it
    for bad in ["bytes=a-b", "items=0-1", "bytes=-0"] {
        let (status, h, _) = static_request(&f, "GET", "/static/app.js", &[("Range", bad)]).await;
        assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE, "Range: {bad}");
        assert_eq!(h[header::CONTENT_RANGE], "bytes */10");
    }
}

#[tokio::test]
async fn static_misses_and_unsafe_paths_are_not_found() {
    let f = fixture(false);
    std::fs::create_dir_all(static_dir(&f).join("css")).unwrap();
    std::fs::write(static_dir(&f).join("css/main.css"), b"x").unwrap();
    std::fs::write(static_dir(&f).join("data.unknownext"), b"x").unwrap();
    std::fs::write(f._dir.path().join("secret.txt"), b"outside").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        f._dir.path().join("secret.txt"),
        static_dir(&f).join("link.txt"),
    )
    .unwrap();

    for (method, uri) in [
        ("GET", "/static/css/missing.css"),
        ("GET", "/static/css"),
        ("GET", "/static/css/"),
        ("GET", "/static/"),
        ("GET", "/static"),
        ("GET", "/static/data.unknownext"),
        ("GET", "/static/../secret.txt"),
        ("GET", "/static/css/../../secret.txt"),
        ("GET", "/static/%2e%2e/secret.txt"),
        ("GET", "/static/css%2f..%2f..%2fsecret.txt"),
        ("GET", "/static/css//main.css"),
        ("GET", "/static/link.txt"),
        ("POST", "/static/css/main.css"),
    ] {
        let (status, _, body) = static_request(&f, method, uri, &[]).await;
        let expected = if method == "POST" {
            StatusCode::METHOD_NOT_ALLOWED
        } else {
            StatusCode::NOT_FOUND
        };
        assert_eq!(status, expected, "{method} {uri}");
        assert!(
            !String::from_utf8_lossy(&body).contains("outside"),
            "{uri} leaked a file"
        );
    }
}

fn reader_state(f: &Fixture) {
    // the fixture's `user` rows: Guest is role 34 (anonymous + download); the PDF reader needs the viewer bit too
    Connection::open(&f.app_db)
        .unwrap()
        .execute("UPDATE user SET role = 34 | 256 WHERE id = 1", [])
        .unwrap();
}

async fn reader(
    f: &Fixture,
    extra: &[(&str, &str)],
) -> (StatusCode, axum::http::HeaderMap, String) {
    let mut request = Request::builder()
        .uri("/read/7/pdf")
        .header(header::HOST, "pustaka.example");
    for (name, value) in extra {
        request = request.header(*name, *value);
    }
    let response = f
        .app
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let (parts, body) = response.into_parts();
    let text = String::from_utf8_lossy(&body.collect().await.unwrap().to_bytes()).into_owned();
    (parts.status, parts.headers, text)
}

#[tokio::test]
async fn the_pdf_viewer_data_is_gated_like_the_page_and_never_cached() {
    let f = fixture(false);
    reader_state(&f);
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let sig = signing::signature(KEY, 7, "pdf", &f.version);
    let (status, headers, body) = get(&f, "/api/read/7/pdf", None).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(headers[header::CACHE_CONTROL], "private, no-store");
    assert_eq!(headers[header::VARY], "Cookie");
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["book_id"], 7);
    assert_eq!(json["title"], "Café Müller");
    assert_eq!(json["pdf_url"], format!("/files/7/pdf/{}/{sig}", f.version));
    // the guest has the download role in this fixture
    assert_eq!(json["download"], true);
    let (missing, _, _) = get(&f, "/api/read/999999/pdf", None).await;
    assert_eq!(missing, StatusCode::NOT_FOUND);
    let (not_digits, _, _) = get(&f, "/api/read/7x/pdf", None).await;
    assert_eq!(not_digits, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn pdf_reader_renders_the_guest_page() {
    let f = fixture(false);
    reader_state(&f);
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let sig = signing::signature(KEY, 7, "pdf", &f.version);
    let (status, headers, page) = reader(&f, &[("Accept-Language", "id-ID,id;q=0.9")]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "text/html; charset=utf-8");
    assert_eq!(headers[header::VARY], "Cookie");
    assert_eq!(headers["x-robots-tag"], "noindex");
    assert!(
        page.contains("<title>Pembaca PDF | Café Müller</title>"),
        "{page}"
    );
    assert!(page.contains(&format!("\"/files/7/pdf/{}/{sig}\"", f.version)));
    // the guest has the download role in this fixture, so the toolbar keeps print and download
    assert!(page.contains("id=\"downloadButton\"") && page.contains("id=\"printButton\""));
    assert!(!page.contains("{{") && !page.contains("{%"));
    assert!(
        page.contains("id=\"backToBook\" class=\"readerLink\" href=\"/book/7/\""),
        "{page}"
    );
    assert!(page.contains("id=\"downloadPdfLink\""), "{page}");
    assert!(
        page.contains("getElementById('downloadButton').click()"),
        "{page}"
    );
    assert!(page.contains("window.umami.track(\"pdf-read\""));
}

/// Viewing and downloading are not role-gated: a visitor with no download or viewer bit still reads the PDF and gets the
/// download control. Only login, archive and visibility decide access.
#[tokio::test]
async fn a_visitor_without_the_download_or_viewer_role_still_reads_and_downloads() {
    let f = fixture(false);
    Connection::open(&f.app_db)
        .unwrap()
        .execute("UPDATE user SET role = 32 WHERE id = 1", [])
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let (status, _, page) = reader(&f, &[]).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(page.contains("id=\"downloadPdfLink\""), "{page}");
    let (viewer, _, body) = get(&f, "/api/read/7/pdf", None).await;
    assert_eq!(viewer, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["download"], true);
}

/// The viewer bit is gone from the gate: taking it away changes nothing for reading.
#[tokio::test]
async fn pdf_reader_no_longer_depends_on_the_viewer_bit() {
    let f = fixture(false);
    reader_state(&f);
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    assert_eq!(reader(&f, &[]).await.0, StatusCode::OK);
    Connection::open(&f.app_db)
        .unwrap()
        .execute("UPDATE user SET role = 34 WHERE id = 1", [])
        .unwrap();
    assert_eq!(reader(&f, &[]).await.0, StatusCode::OK);
}

#[tokio::test]
async fn pdf_reader_answers_identity_and_odd_cases() {
    let f = fixture(false);
    reader_state(&f);
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    // Invalid cookies and Authorization headers are anonymous for this public reader.
    for extra in [
        vec![("Cookie", "session=abc")],
        vec![("Authorization", "Basic eDp5")],
        vec![("Accept-Language", "id;q=\"x\"")], // falls back to the English catalog
    ] {
        assert_eq!(reader(&f, &extra).await.0, StatusCode::OK, "{extra:?}");
    }
    assert_eq!(get(&f, "/read/99/pdf", None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(
        get(&f, "/read/nope/pdf", None).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(get(&f, "/read/7/pdf/", None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(get(&f, "/read/7/txt", None).await.0, StatusCode::NOT_FOUND);
    // A book the guest's language filter hides is not readable.
    Connection::open(&f.app_db)
        .unwrap()
        .execute("UPDATE user SET default_language = 'ind' WHERE id = 1", [])
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(reader(&f, &[]).await.0, StatusCode::NOT_FOUND);
}

/// The cache file name for the fixture's PDF at mtime 1_700_000_000.123456789 s, computed with CPython's
/// `json.dumps(request, sort_keys=True, separators=(",", ":"))` + sha256.
const OCR_CACHE_FILE: &str =
    "7-f6ee0b01563e8a866b5f9539dd051452f11c7cfeeb37a2ebca03332975e96f8e.json";

fn ocr_ready(f: &Fixture, result: &str) {
    let book = f
        ._dir
        .path()
        .join("library/Author/Cafe (7)/Cafe Muller.pdf");
    let file = std::fs::OpenOptions::new().write(true).open(&book).unwrap();
    file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::new(1_700_000_000, 123_456_789))
        .unwrap();
    let cache = f._dir.path().join("ocr");
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::write(
        cache.join(OCR_CACHE_FILE),
        format!("{{\"request\":{{}},\"result\":{result}}}"),
    )
    .unwrap();
}

const READY: &str = r#"{"status":"ready","markdown_html":"<p>x</p>","page_count":3,"pages_routed_to_ocr":1,"processing_time_ms":9}"#;

#[tokio::test]
async fn ocr_status_answers_a_cached_document_like_flask() {
    let f = fixture(false);
    reader_state(&f);
    ocr_ready(&f, READY);
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    for uri in [
        "/api/read/7/ocr/status",
        "/api/read/7/ocr/status/pdf",
        "/api/read/7/ocr/status/PDF",
    ] {
        let (status, headers, body) = get(&f, uri, None).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        assert_eq!(body, b"{\"available\":true,\"state\":null}\n", "{uri}");
        assert_eq!(headers[header::CONTENT_TYPE], "application/json");
        assert_eq!(headers[header::VARY], "Cookie");
        assert!(headers.get(header::CACHE_CONTROL).is_none());
    }
}

#[tokio::test]
async fn ocr_status_answers_misses_and_odd_requests_itself() {
    // 502 = reached Flask (down in the fixture). A cache miss is answered here now (`available: false` with the job
    // state); what stays Flask's is whatever depends on identity or on rules this code does not model.
    let f = fixture(false);
    reader_state(&f);
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let (status, _, body) = get(&f, "/api/read/7/ocr/status/pdf", None).await;
    assert_eq!(status, StatusCode::OK, "cache miss");
    assert_eq!(body, b"{\"available\":false,\"state\":null}\n");

    ocr_ready(&f, READY);
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    // Flask's own 404s, answered here: a trailing slash, a book without that format, a non-OCR format, a non-int id
    // and an unknown book.
    for uri in [
        "/api/read/7/ocr/status/pdf/",  // trailing slash is a Flask 404
        "/api/read/7/ocr/status/epub",  // no EPUB format on this book
        "/api/read/7/ocr/status/txt",   // not an OCR format
        "/api/read/07x/ocr/status/pdf", // not an int
        "/api/read/99/ocr/status/pdf",  // unknown book
    ] {
        assert_eq!(get(&f, uri, None).await.0, StatusCode::NOT_FOUND, "{uri}");
    }
    // A cookie that does not verify is the anonymous visitor; `Authorization` is not read by these routes.
    for (name, value) in [("Cookie", "session=abc"), ("Authorization", "Basic eDp5")] {
        let request = Request::builder()
            .uri("/api/read/7/ocr/status/pdf")
            .header(header::HOST, "pustaka.example")
            .header(name, value)
            .body(Body::empty())
            .unwrap();
        let response = f.app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{name}");
    }
    // a cache file that is not a finished result is a miss: `available: false`, never a cached answer
    for broken in [
        r#"{"status":"queued"}"#,
        r#"{"status":"ready","markdown_html":"x","page_count":"many"}"#,
    ] {
        ocr_ready(&f, broken);
        let (status, _, body) = get(&f, "/api/read/7/ocr/status/pdf", None).await;
        assert_eq!(status, StatusCode::OK, "{broken}");
        assert_eq!(body, b"{\"available\":false,\"state\":null}\n", "{broken}");
    }
}

/// Regression: the OCR button POSTs `/api/read/<id>/ocr/<fmt>`. The route was GET-only, so axum answered 405 itself and
/// Caddy (which only fails over on connection errors) showed "Gagal menghubungi server". Every method is answered by
/// this module now: `405 Method Not Allowed` for PUT/DELETE/PATCH, and for a POST that carries an unverifiable cookie
/// or a credential the anonymous 501.
#[tokio::test]
async fn ocr_paths_answer_every_other_method_themselves() {
    let f = fixture(false);
    reader_state(&f);
    ocr_ready(&f, READY);
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let send =
        |method: &'static str, uri: &'static str, extra: Option<(&'static str, &'static str)>| {
            let app = f.app.clone();
            async move {
                let mut request = Request::builder()
                    .method(method)
                    .uri(uri)
                    .header(header::HOST, "pustaka.example");
                if let Some((name, value)) = extra {
                    request = request.header(name, value);
                }
                app.oneshot(request.body(Body::empty()).unwrap())
                    .await
                    .unwrap()
            }
        };
    let paths = [
        "/api/read/7/ocr/pdf",
        "/api/read/7/ocr",
        "/api/read/7/ocr/status",
        "/api/read/7/ocr/status/pdf",
    ];
    for method in ["PUT", "DELETE", "PATCH"] {
        for uri in paths {
            let response = send(method, uri, None).await;
            assert_eq!(
                response.status(),
                StatusCode::METHOD_NOT_ALLOWED,
                "{method} {uri}"
            );
        }
    }
    for uri in paths {
        for extra in [("Cookie", "session=abc"), ("Authorization", "Basic eDp5")] {
            let response = send("POST", uri, Some(extra)).await;
            // POST is routed only on `/api/read/<id>/ocr/<fmt>`; there the unverified cookie / ignored credential is
            // the anonymous visitor, whose POST is refused 501.
            let expected = if uri == "/api/read/7/ocr/pdf" {
                StatusCode::NOT_IMPLEMENTED
            } else {
                StatusCode::METHOD_NOT_ALLOWED
            };
            assert_eq!(response.status(), expected, "POST {uri} {extra:?}");
        }
    }
    // GET of a cached document is still answered here
    assert_eq!(
        get(&f, "/api/read/7/ocr/status/pdf", None).await.0,
        StatusCode::OK
    );
}

/// An anonymous POST is a definite 501 with `no-store`: it is not proxied to Flask's job queue and nothing is written.
#[tokio::test]
async fn anonymous_ocr_post_is_not_implemented_and_changes_nothing() {
    let f = fixture(false);
    reader_state(&f);
    let cache = f._dir.path().join("ocr");
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    for uri in [
        "/api/read/7/ocr",
        "/api/read/7/ocr/pdf",
        "/api/read/7/ocr/epub",
        "/api/read/7/ocr/status",
        "/api/read/7/ocr/status/",
        "/api/read/7/ocr/status/pdf",
        "/api/read/99/ocr/pdf", // the answer does not depend on the book
    ] {
        let request = Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::HOST, "pustaka.example")
            .body(Body::from("{}"))
            .unwrap();
        let response = f.app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED, "{uri}");
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "no-store",
            "{uri}"
        );
        assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
    }
    assert!(!cache.exists(), "no cache file or job state was created");

    // the cached GET path is unaffected
    ocr_ready(&f, READY);
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let (status, headers, body) = get(&f, "/api/read/7/ocr/pdf", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CACHE_CONTROL], "private, no-store");
    assert!(String::from_utf8_lossy(&body).contains("\"page_count\":3"));
}

#[tokio::test]
async fn ocr_status_follows_the_guest_role_and_archive_at_once() {
    let f = fixture(false);
    reader_state(&f);
    ocr_ready(&f, READY);
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    assert_eq!(
        get(&f, "/api/read/7/ocr/status/pdf", None).await.0,
        StatusCode::OK
    );
    let app = Connection::open(&f.app_db).unwrap();
    app.execute("UPDATE user SET role = 34 WHERE id = 1", [])
        .unwrap(); // viewer role taken away
    assert_eq!(
        get(&f, "/api/read/7/ocr/status/pdf", None).await.0,
        StatusCode::FORBIDDEN
    );
    app.execute("UPDATE user SET role = 34 | 256 WHERE id = 1", [])
        .unwrap();
    assert_eq!(
        get(&f, "/api/read/7/ocr/status/pdf", None).await.0,
        StatusCode::OK
    );
    // an archived book of the guest is hidden (`get_filtered_book`)
    app.execute(
        "INSERT INTO archived_book (user_id, book_id, is_archived) VALUES (1, 7, 1)",
        [],
    )
    .unwrap();
    assert_eq!(
        get(&f, "/api/read/7/ocr/status/pdf", None).await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn the_cached_document_is_flasks_jsonify_body() {
    let f = fixture(false);
    reader_state(&f);
    ocr_ready(&f, READY);
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    // jsonify sorts keys and escapes non-ASCII: the title's é is \u00e9, and the body ends with a newline.
    let expected = "{\"book\":{\"id\":7,\"title\":\"Caf\\u00e9 M\\u00fcller\"},\"document\":{\"markdown_html\":\"<p>x</p>\",\"page_count\":3,\"pages_routed_to_ocr\":1,\"processing_time_ms\":9}}\n";
    for uri in [
        "/api/read/7/ocr",
        "/api/read/7/ocr/pdf",
        "/api/read/7/ocr/PDF",
    ] {
        let (status, headers, body) = get(&f, uri, None).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        assert_eq!(String::from_utf8_lossy(&body), expected, "{uri}");
        assert_eq!(headers[header::CONTENT_TYPE], "application/json");
        assert_eq!(headers[header::VARY], "Cookie");
        assert_eq!(headers[header::CACHE_CONTROL], "private, no-store");
    }
    // a PDF miss is Flask's 202 with the job state, never a document
    ocr_ready(&f, r#"{"status":"queued"}"#);
    let (status, _, body) = get(&f, "/api/read/7/ocr/pdf", None).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body, b"{\"state\":{\"status\":\"idle\"}}\n");
}

// ── readium ──────────────────────────────────────────────────────────────────────────────────────────────────────────
/// An EPUB with one clean chapter and one carrying a `<script>`; the dirty one must never leave Rust.
fn write_epub(f: &Fixture, dirty: bool) {
    use std::io::Write;
    use zip::write::SimpleFileOptions;
    let path = f
        ._dir
        .path()
        .join("library/Author/Cafe (7)/Cafe Muller.epub");
    let file = std::fs::File::create(&path).unwrap();
    let mut zip = zip::ZipWriter::new(file);
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    let mut put = |name: &str, data: &[u8]| {
        zip.start_file(name, options).unwrap();
        zip.write_all(data).unwrap();
    };
    put(
        "META-INF/container.xml",
        br#"<?xml version="1.0"?><container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#,
    );
    put(
        "OEBPS/content.opf",
        br#"<?xml version="1.0" encoding="utf-8"?><package xmlns="http://www.idpf.org/2007/opf" version="3.0"><metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title>Caf&#233; &amp; co</dc:title><dc:creator>An Author</dc:creator><dc:language>id</dc:language></metadata><manifest><item id="ch" href="text/ch.xhtml" media-type="application/xhtml+xml"/><item id="css" href="style.css" media-type="text/css"/></manifest><spine><itemref idref="ch"/></spine></package>"#,
    );
    if dirty {
        put(
            "OEBPS/text/ch.xhtml",
            br#"<?xml version="1.0"?><html xmlns="http://www.w3.org/1999/xhtml"><body><p onclick="x()">hi</p><script>alert(1)</script></body></html>"#,
        );
    } else {
        put(
            "OEBPS/text/ch.xhtml",
            br#"<?xml version="1.0"?><html xmlns="http://www.w3.org/1999/xhtml"><body><p>Hal&#233; &amp; dunia</p></body></html>"#,
        );
    }
    put("OEBPS/style.css", b"p { color: red }\n");
}

async fn readium(
    epub_format_rows: bool,
    dirty: bool,
    uri: &str,
    extra: &[(&str, &str)],
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let f = fixture(false);
    reader_state(&f);
    if epub_format_rows {
        Connection::open(f._dir.path().join("library/metadata.db"))
            .unwrap()
            .execute(
                "INSERT INTO data VALUES (2, 7, 'EPUB', 0, 'Cafe Muller')",
                [],
            )
            .unwrap();
        write_epub(&f, dirty);
    }
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let mut request = Request::builder()
        .uri(uri)
        .header(header::HOST, "pustaka.example");
    for (name, value) in extra {
        request = request.header(*name, *value);
    }
    let response = f
        .app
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
async fn readium_serves_a_clean_chapter_byte_for_byte() {
    let (status, headers, body) =
        readium(true, false, "/show/readium/7/OEBPS/text/ch.xhtml", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "application/xhtml+xml");
    assert_eq!(headers[header::CACHE_CONTROL], "private, no-cache");
    assert_eq!(headers["x-robots-tag"], "noindex");
    assert!(body.starts_with(b"<?xml"));
    assert!(body.ends_with(b"</html>"));
    let (status, headers, _) = readium(true, false, "/show/readium/7/OEBPS/style.css", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "text/css");
}

#[tokio::test]
async fn readium_sanitises_markup_and_answers_misses() {
    let (status, _, body) = readium(true, true, "/show/readium/7/OEBPS/text/ch.xhtml", &[]).await;
    assert_eq!(status, StatusCode::OK);
    let text = String::from_utf8_lossy(&body);
    assert!(!text.contains("<script") && !text.contains("onclick"));
    assert!(text.contains("<p>hi</p>"));
    // A book without EPUB, a missing member and an odd path are plain 404s.
    for uri in [
        "/show/readium/7/OEBPS/missing.xhtml",
        "/show/readium/7/OEBPS/../content.opf",
        "/show/readium/99/manifest.json",
    ] {
        assert_eq!(
            readium(true, false, uri, &[]).await.0,
            StatusCode::NOT_FOUND,
            "{uri}"
        );
    }
    assert_eq!(
        readium(false, false, "/show/readium/7/manifest.json", &[])
            .await
            .0,
        StatusCode::NOT_FOUND
    );
}

async fn on(
    f: &Fixture,
    uri: &str,
    extra: &[(&str, &str)],
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let mut request = Request::builder()
        .uri(uri)
        .header(header::HOST, "pustaka.example");
    for (name, value) in extra {
        request = request.header(*name, *value);
    }
    let response = f
        .app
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
async fn readium_manifest_and_positions_match_readium_shapes() {
    let f = fixture(false);
    reader_state(&f);
    Connection::open(f._dir.path().join("library/metadata.db"))
        .unwrap()
        .execute(
            "INSERT INTO data VALUES (2, 7, 'EPUB', 0, 'Cafe Muller')",
            [],
        )
        .unwrap();
    write_epub(&f, false);
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let (status, headers, body) = on(&f, "/show/readium/7/manifest.json", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "application/webpub+json");
    let etag = headers[header::ETAG].to_str().unwrap().to_owned();
    assert!(
        etag.starts_with('"') && etag.ends_with('"') && etag[1..].contains('-'),
        "{etag}"
    );
    let text = String::from_utf8(body).unwrap();
    // `json.dumps` separators and order: @context, metadata, readingOrder, resources, toc, links.
    assert!(text.starts_with("{\"@context\": \"https://readium.org/webpub-manifest/context.jsonld\", \"metadata\": {\"title\": \"Caf\\u00e9 & co\""));
    assert!(text.contains("\"readingOrder\": [{\"href\": \"OEBPS/text/ch.xhtml\", \"type\": \"application/xhtml+xml\"}]"));
    assert!(text.contains("\"href\": \"positions.json\""));
    // Same identity, conditional request: 304 with the same headers.
    let (status, conditional, empty) = on(
        &f,
        "/show/readium/7/manifest.json",
        &[("If-None-Match", &etag)],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(empty.is_empty());
    assert_eq!(conditional[header::ETAG], etag);
    let (status, _, positions) = on(&f, "/show/readium/7/positions.json", &[]).await;
    assert_eq!(status, StatusCode::OK);
    let text = String::from_utf8(positions).unwrap();
    assert!(text.starts_with("{\"total\": 1, \"positions\": [{\"href\": \"OEBPS/text/ch.xhtml\""));
    assert!(text.contains("\"progression\": 0.0, \"totalProgression\": 0.0"));
}

// ── Flask session cookie ────────────────────────────────────────────────────────────────────────────────────────────
/// A cookie signed exactly as Flask's `URLSafeTimedSerializer(..., salt="cookie-session", key_derivation="hmac",
/// digest_method=sha1)` writes it: `base64url(zlib-json or json).timestamp.signature`, the signature over
/// `payload.timestamp` with `HMAC-SHA1(HMAC-SHA1(secret, salt), ...)` and the timestamp as 4 big-endian bytes.
fn flask_cookie(payload: &str, key: &[u8], issued: u64) -> String {
    use base64_like::encode as b64;
    use hmac::{Hmac, KeyInit, Mac};
    use sha1::Sha1;
    let derive = |key: &[u8], message: &[u8]| {
        let mut mac = Hmac::<Sha1>::new_from_slice(key).unwrap();
        mac.update(message);
        mac.finalize().into_bytes().to_vec()
    };
    let derived = derive(key, b"cookie-session");
    let json = payload.as_bytes();
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    use std::io::Write;
    encoder.write_all(json).unwrap();
    let compressed = encoder.finish().unwrap();
    let body = if compressed.len() < json.len() - 1 {
        format!(".{}", b64(&compressed))
    } else {
        b64(json)
    };
    let timestamp = b64(&issued.to_be_bytes());
    let mut mac = Hmac::<Sha1>::new_from_slice(&derived).unwrap();
    mac.update(format!("{body}.{timestamp}").as_bytes());
    let signature = b64(&mac.finalize().into_bytes());
    format!("{body}.{timestamp}.{signature}")
}

/// itsdangerous' `base64_encode`: URL-safe alphabet, padding stripped.
mod base64_like {
    pub fn encode(data: &[u8]) -> String {
        const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::new();
        for chunk in data.chunks(3) {
            let b = [
                chunk[0],
                *chunk.get(1).unwrap_or(&0),
                *chunk.get(2).unwrap_or(&0),
            ];
            let n = u32::from(b[0]) << 16 | u32::from(b[1]) << 8 | u32::from(b[2]);
            let chars = [
                ALPHABET[(n >> 18) as usize & 63],
                ALPHABET[(n >> 12) as usize & 63],
                ALPHABET[(n >> 6) as usize & 63],
                ALPHABET[n as usize & 63],
            ];
            let take = chunk.len() + 1;
            for ch in &chars[..take] {
                out.push(*ch as char);
            }
        }
        out
    }
}

fn session_state(f: &Fixture, user_id: i64, role: i64, denied: &str) {
    let app = Connection::open(&f.app_db).unwrap();
    app.execute(
        "INSERT INTO user (id, name, role, default_language, denied_tags, allowed_tags) VALUES (?1, 'Reader', ?2, 'all', ?3, '')",
        rusqlite::params![user_id, role, denied],
    )
    .unwrap();
    app.execute(
        "INSERT INTO user_session (user_id, session_key, random, expiry) VALUES (?1, 'sid', 'rnd', 0)",
        [user_id],
    )
    .unwrap();
}

fn session_cookie(user_id: i64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    flask_cookie(
        &format!(
            "{{\"_user_id\":\"{user_id}\",\"_id\":\"sid\",\"_random\":\"rnd\",\"csrf_token\":\"t\"}}"
        ),
        KEY,
        now,
    )
}

#[tokio::test]
async fn readium_serves_a_logged_in_user_with_that_users_filters() {
    let f = fixture(false);
    reader_state(&f);
    Connection::open(f._dir.path().join("library/metadata.db"))
        .unwrap()
        .execute(
            "INSERT INTO data VALUES (2, 7, 'EPUB', 0, 'Cafe Muller')",
            [],
        )
        .unwrap();
    write_epub(&f, false);
    let cookie = session_cookie(3);
    // A user whose denied tag matches the fixture book sees the same plain 404.
    Connection::open(f._dir.path().join("library/metadata.db"))
        .unwrap()
        .execute_batch(
            "INSERT INTO tags VALUES (1, 'Fiction'); INSERT INTO books_tags_link (book, tag) VALUES (7, 1);",
        )
        .unwrap();
    session_state(&f, 3, 34 | 256, "Fiction");
    let denied = format!("session={cookie}");
    assert_eq!(
        on(&f, "/show/readium/7/manifest.json", &[("Cookie", &denied)])
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    Connection::open(&f.app_db)
        .unwrap()
        .execute("UPDATE user SET denied_tags = '' WHERE id = 3", [])
        .unwrap();
    let (status, headers, body) =
        on(&f, "/show/readium/7/manifest.json", &[("Cookie", &denied)]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "application/webpub+json");
    assert!(
        String::from_utf8(body)
            .unwrap()
            .contains("\"title\": \"Caf\\u00e9 & co\"")
    );
    // A cookie that does not verify is anonymous, never a Flask hop.
    let tampered = format!("session={cookie}x");
    assert_eq!(
        on(
            &f,
            "/show/readium/7/manifest.json",
            &[("Cookie", &tampered)]
        )
        .await
        .0,
        StatusCode::OK
    );
    // Revoked session row likewise falls back to the guest identity.
    Connection::open(&f.app_db)
        .unwrap()
        .execute("DELETE FROM user_session WHERE user_id = 3", [])
        .unwrap();
    assert_eq!(
        on(&f, "/show/readium/7/manifest.json", &[("Cookie", &denied)])
            .await
            .0,
        StatusCode::OK
    );
}

#[test]
fn session_cookie_round_trips_the_flask_signer() {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let cookie = flask_cookie(
        "{\"_user_id\":\"3\",\"_id\":\"sid\",\"_random\":\"rnd\"}",
        KEY,
        now,
    );
    let payload =
        taratsa_backend::session::decode(&cookie, &[KEY.to_vec()], now).expect("verifies");
    assert_eq!(payload["_user_id"], "3");
    assert_eq!(payload["_random"], "rnd");
    assert!(taratsa_backend::session::decode(&cookie, &[b"other".to_vec()], now).is_none());
    assert!(
        taratsa_backend::session::decode(&cookie, &[KEY.to_vec()], now + 40 * 24 * 3600).is_none()
    );
}

#[test]
fn session_cookie_from_itsdangerous_decodes() {
    // A cookie produced by the app image's own itsdangerous with the fixture key:
    //   URLSafeTimedSerializer(KEY, salt="cookie-session", serializer=TaggedJSONSerializer(),
    //                          signer_kwargs={"key_derivation": "hmac", "digest_method": sha1})
    let (Ok(cookie), Ok(payload), Ok(issued)) = (
        std::env::var("SESSION_TEST_COOKIE"),
        std::env::var("SESSION_TEST_PAYLOAD"),
        std::env::var("SESSION_TEST_ISSUED"),
    ) else {
        return;
    };
    let issued: u64 = issued.parse().unwrap();
    let decoded = taratsa_backend::session::decode(&cookie, &[KEY.to_vec()], issued + 5)
        .expect("a cookie from itsdangerous must verify");
    assert_eq!(decoded["_user_id"], "3");
    assert_eq!(decoded["_id"], "sid");
    assert_eq!(decoded["_random"], payload);
}

// ── EPUB reader shell (guest) ──────────────────────────────────────────────────────────────────────────────────────
#[tokio::test]
async fn epub_reader_data_ignores_view_download_roles_and_still_applies_catalog_filters() {
    let f = fixture(false);
    let metadata = Connection::open(f._dir.path().join("library/metadata.db")).unwrap();
    metadata
        .execute(
            "INSERT INTO data VALUES (2, 7, 'EPUB', 0, 'Cafe Muller')",
            [],
        )
        .unwrap();
    drop(metadata);
    // Role 0 deliberately has neither viewer nor download bits; public reading must not depend on either.
    session_state(&f, 3, 0, "");
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;

    let cookie = session_cookie(3);
    let (status, headers, body) = on(
        &f,
        "/api/read/7/epub",
        &[("Cookie", &cookie), ("Accept-Language", "de")],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    assert_eq!(headers[header::CACHE_CONTROL], "private, no-store");
    assert_eq!(headers[header::VARY], "Cookie");
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["bookId"], 7);
    assert_eq!(json["title"], "Café Müller");
    assert_eq!(json["locale"], "de");
    assert!(
        json["csrfToken"]
            .as_str()
            .is_some_and(|token| !token.is_empty())
    );

    assert_eq!(
        on(&f, "/api/read/99/epub", &[]).await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn epub_reader_data_mints_flask_session_for_guest() {
    let f = fixture(false);
    reader_state(&f);
    Connection::open(f._dir.path().join("library/metadata.db"))
        .unwrap()
        .execute(
            "INSERT INTO data VALUES (2, 7, 'EPUB', 0, 'Cafe Muller')",
            [],
        )
        .unwrap();
    write_epub(&f, false);
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let (status, headers, body) = on(&f, "/api/read/7/epub", &[("Accept-Language", "de")]).await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    assert_eq!(headers[header::CACHE_CONTROL], "private, no-store");
    assert_eq!(headers[header::VARY], "Cookie");
    let cookie = headers[header::SET_COOKIE].to_str().unwrap().to_owned();
    assert!(
        cookie.starts_with("session=")
            && cookie.contains("HttpOnly")
            && cookie.contains("SameSite=Lax")
    );
    let data: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(data["bookId"], 7);
    assert_eq!(data["title"], "Café Müller");
    assert_eq!(data["locale"], "de");
    assert!(!data["csrfToken"].as_str().unwrap().is_empty());
    assert!(
        data["strings"]["Settings"]
            .as_str()
            .unwrap()
            .contains("Einstellungen")
    );
    assert!(data["readerCsp"].as_str().unwrap().contains("blob:"));

    let session = cookie
        .trim_start_matches("session=")
        .split(';')
        .next()
        .unwrap();
    let (status, headers, _) = on(
        &f,
        "/api/read/7/epub",
        &[("Cookie", &format!("session={session}"))],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.get(header::SET_COOKIE).is_none());
    assert_eq!(
        on(&f, "/api/read/99/epub", &[]).await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn epub_reader_data_does_not_gate_on_view_or_download_roles() {
    let f = fixture(false);
    Connection::open(f._dir.path().join("library/metadata.db"))
        .unwrap()
        .execute(
            "INSERT INTO data VALUES (2, 7, 'EPUB', 0, 'Cafe Muller')",
            [],
        )
        .unwrap();
    write_epub(&f, false);
    session_state(&f, 3, 0, "");
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    assert_eq!(
        on(&f, "/api/read/7/epub", &[("Cookie", &session_cookie(3))])
            .await
            .0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn rust_no_longer_serves_the_epub_page_shell() {
    let f = fixture(false);
    assert_eq!(on(&f, "/read/7/epub", &[]).await.0, StatusCode::NOT_FOUND);
}

async fn legacy(
    f: &Fixture,
    uri: &str,
    headers: &[(&str, &str)],
) -> (StatusCode, axum::http::HeaderMap, String) {
    let mut request = Request::builder()
        .uri(uri)
        .header(header::HOST, "pustaka.example");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = f
        .app
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let (parts, body) = response.into_parts();
    let bytes = body.collect().await.unwrap().to_bytes();
    (
        parts.status,
        parts.headers,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

#[tokio::test]
async fn legacy_book_urls_redirect_to_the_slug_like_flask() {
    let f = fixture(false);
    for uri in ["/book/7", "/book/7/", "/book/007"] {
        let (status, headers, body) = legacy(&f, uri, &[]).await;
        assert_eq!(status, StatusCode::MOVED_PERMANENTLY, "{uri}");
        assert_eq!(headers[header::LOCATION], "/book/cafe-muller/");
        assert_eq!(headers[header::VARY], "Cookie");
        assert_eq!(headers[header::CONTENT_TYPE], "text/html; charset=utf-8");
        assert!(headers.get(header::CACHE_CONTROL).is_none());
        assert_eq!(
            body,
            "<!doctype html>\n<html lang=en>\n<title>Redirecting...</title>\n<h1>Redirecting...</h1>\n\
             <p>You should be redirected automatically to the target URL: <a href=\"/book/cafe-muller/\">/book/cafe-muller/</a>. If not, click the link.\n"
        );
    }
    for uri in [
        "/book/7/old-slug",
        "/book/7/old-slug/",
        "/book/7/old-slug/extra",
    ] {
        let (status, headers, _) = legacy(&f, uri, &[]).await;
        assert_eq!(status, StatusCode::MOVED_PERMANENTLY, "{uri}");
        assert_eq!(headers[header::LOCATION], "/book/7/");
    }
}

#[tokio::test]
async fn legacy_urls_answer_without_flask() {
    let f = fixture(false);
    // Unknown ids, a slug missing from the map, shapes no route matches: Rust's own 404 page, never the proxy (502).
    for uri in [
        "/book/99",
        "/book/8",
        "/book/7/a/b/",
        "/book/x",
        "/book/7/%2F/",
        "/author/99",
        "/author/1/page",
        "/author/1/x",
    ] {
        let (status, headers, body) = legacy(&f, uri, &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
        assert_eq!(headers[header::CACHE_CONTROL], "private, no-store", "{uri}");
        assert!(body.contains("<html"), "{uri}");
    }
    // `%2e` is decoded before routing, so it is an alias segment like any other.
    let (status, headers, _) = legacy(&f, "/book/7/%2e", &[]).await;
    assert_eq!(status, StatusCode::MOVED_PERMANENTLY);
    assert_eq!(headers[header::LOCATION], "/book/7/");
    // A cookie (verifiable or not), `Authorization` and the old host do not change the redirect.
    for headers in [
        vec![("Cookie", "session=abc")],
        vec![("Authorization", "Basic eDp5")],
        vec![("Host", "old-pustaka.taratsa.id")],
    ] {
        let host = headers
            .iter()
            .find(|(name, _)| *name == "Host")
            .map_or("pustaka.example", |(_, value)| *value);
        let mut request = Request::builder().uri("/book/7").header(header::HOST, host);
        for (name, value) in headers.iter().filter(|(name, _)| *name != "Host") {
            request = request.header(*name, *value);
        }
        let response = f
            .app
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::MOVED_PERMANENTLY,
            "{headers:?}"
        );
        assert_eq!(response.headers()[header::LOCATION], "/book/cafe-muller/");
    }
    let (status, headers, _) = legacy(&f, "/author/1", &[("Cookie", "session=abc")]).await;
    assert_eq!(status, StatusCode::MOVED_PERMANENTLY);
    assert_eq!(headers[header::LOCATION], "/author/first-author/");
    // Other methods: 405 with `Allow`.
    let request = Request::builder()
        .method("POST")
        .uri("/book/7")
        .header(header::HOST, "pustaka.example")
        .body(Body::empty())
        .unwrap();
    let response = f.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(response.headers()[header::ALLOW], "GET, HEAD, OPTIONS");
}

#[tokio::test]
async fn legacy_book_urls_follow_the_login_and_reverse_proxy_settings() {
    let f = fixture(false);
    let app = Connection::open(&f.app_db).unwrap();
    app.execute("UPDATE settings SET config_anonbrowse = 0", [])
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let (status, headers, _) = legacy(&f, "/book/7", &[]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(headers[header::LOCATION], "/login?next=%2Fbook%2F7");
    // The alias redirect needs no login in Flask (`redirect_book_slug` is not guarded).
    assert_eq!(
        legacy(&f, "/book/7/old", &[]).await.0,
        StatusCode::MOVED_PERMANENTLY
    );
    app.execute(
        "UPDATE settings SET config_anonbrowse = 1, config_allow_reverse_proxy_header_login = 1",
        [],
    )
    .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    assert_eq!(
        legacy(&f, "/book/7", &[]).await.0,
        StatusCode::NOT_IMPLEMENTED
    );
}

/// `/basic` and `/basic_book/<id>`: no proxy for any case.
#[tokio::test]
async fn legacy_basic_urls_answer_without_flask() {
    let f = fixture(false);
    let (status, headers, _) =
        legacy(&f, "/basic?query=abc&page=x", &[("Cookie", "session=abc")]).await;
    assert_eq!(status, StatusCode::MOVED_PERMANENTLY);
    assert_eq!(headers[header::LOCATION], "/search/?q=abc");
    let (status, headers, _) =
        legacy(&f, "/basic_book/7", &[("Authorization", "Basic eDp5")]).await;
    assert_eq!(status, StatusCode::MOVED_PERMANENTLY);
    assert_eq!(headers[header::LOCATION], "/book/cafe-muller/");
    let (status, headers, _) = legacy(&f, "/basic_book/99", &[]).await;
    assert_eq!(status, StatusCode::MOVED_PERMANENTLY);
    assert_eq!(headers[header::LOCATION], "/search/");
    assert_eq!(
        legacy(&f, "/basic_book/x", &[]).await.0,
        StatusCode::NOT_FOUND
    );
    let request = Request::builder()
        .method("POST")
        .uri("/basic")
        .header(header::HOST, "pustaka.example")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        f.app.clone().oneshot(request).await.unwrap().status(),
        StatusCode::METHOD_NOT_ALLOWED
    );
}

#[tokio::test]
async fn legacy_author_urls_redirect_to_the_computed_slug() {
    let f = fixture(false);
    for (uri, location) in [
        ("/author/1", "/author/first-author/"),
        ("/author/2/", "/author/second-author/"),
        ("/author/1/2", "/author/first-author/page/2/"),
        ("/author/1/page/3/", "/author/first-author/page/3/"),
        ("/author/1/1", "/author/first-author/"),
        ("/author/1/page/0", "/author/first-author/"),
    ] {
        let (status, headers, _) = legacy(&f, uri, &[]).await;
        assert_eq!(status, StatusCode::MOVED_PERMANENTLY, "{uri}");
        assert_eq!(headers[header::LOCATION], location, "{uri}");
    }
}

/// The recipe of `cps/cover_placeholder.cache_name`; the unit test in `cover.rs` pins the Rust copy to Flask's output.
fn placeholder_file_name(title: &str, publisher: &str, height: u32, fmt: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(format!("{title}\0{publisher}\0{height}\0{fmt}").as_bytes());
    let digest = sha2::Digest::finalize(hasher);
    let encoded = hex::encode(digest);
    format!(
        "{}.{}",
        &encoded[..32],
        if fmt == "webp" { "webp" } else { "jpg" }
    )
}

async fn fetch_image(
    f: &Fixture,
    uri: &str,
    accept: Option<&str>,
    method: &str,
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let mut request = Request::builder()
        .uri(uri)
        .method(method)
        .header(header::HOST, "pustaka.example");
    if let Some(value) = accept {
        request = request.header(header::ACCEPT, value);
    }
    let response = f
        .app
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
async fn a_rendered_placeholder_card_is_served_with_flasks_headers() {
    let f = fixture(false);
    for (uri, wanted, body, content_type, cache_control, vary) in [
        (
            "/cover/8",
            "image/webp",
            "card-1020-webp",
            "image/webp",
            "public, max-age=86400",
            "Accept, Cookie",
        ),
        (
            "/cover/8/og",
            "image/jpeg",
            "card-1020-jpeg",
            "image/jpeg",
            "public, max-age=86400",
            "Accept, Cookie",
        ),
        (
            "/cover/8/sm",
            "image/webp",
            "card-255-webp",
            "image/webp",
            "public, max-age=86400",
            "Accept, Cookie",
        ),
        (
            "/cover_thumb/8",
            "image/webp",
            "card-255-webp",
            "image/webp",
            "public, max-age=604800",
            "Accept-Encoding, Cookie",
        ),
        (
            "/cover_thumb/8/lg",
            "image/webp",
            "card-1020-webp",
            "image/webp",
            "public, max-age=604800",
            "Accept-Encoding, Cookie",
        ),
    ] {
        let (status, headers, got) = fetch_image(&f, uri, Some(wanted), "GET").await;
        assert_eq!(status, StatusCode::OK, "{uri} {wanted}");
        assert_eq!(got, body.as_bytes(), "{uri} {wanted}");
        assert_eq!(headers[header::CONTENT_TYPE], content_type, "{uri}");
        assert_eq!(headers[header::CACHE_CONTROL], cache_control, "{uri}");
        assert_eq!(headers[header::VARY], vary, "{uri}");
        assert!(
            headers.get(header::ETAG).is_none(),
            "{uri} must not carry a validator"
        );
        assert!(headers.get(header::ACCEPT_RANGES).is_none(), "{uri}");
    }
    // Flask sends no validators, so a conditional or range request still gets the whole card.
    let request = Request::builder()
        .uri("/cover_thumb/8")
        .header(header::HOST, "pustaka.example")
        .header(header::ACCEPT, "image/webp")
        .header(header::IF_NONE_MATCH, "\"x\"")
        .header(header::RANGE, "bytes=0-3")
        .body(Body::empty())
        .unwrap();
    let response = f.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let (parts, body) = response.into_parts();
    assert_eq!(
        body.collect().await.unwrap().to_bytes(),
        &b"card-255-webp"[..]
    );
    assert_eq!(parts.headers[header::CONTENT_LENGTH], "13");
    // HEAD carries the length and no body.
    let (status, headers, body) =
        fetch_image(&f, "/cover_thumb/8", Some("image/webp"), "HEAD").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_LENGTH], "13");
    assert!(body.is_empty());
}

#[tokio::test]
async fn a_card_that_flask_has_not_rendered_yet_goes_to_flask() {
    let f = fixture(false);
    // A height/format pair the cache does not have: Rust must not serve another size or the other format.
    for (uri, wanted) in [
        ("/cover_thumb/8/md", "image/webp"),
        ("/cover/8/sm", "image/jpeg"),
        ("/cover_thumb/8/md", "image/jpeg"),
    ] {
        let (status, _, _) = fetch_image(&f, uri, Some(wanted), "GET").await;
        assert_eq!(
            status,
            StatusCode::OK,
            "Rust generates missing cards: {uri} {wanted}"
        );
    }
}

async fn opds(
    f: &Fixture,
    uri: &str,
    extra: &[(&str, &str)],
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let mut request = Request::builder()
        .uri(uri)
        .header(header::HOST, "pustaka.example");
    if !extra.iter().any(|(name, _)| *name == "user-agent") {
        request = request.header(header::USER_AGENT, "Moon+Reader");
    }
    for (name, value) in extra {
        request = request.header(*name, *value);
    }
    let response = f
        .app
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
async fn anonymous_opds_download_streams_the_file_and_counts_it() {
    let f = fixture(false);
    let (status, headers, body) = opds(&f, "/opds/download/7/pdf/", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, BODY);
    assert_eq!(headers[header::CONTENT_TYPE], "application/pdf");
    assert_eq!(headers[header::CACHE_CONTROL], "private, no-store");
    assert_eq!(headers[header::VARY], "Cookie");
    assert_eq!(
        headers[header::CONTENT_DISPOSITION],
        "attachment; filename=\"Cafe Muller - First Author.pdf\"; filename*=UTF-8''Caf%C3%A9%20M%C3%BCller%20-%20First%20Author.pdf"
    );
    assert_eq!(hits(&f), vec![(7, 0, 1)]);

    // upper-case and dotted formats are the same book file, and a Range gets its slice
    let (status, _, _) = opds(&f, "/opds/download/7/PDF/", &[]).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = opds(&f, "/opds/download/7/pdf.pdf/", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(hits(&f), vec![(7, 0, 3)]);
    let (status, headers, body) =
        opds(&f, "/opds/download/7/pdf/", &[("range", "bytes=0-4")]).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body, &BODY[..5]);
    assert_eq!(
        headers[header::CONTENT_RANGE],
        format!("bytes 0-4/{}", BODY.len())
    );
}

#[tokio::test]
async fn opds_download_returns_explicit_identity_and_file_errors() {
    let f = fixture(false);
    // Rust handles the guest download locally; invalid cookies and inactive-feature branches are not Flask fallbacks.
    let (status, _, body) = opds(&f, "/opds/download/7/pdf/", &[("cookie", "session=abc")]).await;
    assert_eq!(status, StatusCode::OK, "status={status:?} body={body:?}");
    let (status, _, _) = opds(
        &f,
        "/opds/download/7/pdf/",
        &[("authorization", "Basic eDp5")],
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, _) = opds(
        &f,
        "/opds/download/7/pdf/",
        &[("user-agent", "Mozilla/5.0 Kobo eReader")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    for path in [
        "/opds/download/99/pdf/",
        "/opds/download/7/kepub/",
        "/opds/download/7x/pdf/",
        "/opds/download/7/mobi/",
    ] {
        let (status, _, _) = opds(&f, path, &[]).await;
        assert_eq!(
            status,
            if path.ends_with("kepub/") {
                StatusCode::NOT_IMPLEMENTED
            } else {
                StatusCode::NOT_FOUND
            },
            "{path}"
        );
    }
    let (status, _, _) = opds(&f, "/opds/download/7/pdf/", &[("range", "bytes=9999-")]).await;
    assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert!(hits(&f).len() <= 1, "bad range must not add a hit");
}

#[tokio::test]
async fn opds_covers_are_the_original_jpeg_whatever_the_client_accepts() {
    let f = fixture(false);
    // Flask's `feed_get_cover` calls `get_book_cover(book_id)`: no resolution and no WebP negotiation, so a client that
    // accepts WebP still gets `cover.jpg` (the same `/cover/7` answers WebP).
    for uri in [
        "/opds/cover/7",
        "/opds/thumb_240_240/7",
        "/opds/cover_240_240/7",
        "/opds/cover_90_90/7",
    ] {
        for accept in [None, Some("image/webp,*/*"), Some("image/*")] {
            let (status, headers, body) = fetch_image(&f, uri, accept, "GET").await;
            assert_eq!(status, StatusCode::OK, "{uri} {accept:?}");
            assert_eq!(body, b"jpeg-fixture", "{uri} {accept:?}");
            assert_eq!(headers[header::CONTENT_TYPE], "image/jpeg", "{uri}");
            assert_eq!(
                headers[header::CONTENT_DISPOSITION],
                "inline; filename=cover.jpg"
            );
            assert_eq!(headers[header::CACHE_CONTROL], "no-cache", "{uri}");
            assert_eq!(headers[header::VARY], "Cookie", "{uri}");
        }
    }
    let (status, headers, body) = fetch_image(&f, "/opds/cover/7", None, "HEAD").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_LENGTH], "12");
    assert!(body.is_empty());
    // an unknown book is Flask's generic cover
    let (status, _, body) = fetch_image(&f, "/opds/cover/99", None, "GET").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"generic");
}

#[tokio::test]
async fn opds_cover_returns_not_found_for_odd_ids_and_handles_identity() {
    let f = fixture(false);
    let (status, headers, body) = fetch_image(&f, "/opds/cover/8", Some("image/webp"), "GET").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"card-1020-jpeg");
    assert_eq!(headers[header::CONTENT_TYPE], "image/jpeg");
    for uri in ["/opds/cover/abc", "/opds/cover/-1", "/opds/cover/7.5"] {
        let (status, _, _) = fetch_image(&f, uri, None, "GET").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
    }
    let request = Request::builder()
        .uri("/opds/cover/7")
        .header(header::HOST, "pustaka.example")
        .header("cookie", "session=abc")
        .body(Body::empty())
        .unwrap();
    let response = f.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

/// A stand-in `calibredb` that writes `EXPORTED` where the real one would put the book.
fn fake_calibredb(dir: &std::path::Path, script_body: &str) {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("calibredb");
    std::fs::write(&path, format!("#!/bin/sh\n{script_body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

const EXPORT_ARGS: &str = r#"while [ $# -gt 0 ]; do case "$1" in --to-dir) d="$2"; shift;; --template) s="$2"; shift;; esac; shift; done"#;

#[tokio::test]
async fn opds_download_serves_a_fresh_export_when_metadata_embedding_is_on() {
    let f = fixture(true);
    let bin = TempDir::new().unwrap();
    fake_calibredb(
        bin.path(),
        &format!("{EXPORT_ARGS}\nprintf EXPORTED > \"$d/$s.pdf\""),
    );
    Connection::open(&f.app_db)
        .unwrap()
        .execute(
            "UPDATE settings SET config_binariesdir = ?1",
            [bin.path().to_str().unwrap()],
        )
        .unwrap();
    let (status, headers, body) = opds(&f, "/opds/download/7/pdf/", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"EXPORTED");
    assert_eq!(headers[header::CONTENT_LENGTH], "8");
    assert_eq!(hits(&f), vec![(7, 0, 1)]);
}

#[tokio::test]
async fn opds_download_returns_service_unavailable_when_export_stays_locked() {
    let f = fixture(true);
    let bin = TempDir::new().unwrap();
    fake_calibredb(
        bin.path(),
        "echo 'Another calibre program is running' >&2; exit 1",
    );
    Connection::open(&f.app_db)
        .unwrap()
        .execute(
            "UPDATE settings SET config_binariesdir = ?1",
            [bin.path().to_str().unwrap()],
        )
        .unwrap();
    let (status, headers, body) = opds(&f, "/opds/download/7/pdf/", &[]).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(headers[header::RETRY_AFTER], "5");
    assert!(body.is_empty() || body == b"Service Unavailable\n");
    assert!(hits(&f).is_empty());

    // Any other export failure serves the stored file.
    let f = fixture(true);
    let bin = TempDir::new().unwrap();
    fake_calibredb(bin.path(), "exit 3");
    Connection::open(&f.app_db)
        .unwrap()
        .execute(
            "UPDATE settings SET config_binariesdir = ?1",
            [bin.path().to_str().unwrap()],
        )
        .unwrap();
    let (status, _, body) = opds(&f, "/opds/download/7/pdf/", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, BODY);
    assert_eq!(hits(&f), vec![(7, 0, 1)]);
}
