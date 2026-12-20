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
async fn only_sizeable_confident_photos_are_indexable_and_the_image_has_validators() {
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
            "CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT);
             INSERT INTO books VALUES (1, 'Buku Satu'), (2, 'Buku Dua');",
        )
        .unwrap();

    // (book, format, page, width, height, score, indexable?)
    let photos = [
        (1, "pdf", 1, 800, 600, Some(0.95), true), // 1: a good photo
        (1, "pdf", 2, 800, 600, Some(0.79), false), // 2: score just under the bar
        (1, "pdf", 3, 800, 600, Some(0.80), true), // 3: score exactly on it
        (1, "epub", 4, 399, 400, None, false),     // 4: 159,600 px, under the area bar
        (1, "epub", 5, 400, 400, None, true),      // 5: exactly 160,000 px, a whole EPUB image
        (2, "epub", 1, 1000, 200, None, true),     // 6: 5:1 exactly, area 200k: the widest allowed
        (2, "epub", 2, 2000, 300, None, false),    // 7: 6.7:1, a strip
        (2, "pdf", 7, 1000, 199, Some(0.9), false), // 8: short side under 200
    ];
    let store = gallery::open(&app_db).unwrap();
    for (book, format, page, width, height, score, _) in photos {
        store
            .execute(
                "INSERT INTO photos (book, format, page, width, height, score, alt, image) VALUES (?1, ?2, ?3, ?4, ?5, ?6, '', ?7)",
                params![book, format, page, width, height, score, vec![1u8, 2, 3]],
            )
            .unwrap();
    }
    drop(store);

    let mut state = Arc::new(AppState::new(app_db.clone(), 1));
    Arc::get_mut(&mut state).unwrap().secret_key_override =
        Some(b"gallery-seo-test-secret-key-0123456789".to_vec());
    let app = router(state);

    // The list tells the page whether to index each photo, by the same rule as the sitemap.
    let (status, _, body) = get(&app, "/api/gallery?page=1", None).await;
    assert_eq!(status, StatusCode::OK);
    let list = json(&body);
    let mut flags: Vec<(i64, bool)> = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            (
                item["id"].as_i64().unwrap(),
                item["indexable"].as_bool().unwrap(),
            )
        })
        .collect();
    flags.sort();
    let expected: Vec<(i64, bool)> = photos
        .iter()
        .enumerate()
        .map(|(i, p)| (i as i64 + 1, p.6))
        .collect();
    assert_eq!(flags, expected);

    // The sitemap lists exactly the indexable ones, oldest id first, with what an entry needs and no image bytes.
    let (status, _, body) = get(&app, "/api/gallery/sitemap?page=1", None).await;
    assert_eq!(status, StatusCode::OK);
    let sitemap = json(&body);
    let ids: Vec<i64> = sitemap["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_i64().unwrap())
        .collect();
    let want: Vec<i64> = expected
        .iter()
        .filter(|(_, ok)| *ok)
        .map(|(id, _)| *id)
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
    assert_eq!(json(&body)["books"], serde_json::json!([[1, 5], [2, 3]]));
    assert_eq!(json(&body)["indexable"], want.len() as i64);
    let (_, _, body) = get(&app, "/api/gallery/sitemap?page=1", None).await;
    assert!(
        json(&body)["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["width"] == 1000 && i["height"] == 200)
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
    // check needs a real WebP: it is skipped where ImageMagick is missing, like the other `convert` tests.
    if std::process::Command::new("convert")
        .arg("-version")
        .output()
        .is_ok()
    {
        let webp = std::process::Command::new("convert")
            .args([
                "-size",
                "40x30",
                "gradient:red-blue",
                "-quality",
                "80",
                "webp:-",
            ])
            .output()
            .unwrap()
            .stdout;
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
}
