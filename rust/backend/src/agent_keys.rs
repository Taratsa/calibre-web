//! API keys for the operator/agent API (`/api/admin/v1/*`, `admin_api.rs`).
//!
//! A signed-in administrator creates named keys at `/admin/agent-access` (Astro page, actions in `agent_admin.rs`).
//! The plaintext token is shown exactly once (through a short-lived cookie from the create redirect); the database
//! stores only its SHA-256 hash (`agent_api_key.token_hash`), never the token itself. Revoking keeps the row with
//! `revoked_at` for the record. `last_used_at` is written at most once a minute per key so ordinary reads stay cheap.

use crate::{authdb, random, settings};
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use std::path::Path;

/// At most this many unrevoked keys can exist at once.
pub const MAX_ACTIVE_KEYS: i64 = 50;
/// Upper bound for the human-readable key name shown in the dashboard and audit log.
pub const MAX_NAME_CHARS: usize = 64;
pub const TOKEN_PREFIX: &str = "pk_";
/// Do not rewrite `last_used_at` more often than this per key.
const TOUCH_INTERVAL_SECONDS: i64 = 60;

const DDL: &str = "CREATE TABLE IF NOT EXISTS agent_api_key (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL,
    token_hash TEXT NOT NULL UNIQUE,
    created_by INTEGER,
    created_at TEXT NOT NULL,
    last_used_at TEXT,
    revoked_at TEXT
);";

/// Create the key table (idempotent). Called from `authdb::ensure_schema` at start-up.
pub fn ensure_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(DDL)
}

fn stamp(at: chrono::DateTime<chrono::Utc>) -> String {
    at.format("%Y-%m-%d %H:%M:%S%.6f").to_string()
}

/// SHA-256 hex of a token: what the database stores and compares against the bearer header.
pub fn hash_token(token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(token.as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ApiKey {
    pub id: i64,
    pub name: String,
    pub created_by: Option<i64>,
    pub created_at: String,
    pub last_used_at: Option<String>,
    pub revoked_at: Option<String>,
}

pub enum CreateError {
    InvalidName(&'static str),
    Limit,
    Db(rusqlite::Error),
}

impl From<rusqlite::Error> for CreateError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Db(error)
    }
}

fn check_name(name: &str) -> Result<&str, &'static str> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("Give the key a name");
    }
    if trimmed.chars().count() > MAX_NAME_CHARS {
        return Err("The name is too long");
    }
    if trimmed.chars().any(char::is_control) {
        return Err("The name contains invalid characters");
    }
    Ok(trimmed)
}

fn read_key(row: &rusqlite::Row<'_>) -> rusqlite::Result<ApiKey> {
    Ok(ApiKey {
        id: row.get(0)?,
        name: row.get(1)?,
        created_by: row.get(2)?,
        created_at: row.get(3)?,
        last_used_at: row.get(4)?,
        revoked_at: row.get(5)?,
    })
}

/// Creates a key and returns it with its plaintext token. The caller shows the token once and drops it.
pub fn create(app_db: &Path, name: &str, created_by: i64) -> Result<(ApiKey, String), CreateError> {
    let name = check_name(name).map_err(CreateError::InvalidName)?;
    let conn = authdb::open(app_db)?;
    let active: i64 = conn.query_row(
        "SELECT count(*) FROM agent_api_key WHERE revoked_at IS NULL",
        [],
        |row| row.get(0),
    )?;
    if active >= MAX_ACTIVE_KEYS {
        return Err(CreateError::Limit);
    }
    let token = format!("{TOKEN_PREFIX}{}", random::hex(32));
    let created_at = stamp(chrono::Utc::now());
    conn.execute(
        "INSERT INTO agent_api_key (name, token_hash, created_by, created_at)
         VALUES (?1, ?2, ?3, ?4)",
        params![name, hash_token(&token), created_by, created_at],
    )?;
    Ok((
        ApiKey {
            id: conn.last_insert_rowid(),
            name: name.to_owned(),
            created_by: Some(created_by),
            created_at,
            last_used_at: None,
            revoked_at: None,
        },
        token,
    ))
}

/// Every key, active first (newest first), then revoked.
pub fn list(app_db: &Path) -> rusqlite::Result<Vec<ApiKey>> {
    let conn = settings::open_read_only(app_db)?;
    let mut statement = conn.prepare(
        "SELECT id, name, created_by, created_at, last_used_at, revoked_at
         FROM agent_api_key ORDER BY revoked_at IS NOT NULL, id DESC",
    )?;
    let rows = statement.query_map([], read_key)?;
    rows.collect()
}

/// How many keys can still authenticate a request.
pub fn active_count(app_db: &Path) -> rusqlite::Result<i64> {
    let conn = settings::open_read_only(app_db)?;
    conn.query_row(
        "SELECT count(*) FROM agent_api_key WHERE revoked_at IS NULL",
        [],
        |row| row.get(0),
    )
}

