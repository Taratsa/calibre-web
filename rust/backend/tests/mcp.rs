//! `/mcp`: JSON-RPC handshake, tools, visibility, cached text, Umami events and Prometheus counters.

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use http_body_util::BodyExt;
use rusqlite::Connection;
use serde_json::{Value, json};
use sha2::Digest;
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};
use taratsa_backend::{AppState, router};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tower::ServiceExt;

const GUEST_VIEW: i64 = 20553;

struct Fixture {
    dir: TempDir,
    app: axum::Router,
}

fn fixture() -> Fixture {
    fixture_with(|_| {})
}

fn fixture_with(configure: impl FnOnce(&mut AppState)) -> Fixture {
    let dir = TempDir::new().unwrap();
    let library = dir.path().join("library");
    std::fs::create_dir_all(library.join("Alpha (1)")).unwrap();
    std::fs::write(library.join("Alpha (1)/Alpha book.epub"), b"epub").unwrap();
    std::fs::write(library.join("Alpha (1)/Alpha book.pdf"), b"%PDF-1.4").unwrap();
    std::fs::create_dir_all(library.join("Beta (2)")).unwrap();
    std::fs::write(library.join("Beta (2)/Beta book.epub"), b"epub").unwrap();
    std::fs::create_dir_all(library.join("Gamma (3)")).unwrap();
    std::fs::write(library.join("Gamma (3)/Gamma essays.epub"), b"epub").unwrap();
    let meta = Connection::open(library.join("metadata.db")).unwrap();
    meta.execute_batch(
        r###"CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT, sort TEXT, path TEXT, uuid TEXT,
            timestamp TIMESTAMP, pubdate TIMESTAMP, series_index REAL, author_sort TEXT,
            last_modified TIMESTAMP, has_cover INTEGER);
         CREATE TABLE authors (id INTEGER PRIMARY KEY, name TEXT COLLATE NOCASE, sort TEXT COLLATE NOCASE);
         CREATE TABLE books_authors_link (id INTEGER PRIMARY KEY, book INTEGER, author INTEGER);
         CREATE TABLE tags (id INTEGER PRIMARY KEY, name TEXT COLLATE NOCASE);
         CREATE TABLE books_tags_link (id INTEGER PRIMARY KEY, book INTEGER, tag INTEGER);
         CREATE TABLE series (id INTEGER PRIMARY KEY, name TEXT COLLATE NOCASE, sort TEXT COLLATE NOCASE);
         CREATE TABLE books_series_link (id INTEGER PRIMARY KEY, book INTEGER, series INTEGER);
         CREATE TABLE publishers (id INTEGER PRIMARY KEY, name TEXT COLLATE NOCASE, sort TEXT COLLATE NOCASE);
         CREATE TABLE books_publishers_link (id INTEGER PRIMARY KEY, book INTEGER, publisher INTEGER);
         CREATE TABLE languages (id INTEGER PRIMARY KEY, lang_code TEXT);
         CREATE TABLE books_languages_link (id INTEGER PRIMARY KEY, book INTEGER, lang_code INTEGER);
         CREATE TABLE comments (id INTEGER PRIMARY KEY, book INTEGER, text TEXT);
         CREATE TABLE ratings (id INTEGER PRIMARY KEY, rating INTEGER);
         CREATE TABLE books_ratings_link (id INTEGER PRIMARY KEY, book INTEGER, rating INTEGER);
         CREATE TABLE data (id INTEGER PRIMARY KEY, book INTEGER, format TEXT, uncompressed_size INTEGER, name TEXT);
         CREATE TABLE custom_columns (id INTEGER PRIMARY KEY, label TEXT, datatype TEXT);
         INSERT INTO books VALUES
            (1, 'Alpha book', 'Alpha book', 'Alpha (1)', '11111111-1111-1111-1111-111111111111',
             '2026-01-02 00:00:00+00:00', '1920-05-01 00:00:00+00:00', 2.5, 'One, Author',
             '2026-01-02 10:00:00+00:00', 1),
            (2, 'Beta book', 'Beta book', 'Beta (2)', '22222222-2222-2222-2222-222222222222',
             '2026-01-03 00:00:00+00:00', '1930-01-01 00:00:00+00:00', 1.0, 'Two, Author',
             '2026-01-03 10:00:00+00:00', 0),
            (3, 'Gamma essays', 'Gamma essays', 'Gamma (3)', '33333333-3333-3333-3333-333333333333',
             '2026-01-01 00:00:00+00:00', '1940-01-01 00:00:00+00:00', 1.0, 'One, Author',
             '2026-01-01 10:00:00+00:00', 0);
         INSERT INTO authors VALUES (1, 'Author One', 'One, Author'), (2, 'Author Two', 'Two, Author');
         INSERT INTO books_authors_link (book, author) VALUES (1, 1), (2, 2), (3, 1);
         INSERT INTO tags VALUES (1, 'Sejarah');
         INSERT INTO books_tags_link (book, tag) VALUES (1, 1);
         INSERT INTO series VALUES (1, 'Seri Satu', 'Satu, Seri');
         INSERT INTO books_series_link (book, series) VALUES (1, 1);
         INSERT INTO publishers VALUES (1, 'Balai Pustaka', 'Pustaka, Balai');
         INSERT INTO books_publishers_link (book, publisher) VALUES (1, 1);
         INSERT INTO languages VALUES (1, 'ind'), (2, 'eng');
         INSERT INTO books_languages_link (book, lang_code) VALUES (1, 1), (2, 2);
         INSERT INTO comments (book, text) VALUES (1, '<p>Catatan <span style="color:red">penting</span> &amp; ampersand</p>');
         INSERT INTO ratings VALUES (1, 10), (2, 8);
         INSERT INTO books_ratings_link (book, rating) VALUES (1, 1), (2, 2), (3, 1);
         INSERT INTO data (book, format, uncompressed_size, name) VALUES
            (1, 'EPUB', 4, 'Alpha book'), (1, 'PDF', 8, 'Alpha book'),
            (2, 'EPUB', 5, 'Beta book'), (3, 'EPUB', 6, 'Gamma essays');"###,
    )
    .unwrap();

    let app_db = dir.path().join("app.db");
    let app = Connection::open(&app_db).unwrap();
    app.execute_batch(&format!(
        r###"CREATE TABLE settings (config_use_google_drive INTEGER, config_embed_metadata INTEGER,
            config_unicode_filename INTEGER, config_binariesdir TEXT, config_kepubifypath TEXT,
            config_calibre_dir TEXT, config_calibre_split INTEGER, config_calibre_split_dir TEXT,
            config_trustedhosts TEXT, config_calibre_web_title TEXT, config_anonbrowse INTEGER,
            config_restricted_column INTEGER, config_allow_reverse_proxy_header_login INTEGER,
            config_reverse_proxy_login_header_name TEXT, config_login_type INTEGER,
            config_remote_login INTEGER, mail_server TEXT, config_books_per_page INTEGER);
         CREATE TABLE user (id INTEGER PRIMARY KEY, name TEXT, role INTEGER, default_language TEXT,
            denied_tags TEXT, allowed_tags TEXT, sidebar_view INTEGER, locale TEXT);
         CREATE TABLE archived_book (id INTEGER PRIMARY KEY, user_id INTEGER, book_id INTEGER, is_archived INTEGER);
         CREATE TABLE thumbnail (id INTEGER PRIMARY KEY, entity_id INTEGER, type SMALLINT, resolution SMALLINT);
         CREATE TABLE flask_settings (id INTEGER PRIMARY KEY, flask_session_key BLOB);
         INSERT INTO flask_settings VALUES (1, x'00');
         INSERT INTO settings VALUES (0, 0, 0, '', '', '{library}', 0, '', 'example', 'Pustaka', 1, 0, 0, '', 0, 0, '', 2);
         INSERT INTO user VALUES (1, 'Guest', 32, 'all', '', '', {GUEST_VIEW}, 'en');"###,
        library = library.to_str().unwrap()
    ))
    .unwrap();

    let mut state = Arc::new(AppState::new(app_db, 1));
    {
        let state_mut = Arc::get_mut(&mut state).unwrap();
        state_mut.umami_url = None;
        state_mut.luxir = None;
        state_mut.assets_directory = dir.path().join("assets");
        state_mut.cache_directory = dir.path().join("cache");
        state_mut.ocr_cache_directory = dir.path().join("ocr");
        configure(state_mut);
    }
    Fixture {
        dir,
        app: router(state),
    }
}

