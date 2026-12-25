//! The detectors the Galeri scan can use, and the pool that shares its pages between them.
//!
//! An engine is the RF-DETR model loaded in this process (`Local`) or an `rfdetr_server` reached over HTTP (`Remote`).
//! `PHOTO_URL` lists the remote ones (comma separated); `PHOTO_LOCAL` adds or removes the local one (`1`/`0`; unset it
//! is used only when no `PHOTO_URL` is set, which is how a single-engine install behaves). Each engine runs on its own
//! worker thread and takes the next page from one shared queue, so a faster engine simply takes more pages: nothing is
//! split in advance and nothing has to be tuned when the hardware changes.
//!
//! When `TURBOOCR_URL` is set, every engine takes TurboOCR's layout `image` regions as the page's pictures and adds only
//! the RF-DETR boxes that show none of them ([`Backend::Layout`]).
//!
//! An engine that stops answering (after its own retries) hands the page it held back to the queue, so another engine
//! takes it, and then probes its health endpoint until it is back. Only when no engine is left alive does a request fail
//! with [`DetectorDown`], which ends the scan with what was committed kept.

use anyhow::{Context, Result, anyhow, bail};
use image::RgbImage;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const DEFAULT_MODEL: &str = "/app/calibre-web/assets/sentiment_model/rfdetr-medium.onnx";

/// Nothing can be detected: no engine could be started. Every other file would fail the same way.
#[derive(Debug)]
pub(crate) struct ModelError;

impl std::fmt::Display for ModelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("photo detector unavailable")
    }
}

impl std::error::Error for ModelError {}

pub(crate) fn is_model_error(error: &anyhow::Error) -> bool {
    error.downcast_ref::<ModelError>().is_some()
}

/// A box found on a page: `(x1, y1, x2, y2, score)` in page pixels.
pub(crate) type Detection = (f32, f32, f32, f32, f32);

/// Where pages are sent for detection: the model loaded in this process, or the `rfdetr_server` named by `PHOTO_URL`
/// (`rust/rfdetr_photo/src/bin/rfdetr_server.rs`, `POST /detect?threshold=`; same model, same guardrails, so the boxes
/// are the same either way).
pub(crate) enum Backend {
    Local(rfdetr_photo::Detector),
    Remote(RemoteDetector),
    /// TurboOCR's layout model is primary; `fallback` adds only the pictures it did not find.
    Layout {
        layout: Arc<LayoutDetector>,
        fallback: Box<Backend>,
    },
}

/// What one detection returned and what it cost the transport.
#[derive(Debug)]
pub(crate) struct Detected {
    pub boxes: Vec<Detection>,
    /// Bytes of request body put on the wire (every attempt counts; nothing for the in-process model).
    pub bytes_sent: u64,
    /// Requests made beyond the first (the retries a flaky server needed).
    pub retries: u32,
    /// How many of `boxes` are TurboOCR's (they come first).
    pub from_layout: usize,
}

/// Two boxes show the same picture when their overlap covers more than half of the smaller one. Measured against the
/// smaller box, not the union, so one detector's single box around two photos still matches the other's two boxes.
fn same_picture(a: &Detection, b: &Detection) -> bool {
    let overlap = (a.2.min(b.2) - a.0.max(b.0)).max(0.0) * (a.3.min(b.3) - a.1.max(b.1)).max(0.0);
    let area = |d: &Detection| (d.2 - d.0).max(0.0) * (d.3 - d.1).max(0.0);
    overlap > 0.5 * area(a).min(area(b))
}

/// How long TurboOCR is left alone after it failed to answer, so a dead server does not cost a timeout per page.
const LAYOUT_COOLDOWN: Duration = Duration::from_secs(60);
/// A layout box with a shorter side than this (pixels of an 1800 px page) is an icon or ornament.
const LAYOUT_MIN_EDGE: f32 = 96.0;

/// TurboOCR's layout-only pass (`POST /ocr/raw?layout=1&text=0`), shared by every worker.
pub(crate) struct LayoutDetector {
    url: String,
    client: reqwest::blocking::Client,
    down_until: Mutex<Option<Instant>>,
}

#[derive(serde::Deserialize)]
struct LayoutReply {
    /// Absent when the model found no region at all.
    #[serde(default)]
    layout: Vec<LayoutRegion>,
}

#[derive(serde::Deserialize)]
struct LayoutRegion {
    class: String,
    confidence: f32,
    /// Four corners as `[x, y]`.
    bounding_box: [[f32; 2]; 4],
}

impl LayoutDetector {
    pub(crate) fn new(base: &str) -> Result<Self> {
        Ok(Self {
            url: format!(
                "{}/ocr/raw?layout=1&text=0",
                base.trim().trim_end_matches('/')
            ),
            client: reqwest::blocking::Client::builder()
                .connect_timeout(Duration::from_secs(3))
                .timeout(Duration::from_secs(30))
                .build()?,
            down_until: Mutex::new(None),
        })
    }

