//! `/oai` via the router: Identify, oai_dc mapping, from/until, pagination, protocol errors and guest visibility.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use rusqlite::Connection;
use std::sync::Arc;
use taratsa_backend::{AppState, router};
use tempfile::TempDir;
use tower::ServiceExt;

struct Fixture {
    _dir: TempDir,
    app: axum::Router,
}

/// Four described books plus 100 bulk books (`PAGE_SIZE` is 100): book 1 is Alpha (tag Rahasia + Sejarah, ISBN,
/// EPUB+PDF), 2 Beta, 3 Gamma, 4 an import-date placeholder. `denied_tags` sets the guest's tag filter.
fn fixture(denied_tags: &str) -> Fixture {
    let dir = TempDir::new().unwrap();
    let library = dir.path().join("library");
    std::fs::create_dir_all(&library).unwrap();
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
         CREATE TABLE identifiers (id INTEGER PRIMARY KEY, book INTEGER, type TEXT, val TEXT);
         INSERT INTO books VALUES
            (1, 'Alpha & <book>', 'Alpha book', 'Alpha (1)', '11111111-1111-1111-1111-111111111111',
             '2026-01-02 00:00:00+00:00', '1920-05-01 00:00:00+00:00', 2.5, 'One, Author',
             '2026-01-02 10:00:00+00:00', 1),
            (2, 'Beta book', 'Beta book', 'Beta (2)', '22222222-2222-2222-2222-222222222222',
             '2026-01-03 00:00:00+00:00', '1930-01-01 00:00:00+00:00', 1.0, 'Two, Author',
             '2026-01-03 10:00:00+00:00', 0),
            (3, 'Gamma essays', 'Gamma essays', 'Gamma (3)', '33333333-3333-3333-3333-333333333333',
             '2026-01-01 00:00:00+00:00', '1940-01-01 00:00:00+00:00', 1.0, 'One, Author',
             '2026-01-01 10:00:00+00:00', 0),
            (4, 'Delta import', 'Delta import', 'Delta (4)', '44444444-4444-4444-4444-444444444444',
             '2026-01-04 00:00:00+00:00', '2026-01-03 00:00:00+00:00', 1.0, 'One, Author',
             '2026-01-04 10:00:00+00:00', 0);
         INSERT INTO authors VALUES (1, 'Author One', 'One, Author'), (2, 'Author Two', 'Two, Author');
         INSERT INTO books_authors_link (book, author) VALUES (1, 1), (1, 2), (2, 2), (3, 1), (4, 1);
         INSERT INTO tags VALUES (1, 'Sejarah'), (2, 'Rahasia');
         INSERT INTO books_tags_link (book, tag) VALUES (1, 1), (1, 2);
         INSERT INTO series VALUES (1, 'Seri Satu', 'Satu, Seri');
         INSERT INTO books_series_link (book, series) VALUES (1, 1);
         INSERT INTO publishers VALUES (1, 'Balai Pustaka', 'Pustaka, Balai');
         INSERT INTO books_publishers_link (book, publisher) VALUES (1, 1);
         INSERT INTO languages VALUES (1, 'ind'), (2, 'eng');
         INSERT INTO books_languages_link (book, lang_code) VALUES (1, 1), (2, 2);
         INSERT INTO comments (book, text) VALUES (1, '<p>Catatan <span style="color:red">penting</span> &amp; ampersand</p>');
         INSERT INTO identifiers (book, type, val) VALUES (1, 'isbn', '9781234567890');
         INSERT INTO data (book, format, uncompressed_size, name) VALUES
            (1, 'EPUB', 4, 'Alpha book'), (1, 'PDF', 8, 'Alpha book'),
            (2, 'EPUB', 5, 'Beta book'), (3, 'EPUB', 6, 'Gamma essays');"###
    )
    .unwrap();
    meta.execute_batch(
        "WITH RECURSIVE n(i) AS (SELECT 1000 UNION ALL SELECT i + 1 FROM n WHERE i < 1099)
         INSERT INTO books (id, title, sort, path, uuid, timestamp, pubdate, series_index, author_sort, last_modified, has_cover)
         SELECT i, 'Bulk ' || i, 'Bulk ' || i, '', '', '2026-02-01 00:00:00+00:00',
                '0101-01-01 00:00:00+00:00', 1.0, '', '2026-02-01 00:00:00+00:00', 0 FROM n;",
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
         CREATE TABLE scheduled_tasks (id INTEGER PRIMARY KEY, start_time INTEGER, duration INTEGER,
            generate_book_covers INTEGER, generate_series_covers INTEGER, reconnect INTEGER,
            metadata_backup INTEGER, ocr_scan INTEGER);
         INSERT INTO settings VALUES (0, 0, 0, '', '', '{library}', 0, '', 'example', 'Pustaka', 1, 0, 0, '', 0, 0, '', 2);
         INSERT INTO user VALUES (1, 'Guest', 32, 'all', '{denied_tags}', '', 20553, 'en');"###,
        library = library.to_str().unwrap(),
        denied_tags = denied_tags
    ))
    .unwrap();

    let mut state = Arc::new(AppState::new(app_db, 1));
    {
        let state = Arc::get_mut(&mut state).unwrap();
        state.umami_url = None;
        state.assets_directory = dir.path().join("assets");
        state.cache_directory = dir.path().join("cache");
        state.ocr_cache_directory = dir.path().join("ocr");
    }
    Fixture {
        app: router(state),
        _dir: dir,
    }
}

