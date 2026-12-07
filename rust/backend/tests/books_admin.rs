//! The book manager (`/admin/books`) through the router: access, search, save, bulk actions including merge/delete, CSRF
//! and audit rows. All database and library fixtures are temporary; nothing here touches the production `library/`.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use rusqlite::Connection;
use std::sync::Arc;
use taratsa_backend::{AppState, router};
use tempfile::TempDir;
use tower::ServiceExt;

const KEY: &[u8] = b"fixture-secret-key-for-the-author-tests";
/// `werkzeug.security.generate_password_hash("correct horse")`.
const PASSWORD_HASH: &str = "scrypt:32768:8:1$1yLzFeV2rbxMEaDC$948a24aa72cd2c4e8a079a0417a5140870e49c11175916e081f85da20862a206b2b8a881e821aa50c92e5d6405bdd39939e36c2ee9463a9f93cf6a8e474d0180";

struct Fixture {
    #[allow(dead_code)]
    dir: TempDir,
    app: axum::Router,
    app_db: std::path::PathBuf,
    metadata: std::path::PathBuf,
}

fn fixture() -> Fixture {
    let dir = TempDir::new().unwrap();
    let library = dir.path().join("library");
    std::fs::create_dir_all(&library).unwrap();
    for (path, file) in [
        ("abc/Solo (10)", "Solo.pdf"),
        ("abc/Second (11)", "Second.epub"),
        ("Other Person/Unrelated (12)", "Unrelated.pdf"),
    ] {
        std::fs::create_dir_all(library.join(path)).unwrap();
        std::fs::write(library.join(path).join(file), b"x").unwrap();
    }
    let metadata = library.join("metadata.db");
    let meta = Connection::open(&metadata).unwrap();
    meta.execute_batch(
        "CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT NOT NULL COLLATE NOCASE, sort TEXT, author_sort TEXT,
            last_modified TIMESTAMP, path TEXT, timestamp TIMESTAMP, series_index REAL DEFAULT 1,
            pubdate TIMESTAMP DEFAULT '0101-01-01 00:00:00.000000', has_cover INTEGER DEFAULT 0);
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
         INSERT INTO identifiers (book, type, val) VALUES (10, 'isbn', '111'), (10, 'doi', '10.1/x');
         INSERT INTO comments (book, text) VALUES (10, '<p>Old note</p>');
         INSERT INTO tags VALUES (1, 'Sejarah'), (2, 'Sastra');
         INSERT INTO books_tags_link (book, tag) VALUES (10, 1), (11, 1), (12, 2);
         INSERT INTO publishers VALUES (1, 'Penerbit Satu', NULL);
         INSERT INTO languages VALUES (1, 'ind');
         INSERT INTO books_languages_link (book, lang_code) VALUES (10, 1);
         INSERT INTO authors VALUES (1, 'abc', 'abc', ''), (2, 'Other Person', 'Person, Other', '');
         INSERT INTO books (id, title, author_sort, last_modified, path, timestamp) VALUES
            (10, 'Solo <b>', 'abc', '2020-01-01 00:00:00', 'abc/Solo (10)', '2020-01-03'),
            (11, 'Second', 'abc', '2020-01-01 00:00:00', 'abc/Second (11)', '2020-01-02'),
            (12, 'Unrelated', 'Person, Other', '2020-01-01 00:00:00', 'Other Person/Unrelated (12)', '2020-01-01');
         INSERT INTO data (book, format, uncompressed_size, name) VALUES
            (10, 'PDF', 3, 'Solo'), (11, 'EPUB', 3, 'Second'), (12, 'PDF', 3, 'Unrelated');
         INSERT INTO books_authors_link (book, author) VALUES (10,1),(11,1),(12,2);",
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
         CREATE TABLE user (id INTEGER PRIMARY KEY, name TEXT, email TEXT, password TEXT, role INTEGER,
            default_language TEXT, denied_tags TEXT, allowed_tags TEXT,
            twofa_secret TEXT, twofa_last_step INTEGER, twofa_recovery TEXT, twofa_enabled_at TEXT,
            sidebar_view INTEGER, locale TEXT);
         CREATE TABLE user_session (id INTEGER PRIMARY KEY, user_id INTEGER, session_key VARCHAR,
            random VARCHAR, expiry INTEGER);
         CREATE TABLE archived_book (id INTEGER PRIMARY KEY, user_id INTEGER, book_id INTEGER, is_archived BOOLEAN, last_modified DATETIME);
         CREATE TABLE kobo_synced_books (id INTEGER PRIMARY KEY, user_id INTEGER, book_id INTEGER);
         INSERT INTO kobo_synced_books (user_id, book_id) VALUES (1, 10), (2, 10);
         CREATE TABLE thumbnail (id INTEGER PRIMARY KEY, entity_id INTEGER, type SMALLINT, resolution SMALLINT);
         CREATE TABLE audit_log (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, action VARCHAR(64) NOT NULL,
            resource_type VARCHAR(64) NOT NULL, resource_id VARCHAR, details VARCHAR, ip_address VARCHAR,
            created DATETIME);
         CREATE TABLE flask_settings (id INTEGER PRIMARY KEY, flask_session_key BLOB);
         INSERT INTO settings VALUES (0, 0, 0, '', '', '{library}', 0, '', 'https://stats.example', 'Pustaka', 1, 0, 0, '', 0, 0, 'mail.example.org', 30);
         INSERT INTO flask_settings (flask_session_key) VALUES (x'{key}');
         INSERT INTO user VALUES (1, 'adminzxc', 'a@example.org', '{hash}', 479, 'all', '', '', NULL, NULL, NULL, NULL, 0, '');
         INSERT INTO user VALUES (4, 'hermes', 'h@example.org', '{hash}', 260, 'all', '', '', NULL, NULL, NULL, NULL, 0, '');
         INSERT INTO user VALUES (2, 'Guest', '', '', 290, 'id', '', '', NULL, NULL, NULL, NULL, 0, '');
         INSERT INTO user VALUES (6, 'plain', 'p@example.org', '{hash}', 2, 'id', '', '', NULL, NULL, NULL, NULL, 0, '');
         INSERT INTO user VALUES (7, 'editor', 'e@example.org', '{hash}', 8, 'all', '', '', NULL, NULL, NULL, NULL, 0, '');",
        library = library.display(),
        key = hex::encode(KEY),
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
    cookie: Option<&str>,
    body: Option<String>,
) -> Reply {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "pustaka.example")
        .header(header::USER_AGENT, "author-tests")
        .header("x-forwarded-for", "203.0.113.9");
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

/// Log in through the real form and return the minted session cookie.
async fn login(f: &Fixture, user: &str) -> String {
    let page = call(f, "GET", "/login", None, None).await;
    let cookie = page.cookie_pair().expect("anonymous session");
    let token = page.csrf();
    let reply = call(
        f,
        "POST",
        "/login",
        Some(&cookie),
        Some(format!(
            "username={user}&password=correct+horse&csrf_token={token}&next=%2F"
        )),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FOUND, "{}", reply.body);
    reply.cookie_pair().expect("the logged-in session")
}

fn lib_file(f: &Fixture, rel: &str) -> bool {
    f.metadata.parent().unwrap().join(rel).is_file()
}

