//! `app.db` reads and writes of the user editor. One short-lived connection per call (`authdb::open`: foreign keys on,
//! 30 s busy timeout), every write in ONE transaction that also bumps `rust_changes` so Flask drops what it cached.
//!
//! `authdb::open` keeps foreign keys ON, but `delete_user` turns them OFF on its own connection, exactly like Flask's
//! ORM engine: `audit_log` rows keep pointing at a deleted account (AGENTS.md, "FK policy"), so enforcement would
//! refuse the delete.

use crate::authdb;
use rusqlite::{OptionalExtension, params};
use std::path::Path;

#[derive(Debug, Clone, Default)]
pub struct User {
    pub id: i64,
    pub name: String,
    pub email: String,
    pub role: i64,
    pub kindle_mail: String,
    pub locale: String,
    pub sidebar_view: i64,
    pub default_language: String,
    pub allowed_tags: String,
    pub denied_tags: String,
    pub allowed_column_value: String,
    pub denied_column_value: String,
    pub kobo_only_shelves_sync: bool,
}

/// What a new account starts from (`config_default_*` and the template restrictions).
#[derive(Debug, Clone, Default)]
pub struct Defaults {
    pub role: i64,
    pub sidebar_view: i64,
    pub locale: String,
    pub default_language: String,
    pub allowed_tags: String,
    pub denied_tags: String,
    pub allowed_column_value: String,
    pub denied_column_value: String,
}

/// The settings the editor reads besides the user row.
#[derive(Debug, Clone, Default)]
pub struct EditorSettings {
    pub defaults: Defaults,
    pub uploading: bool,
    pub kobo_sync: bool,
    pub public_registration: bool,
    pub anonymous_browse: bool,
    pub policy: crate::password::Policy,
    pub password_min_length: i64,
    pub mail_configured: bool,
}

const USER_COLUMNS: &str = "id, name, email, role, kindle_mail, locale, sidebar_view, default_language, \
     allowed_tags, denied_tags, allowed_column_value, denied_column_value, kobo_only_shelves_sync";

fn read_user(row: &rusqlite::Row<'_>) -> rusqlite::Result<User> {
    let text = |i: usize| {
        row.get::<_, Option<String>>(i)
            .map(Option::unwrap_or_default)
    };
    Ok(User {
        id: row.get(0)?,
        name: text(1)?,
        email: text(2)?,
        role: row.get::<_, Option<i64>>(3)?.unwrap_or(0),
        kindle_mail: text(4)?,
        locale: text(5)?,
        sidebar_view: row.get::<_, Option<i64>>(6)?.unwrap_or(0),
        default_language: text(7)?,
        allowed_tags: text(8)?,
        denied_tags: text(9)?,
        allowed_column_value: text(10)?,
        denied_column_value: text(11)?,
        kobo_only_shelves_sync: row.get::<_, Option<i64>>(12)?.unwrap_or(0) != 0,
    })
}

pub fn find(app_db: &Path, id: i64) -> rusqlite::Result<Option<User>> {
    let conn = authdb::open(app_db)?;
    conn.query_row(
        &format!("SELECT {USER_COLUMNS} FROM user WHERE id = ?1"),
        [id],
        read_user,
    )
    .optional()
}

/// The stored werkzeug hash, for the re-authentication a password change requires.
pub fn password_hash(app_db: &Path, id: i64) -> rusqlite::Result<Option<String>> {
    let conn = authdb::open(app_db)?;
    conn.query_row("SELECT password FROM user WHERE id = ?1", [id], |row| {
        row.get(0)
    })
    .optional()
}

