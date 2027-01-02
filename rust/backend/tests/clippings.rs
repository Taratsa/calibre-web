//! `/admin/clippings`: the admin gate, CSRF, create/edit/delete/raw/import, and the escaping of what the files hold.
//! The fixture is the auth suite's (a copy of the settings and user tables, one admin, one editor), plus a temporary
//! `CLIPPINGS_DIR` per test because the store root comes from the environment.

use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use rusqlite::Connection;
use taratsa_backend::{AppState, router};
use tempfile::TempDir;
use tower::ServiceExt;

const KEY: [u8; 32] = [7u8; 32];
const FERNET_KEY: &str = "MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY=";
const PASSWORD_HASH: &str = "scrypt:32768:8:1$1yLzFeV2rbxMEaDC$948a24aa72cd2c4e8a079a0417a5140870e49c11175916e081f85da20862a206b2b8a881e821aa50c92e5d6405bdd39939e36c2ee9463a9f93cf6a8e474d0180";
const AGENT: &str = "clippings-test";
/// `CLIPPINGS_DIR` is process-wide, so the tests that set it run one at a time.
static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
const IP: &str = "192.0.2.10";

struct Fixture {
    app: Router,
    app_db: PathBuf,
    dir: TempDir,
    _home: TempDir,
}

fn fixture() -> Fixture {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join(".key"), FERNET_KEY).unwrap();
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
         CREATE TABLE user (id INTEGER PRIMARY KEY, name TEXT, email TEXT, password TEXT, role INTEGER,
            default_language TEXT, denied_tags TEXT, allowed_tags TEXT,
            twofa_secret TEXT, twofa_last_step INTEGER, twofa_recovery TEXT, twofa_enabled_at TEXT,
            sidebar_view INTEGER, locale TEXT);
         CREATE TABLE user_session (id INTEGER PRIMARY KEY, user_id INTEGER, session_key VARCHAR,
            random VARCHAR, expiry INTEGER);
         CREATE TABLE audit_log (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, action VARCHAR(64) NOT NULL,
            resource_type VARCHAR(64) NOT NULL, resource_id VARCHAR, details VARCHAR, ip_address VARCHAR,
            created DATETIME);
         CREATE TABLE archived_book (id INTEGER PRIMARY KEY, user_id INTEGER, book_id INTEGER, is_archived INTEGER);
         CREATE TABLE thumbnail (id INTEGER PRIMARY KEY, entity_id INTEGER, type SMALLINT, resolution SMALLINT);
         CREATE TABLE flask_settings (id INTEGER PRIMARY KEY, flask_session_key BLOB);
         INSERT INTO settings VALUES (0, 0, 0, '', '', '/library', 0, '', 'https://stats.example', 'Pustaka', 1, 0, 0, '', 0, 0, 'mail.example.org', 30);
         INSERT INTO flask_settings (flask_session_key) VALUES (x'0707070707070707070707070707070707070707070707070707070707070707');
         INSERT INTO user VALUES (1, 'adminzxc', 'a@example.org', '{hash}', 479, 'id', '', '', NULL, NULL, NULL, NULL, 0, 'en');
         INSERT INTO user VALUES (2, 'editor', 'e@example.org', '{hash}', 270, 'id', '', '', NULL, NULL, NULL, NULL, 0, 'en');
         INSERT INTO user VALUES (3, 'Guest', '', '', 290, 'id', '', '', NULL, NULL, NULL, NULL, 0, 'en');",
        hash = PASSWORD_HASH,
    ))
    .unwrap();
    let mut state = Arc::new(AppState::new(app_db.clone(), 1));
    {
        let state = Arc::get_mut(&mut state).unwrap();
        state.secret_key_override = Some(KEY.to_vec());
        state.umami_url = None;
    }
    Fixture {
        app: router(state),
        app_db,
        dir,
        _home: TempDir::new().unwrap(),
    }
}

struct Reply {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    body: String,
}

