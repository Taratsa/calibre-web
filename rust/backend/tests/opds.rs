//! The OPDS feeds through the router: Atom shapes, the guest gate, content negotiation for OPDS 2.0 and search.
//! Everything that needs an identity (or is not ported) must reach Flask, which the closed proxy port shows as 502.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use rusqlite::Connection;
use std::sync::Arc;
use taratsa_backend::{AppState, router};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tower::ServiceExt;

const GUEST_VIEW: i64 = 20553; // recent, author, category, publisher, format
const RATED_VIEW: i64 = GUEST_VIEW | 128; // plus best rated

struct Fixture {
    _dir: TempDir,
    app: axum::Router,
}

/// Three books (1 "Alpha book" by Author One, 2 "Beta book" by Author Two, 3 "Gamma essays" by Author One), one tag,
/// one series, two languages and one comment; `config_books_per_page` 2 so pagination is visible.
fn fixture() -> Fixture {
    fixture_with_view(GUEST_VIEW)
}

/// Ratings: books 1 and 3 hold 10 (five stars), book 2 holds 8 (four stars), so `/opds/rated` lists 1 then 3.
fn fixture_with_view(guest_view: i64) -> Fixture {
    fixture_full(guest_view, None)
}

fn fixture_with_umami(umami_url: String) -> Fixture {
    fixture_full(GUEST_VIEW, Some(umami_url))
}

fn fixture_full(guest_view: i64, umami_url: Option<String>) -> Fixture {
    let dir = TempDir::new().unwrap();
    let library = dir.path().join("library");
    std::fs::create_dir_all(library.join("Alpha (1)")).unwrap();
    std::fs::write(library.join("Alpha (1)/Alpha book.epub"), b"epub").unwrap();
    std::fs::write(library.join("Alpha (1)/Alpha book.pdf"), b"%PDF-1.4").unwrap();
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
         INSERT INTO comments (book, text) VALUES (1, '<p>Catatan <span style=\"color:red\">penting</span> &amp; ampersand</p>');
         INSERT INTO ratings VALUES (1, 10), (2, 8);
         INSERT INTO books_ratings_link (book, rating) VALUES (1, 1), (2, 2), (3, 1);
         INSERT INTO data (book, format, uncompressed_size, name) VALUES
            (1, 'EPUB', 4, 'Alpha book'), (1, 'PDF', 8, 'Alpha book'),
            (2, 'EPUB', 5, 'Beta book'), (3, 'EPUB', 6, 'Gamma essays');"###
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
         CREATE TABLE shelf (id INTEGER PRIMARY KEY, name TEXT, is_public INTEGER, user_id INTEGER);
         CREATE TABLE book_shelf_link (id INTEGER PRIMARY KEY, book_id INTEGER, shelf INTEGER, "order" INTEGER);
         INSERT INTO shelf VALUES (1, 'Public Shelf', 1, 1), (2, 'Private Shelf', 0, 1);
         INSERT INTO book_shelf_link VALUES (1, 1, 1, 1), (2, 3, 1, 2);
         CREATE TABLE downloads (id INTEGER PRIMARY KEY, book_id INTEGER, user_id INTEGER, hit_count INTEGER,
             last_hit DATETIME);
         INSERT INTO downloads VALUES
            (1, 1, 1, 5, '2026-01-03 00:00:00'),
            (2, 2, 1, 3, '2026-01-03 00:00:00'),
            (3, 99, 1, 1, '2026-01-03 00:00:00');
         INSERT INTO flask_settings VALUES (1, x'00');
         INSERT INTO settings VALUES (0, 0, 0, '', '', '{library}', 0, '', 'example', 'Pustaka', 1, 0, 0, '', 0, 0, '', 2);
         INSERT INTO user VALUES (1, 'Guest', 32, 'all', '', '', {guest_view}, 'en');"###,
        library = library.to_str().unwrap()
    )).unwrap();

    let mut state = Arc::new(AppState::new(app_db, 1));
    {
        let state = Arc::get_mut(&mut state).unwrap();
        state.umami_url = umami_url;
        state.luxir = None;
        state.assets_directory = dir.path().join("assets");
        state.cache_directory = dir.path().join("cache");
        state.ocr_cache_directory = dir.path().join("ocr");
    }
    Fixture {
        app: router(state),
        _dir: dir,
    }
}

fn tracing_once() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = tracing_subscriber::fmt()
            .with_env_filter("taratsa_backend=debug")
            .with_test_writer()
            .try_init();
    });
}

