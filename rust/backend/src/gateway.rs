//! A small transparent TCP gateway for the stable `calibre-web-automated:8084` address.
//!
//! Nginx and Astro keep their existing `calibre-web-automated:8084` upstream while the Rust backend runs as
//! `calibre-web-backend` replicas. `scripts/deploy-backend.sh` starts a healthy replacement replica, writes its
//! `host:port` to the target file (the gateway switches new connections within 100 ms), and then lets the old replica
//! drain. Established connections stay attached to the replica they were opened on, so a rolling deploy drops no
//! request (including uploads and downloads).

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};

const DEFAULT_PORT: u16 = 8084;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const WATCH_INTERVAL: Duration = Duration::from_millis(100);
const COPY_BUFFER: usize = 64 * 1024;

#[derive(Default)]
struct TargetPair {
    current: String,
    previous: Option<String>,
}

/// Current and previous gateway targets. The previous target is kept as a short failover while the new one starts
/// (the deploy script only switches after the replacement is healthy).
pub(crate) struct Targets {
    inner: RwLock<TargetPair>,
}

impl Targets {
    fn new(default_target: String) -> Self {
        Self {
            inner: RwLock::new(TargetPair {
                current: default_target,
                previous: None,
            }),
        }
    }

    fn set(&self, target: String) -> bool {
        let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if inner.current == target {
            return false;
        }
        inner.previous = Some(std::mem::replace(&mut inner.current, target));
        true
    }

    fn ordered(&self) -> Vec<String> {
        let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let mut targets = vec![inner.current.clone()];
        if let Some(previous) = &inner.previous
            && previous != &inner.current
        {
            targets.push(previous.clone());
        }
        targets
    }
}

fn normalize(raw: &str, default_port: u16) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() || raw.chars().any(char::is_whitespace) {
        return None;
    }
    // A bare hostname, Docker container name or IP gets the backend's standard port.
    if raw.contains(':') {
        Some(raw.to_owned())
    } else {
        Some(format!("{raw}:{default_port}"))
    }
}

fn read_target(path: &Path, default_target: &str) -> Option<String> {
    match std::fs::read_to_string(path) {
        Ok(text) => normalize(&text, DEFAULT_PORT),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            normalize(default_target, DEFAULT_PORT)
        }
        Err(error) => {
            tracing::warn!(%error, path = %path.display(), "cannot read gateway target file");
            None
        }
    }
}

async fn watch_target(path: PathBuf, default_target: String, targets: Arc<Targets>) {
    let mut last = targets.ordered().into_iter().next();
    loop {
        if let Some(next) = read_target(&path, &default_target)
            && last.as_deref() != Some(next.as_str())
        {
            targets.set(next.clone());
            tracing::info!(target = %next, "gateway target changed");
            last = Some(next);
        }
        tokio::time::sleep(WATCH_INTERVAL).await;
    }
}

async fn proxy(mut client: TcpStream, targets: Arc<Targets>) -> Result<()> {
    let _ = client.set_nodelay(true);
    let mut backend = None;
    for target in targets.ordered() {
        match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(&target)).await {
            Ok(Ok(stream)) => {
                backend = Some(stream);
                break;
            }
            Ok(Err(error)) => {
                tracing::debug!(%error, %target, "gateway backend connection failed");
            }
            Err(_) => {
                tracing::debug!(%target, "gateway backend connection timed out");
            }
        }
    }
    let Some(mut backend) = backend else {
        bail!("no gateway backend reachable");
    };
    let _ = backend.set_nodelay(true);
    tokio::io::copy_bidirectional_with_sizes(&mut client, &mut backend, COPY_BUFFER, COPY_BUFFER)
        .await
        .context("gateway copy failed")?;
    Ok(())
}

