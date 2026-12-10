//! First-boot creation and start-up upgrade of `app.db`, so Flask need not run to prepare the database.
//!
//! This is what `cps.ub.init_db` and `config_sql.load_configuration` did, plus the two `sqlite3 UPDATE`s of
//! `docker/entrypoint.sh`.
//!
//! It creates every table, index, column and default row Flask would on a fresh file, and on an existing file it only
//! adds what is missing: it never alters or drops a column and never rewrites a row that exists. Running it again is a
//! no-op. Tables owned by other slices (`books_fts*`, the duplicate scan caches' contents, `rust_changes`, the
//! second-factor columns of `user`) are not created here; `authdb::ensure_schema` still adds the latter at start-up.
//!
//! Deliberate differences from Flask: `config_upload_formats` lists the upload extensions in a fixed order (Flask joins
//! a Python `set`, so its order changes per process); `flask_dance_oauth` is always created (Flask only when the
//! optional `flask_dance` import works, which it does in the image); the `registration` allow-all row Flask adds on its
//! SECOND start is added here at once; `clean_database` (purging expired remote-login tokens) is left to whoever
//! writes those tokens.

use rusqlite::{Connection, OpenFlags, OptionalExtension, params, types::Value};
use std::fmt;
use std::path::Path;
use std::time::Duration;

/// The DDL `SQLAlchemy` emits for every table `cps/ub.py` and `cps/config_sql.py` declare, with `IF NOT EXISTS`, plus
/// `uq_downloads_user_book` and `ix_thumbnail_entity` (the two indexes `ub.init_db` creates by hand). Generated once
/// from a database `cps.py -d` created; the test compares against that output.
const SCHEMA: &str = include_str!("appdb_schema.sql");

/// `ub._SQLITE_BUSY_SECONDS`.
const BUSY_SECONDS: u64 = 30;

/// `ub.ANONYMOUS_DOWNLOADS_USER_NAME`.
const ANONYMOUS_NAME: &str = "__anonymous__";

/// `constants.ADMIN_USER_ROLES`: every role bit but anonymous (1|2|4|8|16|64|128|256).
const ADMIN_ROLES: i64 = 479;
/// `constants.ADMIN_USER_SIDEBAR`: `(SIDEBAR_LIST << 1) - 1`.
const ADMIN_SIDEBAR: i64 = 262_143;
/// `constants.ROLE_ANONYMOUS`.
const GUEST_ROLE: i64 = 32;
/// The first-boot admin password: `TARATSA_ADMIN_PASSWORD` when the operator set one, otherwise a random password
/// printed once to the log. The old shared `admin123` made every fresh or restored deployment publicly guessable.
fn initial_admin_password() -> String {
    if let Ok(configured) = std::env::var("TARATSA_ADMIN_PASSWORD")
        && !configured.trim().is_empty()
    {
        return configured;
    }
    let generated = crate::password::generate_random(16);
    tracing::warn!(
        "first boot: created admin with password {generated} (set TARATSA_ADMIN_PASSWORD to choose one); change it after signing in"
    );
    generated
}

/// `constants.EXTENSIONS_UPLOAD`, comma-joined (see the module doc for the order).
const UPLOAD_FORMATS: &str = "txt,pdf,epub,kepub,mobi,azw,azw3,cbr,cbz,cbt,cb7,djvu,djv,prc,doc,docx,fb2,html,rtf,lit,odt,mp3,mp4,ogg,opus,wav,flac,m4a,m4b";

