use std::path::PathBuf;
use std::sync::Arc;
use taratsa_backend::{AppState, router};

#[tokio::main]
async fn main() {
    // `RUST_LOG` when set, otherwise `info`: the auth events (logins, refused codes, guard refusals) are info/warn,
    // and an unset variable used to default the filter to `error`, which dropped them all.
    let subscriber = tracing_subscriber::fmt().with_env_filter(
        tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
    );
    if std::env::var("RUST_LOG_TIMING").is_ok_and(|value| value == "1") {
        subscriber
            .with_span_events(tracing_subscriber::fmt::format::FmtSpan::CLOSE)
            .init();
    } else {
        subscriber.init();
    }
    // `taratsa_backend reset-2fa <username>`: the way back in for an account that lost its authenticator AND its
    // recovery codes. It needs shell access to the host, which is the authority that already holds the database.
    let mut args = std::env::args().skip(1);
    let subcommand = args.next();
    if subcommand.as_deref() == Some("warm-thumbnails") {
        let app = PathBuf::from(
            std::env::var_os("APP_DB_PATH").unwrap_or_else(|| "/config/app.db".into()),
        );
        let cache = PathBuf::from(
            std::env::var_os("CACHE_DIRECTORY").unwrap_or_else(|| "/config/cache".into()),
        );
        if let Err(error) = tokio::task::block_in_place(|| {
            taratsa_backend::thumbnail_job::warm_missing(&app, &cache)
        }) {
            eprintln!("warm-thumbnails: {error}");
            std::process::exit(1);
        }
        return;
    }
    if subcommand.as_deref() == Some("gateway") {
        if let Err(error) = taratsa_backend::gateway::run().await {
            eprintln!("gateway failed: {error:#}");
            std::process::exit(1);
        }
        return;
    }
    if subcommand.as_deref() == Some("export") {
        let (Some(library), Some(id), Some(format), Some(output), books, None) = (
            args.next(),
            args.next().and_then(|s| s.parse::<i64>().ok()),
            args.next(),
            args.next(),
            args.next(),
            args.next(),
        ) else {
            eprintln!(
                "usage: taratsa_backend export <library-dir> <book-id> <pdf|epub> <new-output-file> [books-dir]"
            );
            std::process::exit(2);
        };
        let books = books.as_ref().unwrap_or(&library);
        if let Err(error) = taratsa_backend::export::to_file(
            library.as_ref(),
            books.as_ref(),
            id,
            &format,
            output.as_ref(),
        ) {
            eprintln!("export failed: {error:#}");
            std::process::exit(1);
        }
        return;
    }
    if subcommand.as_deref() == Some("reset-2fa") {
        let app_db =
            PathBuf::from(std::env::var("APP_DB_PATH").unwrap_or_else(|_| "/config/app.db".into()));
        let Some(name) = args.next() else {
            eprintln!("usage: taratsa_backend reset-2fa <username>");
            std::process::exit(2);
        };
        match taratsa_backend::authdb::reset_twofa_by_name(&app_db, &name) {
            Ok(Some(id)) => println!(
                "two-step verification is off for '{name}' (user {id}); they can enrol again at /me/2fa"
            ),
            Ok(None) => {
                eprintln!("no account named '{name}'");
                std::process::exit(1);
            }
            Err(error) => {
                eprintln!("reset failed: {error}");
                std::process::exit(1);
            }
        }
        return;
    }
    // `taratsa_backend split-tags [--apply]`: split existing categories that hold a `;` (see `tags_split`). Without
    // `--apply` it only prints what it would do.
    if subcommand.as_deref() == Some("split-tags") {
        let app_db =
            PathBuf::from(std::env::var("APP_DB_PATH").unwrap_or_else(|_| "/config/app.db".into()));
        let apply = args.next().as_deref() == Some("--apply");
        match taratsa_backend::tags_split::run(&app_db, apply) {
            Ok(report) => {
                for line in &report.samples {
                    println!("  {line}");
                }
                println!(
                    "{}: {} categories split across {} books; {} created, {} reused, {} removed",
                    if apply {
                        "applied"
                    } else {
                        "preview (nothing written)"
                    },
                    report.split_tags,
                    report.books,
                    report.created,
                    report.reused,
                    report.deleted
                );
            }
            Err(error) => {
                eprintln!("split-tags failed: {error}");
                std::process::exit(1);
            }
        }
        return;
    }
    // `taratsa_backend ocr-cache-compress [--dry-run]`: convert the plain `<name>.json` OCR results to `<name>.json.zst`
    // in place (`ocr_cache::migrate`: verified round trip, modification time kept, plain file removed last). Safe to
    // run while the server is up and to stop and rerun: readers take either form. Run it as the app user so the new
    // files keep the cache directory's owner.
    if subcommand.as_deref() == Some("ocr-cache-compress") {
        let dry_run = args.next().as_deref() == Some("--dry-run");
        let dir = PathBuf::from(
            std::env::var("OCR_CACHE_DIR").unwrap_or_else(|_| "/config/ocr-cache/results".into()),
        );
        let started = std::time::Instant::now();
        let result = taratsa_backend::ocr_cache::migrate(&dir, dry_run, |done, total| {
            if done % 2000 == 0 || done == total {
                eprintln!("{done} of {total} files");
            }
        });
        match result {
            Ok(report) => {
                println!(
                    "{}: {} converted, {} already compressed, {} conflicts left alone, {} failed; {:.3} GB -> {:.3} GB in {:.0} s",
                    if dry_run {
                        "dry run, nothing written"
                    } else {
                        "done"
                    },
                    report.converted,
                    report.already,
                    report.conflicts,
                    report.failed,
                    report.bytes_before as f64 / 1e9,
                    report.bytes_after as f64 / 1e9,
                    started.elapsed().as_secs_f64()
                );
                if report.failed > 0 || report.conflicts > 0 {
                    std::process::exit(1);
                }
            }
            Err(error) => {
                eprintln!("{}: {error}", dir.display());
                std::process::exit(1);
            }
        }
        return;
    }
    // `taratsa_backend rebuild-duplicates`: the admin "Scan" button's work (`duplicate_index::write_keys`), so a stale
    // index can be repaired without a browser session. It rewrites duplicate_book_key and the cache row in app.db.
    if subcommand.as_deref() == Some("rebuild-duplicates") {
        let app_db =
            PathBuf::from(std::env::var("APP_DB_PATH").unwrap_or_else(|_| "/config/app.db".into()));
        let settings = match taratsa_backend::settings::load(&app_db) {
            Ok(settings) => settings,
            Err(error) => {
                eprintln!("cannot read settings from {}: {error}", app_db.display());
                std::process::exit(1);
            }
        };
        match taratsa_backend::duplicate_index::rebuild(&app_db, &settings.metadata_db()) {
            Ok(count) => println!("duplicate index rebuilt: {count} books"),
            Err(error) => {
                eprintln!("duplicate index rebuild failed: {error}");
                std::process::exit(1);
            }
        }
        return;
    }
    // `taratsa_backend ocr-scan [ids]`: the admin "Scan" button's job (`ocr_job::run_scan`) from the shell, for
    // retrying the books an outage skipped. `ids` is a comma-separated list of book ids; omit it for the whole library.
    if subcommand.as_deref() == Some("ocr-scan") {
        let app_db =
            PathBuf::from(std::env::var("APP_DB_PATH").unwrap_or_else(|_| "/config/app.db".into()));
        let mut ids: Vec<i64> = args
            .next()
            .map(|list| {
                list.split(',')
                    .filter_map(|value| value.trim().parse::<i64>().ok())
                    .filter(|id| *id > 0)
                    .collect()
            })
            .unwrap_or_default();
        ids.sort_unstable();
        ids.dedup();
        let settings = match taratsa_backend::settings::load(&app_db) {
            Ok(settings) => settings,
            Err(error) => {
                eprintln!("cannot read settings from {}: {error}", app_db.display());
                std::process::exit(1);
            }
        };
        let config = taratsa_backend::ocr_extract::Config {
            library: settings.book_path().to_path_buf(),
            cache_dir: PathBuf::from(
                std::env::var("OCR_CACHE_DIR")
                    .unwrap_or_else(|_| "/config/ocr-cache/results".into()),
            ),
            index_fulltext: true,
        };
        // `#[tokio::main]` runs this body on a runtime worker, where `Handle::block_on` (inside `stream_pdf`)
        // panics. A blocking thread has the runtime context the queue's `spawn_blocking` jobs have.
        let outcome = tokio::task::block_in_place(|| {
            taratsa_backend::ocr_job::run_scan(
                &settings.metadata_db(),
                &config,
                &ids,
                &mut |message| println!("{message}"),
                &|_| {},
                &mut || false,
            )
        });
        // Also on failure: books scanned before the error still have pushes in flight.
        taratsa_backend::ocr_extract::finish_indexing().await;
        match outcome {
            Ok(message) => println!("{message}"),
            Err(error) => {
                eprintln!("OCR scan failed: {error}");
                std::process::exit(1);
            }
        }
        return;
    }
    // `taratsa_backend text-analysis`: the admin "Compute Text Analysis Now" job (`analysis_job::rebuild`) from the
    // shell. It rebuilds the three corpus files from the cached OCR/EPUB text.
    if subcommand.as_deref() == Some("text-analysis") {
        let app_db =
            PathBuf::from(std::env::var("APP_DB_PATH").unwrap_or_else(|_| "/config/app.db".into()));
        let settings = match taratsa_backend::settings::load(&app_db) {
            Ok(settings) => settings,
            Err(error) => {
                eprintln!("cannot read settings from {}: {error}", app_db.display());
                std::process::exit(1);
            }
        };
        let cache_directory = PathBuf::from(
            std::env::var("OCR_CACHE_DIR").unwrap_or_else(|_| "/config/ocr-cache/results".into()),
        );
        let outcome = tokio::task::block_in_place(|| {
            taratsa_backend::analysis_job::rebuild(
                &settings.metadata_db(),
                settings.book_path(),
                &cache_directory,
            )
        });
        match outcome {
            Ok(documents) => println!("Text analysis complete: corpus of {documents} books"),
            Err(error) => {
                eprintln!("Text analysis failed: {error}");
                std::process::exit(1);
            }
        }
        return;
    }
    // `taratsa_backend fulltext-reindex`: the admin "Rebuild Full-Text Index Now" job from the shell, for migrations
    // and repairs without a browser session. Rebuilds the book chunks and the video index from the OCR cache and the
    // checked-in video catalogue.
    if subcommand.as_deref() == Some("fulltext-reindex") {
        let app_db =
            PathBuf::from(std::env::var("APP_DB_PATH").unwrap_or_else(|_| "/config/app.db".into()));
        let settings = match taratsa_backend::settings::load(&app_db) {
            Ok(settings) => settings,
            Err(error) => {
                eprintln!("cannot read settings from {}: {error}", app_db.display());
                std::process::exit(1);
            }
        };
        let cache = PathBuf::from(
            std::env::var("OCR_CACHE_DIR").unwrap_or_else(|_| "/config/ocr-cache/results".into()),
        );
        let video_directory = taratsa_backend::video_index::data_directory();
        match taratsa_backend::fulltext_index::reindex(
            &settings.metadata_db(),
            settings.book_path(),
            &cache,
            Some(&video_directory),
        )
        .await
        {
            Ok(report) => println!(
                "Full-text index rebuilt: {} indexed, {} without text, {} removed; videos: {} videos, {} passages",
                report.indexed, report.skipped, report.removed, report.videos, report.passages
            ),
            Err(error) => {
                eprintln!("fulltext-reindex failed: {error}");
                std::process::exit(1);
            }
        }
        return;
    }
    // `taratsa_backend fulltext-descriptions`: index only the Calibre book descriptions/comments into Luxir's
    // `text_chunks` (the `DESC` pseudo-format), leaving existing OCR/EPUB and video chunks untouched.
    if subcommand.as_deref() == Some("fulltext-descriptions") {
        let app_db =
            PathBuf::from(std::env::var("APP_DB_PATH").unwrap_or_else(|_| "/config/app.db".into()));
        let settings = match taratsa_backend::settings::load(&app_db) {
            Ok(settings) => settings,
            Err(error) => {
                eprintln!("cannot read settings from {}: {error}", app_db.display());
                std::process::exit(1);
            }
        };
        match taratsa_backend::fulltext_index::reindex_descriptions(&settings.metadata_db()).await {
            Ok(indexed) => println!("Indexed {indexed} book descriptions"),
            Err(error) => {
                eprintln!("fulltext-descriptions failed: {error}");
                std::process::exit(1);
            }
        }
        return;
    }
    // `taratsa_backend gallery-scan [book id] [page limit]`: the admin "Scan PDFs for photographs" job from the shell.
    // The first full pass renders every PDF page and runs the detector on it, which takes days on a CPU, so it can be
    // stopped and rerun: a book resumes at the next page it has not finished.
    if subcommand.as_deref() == Some("gallery-scan") {
        let app_db =
            PathBuf::from(std::env::var("APP_DB_PATH").unwrap_or_else(|_| "/config/app.db".into()));
        let book = args
            .next()
            .and_then(|v| v.parse::<i64>().ok())
            .filter(|id| *id > 0);
        let limit = args.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        let settings = match taratsa_backend::settings::load(&app_db) {
            Ok(settings) => settings,
            Err(error) => {
                eprintln!("cannot read settings from {}: {error}", app_db.display());
                std::process::exit(1);
            }
        };
        let outcome = tokio::task::block_in_place(|| {
            taratsa_backend::gallery_scan::scan(
                &app_db,
                &settings,
                book,
                limit,
                |_, message| eprintln!("{message}"),
                || false,
            )
        });
        match outcome {
            Ok(summary) => println!("{summary}"),
            Err(error) => {
                eprintln!("gallery-scan failed: {error:#}");
                std::process::exit(2);
            }
        }
        return;
    }
    // `taratsa_backend fixity [all|new] [limit]`: the admin "Verify now" pass from the shell (cron, or before a backup).
    // Exit status 1 when any file is corrupt, changed or lost since its baseline, so a scheduler can alert on it.
    if subcommand.as_deref() == Some("fixity") {
        let app_db =
            PathBuf::from(std::env::var("APP_DB_PATH").unwrap_or_else(|_| "/config/app.db".into()));
        let mode = if args.next().as_deref() == Some("new") {
            taratsa_backend::fixity_job::Mode::New
        } else {
            taratsa_backend::fixity_job::Mode::All
        };
        let limit = args.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        let settings = match taratsa_backend::settings::load(&app_db) {
            Ok(settings) => settings,
            Err(error) => {
                eprintln!("cannot read settings from {}: {error}", app_db.display());
                std::process::exit(1);
            }
        };
        let outcome = tokio::task::block_in_place(|| {
            taratsa_backend::fixity_job::verify_library(
                &app_db,
                &settings.metadata_db(),
                settings.book_path(),
                mode,
                limit,
                &mut |_, message| eprintln!("{message}"),
                &|| false,
            )
        });
        match outcome {
            Ok(summary) => {
                println!("{}", summary.describe());
                // Exit 1 = damage a backup must not copy over a good copy (corrupt, rewritten, or lost since its
                // baseline). Files that were already absent at the first pass only warn: the operator has reviewed them.
                let unrecorded = summary.missing - summary.lost;
                if unrecorded > 0 {
                    eprintln!(
                        "warning: {unrecorded} catalogue file(s) are not on disk and never had a checksum"
                    );
                }
                if summary.corrupt + summary.changed + summary.lost > 0 {
                    std::process::exit(1);
                }
                if summary.unverified > 0 {
                    eprintln!(
                        "{} results were not saved (database busy); run the pass again to verify them",
                        summary.unverified
                    );
                    std::process::exit(2);
                }
            }
            Err(error) => {
                eprintln!("fixity failed: {error}");
                std::process::exit(2);
            }
        }
        return;
    }
    // `taratsa_backend fixity-manifest`: print the sha256sum-format manifest (what `/admin/fixity/manifest.sha256`
    // serves), for `scripts/backup.sh` and for verifying a restored copy.
    if subcommand.as_deref() == Some("fixity-manifest") {
        let app_db =
            PathBuf::from(std::env::var("APP_DB_PATH").unwrap_or_else(|_| "/config/app.db".into()));
        match taratsa_backend::fixity::manifest(&app_db) {
            Ok(text) => print!("{text}"),
            Err(error) => {
                eprintln!("manifest failed: {error}");
                std::process::exit(1);
            }
        }
        return;
    }
    // `taratsa_backend torrent <build|relink>`: build the torrents of `/admin/torrent` from the shell.
    if subcommand.as_deref() == Some("torrent") {
        let app_db =
            PathBuf::from(std::env::var("APP_DB_PATH").unwrap_or_else(|_| "/config/app.db".into()));
        let settings = match taratsa_backend::settings::load(&app_db) {
            Ok(settings) => settings,
            Err(error) => {
                eprintln!("cannot read settings from {}: {error}", app_db.display());
                std::process::exit(1);
            }
        };
        let kind = match args.next().as_deref() {
            Some("build") => taratsa_backend::torrent_admin::Kind::Build,
            Some("full") => taratsa_backend::torrent_admin::Kind::Full,
            Some("metadata") => taratsa_backend::torrent_admin::Kind::Metadata,
            Some("ocr") => taratsa_backend::torrent_admin::Kind::Ocr,
            Some("relink") => taratsa_backend::torrent_admin::Kind::Relink,
            _ => {
                eprintln!("usage: taratsa_backend torrent <build|full|metadata|ocr|relink>");
                std::process::exit(2);
            }
        };
        let dir = taratsa_backend::torrent::torrent_dir(&app_db);
        let result = tokio::task::block_in_place(|| {
            std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
            let mut progress = |_: f64, message: &str| eprintln!("{message}");
            let cancelled = || false;
            match kind {
                taratsa_backend::torrent_admin::Kind::Build => {
                    taratsa_backend::torrent::build_library(
                        &dir,
                        &settings.metadata_db(),
                        settings.book_path(),
                        &mut progress,
                        &cancelled,
                    )
                    .and_then(|batch| {
                        let full = taratsa_backend::torrent::build_full(
                            &dir,
                            &settings.metadata_db(),
                            settings.book_path(),
                            &mut |_: f64, message: &str| eprintln!("{message}"),
                            &cancelled,
                        )?;
                        Ok(format!(
                            "{}\n{}\n{}\n{}",
                            batch.infohash, batch.magnet, full.infohash, full.magnet
                        ))
                    })
                }
                taratsa_backend::torrent_admin::Kind::Full => taratsa_backend::torrent::build_full(
                    &dir,
                    &settings.metadata_db(),
                    settings.book_path(),
                    &mut progress,
                    &cancelled,
                )
                .map(|entry| format!("{}\n{}", entry.infohash, entry.magnet)),
                taratsa_backend::torrent_admin::Kind::Metadata => {
                    taratsa_backend::torrent::build_metadata(
                        &dir,
                        &settings.metadata_db(),
                        settings.book_path(),
                        &mut progress,
                        &cancelled,
                    )
                    .map(|entry| format!("{}\n{}", entry.infohash, entry.magnet))
                }
                taratsa_backend::torrent_admin::Kind::Ocr => taratsa_backend::torrent::build_ocr(
                    &dir,
                    &settings.metadata_db(),
                    settings.book_path(),
                    &PathBuf::from(
                        std::env::var("OCR_CACHE_DIR")
                            .unwrap_or_else(|_| "/config/ocr-cache/results".into()),
                    ),
                    &mut progress,
                    &cancelled,
                )
                .map(|entry| format!("{}\n{}", entry.infohash, entry.magnet)),
                taratsa_backend::torrent_admin::Kind::Relink => {
                    let results = taratsa_backend::torrent::relink_all(
                        &dir,
                        &settings.metadata_db(),
                        settings.book_path(),
                    )?;
                    if results.is_empty() {
                        return Err("no torrent has been built yet".to_owned());
                    }
                    Ok(results
                        .iter()
                        .map(|(name, result)| format!("{name}: {result:?}"))
                        .collect::<Vec<_>>()
                        .join("\n"))
                }
            }
        });
        match result {
            Ok(text) => println!("{text}"),
            Err(error) => {
                eprintln!("torrent failed: {error}");
                std::process::exit(1);
            }
        }
        return;
    }
    // `taratsa_backend init-db`: create or upgrade `app.db` and exit (what the entrypoint ran Flask for).
    if subcommand.as_deref() == Some("init-db") {
        let app_db =
            PathBuf::from(std::env::var("APP_DB_PATH").unwrap_or_else(|_| "/config/app.db".into()));
        match taratsa_backend::appdb_init::ensure_app_db(&app_db) {
            Ok(report) => println!("app.db ready at {}: {report:?}", app_db.display()),
            Err(error) => {
                eprintln!("init-db failed: {error}");
                std::process::exit(1);
            }
        }
        let _ = taratsa_backend::appdb_init::ensure_wal(&app_db);
        return;
    }
    let app_db =
        PathBuf::from(std::env::var("APP_DB_PATH").unwrap_or_else(|_| "/config/app.db".into()));
    // The first-boot creation of `app.db` (and the upgrade of an older one) that `python3 cps.py -d` used to do.
    // Normal start-up only runs it when the file is missing or a table is absent; `taratsa_backend init-db` always does.
    if taratsa_backend::appdb_init::needs_init(&app_db) {
        match taratsa_backend::appdb_init::ensure_app_db(&app_db) {
            Ok(report) => tracing::info!("app.db initialised: {report:?}"),
            Err(error) => {
                eprintln!("cannot initialise {}: {error}", app_db.display());
                std::process::exit(1);
            }
        }
    }
    if let Err(error) = taratsa_backend::appdb_init::ensure_wal(&app_db) {
        tracing::warn!("cannot enable WAL on {}: {error}", app_db.display());
    }
    let listen = std::env::var("LISTEN").unwrap_or_else(|_| "127.0.0.1:8084".into());
    // Bound peak memory when parsing large PDFs, not SQLite concurrency.
    let max_exports = std::env::var("MAX_EXPORTS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1);

    // The second-factor columns live in `app.db`'s `user` table and are Rust's to create (Flask's ORM ignores them).
    taratsa_backend::authdb::ensure_schema(&app_db);
    let state = Arc::new(AppState::new(app_db, max_exports));
    // Replaced PDF originals expire whether or not anyone compresses again.
    let library_state = state.clone();
    tokio::spawn(async move {
        let mut daily = tokio::time::interval(std::time::Duration::from_secs(24 * 3600));
        loop {
            daily.tick().await;
            if let Ok(settings) = library_state.settings().await
                && !settings.book_path().as_os_str().is_empty()
            {
                taratsa_backend::pdf_audit::purge_originals(settings.book_path());
            }
        }
    });
    let listener = match tokio::net::TcpListener::bind(&listen).await {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("cannot listen on {listen}: {error}");
            std::process::exit(1);
        }
    };
    tracing::info!("listening on {listen}");
    let shutdown = shutdown_signal();
    if let Err(error) = axum::serve(
        listener,
        router(state.clone()).into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown)
    .await
    {
        eprintln!("server error: {error}");
        std::process::exit(1);
    }
    tracing::info!("HTTP server drained; exiting");
    state.flush_task_history().await;
    // Background queue jobs run on spawn_blocking threads that the Tokio runtime would wait for on drop. A rolling
    // deploy needs the old HTTP replica to exit once its connections are drained; unfinished jobs are marked
    // "Interrupted by backend restart" by the next replica, exactly as after any other restart.
    std::process::exit(0);
}

/// SIGINT (Ctrl-C) and SIGTERM (Docker stop) both start a graceful HTTP drain: stop accepting connections, finish
/// in-flight requests, then exit. Docker's stop timeout bounds the drain for very long transfers.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
