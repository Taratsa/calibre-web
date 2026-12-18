//! `ocr_extract` / `ocr_job`: the PDF flow against a local fake TurboOCR server, the cache file bytes, and (when the
//! Python reference output is present) byte parity with `cps/ocr_service.py` on real EPUBs.
//!
//! The parity test reads `OCR_PARITY_PYTHON_CACHE` (a cache directory written by Python's `extract_book_ocr`, for books
//! of the library at `OCR_PARITY_LIBRARY`) and `OCR_PARITY_METADATA_DB`; it only reads the library and writes a temp
//! cache directory. It prints a notice and passes when they are not set.

use axum::Router;
use axum::body::Body;
use axum::response::Response;
use axum::routing::post;
use std::path::{Path, PathBuf};
use taratsa_backend::ocr_extract::{self, Book, Config, OcrError};
use taratsa_backend::{ocr_job, ocr_stats};
use tempfile::TempDir;

fn page_event(index: i64, text: &str, mode: &str) -> String {
    serde_json::json!({
        "event": "page", "page_index": index, "mode": mode, "height": 1000.0, "width": 700.0,
        "blocks": [{"class": "text", "content": text, "order_index": 0,
                     "bounding_box": [[10, 300], [600, 300], [600, 340], [10, 340]]}],
    })
    .to_string()
}

