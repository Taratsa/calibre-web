//! Live state of the torrents from the Transmission seeder (`TRANSMISSION_URL`, its JSON RPC), for the dashboard.
//! Read-only: it only asks `torrent-get`. A seeder that cannot be reached is reported, never an error page.

use serde::Deserialize;
use std::collections::HashMap;
use std::time::Duration;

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
    /// `TRANSMISSION_URL` is not set.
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

pub async fn fetch(client: &reqwest::Client) -> Seeder {
    let Some(url) = std::env::var("TRANSMISSION_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())
    else {
        return Seeder::NotConfigured;
    };
    let user = std::env::var("TRANSMISSION_USER").unwrap_or_default();
    let pass = std::env::var("TRANSMISSION_PASS").unwrap_or_default();
    let request = serde_json::json!({
        "method": "torrent-get",
        "arguments": {"fields": ["hashString", "status", "percentDone", "peersConnected", "uploadedEver", "errorString"]}
    });
    let mut session = String::new();
    // Transmission answers 409 with the session id the first time; send it back once.
    for _ in 0..2 {
        let mut call = client
            .post(&url)
            .timeout(Duration::from_secs(4))
            .json(&request);
        if !user.is_empty() {
            call = call.basic_auth(&user, Some(&pass));
        }
        if !session.is_empty() {
            call = call.header("X-Transmission-Session-Id", &session);
        }
        let response = match call.send().await {
            Ok(response) => response,
            Err(error) => return Seeder::Unreachable(error.to_string()),
        };
        if response.status() == reqwest::StatusCode::CONFLICT {
            session = response
                .headers()
                .get("X-Transmission-Session-Id")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            continue;
        }
        if !response.status().is_success() {
            return Seeder::Unreachable(format!("HTTP {}", response.status()));
        }
        return match response
            .bytes()
            .await
            .map_err(|e| e.to_string())
            .and_then(|b| parse(&b))
        {
            Ok(map) => Seeder::Torrents(map),
            Err(error) => Seeder::Unreachable(error),
        };
    }
    Seeder::Unreachable("no session id".to_owned())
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
}
