//! Rust side of the Pustaka backend. It serves the routes ported so far and reads the same `app.db` and `metadata.db`
//! as Flask; the database schemas and worker-owned tasks remain Flask's. Rust writes only on explicitly ported paths
//! (downloads, authentication, book-manager delete/merge and webhook upload). Caddy sends every other route to Flask.

pub mod accept;
pub mod admin;
pub mod admin_api;
pub mod admin_dashboard;
pub mod agent_admin;
pub mod agent_changes;
mod agent_files;
pub mod agent_keys;
pub mod analysis;
pub mod analysis_job;
pub mod analytics;
pub mod appdb_init;
pub mod audit_admin;
pub mod auth_page;
pub mod authdb;
pub mod authors;
pub mod authors_admin;
pub mod book_create;
pub mod bookedit;
pub mod books_admin;
pub mod books_bulk;
pub mod books_delete;
pub mod books_merge;
pub mod clipping_media;
pub mod clippings;
pub mod clippings_admin;
pub mod config_admin;
pub mod cover;
pub mod cover_render;
pub mod dbconfig_admin;
pub mod description;
pub mod discovery;
pub mod download;
pub mod duplicate_index;
pub mod duplicates_admin;
pub mod duplicates_resolve;
pub mod entity_job;
pub mod entity_stats;
pub mod epub_data;
pub mod export;
pub mod export_cache;
pub mod filename;
pub mod files;
pub mod fixity;
pub mod fixity_admin;
pub mod fixity_job;
pub mod format_upload;
pub mod fts_index;
pub mod fulltext;
pub mod fulltext_index;
pub mod gallery;
pub mod gallery_engines;
pub mod gallery_scan;
pub mod gallery_stats;
pub mod gateway;
pub mod health;
pub mod jobs;
pub mod legacy;
pub mod legacy_basic;
pub mod legacy_editor;
pub mod library;
pub mod locale;
pub mod login;
pub mod logout;
pub mod logs_admin;
pub mod luxir;
pub mod mail_admin;
pub mod mailer;
pub mod maintenance_actions;
pub mod mcp;
pub mod meta;
pub mod metadata_backup_job;
pub mod metrics;
pub mod mime;
pub mod ner_http;
pub mod oai;
pub mod ocr_cache;
pub mod ocr_epub;
pub mod ocr_extract;
pub mod ocr_job;
pub mod ocr_layout;
pub mod ocr_pdf_fallback;
pub mod ocr_stats;
pub mod ocr_status;
pub mod opds;
pub mod opds_download;
pub mod opds_guard;
pub mod password;
pub mod pdf_audit;
mod pdf_renderer;
mod pdf_verify;
pub mod plain;
pub mod profile;
pub mod pyjson;
pub mod queue_admin;
pub mod random;
mod rasters;
pub mod ratelimit;
pub mod reader;
pub mod readium;
pub mod rebuild_admin;
pub mod recovery;
pub mod reports;
pub mod restrictions;
pub mod retired;
pub mod retired_legacy;
pub mod scan_metrics;
pub mod schedule_admin;
pub mod secretbox;
pub mod security;
pub mod seeder;
pub mod session;
pub mod settings;
pub mod shelf_admin;
pub mod show;
pub mod signing;
pub mod stats;
pub mod suggest;
pub mod tags_remove;
pub mod tags_split;
pub mod tasks_admin;
pub mod thumbnail_admin;
pub mod thumbnail_job;
pub mod tone_job;
pub mod torrent;
pub mod torrent_admin;
pub mod torrent_public;
pub mod totp;
pub mod turnstile;
pub mod twofa;
pub mod upload_admin;
pub mod userrules;
pub mod users_admin;
pub mod users_db;
pub mod video_index;
pub mod viewconfig;
pub mod webhook_check;
pub mod webhook_upload;
pub mod whoami;

use axum::Router;
use settings::Settings;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Semaphore};

/// How long a read of `app.db` settings is reused. Short, so an admin change in the Flask UI applies quickly.
const SETTINGS_TTL: Duration = Duration::from_secs(1);

