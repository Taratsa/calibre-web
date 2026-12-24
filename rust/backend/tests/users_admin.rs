//! `/admin/user/*`: the gate, CSRF, create / edit / delete, the last-admin guard, restrictions, and what Flask will read
//! afterwards. The fixture is built from the REAL `app.db` schema (`tests/data/app_schema.sql`, exported from
//! production), so every column the editor touches exists with its real constraints (UNIQUE name and email, foreign
//! keys on the child tables).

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

struct Fixture {
    app: Router,
    app_db: PathBuf,
    _dir: TempDir,
}

fn fixture() -> Fixture {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join(".key"), FERNET_KEY).unwrap();
    let app_db = dir.path().join("app.db");
    let conn = Connection::open(&app_db).unwrap();
    conn.execute_batch(include_str!("data/app_schema.sql"))
        .unwrap();
    conn.execute_batch(&format!(
        "INSERT INTO settings (id, mail_server, mail_port, mail_use_ssl, mail_server_type, mail_gmail_token, config_calibre_dir,
             config_calibre_web_title, config_anonbrowse, config_default_role, config_default_show, config_default_locale,
             config_default_language, config_password_policy, config_password_min_length, config_password_number,
             config_password_lower, config_password_upper, config_password_special, config_password_character,
             config_uploading, config_kobo_sync, config_public_reg, config_allowed_tags, config_denied_tags,
             config_allowed_column_value, config_denied_column_value, config_books_per_page, config_login_type)
         VALUES (1, 'mail.example.org', 25, 0, 0, '{{}}', '{lib}', 'Pustaka', 1, 262, 4217, 'id', 'all', 1, 8, 1, 1, 1, 1, 1,
                 1, 0, 0, 'Seed', '', '', '', 30, 0);
         INSERT INTO flask_settings (flask_session_key) VALUES (x'0707070707070707070707070707070707070707070707070707070707070707');
         INSERT INTO user (id, name, email, role, password, locale, sidebar_view, default_language, denied_tags, allowed_tags,
                           denied_column_value, allowed_column_value, view_settings, kobo_only_shelves_sync)
           VALUES (0, '__anonymous__', '__anonymous__@invalid', 0, '', 'en', 0, 'all', NULL, NULL, NULL, NULL, '{{}}', 0),
                  (1, 'adminzxc', 'a@example.org', 479, '{hash}', 'en', 4217, 'all', '', '', '', '', '{{}}', 0),
                  (2, 'Guest', 'no@email', 290, '', 'id', 20553, 'all', '', '', '', '', '{{}}', 0),
                  (3, 'yarasiju', 'y@example.org', 270, '{hash}', 'id', 4168, 'all', 'Zine,Punk', 'Ok', '', '', '{{}}', 0),
                  (4, 'hermes', 'h@example.org', 260, '{hash}', 'id', 4168, 'all', '', '', '', '', '{{}}', 0);
         INSERT INTO shelf (id, name, is_public, user_id) VALUES (10, 'Rak', 0, 4);
         INSERT INTO book_shelf_link (book_id, shelf) VALUES (7, 10);
         INSERT INTO downloads (book_id, user_id) VALUES (7, 4);
         INSERT INTO user_session (user_id, session_key, random, expiry) VALUES (4, 'k', 'r', 9999999999);",
        lib = dir.path().join("library").display(),
        hash = PASSWORD_HASH,
    ))
    .unwrap();
    drop(conn);
    // what `main` runs at startup: the second-factor columns and the `rust_changes` stamp row
    taratsa_backend::authdb::ensure_schema(&app_db);
    std::fs::create_dir_all(dir.path().join("library")).unwrap();
    let meta = Connection::open(dir.path().join("library/metadata.db")).unwrap();
    meta.execute_batch(
        "CREATE TABLE languages (id INTEGER PRIMARY KEY, lang_code TEXT);
         CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT);
         CREATE TABLE books_languages_link (id INTEGER PRIMARY KEY, book INTEGER, lang_code INTEGER);
         INSERT INTO languages VALUES (1, 'ind'), (2, 'eng'); INSERT INTO books VALUES (1, 'x');
         INSERT INTO books_languages_link (book, lang_code) VALUES (1, 1);",
    )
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
        _dir: dir,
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

    fn location(&self) -> String {
        self.headers
            .get(header::LOCATION)
            .map_or(String::new(), |v| v.to_str().unwrap().to_owned())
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
        .header(header::USER_AGENT, "users-test")
        .header("x-forwarded-for", "192.0.2.10");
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

async fn sign_in(f: &Fixture, user: &str) -> (String, String) {
    let page = request(f, "GET", "/login?next=%2Fadmin%2Fuser%2F3", None, None).await;
    let cookie = page.cookie().expect("a session cookie");
    let csrf = page.csrf();
    let response = request(
        f,
        "POST",
        "/login",
        Some(&cookie),
        Some(format!(
            "username={user}&password=correct+horse&csrf_token={csrf}&next=%2Fadmin%2Fuser%2F3"
        )),
    )
    .await;
    assert_eq!(response.status, StatusCode::FOUND, "{}", response.body);
    let session = response.cookie().expect("session cookie");
    let page = request(f, "GET", "/admin/user/3", Some(&session), None).await;
    (
        session,
        if page.status == StatusCode::OK {
            page.csrf()
        } else {
            String::new()
        },
    )
}

fn query_row<T: rusqlite::types::FromSql>(f: &Fixture, sql: &str) -> T {
    Connection::open(&f.app_db)
        .unwrap()
        .query_row(sql, [], |row| row.get(0))
        .unwrap()
}

#[tokio::test]
async fn anonymous_visitors_and_non_admins_are_kept_out() {
    let f = fixture();
    for (method, uri) in [
        ("GET", "/admin/user/3"),
        ("GET", "/admin/user/new"),
        ("POST", "/admin/resetpassword/3"),
        ("POST", "/admin/user/3/restrictions"),
    ] {
        let reply = request(
            &f,
            method,
            uri,
            None,
            if method == "POST" {
                Some(String::new())
            } else {
                None
            },
        )
        .await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER, "{method} {uri}");
        assert!(reply.location().starts_with("/login?next="), "{uri}");
    }
    let (editor, _) = sign_in(&f, "yarasiju").await;
    for uri in ["/admin/user/3", "/admin/user/new"] {
        assert_eq!(
            request(&f, "GET", uri, Some(&editor), None).await.status,
            StatusCode::FORBIDDEN,
            "{uri}"
        );
    }
}