async fn post(
    f: &Fixture,
    body: &Value,
    session: Option<&str>,
    headers: &[(&str, &str)],
) -> (StatusCode, HeaderMap, String) {
    let mut request = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::HOST, "pustaka.example")
        .header("x-forwarded-proto", "https")
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(session) = session {
        request = request.header("mcp-session-id", session);
    }
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = f
        .app
        .clone()
        .oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let (parts, body) = response.into_parts();
    (
        parts.status,
        parts.headers,
        String::from_utf8_lossy(&body.collect().await.unwrap().to_bytes()).into_owned(),
    )
}

async fn initialize(f: &Fixture) -> String {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "mcp-test", "version": "1.0"}
        }
    });
    let (status, headers, body) = post(f, &body, None, &[]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let response: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(response["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(response["result"]["serverInfo"]["name"], "pustaka");
    assert_eq!(
        response["result"]["capabilities"]["tools"]["listChanged"],
        false
    );
    headers
        .get("mcp-session-id")
        .and_then(|value| value.to_str().ok())
        .expect("session header")
        .to_owned()
}

async fn tool_call(
    f: &Fixture,
    session: &str,
    name: &str,
    arguments: Value,
) -> (StatusCode, Value) {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {"name": name, "arguments": arguments}
    });
    let (status, _, text) = post(f, &body, Some(session), &[]).await;
    let response: Value = serde_json::from_str(&text).unwrap();
    (status, response)
}

