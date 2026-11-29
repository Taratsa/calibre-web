//! Full-text index layout and chunking: which document a passage becomes, and how a book is cut into passages.
//!
//! A port of `cps/fulltext.py` (deleted 2026-11-30). The blocks come from `text_html::html_to_blocks`, the same
//! splitter the corpus statistics use, so a document cut here matches one cut for `/data`. `tests/data/fulltext.json`
//! holds Flask's own output for the cases below; `manticore.rs` writes what this module lays out.
//!
//! Each (book, format) is cut into chunks of about [`CHUNK_CHARS`] characters on paragraph boundaries and every chunk is
//! one Manticore document, so a hit points to a passage. Measured on the real corpus (745,872 chunks of 8,371 books):
//! about 1.0 GB of index, replacing one book in about 80 ms.

pub const TABLE: &str = "text_chunks";
pub const CHUNK_CHARS: usize = 900;
/// The `fmt` attribute: which reader page a chunk belongs to (`/read/<id>/ocr/<format>/`).
pub const FORMATS: [&str; 2] = ["EPUB", "PDF"];
/// A chunk id is `book_id * BOOK_STRIDE + format_index * FORMAT_STRIDE + sequence`, so the chunks of one format (or of
/// the whole book) are a contiguous id range that is deleted without a scan, and no id collides with another book's.
/// 500,000 chunks is about 450 MB of text in one file, far beyond any book here.
pub const BOOK_STRIDE: i64 = 1_000_000;
pub const FORMAT_STRIDE: i64 = 500_000;

/// Whether the index knows this format (case-insensitive).
pub fn formats_known(name: &str) -> bool {
    format_index(name).is_some()
}

/// `0` for EPUB, `1` for PDF (case-insensitive).
pub fn format_index(book_format: &str) -> Option<usize> {
    let wanted = book_format.to_uppercase();
    FORMATS.iter().position(|name| *name == wanted)
}

pub fn chunk_id(book_id: i64, book_format: &str, sequence: i64) -> Option<i64> {
    let index = format_index(book_format)?;
    Some(book_id * BOOK_STRIDE + index as i64 * FORMAT_STRIDE + sequence)
}

/// Inclusive id range of one format of a book, or of the whole book when `book_format` is `None`.
pub fn id_range(book_id: i64, book_format: Option<&str>) -> Option<(i64, i64)> {
    match book_format {
        None => Some((book_id * BOOK_STRIDE, (book_id + 1) * BOOK_STRIDE - 1)),
        Some(name) => {
            let low = chunk_id(book_id, name, 0)?;
            Some((low, low + FORMAT_STRIDE - 1))
        }
    }
}

/// Chunks of at least `size` characters (the last may be shorter), cut between reader blocks.
/// `size` counts characters, as Python's `len(block)` does.
pub fn chunk_text(markup: &str, size: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut buffer: Vec<String> = Vec::new();
    let mut length = 0usize;
    for block in text_html::html_to_blocks(markup) {
        length += block.chars().count();
        buffer.push(block);
        if length >= size {
            out.push(buffer.join(" "));
            buffer.clear();
            length = 0;
        }
    }
    if !buffer.is_empty() {
        out.push(buffer.join(" "));
    }
    out
}

/// The chunk table. `book`, `fmt` and `seq` are attributes (group and filter without touching the text).
///
/// `min_infix_len=2` lets `option fuzzy=1` tolerate typos; it measured 1.12 GB against 1.0 GB without.
/// `index_exact_words=1` keeps exact-form matching next to the morphology-free default.
pub fn create_table_sql() -> String {
    format!(
        "create table if not exists {TABLE}(body text, book integer, fmt integer, seq integer) \
         min_infix_len='2' index_exact_words='1'"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Flask's own output (`tests/data/fulltext.json`, generated with `cps/fulltext.py` before it was deleted).
    #[test]
    fn flask_reference_vectors_match() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/fulltext.json");
        let vectors: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).expect("vectors")).expect("json");
        let docs = [
            ("simple", "<p>Alpha</p><p>Beta</p>"),
            ("exact_900", &format!("<p>{}</p>", "a".repeat(900))),
            ("one_over", &format!("<p>{}</p><p>b</p>", "a".repeat(900))),
            (
                "blocks_accumulate",
                &format!(
                    "<p>{}</p><p>{}</p><p>{}</p>",
                    "x".repeat(400),
                    "y".repeat(400),
                    "z".repeat(400)
                ),
            ),
            (
                "script_style",
                "<style>p{}</style><p>keep</p><script>drop me</script><p>also</p>",
            ),
            ("hyphen", "<p>Nasio-\nnal</p>"),
            ("empty", ""),
            (
                "short_tail",
                &format!(
                    "<p>{}</p><p>{}</p><p>{}</p>",
                    "a".repeat(800),
                    "b".repeat(50),
                    "c".repeat(60)
                ),
            ),
            ("size_1", "<p>a</p><p>b</p>"),
        ];
        for (name, markup) in docs {
            let expected: Vec<String> = vectors["chunks"][name]
                .as_array()
                .expect("chunks")
                .iter()
                .map(|value| value.as_str().unwrap().to_owned())
                .collect();
            assert_eq!(chunk_text(markup, CHUNK_CHARS), expected, "{name}");
        }
        let size_one: Vec<String> = vectors["chunks_size_1"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap().to_owned())
            .collect();
        assert_eq!(chunk_text("<p>a</p><p>b</p>", 1), size_one, "size 1");
        for triple in vectors["ids"].as_array().unwrap() {
            let (book, format, expected) = (
                triple[0].as_i64().unwrap(),
                triple[1].as_str().unwrap(),
                triple[2].as_i64().unwrap(),
            );
            assert_eq!(
                chunk_id(book, format, expected % FORMAT_STRIDE),
                Some(expected)
            );
        }
        for case in vectors["ranges"].as_array().unwrap() {
            let (book, format, range) = (case[0].as_i64().unwrap(), case[1].as_str(), &case[2]);
            let (low, high) = (range[0].as_i64().unwrap(), range[1].as_i64().unwrap());
            assert_eq!(
                id_range(book, format),
                Some((low, high)),
                "{book} {format:?}"
            );
        }
        assert_eq!(
            create_table_sql(),
            vectors["create_table"].as_str().unwrap()
        );
        assert_eq!(
            format_index("pdf"),
            Some(vectors["format_index"]["pdf"].as_u64().unwrap() as usize)
        );
    }

    #[test]
    fn an_unknown_format_has_no_id() {
        assert_eq!(format_index("MOBI"), None);
        assert_eq!(chunk_id(1, "MOBI", 0), None);
        assert_eq!(id_range(1, Some("MOBI")), None);
    }
}
