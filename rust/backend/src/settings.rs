//! Reads the few settings the Rust routes need from `app.db` (the Flask app owns and writes it).
//! Read on every request, so an admin change in the Flask UI applies at once, as it does there.

use rusqlite::{Connection, OpenFlags, OptionalExtension};
use std::ops::Deref;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub use_google_drive: bool,
    pub embed_metadata: bool,
    pub unicode_filename: bool,
    pub binaries_dir: Option<String>,
    pub kepubify_configured: bool,
    pub calibre_dir: PathBuf,
    pub calibre_split: bool,
    pub calibre_split_dir: PathBuf,
    pub trusted_hosts: String,
    pub title: String,
    pub anonymous_browse: bool,
    pub restricted_column: i64,
    pub reverse_proxy_login: bool,
    pub reverse_proxy_login_header: String,
    pub guest_name: String,
    pub guest_role: i64,
    pub guest_language: String,
    pub guest_denied_tags: String,
    pub guest_allowed_tags: String,
    /// Any series thumbnail rows in `app.db` (type 2); see `load`.
    pub series_thumbnails: bool,
    /// `flask_settings.flask_session_key`: the HMAC key of signed URLs.
    pub session_key: Vec<u8>,
    /// `config_login_type`: 0 local, 1 LDAP, 2/3 OAuth. Only 0 can be answered here.
    pub login_type: i64,
    /// `config_remote_login`: the magic-link page lives on Flask; the login page links to it.
    pub remote_login: bool,
    /// A mail server is configured (`mail_server` set), so "Forgot password?" can work.
    pub mail_configured: bool,
    /// `config_books_per_page`: one feed page.
    pub books_per_page: i64,
    /// `config_check_extensions`: the content of an upload must look like its extension.
    pub check_extensions: bool,
    /// `config_upload_formats`: comma separated extensions; an empty entry allows any.
    pub upload_formats: String,
    /// Any custom column Flask would print in an OPDS entry (every datatype except composite/series). Any makes the
    /// feeds go to Flask, because the entry body renders them.
    pub custom_columns: bool,
    /// Scheduled thumbnail/metadata/OCR window settings owned by app.db.
    pub schedule_start_time: i64,
    pub schedule_duration: i64,
    pub schedule_generate_book_covers: bool,
    pub schedule_generate_series_covers: bool,
    pub schedule_reconnect: bool,
    pub schedule_metadata_backup: bool,
    pub schedule_ocr_scan: bool,
}

impl Settings {
    /// Directory holding the book folders (`config.get_book_path()`).
    pub fn book_path(&self) -> &Path {
        if self.calibre_split {
            &self.calibre_split_dir
        } else {
            &self.calibre_dir
        }
    }

    pub fn metadata_db(&self) -> PathBuf {
        self.calibre_dir.join("metadata.db")
    }
}

pub fn open_read_only(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_secs(5))?;
    Ok(conn)
}

// Idle connections only: checked-out connections are exclusively owned by their caller.
const MAX_IDLE_READERS: usize = 16;
type FileIdentity = (u64, u64);
type IdleReader = (PathBuf, FileIdentity, Connection);
static IDLE_READERS: LazyLock<Mutex<Vec<IdleReader>>> = LazyLock::new(|| Mutex::new(Vec::new()));

fn file_identity(path: &Path) -> rusqlite::Result<FileIdentity> {
    let metadata = std::fs::metadata(path).map_err(|error| {
        rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN),
            Some(error.to_string()),
        )
    })?;
    Ok((metadata.dev(), metadata.ino()))
}

pub(crate) struct ReadOnlyReader {
    path: PathBuf,
    identity: FileIdentity,
    conn: Option<Connection>,
    reusable: bool,
}

impl Deref for ReadOnlyReader {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        self.conn.as_ref().expect("reader owns its connection")
    }
}

impl ReadOnlyReader {
    // A failed operation may have left connection-local state behind.
    pub(crate) fn success(&mut self) {
        self.reusable = true;
    }
}

impl Drop for ReadOnlyReader {
    fn drop(&mut self) {
        if !self.reusable || std::thread::panicking() {
            return;
        }
        let Some(conn) = self.conn.take() else { return };
        if !conn.is_autocommit() || file_identity(&self.path).ok() != Some(self.identity) {
            return;
        }
        if let Ok(mut idle) = IDLE_READERS.lock()
            && idle.len() < MAX_IDLE_READERS
        {
            idle.push((self.path.clone(), self.identity, conn));
        }
    }
}