    /// The `image` regions of `page` and the bytes sent. `None` when TurboOCR could not answer; no retry, the
    /// fallback model takes the page instead.
    fn detect(&self, page: &RgbImage, threshold: f32) -> (Option<Vec<Detection>>, u64) {
        let lock = || {
            self.down_until
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        if lock().is_some_and(|until| Instant::now() < until) {
            return (None, 0);
        }
        let mut jpeg = Vec::new();
        if let Err(error) =
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 90).encode_image(page)
        {
            tracing::warn!("[galeri] encoding a page for TurboOCR failed: {error}");
            return (None, 0);
        }
        let sent = jpeg.len() as u64;
        let reply = self
            .client
            .post(&self.url)
            .header(reqwest::header::CONTENT_TYPE, "image/jpeg")
            .body(jpeg)
            .send()
            .and_then(reqwest::blocking::Response::error_for_status)
            .and_then(reqwest::blocking::Response::json::<LayoutReply>);
        match reply {
            Ok(reply) => (
                Some(
                    reply
                        .layout
                        .into_iter()
                        .filter(|r| r.class == "image" && r.confidence >= threshold)
                        .map(|r| {
                            let [[x1, y1], _, [x2, y2], _] = r.bounding_box;
                            (x1, y1, x2, y2, r.confidence)
                        })
                        .filter(|&(x1, y1, x2, y2, _)| (x2 - x1).min(y2 - y1) >= LAYOUT_MIN_EDGE)
                        .collect(),
                ),
                sent,
            ),
            Err(error) => {
                tracing::warn!("[galeri] TurboOCR layout failed, using RF-DETR: {error}");
                // A rejected page (4xx) says nothing about the server.
                if !error
                    .status()
                    .is_some_and(|status| status.is_client_error())
                {
                    *lock() = Some(Instant::now() + LAYOUT_COOLDOWN);
                }
                (None, sent)
            }
        }
    }
}

impl Backend {
    fn detect(&mut self, page: &RgbImage, threshold: f32) -> Result<Detected> {
        match self {
            Self::Local(detector) => Ok(Detected {
                boxes: detector.detect(page, threshold)?,
                bytes_sent: 0,
                retries: 0,
                from_layout: 0,
            }),
            Self::Remote(remote) => remote.detect(page, threshold),
            Self::Layout { layout, fallback } => {
                let (boxes, sent) = layout.detect(page, threshold);
                let mut detected = fallback.detect(page, threshold)?;
                detected.bytes_sent += sent;
                if let Some(mut boxes) = boxes {
                    let primary = boxes.len();
                    detected.boxes.retain(|found| {
                        !boxes[..primary].iter().any(|own| same_picture(own, found))
                    });
                    boxes.append(&mut detected.boxes);
                    detected.boxes = boxes;
                    detected.from_layout = primary;
                }
                Ok(detected)
            }
        }
    }

    /// Is the engine reachable? Always true for the in-process model.
    fn ping(&self) -> Result<()> {
        match self {
            Self::Local(_) => Ok(()),
            Self::Remote(remote) => remote.ping(),
            // TurboOCR is optional: an engine is up when its own model is.
            Self::Layout { fallback, .. } => fallback.ping(),
        }
    }
}

/// An engine stopped answering after its retries. The pool moves the page to another engine; only when none is left does
/// this reach the scan, which then ends with what was committed kept, to be resumed once a detector is back.
#[derive(Debug)]
pub(crate) struct DetectorDown;

impl std::fmt::Display for DetectorDown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("photo detector unreachable")
    }
}

impl std::error::Error for DetectorDown {}

/// Waits before each of the three retries of a request the remote detector did not answer. The server handles one page
/// at a time on CPU and can leave a connect hanging while it works, so the waits are long enough to ride that out.
const RETRY_WAITS: [std::time::Duration; 3] = [
    std::time::Duration::from_secs(5),
    std::time::Duration::from_secs(15),
    std::time::Duration::from_secs(30),
];

pub(crate) struct RemoteDetector {
    pub(crate) base: String,
    pub(crate) client: reqwest::blocking::Client,
    pub(crate) retry_waits: [std::time::Duration; 3],
}

#[derive(serde::Deserialize)]
struct RemoteReply {
    detections: Vec<RemoteBox>,
}

#[derive(serde::Deserialize)]
struct RemoteBox {
    x1: f32,
    y1: f32,
    x2: f32,
    y2: f32,
    score: f32,
}

