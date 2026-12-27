//! `/admin/torrent`: the torrents of the library and of `metadata.db`, the buttons that build them, and the `.torrent`
//! downloads. Core in `torrent.rs`; the dashboard shows the same index.

use crate::AppState;
use crate::admin::{csrf_value, require_admin};
use crate::auth_page;
use crate::download::escape_html as e;
use crate::jobs::{Ctx, Job};
use crate::seeder::{self, Seeder};
use crate::torrent::{self, Entry};
use crate::twofa::{csrf_ok, now, parse_form, redirect};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

const FORBIDDEN: (&str, &str) = (
    "Only administrators can manage torrents.",
    "Hanya administrator yang dapat mengelola torrent.",
);

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/admin/torrent", get(page))
        .route("/admin/torrent/run", post(run))
        .route("/admin/torrent/file/{name}", get(download))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Build,
    /// Only the complete-collection torrent (also built after every batch).
    Full,
    Metadata,
    Ocr,
    Relink,
}

pub struct TorrentBuild {
    pub kind: Kind,
    pub dir: PathBuf,
    pub metadata_db: PathBuf,
    pub library: PathBuf,
    pub cache: PathBuf,
}

impl Job for TorrentBuild {
    fn name(&self) -> String {
        match self.kind {
            Kind::Build => "Torrent: next batch",
            Kind::Full => "Torrent: whole collection",
            Kind::Metadata => "Torrent: metadata",
            Kind::Ocr => "Torrent: OCR text",
            Kind::Relink => "Torrent: relink",
        }
        .to_owned()
    }

    fn cancellable(&self) -> bool {
        true
    }

    fn run(self: Box<Self>, ctx: &Ctx) -> Result<(), String> {
        std::fs::create_dir_all(&self.dir).map_err(|e| format!("{}: {e}", self.dir.display()))?;
        let mut progress = |fraction: f64, message: &str| {
            ctx.progress(fraction);
            ctx.message(message.to_owned());
        };
        let cancelled = || ctx.cancelled();
        match self.kind {
            Kind::Build | Kind::Full => {
                if self.kind == Kind::Build {
                    torrent::build_library(
                        &self.dir,
                        &self.metadata_db,
                        &self.library,
                        &mut progress,
                        &cancelled,
                    )?;
                }
                torrent::build_full(
                    &self.dir,
                    &self.metadata_db,
                    &self.library,
                    &mut progress,
                    &cancelled,
                )?;
            }
            Kind::Metadata => {
                torrent::build_metadata(
                    &self.dir,
                    &self.metadata_db,
                    &self.library,
                    &mut progress,
                    &cancelled,
                )?;
            }
            Kind::Ocr => {
                torrent::build_ocr(
                    &self.dir,
                    &self.metadata_db,
                    &self.library,
                    &self.cache,
                    &mut progress,
                    &cancelled,
                )?;
            }
            Kind::Relink => {
                let results = torrent::relink_all(&self.dir, &self.metadata_db, &self.library)?;
                if results.is_empty() {
                    return Err("no torrent has been built yet".to_owned());
                }
                let lines: Vec<String> = results
                    .iter()
                    .map(|(name, r)| {
                        format!(
                            "{name}: {} intact, {} re-pointed, {} recreated, {} changed since hashing, {} missing",
                            r.intact, r.repointed, r.recreated, r.changed, r.missing
                        )
                    })
                    .collect();
                ctx.message(lines.join("; "));
            }
        }
        Ok(())
    }
}

fn human(bytes: u64) -> String {
    let value = bytes as f64;
    if value >= 1e12 {
        format!("{:.2} TB", value / 1e12)
    } else if value >= 1e9 {
        format!("{:.1} GB", value / 1e9)
    } else {
        format!("{:.1} MB", value / 1e6)
    }
}

/// The index as the dashboard and this page show it: newest first.
pub fn entries(app_db: &std::path::Path) -> Vec<Entry> {
    let mut list = torrent::load_index(&torrent::torrent_dir(app_db));
    list.sort_by(|a, b| b.created.cmp(&a.created));
    list
}

pub(crate) fn seeding_cell(seeder: &Seeder, hash: &str) -> String {
    match seeder {
        Seeder::NotConfigured => "seeder not configured".to_owned(),
        Seeder::Unreachable(_) => "seeder unreachable".to_owned(),
        Seeder::Torrents(map) => map.get(hash).map_or_else(
            || "not added to the seeder".to_owned(),
            |stat| {
                let mut text = format!(
                    "{} {}%, {} peers, {} uploaded",
                    stat.status,
                    stat.percent,
                    stat.peers,
                    human(stat.uploaded)
                );
                if !stat.error.is_empty() {
                    text.push_str(&format!(" - {}", stat.error));
                }
                text
            },
        ),
    }
}