pub(crate) fn read_only_reader(path: &Path) -> rusqlite::Result<ReadOnlyReader> {
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|error| {
                rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN),
                    Some(error.to_string()),
                )
            })?
            .join(path)
    };
    let identity = file_identity(&path)?;
    let conn = IDLE_READERS.lock().ok().and_then(|mut idle| {
        // Drop entries for older files at this path rather than retaining stale descriptors.
        idle.retain(|(cached_path, cached_identity, _)| {
            cached_path != &path || *cached_identity == identity
        });
        idle.iter()
            .position(|(cached_path, cached_identity, _)| {
                cached_path == &path && *cached_identity == identity
            })
            .map(|index| idle.swap_remove(index).2)
    });
    let conn = match conn {
        Some(conn) => conn,
        None => open_read_only(&path)?,
    };
    if file_identity(&path)? != identity {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN),
            Some("database replaced while opening".to_owned()),
        ));
    }
    Ok(ReadOnlyReader {
        path,
        identity,
        conn: Some(conn),
        reusable: false,
    })
}

pub fn load(app_db: &Path) -> rusqlite::Result<Settings> {
    let conn = open_read_only(app_db)?;
    let mut settings = conn.query_row(
        "SELECT config_use_google_drive, config_embed_metadata, config_unicode_filename, config_binariesdir,
                config_kepubifypath, config_calibre_dir, config_calibre_split, config_calibre_split_dir, config_trustedhosts,
                config_calibre_web_title, config_anonbrowse, config_restricted_column,
                config_allow_reverse_proxy_header_login, config_reverse_proxy_login_header_name,
                config_login_type, config_remote_login, mail_server, config_books_per_page
         FROM settings LIMIT 1",
        [],
        |row| {
            let text = |i: usize| row.get::<_, Option<String>>(i).map(Option::unwrap_or_default);
            let flag = |i: usize| row.get::<_, Option<i64>>(i).map(|v| v.unwrap_or(0) != 0);
            Ok(Settings {
                use_google_drive: flag(0)?,
                embed_metadata: flag(1)?,
                unicode_filename: flag(2)?,
                binaries_dir: row.get::<_, Option<String>>(3)?.filter(|s| !s.is_empty()),
                kepubify_configured: !text(4)?.is_empty(),
                calibre_dir: PathBuf::from(text(5)?),
                calibre_split: flag(6)?,
                calibre_split_dir: PathBuf::from(text(7)?),
                trusted_hosts: text(8)?,
                title: text(9)?,
                anonymous_browse: flag(10)?,
                restricted_column: row.get::<_, Option<i64>>(11)?.unwrap_or(0),
                reverse_proxy_login: flag(12)?,
                reverse_proxy_login_header: text(13)?,
                guest_name: String::new(),
                guest_role: 0,
                guest_language: String::new(),
                guest_denied_tags: String::new(),
                guest_allowed_tags: String::new(),
                series_thumbnails: true,
                session_key: Vec::new(),
                login_type: row.get::<_, Option<i64>>(14)?.unwrap_or(0),
                remote_login: flag(15)?,
                mail_configured: !text(16)?.is_empty(),
                books_per_page: row.get::<_, Option<i64>>(17)?.unwrap_or(30).max(1),
                check_extensions: false,
                upload_formats: "epub,pdf".to_owned(),
                custom_columns: false,
                schedule_start_time: 4,
                schedule_duration: 10,
                schedule_generate_book_covers: false,
                schedule_generate_series_covers: false,
                schedule_reconnect: false,
                schedule_metadata_backup: false,
                schedule_ocr_scan: false,
            })
        },
    )?;
    let (guest_name, guest_role, guest_language, guest_denied_tags, guest_allowed_tags) = conn.query_row(
        "SELECT name, role, default_language, denied_tags, allowed_tags FROM user WHERE (role & 32) = 32 ORDER BY id LIMIT 1",
        [],
        |row| Ok((
            row.get::<_, Option<String>>(0)?.unwrap_or_default(),
            row.get::<_, Option<i64>>(1)?.unwrap_or(0),
            row.get::<_, Option<String>>(2)?.unwrap_or_default(),
            row.get::<_, Option<String>>(3)?.unwrap_or_default(),
            row.get::<_, Option<String>>(4)?.unwrap_or_default(),
        )),
    )?;
    // Upload rules. A separate query so a database without these columns still loads (tests, old files); production has
    // both, and the default is the narrow one.
    if let Ok((check, formats)) = conn.query_row(
        "SELECT config_check_extensions, config_upload_formats FROM settings LIMIT 1",
        [],
        |row| {
            Ok((
                row.get::<_, Option<i64>>(0)?.unwrap_or(0) != 0,
                row.get::<_, Option<String>>(1)?.unwrap_or_default(),
            ))
        },
    ) {
        settings.check_extensions = check;
        settings.upload_formats = formats;
    }
    settings.guest_name = guest_name;
    settings.guest_role = guest_role;
    settings.guest_language = guest_language;
    settings.guest_denied_tags = guest_denied_tags;
    settings.guest_allowed_tags = guest_allowed_tags;
    // `TaskGenerateSeriesThumbnails` (optional, scheduled) stores series thumbnails Flask serves first; while any
    // exist, series covers stay on Flask. A failed query counts as "exist" (the safe side).
    settings.series_thumbnails = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM thumbnail WHERE type = 2)",
        [],
        |row| row.get::<_, i64>(0),
    ) != Ok(0);
    settings.session_key = conn
        .query_row(
            "SELECT flask_session_key FROM flask_settings LIMIT 1",
            [],
            |row| row.get::<_, Option<Vec<u8>>>(0),
        )?
        .unwrap_or_default();
    // A custom column is printed in every OPDS entry body: while one exists, the feeds stay Flask's. A failed query
    // counts as "exists" (the safe side).
    settings.custom_columns = has_custom_columns(&settings.metadata_db()).unwrap_or(true);
    if let Ok(values) = conn.query_row(
        "SELECT schedule_start_time, schedule_duration, schedule_generate_book_covers,
                schedule_generate_series_covers, schedule_reconnect, schedule_metadata_backup, schedule_ocr_scan
         FROM settings LIMIT 1",
        [],
        |row| {
            Ok((
                row.get::<_, Option<i64>>(0)?.unwrap_or(4),
                row.get::<_, Option<i64>>(1)?.unwrap_or(10),
                row.get::<_, Option<i64>>(2)?.unwrap_or(0) != 0,
                row.get::<_, Option<i64>>(3)?.unwrap_or(0) != 0,
                row.get::<_, Option<i64>>(4)?.unwrap_or(0) != 0,
                row.get::<_, Option<i64>>(5)?.unwrap_or(0) != 0,
                row.get::<_, Option<i64>>(6)?.unwrap_or(0) != 0,
            ))
        },
    ) {
        settings.schedule_start_time = values.0;
        settings.schedule_duration = values.1;
        settings.schedule_generate_book_covers = values.2;
        settings.schedule_generate_series_covers = values.3;
        settings.schedule_reconnect = values.4;
        settings.schedule_metadata_backup = values.5;
        settings.schedule_ocr_scan = values.6;
    }

    Ok(settings)
}