impl Reply {
    fn cookie(&self) -> Option<String> {
        self.headers
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .map(|value| value.split(';').next().unwrap_or("").to_owned())
            .filter(|pair| !pair.ends_with('='))
            .reduce(|a, b| format!("{a}; {b}"))
    }

    fn csrf(&self) -> String {
        let marker = "name=\"csrf_token\" value=\"";
        let start = self.body.find(marker).expect("a csrf token") + marker.len();
        self.body[start..].split('"').next().unwrap().to_owned()
    }
}

async fn request(
    f: &Fixture,
    method: &str,
    uri: &str,
    cookie: Option<&str>,
    body: Option<String>,
) -> Reply {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "pustaka.example")
        .header(header::USER_AGENT, AGENT)
        .header("x-forwarded-for", IP);
    if let Some(cookie) = cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    let body = match body {
        Some(body) => {
            builder = builder.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
            Body::from(body)
        }
        None => Body::empty(),
    };
    let response = f
        .app
        .clone()
        .oneshot(builder.body(body).unwrap())
        .await
        .unwrap();
    let (parts, body) = response.into_parts();
    Reply {
        status: parts.status,
        headers: parts.headers,
        body: String::from_utf8_lossy(&body.collect().await.unwrap().to_bytes()).into_owned(),
    }
}

#[tokio::test]
async fn an_anonymous_visitor_is_sent_to_the_login_page() {
    let f = fixture();
    for uri in [
        "/admin/clippings",
        "/admin/clippings/new",
        "/admin/clippings/x/raw",
    ] {
        let reply = request(&f, "GET", uri, None, None).await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER, "{uri}");
        assert!(
            reply
                .headers
                .get(header::LOCATION)
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("/login?next="),
            "{uri}"
        );
    }
}

