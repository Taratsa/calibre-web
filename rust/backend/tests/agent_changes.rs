//! Agent metadata API (`/api/admin/v1/books…`) + superadmin approval (`/admin/agent-changes`): token-gated reads and
//! proposals, no delete/clear, and no change to `metadata.db` until a signed-in administrator approves. One test owns
//! the process-wide `ADMIN_API_TOKEN`.

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use std::net::SocketAddr;
use std::sync::Arc;
use taratsa_backend::{AppState, fixity, router};
use tempfile::TempDir;
use tower::ServiceExt;

const TOKEN: &str = "0123456789abcdef0123456789abcdef-agent-test-token";
const KEY: &[u8] = b"agent-changes-test-secret-key-012345";
const PASSWORD_HASH: &str = "scrypt:32768:8:1$1yLzFeV2rbxMEaDC$948a24aa72cd2c4e8a079a0417a5140870e49c11175916e081f85da20862a206b2b8a881e821aa50c92e5d6405bdd39939e36c2ee9463a9f93cf6a8e474d0180";

struct Fixture {
    dir: TempDir,
    app: axum::Router,
    app_db: std::path::PathBuf,
    metadata: std::path::PathBuf,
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
        metadata,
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
    let mut builder = Request::builder().method(method).uri(uri);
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
    let (parts, body) = send(f, builder, body).await;
    Reply {
        status: parts.status,
        headers: parts.headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    }
}

async fn send(
    f: &Fixture,
    builder: axum::http::request::Builder,
    body: Body,
) -> (axum::http::response::Parts, axum::body::Bytes) {
    let mut request = builder
        .header(header::HOST, "pustaka.example")
        .header(header::USER_AGENT, "agent-tests")
        .header("x-forwarded-for", "203.0.113.9")
        .body(body)
        .unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([10, 0, 1, 9], 4))));
    let response = f.app.clone().oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    (parts, body.collect().await.unwrap().to_bytes())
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

fn agent_json(body: &str) -> serde_json::Value {
    serde_json::from_str(body).unwrap_or_else(|_| panic!("not JSON: {body}"))
}