/// How a `settings` column starts out, as the `SQLAlchemy` `default=`.
enum Dv {
    Null,
    Int(i64),
    Text(&'static str),
    /// `<config dir>/access.log` (`logger.DEFAULT_ACCESS_LOG`).
    AccessLog,
    UploadFormats,
}

/// `config_sql._Settings`, in column order after `id`: name, SQL type, default.
const SETTINGS: &[(&str, &str, Dv)] = &[
    ("mail_server", "VARCHAR", Dv::Text("mail.example.org")),
    ("mail_port", "INTEGER", Dv::Int(25)),
    ("mail_use_ssl", "SMALLINT", Dv::Int(0)),
    ("mail_login", "VARCHAR", Dv::Text("mail@example.com")),
    ("mail_password_e", "VARCHAR", Dv::Null),
    ("mail_password", "VARCHAR", Dv::Null),
    (
        "mail_from",
        "VARCHAR",
        Dv::Text("automailer <mail@example.com>"),
    ),
    ("mail_size", "INTEGER", Dv::Int(26_214_400)),
    ("mail_server_type", "SMALLINT", Dv::Int(0)),
    ("mail_gmail_token", "JSON", Dv::Text("{}")),
    ("config_calibre_dir", "VARCHAR", Dv::Null),
    ("config_calibre_uuid", "VARCHAR", Dv::Null),
    ("config_calibre_split", "BOOLEAN", Dv::Int(0)),
    ("config_calibre_split_dir", "VARCHAR", Dv::Null),
    ("config_port", "INTEGER", Dv::Int(8083)),
    ("config_external_port", "INTEGER", Dv::Int(8083)),
    ("config_certfile", "VARCHAR", Dv::Null),
    ("config_keyfile", "VARCHAR", Dv::Null),
    ("config_trustedhosts", "VARCHAR", Dv::Text("")),
    (
        "config_calibre_web_title",
        "VARCHAR",
        Dv::Text("Calibre-Web"),
    ),
    ("config_books_per_page", "INTEGER", Dv::Int(60)),
    ("config_random_books", "INTEGER", Dv::Int(4)),
    ("config_authors_max", "INTEGER", Dv::Int(0)),
    ("config_read_column", "INTEGER", Dv::Int(0)),
    (
        "config_title_regex",
        "VARCHAR",
        Dv::Text(
            r"^(A|The|An|Der|Die|Das|Den|Ein|Eine|Einen|Dem|Des|Einem|Eines|Le|La|Les|L'|Un|Une)(\s+|(?<='))",
        ),
    ),
    ("config_theme", "INTEGER", Dv::Int(0)),
    ("config_log_level", "SMALLINT", Dv::Int(20)),
    ("config_logfile", "VARCHAR", Dv::Text("")),
    ("config_access_log", "SMALLINT", Dv::Int(0)),
    ("config_access_logfile", "VARCHAR", Dv::AccessLog),
    ("config_uploading", "SMALLINT", Dv::Int(0)),
    ("config_anonbrowse", "SMALLINT", Dv::Int(0)),
    ("config_public_reg", "SMALLINT", Dv::Int(0)),
    ("config_remote_login", "BOOLEAN", Dv::Int(0)),
    ("config_kobo_sync", "BOOLEAN", Dv::Int(0)),
    ("config_default_role", "SMALLINT", Dv::Int(0)),
    ("config_default_show", "SMALLINT", Dv::Int(262_143)),
    ("config_default_language", "VARCHAR(3)", Dv::Text("all")),
    ("config_default_locale", "VARCHAR(2)", Dv::Text("en")),
    ("config_columns_to_ignore", "VARCHAR", Dv::Null),
    ("config_denied_tags", "VARCHAR", Dv::Text("")),
    ("config_allowed_tags", "VARCHAR", Dv::Text("")),
    ("config_restricted_column", "SMALLINT", Dv::Int(0)),
    ("config_denied_column_value", "VARCHAR", Dv::Text("")),
    ("config_allowed_column_value", "VARCHAR", Dv::Text("")),
    ("config_use_google_drive", "BOOLEAN", Dv::Int(0)),
    ("config_google_drive_folder", "VARCHAR", Dv::Null),
    (
        "config_google_drive_watch_changes_response",
        "JSON",
        Dv::Text("{}"),
    ),
    ("config_use_goodreads", "BOOLEAN", Dv::Int(0)),
    ("config_goodreads_api_key", "VARCHAR", Dv::Null),
    ("config_googlebooks_api_key", "VARCHAR", Dv::Text("")),
    ("config_register_email", "BOOLEAN", Dv::Int(0)),
    ("config_login_type", "INTEGER", Dv::Int(0)),
    ("config_kobo_proxy", "BOOLEAN", Dv::Int(0)),
    (
        "config_ldap_provider_url",
        "VARCHAR",
        Dv::Text("example.org"),
    ),
    ("config_ldap_port", "SMALLINT", Dv::Int(389)),
    ("config_ldap_authentication", "SMALLINT", Dv::Int(0)),
    (
        "config_ldap_serv_username",
        "VARCHAR",
        Dv::Text("cn=admin,dc=example,dc=org"),
    ),
    ("config_ldap_serv_password_e", "VARCHAR", Dv::Null),
    ("config_ldap_serv_password", "VARCHAR", Dv::Null),
    ("config_ldap_encryption", "SMALLINT", Dv::Int(0)),
    ("config_ldap_cacert_path", "VARCHAR", Dv::Text("")),
    ("config_ldap_cert_path", "VARCHAR", Dv::Text("")),
    ("config_ldap_key_path", "VARCHAR", Dv::Text("")),
    ("config_ldap_dn", "VARCHAR", Dv::Text("dc=example,dc=org")),
    ("config_ldap_user_object", "VARCHAR", Dv::Text("uid=%s")),
    ("config_ldap_member_user_object", "VARCHAR", Dv::Text("")),
    ("config_ldap_openldap", "BOOLEAN", Dv::Int(1)),
    (
        "config_ldap_group_object_filter",
        "VARCHAR",
        Dv::Text("(&(objectclass=posixGroup)(cn=%s))"),
    ),
    (
        "config_ldap_group_members_field",
        "VARCHAR",
        Dv::Text("memberUid"),
    ),
    ("config_ldap_group_name", "VARCHAR", Dv::Text("calibreweb")),
    ("config_kepubifypath", "VARCHAR", Dv::Null),
    ("config_converterpath", "VARCHAR", Dv::Null),
    ("config_binariesdir", "VARCHAR", Dv::Null),
    ("config_calibre", "VARCHAR", Dv::Null),
    ("config_rarfile_location", "VARCHAR", Dv::Null),
    ("config_upload_formats", "VARCHAR", Dv::UploadFormats),
    ("config_unicode_filename", "BOOLEAN", Dv::Int(0)),
    ("config_embed_metadata", "BOOLEAN", Dv::Int(1)),
    ("config_updatechannel", "INTEGER", Dv::Int(0)),
    (
        "config_reverse_proxy_login_header_name",
        "VARCHAR",
        Dv::Null,
    ),
    (
        "config_allow_reverse_proxy_header_login",
        "BOOLEAN",
        Dv::Int(0),
    ),
    ("schedule_start_time", "INTEGER", Dv::Int(4)),
    ("schedule_duration", "INTEGER", Dv::Int(10)),
    ("schedule_generate_book_covers", "BOOLEAN", Dv::Int(0)),
    ("schedule_generate_series_covers", "BOOLEAN", Dv::Int(0)),
    ("schedule_reconnect", "BOOLEAN", Dv::Int(0)),
    ("schedule_metadata_backup", "BOOLEAN", Dv::Int(0)),
    ("schedule_ocr_scan", "BOOLEAN", Dv::Int(0)),
    ("config_password_policy", "BOOLEAN", Dv::Int(1)),
    ("config_password_min_length", "INTEGER", Dv::Int(8)),
    ("config_password_number", "BOOLEAN", Dv::Int(1)),
    ("config_password_lower", "BOOLEAN", Dv::Int(1)),
    ("config_password_upper", "BOOLEAN", Dv::Int(1)),
    ("config_password_character", "BOOLEAN", Dv::Int(1)),
    ("config_password_special", "BOOLEAN", Dv::Int(1)),
    ("config_session", "INTEGER", Dv::Int(1)),
    ("config_ratelimiter", "BOOLEAN", Dv::Int(1)),
    ("config_limiter_uri", "VARCHAR", Dv::Text("")),
    ("config_limiter_options", "VARCHAR", Dv::Text("")),
    ("config_check_extensions", "BOOLEAN", Dv::Int(1)),
];

/// Why [`ensure_app_db`] gave up.
#[derive(Debug)]
pub enum InitError {
    Sqlite(rusqlite::Error),
    Io(std::io::Error),
}

impl fmt::Display for InitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sqlite(error) => write!(f, "database error: {error}"),
            Self::Io(error) => write!(f, "file error: {error}"),
        }
    }
}