#[tokio::test]
async fn the_manager_is_for_editors_and_lists_newest_first() {
    let f = fixture();
    let anonymous = call(&f, "GET", "/admin/books", None, None).await;
    assert_eq!(anonymous.status, StatusCode::SEE_OTHER);
    assert!(anonymous.location().starts_with("/login?next="));

    let uploader = login(&f, "hermes").await;
    assert_eq!(
        call(&f, "GET", "/admin/books", Some(&uploader), None)
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(&f, "GET", "/admin/books/10/title", Some(&uploader), None)
            .await
            .status,
        StatusCode::FORBIDDEN
    );

    let admin = login(&f, "adminzxc").await;
    let page = call(&f, "GET", "/admin/books", Some(&admin), None).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(
        page.body.contains("hx-headers=") && page.body.contains("X-CSRFToken"),
        "htmx carries the CSRF token"
    );
    assert!(
        page.body.contains("/admin/authors"),
        "the admin gets the rename link"
    );
    assert!(page.body.contains("3 buku"), "{}", page.body);
    let (solo, second, unrelated) = (
        page.body.find("book-10").unwrap(),
        page.body.find("book-11").unwrap(),
        page.body.find("book-12").unwrap(),
    );
    assert!(
        solo < second && second < unrelated,
        "newest first (timestamp)"
    );
    assert!(page.body.contains("href=\"/admin/book/10\">"));
    // ONE document: the manager's body was once wrapped in the layout twice, which showed the navbar (and every other
    // piece of chrome) two times.
    for (needle, name) in [
        ("<!doctype html>", "doctype"),
        ("<html", "html element"),
        ("<body", "body"),
        ("<header", "header"),
        ("<nav", "nav"),
        ("<footer", "footer"),
    ] {
        assert_eq!(
            page.body.to_ascii_lowercase().matches(needle).count(),
            1,
            "exactly one {name} on /admin/books"
        );
    }
    assert_eq!(page.body.matches("id=\"plain-upload-panel\"").count(), 1);
}

#[tokio::test]
async fn search_matches_title_author_and_tag_and_reports_no_results() {
    let f = fixture();
    let admin = login(&f, "adminzxc").await;
    let by_title = call(&f, "GET", "/admin/books/rows?q=second", Some(&admin), None).await;
    assert!(
        by_title.body.contains("book-11") && !by_title.body.contains("book-10"),
        "{}",
        by_title.body
    );
    let by_author = call(
        &f,
        "GET",
        "/admin/books/rows?q=other+person",
        Some(&admin),
        None,
    )
    .await;
    assert!(by_author.body.contains("book-12") && !by_author.body.contains("book-11"));
    let by_tag = call(&f, "GET", "/admin/books/rows?q=sejarah", Some(&admin), None).await;
    assert!(
        by_tag.body.contains("book-10")
            && by_tag.body.contains("book-11")
            && !by_tag.body.contains("book-12")
    );
    let none = call(&f, "GET", "/admin/books/rows?q=zzzz", Some(&admin), None).await;
    assert!(none.body.contains("Tidak ada hasil"), "{}", none.body);
}

#[tokio::test]
async fn numeric_query_finds_one_book_for_the_full_editor_link() {
    let f = fixture();
    let admin = login(&f, "adminzxc").await;
    let rows = call(&f, "GET", "/admin/books/rows?q=11", Some(&admin), None).await;
    assert_eq!(rows.status, StatusCode::OK, "{}", rows.body);
    assert!(rows.body.contains("book-11"), "{}", rows.body);
    assert!(!rows.body.contains("book-10") && !rows.body.contains("book-12"));
}