/// What one identity (the anonymous visitor, or a logged-in user) may see, read fresh on every request. Unlike cheap
/// metadata settings, a revocation here must apply to the next request, so this does not go through
/// `AppState::settings`.
#[derive(Debug, Clone)]
pub struct Access {
    pub id: i64,
    pub language: String,
    pub role: i64,
    pub denied: String,
    pub allowed: String,
    /// `sidebar_view`: which sidebar entries this identity may open.
    pub sidebar_view: i64,
    /// `locale`: the translation Flask renders for this identity (`"en"` when the row has none).
    pub locale: String,
    /// This identity has at least one archived book. Flask's `get_filtered_book` hides those, which no Rust query
    /// models, so an identity with archive rows is left to Flask entirely.
    pub has_archived: bool,
}

/// The anonymous visitor's row (the user carrying `ROLE_ANONYMOUS`).
pub fn load_guest_access(app_db: &Path) -> rusqlite::Result<Access> {
    let mut conn = read_only_reader(app_db)?;
    let id: i64 = conn.query_row(
        "SELECT id FROM user WHERE (role & 32) = 32 ORDER BY id LIMIT 1",
        [],
        |row| row.get(0),
    )?;
    let access = access_row(&conn, id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
    conn.success();
    Ok(access)
}

/// The row of `user_id`, or `None` when that user does not exist (Flask's `load_user` then has no user either).
pub fn load_access(app_db: &Path, user_id: Option<i64>) -> rusqlite::Result<Option<Access>> {
    let Some(user_id) = user_id else {
        return load_guest_access(app_db).map(Some);
    };
    let conn = open_read_only(app_db)?;
    access_row(&conn, user_id)
}

fn access_row(conn: &rusqlite::Connection, id: i64) -> rusqlite::Result<Option<Access>> {
    let row = conn
        .query_row(
            "SELECT id, default_language, role, denied_tags, allowed_tags, sidebar_view, locale FROM user WHERE id = ?1",
            [id],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    row.get::<_, Option<i64>>(2)?.unwrap_or(0),
                    row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    row.get::<_, Option<String>>(4)?.unwrap_or_default(),
                    row.get::<_, Option<i64>>(5)?.unwrap_or(0),
                    row.get::<_, Option<String>>(6)?.unwrap_or_default(),
                ))
            },
        )
        .optional()?;
    let Some((id, language, role, denied, allowed, sidebar_view, locale)) = row else {
        return Ok(None);
    };
    let has_archived = conn
        .query_row(
            "SELECT 1 FROM archived_book WHERE user_id = ?1 AND is_archived LIMIT 1",
            [id],
            |_| Ok(()),
        )
        .map(|()| true)
        .or_else(|error| match error {
            rusqlite::Error::QueryReturnedNoRows => Ok(false),
            other => Err(other),
        })?;
    Ok(Some(Access {
        id,
        language,
        role,
        denied,
        allowed,
        sidebar_view,
        locale,
        has_archived,
    }))
}

