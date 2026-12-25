//! `taratsa_ocr_*` and `taratsa_gallery_*` series for `/metrics`.
//!
//! Both scans append one JSON line per finished file to their attempt log, from the server and from the `ocr-scan`
//! subcommand alike, so the counters are summed from those logs. Only lines added since the previous scrape are
//! read; after a restart the logs are read again from the start, which keeps every counter monotonic.

use crate::{gallery_stats, ocr_stats};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{BufRead as _, BufReader, Seek as _, SeekFrom};
use std::path::Path;

#[derive(Default)]
pub struct ScanMetrics {
    ocr_offset: u64,
    gallery_offset: u64,
    counters: Counters,
}

/// `(family, rendered label set)` to value.
#[derive(Default)]
struct Counters(BTreeMap<(&'static str, String), f64>);

impl Counters {
    fn add(&mut self, family: &'static str, labels: String, amount: f64) {
        *self.0.entry((family, labels)).or_default() += amount;
    }
}

/// Feed every complete line after `offset` to `each`; a line still being written is left for the next call.
fn follow(path: &Path, offset: &mut u64, mut each: impl FnMut(&str)) -> std::io::Result<()> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(*offset))?;
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = reader.read_until(b'\n', &mut line)?;
        if line.last() != Some(&b'\n') {
            return Ok(());
        }
        *offset += read as u64;
        if let Ok(text) = std::str::from_utf8(&line) {
            each(text);
        }
    }
}

fn cause(reason: &str) -> &'static str {
    match ocr_stats::reason_group(reason) {
        "Server OCR tidak terjangkau" => "unreachable",
        "Melewati batas waktu" => "timeout",
        "Halaman gagal diproses" => "pages",
        "Berkas bukan PDF yang dapat dibaca" => "bad_file",
        _ => "other",
    }
}

fn ocr_line(counters: &mut Counters, line: &str) {
    let Ok(entry) = serde_json::from_str::<serde_json::Value>(line) else {
        return;
    };
    let format = match entry["format"].as_str() {
        Some("PDF") => "pdf",
        Some("EPUB") => "epub",
        _ => return,
    };
    let outcome = match entry["outcome"].as_str() {
        Some(known @ ("ready" | "unavailable" | "no_text" | "not_found")) => known,
        _ => return,
    };
    counters.add(
        "taratsa_ocr_files_total",
        format!("{{format=\"{format}\",outcome=\"{outcome}\"}}"),
        1.0,
    );
    if format != "pdf" {
        return;
    }
    counters.add(
        "taratsa_ocr_seconds_total",
        String::new(),
        entry["wall_ms"].as_f64().unwrap_or(0.0) / 1000.0,
    );
    counters.add(
        "taratsa_ocr_pages_total",
        String::new(),
        entry["ocr_pages"].as_f64().unwrap_or(0.0),
    );
    if outcome == "unavailable" {
        let cause = cause(entry["reason"].as_str().unwrap_or_default());
        counters.add(
            "taratsa_ocr_errors_total",
            format!("{{cause=\"{cause}\"}}"),
            1.0,
        );
    }
}

fn gallery_line(counters: &mut Counters, line: &str) {
    let Ok(entry) = serde_json::from_str::<gallery_stats::Attempt>(line) else {
        return;
    };
    let outcome = match entry.outcome {
        gallery_stats::Outcome::Done => "done",
        gallery_stats::Outcome::Partial => "partial",
        gallery_stats::Outcome::Failed => "failed",
    };
    counters.add(
        "taratsa_gallery_files_total",
        format!("{{outcome=\"{outcome}\"}}"),
        1.0,
    );
    counters.add(
        "taratsa_gallery_pages_total",
        String::new(),
        entry.units as f64,
    );
    counters.add(
        "taratsa_gallery_photos_total",
        String::new(),
        entry.photos as f64,
    );
    counters.add(
        "taratsa_gallery_seconds_total",
        String::new(),
        entry.wall_ms as f64 / 1000.0,
    );
    counters.add(
        "taratsa_gallery_failovers_total",
        String::new(),
        entry.failovers as f64,
    );
}

impl ScanMetrics {
    /// Read what the logs gained and append the exposition text. A log that does not exist yet adds nothing.
    pub fn render(&mut self, cache_dir: &Path, out: &mut String) {
        let counters = &mut self.counters;
        if let Some(path) = ocr_stats::log_path(cache_dir) {
            read(&path, &mut self.ocr_offset, |line| ocr_line(counters, line));
        }
        if let Some(path) = gallery_stats::log_path(cache_dir) {
            read(&path, &mut self.gallery_offset, |line| {
                gallery_line(counters, line)
            });
        }
        let mut family = "";
        for ((name, labels), value) in &self.counters.0 {
            if *name != family {
                family = name;
                let _ = writeln!(out, "# TYPE {name} counter");
            }
            let _ = writeln!(out, "{name}{labels} {value}");
        }
    }
}

fn read(path: &Path, offset: &mut u64, each: impl FnMut(&str)) {
    if let Err(error) = follow(path, offset, each)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!("[metrics] cannot read {}: {error}", path.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    #[test]
    fn counts_each_finished_line_once_and_waits_for_partial_ones() {
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("results");
        std::fs::create_dir_all(root.path().join("analysis")).unwrap();
        let ocr = ocr_stats::log_path(&cache).unwrap();
        std::fs::write(
            &ocr,
            concat!(
                r#"{"format":"PDF","outcome":"ready","ocr_pages":36,"wall_ms":1500}"#,
                "\n",
                r#"{"format":"PDF","outcome":"unavailable","wall_ms":500,"reason":"TurboOCR request failed: x"}"#,
                "\n",
                r#"{"format":"EPUB","outcome":"rea"#,
            ),
        )
        .unwrap();
        std::fs::write(
            gallery_stats::log_path(&cache).unwrap(),
            concat!(
                r#"{"at":"t","book":1,"format":"pdf","outcome":"done","units":56,"photos":2,"wall_ms":2000,"render_ms":1,"encode_ms":1}"#,
                "\n",
            ),
        )
        .unwrap();

        let mut metrics = ScanMetrics::default();
        let mut first = String::new();
        metrics.render(&cache, &mut first);
        for expected in [
            "taratsa_ocr_files_total{format=\"pdf\",outcome=\"ready\"} 1\n",
            "taratsa_ocr_errors_total{cause=\"unreachable\"} 1\n",
            "taratsa_ocr_pages_total 36\n",
            "taratsa_ocr_seconds_total 2\n",
            "taratsa_gallery_pages_total 56\n",
            "taratsa_gallery_photos_total 2\n",
        ] {
            assert!(first.contains(expected), "{expected} missing in {first}");
        }
        assert!(!first.contains("epub"));

        std::fs::OpenOptions::new()
            .append(true)
            .open(&ocr)
            .unwrap()
            .write_all(b"dy\",\"wall_ms\":9}\n")
            .unwrap();
        let mut second = String::new();
        metrics.render(&cache, &mut second);
        assert!(second.contains("taratsa_ocr_files_total{format=\"epub\",outcome=\"ready\"} 1\n"));
        assert!(second.contains("taratsa_ocr_pages_total 36\n"));
    }
}