#[tokio::test]
async fn agent_proposals_need_a_real_admin_to_change_metadata() {
    let f = fixture();
    // SAFETY: this is the only test in this binary, so nothing else reads the environment concurrently.
    unsafe { std::env::set_var("ADMIN_API_TOKEN", TOKEN) };

    // The token gate applies to the new endpoints too.
    let (status, ..) = {
        let r = call(&f, "GET", "/api/admin/v1/books", None, None, None).await;
        (r.status, r.headers, r.body)
    };
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let r = call(
        &f,
        "POST",
        "/api/admin/v1/books/10/changes",
        None,
        None,
        Some(r#"{"changes":{"title":"X"}}"#.to_owned()),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);

    // Read endpoints return editable metadata.
    let r = call(&f, "GET", "/api/admin/v1/books/10", Some(TOKEN), None, None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let book = agent_json(&r.body);
    assert_eq!(book["book"]["title"], "Book One");
    assert_eq!(book["book"]["authors"], serde_json::json!(["Unknown"]));
    assert_eq!(book["book"]["tags"], serde_json::json!(["Sejarah"]));
    assert_eq!(book["book"]["languages"], serde_json::json!(["ind"]));
    assert_eq!(book["book"]["comments"], "Old note");
    assert_eq!(book["book"]["formats"], serde_json::json!(["PDF"]));
    let r = call(
        &f,
        "GET",
        "/api/admin/v1/books?q=Book",
        Some(TOKEN),
        None,
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(agent_json(&r.body)["books"].as_array().unwrap().len(), 2);
    let r = call(
        &f,
        "GET",
        "/api/admin/v1/books?q=10",
        Some(TOKEN),
        None,
        None,
    )
    .await;
    assert_eq!(agent_json(&r.body)["books"][0]["id"], 10);

    // Proposals that would clear metadata, touch other columns or delete are refused.
    for (body, expected) in [
        (r#"{"changes":{"title":"   "}}"#, StatusCode::BAD_REQUEST),
        (r#"{"changes":{"authors":[]}}"#, StatusCode::BAD_REQUEST),
        (r#"{"changes":{"comments":""}}"#, StatusCode::BAD_REQUEST),
        (r#"{"changes":{"cover_url":"x"}}"#, StatusCode::BAD_REQUEST),
        (
            r#"{"changes":{"languages":["zzz"]}}"#,
            StatusCode::BAD_REQUEST,
        ),
        (r#"{"changes":{}}"#, StatusCode::BAD_REQUEST),
        (
            r#"{"changes":{"title":"X"},"extra":1}"#,
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let r = call(
            &f,
            "POST",
            "/api/admin/v1/books/10/changes",
            Some(TOKEN),
            None,
            Some(body.to_owned()),
        )
        .await;
        assert_eq!(r.status, expected, "{body}: {}", r.body);
    }
    let long_note =
        serde_json::json!({"changes": {"title": "X"}, "note": "x".repeat(501)}).to_string();
    let r = call(
        &f,
        "POST",
        "/api/admin/v1/books/10/changes",
        Some(TOKEN),
        None,
        Some(long_note),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = call(
        &f,
        "POST",
        "/api/admin/v1/books/999/changes",
        Some(TOKEN),
        None,
        Some(r#"{"changes":{"title":"X"}}"#.to_owned()),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    for (method, uri) in [
        ("POST", "/api/admin/v1/books/10/changes/approve"),
        ("POST", "/api/admin/v1/changes/1/approve"),
        ("DELETE", "/api/admin/v1/books/10"),
        ("PUT", "/api/admin/v1/books/10"),
    ] {
        let r = call(&f, method, uri, Some(TOKEN), None, None).await;
        assert_eq!(r.status, StatusCode::METHOD_NOT_ALLOWED, "{method} {uri}");
    }

    // Create a valid proposal: stored as pending, metadata.db untouched.
    let r = call(
        &f,
        "POST",
        "/api/admin/v1/books/10/changes",
        Some(TOKEN),
        None,
        Some(
            serde_json::json!({
                "changes": {
                    "title": "New Title",
                    "authors": ["Prabowo Subianto"],
                    "comments": "A new description",
                    "languages": ["ind"],
                    "rating": 4.5
                },
                "note": "Fix the metadata"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    let created = agent_json(&r.body);
    let proposal_id = created["id"].as_i64().unwrap();
    assert_eq!(created["status"], "pending");
    let meta = Connection::open(&f.metadata).unwrap();
    let title: String = meta
        .query_row("SELECT title FROM books WHERE id = 10", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(title, "Book One", "nothing may change before approval");

    // The agent can follow its proposal; the session endpoint still needs a login.
    let r = call(
        &f,
        "GET",
        &format!("/api/admin/v1/changes/{proposal_id}"),
        Some(TOKEN),
        None,
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(agent_json(&r.body)["change"]["status"], "pending");
    let r = call(
        &f,
        "GET",
        "/api/admin/v1/changes?status=pending",
        Some(TOKEN),
        None,
        None,
    )
    .await;
    assert_eq!(agent_json(&r.body)["changes"].as_array().unwrap().len(), 1);
    let r = call(
        &f,
        "GET",
        "/api/admin/agent-changes",
        Some(TOKEN),
        None,
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let r = call(
        &f,
        "POST",
        &format!("/admin/agent-changes/{proposal_id}/approve"),
        Some(TOKEN),
        None,
        None,
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::SEE_OTHER,
        "agent token cannot approve; login redirect"
    );
    assert!(r.location().starts_with("/login"));

    // A signed-in editor (no admin bit) can read the list but cannot approve.
    let editor = login(&f, "editor").await;
    let r = call(
        &f,
        "GET",
        "/api/admin/agent-changes",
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
        &format!("/admin/agent-changes/{proposal_id}/approve"),
        None,
        Some(&editor),
        Some(format!("csrf_token={editor_csrf}")),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(
        Connection::open(&f.app_db)
            .unwrap()
            .query_row(
                "SELECT status FROM agent_change WHERE id = ?1",
                [proposal_id],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
        "pending"
    );

    // The superadmin sees the proposal (with current + proposed values); a missing CSRF token changes nothing.
    let admin = login(&f, "adminzxc").await;
    let r = call(
        &f,
        "GET",
        "/api/admin/agent-changes",
        None,
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let list = agent_json(&r.body);
    assert_eq!(list["pending"][0]["book_title"], "Book One");
    assert_eq!(list["pending"][0]["current"]["title"], "Book One");
    assert_eq!(list["pending"][0]["changes"]["title"], "New Title");
    let r = call(
        &f,
        "POST",
        &format!("/admin/agent-changes/{proposal_id}/approve"),
        None,
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(r.location(), "/admin/agent-changes?error=csrf");
    let csrf = session_csrf(&f, &admin).await;

    // Approving applies the edit through save_full: metadata + folder move + audit.
    let r = call(
        &f,
        "POST",
        &format!("/admin/agent-changes/{proposal_id}/approve"),
        None,
        Some(&admin),
        Some(format!("csrf_token={csrf}")),
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(
        r.location(),
        format!("/admin/agent-changes?done=approved&id={proposal_id}")
    );
    let meta = Connection::open(&f.metadata).unwrap();
    let (title, path): (String, String) = meta
        .query_row("SELECT title, path FROM books WHERE id = 10", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    assert_eq!(title, "New Title");
    assert_eq!(path, "Prabowo Subianto/New Title (10)");
    let authors: Vec<String> = meta
        .prepare("SELECT a.name FROM books_authors_link l JOIN authors a ON a.id = l.author WHERE l.book = 10")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(authors, vec!["Prabowo Subianto".to_owned()]);
    let comment: String = meta
        .query_row("SELECT text FROM comments WHERE book = 10", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(comment, "A new description");
    let name: String = meta
        .query_row(
            "SELECT name FROM data WHERE book = 10 AND format = 'PDF'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let moved = f
        .metadata
        .parent()
        .unwrap()
        .join(&path)
        .join(format!("{name}.pdf"));
    assert!(
        moved.is_file(),
        "the relocated PDF must exist at {}",
        moved.display()
    );
    let (status, decided_by, applied_at): (String, i64, Option<String>) =
        Connection::open(&f.app_db)
            .unwrap()
            .query_row(
                "SELECT status, decided_by, applied_at FROM agent_change WHERE id = ?1",
                [proposal_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
    assert_eq!((status.as_str(), decided_by), ("applied", 1));
    assert!(applied_at.is_some());
    let audit: i64 = Connection::open(&f.app_db)
        .unwrap()
        .query_row(
            "SELECT count(*) FROM audit_log WHERE action = 'agent_change' AND user_id = 1 AND details LIKE ?1",
            [format!("%Approved agent change #{proposal_id}%")],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(audit, 1);
    let r = call(
        &f,
        "GET",
        &format!("/api/admin/v1/changes/{proposal_id}"),
        Some(TOKEN),
        None,
        None,
    )
    .await;
    assert_eq!(agent_json(&r.body)["change"]["status"], "applied");

    // Conflicting decision: the proposal is no longer pending.
    let r = call(
        &f,
        "POST",
        &format!("/admin/agent-changes/{proposal_id}/reject"),
        None,
        Some(&admin),
        Some(format!("csrf_token={csrf}")),
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(r.location(), "/admin/agent-changes?error=conflict");

    // Reject flow leaves metadata untouched.
    let r = call(
        &f,
        "POST",
        "/api/admin/v1/books/10/changes",
        Some(TOKEN),
        None,
        Some(r#"{"changes":{"title":"Rejected Title"}}"#.to_owned()),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED);
    let rejected_id = agent_json(&r.body)["id"].as_i64().unwrap();
    let r = call(
        &f,
        "POST",
        &format!("/admin/agent-changes/{rejected_id}/reject"),
        None,
        Some(&admin),
        Some(format!("csrf_token={csrf}")),
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(
        r.location(),
        format!("/admin/agent-changes?done=rejected&id={rejected_id}")
    );
    let title: String = Connection::open(&f.metadata)
        .unwrap()
        .query_row("SELECT title FROM books WHERE id = 10", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(title, "New Title");
    assert_eq!(
        Connection::open(&f.app_db)
            .unwrap()
            .query_row(
                "SELECT status FROM agent_change WHERE id = ?1",
                [rejected_id],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
        "rejected"
    );

    // A proposal whose book vanished fails at approval, is recorded failed with the editor's message, and cannot be
    // retried in place.
    let r = call(
        &f,
        "POST",
        "/api/admin/v1/books/11/changes",
        Some(TOKEN),
        None,
        Some(r#"{"changes":{"title":"Gone"}}"#.to_owned()),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED);
    let failed_id = agent_json(&r.body)["id"].as_i64().unwrap();
    Connection::open(&f.metadata)
        .unwrap()
        .execute("DELETE FROM books WHERE id = 11", [])
        .unwrap();
    let r = call(
        &f,
        "POST",
        &format!("/admin/agent-changes/{failed_id}/approve"),
        None,
        Some(&admin),
        Some(format!("csrf_token={csrf}")),
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(
        r.location(),
        format!("/admin/agent-changes?error=failed&id={failed_id}")
    );
    let r = call(
        &f,
        "GET",
        &format!("/api/admin/v1/changes/{failed_id}"),
        Some(TOKEN),
        None,
        None,
    )
    .await;
    let failed = agent_json(&r.body);
    assert_eq!(failed["change"]["status"], "failed");
    assert!(
        failed["change"]["error"]
            .as_str()
            .unwrap()
            .contains("Book not found")
    );

    // Bulk apply: two pending proposals for the same book; only the ticked one is applied first.
    let r = call(
        &f,
        "POST",
        "/api/admin/v1/books/10/changes",
        Some(TOKEN),
        None,
        Some(r#"{"changes":{"comments":"Bulk selected comment"}}"#.to_owned()),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED);
    let selected_id = agent_json(&r.body)["id"].as_i64().unwrap();
    // The queue has no size limit: a backlog past 500 does not refuse the next proposal.
    let backlog = Connection::open(&f.app_db).unwrap();
    backlog
        .execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 600)
             INSERT INTO agent_change (id, book_id, changes, note, status, created_at)
             SELECT 100000 + i, 10, '{}', '', 'pending', '2020-01-01' FROM n",
        )
        .unwrap();
    let r = call(
        &f,
        "POST",
        "/api/admin/v1/books/10/changes",
        Some(TOKEN),
        None,
        Some(r#"{"changes":{"title":"Bulk Title All"}}"#.to_owned()),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED);
    backlog
        .execute(
            "DELETE FROM agent_change WHERE id BETWEEN 100001 AND 100600",
            [],
        )
        .unwrap();
    let other_id = agent_json(&r.body)["id"].as_i64().unwrap();
    // The pending list is paged and reports the real total (not just the rows returned): page 2 of 2 holds the
    // older proposal, an out-of-range page clamps to the last, and a form with a page keeps it on the redirect.
    let r = call(
        &f,
        "GET",
        "/api/admin/agent-changes?per_page=1&page=2",
        None,
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let paged = agent_json(&r.body);
    assert_eq!(paged["pending_count"], 2);
    assert_eq!(paged["page"], 2);
    assert_eq!(paged["per_page"], 1);
    assert_eq!(paged["pages"], 2);
    assert_eq!(paged["pending"].as_array().unwrap().len(), 1);
    assert_eq!(paged["pending"][0]["id"], selected_id);
    let r = call(
        &f,
        "GET",
        "/api/admin/agent-changes?per_page=1&page=99",
        None,
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(agent_json(&r.body)["page"], 2);
    let r = call(
        &f,
        "POST",
        "/admin/agent-changes/apply",
        None,
        Some(&admin),
        Some("scope=selected&page=2".to_owned()),
    )
    .await;
    assert_eq!(
        r.location(),
        "/admin/agent-changes?error=csrf&page=2",
        "the hidden page field is kept on the error redirect; no id was applied"
    );
    let status = |id: i64| -> String {
        Connection::open(&f.app_db)
            .unwrap()
            .query_row(
                "SELECT status FROM agent_change WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
            .unwrap()
    };

    // Same gate as the single decision: login for anonymous, 403 for an editor, CSRF for the admin.
    let r = call(
        &f,
        "POST",
        "/admin/agent-changes/apply",
        None,
        None,
        Some(format!(
            "csrf_token={csrf}&scope=selected&ids={selected_id}"
        )),
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert!(r.location().starts_with("/login"));
    let r = call(
        &f,
        "POST",
        "/admin/agent-changes/apply",
        None,
        Some(&editor),
        Some(format!(
            "csrf_token={editor_csrf}&scope=selected&ids={selected_id}"
        )),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = call(
        &f,
        "POST",
        "/admin/agent-changes/apply",
        None,
        Some(&admin),
        Some(format!("scope=selected&ids={selected_id}")),
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(r.location(), "/admin/agent-changes?error=csrf");
    let r = call(
        &f,
        "POST",
        "/admin/agent-changes/apply",
        None,
        Some(&admin),
        Some(format!("csrf_token={csrf}&scope=selected")),
    )
    .await;
    assert_eq!(r.location(), "/admin/agent-changes?error=select");
    assert_eq!(status(selected_id), "pending");
    assert_eq!(status(other_id), "pending");

    // Apply only the ticked proposal; the unticked one stays pending and metadata reflects just the ticked edit.
    let r = call(
        &f,
        "POST",
        "/admin/agent-changes/apply",
        None,
        Some(&admin),
        Some(format!(
            "csrf_token={csrf}&scope=selected&ids={selected_id}"
        )),
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(r.location(), "/admin/agent-changes?done=applied&count=1");
    let comment: String = Connection::open(&f.metadata)
        .unwrap()
        .query_row("SELECT text FROM comments WHERE book = 10", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(comment, "Bulk selected comment");
    assert_eq!(status(selected_id), "applied");
    assert_eq!(status(other_id), "pending");

    // Apply all: a pending proposal whose book no longer exists is attempted and recorded failed (skipped in the
    // redirect), while the remaining valid proposal is applied. Nothing is left pending afterwards.
    Connection::open(&f.app_db)
        .unwrap()
        .execute(
            "INSERT INTO agent_change (book_id, changes, note, status, created_at)
             VALUES (99, '{\"title\":\"Nowhere\"}', '', 'pending', '2026-01-01 00:00:00.000000')",
            [],
        )
        .unwrap();
    let r = call(
        &f,
        "POST",
        "/admin/agent-changes/apply",
        None,
        Some(&admin),
        Some(format!("csrf_token={csrf}&scope=all")),
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(
        r.location(),
        "/admin/agent-changes?done=applied&count=1&skipped=1"
    );
    let title: String = Connection::open(&f.metadata)
        .unwrap()
        .query_row("SELECT title FROM books WHERE id = 10", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(title, "Bulk Title All");
    assert_eq!(status(other_id), "applied");
    let gone_status: String = Connection::open(&f.app_db)
        .unwrap()
        .query_row(
            "SELECT status FROM agent_change WHERE book_id = 99",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(gone_status, "failed");
    let pending: i64 = Connection::open(&f.app_db)
        .unwrap()
        .query_row(
            "SELECT count(*) FROM agent_change WHERE status = 'pending'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(pending, 0);
    // Apply all with nothing pending is a harmless redirect back to the page.
    let r = call(
        &f,
        "POST",
        "/admin/agent-changes/apply",
        None,
        Some(&admin),
        Some(format!("csrf_token={csrf}&scope=all")),
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(r.location(), "/admin/agent-changes");

    replacement_proposals().await;
}

fn pdf(width: i32) -> axum::body::Bytes {
    use lopdf::{Document, dictionary};
    let mut doc = Document::with_version("1.5");
    let pages = doc.new_object_id();
    let page = doc.add_object(dictionary! {
        "Type" => "Page", "Parent" => pages, "Resources" => dictionary! {},
        "MediaBox" => vec![0.into(), 0.into(), width.into(), 100.into()]
    });
    doc.set_object(
        pages,
        dictionary! {"Type" => "Pages", "Kids" => vec![page.into()], "Count" => 1},
    );
    let root = doc.add_object(dictionary! {"Type" => "Catalog", "Pages" => pages});
    doc.trailer.set("Root", root);
    let mut bytes = Vec::new();
    doc.save_to(&mut bytes).unwrap();
    bytes.into()
}

async fn upload_pdf(
    f: &Fixture,
    book: i64,
    bytes: axum::body::Bytes,
    expected: StatusCode,
) -> serde_json::Value {
    let request = Request::post(format!(
        "/api/admin/v1/books/{book}/replacements/pdf?note=Corrected%20pages"
    ))
    .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
    .header(header::CONTENT_TYPE, "application/pdf");
    let (parts, body) = send(f, request, Body::from(bytes)).await;
    assert_eq!(parts.status, expected, "{}", String::from_utf8_lossy(&body));
    serde_json::from_slice(&body).unwrap()
}

async fn replacement_proposals() {
    let f = fixture();
    let library = f.dir.path().join("library");
    let path = library.join("Unknown/Book One (10)/Book One - Unknown.pdf");
    let original = pdf(90);
    let candidate = pdf(120);
    let old_hash = hex::encode(Sha256::digest(&original));
    let new_hash = hex::encode(Sha256::digest(&candidate));
    std::fs::write(&path, &original).unwrap();
    let meta = Connection::open(&f.metadata).unwrap();
    meta.execute(
        "UPDATE data SET uncompressed_size=? WHERE book=10",
        [original.len() as i64],
    )
    .unwrap();
    meta.execute("DELETE FROM data WHERE book=11", []).unwrap();
    fixity::record_path(&f.app_db, &library, 10, "PDF", &path);
    let db = fixity::open(&f.app_db).unwrap();
    let baseline = || fixity::record_of(&db, 10, "PDF").unwrap().unwrap().sha256;
    let status = |id: i64| {
        db.query_row("SELECT status FROM agent_change WHERE id=?", [id], |row| {
            row.get::<_, String>(0)
        })
        .unwrap()
    };
    assert_eq!(baseline(), old_hash);
    let (parts, _) = send(
        &f,
        Request::post("/api/admin/v1/books/10/replacements/pdf"),
        Body::from(candidate.clone()),
    )
    .await;
    assert_eq!(parts.status, StatusCode::UNAUTHORIZED);
    upload_pdf(
        &f,
        10,
        "%PDF-1.5\ninvalid\n%%EOF".into(),
        StatusCode::BAD_REQUEST,
    )
    .await;
    upload_pdf(&f, 10, original.clone(), StatusCode::BAD_REQUEST).await;
    for book in [11, 999] {
        upload_pdf(&f, book, candidate.clone(), StatusCode::NOT_FOUND).await;
    }
    assert_eq!(
        db.query_row("SELECT count(*) FROM agent_change", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );

    let admin = login(&f, "adminzxc").await;
    let csrf = session_csrf(&f, &admin).await;
    let editor = login(&f, "editor").await;
    let review = async |action: &str, fields: &str| {
        call(
            &f,
            "POST",
            &format!("/admin/agent-changes/{action}"),
            None,
            Some(&admin),
            Some(format!("csrf_token={csrf}{fields}")),
        )
        .await
    };
    let propose = async |bytes| {
        upload_pdf(&f, 10, bytes, StatusCode::CREATED).await["id"]
            .as_i64()
            .unwrap()
    };
    let files = f.dir.path().join("agent-files");
    let rejected = propose(candidate.clone()).await;
    review(&format!("{rejected}/reject"), "").await;
    assert_eq!(status(rejected), "rejected");
    assert!(!files.join(format!("{rejected}.pending")).exists());
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert_eq!(baseline(), old_hash);

    let id = propose(candidate.clone()).await;
    let (changes, note): (String, String) = db
        .query_row(
            "SELECT changes, note FROM agent_change WHERE id=?",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(note, "Corrected pages");
    assert_eq!(
        agent_json(&changes)["replacement"],
        serde_json::json!({
            "format": "PDF", "size": candidate.len(), "sha256": new_hash,
            "previous_size": original.len(), "previous_sha256": old_hash
        })
    );
    let uri = format!("/admin/agent-changes/{id}/file");
    let anonymous = call(&f, "GET", &uri, Some(TOKEN), None, None).await;
    assert!(anonymous.location().starts_with("/login"));
    let denied = call(&f, "GET", &uri, None, Some(&editor), None).await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN);
    let request = Request::get(&uri).header(header::COOKIE, &admin);
    let (parts, bytes) = send(&f, request, Body::empty()).await;
    assert_eq!(parts.status, StatusCode::OK);
    assert_eq!(
        parts.headers[header::CONTENT_TYPE],
        "application/octet-stream"
    );
    assert!(
        parts.headers[header::CONTENT_DISPOSITION]
            .to_str()
            .unwrap()
            .starts_with("attachment")
    );
    assert_eq!(bytes, candidate);

    for scope in [format!("&scope=selected&ids={id}"), "&scope=all".to_owned()] {
        let reply = review("apply", &scope).await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER);
        assert_eq!(status(id), "pending");
    }
    // Bulk: ticked files without the confirmation change nothing; "all" skips anything newer than `until`.
    let reply = review("apply", &format!("&scope=selected&ids={id}")).await;
    assert!(reply.location().contains("?error=replace"));
    let older = id - 1;
    review("apply", &format!("&scope=all&replace=yes&until={older}")).await;
    review("apply", "&scope=all&replace=yes").await;
    assert_eq!(status(id), "pending");
    assert_eq!(std::fs::read(&path).unwrap(), original);

    let approve = format!("{id}/approve");
    let reply = review(&approve, "").await;
    assert!(reply.location().contains("?error=replace"));
    assert_eq!(status(id), "pending");
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert_eq!(baseline(), old_hash);
    let reply = review(&approve, "&replace=yes").await;
    assert_eq!(status(id), "applied", "{}", reply.location());
    assert_eq!(std::fs::read(&path).unwrap(), candidate);
    assert_eq!(baseline(), new_hash);
    assert!(
        std::fs::read_dir(&files).unwrap().any(|entry| {
            std::fs::read(entry.unwrap().path()).is_ok_and(|bytes| bytes == original)
        }),
        "the original PDF must be retained"
    );
    let previous: String = db
        .query_row(
            "SELECT previous_sha256 FROM fixity_file WHERE book_id=10 AND format='PDF'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(previous, old_hash);
    let size: i64 = meta
        .query_row(
            "SELECT uncompressed_size FROM data WHERE book=10 AND format='PDF'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(size, candidate.len() as i64);

    // A legitimate, rebaselined edit of the same size still invalidates an earlier proposal.
    let stale = propose(original).await;
    let revised = pdf(130);
    assert_eq!(revised.len(), candidate.len());
    std::fs::write(&path, &revised).unwrap();
    fixity::record_path(&f.app_db, &library, 10, "PDF", &path);
    let reply = review(&format!("{stale}/approve"), "&replace=yes").await;
    assert!(reply.location().contains("?error=failed"));
    assert_eq!(status(stale), "failed");
    assert_eq!(std::fs::read(&path).unwrap(), revised);
    assert_eq!(baseline(), hex::encode(Sha256::digest(&revised)));

    use std::io::{Cursor, Write};
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, body) in [
        ("mimetype", "application/epub+zip"),
        (
            "META-INF/container.xml",
            r#"<container><rootfiles><rootfile full-path="book.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#,
        ),
        (
            "book.opf",
            r#"<package><metadata/><manifest><item id="c" href="c.xhtml" media-type="application/xhtml+xml"/></manifest><spine><itemref idref="c"/></spine></package>"#,
        ),
        ("c.xhtml", "<html><body>Corrected</body></html>"),
    ] {
        zip.start_file(
            name,
            zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored),
        )
        .unwrap();
        zip.write_all(body.as_bytes()).unwrap();
    }
    let epub = zip.finish().unwrap().into_inner();
    let target = path.with_extension("epub");
    std::fs::write(&target, b"old").unwrap();
    meta.execute("INSERT INTO data (book, format, name, uncompressed_size) VALUES (10,'EPUB','Book One - Unknown',3)", []).unwrap();
    let req = Request::post("/api/admin/v1/books/10/replacements/epub")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"));
    let (parts, body) = send(&f, req, Body::from(epub.clone())).await;
    assert_eq!(parts.status, StatusCode::CREATED, "{:?}", body);
    let id = serde_json::from_slice::<serde_json::Value>(&body).unwrap()["id"]
        .as_i64()
        .unwrap();
    review("apply", &format!("&scope=all&replace=yes&until={id}")).await;
    assert_eq!(status(id), "applied");
    assert_eq!(std::fs::read(&target).unwrap(), epub);
    // And a ticked one with the confirmation.
    std::fs::write(&target, b"old").unwrap();
    fixity::record_path(&f.app_db, &library, 10, "EPUB", &target);
    let req = Request::post("/api/admin/v1/books/10/replacements/epub")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"));
    let (parts, body) = send(&f, req, Body::from(epub.clone())).await;
    assert_eq!(parts.status, StatusCode::CREATED, "{:?}", body);
    let id = serde_json::from_slice::<serde_json::Value>(&body).unwrap()["id"]
        .as_i64()
        .unwrap();
    review("apply", &format!("&scope=selected&ids={id}&replace=yes")).await;
    assert_eq!(status(id), "applied");
    assert_eq!(std::fs::read(&target).unwrap(), epub);
    assert_eq!(std::fs::read(path).unwrap(), revised);
}