impl std::error::Error for InitError {}

impl From<rusqlite::Error> for InitError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

impl From<std::io::Error> for InitError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

/// Container values `docker/entrypoint.sh` wrote with `sqlite3 UPDATE` after Flask's first boot.
#[derive(Debug, Default, Clone)]
pub struct Options {
    /// `settings.config_kepubifypath` when the autodetected value is empty (`/usr/bin/kepubify` in the image).
    pub kepubify_path: Option<String>,
    /// `settings.config_calibre` when it is empty (`/app/calibre` in the image).
    pub calibre_path: Option<String>,
}

impl Options {
    /// The two values the image's entrypoint set on a first run.
    #[must_use]
    pub fn container() -> Self {
        Self {
            kepubify_path: Some("/usr/bin/kepubify".into()),
            calibre_path: Some("/app/calibre".into()),
        }
    }
}

/// What [`ensure_app_db`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// The `user` table did not exist: it was a first boot (admin and Guest accounts were created).
    pub fresh: bool,
    /// A new `.key` file was written next to `app.db`.
    pub key_created: bool,
    /// A new `flask_settings` row (session signing key) was written.
    pub session_key_created: bool,
}

/// Table names of [`SCHEMA`], in file order.
fn schema_statements() -> impl Iterator<Item = &'static str> {
    SCHEMA.split(";\n").map(str::trim).filter(|s| !s.is_empty())
}