#[tokio::test]
async fn creating_editing_deleting_and_importing() {
    let _guard = ENV_LOCK.lock().await;
    let f = fixture();
    let clips = f.dir.path().join("clippings");
    unsafe { std::env::set_var("CLIPPINGS_DIR", &clips) };
    let (cookie, token) = sign_in(&f).await;

    // the list renders with the import form and its own CSRF token
    let list = request(&f, "GET", "/admin/clippings", Some(&cookie), None).await;
    assert_eq!(list.status, StatusCode::OK, "{}", list.body);
    assert!(list.body.contains("admin/clippings/import"));
    assert!(list.body.contains("No clippings found") || list.body.contains("Tidak ada kliping"));

    // creating a clipping writes one file whose frontmatter Flask can read
    let form = format!(
        "csrf_token={token}&title=Uji%20%3Cscript%3E&publication=Merdeka&date=1998-05-05&status=published&tags=a%2C+b&authors=Ani&body=Baris%20satu%0A%0ABaris%20dua"
    );
    let created = request(
        &f,
        "POST",
        "/admin/clippings/new",
        Some(&cookie),
        Some(form),
    )
    .await;
    assert_eq!(created.status, StatusCode::FOUND, "{}", created.body);
    let location = created
        .headers
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert!(
        location.starts_with("/admin/clippings/1998-05-05-uji-script?saved=1"),
        "{location}"
    );
    let id = location
        .trim_start_matches("/admin/clippings/")
        .split('?')
        .next()
        .unwrap()
        .to_owned();
    let written = std::fs::read_to_string(clips.join(format!("{id}.md"))).unwrap();
    assert!(
        written.starts_with(
            "---\nnumber: 1\ntitle: Uji <script>\npublication: Merdeka\ndate: 1998-05-05\n"
        ),
        "{written}"
    );
    assert!(written.contains("authors:\n- Ani\n"), "{written}");
    assert!(written.contains("tags:\n- a\n- b\n"), "{written}");
    assert!(
        written.contains("status: published\n---\nBaris satu\n\nBaris dua\n"),
        "{written}"
    );

    // the page escapes the title rather than running it
    let page = request(&f, "GET", &location, Some(&cookie), None).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(
        page.body.contains("Uji &lt;script&gt;"),
        "the title is escaped"
    );
    assert!(!page.body.contains("Uji <script>"));

    // an invalid date re-renders the form with the message, and writes nothing
    let bad = format!("csrf_token={token}&title=Uji&date=1998-13-40&status=draft&body=x");
    let rejected = request(&f, "POST", "/admin/clippings/new", Some(&cookie), Some(bad)).await;
    assert_eq!(rejected.status, StatusCode::BAD_REQUEST);
    assert!(
        rejected.body.contains("not a valid calendar date"),
        "{}",
        rejected.body
    );
    assert_eq!(std::fs::read_dir(&clips).unwrap().flatten().count(), 1);

    // editing keeps the number and the unknown keys, and replaces the body
    std::fs::write(
        clips.join(format!("{id}.md")),
        "---\nnumber: 4\ntitle: Old\npublisher: kept\n---\nold body\n",
    )
    .unwrap();
    let edit = request(
        &f,
        "GET",
        &format!("/admin/clippings/{id}"),
        Some(&cookie),
        None,
    )
    .await;
    let token = edit.csrf();
    let update = format!("csrf_token={token}&title=New&date=1999&status=draft&body=baru");
    let saved = request(
        &f,
        "POST",
        &format!("/admin/clippings/{id}"),
        Some(&cookie),
        Some(update),
    )
    .await;
    assert_eq!(saved.status, StatusCode::FOUND, "{}", saved.body);
    let after = std::fs::read_to_string(clips.join(format!("{id}.md"))).unwrap();
    assert!(
        after.contains("number: 4\ntitle: New\ndate: '1999'\n"),
        "{after}"
    );
    assert!(
        after.contains("publisher: kept\n"),
        "an unknown key survives: {after}"
    );
    assert!(after.ends_with("---\nbaru\n"), "{after}");

    // a POST without the token changes nothing
    let forged = request(
        &f,
        "POST",
        &format!("/admin/clippings/{id}"),
        Some(&cookie),
        Some("title=Hacked&body=x".into()),
    )
    .await;
    assert_eq!(forged.status, StatusCode::BAD_REQUEST);
    assert!(
        std::fs::read_to_string(clips.join(format!("{id}.md")))
            .unwrap()
            .contains("title: New")
    );

    // raw download answers the file with Flask's headers
    let raw = request(
        &f,
        "GET",
        &format!("/admin/clippings/{id}/raw"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(raw.status, StatusCode::OK);
    assert_eq!(
        raw.headers.get(header::CONTENT_TYPE).unwrap(),
        "text/markdown; charset=utf-8"
    );
    assert_eq!(
        raw.headers.get("x-content-type-options").unwrap(),
        "nosniff"
    );
    assert!(
        raw.headers
            .get(header::CONTENT_DISPOSITION)
            .unwrap()
            .to_str()
            .unwrap()
            .contains(&format!("{id}.md"))
    );

    // delete moves the file to .trash, it is not unlinked
    let del = request(
        &f,
        "POST",
        &format!("/admin/clippings/{id}/delete"),
        Some(&cookie),
        Some(format!("csrf_token={token}")),
    )
    .await;
    assert_eq!(del.status, StatusCode::FOUND);
    assert!(!clips.join(format!("{id}.md")).exists());
    let trash: Vec<String> = std::fs::read_dir(clips.join(".trash"))
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(trash.len(), 1, "{trash:?}");
    assert!(trash[0].ends_with(&format!("_{id}.md")));

    // a missing clipping is a 404 page, not a panic
    let missing = request(&f, "GET", "/admin/clippings/nope", Some(&cookie), None).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    let audits: i64 = Connection::open(&f.app_db)
        .unwrap()
        .query_row(
            "SELECT count(*) FROM audit_log WHERE resource_type = 'clipping'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(audits, 3, "create, update and delete are audited");
}

/// A session cookie for `adminzxc`, through the real login form (the auth suite's fixture).
async fn sign_in(f: &Fixture) -> (String, String) {
    let page = request(f, "GET", "/login?next=%2Fadmin%2Fclippings", None, None).await;
    let cookie = page.cookie().expect("the login page sets a session cookie");
    let csrf = page.csrf();
    let response = request(
        f,
        "POST",
        "/login",
        Some(&cookie),
        Some(format!(
            "username=adminzxc&password=correct+horse&csrf_token={csrf}&next=%2Fadmin%2Fclippings"
        )),
    )
    .await;
    assert_eq!(response.status, StatusCode::FOUND, "{}", response.body);
    let session = response.cookie().expect("session cookie");
    let admin = request(f, "GET", "/admin/clippings", Some(&session), None).await;
    (session, admin.csrf())
}

#[test]
fn the_fixture_settings_load() {
    let f = fixture();
    match taratsa_backend::settings::load(&f.app_db) {
        Ok(settings) => println!(
            "title={} key={:?}",
            settings.title,
            settings.session_key.len()
        ),
        Err(error) => panic!("settings::load: {error}"),
    }
}

#[tokio::test]
async fn an_editor_without_the_admin_role_is_refused_and_import_reads_frontmatter() {
    let _guard = ENV_LOCK.lock().await;
    let f = fixture();
    let clips = f.dir.path().join("clippings");
    std::fs::create_dir_all(&clips).unwrap();
    unsafe { std::env::set_var("CLIPPINGS_DIR", &clips) };
    let (cookie, token) = sign_in(&f).await;

    // multipart import: the frontmatter supplies the metadata, a missing title falls back to the file name
    let boundary = "----clippingstest";
    let file = "---\npublication: Tempo\ndate: 1997-08-11\nstatus: published\n---\nIsi kliping.\n";
    let unnamed = "no frontmatter at all\n";
    let mut body: Vec<u8> = Vec::new();
    for (name, bytes) in [
        ("a.md", file.as_bytes()),
        ("Catatan Lepas.md", unnamed.as_bytes()),
    ] {
        body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"csrf_token\"\r\n\r\n{token}\r\n").as_bytes());
        body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"files\"; filename=\"{name}\"\r\nContent-Type: text/markdown\r\n\r\n").as_bytes());
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    let mut builder = Request::builder()
        .method("POST")
        .uri("/admin/clippings/import")
        .header(header::HOST, "pustaka.example")
        .header(header::USER_AGENT, AGENT)
        .header("x-forwarded-for", IP)
        .header(header::COOKIE, &cookie)
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        );
    let _ = &mut builder;
    let response = f
        .app
        .clone()
        .oneshot(builder.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let (parts, _) = response.into_parts();
    assert_eq!(parts.status, StatusCode::FOUND, "{parts:?}");
    let location = parts
        .headers
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert!(location.contains("imported=2"), "{location}");
    let mut names: Vec<String> = std::fs::read_dir(&clips)
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".md"))
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec!["1997-08-11-a.md", "catatan-lepas.md"],
        "{names:?}"
    );
    let imported = std::fs::read_to_string(clips.join("catatan-lepas.md")).unwrap();
    assert!(imported.contains("title: Catatan Lepas"), "{imported}");
    assert!(imported.contains("status: draft"), "{imported}");

    // an account without ROLE_ADMIN (the edit role alone) is refused, and writes nothing
    let page = request(&f, "GET", "/login?next=%2Fadmin%2Fclippings", None, None).await;
    let cookie = page.cookie().expect("login cookie");
    let csrf = page.csrf();
    let login = request(
        &f,
        "POST",
        "/login",
        Some(&cookie),
        Some(format!(
            "username=editor&password=correct+horse&csrf_token={csrf}&next=%2Fadmin%2Fclippings"
        )),
    )
    .await;
    assert_eq!(login.status, StatusCode::FOUND);
    let session = login.cookie().expect("session cookie");
    let refused = request(&f, "GET", "/admin/clippings", Some(&session), None).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert!(refused.body.contains("administrator"), "the page says why");
    let before = std::fs::read_dir(&clips).unwrap().count();
    let write = request(
        &f,
        "POST",
        "/admin/clippings/new",
        Some(&session),
        Some("title=X".into()),
    )
    .await;
    assert_eq!(write.status, StatusCode::FORBIDDEN);
    assert_eq!(std::fs::read_dir(&clips).unwrap().count(), before);
}