pub struct AppState {
    pub app_db: PathBuf,
    pub started: Instant,
    pub onion_location: Option<String>,
    pub secret_key_override: Option<Vec<u8>>,
    pub(crate) exports: Arc<Semaphore>,
    /// Shared outbound client for integrations owned by Rust (Umami and Turnstile). It never targets a backend fallback.
    pub http_client: reqwest::Client,
    /// The Luxir full-text index client (`LUXIR_URL`); `None` disables full-text search.
    pub luxir: Option<Arc<crate::luxir::Luxir>>,
    pub cache_directory: PathBuf,
    /// `ASSETS_DIR`: `translations/`, `sentiment_model/` and `generic_cover.jpg`. Public static files live in the frontend.
    pub assets_directory: PathBuf,
    /// Where Flask's OCR service writes its text cache (`OCR_CACHE_DIR`); read-only here.
    pub ocr_cache_directory: PathBuf,
    /// Umami endpoint of the server-side `file-download` event; `None` disables it (`UMAMI_URL=off`).
    pub umami_url: Option<String>,
    /// `BOOK_SLUGS_PATH`: the id-to-slug map `seed.ts` writes (see `legacy`); Flask reads the same variable.
    pub book_slugs_path: Option<PathBuf>,
    /// The parsed map and the mtime (ns) it was read at, so a reseed is picked up without a restart.
    book_slugs: std::sync::Mutex<Option<legacy::SlugCache>>,
    /// Short-lived serialized responses for the heavier public gallery queries (same 60 s window as their
    /// `Cache-Control` header). A scan's new photos become visible when the entry expires.
    pub(crate) gallery_cache: crate::gallery::ResponseCache,
    /// Cloudflare Turnstile on the login form; `None` when its keys are not configured.
    pub turnstile: Option<crate::turnstile::Turnstile>,
    /// Failed-password and second-factor limits, in memory.
    pub limits: crate::ratelimit::RateLimiter,
    cached: Mutex<Option<(Instant, Arc<Settings>)>>,
    /// The background job queue (`jobs`), started on first use so a state built outside a Tokio runtime still works.
    queue: std::sync::OnceLock<jobs::Queue>,
    pub(crate) thumbnail_worker: std::sync::OnceLock<thumbnail_job::Worker>,
}