async fn get(
    f: &Fixture,
    uri: &str,
    headers: &[(&str, &str)],
) -> (StatusCode, axum::http::HeaderMap, String) {
    tracing_once();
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
    (
        parts.status,
        parts.headers,
        String::from_utf8_lossy(&body.collect().await.unwrap().to_bytes()).into_owned(),
    )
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

#[tokio::test]
async fn opds_feeds_send_umami_events_without_search_terms() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let sender = sender.clone();
            tokio::spawn(async move {
                let (_, body) = read_http_request(&mut socket).await;
                let _ = sender.send(String::from_utf8_lossy(&body).into_owned());
                let response = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    let f = fixture_with_umami(format!("http://{address}/api/send"));

    let (status, _, _) = get(&f, "/opds/search/Beta", &[]).await;
    assert_eq!(status, StatusCode::OK);
    let body = tokio::time::timeout(std::time::Duration::from_secs(2), receiver.recv())
        .await
        .expect("OPDS Umami event timed out")
        .expect("OPDS Umami event body");
    assert!(!body.contains("Beta"), "search term leaked: {body}");
    let payload: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(payload["type"], "event");
    assert_eq!(payload["payload"]["name"], "opds-feed");
    assert_eq!(payload["payload"]["url"], "/opds/search");
    assert_eq!(payload["payload"]["data"]["feed"], "search");
    assert_eq!(payload["payload"]["data"]["format"], "atom");
    assert_eq!(payload["payload"]["data"]["entries"], "1");

    let (status, _, _) = get(
        &f,
        "/opds/new",
        &[(
            "accept",
            "application/opds+json;q=1.0, application/atom+xml;q=0.5",
        )],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body = tokio::time::timeout(std::time::Duration::from_secs(2), receiver.recv())
        .await
        .expect("OPDS Umami event timed out")
        .expect("OPDS Umami event body");
    let payload: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(payload["payload"]["name"], "opds-feed");
    assert_eq!(payload["payload"]["url"], "/opds/new");
    assert_eq!(payload["payload"]["data"]["feed"], "new");
    assert_eq!(payload["payload"]["data"]["format"], "opds2");
}

#[tokio::test]
async fn guest_atom_feeds_follow_the_flask_templates() {
    let f = fixture();
    let (status, headers, body) = get(&f, "/opds", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers[header::CONTENT_TYPE],
        "application/atom+xml; charset=utf-8"
    );
    assert_eq!(headers[header::VARY], "Cookie");
    for piece in [
        "<id>urn:uuid:2853dacf-ed79-42f5-8e8a-a7bb3d1ae6a2</id>",
        "  <link rel=\"self\" href=\"/opds\" type=\"application/atom+xml;profile=opds-catalog;kind=navigation\"/>",
        "<title>Alphabetical Books</title>",
        "<title>Recently added Books</title>",
        "<title>Authors</title>",
        "<title>File formats</title>",
        "<title>Shelves</title>",
        "<content type=\"text\">Books organized in shelves</content>",
        "</feed>",
    ] {
        assert!(body.contains(piece), "root feed misses {piece:?}");
    }
    assert!(!body.contains("<title>Hot Books</title>"));

    // newest first, one page of two
    let (status, _, body) = get(&f, "/opds/new", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("    <title>Beta book</title>"),
        "{}",
        &body[..400]
    );
    assert!(body.contains("    <title>Alpha book</title>"));
    assert!(!body.contains("<title>Gamma essays</title>"));
    assert!(body.contains(
        "  <link rel=\"next\"\n        title=\"Next\"\n        href=\"/opds/new?offset=2\""
    ));
    assert!(!body.contains("rel=\"previous\""));

    let (status, _, body) = get(&f, "/opds/new?offset=2", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("    <title>Gamma essays</title>"));
    assert!(
        body.contains("href=\"/opds/new?offset=0\""),
        "previous link"
    );

    // the entry body: uuid id, Dublin Core language, BISAC category, series, comment, acquisition links
    let (status, _, body) = get(&f, "/opds/books/letter/A", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("<title>Alpha book</title>"));
    for piece in [
        "<id>urn:uuid:11111111-1111-1111-1111-111111111111</id>",
        "<updated>2026-01-02T10:00:00+00:00</updated>",
        "<name>Author One</name>",
        "<dc:publisher>Balai Pustaka</dc:publisher>",
        "<dcterms:issued>1920-05-01T00:00:00+00:00</dcterms:issued>",
        "<dcterms:language>ind</dcterms:language>",
        "term=\"Sejarah\"",
        "TAGS: Sejarah<br/>",
        "SERIES: Seri Satu [2.50]<br/>",
        "        Catatan penting &amp; ampersand",
        "href=\"/opds/cover/1\" rel=\"http://opds-spec.org/image\"",
        "length=\"4\" title=\"EPUB\" mtime=\"2026-01-02T10:00:00+00:00\" type=\"application/epub+zip\"",
        "length=\"8\" title=\"PDF\" mtime=\"2026-01-02T10:00:00+00:00\" type=\"application/pdf\"",
    ] {
        assert!(body.contains(piece), "entry misses {piece:?}");
    }
    // the letter feed for B only holds the one book whose sort starts with it
    let (status, _, body) = get(&f, "/opds/books/letter/B", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("<title>Beta book</title>"));
    assert!(!body.contains("<title>Alpha book</title>"));

    // an author's books, and an unknown id (Flask answers an empty feed, 200)
    let (status, _, body) = get(&f, "/opds/author/1", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("<title>Alpha book</title>") && body.contains("<title>Gamma essays</title>")
    );
    assert!(!body.contains("<title>Beta book</title>"));
    let (status, _, body) = get(&f, "/opds/author/99", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("</feed>") && !body.contains("<entry>"));

    // element indexes: the "All" element first on page 1, letters of the SORT names linked to their letter feed
    let (status, _, body) = get(&f, "/opds/author", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("<title>All</title>"));
    assert!(
        body.contains("<title>O</title>") && body.contains("href=\"/opds/author/letter/O\""),
        "{body}"
    );
    let (status, _, body) = get(&f, "/opds/author/letter/O", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("<title>Author One</title>"));
    assert!(!body.contains("<title>Author Two</title>"));
    let (status, _, body) = get(&f, "/opds/formats", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("<title>EPUB</title>") && body.contains("<title>PDF</title>"));
    let (status, _, body) = get(&f, "/opds/osd", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("<Url type=\"application/atom+xml;profile=opds-catalog;kind=acquisition\"\n        template=\"/opds/search/{searchTerms}\"/>")
    );
}

#[tokio::test]
async fn legacy_html_descriptions_are_plaintext_in_atom_and_opds_json() {
    let f = fixture();
    let (status, _, atom) = get(&f, "/opds/books/letter/A", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(atom.contains("Catatan penting &amp; ampersand"));
    assert!(!atom.contains("<span style"));

    let accept = [(
        "accept",
        "application/opds+json;q=1.0, application/atom+xml;q=0.9",
    )];
    let (status, _, json) = get(&f, "/opds/books/letter/A", &accept).await;
    assert_eq!(status, StatusCode::OK);
    let feed: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(
        feed["publications"][0]["metadata"]["description"],
        "Catatan penting & ampersand"
    );
}
#[tokio::test]
async fn public_shelf_feeds_are_read_only_and_private_shelves_are_empty() {
    let f = fixture();
    let (status, _, body) = get(&f, "/opds/shelfindex", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Public Shelf (Public)"));
    assert!(body.contains("/opds/shelf/1"));
    let (status, _, body) = get(&f, "/opds/shelf/1", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Alpha book"));
    assert!(body.contains("Gamma essays"));
    let (status, _, body) = get(&f, "/opds/shelf/2", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body.contains("<entry>"));
    let (status, _, body) = get(&f, "/opds/shelf/999", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body.contains("<entry>"));
}

#[tokio::test]
async fn identity_falls_back_to_anonymous_or_explicit_basic_errors() {
    let f = fixture();
    let (status, _, _) = get(&f, "/opds/new", &[("cookie", "session=abc")]).await;
    assert_eq!(status, StatusCode::OK);
    let (status, headers, _) = get(&f, "/opds/new", &[("authorization", "Basic eDp5")]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        headers[header::WWW_AUTHENTICATE],
        "Basic realm=\"Calibre-Web\""
    );

    // Sidebar bits are checked for the resolved anonymous identity.
    for path in ["/opds/hot", "/opds/discover"] {
        let (status, _, _) = get(&f, path, &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
    let f = fixture_with_view(GUEST_VIEW | 16 | 32);
    for path in ["/opds/hot", "/opds/discover"] {
        let (status, _, _) = get(&f, path, &[("cookie", "session=abc")]).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        let (status, _, _) = get(&f, path, &[("authorization", "Basic eDp5")]).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
    }
    for path in ["/opds/shelfindex", "/opds/shelf/1"] {
        let (status, _, _) = get(&f, path, &[("cookie", "session=abc")]).await;
        assert_eq!(status, StatusCode::OK, "{path}");
    }
    for path in ["/opds/language", "/opds/ratings"] {
        let (status, _, _) = get(&f, path, &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
    // An odd offset Flask would fail to convert, and a POST is an explicit plain response.
    let (status, _, _) = get(&f, "/opds/new?offset=abc", &[]).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let request = Request::builder()
        .method("PUT")
        .uri("/opds/new")
        .header(header::HOST, "pustaka.example")
        .body(Body::empty())
        .unwrap();
    let response = f.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn hot_feed_orders_downloads_omits_stale_rows_without_cleanup_and_discover_is_nonempty() {
    let f = fixture_with_view(GUEST_VIEW | 16 | 32);
    let (status, _, body) = get(&f, "/opds/hot", &[]).await;
    assert_eq!(status, StatusCode::OK);
    let alpha = body.find("    <title>Alpha book</title>").expect("alpha");
    let beta = body.find("    <title>Beta book</title>").expect("beta");
    assert!(alpha < beta, "download count order");
    assert!(!body.contains("Gamma essays"));

    // The stale id occupies its ranked slot but is omitted from the rendered page; Rust must not delete it.
    let (status, _, body) = get(&f, "/opds/hot?offset=2", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body.contains("<entry>"));
    let db = Connection::open(f._dir.path().join("app.db")).unwrap();
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM downloads", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        3
    );

    let (status, _, body) = get(&f, "/opds/discover", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("<entry>"),
        "discover should return a visible book"
    );
}

#[tokio::test]
async fn anonymous_stats_are_not_identity_gated() {
    let f = fixture();
    let (status, headers, body) = get(&f, "/opds/stats", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "application/json");
    assert_eq!(headers[header::VARY], "Cookie");
    assert_eq!(
        body,
        "{\"authors\":2,\"books\":3,\"categories\":1,\"series\":1}\n"
    );
    let (status, _, _) = get(&f, "/opds/stats", &[("cookie", "session=abc")]).await;
    assert_eq!(status, StatusCode::OK);
    let (status, headers, _) = get(&f, "/opds/stats", &[("authorization", "Basic eDp5")]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        headers[header::WWW_AUTHENTICATE],
        "Basic realm=\"Calibre-Web\""
    );
}

#[tokio::test]
async fn opds_json_is_the_negotiated_format() {
    let f = fixture();
    let json_accept = [(
        "accept",
        "application/opds+json;q=1.0, application/atom+xml;q=0.9",
    )];
    let (status, headers, body) = get(&f, "/opds/new", &json_accept).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "application/opds+json");
    let doc: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(doc["metadata"]["title"], "Pustaka");
    assert_eq!(doc["metadata"]["itemsPerPage"], 2);
    let publications = doc["publications"].as_array().unwrap();
    assert_eq!(publications.len(), 2);
    let first = &publications[0];
    assert_eq!(first["metadata"]["title"], "Beta book");
    assert_eq!(first["metadata"]["@type"], "http://schema.org/Book");
    assert_eq!(
        first["metadata"]["identifier"],
        "urn:uuid:22222222-2222-2222-2222-222222222222"
    );
    assert_eq!(first["metadata"]["author"]["name"], "Author Two");
    assert_eq!(first["metadata"]["language"], "en");
    assert_eq!(first["metadata"]["modified"], "2026-01-03T10:00:00Z");
    assert_eq!(
        first["images"][0]["href"],
        "http://pustaka.example/opds/cover/2"
    );
    let links = doc["links"].as_array().unwrap();
    assert!(links.iter().any(|link| link["rel"] == "self"));
    assert!(
        links.iter().any(|link| link["rel"] == "next"
            && link["href"] == "http://pustaka.example/opds/new?offset=2")
    );

    // a root feed is navigation, and the same URL without the preference stays Atom
    let (status, headers, body) = get(&f, "/opds", &json_accept).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "application/opds+json");
    let doc: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(doc["navigation"].as_array().unwrap().len() >= 4);
    let (_, headers, _) = get(&f, "/opds", &[("accept", "*/*")]).await;
    assert_eq!(
        headers[header::CONTENT_TYPE],
        "application/atom+xml; charset=utf-8"
    );
    // the OpenSearch description has no 2.0 form, so it stays XML
    let (status, headers, _) = get(&f, "/opds/osd", &json_accept).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers[header::CONTENT_TYPE],
        "application/atom+xml; charset=utf-8"
    );
}

#[tokio::test]
async fn search_redirects_and_matches_like_flask() {
    let f = fixture();
    let (status, headers, _) = get(&f, "/opds/search?query=Beta&offset=2", &[]).await;
    assert_eq!(status, StatusCode::FOUND);
    assert_eq!(headers[header::LOCATION], "/opds/search/Beta?offset=2");
    let (status, headers, _) = get(&f, "/opds/search?query=aku%20buku", &[]).await;
    assert_eq!(status, StatusCode::FOUND);
    assert_eq!(
        headers[header::LOCATION],
        "/opds/search/aku%20buku?offset=0"
    );

    // title, a tag (Sejarah on book 1) and an author word all match; "/opds/search/" is Flask's 404
    for (path, expected) in [
        ("/opds/search/Beta", "Beta book"),
        ("/opds/search/sejarah", "Alpha book"),
        ("/opds/search/One", "Alpha book"),
    ] {
        let (status, _, body) = get(&f, path, &[]).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert!(body.contains(expected), "{path} misses {expected}");
    }
    let (status, _, body) = get(&f, "/opds/search/zzzxqj", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body.contains("<entry>"), "no hit is an empty feed");
    let (status, _, _) = get(&f, "/opds/search/", &[]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // a search link in the feed carries the term through the pagination base
    let (status, _, body) = get(&f, "/opds/search/a?offset=0", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("href=\"/opds/search/a?offset=0\""),
        "{}",
        &body[..600]
    );
}

#[tokio::test]
async fn search_builds_and_refreshes_the_trigram_index_itself() {
    let f = fixture();
    let app_db = f._dir.path().join("app.db");
    let metadata_db = f._dir.path().join("library/metadata.db");
    let index = |sql: &str| -> String {
        Connection::open(&app_db)
            .unwrap()
            .query_row(sql, [], |row| row.get::<_, String>(0))
            .unwrap_or_else(|error| format!("error: {error}"))
    };
    assert!(index("SELECT fingerprint FROM books_fts_meta").starts_with("error"));

    // the first eligible search builds the index (Flask's `_rebuild_fts_index` schema and fingerprint) and uses it
    let (status, _, body) = get(&f, "/opds/search/Beta", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Beta book"));
    assert_eq!(
        index("SELECT fingerprint FROM books_fts_meta WHERE id = 1"),
        "3|2026-01-03 10:00:00+00:00"
    );
    assert_eq!(
        index("SELECT sql FROM sqlite_master WHERE name = 'books_fts'"),
        "CREATE VIRTUAL TABLE books_fts USING fts5(title, authors, tags, series, publisher, tokenize='trigram')"
    );
    assert_eq!(index("SELECT group_concat(rowid) FROM books_fts"), "1,2,3");

    // a catalogue change makes the fingerprint stale: the next search rebuilds instead of handing off to Flask
    Connection::open(&metadata_db)
        .unwrap()
        .execute_batch(
            "INSERT INTO books VALUES (4, 'Delta kitab', 'Delta kitab', 'Delta (4)',
                '44444444-4444-4444-4444-444444444444', '2026-01-04 00:00:00+00:00', '1950-01-01 00:00:00+00:00',
                1.0, 'Two, Author', '2026-01-04 10:00:00+00:00', 0);
             INSERT INTO books_authors_link (book, author) VALUES (4, 2);",
        )
        .unwrap();
    let (status, _, body) = get(&f, "/opds/search/kitab", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Delta kitab"), "{body}");
    assert_eq!(
        index("SELECT fingerprint FROM books_fts_meta WHERE id = 1"),
        "4|2026-01-04 10:00:00+00:00"
    );
}

#[tokio::test]
async fn a_percent_letter_feed_links_to_pages_a_client_can_follow() {
    let f = fixture();
    // 3 categories starting with `%` and `#` with `config_books_per_page` 2: the letter feed has a second page.
    Connection::open(f._dir.path().join("library/metadata.db"))
        .unwrap()
        .execute_batch(
            "INSERT INTO tags VALUES (2, '%one'), (3, '%two'), (4, '%three'), (5, '#hash'), (6, '_under');
             INSERT INTO books_tags_link (book, tag) VALUES (1, 2), (2, 3), (3, 4), (1, 5), (2, 6);",
        )
        .unwrap();

    // The index lists the `#` and `%` letters with encoded hrefs (2 per page: All, #, then %).
    let (status, _, index) = get(&f, "/opds/category?offset=2", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        index.contains("href=\"/opds/category/letter/%25\""),
        "{index}"
    );

    let (status, _, page) = get(&f, "/opds/category/letter/%25", &[]).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(page.contains("%one") && page.contains("%three"), "{page}");
    // `%` is the character, not a LIKE wildcard: the other letters' categories are not listed under it.
    assert!(
        !page.contains("#hash") && !page.contains("Sejarah"),
        "{page}"
    );
    // Every link this page prints must be a URL a client can request: no bare `%`, no `#`.
    assert!(
        page.contains("href=\"/opds/category/letter/%25?\""),
        "self link: {page}"
    );
    assert!(
        page.contains("href=\"/opds/category/letter/%25?offset=2\""),
        "next link: {page}"
    );
    assert!(!page.contains("letter/%?"), "{page}");

    // And following it works, with its own previous/first links encoded the same way.
    let (status, _, second) = get(&f, "/opds/category/letter/%25?offset=2", &[]).await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert!(
        second.contains("rel=\"previous\"\n        href=\"/opds/category/letter/%25?offset=0\""),
        "{second}"
    );
    assert!(
        second.contains("%two") || second.contains("%three"),
        "{second}"
    );

    // The feed id still hashes the decoded path, so it does not change with the link encoding.
    let id = |body: &str| {
        body.split("<id>")
            .nth(1)
            .unwrap()
            .split("</id>")
            .next()
            .unwrap()
            .to_owned()
    };
    let (_, _, again) = get(&f, "/opds/category/letter/%25", &[]).await;
    assert_eq!(id(&page), id(&again));

    // `_` is the other LIKE wildcard: it lists only the category that starts with an underscore.
    let (status, _, under) = get(&f, "/opds/category/letter/_", &[]).await;
    assert_eq!(status, StatusCode::OK, "{under}");
    assert!(
        under.contains("_under") && !under.contains("%one"),
        "{under}"
    );

    // `#` is the other character that breaks a link.
    let (status, _, hash) = get(&f, "/opds/category/letter/%23", &[]).await;
    assert_eq!(status, StatusCode::OK, "{hash}");
    assert!(
        hash.contains("href=\"/opds/category/letter/%23?\""),
        "{hash}"
    );

    // OPDS 2.0 prints the same encoded links.
    let (status, _, json) = get(
        &f,
        "/opds/category/letter/%25",
        &[("accept", "application/opds+json")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let doc: serde_json::Value = serde_json::from_str(&json).unwrap();
    let hrefs: Vec<&str> = doc["links"]
        .as_array()
        .unwrap()
        .iter()
        .map(|link| link["href"].as_str().unwrap())
        .collect();
    assert!(
        hrefs
            .iter()
            .any(|href| href.ends_with("/opds/category/letter/%25?offset=2")),
        "{hrefs:?}"
    );
    assert!(
        hrefs.iter().all(|href| !href.contains("letter/%?")),
        "{hrefs:?}"
    );
}

#[tokio::test]
async fn rated_feed_lists_five_star_books_for_a_guest_that_may_see_it() {
    let f = fixture_with_view(RATED_VIEW);
    // rating > 9 only (book 2 holds 8), newest `timestamp` first (book 1 is 2026-01-02, book 3 is 2026-01-01)
    let (status, headers, body) = get(&f, "/opds/rated", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers[header::CONTENT_TYPE],
        "application/atom+xml; charset=utf-8"
    );
    let alpha = body.find("    <title>Alpha book</title>").expect("alpha");
    let gamma = body.find("    <title>Gamma essays</title>").expect("gamma");
    assert!(alpha < gamma, "newest first");
    assert!(!body.contains("<title>Beta book</title>"));
    assert!(!body.contains("rel=\"next\"") && !body.contains("rel=\"previous\""));
    assert!(body.contains("<link rel=\"self\"\n        href=\"/opds/rated?\""));

    // the second page holds no book; the previous link keeps the rated base
    let (status, _, body) = get(&f, "/opds/rated?offset=2", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body.contains("<entry>"));
    assert!(body.contains("href=\"/opds/rated?offset=0\""), "{body}");

    // OPDS 2.0 on the same URL
    let (status, headers, body) =
        get(&f, "/opds/rated", &[("accept", "application/opds+json")]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "application/opds+json");
    let doc: serde_json::Value = serde_json::from_str(&body).unwrap();
    let titles: Vec<&str> = doc["publications"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["metadata"]["title"].as_str().unwrap())
        .collect();
    assert_eq!(titles, ["Alpha book", "Gamma essays"]);
    assert!(
        doc["links"]
            .as_array()
            .unwrap()
            .iter()
            .any(|link| link["rel"] == "self"
                && link["href"] == "http://pustaka.example/opds/rated?")
    );
}

#[tokio::test]
async fn rated_feed_returns_not_found_without_sidebar_and_basic_challenge_for_bad_auth() {
    let f = fixture();
    let (status, _, _) = get(&f, "/opds/rated", &[]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let f = fixture_with_view(RATED_VIEW);
    let (status, _, _) = get(&f, "/opds/rated", &[("cookie", "session=abc")]).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = get(&f, "/opds/rated", &[("authorization", "Basic eDp5")]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, _) = get(&f, "/opds/rated?offset=abc", &[]).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn ratings_feeds_list_stars_and_their_books_for_a_guest_that_may_see_them() {
    let f = fixture_with_view(GUEST_VIEW | 8192);
    let (status, headers, body) = get(&f, "/opds/ratings", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers[header::CONTENT_TYPE],
        "application/atom+xml; charset=utf-8"
    );
    // ascending by rating; Flask prints the ten-place Decimal of `rating / 2`
    let four = body.find("<title>4.0000000000 Stars</title>").expect("4");
    let five = body.find("<title>5.0000000000 Stars</title>").expect("5");
    assert!(four < five, "{body}");
    assert!(body.contains("<id>") && body.contains("href=\"/opds/ratings/1\""));
    assert!(body.contains("<link rel=\"self\"\n        href=\"/opds/ratings?\""));

    // the dataset: books holding rating row 1 (books 1 and 3), newest first
    let (status, _, body) = get(&f, "/opds/ratings/1", &[]).await;
    assert_eq!(status, StatusCode::OK);
    let alpha = body.find("    <title>Alpha book</title>").expect("alpha");
    let gamma = body.find("    <title>Gamma essays</title>").expect("gamma");
    assert!(alpha < gamma && !body.contains("<title>Beta book</title>"));
    let (status, _, body) = get(&f, "/opds/ratings/2", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("<title>Beta book</title>") && !body.contains("<title>Alpha book</title>")
    );
}

#[tokio::test]
async fn ratings_feeds_return_not_found_without_sidebar_or_for_non_numeric_ids() {
    let f = fixture();
    for path in ["/opds/ratings", "/opds/ratings/1"] {
        let (status, _, _) = get(&f, path, &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
    let f = fixture_with_view(GUEST_VIEW | 8192);
    let (status, _, _) = get(&f, "/opds/ratings", &[("cookie", "session=abc")]).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = get(&f, "/opds/ratings/x", &[]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = get(&f, "/opds/ratings/-1", &[]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = get(&f, "/opds/ratings?offset=abc", &[]).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
}
#[tokio::test]
async fn language_feeds_return_not_found_without_sidebar_or_for_non_numeric_ids() {
    let f = fixture();
    for path in ["/opds/language", "/opds/language/1"] {
        let (status, _, _) = get(&f, path, &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
    let f = fixture_with_view(GUEST_VIEW | 2);
    let (status, _, _) = get(&f, "/opds/language", &[("cookie", "session=abc")]).await;
    assert_eq!(status, StatusCode::OK);
    for path in ["/opds/language/x", "/opds/language/-1"] {
        let (status, _, _) = get(&f, path, &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
    let (status, _, _) = get(&f, "/opds/language?offset=abc", &[]).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn language_feeds_name_the_languages_and_list_their_books_for_a_guest_that_may_see_them() {
    let f = fixture_with_view(GUEST_VIEW | 2);
    for path in ["/opds/language", "/opds/language/"] {
        let (status, headers, body) = get(&f, path, &[]).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(
            headers[header::CONTENT_TYPE],
            "application/atom+xml; charset=utf-8"
        );
        // English names, sorted by name: English (row 2) before Indonesian (row 1)
        let english = body.find("<title>English</title>").expect("English");
        let indonesian = body.find("<title>Indonesian</title>").expect("Indonesian");
        assert!(english < indonesian, "{body}");
        assert!(body.contains("<id>urn:uuid:") && body.contains("href=\"/opds/language/2\""));
    }
    // the dataset: books linked to language row 1 (book 1 only)
    let (status, _, body) = get(&f, "/opds/language/1", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("<title>Alpha book</title>") && !body.contains("<title>Beta book</title>")
    );
    let (status, _, body) = get(&f, "/opds/language/2", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("<title>Beta book</title>") && !body.contains("<title>Alpha book</title>")
    );
    // an id with no language is an empty feed, as in Flask
    let (status, _, body) = get(&f, "/opds/language/99", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body.contains("<entry>"));
}

/// What a client needs from an OPDS 1.2 Atom feed (RFC 4287 + the OPDS 1.2 MUSTs), checked on the parsed document
/// instead of on strings, over every kind of feed the guest can open.
#[tokio::test]
async fn atom_feeds_meet_the_opds_12_rules_clients_depend_on() {
    use quick_xml::Reader;
    use quick_xml::events::Event;
    use std::collections::HashSet;

    const NAV: &str = "application/atom+xml;profile=opds-catalog;kind=navigation";
    const ACQ: &str = "application/atom+xml;profile=opds-catalog;kind=acquisition";
    let f = fixture();
    let mut feed_ids = HashSet::new();
    for path in [
        "/opds",
        "/opds/new",
        "/opds/books",
        "/opds/books/letter/A",
        "/opds/author",
        "/opds/author/letter/O",
        "/opds/author/1",
        "/opds/publisher",
        "/opds/publisher/1",
        "/opds/category",
        "/opds/formats",
        "/opds/formats/EPUB",
        "/opds/shelfindex",
        "/opds/shelf/1",
        "/opds/search/alpha",
    ] {
        let (status, _, body) = get(&f, path, &[]).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        let mut reader = Reader::from_str(&body);
        let mut stack: Vec<String> = Vec::new();
        // per-entry facts
        let (mut in_entry, mut has_id, mut has_updated, mut has_title) =
            (false, false, false, false);
        let mut has_acquisition = false;
        let mut feed_has_acquisition_entry = false;
        let mut feed_has_navigation_entry = false;
        let mut feed_id = String::new();
        let mut self_type = String::new();
        let mut text = String::new();
        loop {
            match reader
                .read_event()
                .unwrap_or_else(|e| panic!("{path}: not well-formed: {e}"))
            {
                Event::Start(tag) | Event::Empty(tag) => {
                    let name = tag.name().as_ref().to_owned();
                    let is_empty = false;
                    let _ = is_empty;
                    assert_ne!(
                        name, "publisher",
                        "{path}: <publisher> is not an Atom element (use dc:publisher)"
                    );
                    assert_ne!(
                        name, "published",
                        "{path}: dc:issued, not atom:published, carries the publication date"
                    );
                    if name == "entry" {
                        in_entry = true;
                        (has_id, has_updated, has_title, has_acquisition) =
                            (false, false, false, false);
                    }
                    if name == "link" {
                        let attr = |key: &str| {
                            tag.attributes()
                                .flatten()
                                .find(|a| a.key.as_ref() == key)
                                .map(|a| a.value.into_owned())
                                .unwrap_or_default()
                        };
                        let (rel, kind) = (attr("rel"), attr("type"));
                        if rel.starts_with("http://opds-spec.org/acquisition") {
                            has_acquisition = true;
                            assert!(
                                kind.contains('/'),
                                "{path}: acquisition link needs a media type"
                            );
                        }
                        if rel == "self" && !in_entry {
                            self_type = kind.clone();
                        }
                        if kind.contains("profile=opds-catalog") && rel != "alternate" {
                            assert!(
                                kind == NAV || kind == ACQ,
                                "{path}: catalog link type must carry kind=: {kind}"
                            );
                        }
                        if kind == "application/opensearchdescription+xml" {
                            assert_eq!(rel, "search");
                        }
                    }
                    if name != "link" && name != "category" {
                        stack.push(name);
                    }
                    text.clear();
                }
                Event::Text(t) => text.push_str(&t),
                Event::End(tag) => {
                    let name = tag.name().as_ref().to_owned();
                    let parent = stack.iter().rev().nth(1).map(String::as_str);
                    let direct_entry_child = in_entry && parent == Some("entry");
                    if name != "link" && name != "category" {
                        stack.pop();
                    }
                    match name.as_str() {
                        "id" if direct_entry_child => {
                            has_id = true;
                            assert!(
                                text.starts_with("urn:"),
                                "{path}: entry id must be an IRI, got {text:?}"
                            );
                        }
                        "id" if !in_entry && stack.last().map(String::as_str) == Some("feed") => {
                            feed_id = text.clone();
                        }
                        "updated" if direct_entry_child => has_updated = true,
                        "title" if direct_entry_child => {
                            has_title = !text.trim().is_empty();
                        }
                        "entry" => {
                            assert!(
                                has_id && has_updated,
                                "{path}: entry needs atom:id and atom:updated"
                            );
                            assert!(has_title, "{path}: entry needs a non-empty title");
                            if has_acquisition {
                                feed_has_acquisition_entry = true;
                            } else {
                                feed_has_navigation_entry = true;
                            }
                            in_entry = false;
                        }
                        _ => {}
                    }
                    text.clear();
                }
                Event::Eof => break,
                _ => {}
            }
        }
        assert!(
            !(feed_has_acquisition_entry && feed_has_navigation_entry),
            "{path}: a feed is acquisition or navigation, never both"
        );
        if feed_has_acquisition_entry {
            assert_eq!(
                self_type, ACQ,
                "{path}: a feed of books links itself as acquisition"
            );
        }
        if feed_has_navigation_entry {
            assert_eq!(
                self_type, NAV,
                "{path}: a feed of subsections links itself as navigation"
            );
        }
        assert!(
            feed_id.starts_with("urn:uuid:"),
            "{path}: feed id {feed_id:?}"
        );
        assert!(
            feed_ids.insert(feed_id.clone()),
            "{path}: feed id {feed_id} is shared with another feed"
        );
    }

    // The search description must advertise the OPDS catalog media type (OPDS 1.2 section 3).
    let (_, _, osd) = get(&f, "/opds/osd", &[]).await;
    assert!(
        osd.contains("<Url type=\"application/atom+xml;profile=opds-catalog;kind=acquisition\"")
    );
    assert!(!osd.contains("<Url type=\"application/atom+xml\""));
}
