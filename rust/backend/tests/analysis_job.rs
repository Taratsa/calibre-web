//! `POST /metadata_backup` (`metadata_backup_job::run_handler`) against a real schema copy and a temp `metadata.db`.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use rusqlite::Connection;
use std::sync::Arc;
use taratsa_backend::{AppState, router};
use tempfile::TempDir;
use tower::ServiceExt;

const KEY: &[u8] = b"fixture-secret-key-for-thumbnail-admin";
const PASSWORD_HASH: &str = "scrypt:32768:8:1$1yLzFeV2rbxMEaDC$948a24aa72cd2c4e8a079a0417a5140870e49c11175916e081f85da20862a206b2b8a881e821aa50c92e5d6405bdd39939e36c2ee9463a9f93cf6a8e474d0180";

struct Fixture {
    app: axum::Router,
    state: Arc<AppState>,
    _dir: TempDir,
}

fn fixture() -> Fixture {
    let dir = TempDir::new().unwrap();
    std::fs::write(
        dir.path().join(".key"),
        "MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY=",
    )
    .unwrap();
    let app_db = dir.path().join("app.db");
    let conn = Connection::open(&app_db).unwrap();
    conn.execute_batch(include_str!("data/app_schema.sql"))
        .unwrap();
    conn.execute_batch(&format!(
        "INSERT INTO settings (id, config_calibre_dir, config_calibre_web_title, config_anonbrowse,
             config_default_role, config_default_show, config_default_locale, config_default_language,
             config_books_per_page, config_login_type, mail_server, schedule_generate_book_covers)
         VALUES (1, '{lib}', 'Pustaka', 1, 262, 4217, 'id', 'all', 30, 0, 'mail.example.org', 1);
         INSERT INTO flask_settings (flask_session_key) VALUES (x'0707070707070707070707070707070707070707070707070707070707070707');
         INSERT INTO user (id, name, email, role, password, locale, sidebar_view, default_language, denied_tags, allowed_tags,
                           denied_column_value, allowed_column_value, view_settings, kobo_only_shelves_sync)
           VALUES (0, '__anonymous__', '__anonymous__@invalid', 0, '', 'en', 0, 'all', NULL, NULL, NULL, NULL, '{{}}', 0),
                  (1, 'adminzxc', 'a@example.org', 479, '{hash}', 'en', 4217, 'all', '', '', '', '', '{{}}', 0),
                  (2, 'Guest', '', 290, '', 'id', 20553, 'all', '', '', '', '', '{{}}', 0),
                  (4, 'hermes', 'h@example.org', 260, '{hash}', 'id', 4168, 'all', '', '', '', '', '{{}}', 0);",
        lib = dir.path().join("library").display(),
        hash = PASSWORD_HASH,
    )).unwrap();
    drop(conn);
    let library = dir.path().join("library");
    std::fs::create_dir_all(&library).unwrap();
    Connection::open(library.join("metadata.db"))
        .unwrap()
        .execute_batch(
            "CREATE TABLE books (id INTEGER PRIMARY KEY, path TEXT);
             CREATE TABLE data (id INTEGER PRIMARY KEY, book INTEGER, format TEXT, name TEXT);
             CREATE TABLE authors (id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE books_authors_link (id INTEGER PRIMARY KEY, book INTEGER, author INTEGER);
             CREATE TABLE languages (id INTEGER PRIMARY KEY, lang_code TEXT);
             CREATE TABLE books_languages_link (id INTEGER PRIMARY KEY, book INTEGER, lang_code INTEGER);",
        )
        .unwrap();
    taratsa_backend::authdb::ensure_schema(&app_db);
    let mut state = Arc::new(AppState::new(app_db, 1));
    {
        let state_mut = Arc::get_mut(&mut state).unwrap();
        state_mut.secret_key_override = Some(KEY.to_vec());
        state_mut.umami_url = None;
    }
    let app = axum::Router::new()
        .route(
            "/analysis/run",
            axum::routing::post(taratsa_backend::analysis_job::run_handler),
        )
        .route(
            "/sentiment/run",
            axum::routing::post(taratsa_backend::tone_job::run_handler),
        )
        .route(
            "/sentiment/book/{id}",
            axum::routing::post(taratsa_backend::tone_job::book_handler),
        )
        .with_state(state.clone())
        .fallback_service(router(state.clone()));
    Fixture {
        app,
        state,
        _dir: dir,
    }
}

struct Reply {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    body: String,
}

impl Reply {
    fn cookie(&self) -> String {
        self.headers
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .map(|value| value.split(';').next().unwrap_or("").to_owned())
            .find(|value| !value.ends_with('='))
            .expect("cookie")
    }

    fn csrf(&self) -> String {
        let marker = "name=\"csrf_token\" value=\"";
        let start = self.body.find(marker).expect("CSRF") + marker.len();
        self.body[start..].split('"').next().unwrap().to_owned()
    }
}

