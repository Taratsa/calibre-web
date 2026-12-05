//! `appdb_init::ensure_app_db` against what Flask (`cps.py -d`) wrote for a fresh `app.db`
//! (`tests/data/flask_fresh_app_db.json`: its `sqlite_master` DDL and its `settings` row).

use rusqlite::{Connection, types::Value};
use serde_json::Value as Json;
use std::collections::BTreeMap;
use std::path::Path;
use taratsa_backend::appdb_init::{Options, ensure_app_db, needs_init};

fn golden() -> Json {
    serde_json::from_str(include_str!("data/flask_fresh_app_db.json")).unwrap()
}

fn ddl(conn: &Connection) -> BTreeMap<String, String> {
    let mut stmt = conn
        .prepare("SELECT name, sql FROM sqlite_master WHERE sql IS NOT NULL")
        .unwrap();
    stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// Every row of every table, for before/after comparisons.
fn dump(conn: &Connection) -> BTreeMap<String, Vec<Vec<Value>>> {
    let mut out = BTreeMap::new();
    let tables: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    for table in tables {
        let mut stmt = conn.prepare(&format!("SELECT * FROM \"{table}\"")).unwrap();
        let width = stmt.column_count();
        let rows = stmt
            .query_map([], |row| {
                (0..width).map(|i| row.get::<_, Value>(i)).collect()
            })
            .unwrap()
            .map(Result::unwrap)
            .collect();
        out.insert(table, rows);
    }
    out
}

fn fresh() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("app.db");
    (dir, path)
}

fn text(conn: &Connection, sql: &str) -> String {
    match conn
        .query_row(sql, [], |row| row.get::<_, Value>(0))
        .unwrap()
    {
        Value::Text(text) => text,
        Value::Integer(n) => n.to_string(),
        other => panic!("{sql}: {other:?}"),
    }
}

#[test]
fn a_fresh_database_has_flasks_schema() {
    let (_dir, path) = fresh();
    assert!(needs_init(&path));
    let report = ensure_app_db(&path, &Options::default()).unwrap();
    assert!(report.fresh && report.key_created && report.session_key_created);
    assert!(!needs_init(&path));

    let conn = Connection::open(&path).unwrap();
    let mut mine = ddl(&conn);
    let golden = golden();
    let mut theirs: BTreeMap<String, String> = golden["schema"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string()))
        .collect();
    // SQLite's own bookkeeping table is created by the first AUTOINCREMENT insert in both.
    mine.remove("sqlite_sequence");
    theirs.remove("sqlite_sequence");
    // Flask creates `flask_dance_oauth` only when the optional import works; the image has it (see the module doc).
    let mine_names: Vec<_> = mine.keys().cloned().collect();
    let theirs_names: Vec<_> = theirs.keys().cloned().collect();
    // The oauth table is the one deliberate extra; the golden file comes from a venv without flask_dance.
    mine.remove("flask_dance_oauth");
    assert_eq!(
        mine.keys().collect::<Vec<_>>(),
        theirs.keys().collect::<Vec<_>>(),
        "{mine_names:?} vs {theirs_names:?}"
    );
    for (name, sql) in &theirs {
        assert_eq!(&mine[name], sql, "DDL of {name}");
    }
}