pub fn editor_settings(app_db: &Path) -> rusqlite::Result<EditorSettings> {
    let conn = authdb::open(app_db)?;
    conn.query_row(
        "SELECT config_default_role, config_default_show, config_default_locale, config_default_language,
                config_allowed_tags, config_denied_tags, config_allowed_column_value, config_denied_column_value,
                config_uploading, config_kobo_sync, config_public_reg, config_anonbrowse,
                config_password_policy, config_password_min_length, config_password_number, config_password_lower,
                config_password_upper, config_password_special, config_password_character,
                mail_server, mail_server_type, mail_gmail_token
         FROM settings LIMIT 1",
        [],
        |row| {
            let text = |i: usize| row.get::<_, Option<String>>(i).map(Option::unwrap_or_default);
            let number = |i: usize| row.get::<_, Option<i64>>(i).map(|v| v.unwrap_or(0));
            let flag = |i: usize| number(i).map(|v| v != 0);
            let server = text(19)?;
            let kind = number(20)?;
            let token = text(21)?;
            Ok(EditorSettings {
                defaults: Defaults {
                    role: number(0)?,
                    sidebar_view: number(1)?,
                    locale: text(2)?,
                    default_language: text(3)?,
                    allowed_tags: text(4)?,
                    denied_tags: text(5)?,
                    allowed_column_value: text(6)?,
                    denied_column_value: text(7)?,
                },
                uploading: flag(8)?,
                kobo_sync: flag(9)?,
                public_registration: flag(10)?,
                anonymous_browse: flag(11)?,
                policy: crate::password::Policy {
                    enabled: flag(12)?,
                    min_length: usize::try_from(number(13)?).unwrap_or(0),
                    number: flag(14)?,
                    lower: flag(15)?,
                    upper: flag(16)?,
                    special: flag(17)?,
                    character: flag(18)?,
                },
                password_min_length: number(13)?,
                // `get_mail_server_configured`: a non-default SMTP host, or a Gmail token for the Gmail transport.
                mail_configured: (server != "mail.example.org" && kind == 0)
                    || (token != "{}" && !token.is_empty() && kind == 1),
            })
        },
    )
}

/// Every account the dashboard lists apart from the downloads counter (id 0), Guest hidden unless anonymous browsing.
pub fn name_taken(app_db: &Path, name: &str, except: Option<i64>) -> rusqlite::Result<bool> {
    let conn = authdb::open(app_db)?;
    let found: Option<i64> = conn
        .query_row(
            "SELECT id FROM user WHERE lower(name) = lower(?1) AND (?2 IS NULL OR id != ?2) LIMIT 1",
            params![name, except],
            |row| row.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

/// `check_email`'s lookup: another account already uses this address (case-insensitive).
pub fn email_taken(app_db: &Path, email: &str, except: Option<i64>) -> rusqlite::Result<bool> {
    let conn = authdb::open(app_db)?;
    let found: Option<i64> = conn
        .query_row(
            "SELECT id FROM user WHERE lower(email) = lower(?1) AND (?2 IS NULL OR id != ?2) LIMIT 1",
            params![email, except],
            |row| row.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

/// `ub.User.role & ROLE_ADMIN` count of admins other than `id`: the "last admin" guard.
pub fn other_admins(app_db: &Path, id: i64) -> rusqlite::Result<i64> {
    let conn = authdb::open(app_db)?;
    conn.query_row(
        "SELECT COUNT(*) FROM user WHERE (role & 1) = 1 AND id != ?1",
        [id],
        |row| row.get(0),
    )
}

/// `check_valid_domain`: the registration allow/deny lists applied to an address.
pub fn domain_allowed(app_db: &Path, email: &str) -> rusqlite::Result<bool> {
    let conn = authdb::open(app_db)?;
    let count = |allow: i64| -> rusqlite::Result<i64> {
        conn.query_row(
            "SELECT COUNT(*) FROM registration WHERE (?1 LIKE domain AND allow = ?2)",
            params![email, allow],
            |row| row.get(0),
        )
    };
    Ok(count(1)? > 0 && count(0)? == 0)
}

/// Everything a new account row needs. `password_hash` is already hashed.
pub struct NewUser<'a> {
    pub name: &'a str,
    pub email: &'a str,
    pub password_hash: &'a str,
    pub kindle_mail: &'a str,
    pub role: i64,
    pub sidebar_view: i64,
    pub locale: &'a str,
    pub default_language: &'a str,
    pub allowed_tags: &'a str,
    pub denied_tags: &'a str,
    pub allowed_column_value: &'a str,
    pub denied_column_value: &'a str,
    pub kobo_only_shelves_sync: bool,
}

/// `ub.session.add(content); commit()`. Returns the new id. `view_settings` starts as `{}` like the column default.
pub fn create(app_db: &Path, user: &NewUser<'_>) -> rusqlite::Result<i64> {
    let mut conn = authdb::open(app_db)?;
    let tx = conn.transaction()?;
    tx.execute(
        "INSERT INTO user (name, email, role, password, kindle_mail, locale, sidebar_view, default_language,
                           denied_tags, allowed_tags, denied_column_value, allowed_column_value, view_settings,
                           kobo_only_shelves_sync)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, '{}', ?13)",
        params![
            user.name,
            user.email,
            user.role,
            user.password_hash,
            user.kindle_mail,
            user.locale,
            user.sidebar_view,
            user.default_language,
            user.denied_tags,
            user.allowed_tags,
            user.denied_column_value,
            user.allowed_column_value,
            i64::from(user.kobo_only_shelves_sync),
        ],
    )?;
    let id = tx.last_insert_rowid();
    authdb::touch_external(&tx)?;
    tx.commit()?;
    Ok(id)
}

/// The columns one save of the editor may change. `password_hash` is `None` to keep the current one.
pub struct Update<'a> {
    pub name: &'a str,
    pub email: &'a str,
    pub kindle_mail: &'a str,
    pub role: i64,
    pub sidebar_view: i64,
    pub locale: &'a str,
    pub default_language: &'a str,
    pub kobo_only_shelves_sync: bool,
    pub password_hash: Option<&'a str>,
}

