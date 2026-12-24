//! Dashboard-created agent API keys (`/admin/agent-access`, `/api/admin/agent-access`, `/api/admin/v1/*`): a superadmin
//! creates named keys (token shown once, stored as SHA-256 only), the bearer token authorizes the API, revocation
//! takes effect immediately, and the static `ADMIN_API_TOKEN` remains an ops fallback. One test owns the process-wide
//! `ADMIN_API_TOKEN`.

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use rusqlite::Connection;
use std::net::SocketAddr;
use std::sync::Arc;
use taratsa_backend::{AppState, router};
use tempfile::TempDir;
use tower::ServiceExt;

const KEY: &[u8] = b"agent-keys-test-secret-key-0123456789";
const PASSWORD_HASH: &str = "scrypt:32768:8:1$1yLzFeV2rbxMEaDC$948a24aa72cd2c4e8a079a0417a5140870e49c11175916e081f85da20862a206b2b8a881e821aa50c92e5d6405bdd39939e36c2ee9463a9f93cf6a8e474d0180";

struct Fixture {
    #[allow(dead_code)]
    dir: TempDir,
    app: axum::Router,
    app_db: std::path::PathBuf,
}

fn fixture() -> Fixture {
    let dir = TempDir::new().unwrap();
    let library = dir.path().join("library");
    for (path, file) in [
        ("Unknown/Book One (10)", "Book One - Unknown.pdf"),
        ("Unknown/Book Two (11)", "Book Two - Unknown.pdf"),
    ] {
        std::fs::create_dir_all(library.join(path)).unwrap();
        std::fs::write(library.join(path).join(file), b"x").unwrap();
    }
    let metadata = library.join("metadata.db");
    let meta = Connection::open(&metadata).unwrap();
    meta.execute_batch(
        "CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT NOT NULL COLLATE NOCASE, sort TEXT, author_sort TEXT,
            last_modified TIMESTAMP, path TEXT, timestamp TIMESTAMP, series_index REAL DEFAULT 1,
            pubdate TIMESTAMP DEFAULT '0101-01-01 00:00:00.000000', has_cover INTEGER DEFAULT 0, uuid TEXT);
         CREATE TABLE authors (id INTEGER PRIMARY KEY, name TEXT NOT NULL COLLATE NOCASE UNIQUE,
            sort TEXT COLLATE NOCASE, link TEXT NOT NULL DEFAULT '');
         CREATE TABLE books_authors_link (id INTEGER PRIMARY KEY, book INTEGER NOT NULL, author INTEGER NOT NULL,
            UNIQUE(book, author));
         CREATE TABLE metadata_dirtied (id INTEGER PRIMARY KEY, book INTEGER NOT NULL UNIQUE);
         CREATE TRIGGER books_update_trg AFTER UPDATE ON books BEGIN
            UPDATE books SET sort=title_sort(NEW.title) WHERE id=NEW.id AND OLD.title <> NEW.title; END;
         CREATE TABLE custom_columns (id INTEGER PRIMARY KEY, label TEXT);
         CREATE TABLE data (id INTEGER PRIMARY KEY, book INTEGER NOT NULL, format TEXT NOT NULL COLLATE NOCASE, uncompressed_size INTEGER, name TEXT NOT NULL);
         CREATE TABLE tags (id INTEGER PRIMARY KEY, name TEXT);
         CREATE TABLE books_tags_link (id INTEGER PRIMARY KEY, book INTEGER, tag INTEGER);
         CREATE TABLE series (id INTEGER PRIMARY KEY, name TEXT);
         CREATE TABLE books_series_link (id INTEGER PRIMARY KEY, book INTEGER, series INTEGER);
         CREATE TABLE publishers (id INTEGER PRIMARY KEY, name TEXT, sort TEXT);
         CREATE TABLE books_publishers_link (id INTEGER PRIMARY KEY, book INTEGER, publisher INTEGER);
         CREATE TABLE languages (id INTEGER PRIMARY KEY, lang_code TEXT);
         CREATE TABLE books_languages_link (id INTEGER PRIMARY KEY, book INTEGER, lang_code INTEGER);
         CREATE TABLE ratings (id INTEGER PRIMARY KEY, rating INTEGER CHECK(rating > -1 AND rating < 11), link TEXT NOT NULL DEFAULT '', UNIQUE (rating));
         CREATE TABLE books_ratings_link (id INTEGER PRIMARY KEY, book INTEGER NOT NULL, rating INTEGER NOT NULL, UNIQUE(book, rating));
         CREATE TABLE comments (id INTEGER PRIMARY KEY, book INTEGER NOT NULL, text TEXT NOT NULL COLLATE NOCASE, UNIQUE(book));
         CREATE TABLE identifiers (id INTEGER PRIMARY KEY, book INTEGER NOT NULL, type TEXT NOT NULL DEFAULT 'isbn' COLLATE NOCASE, val TEXT NOT NULL COLLATE NOCASE, UNIQUE(book, type));
         INSERT INTO identifiers (book, type, val) VALUES (10, 'isbn', '111');
         INSERT INTO comments (book, text) VALUES (10, '<p>Old note</p>');
         INSERT INTO tags VALUES (1, 'Sejarah');
         INSERT INTO books_tags_link (book, tag) VALUES (10, 1);
         INSERT INTO publishers VALUES (1, 'Penerbit Satu', NULL);
         INSERT INTO books_publishers_link (book, publisher) VALUES (10, 1);
         INSERT INTO languages VALUES (1, 'ind');
         INSERT INTO books_languages_link (book, lang_code) VALUES (10, 1);
         INSERT INTO authors VALUES (1, 'Unknown', 'Unknown', '');
         INSERT INTO books (id, title, author_sort, last_modified, path, timestamp) VALUES
            (10, 'Book One', 'Unknown', '2020-01-01 00:00:00', 'Unknown/Book One (10)', '2020-01-03'),
            (11, 'Book Two', 'Unknown', '2020-01-01 00:00:00', 'Unknown/Book Two (11)', '2020-01-02');
         INSERT INTO books_authors_link (book, author) VALUES (10, 1), (11, 1);
         INSERT INTO data (book, format, uncompressed_size, name) VALUES
            (10, 'PDF', 3, 'Book One - Unknown'), (11, 'PDF', 3, 'Book Two - Unknown');",
    )
    .unwrap();

    let app_db = dir.path().join("app.db");
    let app = Connection::open(&app_db).unwrap();
    app.execute_batch(include_str!("data/app_schema.sql"))
        .unwrap();
    app.execute_batch(&format!(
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
          VALUES (1, 'adminzxc', 'a@example.org', 479, '{hash}', 'en', 4217, 'all', '{{}}', 0),
                  (2, 'Guest', 'no@email', 290, '', 'id', 20553, 'all', '{{}}', 0),
                  (7, 'editor', 'e@example.org', 8, '{hash}', 'en', 4217, 'all', '{{}}', 0);",
        lib = library.display(),
        hash = PASSWORD_HASH,
    ))
    .unwrap();
    drop(app);
    taratsa_backend::authdb::ensure_schema(&app_db);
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
    }
}