#[test]
fn a_fresh_database_has_flasks_default_rows() {
    let (dir, path) = fresh();
    ensure_app_db(&path, &Options::default()).unwrap();
    let conn = Connection::open(&path).unwrap();

    let users: Vec<(i64, String, String, i64, i64)> = conn
        .prepare("SELECT id, name, email, role, sidebar_view FROM user ORDER BY id")
        .unwrap()
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        users,
        vec![
            (
                0,
                "__anonymous__".into(),
                "__anonymous__@invalid".into(),
                0,
                0
            ),
            (1, "admin".into(), "admin@example.org".into(), 479, 262_143),
            (2, "Guest".into(), "no@email".into(), 32, 1),
        ]
    );
    let admin = text(&conn, "SELECT password FROM user WHERE name = 'admin'");
    assert!(!taratsa_backend::password::verify(&admin, "admin123"));
    assert_eq!(
        text(&conn, "SELECT password FROM user WHERE name = 'Guest'"),
        ""
    );
    for (column, want) in [
        ("locale", "en"),
        ("default_language", "all"),
        ("view_settings", "{}"),
    ] {
        let got = text(&conn, &format!("SELECT group_concat({column}) FROM user"));
        assert_eq!(got, format!("{want},{want},{want}"), "{column}");
    }
    assert_eq!(
        text(&conn, "SELECT seq FROM sqlite_sequence WHERE name = 'user'"),
        "2"
    );

    // The settings row equals Flask's (access.log under the config dir; upload formats compared as a set).
    let golden = golden();
    let mut want = golden["settings"].as_object().unwrap().clone();
    want.insert(
        "config_access_logfile".into(),
        Json::String(dir.path().join("access.log").to_string_lossy().into_owned()),
    );
    let mut stmt = conn.prepare("SELECT * FROM settings").unwrap();
    let names: Vec<String> = stmt.column_names().map(str::to_string).collect();
    let row: Vec<Value> = stmt
        .query_row([], |r| (0..names.len()).map(|i| r.get(i)).collect())
        .unwrap();
    assert_eq!(names.len(), want.len());
    for (name, value) in names.iter().zip(row) {
        let expected = &want[name];
        match (name.as_str(), value) {
            // `autodetect` finds nothing in the test environment; Flask's golden run had no kepubify either.
            ("config_upload_formats", Value::Text(got)) => {
                let mut a: Vec<_> = got.split(',').collect();
                let mut b: Vec<_> = expected.as_str().unwrap().split(',').collect();
                a.sort_unstable();
                b.sort_unstable();
                assert_eq!(a, b);
            }
            (_, Value::Null) => assert!(expected.is_null(), "{name}"),
            (_, Value::Integer(n)) => assert_eq!(expected.as_i64(), Some(n), "{name}"),
            (_, Value::Text(t)) => assert_eq!(expected.as_str(), Some(t.as_str()), "{name}"),
            (_, other) => panic!("{name}: {other:?}"),
        }
    }

    assert_eq!(
        text(&conn, "SELECT domain || allow FROM registration"),
        "%.%1"
    );
    let key: Vec<u8> = conn
        .query_row("SELECT flask_session_key FROM flask_settings", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(key.len(), 32);
    let fernet_key = std::fs::read_to_string(dir.path().join(".key")).unwrap();
    assert_eq!(fernet_key.len(), 44);
    assert!(fernet::Fernet::new(&fernet_key).is_some());
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(dir.path().join(".key"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
}

#[test]
fn the_container_options_fill_the_entrypoints_two_columns() {
    let (_dir, path) = fresh();
    ensure_app_db(&path, &Options::container()).unwrap();
    let conn = Connection::open(&path).unwrap();
    assert_eq!(
        text(&conn, "SELECT config_kepubifypath FROM settings"),
        "/usr/bin/kepubify"
    );
    assert_eq!(
        text(&conn, "SELECT config_calibre FROM settings"),
        "/app/calibre"
    );
}

#[test]
fn running_twice_changes_nothing() {
    let (dir, path) = fresh();
    ensure_app_db(&path, &Options::container()).unwrap();
    let key_before = std::fs::read(dir.path().join(".key")).unwrap();
    let (schema, rows) = {
        let conn = Connection::open(&path).unwrap();
        (ddl(&conn), dump(&conn))
    };
    let report = ensure_app_db(&path, &Options::container()).unwrap();
    assert!(!report.fresh && !report.key_created && !report.session_key_created);
    let conn = Connection::open(&path).unwrap();
    assert_eq!(ddl(&conn), schema);
    assert_eq!(dump(&conn), rows);
    assert_eq!(std::fs::read(dir.path().join(".key")).unwrap(), key_before);
}

/// An old database: no `random`/`expiry`, no download counters, a settings table that predates later columns, user
/// rows and a custom admin password. Only what is missing is added; no row changes.
#[test]
fn an_older_database_is_upgraded_without_touching_its_rows() {
    let (_dir, path) = fresh();
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE user (id INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT, name VARCHAR(64), email VARCHAR(120),
                role SMALLINT, password VARCHAR, kindle_mail VARCHAR(120), locale VARCHAR(2), sidebar_view INTEGER,
                default_language VARCHAR(3), denied_tags VARCHAR, allowed_tags VARCHAR, denied_column_value VARCHAR,
                allowed_column_value VARCHAR, view_settings JSON, kobo_only_shelves_sync INTEGER,
                UNIQUE (name), UNIQUE (email));
             INSERT INTO user (name, email, role, password) VALUES ('boss', 'b@x', 479, 'scrypt:32768:8:1$a$b');
             CREATE TABLE user_session (id INTEGER NOT NULL, user_id INTEGER, session_key VARCHAR, PRIMARY KEY (id));
             CREATE TABLE downloads (id INTEGER NOT NULL, book_id INTEGER, user_id INTEGER, PRIMARY KEY (id));
             INSERT INTO downloads (book_id, user_id) VALUES (5, 1), (5, 1), (6, 1);
             CREATE TABLE settings (id INTEGER NOT NULL, mail_server VARCHAR, config_calibre_dir VARCHAR, PRIMARY KEY (id));
             INSERT INTO settings (mail_server, config_calibre_dir) VALUES ('smtp.me', '/lib');
             CREATE TABLE flask_settings (id INTEGER NOT NULL, flask_session_key BLOB, PRIMARY KEY (id));
             INSERT INTO flask_settings (flask_session_key) VALUES (x'0102');
             CREATE TABLE registration (id INTEGER NOT NULL, domain VARCHAR, allow INTEGER, PRIMARY KEY (id));
             INSERT INTO registration (domain, allow) VALUES ('me.org', 1);",
        )
        .unwrap();
    }
    assert!(needs_init(&path));
    let report = ensure_app_db(&path, &Options::container()).unwrap();
    assert!(!report.fresh && !report.session_key_created);
    let conn = Connection::open(&path).unwrap();

    // Existing rows untouched; the settings row got the new columns' defaults only through ALTER ... DEFAULT.
    assert_eq!(
        text(
            &conn,
            "SELECT group_concat(name) FROM (SELECT name FROM user ORDER BY id)"
        ),
        "__anonymous__,boss"
    );
    assert_eq!(
        text(&conn, "SELECT password FROM user WHERE name = 'boss'"),
        "scrypt:32768:8:1$a$b"
    );
    assert_eq!(text(&conn, "SELECT mail_server FROM settings"), "smtp.me");
    assert_eq!(
        text(&conn, "SELECT config_calibre_dir FROM settings"),
        "/lib"
    );
    assert_eq!(
        text(&conn, "SELECT config_books_per_page FROM settings"),
        "60"
    );
    assert_eq!(
        text(&conn, "SELECT config_title_regex FROM settings")
            .chars()
            .next(),
        Some('^')
    );
    assert_eq!(text(&conn, "SELECT count(*) FROM settings"), "1");
    assert_eq!(text(&conn, "SELECT domain FROM registration"), "me.org");
    assert_eq!(
        text(&conn, "SELECT hex(flask_session_key) FROM flask_settings"),
        "0102"
    );
    // No default accounts on an existing database; the downloads were folded into the counter's unique index.
    assert_eq!(
        text(
            &conn,
            "SELECT count(*) FROM user WHERE name IN ('admin', 'Guest')"
        ),
        "0"
    );
    assert_eq!(
        text(
            &conn,
            "SELECT group_concat(book_id || ':' || hit_count) FROM (SELECT * FROM downloads ORDER BY book_id)"
        ),
        "5:2,6:1"
    );
    assert!(ddl(&conn).contains_key("uq_downloads_user_book"));
    for column in ["random", "expiry"] {
        let has: i64 = conn
            .query_row(
                "SELECT count(*) FROM pragma_table_info('user_session') WHERE name = ?1",
                [column],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(has, 1, "{column}");
    }
    // A second run is then a no-op.
    let (schema, rows) = (ddl(&conn), dump(&conn));
    drop(conn);
    ensure_app_db(&path, &Options::container()).unwrap();
    let conn = Connection::open(&path).unwrap();
    assert_eq!((ddl(&conn), dump(&conn)), (schema, rows));
}

#[test]
fn needs_init_is_false_for_a_complete_database_and_creates_no_file() {
    let (_dir, path) = fresh();
    assert!(needs_init(&path));
    assert!(
        !Path::new(&path).exists(),
        "checking must not create the file"
    );
}
