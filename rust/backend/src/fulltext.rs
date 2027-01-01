//! Full-text index layout and chunking: which document a passage becomes, and how a book is cut into passages.
//!
//! A port of `cps/fulltext.py` (deleted 2026-11-30). The blocks come from `text_html::html_to_blocks`, the same
//! splitter the corpus statistics use, so a document cut here matches one cut for `/data`. `tests/data/fulltext.json`
//! holds Flask's own output for the cases below; `luxir.rs` writes what this module lays out.
//!
//! Each (book, format) is cut into chunks of about [`CHUNK_CHARS`] characters on paragraph boundaries and every chunk is
//! one Luxir document, so a hit points to a passage. The `last` field holds the highest `seq` of a book format, so
//! "where in the book" needs no second query. Measured on the 1.64M-chunk corpus (2026-12-22): 55 s to build, 1.9 GB.

pub const TABLE: &str = "text_chunks";
pub const CHUNK_CHARS: usize = 900;
/// The `fmt` attribute: reader formats (`/read/<id>/ocr/<format>/`), plus `DESC` for the book's description/comments
/// (not a reader page; hits link to the book page instead).
pub const FORMATS: [&str; 3] = ["EPUB", "PDF", "DESC"];
/// The description format is not a file/format of a book; it has its own id space above the reader-format ranges.
pub const DESCRIPTION_FORMAT: &str = "DESC";
const DESCRIPTION_FORMAT_INDEX: usize = 2;
/// A chunk id is `book_id * BOOK_STRIDE + format_index * FORMAT_STRIDE + sequence` for EPUB/PDF (the chunks of one
/// book occupy one contiguous range, legacy compatibility), and `DESCRIPTION_BASE + book_id * FORMAT_STRIDE + sequence`
/// for [`DESCRIPTION_FORMAT`]. 500,000 chunks is about 450 MB of text in one file, far beyond any book here.
pub const BOOK_STRIDE: i64 = 1_000_000;
pub const FORMAT_STRIDE: i64 = 500_000;
/// Above every realistic `book_id * BOOK_STRIDE` (allows 20 million books before overlap).
const DESCRIPTION_BASE: i64 = 10_000_000_000_000;

/// Whether the index knows this format (case-insensitive).
pub fn formats_known(name: &str) -> bool {
    format_index(name).is_some()
}

/// `0` for EPUB, `1` for PDF, `2` for DESC (case-insensitive).
pub fn format_index(book_format: &str) -> Option<usize> {
    let wanted = book_format.to_uppercase();
    FORMATS.iter().position(|name| *name == wanted)
}

/// Whether this pseudo-format holds the book description/comments.
pub fn is_description_format(book_format: &str) -> bool {
    format_index(book_format) == Some(DESCRIPTION_FORMAT_INDEX)
}

pub fn chunk_id(book_id: i64, book_format: &str, sequence: i64) -> Option<i64> {
    let index = format_index(book_format)?;
    if index == DESCRIPTION_FORMAT_INDEX {
        return Some(DESCRIPTION_BASE + book_id * FORMAT_STRIDE + sequence);
    }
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
    pack_blocks(text_html::html_to_blocks(markup), size)
}

/// Chunk plain text (the normalized book description): one block per line, then the same packing/900-character rule.
pub fn chunk_plain_text(text: &str, size: usize) -> Vec<String> {
    let blocks = text
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|line| !line.is_empty());
    pack_blocks(blocks, size)
}

fn pack_blocks<I: IntoIterator<Item = String>>(blocks: I, size: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut buffer: Vec<String> = Vec::new();
    let mut length = 0usize;
    for block in blocks {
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

/// Chunk a book's searchable text according to its format: descriptions are plain text already.
pub fn chunks_for_format(book_format: &str, text: &str) -> Vec<String> {
    if is_description_format(book_format) {
        chunk_plain_text(text, CHUNK_CHARS)
    } else {
        chunk_text(text, CHUNK_CHARS)
    }
}

/// The independent video index: do not reuse `text_chunks` or its book-only id and count assumptions.
/// Book titles and authors for type-ahead suggestions.
pub const TITLE_TABLE: &str = "titles";
pub const VIDEO_TABLE: &str = "video_chunks";
pub const VIDEO_CHUNK_CHARS: usize = 900;
pub const VIDEO_STRIDE: i64 = 100_000;
pub const VIDEO_KIND_STRIDE: i64 = 50_000;
pub const VIDEO_TRANSCRIPT_STRIDE: i64 = 10_000;

/// Stable document id: `video_key * VIDEO_STRIDE + kind * VIDEO_KIND_STRIDE + sequence`.
/// Titles use kind 0; transcript paragraphs use kind 1 and store the start timestamp in `ts`.
pub fn video_chunk_id(video_key: i64, kind: i64, sequence: usize) -> Option<i64> {
    if video_key <= 0 || !(0..=1).contains(&kind) || sequence >= VIDEO_TRANSCRIPT_STRIDE as usize {
        return None;
    }
    video_key
        .checked_mul(VIDEO_STRIDE)?
        .checked_add(kind.checked_mul(VIDEO_KIND_STRIDE)?)?
        .checked_add(i64::try_from(sequence).ok()?)
}

/// Split a transcript paragraph into contiguous UTF-8 slices of at most `size` Unicode characters.
pub fn chunk_video_text(text: &str, size: usize) -> Vec<&str> {
    if text.is_empty() || size == 0 {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let mut start = 0;
    let mut length = 0;
    for (index, character) in text.char_indices() {
        length += 1;
        if length == size {
            let end = index + character.len_utf8();
            chunks.push(&text[start..end]);
            start = end;
            length = 0;
        }
    }
    if start < text.len() {
        chunks.push(&text[start..]);
    }
    chunks
}

#[cfg(test)]
mod video_tests {
    use super::*;

    #[test]
    fn video_ids_do_not_overlap_title_and_transcript_ranges() {
        assert_eq!(video_chunk_id(1, 0, 0), Some(100_000));
        assert_eq!(video_chunk_id(1, 1, 0), Some(150_000));
        assert_eq!(video_chunk_id(1, 1, 9999), Some(159_999));
        assert_eq!(video_chunk_id(0, 0, 0), None);
        assert_eq!(video_chunk_id(1, 1, 10_000), None);
    }

    #[test]
    fn video_text_chunks_preserve_unicode_and_content() {
        assert_eq!(chunk_video_text("é中a", 2), ["é中", "a"]);
        assert!(chunk_video_text("", 900).is_empty());
        assert!(chunk_video_text("x", 0).is_empty());
    }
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

    #[test]
    fn descriptions_have_their_own_id_space_and_plain_chunks() {
        assert_eq!(format_index("desc"), Some(2));
        assert!(is_description_format("DESC"));
        let low = chunk_id(1, "DESC", 0).unwrap();
        assert_eq!(
            id_range(1, Some("DESC")),
            Some((low, low + FORMAT_STRIDE - 1))
        );
        assert_eq!(chunk_id(1, "DESC", 3), Some(low + 3));
        // Never inside any reader book's contiguous EPUB/PDF range.
        assert!(low > chunk_id(1_000_000, "PDF", 0).unwrap());
        assert_eq!(
            chunk_plain_text("alpha\nbeta\n\ngamma", 5),
            vec!["alpha".to_owned(), "beta gamma".to_owned()]
        );
        assert!(chunk_plain_text("", CHUNK_CHARS).is_empty());
        assert_eq!(chunks_for_format("DESC", "satu dua"), vec!["satu dua"]);
        assert_eq!(chunks_for_format("EPUB", "<p>satu</p>"), vec!["satu"]);
    }
}