struct Reply {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    body: String,
}

impl Reply {
    fn cookie_pair(&self) -> Option<String> {
        let values: Vec<String> = self
            .headers
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .map(|c| c.split(';').next().unwrap_or("").to_owned())
            .filter(|pair| !pair.ends_with('='))
            .collect();
        (!values.is_empty()).then(|| values.join("; "))
    }

    fn location(&self) -> &str {
        self.headers
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
    }

    fn flash_token(&self) -> Option<String> {
        self.headers
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .find_map(|cookie| {
                cookie
                    .strip_prefix("pustaka_agent_key=")
                    .map(|rest| rest.split(';').next().unwrap_or("").to_owned())
            })
            .filter(|token| !token.is_empty())
    }

    fn csrf(&self) -> String {
        let marker = "name=\"csrf_token\" value=\"";
        let start = self.body.find(marker).expect("a CSRF token") + marker.len();
        self.body[start..].split('"').next().unwrap().to_owned()
    }
}

async fn call(
    f: &Fixture,
    method: &str,
    uri: &str,
    bearer: Option<&str>,
    cookie: Option<&str>,
    body: Option<String>,
) -> Reply {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "pustaka.example")
        .header(header::USER_AGENT, "agent-keys-tests")
        .header("cf-connecting-ip", "203.0.113.9");
    if let Some(token) = bearer {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    if let Some(cookie) = cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    let body = match body {
        Some(body) => {
            if !body.starts_with('{') {
                builder = builder.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
            }
            Body::from(body)
        }
        None => Body::empty(),
    };
    let mut request = builder.body(body).unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([10, 0, 1, 9], 4))));
    let response = f.app.clone().oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    Reply {
        status: parts.status,
        headers: parts.headers,
        body: String::from_utf8_lossy(&body.collect().await.unwrap().to_bytes()).into_owned(),
    }
}