async fn request(
    f: &Fixture,
    method: &str,
    uri: &str,
    body: &str,
    content_type: Option<&str>,
) -> (StatusCode, String, String) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "pustaka.example");
    if let Some(content_type) = content_type {
        builder = builder.header(header::CONTENT_TYPE, content_type);
    }
    let request = builder.body(Body::from(body.to_owned())).unwrap();
    let response = f.app.clone().oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    let content_type = parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    (
        parts.status,
        content_type,
        String::from_utf8_lossy(&body.collect().await.unwrap().to_bytes()).into_owned(),
    )
}

async fn get(f: &Fixture, query: &str) -> String {
    let (status, _, body) = request(f, "GET", &format!("/oai?{query}"), "", None).await;
    assert_eq!(status, StatusCode::OK, "{query}: {body}");
    body
}

fn assert_well_formed(body: &str) {
    let mut reader = quick_xml::Reader::from_str(body);
    loop {
        match reader.read_event() {
            Ok(quick_xml::events::Event::Eof) => break,
            Ok(_) => {}
            Err(error) => panic!("malformed XML: {error}\n{body}"),
        }
    }
}

#[tokio::test]
async fn identify_and_metadata_formats_follow_the_protocol() {
    let f = fixture("");
    let body = get(&f, "verb=Identify").await;
    assert_well_formed(&body);
    assert!(
        body.contains("<protocolVersion>2.0</protocolVersion>"),
        "{body}"
    );
    assert!(
        body.contains("<baseURL>https://pustaka.example/oai</baseURL>"),
        "{body}"
    );
    assert!(body.contains("<deletedRecord>no</deletedRecord>"), "{body}");
    assert!(
        body.contains("<granularity>YYYY-MM-DDThh:mm:ssZ</granularity>"),
        "{body}"
    );
    assert!(
        body.contains("<earliestDatestamp>2026-01-01T10:00:00Z</earliestDatestamp>"),
        "{body}"
    );
    assert!(
        body.contains("<repositoryName>Pustaka</repositoryName>"),
        "{body}"
    );

    let body = get(&f, "verb=ListMetadataFormats").await;
    assert_well_formed(&body);
    assert!(
        body.contains("<metadataPrefix>oai_dc</metadataPrefix>"),
        "{body}"
    );
    assert!(body.contains("oai_dc.xsd"), "{body}");
}

#[tokio::test]
async fn list_records_maps_calibre_fields_to_oai_dc() {
    let f = fixture("");
    let body = get(
        &f,
        "verb=ListRecords&metadataPrefix=oai_dc&from=2026-01-02&until=2026-01-02",
    )
    .await;
    assert_well_formed(&body);
    assert!(
        body.contains("<identifier>oai:pustaka.taratsa.id:1</identifier>"),
        "{body}"
    );
    assert!(
        body.contains("<datestamp>2026-01-02T10:00:00Z</datestamp>"),
        "{body}"
    );
    assert!(
        body.contains("<dc:title>Alpha &amp; &lt;book&gt;</dc:title>"),
        "{body}"
    );
    assert!(
        body.contains("<dc:creator>Author One</dc:creator>"),
        "{body}"
    );
    assert!(
        body.contains("<dc:creator>Author Two</dc:creator>"),
        "{body}"
    );
    assert!(body.contains("<dc:subject>Sejarah</dc:subject>"), "{body}");
    assert!(
        body.contains("<dc:description>Catatan penting &amp; ampersand</dc:description>"),
        "{body}"
    );
    assert!(
        body.contains("<dc:publisher>Balai Pustaka</dc:publisher>"),
        "{body}"
    );
    assert!(body.contains("<dc:date>1920-05-01</dc:date>"), "{body}");
    assert!(body.contains("<dc:type>Text</dc:type>"), "{body}");
    assert!(
        body.contains("<dc:format>application/epub+zip</dc:format>"),
        "{body}"
    );
    assert!(
        body.contains("<dc:format>application/pdf</dc:format>"),
        "{body}"
    );
    assert!(
        body.contains("<dc:identifier>https://pustaka.example/book/1/</dc:identifier>"),
        "{body}"
    );
    assert!(
        body.contains("<dc:identifier>urn:isbn:9781234567890</dc:identifier>"),
        "{body}"
    );
    assert!(body.contains("<dc:language>ind</dc:language>"), "{body}");
    assert!(
        body.contains("<dc:relation>Seri Satu; 2.5</dc:relation>"),
        "{body}"
    );
    assert!(!body.contains("Beta book"), "{body}");

    let body = get(
        &f,
        "verb=GetRecord&metadataPrefix=oai_dc&identifier=oai:pustaka.taratsa.id:4",
    )
    .await;
    assert_well_formed(&body);
    // Book 4's pubdate is within 31 days of its import timestamp: the Calibre placeholder is not exposed.
    assert!(!body.contains("<dc:date>"), "{body}");
}