fn tool_data(response: &Value) -> Value {
    let data = response["result"]["structuredContent"].clone();
    assert!(!data.is_null(), "tool call failed: {response}");
    data
}

fn cache_file_for_book_one(f: &Fixture, markdown_html: &str) -> String {
    let file = f.dir.path().join("library/Alpha (1)/Alpha book.epub");
    let metadata = std::fs::metadata(&file).unwrap();
    let mtime_ns = metadata
        .modified()
        .unwrap()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fingerprint = format!(
        "{{\"book_id\":1,\"extract_version\":5,\"format\":\"EPUB\",\"mtime_ns\":{mtime_ns},\"name\":\"Alpha book\",\"size\":4,\"version\":6}}"
    );
    let digest = sha2::Sha256::digest(fingerprint.as_bytes());
    let name = format!("1-{}.json", hex::encode(digest));
    let cache = f.dir.path().join("ocr");
    std::fs::create_dir_all(&cache).unwrap();
    let body = json!({
        "result": {
            "status": "ready",
            "markdown_html": markdown_html,
            "page_count": 1,
            "pages_routed_to_ocr": 0,
            "processing_time_ms": 0
        }
    });
    std::fs::write(cache.join(&name), body.to_string()).unwrap();
    name
}

#[tokio::test]
async fn handshake_lists_tools_and_rejects_other_methods() {
    let f = fixture();
    let response = f
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/mcp")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(response.headers()[header::ALLOW], "POST, OPTIONS");
    assert_eq!(
        response.headers()[header::CACHE_CONTROL],
        "private, no-store"
    );

    let session = initialize(&f).await;

    let notification = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    let (status, _, body) = post(&f, &notification, Some(&session), &[]).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert!(body.is_empty());

    let list = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"});
    let (status, _, body) = post(&f, &list, Some(&session), &[]).await;
    assert_eq!(status, StatusCode::OK);
    let response: Value = serde_json::from_str(&body).unwrap();
    let tools = response["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert_eq!(
        names,
        [
            "search_catalog",
            "search_book_text",
            "get_book",
            "get_book_text",
            "list_sections"
        ]
    );
    assert!(
        tools
            .iter()
            .all(|tool| tool["annotations"]["readOnlyHint"] == true)
    );

    let bad = json!({"jsonrpc": "2.0", "id": 3, "method": "bogus"});
    let (status, _, body) = post(&f, &bad, Some(&session), &[]).await;
    assert_eq!(status, StatusCode::OK);
    let response: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(response["error"]["code"], -32601);

    let bad_tool = json!({
        "jsonrpc": "2.0", "id": 4, "method": "tools/call",
        "params": {"name": "drop_database", "arguments": {}}
    });
    let (_, _, body) = post(&f, &bad_tool, Some(&session), &[]).await;
    let response: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(response["error"]["code"], -32602);
}

