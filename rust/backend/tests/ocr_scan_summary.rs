//! A rerun of the OCR scan must say which files are NEW: the second scan of an unchanged library finds everything
//! cached, and a file added since then is the only one it names. EPUBs extract locally, so no TurboOCR server is needed.

use std::io::Write;
use std::time::Duration;
use taratsa_backend::jobs::{Queue, Stat, TaskView};
use taratsa_backend::ocr_extract::Config;
use taratsa_backend::ocr_job;
use tempfile::TempDir;

fn write_epub(path: &std::path::Path, text: &str) {
    use zip::write::SimpleFileOptions;
    let file = std::fs::File::create(path).unwrap();
    let mut zip = zip::ZipWriter::new(file);
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    let mut put = |name: &str, data: &[u8]| {
        zip.start_file(name, options).unwrap();
        zip.write_all(data).unwrap();
    };
    put(
        "META-INF/container.xml",
        br#"<?xml version="1.0"?><container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#,
    );
    put(
        "OEBPS/content.opf",
        br#"<?xml version="1.0" encoding="utf-8"?><package xmlns="http://www.idpf.org/2007/opf" version="3.0"><metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title>T</dc:title></metadata><manifest><item id="ch" href="ch.xhtml" media-type="application/xhtml+xml"/></manifest><spine><itemref idref="ch"/></spine></package>"#,
    );
    put(
        "OEBPS/ch.xhtml",
        format!(
            r#"<?xml version="1.0"?><html xmlns="http://www.w3.org/1999/xhtml"><body><p>{text}</p></body></html>"#
        )
        .as_bytes(),
    );
}

/// Adds one EPUB book to the library and its `metadata.db`; `title` is the file name Calibre stores in `data.name`.
fn add_book(dir: &TempDir, id: i64, title: &str, with_text: bool) {
    let path = format!("A/{title} ({id})");
    let folder = dir.path().join("library").join(&path);
    std::fs::create_dir_all(&folder).unwrap();
    let file = folder.join(format!("{title}.epub"));
    if with_text {
        write_epub(&file, &format!("Isi buku {id}"));
    } else {
        // A zip without a container: the extractor cannot read it, so the scan skips it.
        std::fs::write(&file, b"not an epub").unwrap();
    }
    let connection = rusqlite::Connection::open(dir.path().join("metadata.db")).unwrap();
    connection
        .execute("INSERT INTO books (id, path) VALUES (?1, ?2)", (id, &path))
        .unwrap();
    connection
        .execute(
            "INSERT INTO data (book, format, name) VALUES (?1, 'EPUB', ?2)",
            (id, title),
        )
        .unwrap();
}

async fn scan(queue: &Queue, dir: &TempDir, config: &Config) -> TaskView {
    let number = queue.add(
        Some("adminzxc"),
        ocr_job::OcrScan::new(dir.path().join("metadata.db"), config.clone(), &[], false),
        false,
    );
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

#[test]
fn scans_start_with_the_newest_books_backward() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("metadata.db");
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE books (id INTEGER PRIMARY KEY, path TEXT);
             CREATE TABLE data (id INTEGER PRIMARY KEY, book INTEGER, format TEXT, name TEXT);
             INSERT INTO books VALUES (1, 'A'), (2, 'B'), (3, 'C');
             INSERT INTO data VALUES (1, 1, 'EPUB', 'One'), (2, 2, 'EPUB', 'Two'),
                                         (3, 2, 'PDF', 'Two'), (4, 3, 'EPUB', 'Three');",
        )
        .unwrap();
    drop(connection);
    let rows = ocr_job::scan_rows(&path, &[]).unwrap();
    let order: Vec<(i64, &str)> = rows
        .iter()
        .map(|row| (row.book, row.format.as_str()))
        .collect();
    assert_eq!(order, [(3, "EPUB"), (2, "PDF"), (2, "EPUB"), (1, "EPUB")]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rerun_names_only_the_files_that_are_new() {
    let dir = TempDir::new().unwrap();
    let connection = rusqlite::Connection::open(dir.path().join("metadata.db")).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE books (id INTEGER PRIMARY KEY, path TEXT);
             CREATE TABLE data (id INTEGER PRIMARY KEY, book INTEGER, format TEXT, name TEXT);",
        )
        .unwrap();
    drop(connection);
    add_book(&dir, 1, "Alpha", true);
    add_book(&dir, 2, "Beta", true);
    let config = Config {
        library: dir.path().join("library"),
        cache_dir: dir.path().join("cache"),
        index_fulltext: false,
    };
    let queue = Queue::start();

    // First scan: both files are new.
    let first = scan(&queue, &dir, &config).await;
    assert_eq!(first.stat, Stat::Success, "{first:?}");
    assert!(
        first.message.starts_with(
            "OCR scan complete: 2 new, 0 already cached, 0 skipped, 0 failed (of 2 files)"
        ),
        "{}",
        first.message
    );
    assert!(
        first.message.contains("#1 EPUB \"Alpha\""),
        "{}",
        first.message
    );
    assert!(
        first.message.contains("#2 EPUB \"Beta\""),
        "{}",
        first.message
    );

    // Rerun on an unchanged library: nothing is new, and the message says so instead of "2 ready".
    let second = scan(&queue, &dir, &config).await;
    assert_eq!(second.stat, Stat::Success, "{second:?}");
    assert_eq!(
        second.message,
        "OCR scan complete: no new files, 2 already cached, 0 skipped, 0 failed (of 2 files)"
    );

    // A book added since, plus one the extractor cannot read: the rerun names exactly those.
    add_book(&dir, 3, "Gamma", true);
    add_book(&dir, 4, "Rusak", false);
    let third = scan(&queue, &dir, &config).await;
    assert_eq!(third.stat, Stat::Success, "{third:?}");
    assert!(
        third.message.starts_with(
            "OCR scan complete: 1 new, 2 already cached, 1 skipped, 0 failed (of 4 files)"
        ),
        "{}",
        third.message
    );
    assert!(
        third.message.contains("New: #3 EPUB \"Gamma\""),
        "{}",
        third.message
    );
    assert!(!third.message.contains("#1 EPUB"), "{}", third.message);
    assert!(
        third.message.contains("Skipped: #4 EPUB ("),
        "{}",
        third.message
    );
}
