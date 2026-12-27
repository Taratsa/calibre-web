//! The public face of the torrents: `GET /api/torrent` (the newest batch, every batch and the stable BEP 46 pointer as
//! JSON), `GET /api/torrent/latest.torrent` and `GET /api/torrent/<name>.torrent` (their metainfo). The Astro page
//! `/torrent/` and its RSS feed render these, so one stable URL always reaches the newest batch while every earlier
//! batch keeps seeding.
//!
//! Anonymous, read-only, same gate as `/files` (refused when anonymous browsing is off). Nothing here reveals a path or
//! a library file name: the metainfo is what any peer downloads anyway.

use crate::AppState;
use crate::seeder::{self, Seeder};
use crate::torrent::{self, Entry};
use axum::Router;
use axum::extract::{Path as UrlPath, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::json;
use std::sync::Arc;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/torrent", get(latest_json))
        .route("/api/torrent/latest.torrent", get(latest_file))
        .route("/api/torrent/full.torrent", get(full_file))
        .route("/api/torrent/metadata.torrent", get(metadata_file))
        .route("/api/torrent/ocr.torrent", get(ocr_file))
        .route("/api/torrent/{file}", get(batch_file))
}

/// `pustaka-<yyyymmdd>` or `pustaka-<yyyymmdd>-<n>`: the only shape `next_name` writes.
pub fn is_batch_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("pustaka-") else {
        return false;
    };
    let (date, suffix) = rest
        .split_once('-')
        .map_or((rest, None), |(d, n)| (d, Some(n)));
    date.len() == 8
        && date.bytes().all(|b| b.is_ascii_digit())
        && suffix.is_none_or(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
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

fn seeder_view(entry: &Entry, seeder: &Seeder) -> (Option<&'static str>, Option<u64>) {
    match seeder {
        Seeder::Torrents(map) => map.get(&entry.infohash).map_or((None, None), |stat| {
            (Some(stat.status), Some(stat.peers as u64))
        }),
        _ => (None, None),
    }
}

/// What the page shows. `seeder_peers` is the seeder's own count of peers connected right now, or null when it is
/// unknown. `batches` lists every batch newest first; `mutable` is the stable BEP 46 pointer, null until it has been
/// published once.
pub fn describe(
    entry: &Entry,
    all: &[Entry],
    full: Option<&Entry>,
    metadata: Option<&Entry>,
    ocr: Option<&Entry>,
    mutable: Option<&torrent::Mutable>,
    seeder: &Seeder,
) -> serde_json::Value {
    let (status, peers) = seeder_view(entry, seeder);
    let mut ordered: Vec<&Entry> = all.iter().collect();
    ordered.sort_by(|a, b| b.created.cmp(&a.created).then_with(|| b.name.cmp(&a.name)));
    let batches: Vec<serde_json::Value> = ordered
        .into_iter()
        .map(|batch| {
            let (status, peers) = seeder_view(batch, seeder);
            json!({
                "name": batch.name,
                "created": batch.created,
                "infohash": batch.infohash,
                "magnet": batch.magnet,
                "torrent": format!("/api/torrent/{}.torrent", batch.name),
                "bytes": batch.bytes,
                "files": batch.files,
                "seeder_status": status,
                "seeder_peers": peers,
            })
        })
        .collect();
    let collection = |full: &Entry, url: &str| {
        let (status, peers) = seeder_view(full, seeder);
        json!({
            "name": full.name,
            "created": full.created,
            "infohash": full.infohash,
            "magnet": full.magnet,
            "torrent": url,
            "bytes": full.bytes,
            "files": full.files,
            "seeder_status": status,
            "seeder_peers": peers,
        })
    };
    let mutable = mutable.map(|pointer| {
        json!({
            "magnet": pointer.magnet,
            "public_key": pointer.public_key,
            "infohash": pointer.infohash,
            "seq": pointer.seq,
            "published_at": pointer.published_at,
            "fresh": pointer.fresh,
        })
    });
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
        "batches": batches,
        "full": full.map(|item| collection(item, "/api/torrent/full.torrent")),
        "metadata": metadata.map(|item| collection(item, "/api/torrent/metadata.torrent")),
        "ocr": ocr.map(|item| collection(item, "/api/torrent/ocr.torrent")),
        "mutable": mutable,
    })
}

async fn latest_json(State(state): State<Arc<AppState>>) -> Response {
    if let Err(response) = allowed(&state).await {
        return response;
    }
    let dir = torrent::torrent_dir(&state.app_db);
    let (all, full, metadata, ocr, pointer) = tokio::task::spawn_blocking(move || {
        (
            torrent::load_index(&dir),
            newest(torrent::load_full(&dir)),
            newest(torrent::load_metadata(&dir)),
            newest(torrent::load_ocr(&dir)),
            torrent::mutable_feed(&dir, chrono::Utc::now()),
        )
    })
    .await
    .unwrap_or_default();
    let Some(entry) = newest(all.clone()) else {
        return plain(StatusCode::NOT_FOUND, "no torrent has been built yet");
    };
    let body = describe(
        &entry,
        &all,
        full.as_ref(),
        metadata.as_ref(),
        ocr.as_ref(),
        pointer.as_ref(),
        &seeder::fetch().await,
    )
    .to_string();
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
    send_torrent(&dir, &entry).await
}