#[tokio::test]
async fn catalog_search_get_book_and_sections_serve_public_data() {
    let f = fixture();
    let session = initialize(&f).await;

    let (status, response) = tool_call(
        &f,
        &session,
        "search_catalog",
        json!({"query": "book", "author": "One"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let data = tool_data(&response);
    assert_eq!(data["total"], 1);
    assert_eq!(data["books"][0]["id"], 1);
    assert_eq!(data["books"][0]["title"], "Alpha book");
    assert_eq!(data["books"][0]["authors"][0], "Author One");
    assert_eq!(data["books"][0]["tags"][0], "Sejarah");
    assert_eq!(data["books"][0]["published"], "1920-05-01");
    assert_eq!(data["books"][0]["url"], "https://pustaka.example/book/1/");

    let (_, response) = tool_call(
        &f,
        &session,
        "search_catalog",
        json!({"query": "sejarah", "sort": "title"}),
    )
    .await;
    assert_eq!(tool_data(&response)["total"], 1);

    let (_, response) = tool_call(
        &f,
        &session,
        "search_catalog",
        json!({"query": "\"Alpha book\" -Beta"}),
    )
    .await;
    assert_eq!(tool_data(&response)["total"], 1);

    let (_, response) = tool_call(
        &f,
        &session,
        "search_catalog",
        json!({"query": "book", "language": "eng"}),
    )
    .await;
    assert_eq!(tool_data(&response)["total"], 1);
    assert_eq!(tool_data(&response)["books"][0]["id"], 2);

    let (_, response) = tool_call(
        &f,
        &session,
        "search_catalog",
        json!({"query": "book", "format": "pdf", "year_from": 1900, "year_to": 1925}),
    )
    .await;
    assert_eq!(tool_data(&response)["total"], 1);
    assert_eq!(tool_data(&response)["books"][0]["id"], 1);

    let (_, response) = tool_call(&f, &session, "get_book", json!({"book_id": 1})).await;
    let data = tool_data(&response);
    assert_eq!(data["title"], "Alpha book");
    assert_eq!(data["description"], "Catatan penting & ampersand");
    assert_eq!(data["formats"][0]["format"], "epub");
    assert_eq!(
        data["formats"][0]["reader_url"],
        "https://pustaka.example/read/1/ocr/epub/"
    );

    let (_, response) = tool_call(&f, &session, "get_book", json!({"book_id": 999})).await;
    assert_eq!(response["result"]["isError"], true);

    let (_, response) = tool_call(&f, &session, "list_sections", json!({})).await;
    let sections = tool_data(&response)["sections"].as_array().unwrap().clone();
    assert!(
        sections
            .iter()
            .any(|section| section["path"] == "/opds/" || section["path"] == "/search/")
    );
    assert!(sections.iter().all(|section| {
        section["url"]
            .as_str()
            .unwrap()
            .starts_with("https://pustaka.example/")
    }));
}

#[tokio::test]
async fn cached_text_is_paged_and_absent_text_is_a_tool_error() {
    let f = fixture();
    let session = initialize(&f).await;

    let (_, response) = tool_call(
        &f,
        &session,
        "get_book_text",
        json!({"book_id": 1, "format": "epub"}),
    )
    .await;
    assert_eq!(response["result"]["isError"], true);

    cache_file_for_book_one(
        &f,
        "<p>Halo <b>dunia</b></p><p>Baris dua adalah teks panjang</p>",
    );
    let (_, response) = tool_call(
        &f,
        &session,
        "get_book_text",
        json!({"book_id": 1, "format": "epub", "offset": 0, "max_chars": 10}),
    )
    .await;
    let data = tool_data(&response);
    assert_eq!(data["text"], "Halo dunia");
    assert_eq!(data["next_offset"], 10);
    assert_eq!(data["format"], "epub");
    assert_eq!(data["url"], "https://pustaka.example/book/1/");

    let (_, response) = tool_call(
        &f,
        &session,
        "get_book_text",
        json!({"book_id": 1, "format": "epub", "offset": 10, "max_chars": 100}),
    )
    .await;
    let data = tool_data(&response);
    assert!(data["text"].as_str().unwrap().contains("Baris dua"));
    assert!(data["next_offset"].is_null());
}

#[tokio::test]
async fn guest_visibility_filters_catalog_and_books() {
    let f = fixture();
    let app_db = f.dir.path().join("app.db");
    Connection::open(&app_db)
        .unwrap()
        .execute("UPDATE user SET default_language = 'ind'", [])
        .unwrap();
    let session = initialize(&f).await;
    let (_, response) = tool_call(&f, &session, "search_catalog", json!({"query": "book"})).await;
    let data = tool_data(&response);
    assert_eq!(data["total"], 1);
    assert_eq!(data["books"][0]["id"], 1);
    let (_, response) = tool_call(&f, &session, "get_book", json!({"book_id": 2})).await;
    assert_eq!(response["result"]["isError"], true);
}

async fn read_http_request(stream: &mut TcpStream) -> (String, Vec<u8>) {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end;
    loop {
        let read = stream.read(&mut chunk).await.unwrap();
        assert!(read > 0, "connection closed before headers");
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            header_end = position + 4;
            break;
        }
    }
    let headers = String::from_utf8_lossy(&buffer[..header_end - 4]).into_owned();
    let content_length = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.eq_ignore_ascii_case("content-length") {
                value.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);
    while buffer.len() < header_end + content_length {
        let read = stream.read(&mut chunk).await.unwrap();
        assert!(read > 0, "connection closed before body");
        buffer.extend_from_slice(&chunk[..read]);
    }
    (
        headers,
        buffer[header_end..header_end + content_length].to_vec(),
    )
}

async fn http_json_response(stream: &mut TcpStream, value: &Value) {
    let body = value.to_string();
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await.unwrap();
}

#[tokio::test]
async fn fulltext_search_reads_luxir_and_respects_visibility() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_server = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let seen = seen_server.clone();
            tokio::spawn(async move {
                let (headers, body) = read_http_request(&mut socket).await;
                let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                seen.lock().unwrap().push(format!("{headers}\n{}", request));
                let value = if request.get("limit") == Some(&json!(0))
                    || request.pointer("/ops/books").is_some()
                {
                    json!({"found": 2, "ops": {"books": {"buckets": [
                        {"val": 1, "count": 1}, {"val": 2, "count": 1}
                    ]}}})
                } else {
                    json!({"found": 2, "docs": [
                        {"book": 1, "fmt": 0, "seq": 2, "last": 4, "_score_": 1.0,
                         "body": "Halo dunia dan isi lain",
                         "_highlight_": {"body": ["Halo [dunia] dan isi lain"]}},
                        {"book": 2, "fmt": 1, "seq": 1, "last": 2, "_score_": 0.5,
                         "body": "Beta dunia"}
                    ]})
                };
                http_json_response(&mut socket, &value).await;
            });
        }
    });
    let luxir_url = format!("http://{address}");
    let f = fixture_with(move |state| {
        state.luxir = taratsa_backend::luxir::Luxir::for_base(&luxir_url, None);
    });
    let session = initialize(&f).await;
    let (_, response) =
        tool_call(&f, &session, "search_book_text", json!({"query": "dunia"})).await;
    let data = tool_data(&response);
    assert_eq!(data["total"], 2);
    assert_eq!(data["expression"], "dunia");
    assert_eq!(data["fuzzy"], false);
    let hits = data["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0]["title"], "Alpha book");
    assert_eq!(hits[0]["format"], "epub");
    assert_eq!(hits[0]["snippet"], "Halo [dunia] dan isi lain");
    assert_eq!(hits[0]["progress"], 50);
    assert_eq!(hits[1]["format"], "pdf");
    let queries = seen.lock().unwrap().clone();
    assert!(queries.iter().any(|query| {
        query.contains("/collections/text_chunks/_search")
            && query.contains("\"q\":\"dunia\"")
            && query.contains("\"collapse\":\"book\"")
    }));

    // A guest restricted to Indonesian only sees book 1, even though Luxir returns both books.
    Connection::open(f.dir.path().join("app.db"))
        .unwrap()
        .execute("UPDATE user SET default_language = 'ind'", [])
        .unwrap();
    let (_, response) =
        tool_call(&f, &session, "search_book_text", json!({"query": "dunia"})).await;
    let data = tool_data(&response);
    assert_eq!(data["total"], 1);
    let hits = data["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["book_id"], 1);
}

#[tokio::test]
async fn tool_calls_send_one_umami_event_and_count_in_metrics() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let (_, body) = read_http_request(&mut socket).await;
        let _ = sender.send(String::from_utf8_lossy(&body).into_owned());
        http_json_response(&mut socket, &json!({"ok": true})).await;
    });
    let umami_url = format!("http://{address}/api/send");
    let f = fixture_with(move |state| {
        state.umami_url = Some(umami_url);
    });
    let session = initialize(&f).await;
    let (_, response) = tool_call(&f, &session, "list_sections", json!({})).await;
    assert_eq!(response["result"]["isError"], false);
    let body = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .expect("Umami request timed out")
        .expect("Umami request body");
    let payload: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(payload["type"], "event");
    assert_eq!(payload["payload"]["name"], "mcp-tool");
    assert_eq!(payload["payload"]["url"], "/mcp");
    assert_eq!(
        payload["payload"]["website"],
        "0b57aeb6-d996-4d88-89fc-59ada511cd9c"
    );
    assert_eq!(payload["payload"]["data"]["tool"], "list_sections");
    assert_eq!(payload["payload"]["data"]["status"], "ok");
    assert_eq!(payload["payload"]["data"]["client"], "mcp-test");
    assert_eq!(payload["payload"]["data"]["client_version"], "1.0");

    let response = f
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&response.into_body().collect().await.unwrap().to_bytes())
        .into_owned();
    assert!(
        text.contains("taratsa_mcp_tool_calls_total{status=\"ok\",tool=\"list_sections\"}"),
        "{text}"
    );
}