impl RemoteDetector {
    /// A client for the server at `base`; nothing is sent yet.
    pub(crate) fn new(base: &str) -> Result<Self> {
        let client = reqwest::blocking::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            // One page takes 7 s on the CPU server and its requests are served one at a time.
            .timeout(std::time::Duration::from_secs(180))
            .build()?;
        Ok(Self {
            base: base.trim().trim_end_matches('/').to_owned(),
            client,
            retry_waits: RETRY_WAITS,
        })
    }

    /// `new`, then ask `/healthz`: a refusal is a configuration error, not a page error.
    #[cfg(test)]
    pub(crate) fn connect(base: &str) -> Result<Self> {
        let remote = Self::new(base)?;
        remote.ping()?;
        Ok(remote)
    }

    fn ping(&self) -> Result<()> {
        self.client
            .get(format!("{}/healthz", self.base))
            .send()
            .and_then(reqwest::blocking::Response::error_for_status)
            .with_context(|| format!("remote photo detector {} is not answering", self.base))?;
        Ok(())
    }

    fn detect(&self, page: &RgbImage, threshold: f32) -> Result<Detected> {
        use image::ImageEncoder;
        // Lossless, so the boxes match the in-process detector (JPEG moved scores by 0.002 on a test page).
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new_with_quality(
            &mut png,
            image::codecs::png::CompressionType::Fast,
            image::codecs::png::FilterType::Sub,
        )
        .write_image(
            page.as_raw(),
            page.width(),
            page.height(),
            image::ExtendedColorType::Rgb8,
        )?;
        let url = format!("{}/detect?threshold={threshold}", self.base);
        let mut last = None;
        let mut sent = 0u64;
        // One try plus three retries, each after a longer wait; only then is the server taken to be down.
        for attempt in 0..=self.retry_waits.len() {
            if let Some(wait) = attempt.checked_sub(1).map(|i| self.retry_waits[i]) {
                std::thread::sleep(wait);
            }
            sent += png.len() as u64;
            match self.client.post(&url).body(png.clone()).send() {
                // Busy (the server takes four connections): wait and ask again.
                Ok(response) if response.status() == reqwest::StatusCode::SERVICE_UNAVAILABLE => {
                    last = Some(anyhow!("remote detector busy"));
                }
                Ok(response) if response.status().is_success() => {
                    let reply: RemoteReply =
                        response.json().context("reading the detector's answer")?;
                    return Ok(Detected {
                        boxes: reply
                            .detections
                            .into_iter()
                            .map(|b| (b.x1, b.y1, b.x2, b.y2, b.score))
                            .collect(),
                        bytes_sent: sent,
                        retries: attempt as u32,
                        from_layout: 0,
                    });
                }
                Ok(response) => {
                    let status = response.status();
                    let body = response.text().unwrap_or_default();
                    bail!("remote detector answered {status}: {body}");
                }
                Err(error) => last = Some(anyhow::Error::new(error)),
            }
        }
        Err(last
            .unwrap_or_else(|| anyhow!("remote detector gave no answer"))
            .context(DetectorDown))
    }
}

// ------------------------------------------------------------------------------------------------------- the pool

/// The hardware an engine runs on. Statistics group by it; no host name is ever recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EngineKind {
    Local,
    Remote,
}

impl EngineKind {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Remote => "remote",
        }
    }
}

/// How long an engine waits for work before it looks at the stop flag again.
const POLL: Duration = Duration::from_millis(500);
/// How often a down engine asks whether its server is back.
const PROBE_EVERY: Duration = Duration::from_secs(5);

/// One page to detect on.
struct Job {
    page: Arc<RgbImage>,
    threshold: f32,
    reply: Sender<Reply>,
}

/// The answer to one [`Job`], with what it cost.
pub(crate) struct Reply {
    /// Index into [`Pool::kinds`].
    pub engine: usize,
    /// Time the engine spent on this page (retries and network included for a remote one).
    pub elapsed: Duration,
    pub result: Result<Detected>,
}

struct Shared {
    queue: Mutex<Receiver<Job>>,
    /// Where an engine puts back a page it could not finish.
    requeue: Sender<Job>,
    /// Engines that answered their last request or probe.
    alive: AtomicUsize,
    stop: AtomicBool,
    /// Pages an engine gave back because its server stopped answering.
    failovers: AtomicUsize,
}

/// A page handed to the pool whose answer has not been read yet.
pub(crate) struct Pending {
    reply: Receiver<Reply>,
    shared: Arc<Shared>,
}

impl Pending {
    /// Block for the answer. Fails with [`DetectorDown`] when every engine is down, so a page parked in the queue
    /// cannot hold the scan for ever; a page error comes back inside the [`Reply`].
    pub(crate) fn wait(self) -> Result<Reply> {
        loop {
            match self.reply.recv_timeout(Duration::from_secs(1)) {
                Ok(reply) => return Ok(reply),
                Err(RecvTimeoutError::Timeout) => {
                    if self.shared.alive.load(Ordering::SeqCst) == 0 {
                        return Err(anyhow::Error::new(DetectorDown));
                    }
                }
                Err(RecvTimeoutError::Disconnected) => bail!("the photo detector pool stopped"),
            }
        }
    }
}