/// True when `get_cc_columns(config, filter_config_custom_read=True)` is non-empty: a custom column whose datatype is
/// not composite or series (`cc_exceptions` in `cps/db.py`).
pub fn has_custom_columns(metadata_db: &Path) -> rusqlite::Result<bool> {
    let conn = open_read_only(metadata_db)?;
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM custom_columns WHERE datatype NOT IN ('composite', 'series'))",
        [],
        |row| row.get::<_, i64>(0),
    )
    .map(|found| found != 0)
}

#[cfg(test)]
mod reader_tests {
    use super::*;

    fn setup(path: &Path, language: &str) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch("CREATE TABLE user (id INTEGER, default_language TEXT, role INTEGER, denied_tags TEXT, allowed_tags TEXT, sidebar_view INTEGER, locale TEXT); CREATE TABLE archived_book (user_id INTEGER, is_archived INTEGER);").unwrap();
        conn.execute(
            "INSERT INTO user VALUES (1, ?1, 32, '', '', 0, 'en')",
            [language],
        )
        .unwrap();
    }

    #[test]
    fn guest_access_observes_external_updates_and_schema_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.db");
        setup(&path, "eng");
        assert_eq!(load_guest_access(&path).unwrap().language, "eng");
        let writer = Connection::open(&path).unwrap();
        writer
            .execute_batch(
                "UPDATE user SET default_language = 'ind'; ALTER TABLE user ADD COLUMN extra TEXT;",
            )
            .unwrap();
        assert_eq!(load_guest_access(&path).unwrap().language, "ind");
        writer.execute_batch("DROP TABLE archived_book;").unwrap();
        assert!(load_guest_access(&path).is_err());
        writer.execute_batch("CREATE TABLE archived_book (user_id INTEGER, is_archived INTEGER); INSERT INTO archived_book VALUES (1, 1);").unwrap();
        assert!(load_guest_access(&path).unwrap().has_archived);
    }

    #[test]
    fn cached_reader_observes_atomic_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.db");
        let replacement = dir.path().join("replacement.db");
        setup(&path, "eng");
        setup(&replacement, "ind");
        assert_eq!(load_guest_access(&path).unwrap().language, "eng");
        std::fs::rename(&replacement, &path).unwrap();
        assert_eq!(load_guest_access(&path).unwrap().language, "ind");
    }

    #[test]
    fn open_transaction_is_not_reused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.db");
        setup(&path, "eng");
        let mut reader = read_only_reader(&path).unwrap();
        reader.execute_batch("BEGIN").unwrap();
        reader.success();
        drop(reader);
        let reader = read_only_reader(&path).unwrap();
        assert!(reader.is_autocommit());
    }
}
