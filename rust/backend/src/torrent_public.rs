//! The public face of the torrent: `GET /api/torrent` (the newest torrent as JSON) and
//! `GET /api/torrent/latest.torrent` (its metainfo). The Astro page `/torrent/` renders the first and links the second,
//! so one stable URL always reaches the newest magnet while earlier torrents keep seeding.
//!
//! Anonymous, read-only, same gate as `/files` (refused when anonymous browsing is off). Nothing here reveals a path or
//! a library file name: the metainfo is what any peer downloads anyway.

use crate::AppState;
use crate::seeder::{self, Seeder};
use crate::torrent::{self, Entry};
use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::json;
use std::sync::Arc;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/torrent", get(latest_json))
        .route("/api/torrent/latest.torrent", get(latest_file))
}

/// The newest torrent of the index, by creation time.
pub fn newest(entries: Vec<Entry>) -> Option<Entry> {
    entries
        .into_iter()
        .max_by(|a, b| a.created.cmp(&b.created).then_with(|| a.name.cmp(&b.name)))
}

fn stamp_headers(response: &mut Response, cache: &'static str) {
    let out = response.headers_mut();
    out.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    out.insert(
        header::HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
}

fn plain(status: StatusCode, text: &'static str) -> Response {
    let mut response = (status, text).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    stamp_headers(&mut response, "no-store");
    response
}

async fn allowed(state: &Arc<AppState>) -> Result<(), Response> {
    match state.settings().await {
        Ok(settings) if settings.anonymous_browse => Ok(()),
        Ok(_) => Err(plain(StatusCode::NOT_FOUND, "not found")),
        Err(_) => Err(plain(StatusCode::SERVICE_UNAVAILABLE, "unavailable")),
    }
}

/// What the page shows. `seeding` is the seeder's own count of peers connected right now, or null when it is unknown.
pub fn describe(entry: &Entry, seeder: &Seeder) -> serde_json::Value {
    let (status, peers) = match seeder {
        Seeder::Torrents(map) => map
            .get(&entry.infohash)
            .map_or((None, None), |stat| (Some(stat.status), Some(stat.peers))),
        _ => (None, None),
    };
    json!({
        "name": entry.name,
        "created": entry.created,
        "infohash": entry.infohash,
        "magnet": entry.magnet,
        "torrent": "/api/torrent/latest.torrent",
        "bytes": entry.bytes,
        "files": entry.files,
        "piece_length": entry.piece_length,
        "pieces": entry.pieces,
        "seeder_status": status,
        "seeder_peers": peers,
    })
}

async fn latest_json(State(state): State<Arc<AppState>>) -> Response {
    if let Err(response) = allowed(&state).await {
        return response;
    }
    let app_db = state.app_db.clone();
    let entry = tokio::task::spawn_blocking(move || {
        newest(torrent::load_index(&torrent::torrent_dir(&app_db)))
    })
    .await
    .ok()
    .flatten();
    let Some(entry) = entry else {
        return plain(StatusCode::NOT_FOUND, "no torrent has been built yet");
    };
    let body = describe(&entry, &seeder::fetch().await).to_string();
    let mut response = (StatusCode::OK, body).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    // Short: the magnet changes with a build, the seeder numbers change every few seconds.
    stamp_headers(&mut response, "public, max-age=60, s-maxage=60");
    response
}

async fn latest_file(State(state): State<Arc<AppState>>, _headers: HeaderMap) -> Response {
    if let Err(response) = allowed(&state).await {
        return response;
    }
    let dir = torrent::torrent_dir(&state.app_db);
    let index = dir.clone();
    let entry = tokio::task::spawn_blocking(move || newest(torrent::load_index(&index)))
        .await
        .ok()
        .flatten();
    let Some(entry) = entry else {
        return plain(StatusCode::NOT_FOUND, "no torrent has been built yet");
    };
    // The file name comes from the index this process wrote; still, never join a name that contains a separator.
    if entry.torrent_file.contains('/') || entry.torrent_file.contains("..") {
        return plain(StatusCode::NOT_FOUND, "not found");
    }
    match tokio::fs::read(dir.join(&entry.torrent_file)).await {
        Ok(bytes) => {
            let mut response = (StatusCode::OK, bytes).into_response();
            let out = response.headers_mut();
            out.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/x-bittorrent"),
            );
            if let Ok(value) =
                HeaderValue::from_str(&format!("attachment; filename=\"{}\"", entry.torrent_file))
            {
                out.insert(header::CONTENT_DISPOSITION, value);
            }
            stamp_headers(&mut response, "public, max-age=60, s-maxage=60");
            response
        }
        Err(_) => plain(StatusCode::NOT_FOUND, "not found"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, created: &str, hash: &str) -> Entry {
        Entry {
            name: name.to_owned(),
            created: created.to_owned(),
            infohash: hash.to_owned(),
            magnet: format!("magnet:?xt=urn:btih:{hash}"),
            torrent_file: format!("{name}.torrent"),
            bytes: 10,
            files: 2,
            piece_length: 16,
            pieces: 1,
            skipped: 0,
        }
    }

    #[test]
    fn the_newest_torrent_wins_and_a_same_second_tie_breaks_on_name() {
        let list = vec![
            entry("pustaka-20261218", "2026-12-18T08:00:00Z", "aa"),
            entry("pustaka-20261218-2", "2026-12-18T08:00:00Z", "bb"),
            entry("pustaka-20261217", "2026-12-17T08:00:00Z", "cc"),
        ];
        assert_eq!(newest(list).unwrap().infohash, "bb");
        assert!(newest(Vec::new()).is_none());
    }

    #[test]
    fn the_json_names_no_path_and_carries_the_seeders_view_of_this_hash() {
        let mut map = std::collections::HashMap::new();
        map.insert(
            "bb".to_owned(),
            seeder::Stat {
                status: "seeding",
                percent: 100,
                peers: 3,
                uploaded: 0,
                error: String::new(),
            },
        );
        let value = describe(
            &entry("pustaka-x", "2026-12-18T08:00:00Z", "bb"),
            &Seeder::Torrents(map),
        );
        assert_eq!(value["seeder_status"], "seeding");
        assert_eq!(value["seeder_peers"], 3);
        assert_eq!(value["torrent"], "/api/torrent/latest.torrent");
        let text = value.to_string();
        assert!(!text.contains("/tmp") && !text.contains("stage") && !text.contains("library"));
        let unknown = describe(&entry("pustaka-x", "x", "bb"), &Seeder::NotConfigured);
        assert!(unknown["seeder_peers"].is_null());
    }
}