async fn request(
    fixture: &Fixture,
    method: &str,
    path: &str,
    cookie: Option<&str>,
    csrf: Option<&str>,
) -> Reply {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, "pustaka.example")
        .header(header::USER_AGENT, "thumbnail-tests");
    if let Some(cookie) = cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    if let Some(csrf) = csrf {
        builder = builder.header("x-csrftoken", csrf);
    }
    let response = fixture
        .app
        .clone()
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let (parts, body) = response.into_parts();
    Reply {
        status: parts.status,
        headers: parts.headers,
        body: String::from_utf8_lossy(&body.collect().await.unwrap().to_bytes()).into_owned(),
    }
}

async fn login(fixture: &Fixture, user: &str) -> (String, String) {
    let page = request(fixture, "GET", "/login", None, None).await;
    let initial_csrf = page.csrf();
    let cookie = page.cookie();
    let builder = Request::builder()
        .method("POST")
        .uri("/login")
        .header(header::HOST, "pustaka.example")
        .header(header::COOKIE, &cookie)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    let response = fixture
        .app
        .clone()
        .oneshot(
            builder
                .body(Body::from(format!(
                    "username={user}&password=correct+horse&csrf_token={}&next=%2F",
                    page.csrf()
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    let (parts, body) = response.into_parts();
    let reply = Reply {
        status: parts.status,
        headers: parts.headers,
        body: String::from_utf8_lossy(&body.collect().await.unwrap().to_bytes()).into_owned(),
    };
    assert_eq!(reply.status, StatusCode::FOUND, "{}", reply.body);
    let session = reply.cookie();
    let csrf_page = request(fixture, "GET", "/admin/config", Some(&session), None).await;
    let csrf = if csrf_page.body.contains("name=\"csrf_token\"") {
        csrf_page.csrf()
    } else {
        initial_csrf
    };
    (session, csrf)
}

#[tokio::test]
async fn the_buttons_need_admin_and_csrf_and_queue_the_jobs() {
    let fixture = fixture();
    let anonymous = request(&fixture, "POST", "/analysis/run", None, None).await;
    assert_eq!(anonymous.status, StatusCode::SEE_OTHER);
    let (hermes, hermes_csrf) = login(&fixture, "hermes").await;
    let refused = request(
        &fixture,
        "POST",
        "/sentiment/run",
        Some(&hermes),
        Some(&hermes_csrf),
    )
    .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);

    let (admin, csrf) = login(&fixture, "adminzxc").await;
    let bad = request(&fixture, "POST", "/analysis/run", Some(&admin), Some("bad")).await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
    assert!(bad.body.contains("CSRF token missing or invalid"));

    let corpus = request(&fixture, "POST", "/analysis/run", Some(&admin), Some(&csrf)).await;
    assert_eq!(corpus.status, StatusCode::OK, "{}", corpus.body);
    let value: serde_json::Value = serde_json::from_str(&corpus.body).unwrap();
    assert_eq!(value["success"], true);
    assert_eq!(value["message"], "Text analysis queued");
    assert!(value["task_id"].as_str().unwrap().parse::<u64>().is_ok());

    let tone = request(
        &fixture,
        "POST",
        "/sentiment/run",
        Some(&admin),
        Some(&csrf),
    )
    .await;
    let value: serde_json::Value = serde_json::from_str(&tone.body).unwrap();
    assert_eq!(value["message"], "Sentence tone queued");

    let book = request(
        &fixture,
        "POST",
        "/sentiment/book/12",
        Some(&admin),
        Some(&csrf),
    )
    .await;
    let value: serde_json::Value = serde_json::from_str(&book.body).unwrap();
    assert_eq!(value["message"], "Sentence tone queued for this book");
    let odd = request(
        &fixture,
        "POST",
        "/sentiment/book/%C2%B2",
        Some(&admin),
        Some(&csrf),
    )
    .await;
    assert_eq!(odd.status, StatusCode::NOT_FOUND);

    let entities = request(&fixture, "POST", "/entities/run", Some(&admin), Some(&csrf)).await;
    assert_eq!(entities.status, StatusCode::OK, "{}", entities.body);
    let value: serde_json::Value = serde_json::from_str(&entities.body).unwrap();
    assert_eq!(value["message"], "Entity extraction queued");

    let one = request(
        &fixture,
        "POST",
        "/entities/book/12",
        Some(&admin),
        Some(&csrf),
    )
    .await;
    let value: serde_json::Value = serde_json::from_str(&one.body).unwrap();
    assert_eq!(value["message"], "Entity extraction queued for this book");
    let odd = request(
        &fixture,
        "POST",
        "/entities/book/%C2%B2",
        Some(&admin),
        Some(&csrf),
    )
    .await;
    assert_eq!(odd.status, StatusCode::NOT_FOUND);

    let names: Vec<String> = fixture
        .state
        .queue()
        .tasks()
        .iter()
        .map(|task| task.name.clone())
        .collect();
    assert!(
        names.iter().any(|name| name == "Text analysis"),
        "{names:?}"
    );
}