#[tokio::test]
async fn the_editor_renders_the_account_and_hides_what_flask_hides() {
    let f = fixture();
    let (cookie, _) = sign_in(&f, "adminzxc").await;
    let page = request(&f, "GET", "/admin/user/3", Some(&cookie), None).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("value=\"yarasiju\"") && page.body.contains("y@example.org"));
    assert!(
        page.body.contains("name=\"edit_role\" checked")
            || page.body.contains("name=\"edit_role\"  checked")
            || page.body.contains("edit_role\" checked")
    );
    assert!(
        page.body.contains("value=\"Zine\"")
            && page.body.contains("value=\"Punk\"")
            && page.body.contains("value=\"Ok\"")
    );
    assert!(
        page.body.contains("<option value=\"ind\""),
        "the library's language is offered"
    );
    assert!(
        !page.body.contains("<option value=\"eng\""),
        "a language with no book is not"
    );
    assert_eq!(
        request(&f, "GET", "/admin/user/0", Some(&cookie), None)
            .await
            .status,
        StatusCode::NOT_FOUND,
        "the counter row is never editable"
    );
    assert_eq!(
        request(&f, "GET", "/admin/user/999", Some(&cookie), None)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn saving_changes_the_row_stamps_flask_and_refuses_a_stale_form() {
    let f = fixture();
    let (cookie, token) = sign_in(&f, "adminzxc").await;
    let before: i64 = query_row(&f, "SELECT stamp FROM rust_changes WHERE id = 1");
    let stale = request(
        &f,
        "POST",
        "/admin/user/3",
        Some(&cookie),
        Some("csrf_token=nope&email=x%40y.zz".into()),
    )
    .await;
    assert_eq!(stale.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        query_row::<String>(&f, "SELECT email FROM user WHERE id = 3"),
        "y@example.org"
    );

    Connection::open(&f.app_db)
        .unwrap()
        .execute(
            "INSERT INTO user_session (user_id, session_key, random, expiry) VALUES (3, 'sess3', 'r3', 9999999999)",
            [],
        )
        .unwrap();
    let form = format!(
        "csrf_token={token}&name=yarasiju&email=new%40example.org&kindle_mail=&locale=en&default_language=ind&download_role=on&edit_role=on&show_8=on&password=Abcdef1%21"
    );
    let saved = request(&f, "POST", "/admin/user/3", Some(&cookie), Some(form)).await;
    assert_eq!(saved.status, StatusCode::FOUND, "{}", saved.body);
    assert_eq!(saved.location(), "/admin/user/3?done=saved");
    assert_eq!(
        query_row::<String>(&f, "SELECT email FROM user WHERE id = 3"),
        "new@example.org"
    );
    assert_eq!(
        query_row::<i64>(&f, "SELECT role FROM user WHERE id = 3"),
        2 | 8
    );
    assert_eq!(
        query_row::<String>(&f, "SELECT default_language FROM user WHERE id = 3"),
        "ind"
    );
    assert_eq!(
        query_row::<i64>(&f, "SELECT sidebar_view FROM user WHERE id = 3") & (1 << 3),
        1 << 3
    );
    let hash: String = query_row(&f, "SELECT password FROM user WHERE id = 3");
    assert!(
        taratsa_backend::password::verify(&hash, "Abcdef1!"),
        "the new password verifies"
    );
    assert_eq!(
        query_row::<i64>(&f, "SELECT COUNT(*) FROM user_session WHERE user_id = 3"),
        0,
        "changing the password revoked the account's sessions"
    );
    assert!(
        query_row::<i64>(&f, "SELECT stamp FROM rust_changes WHERE id = 1") > before,
        "Flask is told to reload"
    );
    assert_eq!(
        query_row::<i64>(
            &f,
            "SELECT COUNT(*) FROM audit_log WHERE action = 'edit' AND resource_type = 'user' AND resource_id = '3'"
        ),
        1
    );
}

#[tokio::test]
async fn refusals_leave_the_row_alone_and_say_why() {
    let f = fixture();
    let (cookie, token) = sign_in(&f, "adminzxc").await;
    let attempts = [
        (
            "name=yarasiju&email=h%40example.org&admin_role=on",
            "Found an existing account",
        ),
        (
            "name=hermes&email=y%40example.org&admin_role=on",
            "already taken",
        ),
        (
            "name=yarasiju&email=y%40example.org&password=weak",
            "validation",
        ),
        ("name=yarasiju&email=not+an+email", "Invalid Email"),
    ];
    for (fields, needle) in attempts {
        let reply = request(
            &f,
            "POST",
            "/admin/user/3",
            Some(&cookie),
            Some(format!("csrf_token={token}&{fields}")),
        )
        .await;
        assert_eq!(reply.status, StatusCode::FOUND, "{fields}");
        let followed = request(&f, "GET", &reply.location(), Some(&cookie), None).await;
        assert!(
            followed.body.contains(needle)
                || followed.body.contains("Ditemukan")
                || followed.body.contains("Nama pengguna")
                || followed.body.contains("validasi")
                || followed.body.contains("Invalid"),
            "{fields}: {}",
            &followed.body[..followed.body.len().min(400)]
        );
    }
    assert_eq!(
        query_row::<String>(&f, "SELECT name FROM user WHERE id = 3"),
        "yarasiju"
    );
    assert_eq!(
        query_row::<String>(&f, "SELECT email FROM user WHERE id = 3"),
        "y@example.org"
    );
}

#[tokio::test]
async fn creating_an_account_checks_the_form_and_stores_a_verifiable_hash() {
    let f = fixture();
    let (cookie, token) = sign_in(&f, "adminzxc").await;
    let incomplete = request(
        &f,
        "POST",
        "/admin/user/new",
        Some(&cookie),
        Some(format!("csrf_token={token}&name=baru&email=&password=")),
    )
    .await;
    assert_eq!(incomplete.status, StatusCode::OK);
    assert!(
        incomplete.body.contains("value=\"baru\""),
        "what was typed comes back"
    );
    let form = format!(
        "csrf_token={token}&name=baru&email=baru%40example.org&password=Abcdef1%21&locale=id&default_language=all&download_role=on&show_8=on"
    );
    let created = request(&f, "POST", "/admin/user/new", Some(&cookie), Some(form)).await;
    assert_eq!(created.status, StatusCode::FOUND, "{}", created.body);
    let id: i64 = query_row(&f, "SELECT id FROM user WHERE name = 'baru'");
    assert_eq!(created.location(), format!("/admin/user/{id}?done=created"));
    assert_eq!(
        query_row::<String>(&f, "SELECT allowed_tags FROM user WHERE name = 'baru'"),
        "Seed",
        "the template restrictions are copied"
    );
    assert!(taratsa_backend::password::verify(
        &query_row::<String>(&f, "SELECT password FROM user WHERE name = 'baru'"),
        "Abcdef1!"
    ));
    assert_eq!(
        query_row::<String>(&f, "SELECT view_settings FROM user WHERE name = 'baru'"),
        "{}"
    );
    let again = request(
        &f,
        "POST",
        "/admin/user/new",
        Some(&cookie),
        Some(format!(
            "csrf_token={token}&name=BARU&email=other%40example.org&password=Abcdef1%21"
        )),
    )
    .await;
    assert_eq!(again.status, StatusCode::OK);
    assert_eq!(
        query_row::<i64>(&f, "SELECT COUNT(*) FROM user WHERE lower(name) = 'baru'"),
        1,
        "a username is unique ignoring case"
    );
}

#[tokio::test]
async fn deleting_removes_the_children_and_protects_the_last_admin_and_guest() {
    let f = fixture();
    let (cookie, token) = sign_in(&f, "adminzxc").await;
    let gone = request(
        &f,
        "POST",
        "/admin/user/4",
        Some(&cookie),
        Some(format!("csrf_token={token}&delete=1")),
    )
    .await;
    assert_eq!(gone.status, StatusCode::FOUND);
    assert_eq!(gone.location(), "/admin/view?done=user-deleted");
    for sql in [
        "SELECT COUNT(*) FROM user WHERE id = 4",
        "SELECT COUNT(*) FROM shelf WHERE user_id = 4",
        "SELECT COUNT(*) FROM book_shelf_link WHERE shelf = 10",
        "SELECT COUNT(*) FROM downloads WHERE user_id = 4",
        "SELECT COUNT(*) FROM user_session WHERE user_id = 4",
    ] {
        assert_eq!(query_row::<i64>(&f, sql), 0, "{sql}");
    }
    let guest = request(
        &f,
        "POST",
        "/admin/user/2",
        Some(&cookie),
        Some(format!("csrf_token={token}&delete=1")),
    )
    .await;
    assert!(
        guest.location().contains("error="),
        "Guest cannot be deleted: {}",
        guest.location()
    );
    assert_eq!(
        query_row::<i64>(&f, "SELECT COUNT(*) FROM user WHERE id = 2"),
        1
    );
    let me = request(
        &f,
        "POST",
        "/admin/user/1",
        Some(&cookie),
        Some(format!("csrf_token={token}&delete=1")),
    )
    .await;
    assert!(
        me.location().contains("error="),
        "the last admin cannot be deleted"
    );
    assert_eq!(
        query_row::<i64>(&f, "SELECT COUNT(*) FROM user WHERE id = 1"),
        1
    );
}

#[tokio::test]
async fn restrictions_add_save_and_remove_by_index() {
    let f = fixture();
    let (cookie, token) = sign_in(&f, "adminzxc").await;
    let post = |fields: &str| {
        request(
            &f,
            "POST",
            "/admin/user/3/restrictions",
            Some(&cookie),
            Some(format!("csrf_token={token}&{fields}")),
        )
    };
    assert_eq!(
        post("kind=tags&side=deny&op=add&element=Anarki")
            .await
            .location(),
        "/admin/user/3?done=restriction"
    );
    assert_eq!(
        query_row::<String>(&f, "SELECT denied_tags FROM user WHERE id = 3"),
        "Zine,Punk,Anarki"
    );
    post("kind=tags&side=deny&op=add&element=Zine").await;
    assert_eq!(
        query_row::<String>(&f, "SELECT denied_tags FROM user WHERE id = 3"),
        "Zine,Punk,Anarki",
        "no duplicate"
    );
    post("kind=tags&side=deny&op=save&index=1&element=Rock").await;
    assert_eq!(
        query_row::<String>(&f, "SELECT denied_tags FROM user WHERE id = 3"),
        "Zine,Rock,Anarki"
    );
    post("kind=tags&side=deny&op=remove&index=0&element=Zine").await;
    assert_eq!(
        query_row::<String>(&f, "SELECT denied_tags FROM user WHERE id = 3"),
        "Rock,Anarki",
        "Remove works"
    );
    post("kind=columns&side=allow&op=add&element=Buruh").await;
    assert_eq!(
        query_row::<String>(&f, "SELECT allowed_column_value FROM user WHERE id = 3"),
        "Buruh"
    );
    let bad = post("kind=tags&side=deny&op=remove&index=9&element=x").await;
    assert!(
        bad.location().contains("error="),
        "an index outside the list changes nothing"
    );
    assert_eq!(
        query_row::<String>(&f, "SELECT denied_tags FROM user WHERE id = 3"),
        "Rock,Anarki"
    );
}

#[tokio::test]
async fn a_reset_whose_mail_cannot_be_sent_keeps_the_old_password() {
    let f = fixture();
    // an SMTP host nobody listens on: the connection is refused at once
    Connection::open(&f.app_db)
        .unwrap()
        .execute(
            "UPDATE settings SET mail_server = '127.0.0.1', mail_port = 1",
            [],
        )
        .unwrap();
    let (cookie, token) = sign_in(&f, "adminzxc").await;
    let before: String = query_row(&f, "SELECT password FROM user WHERE id = 3");
    let reply = request(
        &f,
        "POST",
        "/admin/resetpassword/3",
        Some(&cookie),
        Some(format!("csrf_token={token}")),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FOUND);
    assert!(
        reply.location().starts_with("/admin/user/3?error="),
        "{}",
        reply.location()
    );
    assert_eq!(
        query_row::<String>(&f, "SELECT password FROM user WHERE id = 3"),
        before,
        "the person is not locked out"
    );
    let default_host = Connection::open(&f.app_db)
        .unwrap()
        .execute("UPDATE settings SET mail_server = 'mail.example.org'", [])
        .unwrap();
    assert_eq!(default_host, 1);
    let unconfigured = request(
        &f,
        "POST",
        "/admin/resetpassword/3",
        Some(&cookie),
        Some(format!("csrf_token={token}")),
    )
    .await;
    assert!(
        unconfigured.location().contains("error="),
        "no server configured is reported, nothing is written"
    );
    assert_eq!(
        query_row::<String>(&f, "SELECT password FROM user WHERE id = 3"),
        before
    );
}

#[tokio::test]
async fn the_audit_log_pages_newest_first_and_names_gone_accounts() {
    let f = fixture();
    let conn = Connection::open(&f.app_db).unwrap();
    // production's ORM engine runs with foreign keys off, which is how an audit row outlives its account
    conn.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
    for n in 0..120 {
        conn.execute(
            "INSERT INTO audit_log (user_id, action, resource_type, resource_id, details, ip_address, created)
             VALUES (?1, 'edit', 'book', ?2, ?3, '192.0.2.1', ?4)",
            rusqlite::params![if n == 7 { 99 } else { 3 }, n.to_string(), format!("row <{n}>"), format!("2026-11-30 05:00:{:02}.123456", n % 60)],
        )
        .unwrap();
    }
    drop(conn);
    let anonymous = request(&f, "GET", "/admin/audit_log", None, None).await;
    assert_eq!(anonymous.status, StatusCode::SEE_OTHER);
    let (editor, _) = sign_in(&f, "yarasiju").await;
    assert_eq!(
        request(&f, "GET", "/admin/audit_log", Some(&editor), None)
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    let (admin, _) = sign_in(&f, "adminzxc").await;
    let first = request(&f, "GET", "/admin/audit_log", Some(&admin), None).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    assert!(
        first.body.contains("(120") || first.body.matches("<tr>").count() > 50,
        "{}",
        &first.body[..first.body.len().min(300)]
    );
    assert!(
        first.body.contains("2026-11-30 05:00:") && !first.body.contains(".123456"),
        "seconds only"
    );
    assert!(
        first.body.contains("row &lt;") && !first.body.contains("row <"),
        "details are escaped"
    );
    assert!(first.body.contains("?page=2") && first.body.contains("?page=3"));
    let last = request(&f, "GET", "/admin/audit_log?page=3", Some(&admin), None).await;
    assert!(last.body.contains("rel=\"prev\"") && !last.body.contains("rel=\"next\""));
    let beyond = request(&f, "GET", "/admin/audit_log?page=99", Some(&admin), None).await;
    assert_eq!(beyond.status, StatusCode::OK);
    assert!(beyond.body.contains("No audit log entries") || beyond.body.contains("plain-muted"));
    // Flask answers `?page=abc` with a 500 (`int()` raises) and `?page=0` with a negative OFFSET; here both are page 1.
    for odd in ["abc", "0", "-3"] {
        let reply = request(
            &f,
            "GET",
            &format!("/admin/audit_log?page={odd}"),
            Some(&admin),
            None,
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK, "page={odd}");
        assert!(
            reply.body.contains("rel=\"next\"") && !reply.body.contains("rel=\"prev\""),
            "page={odd} is the first page"
        );
    }
    // row 7 belongs to account 99, which does not exist: its name column reads "Unknown"/"Tidak diketahui"
    let all = request(&f, "GET", "/admin/audit_log?page=3", Some(&admin), None).await;
    let second = request(&f, "GET", "/admin/audit_log?page=2", Some(&admin), None).await;
    let combined = format!("{}{}{}", first.body, second.body, all.body);
    assert!(
        combined.contains("Tidak diketahui") || combined.contains(">Unknown<"),
        "a deleted account is named Unknown"
    );
    assert!(
        combined.contains("yarasiju") || combined.contains(">3<"),
        "a live account shows its name"
    );
}

#[tokio::test]
async fn the_log_pages_are_admin_only_serve_rotated_copies_and_never_leak_secrets() {
    let f = fixture();
    let dir = f.app_db.parent().unwrap().to_path_buf();
    std::fs::write(dir.join("access.log"), "new line <b>\n").unwrap();
    std::fs::write(dir.join("access.log.1"), "old line\n").unwrap();
    let conn = Connection::open(&f.app_db).unwrap();
    conn.execute("UPDATE settings SET config_logfile = '/dev/stdout', config_access_log = 1, config_access_logfile = '', mail_password_e = 'SEALED-SECRET', config_hardcover_token = 'TOKEN-SECRET'", []).unwrap();
    drop(conn);
    for uri in ["/admin/logfile", "/admin/logdownload/1", "/admin/debug"] {
        assert_eq!(
            request(&f, "GET", uri, None, None).await.status,
            StatusCode::SEE_OTHER,
            "{uri}"
        );
    }
    let (editor, _) = sign_in(&f, "yarasiju").await;
    for uri in ["/admin/logfile", "/admin/logdownload/1", "/admin/debug"] {
        assert_eq!(
            request(&f, "GET", uri, Some(&editor), None).await.status,
            StatusCode::FORBIDDEN,
            "{uri}"
        );
    }
    let (admin, _) = sign_in(&f, "adminzxc").await;
    let viewer = request(&f, "GET", "/admin/logfile", Some(&admin), None).await;
    assert_eq!(viewer.status, StatusCode::OK, "{}", viewer.body);
    assert!(
        viewer.body.contains("new line &lt;b&gt;"),
        "the access log is shown, escaped: {}",
        &viewer.body[viewer.body.len().saturating_sub(600)..]
    );
    assert!(
        viewer.body.contains("/admin/logdownload/1")
            && !viewer.body.contains("/admin/logdownload/0"),
        "stdout has no download"
    );
    let download = request(&f, "GET", "/admin/logdownload/1", Some(&admin), None).await;
    assert_eq!(download.status, StatusCode::OK);
    // `sorted(glob(name + "*"), reverse=True)`: `access.log.1` sorts after `access.log`, so it comes FIRST: oldest to newest
    assert_eq!(download.body, "old line\nnew line <b>\n");
    assert_eq!(
        request(&f, "GET", "/admin/logdownload/0", Some(&admin), None)
            .await
            .status,
        StatusCode::NOT_FOUND,
        "stdout is not a file"
    );
    assert_eq!(
        request(&f, "GET", "/admin/logdownload/7", Some(&admin), None)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    let pack = request(&f, "GET", "/admin/debug", Some(&admin), None).await;
    assert_eq!(pack.status, StatusCode::OK);
    let bytes = pack.body.as_bytes();
    assert!(bytes.starts_with(b"PK"), "a zip");
    let text = String::from_utf8_lossy(bytes);
    assert!(!text.contains("SEALED-SECRET") && !text.contains("TOKEN-SECRET"));
}