/// Engines working one shared queue of pages. Dropping it tells them to stop (they exit within [`POLL`], or after the
/// request they are in).
pub(crate) struct Pool {
    submit: Sender<Job>,
    shared: Arc<Shared>,
    kinds: Vec<EngineKind>,
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
    }
}

impl Pool {
    /// Start one worker per engine. Each is asked once whether it is reachable; an unreachable one starts "down" and
    /// is probed in the background. When none is reachable the scan cannot start, as with a missing model file.
    pub(crate) fn start(engines: Vec<(EngineKind, Backend)>) -> Result<Self> {
        if engines.is_empty() {
            return Err(anyhow!("no photo detector is configured").context(ModelError));
        }
        let (submit, queue) = channel();
        let mut up = Vec::with_capacity(engines.len());
        let mut first_error = None;
        for (_, backend) in &engines {
            match backend.ping() {
                Ok(()) => up.push(true),
                Err(error) => {
                    tracing::warn!(
                        "[galeri] a photo detector is not answering at start: {error:#}"
                    );
                    first_error.get_or_insert(error);
                    up.push(false);
                }
            }
        }
        let alive = up.iter().filter(|up| **up).count();
        if alive == 0 {
            let error = first_error.unwrap_or_else(|| anyhow!("no photo detector answered"));
            return Err(error.context(ModelError));
        }
        let shared = Arc::new(Shared {
            queue: Mutex::new(queue),
            requeue: submit.clone(),
            alive: AtomicUsize::new(alive),
            stop: AtomicBool::new(false),
            failovers: AtomicUsize::new(0),
        });
        let mut kinds = Vec::with_capacity(engines.len());
        for (index, ((kind, backend), up)) in engines.into_iter().zip(up).enumerate() {
            kinds.push(kind);
            let shared = Arc::clone(&shared);
            std::thread::Builder::new()
                .name(format!("galeri-{}-{index}", kind.name()))
                .spawn(move || work(index, backend, up, &shared))
                .context("starting a photo detector thread")?;
        }
        Ok(Self {
            submit,
            shared,
            kinds,
        })
    }

    /// The kind of each engine, indexed like [`Reply::engine`].
    pub(crate) fn kinds(&self) -> &[EngineKind] {
        &self.kinds
    }

    /// Pages kept in flight. Results are committed in page order, so the oldest page holds the window shut until it is
    /// back: with a window of `engines + 1` a remote page that takes 8-25 s left the local engine idle after two quick
    /// pages (measured 2026-12-21: 0.09 pages/s with both engines up, against 0.45 for the local one alone). The
    /// window must cover what the fastest engine finishes while the slowest holds one page, so it is generous:
    /// four per engine plus two, i.e. ten pages (about 13 MB each as RGB) for the local model and one server.
    pub(crate) fn window(&self) -> usize {
        self.kinds.len() * 4 + 2
    }

    /// Pages an engine handed back because its server stopped answering, since the pool started.
    pub(crate) fn failovers(&self) -> usize {
        self.shared.failovers.load(Ordering::SeqCst)
    }

    pub(crate) fn submit(&self, page: Arc<RgbImage>, threshold: f32) -> Result<Pending> {
        if self.shared.alive.load(Ordering::SeqCst) == 0 {
            return Err(anyhow::Error::new(DetectorDown));
        }
        let (reply, answer) = channel();
        self.submit
            .send(Job {
                page,
                threshold,
                reply,
            })
            .map_err(|_| anyhow!("the photo detector pool stopped"))?;
        Ok(Pending {
            reply: answer,
            shared: Arc::clone(&self.shared),
        })
    }

    /// Submit one page and wait for it (the rare EPUB image that is a scanned page).
    pub(crate) fn detect(&self, page: RgbImage, threshold: f32) -> Result<Reply> {
        self.submit(Arc::new(page), threshold)?.wait()
    }
}