pub fn update(app_db: &Path, id: i64, change: &Update<'_>) -> rusqlite::Result<()> {
    let mut conn = authdb::open(app_db)?;
    let tx = conn.transaction()?;
    tx.execute(
        "UPDATE user SET name = ?2, email = ?3, kindle_mail = ?4, role = ?5, sidebar_view = ?6, locale = ?7,
                         default_language = ?8, kobo_only_shelves_sync = ?9 WHERE id = ?1",
        params![
            id,
            change.name,
            change.email,
            change.kindle_mail,
            change.role,
            change.sidebar_view,
            change.locale,
            change.default_language,
            i64::from(change.kobo_only_shelves_sync),
        ],
    )?;
    if let Some(hash) = change.password_hash {
        tx.execute(
            "UPDATE user SET password = ?2 WHERE id = ?1",
            params![id, hash],
        )?;
    }
    authdb::touch_external(&tx)?;
    tx.commit()
}

pub fn set_password(app_db: &Path, id: i64, hash: &str) -> rusqlite::Result<()> {
    let mut conn = authdb::open(app_db)?;
    let tx = conn.transaction()?;
    tx.execute(
        "UPDATE user SET password = ?2 WHERE id = ?1",
        params![id, hash],
    )?;
    authdb::touch_external(&tx)?;
    tx.commit()
}

/// Which restriction column of the user row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Column {
    AllowedTags,
    DeniedTags,
    AllowedColumns,
    DeniedColumns,
}

impl Column {
    fn name(self) -> &'static str {
        match self {
            Self::AllowedTags => "allowed_tags",
            Self::DeniedTags => "denied_tags",
            Self::AllowedColumns => "allowed_column_value",
            Self::DeniedColumns => "denied_column_value",
        }
    }
}

pub fn set_restriction(
    app_db: &Path,
    id: i64,
    column: Column,
    value: &str,
) -> rusqlite::Result<()> {
    let mut conn = authdb::open(app_db)?;
    let tx = conn.transaction()?;
    tx.execute(
        &format!("UPDATE user SET {} = ?2 WHERE id = ?1", column.name()),
        params![id, value],
    )?;
    authdb::touch_external(&tx)?;
    tx.commit()
}

/// The children Flask's `_delete_user` removes, in its order, then the account itself.
pub fn delete(app_db: &Path, id: i64) -> rusqlite::Result<()> {
    let mut conn = authdb::open(app_db)?;
    conn.execute_batch("PRAGMA foreign_keys=OFF")?;
    let tx = conn.transaction()?;
    for sql in [
        "DELETE FROM book_read_link WHERE user_id = ?1",
        "DELETE FROM downloads WHERE user_id = ?1",
        "DELETE FROM book_shelf_link WHERE shelf IN (SELECT id FROM shelf WHERE user_id = ?1)",
        "DELETE FROM shelf WHERE user_id = ?1",
        "DELETE FROM bookmark WHERE user_id = ?1",
        "DELETE FROM archived_book WHERE user_id = ?1",
        "DELETE FROM remote_auth_token WHERE user_id = ?1",
        "DELETE FROM user_session WHERE user_id = ?1",
        "DELETE FROM kobo_synced_books WHERE user_id = ?1",
        "DELETE FROM kobo_bookmark WHERE kobo_reading_state_id IN (SELECT id FROM kobo_reading_state WHERE user_id = ?1)",
        "DELETE FROM kobo_statistics WHERE kobo_reading_state_id IN (SELECT id FROM kobo_reading_state WHERE user_id = ?1)",
        "DELETE FROM kobo_reading_state WHERE user_id = ?1",
        "DELETE FROM user WHERE id = ?1",
    ] {
        tx.execute(sql, [id])?;
    }
    authdb::touch_external(&tx)?;
    tx.commit()
}
