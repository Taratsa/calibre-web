//! `ocr_extract::finish_indexing`: a one-shot scan must not exit while a full-text push is still running.
//! Its own file because it sets `LUXIR_URL` and `TURBOOCR_URL` for the whole process.

use axum::Router;
use axum::extract::Request;
use axum::http::header::CONTENT_TYPE;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use taratsa_backend::ocr_extract::{self, Book, Config};

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

#[tokio::test(flavor = "multi_thread")]
async fn finish_indexing_waits_for_a_slow_push() {
    let turboocr = serve(Router::new().fallback(|| async {
        let page = serde_json::json!({
            "event": "page", "page_index": 0, "mode": "ocr", "height": 1000.0, "width": 700.0,
            "blocks": [{"class": "text", "content": "Halaman pertama dengan teks cukup.", "order_index": 0,
                        "bounding_box": [[10, 300], [600, 300], [600, 340], [10, 340]]}],
        });
        let body = format!(
            "{{\"event\":\"meta\",\"pages\":1}}\n{page}\n{{\"event\":\"end\",\"failed\":0}}\n"
        );
        ([(CONTENT_TYPE, "application/x-ndjson")], body)
    }))
    .await;
    let written = Arc::new(AtomicUsize::new(0));
    let counter = written.clone();
    let luxir = serve(Router::new().fallback(move |request: Request| {
        let counter = counter.clone();
        async move {
            if request.uri().path().ends_with("/_update") {
                tokio::time::sleep(Duration::from_millis(500)).await;
                counter.fetch_add(1, Ordering::SeqCst);
            }
            ([(CONTENT_TYPE, "application/json")], r#"{"docs":[]}"#)
        }
    }))
    .await;
    unsafe {
        std::env::set_var("TURBOOCR_URL", turboocr);
        std::env::set_var("LUXIR_URL", &luxir);
        std::env::set_var("LUXIR_ADMIN_URL", &luxir);
    }

    let dir = tempfile::TempDir::new().unwrap();
    let book_dir = dir.path().join("library/A/T (1)");
    std::fs::create_dir_all(&book_dir).unwrap();
    std::fs::write(book_dir.join("T.pdf"), b"%PDF-1.4\n%fake\n").unwrap();
    let config = Config {
        library: dir.path().join("library"),
        cache_dir: dir.path().join("cache"),
        index_fulltext: true,
    };
    let book = Book {
        id: 1,
        path: "A/T (1)".to_owned(),
        name: "T".to_owned(),
    };
    tokio::task::spawn_blocking(move || ocr_extract::scan_book_ocr(&config, &book, "PDF", None))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        written.load(Ordering::SeqCst),
        0,
        "the push runs in the background"
    );

    ocr_extract::finish_indexing().await;
    assert_eq!(written.load(Ordering::SeqCst), 1);
}
