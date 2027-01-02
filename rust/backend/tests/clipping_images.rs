//! Clipping images are stored as WebP, and an agent's clipping (with images) exists publicly only after approval.

use taratsa_backend::{agent_changes, authdb, clipping_media, settings};

fn png(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = std::io::Cursor::new(Vec::new());
    image::RgbImage::from_pixel(width, height, image::Rgb([10, 20, 30]))
        .write_to(&mut bytes, image::ImageFormat::Png)
        .unwrap();
    bytes.into_inner()
}

#[test]
fn an_agent_clipping_and_its_webp_image_appear_only_after_approval() {
    let dir = tempfile::TempDir::new().unwrap();
    let app_db = dir.path().join("app.db");
    rusqlite::Connection::open(&app_db)
        .unwrap()
        .execute_batch(include_str!("data/app_schema.sql"))
        .unwrap();
    authdb::ensure_schema(&app_db);
    rusqlite::Connection::open(&app_db)
        .unwrap()
        .execute(
            "INSERT INTO settings (id, mail_server, config_calibre_dir) VALUES (1, '', ?1)",
            [dir.path().to_str().unwrap()],
        )
        .unwrap();

    assert!(matches!(
        clipping_media::store(&app_db, b"<svg/>", true),
        Err(clipping_media::Refusal::Invalid(_))
    ));
    let name = clipping_media::store(&app_db, &png(4000, 20), true).unwrap();
    let stored = clipping_media::find(&app_db, &name, true).unwrap();
    assert!(
        clipping_media::find(&app_db, &name, false).is_none(),
        "pending is private"
    );
    let bytes = std::fs::read(stored).unwrap();
    assert_eq!(&bytes[8..12], b"WEBP");
    assert_eq!(image::load_from_memory(&bytes).unwrap().width(), 3000);
    assert!(clipping_media::find(&app_db, "../app.db", true).is_none());

    let remote = serde_json::json!({"title": "T", "body": "![](https://example.org/a.png)"});
    assert!(clipping_media::canonicalize(&app_db, &remote).is_err());
    let proposed = serde_json::json!({
        "title": "Uji Gambar", "date": "1998-05-05", "status": "published",
        "body": format!("teks\n\n![foto]({})", clipping_media::url(&name)),
    });
    let changes = clipping_media::canonicalize(&app_db, &proposed).unwrap();
    let id = agent_changes::create(&app_db, 0, &changes, "").unwrap();
    let file = dir.path().join("clippings/1998-05-05-uji-gambar.md");
    assert!(!file.exists());

    rusqlite::Connection::open(&app_db)
        .unwrap()
        .execute_batch(
            "INSERT INTO flask_settings (flask_session_key) VALUES (zeroblob(32));
             INSERT INTO user (id, name, email, role, password, locale, sidebar_view, default_language, view_settings, kobo_only_shelves_sync)
             VALUES (2, 'Guest', 'g@e', 290, '', 'en', 0, 'all', '{}', 0);"
        )
        .unwrap();
    let settings = settings::load(&app_db).unwrap();
    let outcome = agent_changes::approve(&app_db, &settings, id, 1, "", false).unwrap();
    assert_eq!(
        outcome,
        agent_changes::ApproveOutcome::Applied { book_id: 0 }
    );
    let written = std::fs::read_to_string(file).unwrap();
    assert!(written.contains(&clipping_media::url(&name)), "{written}");
    assert!(clipping_media::find(&app_db, &name, false).is_some());
}

#[tokio::test]
async fn an_agent_uploads_and_proposes_over_the_api() {
    use axum::{body::Body, extract::ConnectInfo, http::Request};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    let token = "0123456789abcdef0123456789abcdef";
    // SAFETY: the other test in this binary does not read this variable.
    unsafe { std::env::set_var("ADMIN_API_TOKEN", token) };
    let dir = tempfile::TempDir::new().unwrap();
    let app_db = dir.path().join("app.db");
    rusqlite::Connection::open(&app_db)
        .unwrap()
        .execute_batch(include_str!("data/app_schema.sql"))
        .unwrap();
    authdb::ensure_schema(&app_db);
    let app = taratsa_backend::router(std::sync::Arc::new(taratsa_backend::AppState::new(
        app_db, 1,
    )));
    let send = async |uri: &str, body: Vec<u8>| {
        let mut request = Request::post(uri)
            .header("authorization", format!("Bearer {token}"))
            .body(Body::from(body))
            .unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo(std::net::SocketAddr::from(([10, 0, 0, 1], 1))));
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
        )
    };
    // Larger than axum's 2 MiB default, so the route's own limit is what applies.
    let mut big = png(8, 8);
    big.resize(3 * 1024 * 1024, 0);
    let (status, image) = send("/api/admin/v1/clippings/media", big).await;
    assert_eq!(status, 201, "{image}");
    let proposal = serde_json::json!({"clipping": {"title": "T", "body": image["markdown"]}});
    let (status, created) =
        send("/api/admin/v1/clippings", proposal.to_string().into_bytes()).await;
    assert_eq!(status, 201, "{created}");
    assert_eq!(created["status"], "pending");
}