fn table_name(statement: &str) -> Option<&str> {
    let rest = statement.strip_prefix("CREATE TABLE IF NOT EXISTS ")?;
    let end = rest.find(" (")?;
    Some(rest[..end].trim_matches('"'))
}

/// Whether `path` must go through [`ensure_app_db`] before the server can use it: the file is missing or empty, or a
/// table Flask creates is absent. Missing columns are not checked here; `init-db` upgrades those.
#[must_use]
pub fn needs_init(path: &Path) -> bool {
    if std::fs::metadata(path).map_or(true, |meta| meta.len() == 0) {
        return true;
    }
    let Ok(conn) = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return true;
    };
    schema_statements().filter_map(table_name).any(|name| {
        conn.query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [name],
            |_| Ok(()),
        )
        .optional()
        .map_or(true, |found| found.is_none())
    })
}

fn column_names(conn: &Connection, table: &str) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info(\"{table}\")"))?;
    let names = stmt.query_map([], |row| row.get::<_, String>(1))?;
    names.collect()
}

fn config_dir(path: &Path) -> std::path::PathBuf {
    std::env::var_os("CALIBRE_DBPATH")
        .map(std::path::PathBuf::from)
        .or_else(|| path.parent().map(Path::to_path_buf))
        .unwrap_or_default()
}

fn default_value(default: &Dv, path: &Path) -> Value {
    match default {
        Dv::Null => Value::Null,
        Dv::Int(n) => Value::Integer(*n),
        Dv::Text(text) => Value::Text((*text).to_string()),
        Dv::AccessLog => Value::Text(
            config_dir(path)
                .join("access.log")
                .to_string_lossy()
                .into_owned(),
        ),
        Dv::UploadFormats => Value::Text(UPLOAD_FORMATS.to_string()),
    }
}

/// `DEFAULT <literal>` for `ALTER TABLE settings ADD COLUMN`, like `config_sql._migrate_table` (NULL defaults add none).
fn default_clause(default: &Dv, path: &Path) -> String {
    match default_value(default, path) {
        Value::Integer(n) => format!(" DEFAULT {n}"),
        Value::Text(text) => format!(" DEFAULT '{}'", text.replace('\'', "''")),
        _ => String::new(),
    }
}