/// One table of torrents with the seeder's live state beside each.
pub fn table(list: &[Entry], seeder: &Seeder) -> String {
    if list.is_empty() {
        return "<p>No torrent has been built yet.</p>".to_owned();
    }
    let rows: String = list
        .iter()
        .map(|t| {
            format!(
                "<tr><td><a href=\"/admin/torrent/file/{file}\">{name}</a></td><td>{created}</td><td>{files}</td><td>{size}</td><td>{pieces} x {piece} MiB</td><td>{seeding}</td><td><code>{hash}</code></td><td><a href=\"{magnet}\">magnet</a></td></tr>",
                file = e(&t.torrent_file),
                name = e(&t.name),
                created = e(&t.created),
                files = t.files,
                size = human(t.bytes),
                pieces = t.pieces,
                piece = (t.piece_length as f64 / 1_048_576.0),
                seeding = e(&seeding_cell(seeder, &t.infohash)),
                hash = e(&t.infohash),
                magnet = e(&t.magnet),
            )
        })
        .collect();
    format!(
        "<div class=\"plain-table-wrap\"><table><thead><tr><th>Torrent</th><th>Created (UTC)</th><th>Files</th><th>Size</th><th>Pieces</th><th>Seeder</th><th>Info hash</th><th>Link</th></tr></thead><tbody>{rows}</tbody></table></div>"
    )
}

/// The whole-collection torrents and the stable pointer that names the newest of them.
fn full_section(full: &[Entry], pointer: Option<&torrent::Mutable>, seeder: &Seeder) -> String {
    let pointer = pointer.map_or_else(
        || "<p>The mutable magnet has not been published yet.</p>".to_owned(),
        |m| {
            let target = full
                .iter()
                .find(|t| t.infohash == m.infohash)
                .map_or("not a torrent listed below", |t| t.name.as_str());
            let stale = if m.fresh {
                ""
            } else {
                " - <strong>stale, check the mutable service</strong>"
            };
            format!(
                "<p><a href=\"{magnet}\">Stable mutable magnet</a> names <strong>{target}</strong> (<code>{hash}</code>). Last published {at}{stale}.</p>",
                magnet = e(&m.magnet),
                target = e(target),
                hash = e(&m.infohash),
                at = e(&m.published_at),
            )
        },
    );
    let list = if full.is_empty() {
        "<p>No whole-collection torrent has been built yet.</p>".to_owned()
    } else {
        table(full, seeder)
    };
    format!(
        "<section class=\"plain-section\"><h2>Whole collection and mutable magnet</h2>{pointer}{list}</section>"
    )
}

async fn page(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let admin = match require_admin(&state, &headers, "/admin/torrent", FORBIDDEN).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let csrf = csrf_value(&admin, &headers);
    let list = entries(&state.app_db);
    let dir = torrent::torrent_dir(&state.app_db);
    let mut full = torrent::load_full(&dir);
    full.sort_by(|a, b| b.created.cmp(&a.created).then_with(|| b.name.cmp(&a.name)));
    let mut metadata = torrent::load_metadata(&dir);
    metadata.reverse();
    let mut ocr = torrent::load_ocr(&dir);
    ocr.reverse();
    let pointer = torrent::mutable_feed(&dir, chrono::Utc::now());
    let seeder = seeder::fetch().await;
    let notice = if query.contains_key("queued") {
        "<p role=\"status\">Queued; progress is on <a href=\"/tasks\">Tasks</a>.</p>"
    } else if query.contains_key("csrf") {
        "<p role=\"status\">The form expired. Try again.</p>"
    } else {
        ""
    };
    let button = |kind: &str, label: &str, confirm: &str| {
        format!(
            "<form method=\"post\" action=\"/admin/torrent/run\" onsubmit=\"return confirm('{confirm}')\"><input type=\"hidden\" name=\"csrf_token\" value=\"{}\"><input type=\"hidden\" name=\"kind\" value=\"{kind}\"><button type=\"submit\">{label}</button></form>",
            e(&csrf)
        )
    };
    let body = format!(
        "{notice}<h1 class=\"plain-title\">Torrents</h1><p class=\"plain-subtitle\">Each build is an append-only batch: the first carries every book, later ones only the files no earlier batch holds, plus a fresh metadata.db snapshot and batches.json. Batches are never retired. Every build also makes a whole-collection torrent; the stable mutable magnet (BEP 46), published by the <code>mutable</code> service, names the newest of those. Book paths are a staging tree of links (<code>&lt;book id&gt;/&lt;file&gt;</code>), not library paths, so folder renames do not break it. It carries the stored files, not the metadata-embedded copies that downloads serve. Seed it with the staging directory (<code>{}</code>) and the library mounted read-only.</p>{}{}<section class=\"plain-section\"><h2>Build</h2>{}{}<p>The first batch reads every file once (about as long as a checksum pass); later batches read only new or changed files.</p></section>",
        e(&torrent::torrent_dir(&state.app_db)
            .join("stage")
            .to_string_lossy()),
        table(&list, &seeder),
        format!(
            "{}<section class=\"plain-section\"><h2>Metadata</h2><p>Independent snapshot containing only metadata.db. Each build keeps a new copy on disk.</p>{}{}</section><section class=\"plain-section\"><h2>OCR text</h2><p>Independent snapshot containing only ocr.zip with cached PDF and EPUB text. Each build keeps a new copy on disk.</p>{}{}</section>",
            full_section(&full, pointer.as_ref(), &seeder),
            table(&metadata, &seeder),
            button(
                "metadata",
                "Build metadata torrent",
                "Publish a new catalogue snapshot?"
            ),
            table(&ocr, &seeder),
            button(
                "ocr",
                "Build OCR text torrent",
                "Publish a new text snapshot?"
            )
        ),
        button(
            "build",
            "Build next batch and whole collection",
            "Snapshot metadata.db, hash the new files, then hash the whole collection?"
        ),
        button(
            "relink",
            "Re-point links after edits",
            "Re-point staged links of every batch?"
        ),
    );
    let shell = auth_page::layout_htmx(
        &admin.settings.title,
        admin.locale,
        "Torrents",
        &body,
        &admin.name,
        &csrf,
        true,
    );
    let mut response = (StatusCode::OK, shell).into_response();
    let h = response.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response
}