impl AppState {
    pub fn new(app_db: PathBuf, max_exports: usize) -> Self {
        let env = |name: &str| {
            std::env::var(name)
                .ok()
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        };
        AppState {
            app_db,
            started: Instant::now(),
            onion_location: env("ONION_LOCATION"),
            secret_key_override: std::env::var("SECRET_KEY")
                .ok()
                .filter(|v| !v.is_empty())
                .map(String::into_bytes),
            exports: Arc::new(Semaphore::new(max_exports.max(1))),
            http_client: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(2))
                .read_timeout(Duration::from_secs(120))
                .build()
                .expect("valid integration HTTP client configuration"),
            luxir: crate::luxir::Luxir::from_env(),
            cache_directory: env("CACHE_DIRECTORY")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/config/cache")),
            assets_directory: env("ASSETS_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/app/calibre-web/assets")),
            // The same variable and default as `cache_directory()` in `cps/ocr_service.py`.
            ocr_cache_directory: env("OCR_CACHE_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/config/ocr-cache/results")),
            umami_url: match env("UMAMI_URL").as_deref() {
                Some("off") => None,
                Some(url) => Some(url.to_owned()),
                None => Some("https://umami.taratsa.id/api/send".to_owned()),
            },
            book_slugs_path: env("BOOK_SLUGS_PATH").map(PathBuf::from),
            book_slugs: std::sync::Mutex::new(None),
            gallery_cache: crate::gallery::ResponseCache::default(),
            turnstile: crate::turnstile::Turnstile::from_env(),
            limits: crate::ratelimit::RateLimiter::new(),
            cached: Mutex::new(None),
            queue: std::sync::OnceLock::new(),
            thumbnail_worker: std::sync::OnceLock::new(),
        }
    }

    /// The process-wide job queue; the first call starts its worker on the current runtime.
    pub fn queue(&self) -> &jobs::Queue {
        self.queue
            .get_or_init(|| jobs::Queue::start_persistent(self.app_db.clone()))
    }

    /// Write out queued task history before the process exits. Never starts the queue.
    pub async fn flush_task_history(&self) {
        if let Some(queue) = self.queue.get().cloned() {
            let _ = tokio::task::spawn_blocking(move || queue.flush()).await;
        }
    }

    pub async fn settings(&self) -> Result<Arc<Settings>, String> {
        let mut cached = self.cached.lock().await;
        if let Some((at, settings)) = cached.as_ref()
            && at.elapsed() < SETTINGS_TTL
        {
            return Ok(settings.clone());
        }
        let path = self.app_db.clone();
        let fresh = tokio::task::spawn_blocking(move || settings::load(&path))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
        let fresh = Arc::new(fresh);
        *cached = Some((Instant::now(), fresh.clone()));
        Ok(fresh)
    }

    /// The HMAC key of the signed URLs.
    pub fn secret(&self, settings: &Settings) -> Vec<u8> {
        self.secret_key_override
            .clone()
            .unwrap_or_else(|| settings.session_key.clone())
    }
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .merge(health::routes())
        .merge(metrics::routes())
        .merge(cover::routes())
        .merge(discovery::routes())
        .merge(download::routes())
        .merge(opds_download::routes())
        .merge(files::routes())
        .merge(show::routes())
        .merge(reader::routes())
        .merge(epub_data::routes())
        .merge(crate::analysis::routes())
        .merge(ocr_status::routes())
        .merge(readium::routes())
        .merge(crate::retired::routes())
        .merge(crate::retired_legacy::routes())
        .merge(legacy::routes())
        .merge(legacy_basic::routes())
        .merge(shelf_admin::routes())
        .merge(crate::legacy_editor::routes())
        .merge(crate::login::routes())
        .merge(crate::logout::routes())
        .merge(crate::profile::routes())
        .merge(crate::twofa::routes())
        .merge(crate::authors_admin::routes())
        .merge(crate::admin_api::routes())
        .merge(crate::admin_dashboard::routes())
        .merge(crate::agent_admin::routes())
        .merge(crate::reports::routes())
        .merge(crate::users_admin::routes())
        .merge(crate::audit_admin::routes())
        .merge(crate::logs_admin::routes())
        .merge(crate::clippings_admin::routes())
        .merge(crate::fulltext_index::routes())
        .merge(crate::maintenance_actions::routes())
        .merge(crate::mcp::routes())
        .merge(crate::books_admin::routes())
        .merge(crate::whoami::routes())
        .merge(crate::webhook_check::routes())
        .merge(crate::webhook_upload::routes())
        .merge(crate::upload_admin::routes())
        .merge(crate::format_upload::routes())
        .merge(crate::viewconfig::routes())
        .merge(crate::config_admin::routes())
        .merge(crate::dbconfig_admin::routes())
        .merge(crate::duplicates_admin::routes())
        .merge(crate::duplicates_resolve::routes())
        .merge(crate::mail_admin::routes())
        .merge(crate::rebuild_admin::routes())
        .merge(crate::queue_admin::routes())
        .merge(crate::torrent_admin::routes())
        .merge(crate::torrent_public::routes())
        .merge(crate::gallery::routes())
        .merge(crate::schedule_admin::routes())
        .merge(crate::suggest::routes())
        .merge(crate::tasks_admin::routes())
        .merge(crate::pdf_audit::routes())
        .merge(crate::fixity_admin::routes())
        .merge(crate::thumbnail_admin::routes())
        .merge(crate::stats::routes())
        .merge(crate::oai::routes())
        .merge(crate::opds::routes())
        .merge(crate::opds_guard::routes())
        .layer(axum::middleware::from_fn(metrics::track))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            security::layer,
        ))
        .with_state(state)
}
