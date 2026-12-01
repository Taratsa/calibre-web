//! The OPDS feeds through the router: Atom shapes, the guest gate, content negotiation for OPDS 2.0 and search.
//! Everything that needs an identity (or is not ported) must reach Flask, which the closed proxy port shows as 502.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use rusqlite::Connection;
use std::sync::Arc;
use taratsa_backend::{AppState, router};
use tempfile::TempDir;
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
    let dir = TempDir::new().unwrap();
    let library = dir.path().join("library");
    std::fs::create_dir_all(library.join("Alpha (1)")).unwrap();
    std::fs::write(library.join("Alpha (1)/Alpha book.epub"), b"epub").unwrap();
    std::fs::write(library.join("Alpha (1)/Alpha book.pdf"), b"%PDF-1.4").unwrap();
    let meta = Connection::open(library.join("metadata.db")).unwrap();
    meta.execute_batch(
        "CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT, sort TEXT, path TEXT, uuid TEXT,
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
         INSERT INTO comments (book, text) VALUES (1, 'Catatan penting');
         INSERT INTO ratings VALUES (1, 10), (2, 8);
         INSERT INTO books_ratings_link (book, rating) VALUES (1, 1), (2, 2), (3, 1);
         INSERT INTO data (book, format, uncompressed_size, name) VALUES
            (1, 'EPUB', 4, 'Alpha book'), (1, 'PDF', 8, 'Alpha book');",
    )
    .unwrap();

    let app_db = dir.path().join("app.db");
    let app = Connection::open(&app_db).unwrap();
    app.execute_batch(&format!(
        "CREATE TABLE settings (config_use_google_drive INTEGER, config_embed_metadata INTEGER,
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
         CREATE TABLE book_shelf_link (id INTEGER PRIMARY KEY, book_id INTEGER, shelf INTEGER, sort_order INTEGER);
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
         INSERT INTO user VALUES (1, 'Guest', 32, 'all', '', '', {guest_view}, 'en');",
        library = library.to_str().unwrap()
    ))
    .unwrap();

    let mut state = Arc::new(AppState::new(app_db, 1));
    {
        let state = Arc::get_mut(&mut state).unwrap();
        state.proxy_url = "http://127.0.0.1:1".into();
        state.umami_url = None;
        state.static_directory = dir.path().join("static");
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
        "<name>Balai Pustaka</name>",
        "<published>1920-05-01T00:00:00+00:00</published>",
        "<dcterms:language>ind</dcterms:language>",
        "term=\"Sejarah\"",
        "TAGS: Sejarah<br/>",
        "SERIES: Seri Satu [2.50]<br/>",
        "        <p>Catatan penting</p>",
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
        body.contains("<Url type=\"text/html\"\n        template=\"/opds/search/{searchTerms}\"/>")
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
async fn identity_visible_filters_and_unported_feeds_stay_on_flask() {
    let f = fixture();
    for extra in [
        vec![("cookie", "session=abc")],
        vec![("authorization", "Basic eDp5")],
    ] {
        let (status, _, _) = get(&f, "/opds/new", &extra).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{extra:?}");
    }
    // Hot/discover are guest-only; lacking their sidebar bits still falls back to Flask.
    for path in ["/opds/hot", "/opds/discover"] {
        let (status, _, _) = get(&f, path, &[]).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{path}");
    }
    let f = fixture_with_view(GUEST_VIEW | 16 | 32);
    for path in ["/opds/hot", "/opds/discover"] {
        for extra in [
            vec![("cookie", "session=abc")],
            vec![("authorization", "Basic eDp5")],
        ] {
            let (status, _, _) = get(&f, path, &extra).await;
            assert_eq!(status, StatusCode::BAD_GATEWAY, "{path} {extra:?}");
        }
    }
    for path in ["/opds/shelfindex", "/opds/shelf/1"] {
        let (status, _, _) = get(&f, path, &[("cookie", "session=abc")]).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{path}");
    }
    for path in ["/opds/language", "/opds/ratings"] {
        let (status, _, _) = get(&f, path, &[]).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{path}");
    }
    // an odd offset Flask would fail to convert, and a POST
    let (status, _, _) = get(&f, "/opds/new?offset=abc", &[]).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    let request = Request::builder()
        .method("PUT")
        .uri("/opds/new")
        .header(header::HOST, "pustaka.example")
        .body(Body::empty())
        .unwrap();
    let response = f.app.clone().oneshot(request).await.unwrap();
    // Flask answers a non-GET on a GET-only route with 405 as well.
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
async fn anonymous_stats_count_metadata_and_fall_back_for_identity() {
    let f = fixture();
    let (status, headers, body) = get(&f, "/opds/stats", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "application/json");
    assert_eq!(headers[header::VARY], "Cookie");
    assert_eq!(
        body,
        "{\"authors\":2,\"books\":3,\"categories\":1,\"series\":1}\n"
    );

    for extra in [
        vec![("cookie", "session=abc")],
        vec![("authorization", "Basic eDp5")],
    ] {
        let (status, _, _) = get(&f, "/opds/stats", &extra).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{extra:?}");
    }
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
    assert_eq!(status, StatusCode::BAD_GATEWAY);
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
async fn rated_feed_stays_on_flask_when_the_guest_cannot_see_it_or_has_an_identity() {
    // sidebar without the best-rated bit: Flask answers 404, so Rust hands the request over
    let f = fixture();
    let (status, _, _) = get(&f, "/opds/rated", &[]).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    let f = fixture_with_view(RATED_VIEW);
    for extra in [
        vec![("cookie", "session=abc")],
        vec![("authorization", "Basic eDp5")],
    ] {
        let (status, _, _) = get(&f, "/opds/rated", &extra).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{extra:?}");
    }
    let (status, _, _) = get(&f, "/opds/rated?offset=abc", &[]).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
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
    assert!(body.contains("<id>/opds/ratings/2</id>") && body.contains("href=\"/opds/ratings/1\""));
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
async fn ratings_feeds_stay_on_flask_without_the_sidebar_bit_or_for_identities() {
    let f = fixture();
    for path in ["/opds/ratings", "/opds/ratings/1"] {
        let (status, _, _) = get(&f, path, &[]).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{path}");
    }
    let f = fixture_with_view(GUEST_VIEW | 8192);
    for path in ["/opds/ratings", "/opds/ratings/1"] {
        for extra in [
            vec![("cookie", "session=abc")],
            vec![("authorization", "Basic eDp5")],
        ] {
            let (status, _, _) = get(&f, path, &extra).await;
            assert_eq!(status, StatusCode::BAD_GATEWAY, "{path} {extra:?}");
        }
    }
    for path in [
        "/opds/ratings?offset=abc",
        "/opds/ratings/x",
        "/opds/ratings/-1",
    ] {
        let (status, _, _) = get(&f, path, &[]).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{path}");
    }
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
        assert!(
            body.contains("<id>/opds/language/1</id>")
                && body.contains("href=\"/opds/language/2\"")
        );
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

#[tokio::test]
async fn language_feeds_stay_on_flask_without_the_sidebar_bit_or_for_identities() {
    let f = fixture();
    for path in ["/opds/language", "/opds/language/1"] {
        let (status, _, _) = get(&f, path, &[]).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{path}");
    }
    let f = fixture_with_view(GUEST_VIEW | 2);
    for path in ["/opds/language", "/opds/language/1"] {
        for extra in [
            vec![("cookie", "session=abc")],
            vec![("authorization", "Basic eDp5")],
            // a locale Rust carries no catalog for
            vec![("accept-language", "de")],
        ] {
            let (status, _, _) = get(&f, path, &extra).await;
            assert_eq!(status, StatusCode::BAD_GATEWAY, "{path} {extra:?}");
        }
    }
    for path in [
        "/opds/language?offset=abc",
        "/opds/language/x",
        "/opds/language/-1",
    ] {
        let (status, _, _) = get(&f, path, &[]).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{path}");
    }
}