async fn login(f: &Fixture, user: &str) -> String {
    let page = call(f, "GET", "/login", None, None, None).await;
    let cookie = page.cookie_pair().expect("anonymous session");
    let token = page.csrf();
    let reply = call(
        f,
        "POST",
        "/login",
        None,
        Some(&cookie),
        Some(format!(
            "username={user}&password=correct+horse&csrf_token={token}&next=%2F"
        )),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FOUND, "{}", reply.body);
    reply.cookie_pair().expect("the logged-in session")
}

async fn session_csrf(f: &Fixture, cookie: &str) -> String {
    let page = call(f, "GET", "/admin/books", None, Some(cookie), None).await;
    assert_eq!(page.status, StatusCode::OK);
    let marker = "\"X-CSRFToken\":\"";
    let start = page.body.find(marker).expect("a CSRF token") + marker.len();
    page.body[start..].split('"').next().unwrap().to_owned()
}

fn json(body: &str) -> serde_json::Value {
    serde_json::from_str(body).unwrap_or_else(|_| panic!("not JSON: {body}"))
}

fn count(app_db: &std::path::Path, sql: &str) -> i64 {
    Connection::open(app_db)
        .unwrap()
        .query_row(sql, [], |row| row.get(0))
        .unwrap()
}

#[tokio::test]
async fn dashboard_keys_authorize_the_agent_api_until_revoked() {
    let f = fixture();
    // SAFETY: this is the only test in this binary, so nothing else reads the environment concurrently.
    unsafe { std::env::remove_var("ADMIN_API_TOKEN") };

    // No key and no env token: the API is off (404, not 401).
    let r = call(&f, "GET", "/api/admin/v1/health", None, None, None).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);

    // Only a signed-in administrator can list or create keys.
    let r = call(&f, "GET", "/api/admin/agent-access", None, None, None).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let r = call(
        &f,
        "POST",
        "/admin/agent-access/create",
        None,
        None,
        Some("name=agents".to_owned()),
    )
    .await;
    assert!(r.location().starts_with("/login"));
    assert_eq!(count(&f.app_db, "SELECT count(*) FROM agent_api_key"), 0);

    let editor = login(&f, "editor").await;
    let r = call(
        &f,
        "GET",
        "/api/admin/agent-access",
        None,
        Some(&editor),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let editor_csrf = session_csrf(&f, &editor).await;
    let r = call(
        &f,
        "POST",
        "/admin/agent-access/create",
        None,
        Some(&editor),
        Some(format!("name=agents&csrf_token={editor_csrf}")),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(count(&f.app_db, "SELECT count(*) FROM agent_api_key"), 0);

    let admin = login(&f, "adminzxc").await;
    let r = call(
        &f,
        "GET",
        "/api/admin/agent-access",
        None,
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let initial = json(&r.body);
    assert!(initial["keys"].as_array().unwrap().is_empty());
    assert_eq!(initial["env_token"], false);
    assert_eq!(initial["max_active"], 50);

    // Missing CSRF token and invalid names create nothing.
    let r = call(
        &f,
        "POST",
        "/admin/agent-access/create",
        None,
        Some(&admin),
        Some("name=agents".to_owned()),
    )
    .await;
    assert_eq!(r.location(), "/admin/agent-access?error=csrf");
    let csrf = session_csrf(&f, &admin).await;
    for name in ["", "   ", &"x".repeat(65)] {
        let r = call(
            &f,
            "POST",
            "/admin/agent-access/create",
            None,
            Some(&admin),
            Some(format!(
                "name={}&csrf_token={csrf}",
                name.replace(' ', "%20")
            )),
        )
        .await;
        assert_eq!(
            r.location(),
            "/admin/agent-access?error=name",
            "name={name:?}"
        );
    }
    assert_eq!(count(&f.app_db, "SELECT count(*) FROM agent_api_key"), 0);

    // Create: redirect carries the token once in an HttpOnly flash cookie; only its SHA-256 is stored.
    let r = call(
        &f,
        "POST",
        "/admin/agent-access/create",
        None,
        Some(&admin),
        Some(format!("name=omp+agent&csrf_token={csrf}")),
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let token = r.flash_token().expect("the one-time token cookie");
    assert!(token.starts_with("pk_"));
    assert_eq!(token.len(), 3 + 64);
    assert!(
        r.location().starts_with("/admin/agent-access?created="),
        "{}",
        r.location()
    );
    let set_cookie = r
        .headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|c| c.starts_with("pustaka_agent_key="))
        .unwrap()
        .to_owned();
    assert!(set_cookie.contains("HttpOnly"), "{set_cookie}");
    assert!(set_cookie.contains("Secure"), "{set_cookie}");
    assert!(
        set_cookie.contains("Path=/admin/agent-access"),
        "{set_cookie}"
    );
    let key_id: i64 = count(&f.app_db, "SELECT max(id) FROM agent_api_key");
    let (stored_hash, stored_name): (String, String) = Connection::open(&f.app_db)
        .unwrap()
        .query_row(
            "SELECT token_hash, name FROM agent_api_key WHERE id = ?1",
            [key_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(stored_name, "omp agent");
    assert_ne!(stored_hash, token);
    assert_eq!(stored_hash, taratsa_backend::agent_keys::hash_token(&token));
    assert!(
        !std::fs::read(&f.app_db)
            .unwrap()
            .windows(token.len())
            .any(|window| window == token.as_bytes()),
        "the plaintext token must never be stored"
    );
    assert_eq!(
        count(
            &f.app_db,
            "SELECT count(*) FROM audit_log WHERE action = 'agent_api_key' AND details = 'Created API key ''omp agent'''"
        ),
        1
    );

    // The session JSON lists the key without any token material.
    let r = call(
        &f,
        "GET",
        "/api/admin/agent-access",
        None,
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(!r.body.contains(&token) && !r.body.contains(&stored_hash));
    let listed = json(&r.body);
    assert_eq!(listed["keys"][0]["name"], "omp agent");
    assert_eq!(listed["keys"][0]["active"], true);
    assert_eq!(listed["keys"][0]["created_by_name"], "adminzxc");
    assert!(listed["keys"][0]["last_used_at"].is_null());

    // The key authenticates the API and stamps last_used_at; a wrong token is 401.
    let r = call(&f, "GET", "/api/admin/v1/health", Some(&token), None, None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let r = call(
        &f,
        "GET",
        "/api/admin/v1/books/10",
        Some(&token),
        None,
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(json(&r.body)["book"]["title"], "Book One");
    let r = call(
        &f,
        "GET",
        "/api/admin/v1/health",
        Some("pk_wrong"),
        None,
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let used: Option<String> = Connection::open(&f.app_db)
        .unwrap()
        .query_row(
            "SELECT last_used_at FROM agent_api_key WHERE id = ?1",
            [key_id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(used.is_some(), "last_used_at must be recorded");

    // Revoke needs CSRF; a revoked key stops working at once and the API is off again (no keys left).
    let r = call(
        &f,
        "POST",
        &format!("/admin/agent-access/{key_id}/revoke"),
        None,
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(r.location(), "/admin/agent-access?error=csrf");
    assert_eq!(
        count(
            &f.app_db,
            "SELECT count(*) FROM agent_api_key WHERE revoked_at IS NULL"
        ),
        1
    );
    let r = call(
        &f,
        "POST",
        &format!("/admin/agent-access/{key_id}/revoke"),
        None,
        Some(&admin),
        Some(format!("csrf_token={csrf}")),
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(
        r.location(),
        format!("/admin/agent-access?done=revoked&id={key_id}")
    );
    assert_eq!(
        count(
            &f.app_db,
            "SELECT count(*) FROM audit_log WHERE action = 'agent_api_key' AND details = 'Revoked API key ''omp agent'''"
        ),
        1
    );
    let r = call(&f, "GET", "/api/admin/v1/health", Some(&token), None, None).await;
    assert_eq!(
        r.status,
        StatusCode::NOT_FOUND,
        "revoked + no keys -> API off"
    );
    let r = call(
        &f,
        "GET",
        "/api/admin/agent-access",
        None,
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(json(&r.body)["keys"][0]["active"], false);
    assert!(json(&r.body)["keys"][0]["revoked_at"].is_string());

    // The static ADMIN_API_TOKEN remains an ops fallback, reported but never echoed.
    let env_token = "0123456789abcdef0123456789abcdef-agent-test-token";
    unsafe { std::env::set_var("ADMIN_API_TOKEN", env_token) };
    let r = call(
        &f,
        "GET",
        "/api/admin/agent-access",
        None,
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(json(&r.body)["env_token"], true);
    assert!(!r.body.contains(env_token));
    let r = call(
        &f,
        "GET",
        "/api/admin/v1/health",
        Some(env_token),
        None,
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let r = call(&f, "GET", "/api/admin/v1/health", Some(&token), None, None).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    unsafe { std::env::remove_var("ADMIN_API_TOKEN") };
}