async fn serve(listener: TcpListener, targets: Arc<Targets>) -> Result<()> {
    loop {
        match listener.accept().await {
            Ok((client, _peer)) => {
                let targets = targets.clone();
                tokio::spawn(async move {
                    if let Err(error) = proxy(client, targets).await {
                        tracing::debug!(%error, "gateway connection closed");
                    }
                });
            }
            Err(error) => {
                tracing::warn!(%error, "gateway accept failed");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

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

/// `taratsa_backend gateway`: listen on `GATEWAY_LISTEN`, forwarding TCP to the target in `GATEWAY_TARGET_FILE`
/// (falling back to `GATEWAY_DEFAULT_TARGET` before that file exists).
pub async fn run() -> Result<()> {
    let listen =
        std::env::var("GATEWAY_LISTEN").unwrap_or_else(|_| format!("0.0.0.0:{DEFAULT_PORT}"));
    let default_target = std::env::var("GATEWAY_DEFAULT_TARGET")
        .unwrap_or_else(|_| format!("calibre-web-backend:{DEFAULT_PORT}"));
    let default_target = normalize(&default_target, DEFAULT_PORT)
        .ok_or_else(|| anyhow::anyhow!("GATEWAY_DEFAULT_TARGET is not a valid host[:port]"))?;
    let targets = Arc::new(Targets::new(default_target.clone()));
    if let Ok(path) = std::env::var("GATEWAY_TARGET_FILE") {
        let path = PathBuf::from(path);
        if let Some(initial) = read_target(&path, &default_target) {
            targets.set(initial);
        }
        tokio::spawn(watch_target(path, default_target, targets.clone()));
    }
    let listener = TcpListener::bind(&listen)
        .await
        .with_context(|| format!("gateway cannot listen on {listen}"))?;
    tracing::info!(%listen, "backend gateway listening");
    tokio::select! {
        result = serve(listener, targets) => result,
        _ = shutdown_signal() => {
            tracing::info!("backend gateway shutting down");
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn echo_listener() -> (TcpListener, SocketAddr) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        (listener, address)
    }

    async fn spawn_echo(listener: TcpListener, tag: u8) {
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buffer = [0u8; 64];
                    let _ = stream.write_all(&[tag]).await;
                    while let Ok(n) = stream.read(&mut buffer).await {
                        if n == 0 || stream.write_all(&buffer[..n]).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
    }

    #[tokio::test]
    async fn switches_new_connections_without_closing_established_ones() {
        let (old_listener, old_addr) = echo_listener().await;
        let (new_listener, new_addr) = echo_listener().await;
        spawn_echo(old_listener, b'O').await;
        spawn_echo(new_listener, b'N').await;
        let gateway_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gateway_addr = gateway_listener.local_addr().unwrap();
        let targets = Arc::new(Targets::new(old_addr.to_string()));
        tokio::spawn(serve(gateway_listener, targets.clone()));

        let mut first = TcpStream::connect(gateway_addr).await.unwrap();
        let mut tag = [0u8; 1];
        first.read_exact(&mut tag).await.unwrap();
        assert_eq!(tag, [b'O']);

        assert!(targets.set(new_addr.to_string()));
        let mut second = TcpStream::connect(gateway_addr).await.unwrap();
        second.read_exact(&mut tag).await.unwrap();
        assert_eq!(tag, [b'N']);

        // The first connection is still the old backend and its request/response stream keeps working.
        first.write_all(b"old").await.unwrap();
        let mut echoed = [0u8; 3];
        first.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"old");
        second.write_all(b"new").await.unwrap();
        second.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"new");
    }

    #[test]
    fn target_file_normalizes_hosts_and_rejects_empty_values() {
        assert_eq!(
            normalize("calibre-web-backend", 8084).as_deref(),
            Some("calibre-web-backend:8084")
        );
        assert_eq!(
            normalize("  calibre-web-backend:9000 \n", 8084).as_deref(),
            Some("calibre-web-backend:9000")
        );
        assert_eq!(normalize("", 8084), None);
        assert_eq!(normalize("bad target", 8084), None);
    }
}
