//! Minimal HTTP front for the RF-DETR photo detector. CPU only.
//!
//! Usage:
//!   rfdetr_server --model <rfdetr-medium.onnx> --bind <tailscale-ip>:<port> [--threads N]
//!
//! `--threads` sets ONNX Runtime intra-op threads; default is half the available cores.
//!
//! `ORT_DYLIB_PATH` must point at libonnxruntime.so (the `ort` crate loads it at run time).
//!
//! Routes:
//!   GET  /healthz                         -> {"ok":true,"provider":"cpu"}
//!   POST /detect?threshold=0.45           body = page image (JPEG/PNG/WebP/...)
//!                                         -> {"width","height","threshold","detections":[{x1,y1,x2,y2,score}]}
//!
//! The bind address is refused unless it is IPv4 loopback (behind a local reverse proxy) or in the Tailscale CGNAT
//! range (100.64.0.0/10), so the server cannot be exposed on a LAN or public interface by mistake.

use anyhow::{bail, Context, Result};
use rfdetr_photo::Detector;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;

const MAX_BODY: usize = 64 * 1024 * 1024;
const MAX_CONNS: usize = 4;

struct Config {
    model: String,
    bind: SocketAddr,
    threads: usize,
}

/// Default: half the available cores (at least 1).
fn default_threads() -> usize {
    std::thread::available_parallelism().map(|n| n.get() / 2).unwrap_or(1).max(1)
}

fn parse_args() -> Result<Config> {
    let mut model = None;
    let mut bind = None;
    let mut threads = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--model" => model = args.next(),
            "--bind" => bind = args.next(),
            "--threads" => threads = Some(args.next().context("--threads needs a number")?.parse::<usize>()?),
            other => bail!("unknown argument {other}"),
        }
    }
    let model = model.context("--model is required")?;
    let bind: SocketAddr = bind.context("--bind is required (e.g. 100.73.167.16:8090)")?.parse()?;
    match bind.ip() {
        std::net::IpAddr::V4(ip) if ip.is_loopback() || is_tailscale(ip) => {}
        ip => bail!("refusing to bind {ip}: only loopback and Tailscale (100.64.0.0/10) addresses are allowed"),
    }
    let threads = threads.unwrap_or_else(default_threads);
    if threads == 0 {
        bail!("--threads must be at least 1");
    }
    Ok(Config { model, bind, threads })
}

fn is_tailscale(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 100 && (64..=127).contains(&o[1])
}

struct Request {
    method: String,
    path: String,
    query: String,
    body: Vec<u8>,
}

fn read_request(stream: &mut TcpStream) -> Result<Request> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("/").to_string();
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target, String::new()),
    };
    let mut content_length = 0usize;
    loop {
        let mut h = String::new();
        reader.read_line(&mut h)?;
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse().context("bad Content-Length")?;
            }
        }
    }
    if content_length > MAX_BODY {
        bail!("body too large");
    }
    let mut body = vec![0u8; content_length];
    reader.read_exact(&mut body)?;
    Ok(Request { method, path, query, body })
}

fn respond(stream: &mut TcpStream, status: &str, body: &str) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
}

fn threshold_from(query: &str) -> Result<f32> {
    for kv in query.split('&') {
        if let Some(v) = kv.strip_prefix("threshold=") {
            let t: f32 = v.parse().context("threshold must be a number")?;
            if !(0.0..=1.0).contains(&t) {
                bail!("threshold must be in [0, 1]");
            }
            return Ok(t);
        }
    }
    Ok(0.45)
}

fn handle(stream: &mut TcpStream, det: &Arc<Mutex<Detector>>) {
    let req = match read_request(stream) {
        Ok(r) => r,
        Err(e) => return respond(stream, "400 Bad Request", &format!("{{\"error\":{:?}}}", e.to_string())),
    };
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/healthz") => respond(stream, "200 OK", "{\"ok\":true,\"provider\":\"cpu\"}"),
        ("POST", "/detect") => {
            let threshold = match threshold_from(&req.query) {
                Ok(t) => t,
                Err(e) => return respond(stream, "400 Bad Request", &format!("{{\"error\":{:?}}}", e.to_string())),
            };
            let page = match image::load_from_memory(&req.body) {
                Ok(img) => img.to_rgb8(),
                Err(e) => return respond(stream, "400 Bad Request", &format!("{{\"error\":{:?}}}", format!("cannot decode image: {e}"))),
            };
            let result = {
                let mut d = det.lock().unwrap_or_else(|p| p.into_inner());
                d.detect(&page, threshold)
            };
            match result {
                Ok(dets) => {
                    let items: Vec<String> = dets
                        .iter()
                        .map(|(x1, y1, x2, y2, s)| format!("{{\"x1\":{x1:.1},\"y1\":{y1:.1},\"x2\":{x2:.1},\"y2\":{y2:.1},\"score\":{s:.4}}}"))
                        .collect();
                    let (w, h) = page.dimensions();
                    let body = format!(
                        "{{\"width\":{w},\"height\":{h},\"threshold\":{threshold},\"detections\":[{}]}}",
                        items.join(",")
                    );
                    respond(stream, "200 OK", &body);
                }
                Err(e) => respond(stream, "500 Internal Server Error", &format!("{{\"error\":{:?}}}", e.to_string())),
            }
        }
        _ => respond(stream, "404 Not Found", "{\"error\":\"not found\"}"),
    }
}

fn main() -> Result<()> {
    let Config { model, bind, threads } = parse_args()?;
    let env = ort::init().build()?;
    let det = Detector::with_environment(&env, &model, threads)?;
    eprintln!("rfdetr_server: model loaded on {:?} with {threads} intra-op threads", det.provider());
    let det = Arc::new(Mutex::new(det));
    let listener = TcpListener::bind(bind)?;
    eprintln!("rfdetr_server: listening on http://{bind}");
    let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    for conn in listener.incoming() {
        let Ok(mut stream) = conn else { continue };
        if active.load(std::sync::atomic::Ordering::SeqCst) >= MAX_CONNS {
            respond(&mut stream, "503 Service Unavailable", "{\"error\":\"busy\"}");
            continue;
        }
        active.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let det = Arc::clone(&det);
        let active = Arc::clone(&active);
        thread::spawn(move || {
            handle(&mut stream, &det);
            active.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        });
    }
    Ok(())
}