#[tokio::test]
async fn pagination_uses_stateless_resumption_tokens() {
    let f = fixture("");
    let first = get(&f, "verb=ListIdentifiers&metadataPrefix=oai_dc").await;
    assert_well_formed(&first);
    assert_eq!(first.matches("<header>").count(), 100);
    assert!(
        first.contains(
            "<resumptionToken completeListSize=\"104\" cursor=\"0\">v1.100.-.-</resumptionToken>"
        ),
        "{first}"
    );
    let second = get(&f, "verb=ListIdentifiers&resumptionToken=v1.100.-.-").await;
    assert_well_formed(&second);
    assert_eq!(second.matches("<header>").count(), 4);
    assert!(!second.contains("<resumptionToken"), "{second}");
    assert!(second.contains("oai:pustaka.taratsa.id:1099"), "{second}");

    let bad = get(&f, "verb=ListRecords&resumptionToken=v1.999.-.-").await;
    assert!(bad.contains("code=\"badResumptionToken\""), "{bad}");
    let bad = get(&f, "verb=ListRecords&resumptionToken=nonsense").await;
    assert!(bad.contains("code=\"badResumptionToken\""), "{bad}");
}

#[tokio::test]
async fn protocol_errors_are_oai_errors_with_status_200() {
    let f = fixture("");
    for (query, code) in [
        ("verb=Nope", "badVerb"),
        ("", "badVerb"),
        ("verb=Identify&identifier=x", "badArgument"),
        ("verb=ListRecords", "badArgument"),
        (
            "verb=ListRecords&metadataPrefix=marc21",
            "cannotDisseminateFormat",
        ),
        (
            "verb=GetRecord&metadataPrefix=oai_dc&identifier=oai:pustaka.taratsa.id:99999",
            "idDoesNotExist",
        ),
        (
            "verb=ListRecords&metadataPrefix=oai_dc&from=2026-01-02&from=2026-01-03",
            "badArgument",
        ),
        (
            "verb=ListRecords&metadataPrefix=oai_dc&from=2027-01-01",
            "noRecordsMatch",
        ),
        (
            "verb=ListRecords&metadataPrefix=oai_dc&set=language:ind",
            "badArgument",
        ),
        (
            "verb=ListRecords&metadataPrefix=oai_dc&from=2026-02-30",
            "badArgument",
        ),
        ("verb=ListSets", "noSetHierarchy"),
    ] {
        let body = get(&f, query).await;
        assert_well_formed(&body);
        assert!(
            body.contains(&format!("code=\"{code}\"")),
            "{query}: {body}"
        );
    }
}

#[tokio::test]
async fn guest_denied_tags_hide_records_from_harvesting() {
    let f = fixture("Rahasia");
    let body = get(
        &f,
        "verb=ListRecords&metadataPrefix=oai_dc&from=2026-01-02&until=2026-01-02",
    )
    .await;
    assert!(body.contains("code=\"noRecordsMatch\""), "{body}");
    let body = get(
        &f,
        "verb=GetRecord&metadataPrefix=oai_dc&identifier=oai:pustaka.taratsa.id:1",
    )
    .await;
    assert!(body.contains("code=\"idDoesNotExist\""), "{body}");
}

#[tokio::test]
async fn posts_accept_form_encoded_verbs_and_empty_bounds() {
    let f = fixture("");
    let (status, content_type, body) = request(
        &f,
        "POST",
        "/oai",
        "verb=Identify",
        Some("application/x-www-form-urlencoded"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(content_type.starts_with("text/xml"), "{content_type}");
    assert!(
        body.contains("<protocolVersion>2.0</protocolVersion>"),
        "{body}"
    );

    let body = get(&f, "verb=ListRecords&metadataPrefix=oai_dc&from=&until=").await;
    assert!(body.contains("code=\"badArgument\""), "{body}");
}