/// `config_sql.get_encryption_key`'s file: written once, mode 0600. An existing file is never replaced (Flask would
/// regenerate one that is not valid base64, orphaning every secret sealed with the old key; that is left to the admin).
fn ensure_key(dir: &Path) -> Result<bool, InitError> {
    let file = dir.join(".key");
    if std::fs::metadata(&file).is_ok_and(|meta| meta.len() > 32) {
        return Ok(false);
    }
    let key = fernet::Fernet::generate_key();
    {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(&file)?.write_all(key.as_bytes())?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(true)
}

/// `config_sql.autodetect_*`: an executable file, and for Calibre both binaries answering `--version`.
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

fn calibre_binaries() -> (String, String) {
    let root = Path::new("/opt/calibre/");
    let binaries = ["ebook-convert", "calibredb"].map(|name| root.join(name));
    let version = regex::RegexBuilder::new(r"\(calibre (.*)\)")
        .case_insensitive(true)
        .build()
        .expect("static pattern");
    let all_answer = binaries.iter().all(|binary| {
        is_executable(binary)
            && std::process::Command::new(binary)
                .arg("--version")
                .output()
                .is_ok_and(|out| {
                    String::from_utf8_lossy(&out.stdout)
                        .lines()
                        .any(|l| version.is_match(l))
                })
    });
    if !all_answer {
        return (String::new(), String::new());
    }
    (
        "/opt/calibre/".into(),
        binaries[0].to_string_lossy().into_owned(),
    )
}

fn first_executable(candidates: &[&str]) -> String {
    candidates
        .iter()
        .find(|candidate| is_executable(Path::new(candidate)))
        .map_or_else(String::new, |found| (*found).to_string())
}

/// Fills the columns Flask autodetects (`ConfigSQL.init_config`) while they are still NULL.
fn autodetect(conn: &Connection) -> rusqlite::Result<()> {
    let null = |column: &str| -> rusqlite::Result<bool> {
        conn.query_row(
            &format!("SELECT {column} IS NULL FROM settings ORDER BY id LIMIT 1"),
            [],
            |row| row.get(0),
        )
    };
    if null("config_binariesdir")? {
        let (dir, converter) = calibre_binaries();
        conn.execute(
            "UPDATE settings SET config_binariesdir = ?1, config_converterpath = ?2",
            params![dir, converter],
        )?;
    }
    if null("config_kepubifypath")? {
        let found = first_executable(&[
            "/opt/kepubify/kepubify-linux-64bit",
            "/opt/kepubify/kepubify-linux-32bit",
        ]);
        conn.execute("UPDATE settings SET config_kepubifypath = ?1", [found])?;
    }
    if null("config_rarfile_location")? {
        let found = first_executable(&["/usr/bin/unrar"]);
        conn.execute("UPDATE settings SET config_rarfile_location = ?1", [found])?;
    }
    Ok(())
}

/// `ub._ensure_download_index`: fold duplicate `(user_id, book_id)` rows into one, then the unique index the counter's
/// upsert needs. Skipped once the index exists, so a database that already has it is not rewritten.
fn ensure_download_index(conn: &Connection) -> rusqlite::Result<()> {
    let present: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'uq_downloads_user_book')",
        [],
        |row| row.get(0),
    )?;
    if present {
        return Ok(());
    }
    conn.execute_batch(
        "WITH totals AS (
             SELECT user_id, book_id, SUM(COALESCE(hit_count, 1)) AS hit_count, MAX(last_hit) AS last_hit
             FROM downloads GROUP BY user_id, book_id
         )
         UPDATE downloads
         SET hit_count = (SELECT totals.hit_count FROM totals
                          WHERE totals.user_id IS downloads.user_id AND totals.book_id IS downloads.book_id),
             last_hit = (SELECT totals.last_hit FROM totals
                         WHERE totals.user_id IS downloads.user_id AND totals.book_id IS downloads.book_id)
         WHERE id IN (SELECT MIN(id) FROM downloads GROUP BY user_id, book_id);
         DELETE FROM downloads WHERE id NOT IN (SELECT MIN(id) FROM downloads GROUP BY user_id, book_id);
         CREATE UNIQUE INDEX IF NOT EXISTS uq_downloads_user_book ON downloads (user_id, book_id);",
    )
}

/// `ub.create_admin_user` / `create_anonymous_user`: the first-boot accounts, ids 1 and 2.
fn create_default_users(conn: &Connection) -> rusqlite::Result<()> {
    let insert = "INSERT INTO user (name, email, role, password, kindle_mail, locale, sidebar_view, default_language,
                      denied_tags, allowed_tags, denied_column_value, allowed_column_value, view_settings,
                      kobo_only_shelves_sync)
                  VALUES (?1, ?2, ?3, ?4, '', 'en', ?5, 'all', '', '', '', '', '{}', 0)";
    let hash = crate::password::generate(&initial_admin_password());
    conn.execute(
        insert,
        params![
            "admin",
            "admin@example.org",
            ADMIN_ROLES,
            hash,
            ADMIN_SIDEBAR
        ],
    )?;
    conn.execute(insert, params!["Guest", "no@email", GUEST_ROLE, "", 1])?;
    Ok(())
}