/// Sleep for `total`, in steps short enough to notice a stop.
fn sleep_unless_stopped(shared: &Shared, total: Duration) {
    let until = Instant::now() + total;
    while Instant::now() < until && !shared.stop.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn work(index: usize, mut backend: Backend, mut up: bool, shared: &Shared) {
    while !shared.stop.load(Ordering::SeqCst) {
        if !up {
            sleep_unless_stopped(shared, PROBE_EVERY);
            if !shared.stop.load(Ordering::SeqCst) && backend.ping().is_ok() {
                tracing::info!("[galeri] photo detector {index} is answering again");
                up = true;
                shared.alive.fetch_add(1, Ordering::SeqCst);
            }
            continue;
        }
        let job = {
            let queue = shared
                .queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match queue.recv_timeout(POLL) {
                Ok(job) => job,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        };
        let started = Instant::now();
        match backend.detect(&job.page, job.threshold) {
            Err(error) if error.downcast_ref::<DetectorDown>().is_some() => {
                tracing::warn!(
                    "[galeri] photo detector {index} stopped answering; its page goes to another engine"
                );
                up = false;
                shared.alive.fetch_sub(1, Ordering::SeqCst);
                shared.failovers.fetch_add(1, Ordering::SeqCst);
                // The page is not lost: another engine (or this one, once it is back) takes it.
                let _ = shared.requeue.send(job);
            }
            result => {
                let _ = job.reply.send(Reply {
                    engine: index,
                    elapsed: started.elapsed(),
                    result,
                });
            }
        }
    }
}

// ------------------------------------------------------------------------------------------------ configuration

fn flag(name: &str) -> Option<bool> {
    match std::env::var(name)
        .ok()?
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// The remote servers named by `PHOTO_URL` (comma separated).
fn remote_urls() -> Vec<String> {
    std::env::var("PHOTO_URL")
        .unwrap_or_default()
        .split(',')
        .map(|url| url.trim().to_owned())
        .filter(|url| !url.is_empty())
        .collect()
}

/// Load the RF-DETR model into this process (`PHOTO_MODEL_PATH`, `PHOTO_THREADS`).
fn load_local() -> Result<Backend> {
    let model = std::env::var("PHOTO_MODEL_PATH")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_MODEL.to_owned());
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    let threads = std::env::var("PHOTO_THREADS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or_else(|| (cores / 2).min(4))
        .clamp(1, cores);
    let environment = taratsa_text::onnx_environment().map_err(anyhow::Error::msg);
    let detector = environment.and_then(|environment| {
        rfdetr_photo::Detector::with_environment(environment, &model, threads)
    });
    detector
        .with_context(|| format!("loading photo model {model}"))
        .map(Backend::Local)
}

/// Every engine the environment asks for: the remote servers of `PHOTO_URL`, and the in-process model when
/// `PHOTO_LOCAL` is on (default: only when no `PHOTO_URL` is set, so a single-engine install is unchanged).
pub(crate) fn engines_from_env() -> Result<Vec<(EngineKind, Backend)>> {
    let urls = remote_urls();
    let local = flag("PHOTO_LOCAL").unwrap_or(urls.is_empty());
    let mut engines = Vec::new();
    if local {
        engines.push((
            EngineKind::Local,
            load_local().map_err(|e| e.context(ModelError))?,
        ));
    }
    for url in urls {
        engines.push((
            EngineKind::Remote,
            Backend::Remote(RemoteDetector::new(&url)?),
        ));
    }
    if engines.is_empty() {
        return Err(anyhow!("PHOTO_LOCAL is off and PHOTO_URL names no server").context(ModelError));
    }
    let turboocr = std::env::var("TURBOOCR_URL").unwrap_or_default();
    if !turboocr.trim().is_empty() {
        let layout = Arc::new(LayoutDetector::new(&turboocr)?);
        engines = engines
            .into_iter()
            .map(|(kind, backend)| {
                let backend = Backend::Layout {
                    layout: Arc::clone(&layout),
                    fallback: Box::new(backend),
                };
                (kind, backend)
            })
            .collect();
    }
    Ok(engines)
}

impl Pool {
    pub(crate) fn from_env() -> Result<Self> {
        Self::start(engines_from_env()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};

    /// One-connection-at-a-time HTTP server that answers each request with the next canned `(status, body)`.
    fn canned_server(
        replies: Vec<(&'static str, &'static str)>,
    ) -> (String, std::thread::JoinHandle<Vec<String>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for (status, body) in replies {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                seen.push(line.trim().to_owned());
                let mut length = 0usize;
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).unwrap();
                    let header = header.trim_end().to_ascii_lowercase();
                    if header.is_empty() {
                        break;
                    }
                    if let Some(value) = header.strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                }
                std::io::copy(
                    &mut reader.by_ref().take(length as u64),
                    &mut std::io::sink(),
                )
                .unwrap();
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
            seen
        });
        (base, handle)
    }

    /// A fake `rfdetr_server`: answers `/healthz` and `/detect` (one fixed box) after `delay`, one thread per
    /// connection. `up.store(false)` closes the listener, so later connections are refused like a dead host.
    fn fake_detector(delay: Duration) -> (String, Arc<AtomicBool>, Arc<AtomicUsize>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let up = Arc::new(AtomicBool::new(true));
        let served = Arc::new(AtomicUsize::new(0));
        let (flag, count) = (Arc::clone(&up), Arc::clone(&served));
        std::thread::spawn(move || {
            while flag.load(Ordering::SeqCst) {
                let Ok((mut stream, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                };
                let count = Arc::clone(&count);
                std::thread::spawn(move || {
                    stream.set_nonblocking(false).unwrap();
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    let mut length = 0usize;
                    loop {
                        let mut header = String::new();
                        reader.read_line(&mut header).unwrap();
                        let header = header.trim_end().to_ascii_lowercase();
                        if header.is_empty() {
                            break;
                        }
                        if let Some(value) = header.strip_prefix("content-length:") {
                            length = value.trim().parse().unwrap();
                        }
                    }
                    std::io::copy(
                        &mut reader.by_ref().take(length as u64),
                        &mut std::io::sink(),
                    )
                    .unwrap();
                    let body = if line.starts_with("POST /detect") {
                        std::thread::sleep(delay);
                        count.fetch_add(1, Ordering::SeqCst);
                        "{\"width\":8,\"height\":8,\"threshold\":0.45,\"detections\":[{\"x1\":1.0,\"y1\":1.0,\"x2\":5.0,\"y2\":5.0,\"score\":0.9}]}"
                    } else {
                        "{\"ok\":true}"
                    };
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                });
            }
        });
        (base, up, served)
    }

    fn cascade(turboocr: &str, fallback: &str) -> Backend {
        Backend::Layout {
            layout: Arc::new(LayoutDetector::new(turboocr).unwrap()),
            fallback: Box::new(Backend::Remote(RemoteDetector::new(fallback).unwrap())),
        }
    }

    #[test]
    fn overlapping_boxes_are_one_picture_and_separate_ones_are_not() {
        let big = (0.0, 0.0, 100.0, 200.0, 0.9);
        assert!(same_picture(&big, &(2.0, 3.0, 99.0, 205.0, 0.5)));
        // One of two photos that the other detector joined into `big`.
        assert!(same_picture(&big, &(0.0, 0.0, 100.0, 90.0, 0.5)));
        assert!(!same_picture(&big, &(90.0, 0.0, 190.0, 200.0, 0.5)));
        assert!(!same_picture(&big, &(300.0, 0.0, 400.0, 100.0, 0.5)));
    }

    #[test]
    fn rfdetr_only_adds_pictures_turboocr_did_not_find() {
        let found = r#"{"results":[],"layout":[
            {"class":"image","confidence":0.9,"bounding_box":[[10,20],[210,20],[210,320],[10,320]]},
            {"class":"header_image","confidence":0.9,"bounding_box":[[0,0],[300,0],[300,300],[0,300]]},
            {"class":"image","confidence":0.2,"bounding_box":[[0,0],[300,0],[300,300],[0,300]]},
            {"class":"image","confidence":0.9,"bounding_box":[[0,0],[40,0],[40,40],[0,40]]}]}"#;
        // Then a picture far from RF-DETR's box, one covering it, and no picture at all.
        let elsewhere = r#"{"layout":[{"class":"image","confidence":0.9,"bounding_box":[[100,100],[300,100],[300,300],[100,300]]}]}"#;
        let covering = r#"{"layout":[{"class":"image","confidence":0.9,"bounding_box":[[0,0],[200,0],[200,200],[0,200]]}]}"#;
        let (turboocr, asked) = canned_server(vec![
            ("200 OK", found),
            ("200 OK", elsewhere),
            ("200 OK", covering),
            ("200 OK", r#"{"results":[]}"#),
        ]);
        let (rfdetr, _up, served) = fake_detector(Duration::ZERO);
        let mut backend = cascade(&turboocr, &rfdetr);
        // RF-DETR's fixed box is (1,1,5,5). The first reply's kept region is away from it: both are stored.
        let first = backend.detect(&page(), 0.45).unwrap();
        assert_eq!(first.from_layout, 1);
        assert_eq!(first.boxes[0], (10.0, 20.0, 210.0, 320.0, 0.9));
        assert_eq!(first.boxes.len(), 2);
        let second = backend.detect(&page(), 0.45).unwrap();
        assert_eq!((second.from_layout, second.boxes.len()), (1, 2));
        let third = backend.detect(&page(), 0.45).unwrap();
        assert_eq!(third.boxes, vec![(0.0, 0.0, 200.0, 200.0, 0.9)]);
        let fourth = backend.detect(&page(), 0.45).unwrap();
        assert_eq!((fourth.from_layout, fourth.boxes.len()), (0, 1));
        assert_eq!(served.load(Ordering::SeqCst), 4);
        assert_eq!(asked.join().unwrap().len(), 4);
    }

    #[test]
    fn a_failing_turboocr_hands_pages_to_rfdetr_and_is_left_alone_for_a_while() {
        // One canned answer only: a second request to TurboOCR would be refused, and is not made.
        let (turboocr, asked) = canned_server(vec![("503 Service Unavailable", "{}")]);
        let (rfdetr, _up, served) = fake_detector(Duration::ZERO);
        let mut backend = cascade(&turboocr, &rfdetr);
        let first = backend.detect(&page(), 0.45).unwrap();
        let second = backend.detect(&page(), 0.45).unwrap();
        assert_eq!((first.from_layout, second.from_layout), (0, 0));
        // Only the first page was sent to TurboOCR; the second went straight to the fallback.
        assert!(first.bytes_sent > second.bytes_sent);
        assert_eq!(served.load(Ordering::SeqCst), 2);
        assert_eq!(asked.join().unwrap().len(), 1);
    }

    fn remote(base: &str) -> (EngineKind, Backend) {
        let mut detector = RemoteDetector::new(base).unwrap();
        detector.retry_waits = [Duration::from_millis(10); 3];
        (EngineKind::Remote, Backend::Remote(detector))
    }

    fn page() -> Arc<RgbImage> {
        Arc::new(RgbImage::new(8, 8))
    }

    #[test]
    fn engines_share_one_queue_so_the_faster_hardware_takes_more_pages() {
        let (fast, _fast_up, fast_served) = fake_detector(Duration::from_millis(20));
        let (slow, _slow_up, slow_served) = fake_detector(Duration::from_millis(120));
        let pool = Pool::start(vec![remote(&fast), remote(&slow)]).unwrap();
        assert_eq!(pool.kinds().len(), 2);
        assert_eq!(pool.window(), 10);
        let pending: Vec<_> = (0..20)
            .map(|_| pool.submit(page(), 0.45).unwrap())
            .collect();
        let mut by_engine = [0usize; 2];
        for pending in pending {
            let reply = pending.wait().unwrap();
            assert_eq!(reply.result.as_ref().unwrap().boxes.len(), 1);
            assert!(
                reply.result.unwrap().bytes_sent > 0,
                "remote pages are counted in bytes"
            );
            by_engine[reply.engine] += 1;
        }
        assert_eq!(by_engine.iter().sum::<usize>(), 20);
        let (fast_n, slow_n) = (
            fast_served.load(Ordering::SeqCst),
            slow_served.load(Ordering::SeqCst),
        );
        assert_eq!(fast_n + slow_n, 20, "every page was detected exactly once");
        assert!(slow_n > 0, "the slow engine still carries part of the work");
        assert!(
            fast_n > slow_n * 2,
            "the fast engine took far more: {fast_n} against {slow_n}"
        );
    }

    #[test]
    fn a_dead_engine_hands_its_page_to_the_other_and_nothing_is_lost() {
        let (alive, _alive_up, alive_served) = fake_detector(Duration::from_millis(10));
        let (dying, dying_up, _) = fake_detector(Duration::from_millis(10));
        let pool = Pool::start(vec![remote(&dying), remote(&alive)]).unwrap();
        dying_up.store(false, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(50));
        let pending: Vec<_> = (0..12)
            .map(|_| pool.submit(page(), 0.45).unwrap())
            .collect();
        for pending in pending {
            let reply = pending.wait().unwrap();
            assert!(
                reply.result.is_ok(),
                "no page fails while one engine is left"
            );
            assert_eq!(reply.engine, 1, "only the live engine answered");
        }
        assert_eq!(alive_served.load(Ordering::SeqCst), 12);
        assert!(
            pool.failovers() >= 1,
            "the page the dead engine held was handed back"
        );
    }

    #[test]
    fn when_every_engine_is_down_a_waiting_page_ends_the_scan_instead_of_hanging() {
        let (only, only_up, _) = fake_detector(Duration::from_millis(10));
        let pool = Pool::start(vec![remote(&only)]).unwrap();
        only_up.store(false, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(50));
        let pending = pool.submit(page(), 0.45).unwrap();
        let error = pending.wait().err().expect("the page cannot be detected");
        assert!(error.downcast_ref::<DetectorDown>().is_some(), "{error:#}");
        assert!(
            pool.submit(page(), 0.45).is_err(),
            "nothing more is accepted once all are down"
        );
    }

    #[test]
    fn a_pool_with_no_reachable_engine_does_not_start_and_reports_a_model_error() {
        let (base, up, _) = fake_detector(Duration::ZERO);
        up.store(false, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(50));
        let error = Pool::start(vec![remote(&base)])
            .err()
            .expect("nothing answers");
        assert!(is_model_error(&error), "{error:#}");
        assert!(is_model_error(&Pool::start(Vec::new()).err().unwrap()));
    }

    #[test]
    fn photo_url_may_list_several_servers_and_photo_local_adds_the_in_process_model() {
        // Environment variables are process-wide: only parsing is checked here, with no model loaded.
        // SAFETY: this module's tests do not read these variables concurrently.
        unsafe {
            std::env::set_var("PHOTO_URL", " http://a:1/ , http://b:2 ,,");
        }
        assert_eq!(
            remote_urls(),
            vec!["http://a:1/".to_owned(), "http://b:2".to_owned()]
        );
        unsafe {
            std::env::set_var("PHOTO_LOCAL", "off");
        }
        assert_eq!(flag("PHOTO_LOCAL"), Some(false));
        unsafe {
            std::env::set_var("PHOTO_LOCAL", "1");
        }
        assert_eq!(flag("PHOTO_LOCAL"), Some(true));
        unsafe {
            std::env::set_var("PHOTO_LOCAL", "maybe");
        }
        assert_eq!(
            flag("PHOTO_LOCAL"),
            None,
            "an unknown value falls back to the default"
        );
        unsafe {
            std::env::remove_var("PHOTO_URL");
            std::env::remove_var("PHOTO_LOCAL");
        }
        assert!(remote_urls().is_empty());
    }

    #[test]
    fn the_remote_detector_retries_a_busy_server_and_reads_the_boxes() {
        let (base, server) = canned_server(vec![
            ("200 OK", "{\"ok\":true,\"provider\":\"cpu\"}"),
            ("503 Service Unavailable", "{\"error\":\"busy\"}"),
            (
                "200 OK",
                "{\"width\":8,\"height\":8,\"threshold\":0.45,\"detections\":[{\"x1\":1.5,\"y1\":2.0,\"x2\":6.0,\"y2\":7.5,\"score\":0.9123}]}",
            ),
        ]);
        let mut remote = RemoteDetector::connect(&base).unwrap();
        remote.retry_waits = [std::time::Duration::from_millis(10); 3];
        let found = remote.detect(&RgbImage::new(8, 8), 0.45).unwrap();
        let boxes = found.boxes;
        assert_eq!(boxes, vec![(1.5, 2.0, 6.0, 7.5, 0.9123)]);
        let seen = server.join().unwrap();
        assert_eq!(seen[0], "GET /healthz HTTP/1.1");
        assert_eq!(seen[1], "POST /detect?threshold=0.45 HTTP/1.1");
        assert_eq!(
            seen[2], seen[1],
            "the busy answer is retried with the same request"
        );
    }

    #[test]
    fn a_server_error_is_a_page_error_but_an_unreachable_server_stops_the_scan() {
        let (base, server) = canned_server(vec![
            ("200 OK", "{\"ok\":true,\"provider\":\"cpu\"}"),
            ("400 Bad Request", "{\"error\":\"cannot decode image\"}"),
        ]);
        let mut remote = RemoteDetector::connect(&base).unwrap();
        remote.retry_waits = [std::time::Duration::from_millis(10); 3];
        let error = remote.detect(&RgbImage::new(8, 8), 0.45).unwrap_err();
        assert!(error.downcast_ref::<DetectorDown>().is_none(), "{error:#}");
        assert!(format!("{error:#}").contains("400"), "{error:#}");
        server.join().unwrap();

        // Nothing listens on the port any more: every retry fails to connect.
        let error = remote.detect(&RgbImage::new(8, 8), 0.45).unwrap_err();
        assert!(error.downcast_ref::<DetectorDown>().is_some(), "{error:#}");
        assert!(RemoteDetector::connect(&base).is_err());
    }

    #[test]
    fn an_unanswered_request_is_retried_three_times_before_the_scan_gives_up() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        // A server that takes the connection and hangs up without answering, so every attempt fails.
        let counter = std::thread::spawn(move || {
            let mut accepted = 0;
            listener.set_nonblocking(true).unwrap();
            let mut quiet_since = std::time::Instant::now();
            while quiet_since.elapsed() < std::time::Duration::from_millis(600) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        accepted += 1;
                        drop(stream);
                        quiet_since = std::time::Instant::now();
                    }
                    Err(_) => std::thread::sleep(std::time::Duration::from_millis(5)),
                }
            }
            accepted
        });
        let mut remote = RemoteDetector {
            base,
            client: reqwest::blocking::Client::new(),
            retry_waits: [std::time::Duration::from_millis(20); 3],
        };
        let error = remote.detect(&RgbImage::new(8, 8), 0.45).unwrap_err();
        assert!(error.downcast_ref::<DetectorDown>().is_some(), "{error:#}");
        assert_eq!(counter.join().unwrap(), 4, "one try plus three retries");

        // The production waits grow, so a server that is only slow for a moment is ridden out.
        assert_eq!(RETRY_WAITS.len(), 3);
        assert!(RETRY_WAITS.windows(2).all(|pair| pair[0] < pair[1]));
        remote.retry_waits = RETRY_WAITS;
    }
}
