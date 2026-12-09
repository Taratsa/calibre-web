//! A TurboOCR server that does not answer at all must stop an OCR scan and be named in the reader's job state, rather
//! than every book being "skipped" and the scan reported complete (2026-12-09: 1,272 books in three seconds).
//!
//! `TURBOOCR_URL` is process-wide, so this lives in its own test binary and runs one test.

use std::time::Duration;
use taratsa_backend::jobs::{Queue, Stat};
use taratsa_backend::ocr_extract::{Book, Config};
use taratsa_backend::{ocr_job, ocr_stats};
use tempfile::TempDir;

fn library(dir: &TempDir, ids: &[i64]) -> (std::path::PathBuf, Config) {
    let metadata = dir.path().join("metadata.db");
    let connection = rusqlite::Connection::open(&metadata).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE books (id INTEGER PRIMARY KEY, path TEXT);
             CREATE TABLE data (id INTEGER PRIMARY KEY, book INTEGER, format TEXT, name TEXT);",
        )
        .unwrap();
    for id in ids {
        let path = format!("A/B ({id})");
        let folder = dir.path().join("library").join(&path);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("T.pdf"), b"%PDF-1.4\n").unwrap();
        connection
            .execute("INSERT INTO books (id, path) VALUES (?1, ?2)", (id, &path))
            .unwrap();
        connection
            .execute(
                "INSERT INTO data (book, format, name) VALUES (?1, 'PDF', 'T')",
                [id],
            )
            .unwrap();
    }
    let config = Config {
        library: dir.path().join("library"),
        cache_dir: dir.path().join("cache"),
        index_fulltext: false,
    };
    (metadata, config)
}

async fn finished(queue: &Queue, number: u64) -> taratsa_backend::jobs::TaskView {
    for _ in 0..400 {
        if let Some(task) = queue.tasks().into_iter().find(|task| task.num == number)
            && task.stat.dead()
        {
            return task;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("scan did not finish: {:?}", queue.tasks());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unreachable_server_stops_the_scan_and_is_named_in_the_job_state() {
    // Port 9 (discard) on loopback refuses the connection at once, like the stopped TurboOCR service did.
    unsafe { std::env::set_var("TURBOOCR_URL", "http://127.0.0.1:9") };
    let dir = TempDir::new().unwrap();
    let ids: Vec<i64> = (1..=8).collect();
    let (metadata, config) = library(&dir, &ids);

    let queue = Queue::start();
    let number = queue.add(
        Some("adminzxc"),
        ocr_job::OcrScan::new(metadata, config.clone(), &[], false),
        false,
    );
    let task = finished(&queue, number).await;
    assert_eq!(task.stat, Stat::Fail, "{task:?}");
    let error = task.error.clone().unwrap_or_default();
    assert!(error.contains("OCR server unreachable"), "{error}");
    assert!(
        error.contains(&format!(
            "{} requests in a row",
            ocr_job::MAX_UNREACHABLE_RUN
        )),
        "{error}"
    );
    // It stopped early: only MAX_UNREACHABLE_RUN of the 8 books were tried, so the rest are not logged as attempts.
    let log = ocr_stats::log_path(&config.cache_dir).unwrap();
    let attempts = std::fs::read_to_string(log).unwrap().lines().count();
    assert_eq!(attempts, ocr_job::MAX_UNREACHABLE_RUN);

    // The reader's queue: the failed job says why, so the page can name the server instead of a generic failure.
    let book = Book {
        id: 1,
        path: "A/B (1)".to_owned(),
        name: "T".to_owned(),
    };
    ocr_job::queue_book_ocr(&config, &book, "pdf").unwrap();
    let mut state = None;
    for _ in 0..200 {
        match ocr_job::job_state(1, "pdf") {
            Some(s) if s["status"] == "failed" => {
                state = Some(s);
                break;
            }
            _ => tokio::time::sleep(Duration::from_millis(25)).await,
        }
    }
    let state = state.expect("the queued job failed");
    assert_eq!(state["reason"], "server_unreachable", "{state}");
}
