//! Needs a scratch Luxir (data + admin listeners) with EMPTY collections:
//! `LUXIR_URL=http://127.0.0.1:19520 cargo test --test luxir_live -- --ignored --test-threads=1`.
//! It writes `text_chunks` and `video_chunks`, so never point it at the production index.

use taratsa_backend::luxir::{Luxir, ParsedQuery};
use taratsa_backend::video_index::VideoRecord;

fn query(raw: &str) -> ParsedQuery {
    ParsedQuery::parse(raw).expect("searchable query")
}

fn article(words: &str, paragraphs: usize) -> String {
    // Each paragraph is long enough that every one becomes its own 900-character chunk.
    let paragraph = format!(
        "<p>{}</p>",
        format!("{words} ").repeat(900 / (words.len() + 1) + 1)
    );
    paragraph.repeat(paragraphs)
}

/// Luxir splits results over 100 documents, so replacing a long book has to read every part of its old ids.
#[tokio::test]
#[ignore = "needs a scratch Luxir"]
async fn a_long_book_is_replaced_and_deleted_completely() {
    let luxir = Luxir::from_env().expect("LUXIR_URL");
    for paragraphs in [250, 120] {
        luxir
            .replace_format(4200, "PDF", &article("ensiklopedia", paragraphs))
            .await
            .expect("replace long book");
        tokio::time::sleep(std::time::Duration::from_millis(1600)).await;
    }
    luxir.delete_book(4200).await.expect("delete long book");
    tokio::time::sleep(std::time::Duration::from_millis(1600)).await;
    let page = luxir
        .search_passages(&query("ensiklopedia"), 1, false)
        .await
        .expect("search");
    assert_eq!(page.total_books, 0, "no old chunk survives");
}

#[tokio::test]
#[ignore = "needs a scratch Luxir"]
async fn a_book_is_replaced_searched_and_deleted() {
    let luxir = Luxir::from_env().expect("LUXIR_URL");
    luxir.ensure_table().await.expect("schema");
    // Idempotent: a second call finds the collection and says nothing.
    luxir.ensure_table().await.expect("schema again");

    let written = luxir
        .replace_format(
            4101,
            "PDF",
            &format!(
                "{}{}",
                article("reformasi mahasiswa jakarta", 2),
                article("hak asasi manusia", 1)
            ),
        )
        .await
        .expect("replace pdf");
    assert_eq!(written, 3);
    luxir
        .replace_format(4101, "EPUB", &article("pembebasan nasional rakyat", 2))
        .await
        .expect("replace epub");
    luxir
        .replace_format(4102, "PDF", &article("reformasi total", 1))
        .await
        .expect("replace second book");
    // Writes publish within a second.
    tokio::time::sleep(std::time::Duration::from_millis(1600)).await;

    let page = luxir
        .search_passages(&query("reformasi"), 1, false)
        .await
        .expect("search");
    assert_eq!(page.total_books, 2);
    assert_eq!(page.hits.len(), 2);
    let first = page
        .hits
        .iter()
        .find(|hit| hit.book == 4101)
        .expect("book 4101");
    assert_eq!(first.fmt, 1, "PDF is format index 1");
    assert_eq!(first.last, 2, "`last` is the highest seq of the format");
    assert!(first.snippet.contains("[reformasi]"), "{}", first.snippet);

    // Phrase, exclusion and typo tolerance.
    let phrase = luxir
        .search_passages(&query("\"hak asasi manusia\""), 1, false)
        .await
        .expect("phrase");
    assert_eq!(phrase.total_books, 1);
    let excluded = luxir
        .search_passages(&query("reformasi -mahasiswa"), 1, false)
        .await
        .expect("exclusion");
    assert_eq!(
        excluded.hits.iter().map(|hit| hit.book).collect::<Vec<_>>(),
        [4102]
    );
    let exact_typo = luxir
        .search_passages(&query("reformsi"), 1, false)
        .await
        .expect("typo exact");
    assert_eq!(exact_typo.total_books, 0);
    let fuzzy_typo = luxir
        .search_passages(&query("reformsi"), 1, true)
        .await
        .expect("typo fuzzy");
    assert_eq!(fuzzy_typo.total_books, 2);

    let books = luxir.indexed_book_ids().await;
    assert_eq!(books, std::collections::HashSet::from([4101, 4102]));
    assert_eq!(luxir.searchable_books().await, Some(2));
    let matching = luxir
        .matching_books(&query("reformasi"), false)
        .await
        .expect("matching");
    assert_eq!(matching, std::collections::HashSet::from([4101, 4102]));

    // Replacing again with SHORTER text leaves no stale chunks behind.
    let rewritten = luxir
        .replace_format(4101, "PDF", &article("reformasi singkat", 1))
        .await
        .expect("rewrite");
    assert_eq!(rewritten, 1);
    tokio::time::sleep(std::time::Duration::from_millis(1600)).await;
    let gone = luxir
        .search_passages(&query("\"hak asasi manusia\""), 1, false)
        .await
        .expect("stale phrase");
    assert_eq!(gone.total_books, 0, "the old PDF chunks were replaced");
    let epub = luxir
        .search_passages(&query("pembebasan"), 1, false)
        .await
        .expect("epub kept");
    assert_eq!(
        epub.hits[0].fmt, 0,
        "the EPUB of the same book was not touched"
    );

    // Deleting one format keeps the other; deleting the book removes the rest.
    luxir
        .delete_format(4101, "EPUB")
        .await
        .expect("delete format");
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    luxir.delete_book(4101).await.expect("delete book");
    luxir.delete_book(4102).await.expect("delete book 2");
    luxir
        .delete_book(999_999)
        .await
        .expect("an absent book is a no-op");
    let empty = luxir
        .search_passages(&query("reformasi"), 1, false)
        .await
        .expect("empty");
    assert_eq!(empty.total_books, 0);
    assert!(luxir.indexed_book_ids().await.is_empty());
}

#[tokio::test]
#[ignore = "needs a scratch Luxir"]
async fn the_video_index_is_rebuilt_by_swapping() {
    let luxir = Luxir::from_env().expect("LUXIR_URL");
    let records = vec![
        VideoRecord {
            id: "abc".to_owned(),
            key: 1,
            title: "Reformasi di Indonesia".to_owned(),
            transcript: vec![(30, "kita bicara reformasi hari ini".to_owned())],
        },
        VideoRecord {
            id: "def".to_owned(),
            key: 2,
            title: "Lain sama sekali".to_owned(),
            transcript: vec![],
        },
    ];
    let (videos, passages) = luxir.rebuild_videos(&records).await.expect("rebuild");
    assert_eq!((videos, passages), (2, 3));
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let page = luxir
        .search_videos(&query("reformasi"), 1, false)
        .await
        .expect("search videos");
    assert_eq!(page.total_videos, 1);
    assert_eq!(page.hits.len(), 1);
    assert_eq!(page.hits[0].video_id, "abc");
    assert_eq!(
        page.hits[0].kind, 0,
        "the title wins over the subtitle of the same video"
    );

    // A second rebuild with fewer videos replaces, never adds to, the first.
    let (videos, _) = luxir
        .rebuild_videos(&records[1..])
        .await
        .expect("rebuild again");
    assert_eq!(videos, 1);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let page = luxir
        .search_videos(&query("reformasi"), 1, false)
        .await
        .expect("search after rebuild");
    assert_eq!(page.total_videos, 0);
}