async fn run(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    let admin = match require_admin(&state, &headers, "/admin/torrent", FORBIDDEN).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let form = parse_form(&String::from_utf8_lossy(&body));
    if !csrf_ok(&state, &headers, &form, &admin.secret, now()).await {
        return redirect("/admin/torrent?csrf=1", None);
    }
    let kind = match form
        .iter()
        .rev()
        .find(|(k, _)| k == "kind")
        .map(|(_, v)| v.as_str())
    {
        Some("build") => Kind::Build,
        Some("metadata") => Kind::Metadata,
        Some("ocr") => Kind::Ocr,
        Some("relink") => Kind::Relink,
        _ => return redirect("/admin/torrent", None),
    };
    let job = TorrentBuild {
        kind,
        dir: torrent::torrent_dir(&state.app_db),
        metadata_db: admin.settings.metadata_db(),
        library: admin.settings.book_path().to_path_buf(),
        cache: state.ocr_cache_directory.clone(),
    };
    let name = job.name();
    if !state
        .queue()
        .tasks()
        .iter()
        .any(|t| t.name == name && !t.stat.dead())
    {
        state.queue().add(Some(&admin.name), job, false);
    }
    redirect("/admin/torrent?queued=1", None)
}

async fn download(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    UrlPath(name): UrlPath<String>,
) -> Response {
    if let Err(response) = require_admin(&state, &headers, "/admin/torrent", FORBIDDEN).await {
        return *response;
    }
    // Only a file the index names: no path from the URL reaches the filesystem.
    let dir = torrent::torrent_dir(&state.app_db);
    let Some(entry) = torrent::load_index(&dir)
        .into_iter()
        .chain(torrent::load_full(&dir))
        .chain(torrent::load_metadata(&dir))
        .chain(torrent::load_ocr(&dir))
        .find(|t| t.torrent_file == name)
    else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    match tokio::fs::read(dir.join(&entry.torrent_file)).await {
        Ok(bytes) => {
            let mut response = (StatusCode::OK, bytes).into_response();
            let h = response.headers_mut();
            h.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/x-bittorrent"),
            );
            if let Ok(value) =
                HeaderValue::from_str(&format!("attachment; filename=\"{}\"", entry.torrent_file))
            {
                h.insert(header::CONTENT_DISPOSITION, value);
            }
            h.insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, no-store"),
            );
            response
        }
        Err(_) => (StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_page_names_what_the_mutable_magnet_points_to() {
        let full = [Entry {
            name: "pustaka-lengkap-20261222".to_owned(),
            infohash: "a".repeat(40),
            ..Entry::default()
        }];
        let mut pointer = torrent::Mutable {
            public_key: "b".repeat(64),
            infohash: "a".repeat(40),
            seq: 1,
            published_at: "2026-12-24T00:00:00Z".to_owned(),
            fresh: true,
            magnet: "magnet:?xs=urn:btpk:b&dn=x".to_owned(),
        };
        let shown = full_section(&full, Some(&pointer), &Seeder::NotConfigured);
        assert!(shown.contains("names <strong>pustaka-lengkap-20261222</strong>"));
        assert!(shown.contains("magnet:?xs=urn:btpk:b&amp;dn=x") && !shown.contains("stale"));
        pointer.infohash = "c".repeat(40);
        pointer.fresh = false;
        let shown = full_section(&full, Some(&pointer), &Seeder::NotConfigured);
        assert!(shown.contains("not a torrent listed below") && shown.contains("stale"));
        let none = full_section(&[], None, &Seeder::NotConfigured);
        assert!(none.contains("not been published") && none.contains("No whole-collection"));
    }
}