#[tokio::test]
async fn saving_a_title_moves_the_folder_updates_the_cell_and_writes_an_audit_row() {
    let f = fixture();
    let admin = login(&f, "adminzxc").await;
    let csrf = call(&f, "GET", "/login", None, None).await; // any page; the token comes from the manager itself
    drop(csrf);
    let page = call(&f, "GET", "/admin/books", Some(&admin), None).await;
    let token = page
        .body
        .split("X-CSRFToken\":\"")
        .nth(1)
        .or_else(|| page.body.split("X-CSRFToken\":\"").nth(1))
        .map_or_else(String::new, |rest| {
            rest.split('"')
                .next()
                .unwrap_or("")
                .trim_end_matches('\\')
                .to_owned()
        });

    // without the token nothing is written
    let refused = call(
        &f,
        "POST",
        "/admin/books/11/title",
        Some(&admin),
        Some("value=Renamed".into()),
    )
    .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert!(lib_file(&f, "abc/Second (11)/Second.epub"));

    let saved = call(
        &f,
        "POST",
        "/admin/books/11/title",
        Some(&admin),
        Some(format!("value=Renamed+Title&csrf_token={token}")),
    )
    .await;
    assert_eq!(saved.status, StatusCode::OK, "{}", saved.body);
    assert!(
        saved.body.contains("Renamed Title"),
        "the display cell comes back: {}",
        saved.body
    );
    assert!(
        lib_file(&f, "abc/Renamed Title (11)/Renamed Title - abc.epub"),
        "folder and file were renamed"
    );
    assert!(!lib_file(&f, "abc/Second (11)/Second.epub"));
    let (path, title): (String, String) = Connection::open(&f.metadata)
        .unwrap()
        .query_row("SELECT path, title FROM books WHERE id = 11", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(
        (path.as_str(), title.as_str()),
        ("abc/Renamed Title (11)", "Renamed Title")
    );
    let audit: (String, String, String) = Connection::open(&f.app_db)
        .unwrap()
        .query_row(
            "SELECT action, resource_type, resource_id FROM audit_log WHERE user_id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(audit, ("edit".into(), "book".into(), "11".into()));
}

#[tokio::test]
async fn a_failed_save_shows_the_form_again_with_the_message_and_changes_nothing() {
    let f = fixture();
    let admin = login(&f, "adminzxc").await;
    let page = call(&f, "GET", "/admin/books", Some(&admin), None).await;
    let token = page
        .body
        .split("X-CSRFToken")
        .nth(1)
        .unwrap()
        .split(['"', '\\'])
        .find(|s| s.len() > 20)
        .unwrap()
        .to_owned();
    let reply = call(
        &f,
        "POST",
        "/admin/books/10/languages",
        Some(&admin),
        Some(format!("value=Klingonese&csrf_token={token}")),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(
        reply
            .body
            .contains("Invalid languages in request: klingonese"),
        "{}",
        reply.body
    );
    assert!(
        reply.body.contains("hx-post=\"/admin/books/10/languages\""),
        "the form is shown again"
    );
    assert!(
        reply.body.contains("value=\"Klingonese\""),
        "what was typed is kept"
    );
}

#[tokio::test]
async fn bulk_set_needs_confirmation_and_archive_runs_directly() {
    let f = fixture();
    let admin = login(&f, "adminzxc").await;
    let page = call(&f, "GET", "/admin/books", Some(&admin), None).await;
    let token = page
        .body
        .split("X-CSRFToken")
        .nth(1)
        .unwrap()
        .split(['"', '\\'])
        .find(|s| s.len() > 20)
        .unwrap()
        .to_owned();

    let preview = call(
        &f,
        "POST",
        "/admin/books/bulk/preview",
        Some(&admin),
        Some("action=set&field=tags&value=baru&ids=10&ids=11&ids=999".into()),
    )
    .await;
    assert_eq!(preview.status, StatusCode::OK);
    assert!(
        preview.body.contains("name=\"confirm\" value=\"yes\""),
        "{}",
        preview.body
    );
    assert!(
        preview.body.contains("1 buku terpilih tidak tersedia"),
        "the unknown id is counted as left out: {}",
        preview.body
    );

    // a bare run is refused: no confirm field, nothing written
    let bare = call(
        &f,
        "POST",
        "/admin/books/bulk/run",
        Some(&admin),
        Some(format!(
            "action=set&field=tags&value=baru&ids=10&csrf_token={token}"
        )),
    )
    .await;
    assert!(bare.body.contains("dikonfirmasi"), "{}", bare.body);
    let tags = |f: &Fixture| -> i64 {
        Connection::open(&f.metadata)
            .unwrap()
            .query_row("SELECT count(*) FROM tags WHERE name = 'baru'", [], |r| {
                r.get(0)
            })
            .unwrap()
    };
    assert_eq!(tags(&f), 0);

    let run = call(
        &f,
        "POST",
        "/admin/books/bulk/run",
        Some(&admin),
        Some(format!(
            "action=set&confirm=yes&field=tags&value=baru&ids=10&ids=11&csrf_token={token}"
        )),
    )
    .await;
    assert!(run.body.contains("2 buku"), "{}", run.body);
    assert_eq!(run.headers["hx-trigger"], "books-changed");
    assert_eq!(tags(&f), 1);

    let archived = call(
        &f,
        "POST",
        "/admin/books/bulk/run",
        Some(&admin),
        Some(format!("action=archive&ids=10&csrf_token={token}")),
    )
    .await;
    assert!(
        archived.body.contains("1 buku diarsipkan"),
        "{}",
        archived.body
    );
    let flag: bool = Connection::open(&f.app_db)
        .unwrap()
        .query_row(
            "SELECT is_archived FROM archived_book WHERE user_id = 1 AND book_id = 10",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(flag);
    let synced: i64 = Connection::open(&f.app_db)
        .unwrap()
        .query_row(
            "SELECT count(*) FROM kobo_synced_books WHERE book_id = 10",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        synced, 1,
        "archiving drops only this account's Kobo sync row"
    );
}

#[tokio::test]
async fn read_actions_are_retired_and_delete_is_answered_here() {
    let f = fixture();
    let admin = login(&f, "adminzxc").await;
    let page = call(&f, "GET", "/admin/books", Some(&admin), None).await;
    let token = page
        .body
        .split("X-CSRFToken")
        .nth(1)
        .unwrap()
        .split(['"', '\\'])
        .find(|s| s.len() > 20)
        .unwrap()
        .to_owned();
    // Read/unread rows were retired: an unknown action is a 400, and nothing reaches the proxy (502).
    for (action, extra) in [("read", ""), ("unread", "")] {
        let body = format!("action={action}&confirm=yes&ids=10&ids=11{extra}&csrf_token={token}");
        let reply = call(
            &f,
            "POST",
            "/admin/books/bulk/run",
            Some(&admin),
            Some(body),
        )
        .await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{action}");
    }
    let preview = call(
        &f,
        "POST",
        "/admin/books/bulk/preview",
        Some(&admin),
        Some("action=delete&ids=10&ids=11&ids=999".into()),
    )
    .await;
    assert_eq!(preview.status, StatusCode::OK, "{}", preview.body);
    assert!(preview.body.contains("name=\"action\" value=\"delete\""));
    assert!(preview.body.contains("name=\"ids\" value=\"10\""));
    assert!(!preview.body.contains("value=\"999\""));
    assert!(preview.body.contains("1 buku terpilih tidak tersedia"));
    let delete = call(
        &f,
        "POST",
        "/admin/books/bulk/run",
        Some(&admin),
        Some(format!(
            "action=delete&confirm=yes&ids=10&ids=11&csrf_token={token}"
        )),
    )
    .await;
    assert_eq!(delete.status, StatusCode::OK, "{}", delete.body);
    assert!(delete.body.contains("2 buku dihapus"), "{}", delete.body);
    assert_eq!(delete.headers["hx-trigger"], "books-changed");
    let conn = Connection::open(&f.metadata).unwrap();
    let left: i64 = conn
        .query_row("SELECT count(*) FROM books WHERE id IN (10,11)", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(left, 0, "both catalogue rows are gone");
    assert!(
        !lib_file(&f, "abc/Solo (10)/Solo.pdf"),
        "the folder is gone"
    );
    assert!(
        !std::path::Path::new(&f.metadata.parent().unwrap().join("abc")).exists(),
        "the emptied author folder is gone"
    );
    let audits: i64 = Connection::open(&f.app_db)
        .unwrap()
        .query_row(
            "SELECT count(*) FROM audit_log WHERE action = 'delete'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(audits, 2, "one audit row per deleted book");
}

#[tokio::test]
async fn merge_copies_only_missing_formats_then_deletes_sources_and_audits() {
    let f = fixture();
    // book #11 has EPUB; #10 has PDF, so keep #10 and copy Second.epub over first.
    let admin = login(&f, "adminzxc").await;
    let page = call(&f, "GET", "/admin/books", Some(&admin), None).await;
    let token = page
        .body
        .split("X-CSRFToken")
        .nth(1)
        .unwrap()
        .split(['"', '\\'])
        .find(|s| s.len() > 20)
        .unwrap()
        .to_owned();
    let preview = call(
        &f,
        "POST",
        "/admin/books/bulk/preview",
        Some(&admin),
        Some("action=merge&ids=10&ids=11&ids=999".into()),
    )
    .await;
    assert_eq!(preview.status, StatusCode::OK);
    assert!(preview.body.contains("name=\"keep\""), "{}", preview.body);
    assert!(
        preview.body.contains("value=\"10\" checked")
            || preview.body.contains("value=\"10\" required checked"),
        "first selected book is the default keep choice"
    );
    assert!(
        preview.body.contains("name=\"confirm\" value=\"yes\""),
        "the merge preview carries the confirmation field"
    );
    assert!(
        preview.body.contains("1 buku terpilih tidak tersedia"),
        "{}",
        preview.body
    );
    assert_eq!(
        call(
            &f,
            "POST",
            "/admin/books/bulk/run",
            Some(&admin),
            Some(format!(
                "action=merge&ids=10&ids=11&keep=10&csrf_token={token}"
            ))
        )
        .await
        .status,
        StatusCode::OK,
        "bare merge is refused in the response body"
    );

    let invalid_keep = call(
        &f,
        "POST",
        "/admin/books/bulk/run",
        Some(&admin),
        Some(format!(
            "action=merge&confirm=yes&ids=10&ids=11&keep=12&csrf_token={token}"
        )),
    )
    .await;
    assert!(
        invalid_keep.body.contains("buku yang akan dipertahankan"),
        "the kept book must be one of the selected books: {}",
        invalid_keep.body
    );
    assert!(lib_file(&f, "abc/Second (11)/Second.epub"));
    assert!(!lib_file(&f, "abc/Solo (10)/Solo _b_ - abc.epub"));

    let merged = call(
        &f,
        "POST",
        "/admin/books/bulk/run",
        Some(&admin),
        Some(format!(
            "action=merge&confirm=yes&ids=10&ids=11&keep=10&csrf_token={token}"
        )),
    )
    .await;
    assert!(
        merged.body.contains("1 buku digabungkan ke #10"),
        "{}",
        merged.body
    );
    assert_eq!(merged.headers["hx-trigger"], "books-changed");
    assert!(
        !lib_file(&f, "abc/Solo (10)/Second - Solo.pdf"),
        "same-format source file is NOT copied"
    );
    assert!(
        lib_file(&f, "abc/Solo (10)/Solo _b_ - abc.epub"),
        "missing EPUB was copied to the target"
    );
    assert!(
        !f.metadata
            .parent()
            .unwrap()
            .join("abc/Second (11)")
            .exists(),
        "source folder deleted after copy"
    );
    let conn = Connection::open(&f.metadata).unwrap();
    let formats: Vec<(String, String)> = conn
        .prepare("SELECT format, name FROM data WHERE book=10 ORDER BY format")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        formats,
        vec![
            ("EPUB".into(), "Solo _b_ - abc".into()),
            ("PDF".into(), "Solo".into())
        ]
    );
    let source: i64 = conn
        .query_row("SELECT count(*) FROM books WHERE id=11", [], |r| r.get(0))
        .unwrap();
    assert_eq!(source, 0);
    let audit: (String, String, String) = Connection::open(&f.app_db)
        .unwrap()
        .query_row(
            "SELECT action, resource_type, details FROM audit_log WHERE action='merge'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        audit,
        (
            "merge".into(),
            "book".into(),
            "Merged book 11 into 10".into()
        )
    );
}

#[tokio::test]
async fn a_merge_source_with_a_missing_format_is_not_deleted() {
    let f = fixture();
    let admin = login(&f, "adminzxc").await;
    let page = call(&f, "GET", "/admin/books", Some(&admin), None).await;
    let token = page
        .body
        .split("X-CSRFToken")
        .nth(1)
        .unwrap()
        .split(['"', '\\'])
        .find(|s| s.len() > 20)
        .unwrap()
        .to_owned();
    // source #11 has a data row naming `Second.epub`; remove only the file. It must remain when the copy fails.
    std::fs::remove_file(
        f.metadata
            .parent()
            .unwrap()
            .join("abc/Second (11)/Second.epub"),
    )
    .unwrap();
    let merged = call(
        &f,
        "POST",
        "/admin/books/bulk/run",
        Some(&admin),
        Some(format!(
            "action=merge&confirm=yes&ids=10&ids=11&keep=10&csrf_token={token}"
        )),
    )
    .await;
    assert!(merged.body.contains("No such file"), "{}", merged.body);
    let conn = Connection::open(&f.metadata).unwrap();
    assert_eq!(
        conn.query_row("SELECT count(*) FROM books WHERE id=11", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        1,
        "source row left"
    );
    assert!(
        f.metadata
            .parent()
            .unwrap()
            .join("abc/Second (11)")
            .exists(),
        "source folder left"
    );
    assert_eq!(
        conn.query_row(
            "SELECT count(*) FROM data WHERE book=10 AND format='EPUB'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0,
        "no dangling target format"
    );
}
#[tokio::test]
async fn a_merge_partial_copy_failure_removes_only_files_created_by_that_merge() {
    let f = fixture();
    let target = f.metadata.parent().unwrap().join("abc/Solo (10)");
    std::fs::write(target.join("Solo _b_ - abc.epub"), b"stale target").unwrap();
    let admin = login(&f, "adminzxc").await;
    let page = call(&f, "GET", "/admin/books", Some(&admin), None).await;
    let token = page
        .body
        .split("X-CSRFToken")
        .nth(1)
        .unwrap()
        .split(['"', '\\'])
        .find(|s| s.len() > 20)
        .unwrap()
        .to_owned();

    let merged = call(
        &f,
        "POST",
        "/admin/books/bulk/run",
        Some(&admin),
        Some(format!(
            "action=merge&confirm=yes&ids=10&ids=11&keep=10&csrf_token={token}"
        )),
    )
    .await;
    assert!(merged.body.contains("File exists"), "{}", merged.body);
    assert_eq!(
        std::fs::read(target.join("Solo _b_ - abc.epub")).unwrap(),
        b"stale target"
    );
    assert!(
        std::fs::read(
            f.metadata
                .parent()
                .unwrap()
                .join("abc/Second (11)/Second.epub")
        )
        .is_ok()
    );
    let conn = Connection::open(&f.metadata).unwrap();
    assert_eq!(
        conn.query_row("SELECT count(*) FROM books WHERE id=11", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        conn.query_row(
            "SELECT count(*) FROM data WHERE book=10 AND format='EPUB'",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
}

#[tokio::test]
async fn a_delete_without_the_role_or_the_confirmation_changes_nothing() {
    let f = fixture();
    verify_delete_guards(&f).await;
}

async fn verify_delete_guards(f: &Fixture) {
    let admin = login(f, "adminzxc").await;
    let page = call(f, "GET", "/admin/books", Some(&admin), None).await;
    let token = page
        .body
        .split("X-CSRFToken")
        .nth(1)
        .unwrap()
        .split(['"', '\\'])
        .find(|s| s.len() > 20)
        .unwrap()
        .to_owned();
    // a bare run (no confirm) never deletes
    let bare = call(
        f,
        "POST",
        "/admin/books/bulk/run",
        Some(&admin),
        Some(format!("action=delete&ids=10&csrf_token={token}")),
    )
    .await;
    assert!(bare.body.contains("dikonfirmasi"), "{}", bare.body);
    assert!(lib_file(f, "abc/Solo (10)/Solo.pdf"));
    // An editor without ROLE_DELETE_BOOKS is refused even when confirmed.
    let plain = login(f, "editor").await;
    let page = call(f, "GET", "/admin/books", Some(&plain), None).await;
    let token = page
        .body
        .split("X-CSRFToken")
        .nth(1)
        .unwrap()
        .split(['"', '\\'])
        .find(|s| s.len() > 20)
        .unwrap()
        .to_owned();
    let denied = call(
        f,
        "POST",
        "/admin/books/bulk/run",
        Some(&plain),
        Some(format!(
            "action=delete&confirm=yes&ids=10&csrf_token={token}"
        )),
    )
    .await;
    assert!(denied.body.contains("izin"), "{}", denied.body);
    assert!(lib_file(f, "abc/Solo (10)/Solo.pdf"));
    let invalid_merge = call(
        f,
        "POST",
        "/admin/books/bulk/run",
        Some(&plain),
        Some(format!(
            "action=merge&confirm=yes&ids=10&ids=11&keep=10&csrf_token={token}"
        )),
    )
    .await;
    assert!(
        invalid_merge.body.contains("izin"),
        "{}",
        invalid_merge.body
    );
    assert!(lib_file(f, "abc/Solo (10)/Solo.pdf"));
    assert!(lib_file(f, "abc/Second (11)/Second.epub"));
}

/// The manager's CSRF token, as htmx reads it from `hx-headers`.
async fn manager_csrf(f: &Fixture, cookie: &str) -> String {
    let page = call(f, "GET", "/admin/books", Some(cookie), None).await;
    page.body
        .split("X-CSRFToken")
        .nth(1)
        .unwrap()
        .split(['"', '\\'])
        .find(|s| s.len() > 20)
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn pasting_ids_previews_the_visible_books_and_deletes_on_confirmation() {
    let f = fixture();
    let admin = login(&f, "adminzxc").await;
    let page = call(&f, "GET", "/admin/books", Some(&admin), None).await;
    assert!(page.body.contains("id=\"bulk-ids\""), "{}", page.body);
    assert!(page.body.contains("name=\"ids_text\""), "{}", page.body);
    assert!(
        page.body.contains("hx-vals='{\"action\": \"delete_ids\"}'"),
        "the paste button runs the delete preview: {}",
        page.body
    );
    assert!(
        page.body.contains("hx-vals='{\"action\": \"delete\"}'"),
        "the checkbox delete button is unchanged: {}",
        page.body
    );

    let preview = call(
        &f,
        "POST",
        "/admin/books/bulk/preview",
        Some(&admin),
        Some("action=delete_ids&ids_text=10%2C%2011%0A999".to_owned()),
    )
    .await;
    assert_eq!(preview.status, StatusCode::OK, "{}", preview.body);
    assert!(preview.body.contains("name=\"action\" value=\"delete\""));
    assert!(preview.body.contains("name=\"confirm\" value=\"yes\""));
    assert!(preview.body.contains("name=\"ids\" value=\"10\""));
    assert!(preview.body.contains("name=\"ids\" value=\"11\""));
    assert!(
        !preview.body.contains("value=\"999\""),
        "an unknown id is left out of the confirmation: {}",
        preview.body
    );
    assert!(preview.body.contains("Solo") && preview.body.contains("Second"));
    assert!(
        preview.body.contains("1 buku terpilih tidak tersedia"),
        "{}",
        preview.body
    );

    let token = manager_csrf(&f, &admin).await;
    let bare = call(
        &f,
        "POST",
        "/admin/books/bulk/run",
        Some(&admin),
        Some(format!("action=delete&ids=10&ids=11&csrf_token={token}")),
    )
    .await;
    assert!(bare.body.contains("dikonfirmasi"), "{}", bare.body);
    assert!(lib_file(&f, "abc/Solo (10)/Solo.pdf"));
    assert!(lib_file(&f, "abc/Second (11)/Second.epub"));

    let run = call(
        &f,
        "POST",
        "/admin/books/bulk/run",
        Some(&admin),
        Some(format!(
            "action=delete&confirm=yes&ids=10&ids=11&csrf_token={token}"
        )),
    )
    .await;
    assert_eq!(run.status, StatusCode::OK, "{}", run.body);
    assert!(run.body.contains("2 buku dihapus"), "{}", run.body);
    assert_eq!(run.headers["hx-trigger"], "books-changed");
    let conn = Connection::open(&f.metadata).unwrap();
    assert_eq!(
        conn.query_row("SELECT count(*) FROM books WHERE id IN (10,11)", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap(),
        0,
        "both pasted books are deleted"
    );
    assert_eq!(
        conn.query_row("SELECT count(*) FROM books WHERE id = 12", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap(),
        1,
        "the unlisted book stays"
    );
    drop(conn);
    assert!(!lib_file(&f, "abc/Solo (10)/Solo.pdf"));
    assert!(!lib_file(&f, "abc/Second (11)/Second.epub"));
    let audits: i64 = Connection::open(&f.app_db)
        .unwrap()
        .query_row(
            "SELECT count(*) FROM audit_log WHERE action = 'delete'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(audits, 2, "one audit row per deleted book");
}

#[tokio::test]
async fn a_pasted_delete_needs_the_delete_role_and_a_confirmation() {
    let f = fixture();
    let editor = login(&f, "editor").await;
    let page = call(&f, "GET", "/admin/books", Some(&editor), None).await;
    assert!(
        !page.body.contains("id=\"bulk-ids\""),
        "the paste box is hidden without the delete role: {}",
        page.body
    );
    let preview = call(
        &f,
        "POST",
        "/admin/books/bulk/preview",
        Some(&editor),
        Some("action=delete_ids&ids_text=10%2C%2011".to_owned()),
    )
    .await;
    assert_eq!(preview.status, StatusCode::OK, "{}", preview.body);
    assert!(preview.body.contains("izin"), "{}", preview.body);
    assert!(
        !preview.body.contains("name=\"confirm\""),
        "no confirmation without the delete role: {}",
        preview.body
    );
    let token = manager_csrf(&f, &editor).await;
    let confirmed = call(
        &f,
        "POST",
        "/admin/books/bulk/run",
        Some(&editor),
        Some(format!(
            "action=delete&confirm=yes&ids=10&csrf_token={token}"
        )),
    )
    .await;
    assert!(confirmed.body.contains("izin"), "{}", confirmed.body);
    assert!(lib_file(&f, "abc/Solo (10)/Solo.pdf"));

    // A pasted preview's hidden ids still go through the normal confirmation gate.
    let admin = login(&f, "adminzxc").await;
    let token = manager_csrf(&f, &admin).await;
    let bare = call(
        &f,
        "POST",
        "/admin/books/bulk/run",
        Some(&admin),
        Some(format!("action=delete&ids=10&csrf_token={token}")),
    )
    .await;
    assert!(bare.body.contains("dikonfirmasi"), "{}", bare.body);
    assert!(lib_file(&f, "abc/Solo (10)/Solo.pdf"));
}

#[tokio::test]
async fn malformed_or_excess_pasted_ids_are_refused_instead_of_truncated() {
    let f = fixture();
    let admin = login(&f, "adminzxc").await;
    for (ids_text, expected) in [
        ("10, abc", "bukan ID buku berupa angka"),
        ("10; 11", "bukan ID buku berupa angka"),
        ("10, -11", "bukan ID buku berupa angka"),
        ("   ", "setidaknya satu ID buku"),
    ] {
        let mut body = form_urlencoded::Serializer::new(String::new());
        body.append_pair("action", "delete_ids");
        body.append_pair("ids_text", ids_text);
        let reply = call(
            &f,
            "POST",
            "/admin/books/bulk/preview",
            Some(&admin),
            Some(body.finish()),
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK, "{ids_text}");
        assert!(reply.body.contains(expected), "{ids_text}: {}", reply.body);
        assert!(
            !reply.body.contains("name=\"confirm\""),
            "{ids_text} never reaches a confirmation: {}",
            reply.body
        );
    }
    let excess: Vec<String> = (1..=201).map(|id| id.to_string()).collect();
    let mut body = form_urlencoded::Serializer::new(String::new());
    body.append_pair("action", "delete_ids");
    body.append_pair("ids_text", &excess.join(", "));
    let reply = call(
        &f,
        "POST",
        "/admin/books/bulk/preview",
        Some(&admin),
        Some(body.finish()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert!(
        reply.body.contains("paling banyak 200"),
        "the cap is reported, not silently applied: {}",
        reply.body
    );
    assert!(
        !reply.body.contains("name=\"confirm\""),
        "an over-limit paste is refused whole: {}",
        reply.body
    );
    let books: i64 = Connection::open(&f.metadata)
        .unwrap()
        .query_row("SELECT count(*) FROM books", [], |r| r.get(0))
        .unwrap();
    assert_eq!(books, 3, "rejected previews delete nothing");
}

/// Post the editor form (urlencoded) as a signed-in editor and return the reply.
async fn post_editor(f: &Fixture, cookie: &str, id: i64, pairs: &[(&str, &str)]) -> Reply {
    let page = call(f, "GET", &format!("/admin/book/{id}"), Some(cookie), None).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let mut body = form_urlencoded::Serializer::new(String::new());
    body.append_pair("csrf_token", &page.csrf());
    for (key, value) in pairs {
        body.append_pair(key, value);
    }
    call(
        f,
        "POST",
        &format!("/admin/book/{id}"),
        Some(cookie),
        Some(body.finish()),
    )
    .await
}

fn book_row(f: &Fixture, id: i64) -> (String, String, String, f64, String) {
    Connection::open(&f.metadata)
        .unwrap()
        .query_row(
            "SELECT title, path, author_sort, series_index, pubdate FROM books WHERE id=?1",
            [id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .unwrap()
}

#[tokio::test]
async fn the_full_editor_page_is_gated_and_shows_every_field() {
    let f = fixture();
    let anonymous = call(&f, "GET", "/admin/book/10", None, None).await;
    assert_eq!(anonymous.status, StatusCode::SEE_OTHER);
    assert!(anonymous.location().starts_with("/login?next="));
    let non_editor = login(&f, "hermes").await;
    assert_eq!(
        call(&f, "GET", "/admin/book/10", Some(&non_editor), None)
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    let admin = login(&f, "adminzxc").await;
    assert_eq!(
        call(&f, "GET", "/admin/book/9999", Some(&admin), None)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    let page = call(&f, "GET", "/admin/book/10", Some(&admin), None).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    for piece in [
        "name=\"title\" value=\"Solo &lt;b&gt;\"",
        "name=\"authors\" value=\"abc\"",
        "name=\"tags\" value=\"Sejarah\"",
        "name=\"series_index\"",
        "name=\"pubdate\"",
        "name=\"publisher\"",
        "name=\"languages\"",
        "name=\"rating\"",
        "name=\"comments\" rows=\"7\">Old note</textarea>",
        "name=\"identifier-type-0\" value=\"isbn\"",
        "name=\"identifier-val-1\" value=\"10.1/x\"",
        "/static/js/edit-suggest.js",
    ] {
        assert!(page.body.contains(piece), "missing {piece}: {}", page.body);
    }
}

#[tokio::test]
async fn the_full_editor_saves_every_field_in_one_go_and_moves_the_folder_once() {
    let f = fixture();
    let admin = login(&f, "adminzxc").await;
    let reply = post_editor(
        &f,
        &admin,
        10,
        &[
            ("title", "Renamed Book"),
            ("authors", "New Writer & Second Writer"),
            ("tags", "Sejarah, Baru"),
            ("series", "Seri Uji"),
            ("series_index", "2.5"),
            ("pubdate", "1999-03-04"),
            ("publisher", "Penerbit Dua"),
            ("languages", "Indonesian"),
            ("rating", "3.5"),
            (
                "comments",
                "<p>New <script>alert(1)</script>note</p>\r\n<p>Kedua &amp; akhir</p>",
            ),
            ("identifier-type-0", "isbn"),
            ("identifier-val-0", "222"),
            ("identifier-type-1", "ISBN"),
            ("identifier-val-1", "333"),
            ("identifier-type-2", "goodreads"),
            ("identifier-val-2", "g1"),
        ],
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert!(
        reply.body.contains("Metadata berhasil diperbarui"),
        "{}",
        reply.body
    );

    let (title, path, author_sort, index, pubdate) = book_row(&f, 10);
    assert_eq!(title, "Renamed Book");
    assert_eq!(path, "New Writer/Renamed Book (10)");
    assert!(author_sort.starts_with("Writer, New"), "{author_sort}");
    assert_eq!(index, 2.5);
    assert_eq!(pubdate, "1999-03-04 00:00:00.000000");
    assert!(lib_file(
        &f,
        "New Writer/Renamed Book (10)/Renamed Book - New Writer.pdf"
    ));
    assert!(
        !lib_file(&f, "abc/Solo (10)/Solo.pdf"),
        "the old folder is gone"
    );

    let meta = Connection::open(&f.metadata).unwrap();
    let one = |sql: &str| -> String {
        meta.query_row(&format!("SELECT CAST(({sql}) AS TEXT)"), [], |row| {
            row.get(0)
        })
        .unwrap()
    };
    assert_eq!(
        one(
            "SELECT group_concat(name, '|') FROM tags t JOIN books_tags_link l ON l.tag=t.id WHERE l.book=10 ORDER BY l.id"
        ),
        "Sejarah|Baru"
    );
    assert_eq!(
        one(
            "SELECT p.name FROM publishers p JOIN books_publishers_link l ON l.publisher=p.id WHERE l.book=10"
        ),
        "Penerbit Dua"
    );
    assert_eq!(
        one(
            "SELECT g.lang_code FROM languages g JOIN books_languages_link l ON l.lang_code=g.id WHERE l.book=10"
        ),
        "ind"
    );
    assert_eq!(
        one(
            "SELECT r.rating FROM ratings r JOIN books_ratings_link l ON l.rating=r.id WHERE l.book=10"
        ),
        "7"
    );
    assert_eq!(
        one("SELECT text FROM comments WHERE book=10"),
        "New note\n\nKedua & akhir",
        "a posted description is stored as plain text"
    );
    assert_eq!(
        one("SELECT count(*) FROM identifiers WHERE book=10"),
        "2",
        "one value per type, the last wins"
    );
    assert_eq!(
        one("SELECT val FROM identifiers WHERE book=10 AND type='isbn'"),
        "333"
    );
    assert_eq!(
        one("SELECT count(*) FROM metadata_dirtied WHERE book=10"),
        "1"
    );
    let audit: i64 = Connection::open(&f.app_db)
        .unwrap()
        .query_row("SELECT count(*) FROM audit_log WHERE action='edit' AND resource_type='book' AND resource_id='10'", [], |row| row.get(0))
        .unwrap();
    assert_eq!(audit, 1);
}

#[tokio::test]
async fn a_refused_full_editor_save_changes_nothing_and_a_missing_field_is_left_alone() {
    let f = fixture();
    let admin = login(&f, "adminzxc").await;
    let before = book_row(&f, 10);
    // An unknown language is refused: the valid title and author in the same form must NOT be saved or moved.
    let refused = post_editor(
        &f,
        &admin,
        10,
        &[
            ("title", "Half Saved"),
            ("authors", "Someone Else"),
            ("languages", "Notalanguage"),
        ],
    )
    .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{}", refused.body);
    assert!(refused.body.contains("notalanguage"), "{}", refused.body);
    assert_eq!(book_row(&f, 10), before);
    assert!(lib_file(&f, "abc/Solo (10)/Solo.pdf"));
    for (bad, value) in [
        ("series_index", "-1"),
        ("series_index", "1e3"),
        ("pubdate", "04/03/1999"),
        ("rating", "9"),
    ] {
        let reply = post_editor(&f, &admin, 10, &[("title", "Half Saved"), (bad, value)]).await;
        assert_eq!(
            reply.status,
            StatusCode::BAD_REQUEST,
            "{bad}={value}: {}",
            reply.body
        );
        assert_eq!(book_row(&f, 10), before, "{bad}={value}");
    }
    // A form that carries only a title leaves every other field alone (no wiping of tags, identifiers or comment).
    let only_title = post_editor(&f, &admin, 10, &[("title", "Only Title")]).await;
    assert_eq!(only_title.status, StatusCode::OK, "{}", only_title.body);
    let meta = Connection::open(&f.metadata).unwrap();
    let count = |sql: &str| -> i64 { meta.query_row(sql, [], |row| row.get(0)).unwrap() };
    assert_eq!(
        count("SELECT count(*) FROM books_tags_link WHERE book=10"),
        1
    );
    assert_eq!(count("SELECT count(*) FROM identifiers WHERE book=10"), 2);
    assert_eq!(count("SELECT count(*) FROM comments WHERE book=10"), 1);
    assert_eq!(
        book_row(&f, 10).1,
        "abc/Only Title (10)",
        "a title edit keeps the author folder"
    );
}

#[tokio::test]
async fn the_full_editor_rejects_a_bad_csrf_token_and_a_cover_url_and_never_writes() {
    let f = fixture();
    let admin = login(&f, "adminzxc").await;
    let before = book_row(&f, 10);
    let forged = call(
        &f,
        "POST",
        "/admin/book/10",
        Some(&admin),
        Some("csrf_token=nope&title=Hacked".to_owned()),
    )
    .await;
    assert_eq!(forged.status, StatusCode::BAD_REQUEST);
    let url = post_editor(
        &f,
        &admin,
        10,
        &[("title", "Hacked"), ("cover_url", "http://127.0.0.1/x.jpg")],
    )
    .await;
    assert_eq!(url.status, StatusCode::NOT_IMPLEMENTED, "{}", url.body);
    assert_eq!(book_row(&f, 10), before);
}

#[tokio::test]
async fn a_detail_view_save_redirects_to_the_book() {
    let f = fixture();
    let admin = login(&f, "adminzxc").await;
    let reply = post_editor(
        &f,
        &admin,
        11,
        &[("title", "Second Again"), ("detail_view", "on")],
    )
    .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    assert_eq!(reply.location(), "/book/11/");
}

#[tokio::test]
async fn the_editor_deletes_one_format_but_never_the_last_and_needs_the_delete_role() {
    let f = fixture();
    let admin = login(&f, "adminzxc").await;
    Connection::open(&f.metadata)
        .unwrap()
        .execute("INSERT INTO data (book, format, uncompressed_size, name) VALUES (10, 'EPUB', 3, 'Solo')", [])
        .unwrap();
    std::fs::write(
        f.metadata.parent().unwrap().join("abc/Solo (10)/Solo.epub"),
        b"x",
    )
    .unwrap();
    let page = call(&f, "GET", "/admin/book/10", Some(&admin), None).await;
    let token = page.csrf();
    let editor = login(&f, "editor").await;
    let page = call(&f, "GET", "/admin/book/10", Some(&editor), None).await;
    let denied = call(
        &f,
        "POST",
        "/admin/book/10/delete/epub",
        Some(&editor),
        Some(format!("csrf_token={}", page.csrf())),
    )
    .await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN);
    assert!(lib_file(&f, "abc/Solo (10)/Solo.epub"));

    let gone = call(
        &f,
        "POST",
        "/admin/book/10/delete/epub",
        Some(&admin),
        Some(format!("csrf_token={token}")),
    )
    .await;
    assert_eq!(gone.status, StatusCode::SEE_OTHER, "{}", gone.body);
    assert!(!lib_file(&f, "abc/Solo (10)/Solo.epub"));
    assert!(lib_file(&f, "abc/Solo (10)/Solo.pdf"));
    let last = call(
        &f,
        "POST",
        "/admin/book/10/delete/pdf",
        Some(&admin),
        Some(format!("csrf_token={token}")),
    )
    .await;
    assert_eq!(last.status, StatusCode::CONFLICT, "{}", last.body);
    assert!(
        lib_file(&f, "abc/Solo (10)/Solo.pdf"),
        "the last format stays"
    );
}

#[tokio::test]
async fn the_editor_deletes_a_whole_book_only_with_the_role_and_a_valid_token() {
    let f = fixture();
    let admin = login(&f, "adminzxc").await;
    let page = call(&f, "GET", "/admin/book/12", Some(&admin), None).await;
    let token = page.csrf();
    let forged = call(
        &f,
        "POST",
        "/admin/book/12/delete",
        Some(&admin),
        Some("csrf_token=nope".to_owned()),
    )
    .await;
    assert_eq!(forged.status, StatusCode::BAD_REQUEST);
    assert!(lib_file(&f, "Other Person/Unrelated (12)/Unrelated.pdf"));
    let done = call(
        &f,
        "POST",
        "/admin/book/12/delete",
        Some(&admin),
        Some(format!("csrf_token={token}")),
    )
    .await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    assert_eq!(done.location(), "/admin/books");
    assert!(!lib_file(&f, "Other Person/Unrelated (12)/Unrelated.pdf"));
}

#[tokio::test]
async fn a_description_pasted_from_a_web_page_is_shown_and_stored_as_plain_text() {
    let f = fixture();
    let admin = login(&f, "adminzxc").await;
    let pasted = "<p><span style=\"color: rgba(0, 0, 0, 0.92); font-family: -apple-system, 'system-ui'; \
                  white-space: pre-line; background-color: #ffffff;\">Digitalisasi oleh Kolektif Taratsa.</span></p>\
                  \n<p><span style=\"color: rgba(0, 0, 0, 0.92);\">&nbsp;</span></p>";
    Connection::open(&f.metadata)
        .unwrap()
        .execute("UPDATE comments SET text = ?1 WHERE book = 10", [pasted])
        .unwrap();

    let page = call(&f, "GET", "/admin/book/10", Some(&admin), None).await;
    assert!(
        page.body
            .contains("rows=\"7\">Digitalisasi oleh Kolektif Taratsa.</textarea>"),
        "{}",
        page.body
    );
    assert!(!page.body.contains("&lt;span"), "{}", page.body);
    assert!(!page.body.contains("rgba(0, 0, 0"), "{}", page.body);

    // Saving the form untouched keeps Calibre's stored HTML; an edit stores plain text.
    let reply = post_editor(
        &f,
        &admin,
        10,
        &[("comments", "Digitalisasi oleh Kolektif Taratsa.")],
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let read = || -> String {
        Connection::open(&f.metadata)
            .unwrap()
            .query_row("SELECT text FROM comments WHERE book = 10", [], |row| {
                row.get(0)
            })
            .unwrap()
    };
    assert_eq!(read(), pasted);
    let reply = post_editor(&f, &admin, 10, &[("comments", "Teks baru.")]).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(read(), "Teks baru.");
}

#[tokio::test]
async fn clearing_the_description_removes_the_row() {
    let f = fixture();
    let admin = login(&f, "adminzxc").await;
    let reply = post_editor(&f, &admin, 10, &[("comments", "  \r\n ")]).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let count: i64 = Connection::open(&f.metadata)
        .unwrap()
        .query_row("SELECT count(*) FROM comments WHERE book = 10", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn conversion_is_refused_explicitly_without_changing_anything() {
    let f = fixture();
    let admin = login(&f, "adminzxc").await;
    let before = book_row(&f, 10);
    let reply = call(
        &f,
        "POST",
        "/admin/book/convert/10",
        Some(&admin),
        Some("book_format_from=pdf&book_format_to=epub".to_owned()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_IMPLEMENTED, "{}", reply.body);
    assert_eq!(book_row(&f, 10), before);
}

/// A library with a custom column is refused with a definite 501 (`no-store`), never handed to Flask (502 here).
#[tokio::test]
async fn a_library_with_custom_columns_is_not_supported() {
    let f = fixture();
    let admin = login(&f, "adminzxc").await;
    Connection::open(&f.metadata)
        .unwrap()
        .execute(
            "INSERT INTO custom_columns (id, label) VALUES (1, 'extra')",
            [],
        )
        .unwrap();
    for (method, uri, body) in [
        ("GET", "/admin/books", None),
        ("GET", "/admin/books/rows", None),
        ("GET", "/admin/books/10/title", None),
        ("GET", "/admin/books/10/title/edit", None),
        (
            "POST",
            "/admin/books/bulk/preview",
            Some("action=delete&ids=10".to_owned()),
        ),
    ] {
        let reply = call(&f, method, uri, Some(&admin), body).await;
        assert_eq!(reply.status, StatusCode::NOT_IMPLEMENTED, "{uri}");
        assert_eq!(reply.headers[header::CACHE_CONTROL], "no-store", "{uri}");
    }
}

#[tokio::test]
async fn bulk_remove_categories_previews_confirms_and_touches_only_selected_books() {
    let f = fixture();
    let admin = login(&f, "adminzxc").await;
    let page = call(&f, "GET", "/admin/books", Some(&admin), None).await;
    let token = page
        .body
        .split("X-CSRFToken")
        .nth(1)
        .unwrap()
        .split(['"', '\\'])
        .find(|s| s.len() > 20)
        .unwrap()
        .to_owned();
    // The bar offers the action.
    assert!(page.body.contains("remove_tags"), "{}", page.body);

    // Preview: books 10 and 11 have Sejarah, 12 does not; an unknown name is reported, not an error.
    let preview = call(
        &f,
        "POST",
        "/admin/books/bulk/preview",
        Some(&admin),
        Some("action=remove_tags&value=Sejarah%3B+Tidak+Ada&ids=10&ids=11&ids=12".into()),
    )
    .await;
    assert_eq!(preview.status, StatusCode::OK, "{}", preview.body);
    assert!(preview.body.contains("“Sejarah”"), "{}", preview.body);
    assert!(
        preview.body.contains("dari 2 dari 3 buku"),
        "{}",
        preview.body
    );
    assert!(
        preview.body.contains("“Tidak Ada”"),
        "the unknown name is listed as ignored"
    );
    assert!(preview.body.contains("name=\"confirm\" value=\"yes\""));
    let conn = Connection::open(&f.metadata).unwrap();
    let links = |conn: &Connection| -> i64 {
        conn.query_row("SELECT count(*) FROM books_tags_link", [], |r| r.get(0))
            .unwrap()
    };
    assert_eq!(links(&conn), 3, "a preview writes nothing");

    // A bare run is refused until confirmed.
    let bare = call(
        &f,
        "POST",
        "/admin/books/bulk/run",
        Some(&admin),
        Some(format!(
            "action=remove_tags&names=Sejarah&ids=10&ids=11&csrf_token={token}"
        )),
    )
    .await;
    assert!(bare.body.contains("dikonfirmasi"), "{}", bare.body);
    assert_eq!(links(&conn), 3);

    // Confirmed: only the selected books lose it; Sastra on book 12 stays.
    let run = call(
        &f,
        "POST",
        "/admin/books/bulk/run",
        Some(&admin),
        Some(format!(
            "action=remove_tags&confirm=yes&names=Sejarah&ids=10&ids=11&csrf_token={token}"
        )),
    )
    .await;
    assert_eq!(run.status, StatusCode::OK, "{}", run.body);
    assert!(
        run.body.contains("2 tautan kategori dihapus dari 2 buku"),
        "{}",
        run.body
    );
    assert_eq!(run.headers["hx-trigger"], "books-changed");
    let conn = Connection::open(&f.metadata).unwrap();
    assert_eq!(links(&conn), 1);
    let names: Vec<String> = {
        let mut s = conn.prepare("SELECT name FROM tags ORDER BY name").unwrap();
        s.query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(
        names,
        vec!["Sastra"],
        "Sejarah is deleted once nobody uses it"
    );
    let stamped: i64 = conn
        .query_row(
            "SELECT count(*) FROM books WHERE id IN (10, 11) AND last_modified <> '2020-01-01 00:00:00'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stamped, 2);
    let untouched: String = conn
        .query_row("SELECT last_modified FROM books WHERE id = 12", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(untouched, "2020-01-01 00:00:00");
    let audits: i64 = Connection::open(&f.app_db)
        .unwrap()
        .query_row(
            "SELECT count(*) FROM audit_log WHERE action = 'edit' AND details LIKE '%tags%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(audits, 2, "one audit row per changed book");

    // Without the value, the preview asks for it instead of guessing.
    let empty = call(
        &f,
        "POST",
        "/admin/books/bulk/preview",
        Some(&admin),
        Some("action=remove_tags&value=&ids=10".into()),
    )
    .await;
    assert!(empty.body.contains("Ketik kategori"), "{}", empty.body);
}

#[tokio::test]
async fn the_manager_shows_the_total_size_of_all_formats_and_sorts_by_it() {
    let f = fixture();
    let admin = login(&f, "adminzxc").await;
    // Book 10: PDF 3 + EPUB 5_000_000 = 5_000_003 (two formats must be SUMMED); book 11: 2_000; book 12: 40_000_000.
    {
        let conn = Connection::open(&f.metadata).unwrap();
        conn.execute_batch(
            "UPDATE data SET uncompressed_size = 40000000 WHERE book = 12;
             UPDATE data SET uncompressed_size = 2000 WHERE book = 11;
             UPDATE data SET uncompressed_size = 3 WHERE book = 10;
             INSERT INTO data (book, format, uncompressed_size, name) VALUES (10, 'EPUB', 5000000, 'Solo');",
        )
        .unwrap();
    }
    let order = |body: &str| -> Vec<i64> {
        let mut found: Vec<(usize, i64)> = [10, 11, 12]
            .iter()
            .map(|id| (body.find(&format!("id=\"book-{id}\"")).unwrap(), *id))
            .collect();
        found.sort();
        found.into_iter().map(|(_, id)| id).collect()
    };

    let newest = call(&f, "GET", "/admin/books/rows", Some(&admin), None).await;
    assert_eq!(
        order(&newest.body),
        vec![10, 11, 12],
        "the default stays newest first"
    );
    assert!(
        newest.body.contains("aria-sort=\"none\""),
        "{}",
        newest.body
    );
    assert!(
        newest.body.contains("data-bytes=\"5000003\">4.8 MB"),
        "the two formats of book 10 are added: {}",
        newest.body
    );
    assert!(newest.body.contains("data-bytes=\"40000000\">38 MB"));
    assert!(newest.body.contains("data-bytes=\"2000\">2.0 KB"));
    assert!(
        newest.body.contains("sort=size_desc"),
        "the header offers largest-first as the first click"
    );

    let biggest = call(
        &f,
        "GET",
        "/admin/books/rows?sort=size_desc",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(order(&biggest.body), vec![12, 10, 11]);
    assert!(biggest.body.contains("aria-sort=\"descending\""));
    assert!(
        biggest.body.contains("name=\"sort\" value=\"size_desc\""),
        "the order is remembered for the next swap"
    );
    assert!(
        biggest.body.contains("sort=size_asc"),
        "the next click goes smallest first"
    );

    // The page a click is made from also carries the CURRENT order in a hidden field, and htmx appends it after the
    // URL: the click's own value comes first and must win (the deployed page sent sort=size_desc&...&sort=newest).
    let inherited = call(
        &f,
        "GET",
        "/admin/books/rows?sort=size_desc&q=&page=1&sort=newest",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(
        order(&inherited.body),
        vec![12, 10, 11],
        "the URL's sort wins over the inherited hidden field"
    );

    // Two rows a page: largest-first takes the top of the WHOLE catalogue on page 1 and the next global rows on page
    // 2, instead of reordering whatever page happened to be loaded.
    Connection::open(&f.app_db)
        .unwrap()
        .execute("UPDATE settings SET config_books_per_page = 2", [])
        .unwrap();
    let first_page = call(
        &f,
        "GET",
        "/admin/books/rows?sort=size_desc&q=&page=1&sort=newest",
        Some(&admin),
        None,
    )
    .await;
    assert!(
        first_page.body.contains("id=\"book-12\""),
        "{}",
        first_page.body
    );
    assert!(
        first_page.body.contains("id=\"book-10\""),
        "{}",
        first_page.body
    );
    assert!(
        !first_page.body.contains("id=\"book-11\""),
        "{}",
        first_page.body
    );
    let second_page = call(
        &f,
        "GET",
        "/admin/books/rows?page=2&sort=size_desc&q=&page=1&sort=newest",
        Some(&admin),
        None,
    )
    .await;
    assert!(
        second_page.body.contains("id=\"book-11\""),
        "{}",
        second_page.body
    );
    assert!(
        !second_page.body.contains("id=\"book-10\""),
        "{}",
        second_page.body
    );
    assert!(
        second_page
            .body
            .contains("name=\"sort\" value=\"size_desc\""),
        "{}",
        second_page.body
    );
    Connection::open(&f.app_db)
        .unwrap()
        .execute("UPDATE settings SET config_books_per_page = 30", [])
        .unwrap();

    let smallest = call(
        &f,
        "GET",
        "/admin/books/rows?sort=size_asc",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(order(&smallest.body), vec![11, 10, 12]);
    assert!(smallest.body.contains("aria-sort=\"ascending\""));
    assert!(
        smallest.body.contains("sort=newest"),
        "the third click returns to newest first"
    );

    // The order also applies to a search: "Solo" matches book 10's title only, so one row, still sized.
    let searched = call(
        &f,
        "GET",
        "/admin/books/rows?q=Second&sort=size_desc",
        Some(&admin),
        None,
    )
    .await;
    assert!(
        searched.body.contains("id=\"book-11\""),
        "{}",
        searched.body
    );
    assert!(
        !searched.body.contains("id=\"book-12\""),
        "the search still filters"
    );
    assert!(searched.body.contains("name=\"sort\" value=\"size_desc\""));
    let bogus = call(
        &f,
        "GET",
        "/admin/books/rows?sort=%27%3B+DROP+TABLE+books",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(bogus.status, StatusCode::OK);
    assert_eq!(
        order(&bogus.body),
        vec![10, 11, 12],
        "an unknown value never reaches the SQL"
    );

    // A book with nothing recorded shows a dash and, largest first, sorts after every sized book.
    {
        let conn = Connection::open(&f.metadata).unwrap();
        conn.execute("DELETE FROM data WHERE book = 11", [])
            .unwrap();
    }
    let none = call(
        &f,
        "GET",
        "/admin/books/rows?sort=size_desc",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(order(&none.body), vec![12, 10, 11]);
    assert!(none.body.contains("data-bytes=\"0\">—"), "{}", none.body);
    let none_asc = call(
        &f,
        "GET",
        "/admin/books/rows?sort=size_asc",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(
        order(&none_asc.body),
        vec![11, 10, 12],
        "and first when smallest first"
    );
}