async fn full_file(State(state): State<Arc<AppState>>) -> Response {
    collection_file(state, torrent::load_full).await
}

async fn metadata_file(State(state): State<Arc<AppState>>) -> Response {
    collection_file(state, torrent::load_metadata).await
}

async fn ocr_file(State(state): State<Arc<AppState>>) -> Response {
    collection_file(state, torrent::load_ocr).await
}

async fn collection_file(
    state: Arc<AppState>,
    load: fn(&std::path::Path) -> Vec<Entry>,
) -> Response {
    if let Err(response) = allowed(&state).await {
        return response;
    }
    let dir = torrent::torrent_dir(&state.app_db);
    let index = dir.clone();
    let entry = tokio::task::spawn_blocking(move || newest(load(&index)))
        .await
        .ok()
        .flatten();
    let Some(entry) = entry else {
        return plain(
            StatusCode::NOT_FOUND,
            "no complete torrent has been built yet",
        );
    };
    send_torrent(&dir, &entry).await
}

/// `GET /api/torrent/<name>.torrent`: one batch, found through the index, never through a path from the URL.
async fn batch_file(
    State(state): State<Arc<AppState>>,
    UrlPath(file): UrlPath<String>,
) -> Response {
    if let Err(response) = allowed(&state).await {
        return response;
    }
    let Some(name) = file.strip_suffix(".torrent").filter(|n| is_batch_name(n)) else {
        return plain(StatusCode::NOT_FOUND, "not found");
    };
    let name = name.to_owned();
    let dir = torrent::torrent_dir(&state.app_db);
    let index = dir.clone();
    let entry = tokio::task::spawn_blocking(move || {
        torrent::load_index(&index)
            .into_iter()
            .find(|e| e.name == name)
    })
    .await
    .ok()
    .flatten();
    let Some(entry) = entry else {
        return plain(StatusCode::NOT_FOUND, "not found");
    };
    send_torrent(&dir, &entry).await
}

async fn send_torrent(dir: &std::path::Path, entry: &Entry) -> Response {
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
        let newer = entry("pustaka-20261219", "2026-12-19T08:00:00Z", "bb");
        let older = entry("pustaka-20261218", "2026-12-18T08:00:00Z", "aa");
        let all = vec![older.clone(), newer.clone()];
        let value = describe(&newer, &all, None, None, None, None, &Seeder::Torrents(map));
        assert_eq!(value["seeder_status"], "seeding");
        assert_eq!(value["seeder_peers"], 3);
        assert_eq!(value["torrent"], "/api/torrent/latest.torrent");
        assert!(value["mutable"].is_null());
        // Every batch is listed, newest first, each with its own file URL and its own seeder numbers.
        assert_eq!(value["batches"][0]["name"], "pustaka-20261219");
        assert_eq!(value["batches"][0]["seeder_peers"], 3);
        assert_eq!(
            value["batches"][1]["torrent"],
            "/api/torrent/pustaka-20261218.torrent"
        );
        assert!(value["batches"][1]["seeder_peers"].is_null());
        let text = value.to_string();
        assert!(!text.contains("/tmp") && !text.contains("stage") && !text.contains("library"));
        let unknown = describe(&newer, &all, None, None, None, None, &Seeder::NotConfigured);
        assert!(unknown["seeder_peers"].is_null());
        let pointer = torrent::Mutable {
            public_key: "ab".repeat(32),
            infohash: "bb".repeat(20),
            seq: 3,
            published_at: "2026-12-19T09:00:00Z".to_owned(),
            fresh: false,
            magnet: "magnet:?xs=urn:btpk:x".to_owned(),
        };
        let with = describe(
            &newer,
            &all,
            Some(&older),
            Some(&older),
            Some(&newer),
            Some(&pointer),
            &Seeder::NotConfigured,
        );
        assert_eq!(with["mutable"]["fresh"], false);
        assert_eq!(with["mutable"]["seq"], 3);
        assert_eq!(with["full"]["torrent"], "/api/torrent/full.torrent");
        assert_eq!(with["metadata"]["torrent"], "/api/torrent/metadata.torrent");
        assert_eq!(with["metadata"]["infohash"], older.infohash);
        assert_eq!(with["ocr"]["torrent"], "/api/torrent/ocr.torrent");
        assert_eq!(with["ocr"]["infohash"], newer.infohash);
        assert_eq!(with["full"]["infohash"], older.infohash);
        assert!(with["mutable"].get("secret").is_none());
    }

    #[test]
    fn only_names_the_builder_writes_reach_the_filesystem() {
        for ok in [
            "pustaka-20261218",
            "pustaka-20261218-2",
            "pustaka-20261218-13",
        ] {
            assert!(is_batch_name(ok), "{ok}");
        }
        for bad in [
            "",
            "pustaka-",
            "pustaka-2026121",
            "pustaka-202612181",
            "pustaka-20261218-",
            "pustaka-20261218-x",
            "pustaka-20261218-2-3",
            "../pustaka-20261218",
            "pustaka-20261218/..",
            "latest",
            "pustaka-2026121a",
        ] {
            assert!(!is_batch_name(bad), "{bad}");
        }
    }
}