/// Creates `app.db` and everything Flask's start-up would, or brings an existing one up to date.
///
/// Never alters an existing column or row; idempotent. Everything runs in one transaction: a failure leaves the file as
/// it was.
///
/// # Errors
/// The database cannot be opened or written, or the `.key` file cannot be created.
#[allow(clippy::too_many_lines)]
pub fn ensure_app_db(path: &Path, options: &Options) -> Result<Report, InitError> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf);
    if let Some(dir) = &dir {
        std::fs::create_dir_all(dir)?;
    }
    let key_created = ensure_key(dir.as_deref().unwrap_or_else(|| Path::new(".")))?;
    let mut conn = Connection::open(path)?;
    conn.busy_timeout(Duration::from_secs(BUSY_SECONDS))?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

    let fresh: bool = tx.query_row(
        "SELECT NOT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'user')",
        [],
        |row| row.get(0),
    )?;
    let had_settings_table: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'settings')",
        [],
        |row| row.get(0),
    )?;

    // `Base.metadata.create_all`: tables first, then the columns older databases lack, then the indexes.
    for statement in schema_statements().filter(|s| s.starts_with("CREATE TABLE")) {
        tx.execute_batch(statement)?;
    }
    for (table, column, definition) in [
        ("downloads", "hit_count", "INTEGER NOT NULL DEFAULT 1"),
        (
            "downloads",
            "last_hit",
            "DATETIME NOT NULL DEFAULT '1970-01-01 00:00:00'",
        ),
        ("user_session", "random", "String"),
        ("user_session", "expiry", "Integer"),
    ] {
        if !column_names(&tx, table)?.iter().any(|name| name == column) {
            tx.execute_batch(&format!(
                "ALTER TABLE {table} ADD COLUMN '{column}' {definition}"
            ))?;
        }
    }
    if had_settings_table {
        let present = column_names(&tx, "settings")?;
        for (name, kind, default) in SETTINGS {
            if !present.iter().any(|column| column == name) {
                tx.execute_batch(&format!(
                    "ALTER TABLE settings ADD COLUMN `{name}` {kind}{}",
                    default_clause(default, path)
                ))?;
            }
        }
    }
    ensure_download_index(&tx)?;
    for statement in schema_statements().filter(|s| s.starts_with("CREATE INDEX")) {
        tx.execute_batch(statement)?;
    }

    // `config_sql.load_configuration`: the single settings row.
    if tx.query_row("SELECT COUNT(*) FROM settings", [], |row| {
        row.get::<_, i64>(0)
    })? == 0
    {
        let names: Vec<&str> = SETTINGS.iter().map(|(name, _, _)| *name).collect();
        let marks: Vec<String> = (1..=names.len()).map(|n| format!("?{n}")).collect();
        let values: Vec<Value> = SETTINGS
            .iter()
            .map(|(_, _, default)| default_value(default, path))
            .collect();
        tx.execute(
            &format!(
                "INSERT INTO settings ({}) VALUES ({})",
                names.join(", "),
                marks.join(", ")
            ),
            rusqlite::params_from_iter(values),
        )?;
    }
    autodetect(&tx)?;
    if fresh {
        // The entrypoint's `UPDATE settings SET … WHERE … IS NULL OR LENGTH(…)=0`, on a first run only.
        if let Some(kepubify) = &options.kepubify_path {
            tx.execute(
                "UPDATE settings SET config_kepubifypath = ?1
                 WHERE config_kepubifypath IS NULL OR LENGTH(config_kepubifypath) = 0",
                [kepubify],
            )?;
        }
        if let Some(calibre) = &options.calibre_path {
            tx.execute(
                "UPDATE settings SET config_calibre = ?1 WHERE config_calibre IS NULL OR LENGTH(config_calibre) = 0",
                [calibre],
            )?;
        }
        create_default_users(&tx)?;
    }
    // `ub._ensure_anonymous_downloads_user`: user 0 backs the anonymous download counter.
    tx.execute(
        "INSERT OR IGNORE INTO user (id, name, email, role, password, locale, sidebar_view, default_language,
                                     view_settings)
         VALUES (0, ?1, ?2, 0, '', 'en', 0, 'all', '{}')",
        params![ANONYMOUS_NAME, format!("{ANONYMOUS_NAME}@invalid")],
    )?;
    // `ub.migrate_registration_table`: an empty table gets the allow-everything domain.
    tx.execute(
        "INSERT INTO registration (domain, allow) SELECT '%.%', 1 WHERE NOT EXISTS (SELECT 1 FROM registration)",
        [],
    )?;
    // `config_sql.get_flask_session_key`: the HMAC key of sessions and signed URLs.
    let session_key_created = tx
        .query_row("SELECT 1 FROM flask_settings LIMIT 1", [], |_| Ok(()))
        .optional()?
        .is_none();
    if session_key_created {
        tx.execute(
            "INSERT INTO flask_settings (flask_session_key) VALUES (?1)",
            [crate::random::bytes::<32>().to_vec()],
        )?;
    }
    tx.commit()?;
    Ok(Report {
        fresh,
        key_created,
        session_key_created,
    })
}

/// Put `app.db` in WAL mode (idempotent, persistent). Rollback-journal mode makes every commit block readers and
/// lets a slow reader delay a writer; WAL keeps readers running during writes. A no-op when another connection already
/// set it.
pub fn ensure_wal(path: &Path) -> rusqlite::Result<()> {
    let conn = Connection::open(path)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.execute_batch("PRAGMA journal_mode=WAL;")?;
    Ok(())
}
