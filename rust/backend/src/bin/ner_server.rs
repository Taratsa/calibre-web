//! `ner_server`: the remote NER HTTP service (see `taratsa_backend::ner_http`).
//!
//! Runs from the same image as the app with `entrypoint: /usr/local/bin/ner_server`. `NER_MODEL_ROOT` points at the
//! model directory (the image's `/app/calibre-web/assets/sentiment_model/ner`), `LISTEN` defaults to `0.0.0.0:8085`.

use std::path::PathBuf;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let model_root = std::env::var_os("NER_MODEL_ROOT")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/app/calibre-web/assets/sentiment_model/ner"));
    let listen = std::env::var("LISTEN").unwrap_or_else(|_| "0.0.0.0:8085".to_owned());
    let listener = match tokio::net::TcpListener::bind(&listen).await {
        Ok(listener) => listener,
        Err(error) => {
            tracing::error!("cannot listen on {listen}: {error}");
            std::process::exit(1);
        }
    };
    tracing::info!(
        "ner_server listening on {listen}, model {}",
        model_root.display()
    );
    // Build the session (and the TensorRT engine, if there is none yet) now instead of on the first request, which
    // otherwise waits 2-4 s for it. A failure is only logged: the first request retries the load and reports the error.
    tokio::task::spawn_blocking(|| {
        let started = std::time::Instant::now();
        match taratsa_text::entities::preload() {
            Ok(()) => tracing::info!("ner model ready in {:.1}s", started.elapsed().as_secs_f32()),
            Err(error) => {
                tracing::warn!("ner model preload failed, will retry on the first request: {error}")
            }
        }
    });
    if let Err(error) = axum::serve(listener, taratsa_backend::ner_http::router(model_root)).await {
        tracing::error!("server stopped: {error}");
        std::process::exit(1);
    }
}