#[tokio::test]
async fn the_markdown_preview_is_rendered_here_sanitised_and_admin_only() {
    let _guard = ENV_LOCK.lock().await;
    let f = fixture();
    unsafe { std::env::set_var("CLIPPINGS_DIR", f.dir.path().join("clippings")) };
    let anonymous = request(
        &f,
        "POST",
        "/admin/clippings/preview",
        None,
        Some("body=x".to_owned()),
    )
    .await;
    assert_eq!(anonymous.status, StatusCode::SEE_OTHER);
    let (cookie, token) = sign_in(&f).await;
    let missing = request(
        &f,
        "POST",
        "/admin/clippings/preview",
        Some(&cookie),
        Some("body=x".to_owned()),
    )
    .await;
    assert_eq!(missing.status, StatusCode::BAD_REQUEST);
    let markdown = "**bold** ~~gone~~\none\ntwo\n\n<script>alert(1)</script>\n\n[x](javascript:alert(1))\n\n| a | b |\n|---|---|\n| 1 | 2 |\n";
    let encoded: String = form_urlencoded::byte_serialize(markdown.as_bytes()).collect();
    let reply = request(
        &f,
        "POST",
        "/admin/clippings/preview",
        Some(&cookie),
        Some(format!("csrf_token={token}&body={encoded}")),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.headers[header::CONTENT_TYPE], "application/json");
    let html = serde_json::from_str::<serde_json::Value>(&reply.body).unwrap()["html"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(html.contains("<strong>bold</strong>"), "{html}");
    assert!(html.contains("<s>gone</s>"), "{html}");
    assert!(html.contains("one<br>"), "newline is a line break: {html}");
    assert!(
        html.contains("<table>") && html.contains("<td>1</td>"),
        "{html}"
    );
    assert!(
        !html.contains("<script") && !html.contains("href=\"javascript:"),
        "{html}"
    );
}

#[tokio::test]
async fn the_editor_uploads_an_image_that_is_then_served_as_webp() {
    let _guard = ENV_LOCK.lock().await;
    let f = fixture();
    unsafe { std::env::set_var("CLIPPINGS_DIR", f.dir.path().join("clippings")) };
    let (cookie, token) = sign_in(&f).await;
    let mut png = std::io::Cursor::new(Vec::new());
    image::RgbImage::new(4, 4)
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    let mut body =
        b"--b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.png\"\r\n\r\n"
            .to_vec();
    body.extend(png.into_inner());
    body.extend(b"\r\n--b--\r\n");
    let upload = |csrf: &str| {
        Request::post("/admin/clippings/media")
            .header(header::HOST, "pustaka.example")
            .header(header::USER_AGENT, AGENT)
            .header("x-forwarded-for", IP)
            .header(header::COOKIE, &cookie)
            .header("x-csrftoken", csrf)
            .header(header::CONTENT_TYPE, "multipart/form-data; boundary=b")
            .body(Body::from(body.clone()))
            .unwrap()
    };
    let forged = f.app.clone().oneshot(upload("wrong")).await.unwrap();
    assert_eq!(forged.status(), StatusCode::BAD_REQUEST);
    let stored = f.app.clone().oneshot(upload(&token)).await.unwrap();
    assert_eq!(stored.status(), StatusCode::CREATED);
    let json: serde_json::Value =
        serde_json::from_slice(&stored.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let name = json["url"]
        .as_str()
        .unwrap()
        .strip_prefix("/kliping/media/")
        .unwrap();
    let served = request(
        &f,
        "GET",
        &format!("/api/clippings/media/{name}"),
        None,
        None,
    )
    .await;
    assert_eq!(served.status, StatusCode::OK);
    assert_eq!(
        served.headers.get(header::CONTENT_TYPE).unwrap(),
        "image/webp"
    );
}