async fn fake_turboocr(events: &[String], dpi: u32) -> (String, tokio::task::JoinHandle<()>) {
    let body = axum::body::Bytes::from(events.join("\n") + "\n");
    let app = Router::new().route(
        "/ocr/stream",
        post(move |request: axum::extract::Request| {
            let body = body.clone();
            async move {
                let query = request.uri().query().unwrap_or("").to_owned();
                let expected = format!("dpi={dpi}");
                assert!(query.split('&').any(|param| param == expected), "{query}");
                assert!(
                    query.contains("mode=ocr") && query.contains("as_blocks=1"),
                    "{query}"
                );
                assert!(
                    query.contains("tables=1") && query.contains("autorotate=1"),
                    "{query}"
                );
                let sent = axum::body::to_bytes(request.into_body(), usize::MAX)
                    .await
                    .unwrap();
                assert!(
                    sent.starts_with(b"%PDF-"),
                    "the PDF bytes are the request body"
                );
                Response::builder()
                    .header("content-type", "application/x-ndjson")
                    .body(Body::from(body))
                    .unwrap()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (url, handle)
}

fn library_with_pdf(dir: &TempDir) -> (Config, Book) {
    let book_dir = dir.path().join("library/Author/Title (1)");
    std::fs::create_dir_all(&book_dir).unwrap();
    std::fs::write(book_dir.join("Title.pdf"), b"%PDF-1.4\n%fake\n").unwrap();
    (
        Config {
            library: dir.path().join("library"),
            cache_dir: dir.path().join("cache"),
            index_fulltext: false,
        },
        Book {
            id: 1,
            path: "Author/Title (1)".to_owned(),
            name: "Title".to_owned(),
        },
    )
}

/// An ordinary first page, followed by a page with an inherited, indirect MediaBox.
fn mixed_pdf(path: &Path, width: i32, height: i32, unit: i32) {
    use lopdf::{Document, Object, dictionary};

    let mut doc = Document::with_version("1.7");
    let pages = doc.new_object_id();
    let first = doc.add_object(dictionary! {
        "Type" => "Page", "Parent" => pages,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
    });
    let second = doc.add_object(dictionary! {
        "Type" => "Page", "Parent" => pages, "UserUnit" => unit,
    });
    let bounds = doc.add_object(Object::Array(vec![
        0.into(),
        0.into(),
        width.into(),
        height.into(),
    ]));
    doc.set_object(
        pages,
        dictionary! {
            "Type" => "Pages", "Kids" => vec![first.into(), second.into()],
            "Count" => 2, "MediaBox" => bounds,
        },
    );
    let root = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
    doc.trailer.set("Root", root);
    doc.save(path).unwrap();
}

async fn check_render_limits(events: &[String]) {
    for (width, height, unit, dpi) in [
        (595, 842, 1, 200),
        (3278, 4430, 1, 119),
        (3278, 4430, 2, 59),
        (14_400, 14_400, 1, 31),
        (7200, 720, 1, 163), // long side exceeds 16,384 px before area reaches 40 MP
    ] {
        let dir = TempDir::new().unwrap();
        let (config, book) = library_with_pdf(&dir);
        let pdf = config.library.join(&book.path).join("Title.pdf");
        mixed_pdf(&pdf, width, height, unit);
        let (url, server) = fake_turboocr(events, dpi).await;
        unsafe { std::env::set_var("TURBOOCR_URL", url) };
        let result = tokio::task::spawn_blocking(move || {
            ocr_extract::extract_book_ocr(&config, &book, "pdf", None, true)
        })
        .await
        .unwrap();
        server.abort();
        assert_eq!(result.unwrap().page_count, 2);
    }
}

// All TURBOOCR_* assertions live in one test: the process environment is shared between tests.
#[tokio::test(flavor = "multi_thread")]
async fn pdf_flow_against_a_fake_turboocr_server() {
    let dir = TempDir::new().unwrap();
    let (config, book) = library_with_pdf(&dir);
    let events = vec![
        r#"{"event":"meta","pages":2}"#.to_owned(),
        page_event(0, "Halaman pertama dengan teks cukup.", "ocr"),
        page_event(1, "Halaman kedua <b>&</b> selesai.", "geometric"),
        r#"{"event":"end","failed":0}"#.to_owned(),
    ];
    let (url, server) = fake_turboocr(&events, 200).await;
    // SAFETY-free in edition 2024 only inside unsafe; tests set the environment through a helper process-wide.
    unsafe {
        std::env::set_var("TURBOOCR_URL", format!("{url}/"));
        std::env::set_var("TURBOOCR_MODE", "ocr");
    }

    // A PDF cache miss without permission to extract is NotReady; with the status route's rule it is "not available".
    let c = config.clone();
    let b = book.clone();
    let miss = tokio::task::spawn_blocking(move || {
        ocr_extract::extract_book_ocr(&c, &b, "pdf", None, false)
    })
    .await
    .unwrap();
    assert!(matches!(miss, Err(OcrError::NotReady(_))), "{miss:?}");

    // The reader queue: queue it, poll the state until the worker has written the cache.
    let first = ocr_job::queue_book_ocr(&config, &book, "pdf").unwrap();
    assert_eq!(first["status"], "queued");
    let again = ocr_job::queue_book_ocr(&config, &book, "PDF").unwrap();
    assert!(["queued", "processing"].contains(&again["status"].as_str().unwrap()));
    let mut done = false;
    for _ in 0..100 {
        let c = config.clone();
        let b = book.clone();
        if tokio::task::spawn_blocking(move || {
            ocr_extract::book_ocr_available(&c, &b, "PDF").unwrap()
        })
        .await
        .unwrap()
        {
            done = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(done, "the queued job wrote the cache");
    for _ in 0..100 {
        match ocr_job::job_state(1, "pdf") {
            Some(state) if state["status"] == "done" => break,
            None => break,
            _ => tokio::time::sleep(std::time::Duration::from_millis(20)).await,
        }
    }

    let c = config.clone();
    let b = book.clone();
    let document = tokio::task::spawn_blocking(move || {
        ocr_extract::extract_book_ocr(&c, &b, "pdf", None, false)
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(document.page_count, 2);
    assert_eq!(
        document.pages_routed_to_ocr, 1,
        "only the page with mode ocr counts"
    );
    assert_eq!(
        document.markdown_html,
        "<p>Halaman pertama dengan teks cukup.</p><p>Halaman kedua &lt;b&gt;&amp;&lt;/b&gt; selesai.</p>"
    );

    // The file on disk: Python's json.dumps(ensure_ascii=False) layout, and ocr_status's reader accepts it.
    let files: Vec<PathBuf> = std::fs::read_dir(&config.cache_dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    assert!(
        files[0].to_string_lossy().ends_with(".json.zst"),
        "new files are stored compressed: {files:?}"
    );
    let text =
        String::from_utf8(taratsa_backend::ocr_cache::read_bytes(&files[0]).unwrap()).unwrap();
    assert!(text.starts_with("{\"request\": {\"version\": 6, \"book_id\": 1, \"format\": \"PDF\", \"name\": \"Title\", \"size\": 15, \"mtime_ns\": "), "{text}");
    assert!(text.contains(", \"layout_version\": 2}, \"result\": {\"status\": \"ready\", \"markdown_html\": \"<p>Halaman"), "{text}");
    let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(parsed["result"]["page_count"], 2);
    assert_eq!(ocr_extract::ready_ocr_entries(&config.cache_dir).len(), 1);
    // The successful extraction was logged once, with the page counts of the document and no failure reason. The
    // NotReady refusal and the cache hits above were not extractions and wrote nothing.
    let log = ocr_stats::log_path(&config.cache_dir).unwrap();
    let lines: Vec<serde_json::Value> = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0]["outcome"], "ready");
    assert_eq!(lines[0]["book"], 1);
    assert_eq!(lines[0]["format"], "PDF");
    assert_eq!(lines[0]["pages"], 2);
    assert_eq!(lines[0]["ocr_pages"], 1);
    assert!(lines[0].get("reason").is_none());

    server.abort();
    check_render_limits(&events).await;

    // An incomplete stream is Unavailable and writes nothing.
    let (url, server) = fake_turboocr(
        &[
            r#"{"event":"meta","pages":3}"#.to_owned(),
            page_event(0, "Satu.", "ocr"),
            r#"{"event":"end","failed":0}"#.to_owned(),
        ],
        200,
    )
    .await;
    unsafe { std::env::set_var("TURBOOCR_URL", &url) };
    let dir2 = TempDir::new().unwrap();
    let (config2, book2) = library_with_pdf(&dir2);
    let error = tokio::task::spawn_blocking(move || {
        ocr_extract::extract_book_ocr(&config2, &book2, "pdf", None, true)
    })
    .await
    .unwrap()
    .unwrap_err();
    assert_eq!(
        error,
        OcrError::Unavailable(
            "TurboOCR result incomplete: 1/3 pages, 0 failed, ended=True".to_owned()
        )
    );
    let incomplete = ocr_stats::log_path(&dir2.path().join("cache")).unwrap();
    let logged: Vec<serde_json::Value> = std::fs::read_to_string(&incomplete)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(logged.len(), 1, "{logged:?}");
    assert_eq!(logged[0]["outcome"], "unavailable");
    assert!(
        logged[0].get("pages").is_none(),
        "a failed attempt has no page counts"
    );
    assert!(logged[0]["reason"].as_str().unwrap().contains("incomplete"));
    server.abort();

    // Not a PDF at all: a permanent NoText, never sent to the server.
    let junk = dir2.path().join("library/Author/Title (1)/Title.pdf");
    std::fs::write(&junk, b"ID3\x04 audio").unwrap();
    let (config3, book3) = (
        Config {
            library: dir2.path().join("library"),
            cache_dir: dir2.path().join("cache"),
            index_fulltext: false,
        },
        Book {
            id: 1,
            path: "Author/Title (1)".to_owned(),
            name: "Title".to_owned(),
        },
    );
    let (c, b) = (config3.clone(), book3.clone());
    let junk_result =
        tokio::task::spawn_blocking(move || ocr_extract::book_ocr_available(&c, &b, "PDF"))
            .await
            .unwrap();
    assert_eq!(
        junk_result,
        Err(OcrError::NoText("File is not a PDF".to_owned()))
    );
    let log = std::fs::read_to_string(&incomplete).unwrap();
    assert_eq!(
        log.lines().count(),
        1,
        "`book_ocr_available` refuses a non-PDF before any extraction, so it is not an attempt (the queued job would \
         reach `extract_pdf` and log a `no_text` attempt)"
    );
    reader_queue_caps_pending_jobs_at_five().await;
}

/// Part of the PDF flow test (TURBOOCR_URL is process-wide, so the cap check cannot run beside it).
async fn reader_queue_caps_pending_jobs_at_five() {
    let dir = TempDir::new().unwrap();
    // Unreachable server: the first job blocks on the connect timeout path or fails fast; either way state stays visible.
    unsafe { std::env::set_var("TURBOOCR_URL", "http://127.0.0.1:9") };
    let mut queued = 0;
    for id in 100..110 {
        let book_dir = dir.path().join(format!("library/A/B ({id})"));
        std::fs::create_dir_all(&book_dir).unwrap();
        std::fs::write(book_dir.join("T.pdf"), b"%PDF-1.4\n").unwrap();
        let config = Config {
            library: dir.path().join("library"),
            cache_dir: dir.path().join("cache"),
            index_fulltext: false,
        };
        let book = Book {
            id,
            path: format!("A/B ({id})"),
            name: "T".to_owned(),
        };
        match ocr_job::queue_book_ocr(&config, &book, "pdf") {
            Ok(_) => queued += 1,
            Err(ocr_job::QueueFull) => break,
        }
    }
    assert!((1..=ocr_job::MAX_PENDING_JOBS + 5).contains(&queued));
}

fn read_fixture(path: &Path) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn epub_cache_files_match_python_byte_for_byte() {
    let (Some(python_cache), Some(library), Some(metadata)) = (
        std::env::var_os("OCR_PARITY_PYTHON_CACHE"),
        std::env::var_os("OCR_PARITY_LIBRARY"),
        std::env::var_os("OCR_PARITY_METADATA_DB"),
    ) else {
        eprintln!("OCR_PARITY_* not set: skipping the Python parity check");
        return;
    };
    let (python_cache, library, metadata) = (
        PathBuf::from(python_cache),
        PathBuf::from(library),
        PathBuf::from(metadata),
    );
    let out = TempDir::new().unwrap();
    let connection = rusqlite::Connection::open_with_flags(
        &metadata,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let (mut compared, mut mismatched) = (0, Vec::new());
    for entry in std::fs::read_dir(&python_cache).unwrap() {
        let path = entry.unwrap().path();
        let python = read_fixture(&path);
        let book_id = python["request"]["book_id"].as_i64().unwrap();
        if python["request"]["format"] != "EPUB" {
            continue;
        }
        let (book_path, name): (String, String) = connection
            .query_row(
                "SELECT b.path, d.name FROM books b JOIN data d ON d.book = b.id WHERE b.id = ?1 AND d.format = 'EPUB'",
                [book_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let config = Config {
            library: library.clone(),
            cache_dir: out.path().to_owned(),
            index_fulltext: false,
        };
        let book = Book {
            id: book_id,
            path: book_path,
            name,
        };
        let c = config.clone();
        let b = book.clone();
        tokio::task::spawn_blocking(move || ocr_extract::scan_book_ocr(&c, &b, "EPUB", None))
            .await
            .unwrap()
            .unwrap_or_else(|e| panic!("book {book_id}: {e}"));
        let rust_path = out.path().join(path.file_name().unwrap());
        let rust_bytes = std::fs::read_to_string(&rust_path)
            .unwrap_or_else(|_| panic!("book {book_id}: no cache file of the same name"));
        let strip = |text: &str| {
            let at = text.rfind("\"processing_time_ms\": ").unwrap();
            text[..at].to_owned()
        };
        let python_bytes = std::fs::read_to_string(&path).unwrap();
        if strip(&rust_bytes) != strip(&python_bytes) {
            mismatched.push(book_id);
        }
        // `load_ready` accepts the file under the same name.
        assert!(rust_bytes.ends_with("}}"), "book {book_id}");
        compared += 1;
    }
    eprintln!("compared {compared} EPUB cache files, mismatches: {mismatched:?}");
    assert!(compared > 0);
    assert!(mismatched.is_empty(), "{mismatched:?}");
}
