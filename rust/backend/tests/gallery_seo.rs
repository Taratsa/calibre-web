//! The public gallery routes the Astro pages and the sitemap read: which photos are worth indexing, the sitemap and
//! per-book listings, and the validators on the image bytes.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use rusqlite::{Connection, params};
use std::sync::Arc;
use taratsa_backend::{AppState, gallery, router};
use tempfile::TempDir;
use tower::ServiceExt;

async fn get(
    app: &axum::Router,
    uri: &str,
    extra: Option<(&str, &str)>,
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let mut request = Request::builder().uri(uri).header(header::HOST, "internal");
    if let Some((name, value)) = extra {
        request = request.header(name, value);
    }
    let response = app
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

fn json(bytes: &[u8]) -> serde_json::Value {
    serde_json::from_slice(bytes).expect("JSON body")
}

#[tokio::test]
async fn all_public_photos_are_in_the_sitemap_and_the_image_has_validators() {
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
           VALUES (2, 'Guest', 'no@email', 290, '', 'id', 20553, 'all', '{{}}', 0);",
        lib = dir.path().join("library").display(),
    ))
    .unwrap();
    drop(conn);
    taratsa_backend::authdb::ensure_schema(&app_db);
    std::fs::create_dir_all(dir.path().join("library")).unwrap();
    Connection::open(dir.path().join("library/metadata.db"))
        .unwrap()
        .execute_batch(
            "CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT, pubdate TEXT, timestamp TEXT);
             INSERT INTO books VALUES
               (1, 'Buku Satu', '1965-03-01 00:00:00+00:00', '2026-11-23 10:00:00+00:00'),
               (2, 'Buku Dua', '2026-11-20 00:00:00+00:00', '2026-11-23 10:00:00+00:00'),
               (3, 'Buku Tiga', '1989-12-31 00:00:00+00:00', '2026-11-23 10:00:00+00:00'),
               (4, 'Buku Empat', NULL, NULL);
             CREATE TABLE authors (id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE books_authors_link (id INTEGER PRIMARY KEY, book INTEGER, author INTEGER);
             CREATE TABLE tags (id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE books_tags_link (id INTEGER PRIMARY KEY, book INTEGER, tag INTEGER);
             CREATE TABLE series (id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE books_series_link (id INTEGER PRIMARY KEY, book INTEGER, series INTEGER);
             CREATE TABLE publishers (id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE books_publishers_link (id INTEGER PRIMARY KEY, book INTEGER, publisher INTEGER);
             INSERT INTO authors VALUES (1, 'Pramoedya Ananta Toer');
             INSERT INTO books_authors_link (book, author) VALUES (1, 1);
             INSERT INTO tags VALUES (1, 'Sejarah');
             INSERT INTO books_tags_link (book, tag) VALUES (3, 1);
             INSERT INTO series VALUES (1, 'Seri Biru');
             INSERT INTO books_series_link (book, series) VALUES (4, 1);
             INSERT INTO publishers VALUES (1, 'Lentera Dipantara');
             INSERT INTO books_publishers_link (book, publisher) VALUES (2, 1);",
        )
        .unwrap();

    // Include low-confidence detections, small images and narrow strips.
    let photos = [
        (1, "pdf", 1, 800, 600, Some(0.95)),
        (1, "pdf", 2, 800, 600, Some(0.79)),
        (1, "pdf", 3, 800, 600, Some(0.80)),
        (1, "epub", 4, 399, 400, None),
        (1, "epub", 5, 400, 400, None),
        (2, "epub", 1, 1000, 200, None),
        (2, "epub", 2, 2000, 300, None),
        (2, "pdf", 7, 1000, 199, Some(0.9)),
        (3, "pdf", 1, 800, 600, Some(0.9)),
        (4, "pdf", 1, 800, 600, Some(0.9)),
    ];
    let store = gallery::open(&app_db).unwrap();
    for (book, format, page, width, height, score) in photos {
        store
            .execute(
                "INSERT INTO photos (book, format, page, width, height, score, alt, image) VALUES (?1, ?2, ?3, ?4, ?5, ?6, '', ?7)",
                params![book, format, page, width, height, score, vec![1u8, 2, 3]],
            )
            .unwrap();
    }
    // Photo 6 (book 2) carries an EPUB caption.
    store
        .execute(
            "UPDATE photos SET alt = 'Peta Jakarta tahun 1930' WHERE id = 6",
            [],
        )
        .unwrap();
    drop(store);

    let mut state = Arc::new(AppState::new(app_db.clone(), 1));
    Arc::get_mut(&mut state).unwrap().secret_key_override =
        Some(b"gallery-seo-test-secret-key-0123456789".to_vec());
    let app = router(state);

    let want: Vec<i64> = (1..=photos.len() as i64).collect();
    let (status, _, body) = get(&app, "/api/gallery/sitemap?page=1", None).await;
    assert_eq!(status, StatusCode::OK);
    let sitemap = json(&body);
    let ids: Vec<i64> = sitemap["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_i64().unwrap())
        .collect();
    assert_eq!(ids, want);
    assert_eq!(sitemap["total"], want.len() as i64);
    assert_eq!(sitemap["items"][0]["title"], "Buku Satu");
    assert!(sitemap["items"][0].get("image").is_none());
    // A page past the end is empty, not an error.
    let (_, _, body) = get(&app, "/api/gallery/sitemap?page=9", None).await;
    assert_eq!(json(&body)["items"].as_array().unwrap().len(), 0);

    // Every book with a photo, counting all of them (the book's own gallery shows the weak ones too).
    let (_, _, body) = get(&app, "/api/gallery/books", None).await;
    assert_eq!(
        json(&body)["books"],
        serde_json::json!([[1, 5], [2, 3], [3, 1], [4, 1]])
    );
    assert_eq!(json(&body)["indexable"], want.len() as i64);
    let (_, _, body) = get(&app, "/api/gallery/sitemap?page=1", None).await;
    assert!(
        json(&body)["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["width"] == 1000 && i["height"] == 200)
    );

    // Books grouped by the decade they came out. Book 2's date is the import placeholder (3 days before its
    // `timestamp`) and book 4 has none, so both are "undated".
    let (status, headers, body) = get(&app, "/api/gallery/decades", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers[header::CACHE_CONTROL]
            .to_str()
            .unwrap()
            .contains("max-age")
    );
    assert_eq!(
        json(&body),
        serde_json::json!({"decades": [[1960, 5], [1980, 1]], "undated": 4, "total": 10})
    );
    let total_of = |uri: String| {
        let app = app.clone();
        async move {
            let (status, _, body) = get(&app, &uri, None).await;
            assert_eq!(status, StatusCode::OK, "{uri}");
            let list = json(&body);
            let ids: Vec<i64> = list["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item["id"].as_i64().unwrap())
                .collect();
            (list["total"].as_i64().unwrap(), ids)
        }
    };
    // The list narrows to a decade (1960-1969 includes the 1965 book only), to the undated ones, and ignores a value
    // that is not a decade, so a typo never empties the gallery.
    let (total, ids) = total_of("/api/gallery?decade=1960".into()).await;
    assert_eq!((total, ids.len()), (5, 5));
    assert!(ids.iter().all(|id| (1..=5).contains(id)));
    assert_eq!(total_of("/api/gallery?decade=1980".into()).await.0, 1);
    assert_eq!(total_of("/api/gallery?decade=1970".into()).await.0, 0);
    assert_eq!(total_of("/api/gallery?decade=none".into()).await.0, 4);
    for ignored in ["1965", "abc", "1790", "2030", ""] {
        assert_eq!(
            total_of(format!("/api/gallery?decade={ignored}")).await.0,
            10,
            "decade={ignored:?}"
        );
    }
    // One photograph per book, newest book first: book 1 gives its 0.95 detection (id 1), book 2 its only detection
    // (id 8, the others have no score), books 3 and 4 their single photo.
    let (total, ids) = total_of("/api/gallery?per_book=1".into()).await;
    assert_eq!((total, ids), (4, vec![10, 9, 8, 1]));
    // Anything but `1` leaves the normal list.
    assert_eq!(total_of("/api/gallery?per_book=0".into()).await.0, 10);
    // A decade still narrows it.
    assert_eq!(
        total_of("/api/gallery?per_book=1&decade=1960".into()).await,
        (1, vec![1])
    );
    // `?q=` keeps photographs whose book (title, author, tag, series, publisher) or caption contains EVERY word,
    // case-insensitively; quotes are ignored and a blank query filters nothing.
    for (q, want_total) in [
        ("satu", 5),                // title of book 1
        ("PRAMOEDYA", 5),           // author of book 1, any case
        ("sejarah", 1),             // tag of book 3
        ("lentera", 3),             // publisher of book 2
        ("seri%20biru", 1),         // series of book 4, two words
        ("peta%20jakarta", 1),      // caption of photo 6 only
        ("pramoedya%20sejarah", 0), // words from two different books
        ("zzzxqj", 0),
        ("dipantara%20jakarta", 1), // one word from the catalogue, one from a caption
        ("%22satu%22", 5),          // quotes are stripped
        ("", 10),
        ("%20%20", 10),
    ] {
        assert_eq!(
            total_of(format!("/api/gallery?q={q}")).await.0,
            want_total,
            "q={q:?}"
        );
    }
    // It combines with one-per-book and a decade.
    assert_eq!(
        total_of("/api/gallery?q=satu&per_book=1".into()).await,
        (1, vec![1])
    );
    assert_eq!(
        total_of("/api/gallery?q=buku&decade=1960".into()).await.0,
        5
    );
    assert_eq!(
        total_of("/api/gallery?q=buku&decade=1980".into()).await.0,
        1
    );

    // A decade combines with a book and still pages.
    assert_eq!(
        total_of("/api/gallery?decade=1960&book=2".into()).await.0,
        0
    );
    assert_eq!(
        total_of("/api/gallery?decade=1960&book=1".into()).await.0,
        5
    );

    // The image carries a validator, and a repeat with it is a 304 with no body.
    let (status, headers, body) = get(&app, "/api/gallery/1/image", None).await;
    assert_eq!(
        (status, body.as_slice()),
        (StatusCode::OK, &[1u8, 2, 3][..])
    );
    let etag = headers[header::ETAG].to_str().unwrap().to_owned();
    let (status, headers, body) =
        get(&app, "/api/gallery/1/image", Some(("if-none-match", &etag))).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(body.is_empty());
    assert_eq!(headers[header::ETAG], etag.as_str());
    // The thumbnail is a different representation and must not share the validator. Stored bytes already within the
    // 480 px edge are served as they are (these three are not an image, which makes the thumbnail path fail), so the
    // check needs a real WebP.
    {
        let mut buffer = std::io::Cursor::new(Vec::new());
        image::RgbImage::new(40, 30)
            .write_to(&mut buffer, image::ImageFormat::WebP)
            .unwrap();
        let webp = buffer.into_inner();
        Connection::open(dir.path().join("gallery.db"))
            .unwrap()
            .execute("UPDATE photos SET image = ?1 WHERE id = 1", params![webp])
            .unwrap();
        let (status, headers, _) = get(&app, "/api/gallery/1/image?size=sm", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_ne!(headers[header::ETAG], etag.as_str());
    }
    // A validator never makes a missing photo exist, nor a hidden one: unknown id is still 404.
    let (status, ..) = get(
        &app,
        "/api/gallery/999/image",
        Some(("if-none-match", &etag)),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // The numeric id route is not shadowed by the two fixed ones.
    let (status, _, body) = get(&app, "/api/gallery/3", None).await;
    assert_eq!(
        (status, json(&body)["id"].as_i64()),
        (StatusCode::OK, Some(3))
    );

    // The sitemap page was cached on the first request; a new photo becomes visible only after the 60 s window.
    Connection::open(dir.path().join("gallery.db"))
        .unwrap()
        .execute(
            "INSERT INTO photos (book, format, page, width, height, score, alt, image) VALUES (1, 'pdf', 99, 10, 10, NULL, '', x'01')",
            [],
        )
        .unwrap();
    let (_, _, body) = get(&app, "/api/gallery/sitemap?page=1", None).await;
    assert_eq!(
        json(&body)["total"],
        10,
        "the cached response is still fresh"
    );
}
