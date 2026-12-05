//! HTML to text blocks: the splitter shared by the corpus statistics (`taratsa_text`) and the full-text index
//! (`taratsa_backend`). Both must cut a document the same way - the index is built from these blocks, so a change here
//! needs a corpus rebuild AND a full-text reindex - which is why it lives in one crate instead of being copied.
//!
//! Active content (`<script>`, `<style>`) is dropped, block-level tags end a block, an attached hyphen joins a word
//! broken across a line, and whitespace collapses. Measured on HistoriKorpus (5,383 paired OCR/ground-truth newspaper
//! excerpts, CC BY 4.0) the hyphen join cuts WER 35.06% -> 30.22% and CER 9.01% -> 8.64%, against keeping the hyphen.

use std::sync::LazyLock;

use regex::Regex;

/// Opening `<script>`/`<style>` tags; the matching closer is found per tag (see `drop_active_content`).
static OPEN_TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)<(script|style)\b").expect("script/style open pattern"));
static CLOSE_SCRIPT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)</script>").expect("script close"));
static CLOSE_STYLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)</style>").expect("style close"));

/// Ends of the blocks a reader HTML document is split into; a table row stays one block.
static BLOCK_END: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)</(?:p|h[1-6]|li|tr|blockquote|figcaption|caption|dt|dd|pre)\s*>|<br\s*/?>\s*<br\s*/?>|<hr\s*/?>")
        .expect("block pattern")
});
static LINE_BREAK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)<br\s*/?>").expect("line break"));
static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]+>").expect("tag pattern"));
static SPACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").expect("space pattern"));

/// Hyphenation breaks: a hyphen attached to the word it breaks, then a line end or (as TurboOCR emits it) a space and a
/// lowercase continuation (`mengu- mumkan`). Joined without the hyphen; a repeat (`kata- kata`) stays reduplication, and
/// a spaced dash (`sekunder - pertanian`) is not a break because the hyphen is unattached.
static HYPHEN_BREAK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(\p{L}+)-[ \t\r\n]+(\p{Ll}\p{L}*)").expect("hyphen break pattern")
});

/// Remove `<script>`/`<style>` elements with their content, replacing each with one space.
///
/// Equivalent to the Python ``<(script|style)\b.*?</\1>`` substitution without backtracking: the first opening tag
/// is matched with the first closer of the same name (a stray ``</style>`` never closes a ``<script>``).
fn drop_active_content(markup: &str) -> std::borrow::Cow<'_, str> {
    let mut output = String::new();
    let mut copied_to = 0;
    let mut search_from = 0;
    while let Some(open) = OPEN_TAG.captures_at(markup, search_from) {
        let tag = open.get(0).expect("whole match");
        let name = open.get(1).expect("tag name").as_str();
        let closer = if name.eq_ignore_ascii_case("script") {
            &*CLOSE_SCRIPT
        } else {
            &*CLOSE_STYLE
        };
        match closer.find_at(markup, tag.end()) {
            Some(close) => {
                output.push_str(&markup[copied_to..tag.start()]);
                output.push(' ');
                copied_to = close.end();
                search_from = close.end();
            }
            None => search_from = tag.end(),
        }
    }
    if copied_to == 0 {
        return std::borrow::Cow::Borrowed(markup);
    }
    output.push_str(&markup[copied_to..]);
    std::borrow::Cow::Owned(output)
}

/// Split reader HTML into whitespace-normalised text blocks (paragraphs, headings, list items, rows).
pub fn html_to_blocks(markup: &str) -> Vec<String> {
    let dropped = drop_active_content(markup);
    let mut blocks = Vec::new();
    for piece in BLOCK_END.split(&dropped) {
        let line = LINE_BREAK.replace_all(piece, " ");
        let stripped = TAG.replace_all(&line, " ");
        // Soft hyphens (U+00AD, also `&shy;`) are invisible hyphenation hints some EPUBs put inside every word; left in,
        // `Kar\u{ad}tini` is two tokens and one unsearchable word.
        let decoded = html_escape::decode_html_entities(&stripped).replace('\u{ad}', "");
        let joined = HYPHEN_BREAK.replace_all(&decoded, |caps: &regex::Captures<'_>| {
            let (left, right) = (&caps[1], &caps[2]);
            if left.eq_ignore_ascii_case(right) {
                caps[0].to_string()
            } else {
                format!("{left}{right}")
            }
        });
        let collapsed = SPACE.replace_all(&joined, " ");
        let text = collapsed.trim();
        if !text.is_empty() {
            blocks.push(text.to_string());
        }
    }
    blocks
}

#[cfg(test)]
mod tests {
    use super::html_to_blocks;

    #[test]
    fn blocks_split_on_readers_paragraphs_and_keep_inline_markup_as_text() {
        let blocks = html_to_blocks("<p>Satu <b>dua</b></p><p>Tiga</p><li>Empat</li>");
        assert_eq!(blocks, ["Satu dua", "Tiga", "Empat"]);
    }

    #[test]
    fn a_script_and_a_style_element_disappear_with_their_content() {
        let blocks = html_to_blocks("<style>p{}</style><p>a</p><script>x<y</script><p>b</p>");
        assert_eq!(blocks, ["a", "b"]);
    }

    #[test]
    fn an_attached_hyphen_rejoins_a_broken_word_but_a_repeat_stays() {
        assert_eq!(html_to_blocks("<p>Nasio-\nnal</p>"), ["Nasional"]);
        assert_eq!(html_to_blocks("<p>mengu- mumkan</p>"), ["mengumumkan"]);
        assert_eq!(html_to_blocks("<p>kata- kata</p>"), ["kata- kata"]);
        assert_eq!(
            html_to_blocks("<p>sekunder - pertanian</p>"),
            ["sekunder - pertanian"]
        );
        assert_eq!(html_to_blocks("<p>1990- an</p>"), ["1990- an"]);
    }

    #[test]
    fn soft_hyphens_vanish_so_a_hyphenated_epub_keeps_whole_words() {
        assert_eq!(
            html_to_blocks("<p>Kar\u{ad}tini seba&shy;gai Pra\u{ad}mo\u{ad}edya</p>"),
            ["Kartini sebagai Pramoedya"]
        );
    }

    #[test]
    fn entities_are_decoded_and_whitespace_collapses() {
        assert_eq!(
            html_to_blocks("<p>a &amp; b&nbsp;&nbsp; c</p>"),
            ["a & b c"]
        );
        assert!(html_to_blocks("<p>   </p>").is_empty());
    }
}