/// Revokes a key. Returns its name when the row exists (a second revoke is a no-op that still reports it).
pub fn revoke(app_db: &Path, id: i64) -> rusqlite::Result<Option<String>> {
    let conn = authdb::open(app_db)?;
    let name: Option<String> = conn
        .query_row(
            "SELECT name FROM agent_api_key WHERE id = ?1",
            [id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(name) = name else {
        return Ok(None);
    };
    conn.execute(
        "UPDATE agent_api_key SET revoked_at = ?2 WHERE id = ?1 AND revoked_at IS NULL",
        params![id, stamp(chrono::Utc::now())],
    )?;
    Ok(Some(name))
}

/// The id of the active key whose token matches, if any. Refreshes `last_used_at` when it is stale.
pub fn verify(app_db: &Path, token: &str) -> rusqlite::Result<Option<i64>> {
    if token.is_empty() {
        return Ok(None);
    }
    let conn = authdb::open(app_db)?;
    let id: Option<i64> = conn
        .query_row(
            "SELECT id FROM agent_api_key WHERE token_hash = ?1 AND revoked_at IS NULL",
            [hash_token(token)],
            |row| row.get(0),
        )
        .optional()?;
    let Some(id) = id else {
        return Ok(None);
    };
    let now = chrono::Utc::now();
    let cutoff = stamp(now - chrono::Duration::seconds(TOUCH_INTERVAL_SECONDS));
    conn.execute(
        "UPDATE agent_api_key SET last_used_at = ?2
         WHERE id = ?1 AND (last_used_at IS NULL OR last_used_at < ?3)",
        params![id, stamp(now), cutoff],
    )?;
    Ok(Some(id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn database() -> (TempDir, std::path::PathBuf) {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("app.db");
        let conn = Connection::open(&path).unwrap();
        ensure_schema(&conn).unwrap();
        (dir, path)
    }

    #[test]
    fn created_keys_are_stored_hashed_and_only_active_ones_verify() {
        let (_dir, path) = database();
        let (key, token) = match create(&path, "  omp main  ", 1) {
            Ok(value) => value,
            Err(CreateError::Db(error)) => panic!("{error}"),
            Err(_) => panic!("valid name refused"),
        };
        assert_eq!(key.name, "omp main");
        assert!(token.starts_with(TOKEN_PREFIX));
        assert_eq!(token.len(), TOKEN_PREFIX.len() + 64);
        let stored: String = Connection::open(&path)
            .unwrap()
            .query_row(
                "SELECT token_hash FROM agent_api_key WHERE id = ?1",
                [key.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored, hash_token(&token));
        assert_ne!(stored, token);

        assert_eq!(verify(&path, &token).unwrap(), Some(key.id));
        assert_eq!(verify(&path, "pk_wrong").unwrap(), None);
        let used = list(&path).unwrap();
        assert_eq!(used.len(), 1);
        assert!(used[0].last_used_at.is_some());

        assert_eq!(revoke(&path, key.id).unwrap().as_deref(), Some("omp main"));
        assert_eq!(verify(&path, &token).unwrap(), None);
        assert_eq!(active_count(&path).unwrap(), 0);
        assert_eq!(revoke(&path, key.id).unwrap().as_deref(), Some("omp main"));
        assert_eq!(revoke(&path, 999).unwrap(), None);
    }

    #[test]
    fn last_used_at_is_not_rewritten_within_the_throttle_window() {
        let (_dir, path) = database();
        let (key, token) = match create(&path, "agent", 1) {
            Ok(value) => value,
            Err(_) => panic!("create failed"),
        };
        verify(&path, &token).unwrap();
        let first = list(&path).unwrap()[0].last_used_at.clone();
        assert!(first.is_some());
        verify(&path, &token).unwrap();
        assert_eq!(list(&path).unwrap()[0].last_used_at, first);
        let conn = Connection::open(&path).unwrap();
        conn.execute(
            "UPDATE agent_api_key SET last_used_at = '2000-01-01 00:00:00.000000' WHERE id = ?1",
            [key.id],
        )
        .unwrap();
        verify(&path, &token).unwrap();
        assert_ne!(
            list(&path).unwrap()[0].last_used_at.as_deref(),
            Some("2000-01-01 00:00:00.000000")
        );
    }

    #[test]
    fn names_are_validated_and_the_active_count_is_capped() {
        let (_dir, path) = database();
        for name in ["", "   ", &"x".repeat(MAX_NAME_CHARS + 1), "a\nb"] {
            assert!(matches!(
                create(&path, name, 1),
                Err(CreateError::InvalidName(_))
            ));
        }
        assert!(list(&path).unwrap().is_empty());
        let (_key, token) = match create(&path, &"k".repeat(MAX_NAME_CHARS), 1) {
            Ok(value) => value,
            Err(_) => panic!("the maximum name length must be accepted"),
        };
        let conn = Connection::open(&path).unwrap();
        for index in 1..MAX_ACTIVE_KEYS {
            conn.execute(
                "INSERT INTO agent_api_key (name, token_hash, created_at) VALUES (?1, ?2, 'now')",
                params![
                    format!("bulk {index}"),
                    hash_token(&format!("pk_bulk_{index}"))
                ],
            )
            .unwrap();
        }
        assert!(matches!(
            create(&path, "one too many", 1),
            Err(CreateError::Limit)
        ));
        let first = list(&path).unwrap().into_iter().last().unwrap();
        assert_eq!(first.name, "k".repeat(MAX_NAME_CHARS));
        // Revoking frees a slot.
        revoke(&path, list(&path).unwrap().into_iter().next().unwrap().id).unwrap();
        assert!(create(&path, "replacement", 1).is_ok());
        assert!(verify(&path, &token).unwrap().is_some());
    }
}
