//! Live state of the torrents from the Transmission seeder (`TRANSMISSION_STATE`, a file with its `torrent-get` reply),
//! for the dashboard. Read-only. A seeder that is not writing it is reported, never an error page.

use serde::Deserialize;
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stat {
    pub status: &'static str,
    pub percent: u32,
    pub peers: u32,
    pub uploaded: u64,
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Seeder {
    /// `TRANSMISSION_STATE` is not set.
    NotConfigured,
    Unreachable(String),
    Torrents(HashMap<String, Stat>),
}

#[derive(Deserialize)]
struct Reply {
    arguments: Option<Arguments>,
}

#[derive(Deserialize)]
struct Arguments {
    #[serde(default)]
    torrents: Vec<Raw>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Raw {
    hash_string: String,
    #[serde(default)]
    status: i64,
    #[serde(default)]
    percent_done: f64,
    #[serde(default)]
    peers_connected: u32,
    #[serde(default)]
    uploaded_ever: u64,
    #[serde(default)]
    error_string: String,
}

fn status_name(code: i64) -> &'static str {
    match code {
        0 => "stopped",
        1 => "waiting to verify",
        2 => "verifying",
        3 => "waiting to download",
        4 => "downloading",
        5 => "waiting to seed",
        6 => "seeding",
        _ => "unknown",
    }
}

fn parse(body: &[u8]) -> Result<HashMap<String, Stat>, String> {
    let reply: Reply = serde_json::from_slice(body).map_err(|e| e.to_string())?;
    Ok(reply
        .arguments
        .map(|a| a.torrents)
        .unwrap_or_default()
        .into_iter()
        .map(|raw| {
            (
                raw.hash_string.to_lowercase(),
                Stat {
                    status: status_name(raw.status),
                    percent: (raw.percent_done * 100.0).floor() as u32,
                    peers: raw.peers_connected,
                    uploaded: raw.uploaded_ever,
                    error: raw.error_string,
                },
            )
        })
        .collect())
}

/// A state file older than this means the seeder (or its writer) stopped; the dashboard says so instead of showing
/// numbers from an hour ago.
const STALE: std::time::Duration = std::time::Duration::from_secs(120);

/// Read the `torrent-get` reply the seeder container writes every 10 s (`docker/seeder/state.sh`). The host firewall
/// drops container-to-host traffic, so the backend cannot call Transmission's RPC itself.
pub fn read_state(path: &std::path::Path) -> Seeder {
    let age = std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok());
    match age {
        None => return Seeder::Unreachable("no state file from the seeder yet".to_owned()),
        Some(age) if age > STALE => {
            return Seeder::Unreachable(format!("state file is {} s old", age.as_secs()));
        }
        Some(_) => {}
    }
    match std::fs::read(path)
        .map_err(|e| e.to_string())
        .and_then(|bytes| parse(&bytes))
    {
        Ok(map) => Seeder::Torrents(map),
        Err(error) => Seeder::Unreachable(error),
    }
}

pub fn state_path() -> Option<std::path::PathBuf> {
    std::env::var_os("TRANSMISSION_STATE")
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
}

pub async fn fetch() -> Seeder {
    let Some(path) = state_path() else {
        return Seeder::NotConfigured;
    };
    tokio::task::spawn_blocking(move || read_state(&path))
        .await
        .unwrap_or_else(|_| Seeder::Unreachable("state read failed".to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_torrent_get_reply_becomes_stats_keyed_by_lowercase_hash() {
        let body = br#"{"result":"success","arguments":{"torrents":[
            {"hashString":"ABCDEF0123","status":6,"percentDone":1,"peersConnected":3,"uploadedEver":4096,"errorString":""},
            {"hashString":"beef","status":2,"percentDone":0.456,"peersConnected":0,"uploadedEver":0,"errorString":"No such file"}]}}"#;
        let map = parse(body).unwrap();
        assert_eq!(
            map["abcdef0123"],
            Stat {
                status: "seeding",
                percent: 100,
                peers: 3,
                uploaded: 4096,
                error: String::new()
            }
        );
        assert_eq!(map["beef"].status, "verifying");
        assert_eq!(map["beef"].percent, 45);
        assert_eq!(map["beef"].error, "No such file");
        assert!(parse(b"not json").is_err());
    }

    #[test]
    fn a_missing_or_stale_state_file_is_reported_not_shown() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        assert!(matches!(read_state(&path), Seeder::Unreachable(m) if m.contains("no state file")));
        std::fs::write(
            &path,
            br#"{"arguments":{"torrents":[{"hashString":"ab","status":6,"percentDone":1}]}}"#,
        )
        .unwrap();
        assert!(
            matches!(read_state(&path), Seeder::Torrents(map) if map["ab"].status == "seeding")
        );
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(600);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert!(matches!(read_state(&path), Seeder::Unreachable(m) if m.contains("old")));
    }
}
