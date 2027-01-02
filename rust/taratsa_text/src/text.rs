//! Reader HTML -> whitespace-normalised blocks -> sentences -> lower-cased word tokens, plus MTLD.
//!
//! Follows the regex pipeline of the original Python implementation (diffed against it over the whole cached corpus,
//! byte-identical `corpus.json`, `book_text.json`, `author_text.json`), plus one later fix: hyphenation breaks are
//! joined in `html_to_blocks` (`mengu- mumkan` -> `mengumumkan`). `cargo test` covers the pipeline.

use std::sync::LazyLock;

use regex::Regex;
use rustc_hash::FxHashSet;

use crate::constants::{MTLD_MIN_TOKENS, MTLD_THRESHOLD};
use crate::orthography::{self, Spelling};

/// A terminator that is followed by whitespace ends a sentence, unless the next character starts a new one.
static SENTENCE_END: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"[.!?…]+["”’')\]]*\s+"#).expect("sentence pattern"));
static LAST_WORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"([\p{L}\p{Nl}\p{No}]+)\.$").expect("last word pattern"));

/// Letters and other non-decimal numbers (Python's `[^\W\d_]`); hyphenated compounds stay one token.
pub static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[\p{L}\p{Nl}\p{No}]+(?:-[\p{L}\p{Nl}\p{No}]+)*").expect("token pattern")
});

/// Indonesian titles and abbreviations after which a full stop does not end the sentence.
pub static ABBREVIATIONS: LazyLock<FxHashSet<&'static str>> = LazyLock::new(|| {
    [
        "dr", "prof", "ir", "drs", "hj", "h", "no", "nr", "hlm", "dll", "dsb", "dst", "yg", "dgn",
        "tgl", "jl", "jln", "st", "mr", "mrs", "sdr", "kol", "jend", "mayjen", "letjen", "brigjen",
        "vs", "cf", "ed", "vol", "ibid", "op", "cit", "bpk", "ibu", "tn", "ny", "mgr", "kh", "ps",
        "pdt", "rev", "sen", "gen", "kapt", "lt", "mm", "cm", "km", "kg", "rp",
    ]
    .into_iter()
    .collect()
});

/// A document split into sentences of lower-cased word tokens, plus the block and character counts.
pub struct Tokenized {
    pub sentences: Vec<Vec<String>>,
    pub paragraphs: u64,
    pub characters: u64,
    /// Detected old spelling, `None` when the document is too short to decide.
    pub spelling: Option<Spelling>,
}

/// Reader HTML to text blocks: the splitter lives in `text_html` so the full-text index cuts documents the same way.
pub use text_html::html_to_blocks;

/// Python's `str.isdigit`: a decimal digit, or a numeric character that counts as a digit (superscripts, circled).
fn is_sentence_digit(c: char) -> bool {
    c.is_numeric()
}

/// Heuristic sentence splitter: a terminator followed by a capital, digit or opening quote ends a sentence.
pub fn split_sentences(block: &str) -> Vec<String> {
    let mut sentences = Vec::new();
    let mut start = 0;
    for found in SENTENCE_END.find_iter(block) {
        let end = found.end();
        let following = block[end..].chars().next();
        let starts_new = match following {
            None => true,
            Some(c) => c.is_uppercase() || is_sentence_digit(c) || "\"“‘'([".contains(c),
        };
        if !starts_new {
            continue;
        }
        if found.as_str().starts_with('.')
            && let Some(captures) = LAST_WORD.captures(&block[start..found.start() + 1])
            && let Some(word) = captures.get(1)
        {
            let text = word.as_str();
            if text.chars().count() == 1 || ABBREVIATIONS.contains(text.to_lowercase().as_str()) {
                continue;
            }
        }
        sentences.push(block[start..end].trim().to_string());
        start = end;
    }
    let tail = block[start..].trim();
    if !tail.is_empty() {
        sentences.push(tail.to_string());
    }
    sentences
}

/// The words of `text` that `TOKEN` finds, lower-cased; used for an author's own name.
pub fn lower_tokens(text: &str) -> Vec<String> {
    TOKEN
        .find_iter(&text.to_lowercase())
        .map(|found| found.as_str().to_string())
        .collect()
}

/// Unicode default case folding, with a byte-wise fast path: for an ASCII token it is exactly ASCII lower-casing,
/// and ASCII is most of the corpus.
fn fold(token: &str) -> String {
    if token.is_ascii() {
        token.to_ascii_lowercase()
    } else {
        caseless::default_case_fold_str(token)
    }
}

pub fn tokenize(markup: &str) -> Tokenized {
    let mut sentences = Vec::new();
    let mut paragraphs = 0;
    let mut characters = 0;
    let mut token_count = 0usize;
    let mut dj_tj = 0usize;
    let mut oe = 0usize;
    for block in html_to_blocks(markup) {
        let mut block_has_words = false;
        characters += block.chars().count() as u64;
        for sentence in split_sentences(&block) {
            let tokens: Vec<String> = TOKEN
                .find_iter(&sentence)
                .map(|found| {
                    let raw = found.as_str();
                    token_count += 1;
                    let (has_dj_tj, has_oe) = orthography::markers(raw);
                    dj_tj += usize::from(has_dj_tj);
                    oe += usize::from(has_oe);
                    fold(raw)
                })
                .collect();
            if !tokens.is_empty() {
                sentences.push(tokens);
                block_has_words = true;
            }
        }
        paragraphs += u64::from(block_has_words);
    }
    Tokenized {
        sentences,
        paragraphs,
        characters,
        spelling: orthography::from_counts(token_count, dj_tj, oe),
    }
}

fn mtld_pass(tokens: &[u32]) -> f64 {
    let mut factors = 0.0;
    let mut types: FxHashSet<u32> = FxHashSet::default();
    let mut count = 0;
    for &token in tokens {
        count += 1;
        types.insert(token);
        if types.len() as f64 / count as f64 <= MTLD_THRESHOLD {
            factors += 1.0;
            types.clear();
            count = 0;
        }
    }
    if count > 0 {
        factors += (1.0 - types.len() as f64 / count as f64) / (1.0 - MTLD_THRESHOLD);
    }
    if factors > 0.0 {
        tokens.len() as f64 / factors
    } else {
        0.0
    }
}

/// Measure of Textual Lexical Diversity: mean of the forward and backward pass, None when undefined.
pub fn mtld(tokens: &[u32]) -> Option<f64> {
    if tokens.len() < MTLD_MIN_TOKENS {
        return None;
    }
    let forward = mtld_pass(tokens);
    let backward = mtld_pass(&tokens.iter().rev().copied().collect::<Vec<_>>());
    if forward == 0.0 || backward == 0.0 {
        return None;
    }
    Some((forward + backward) / 2.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_split_on_paragraphs_and_keep_table_rows() {
        let blocks = html_to_blocks(
            "<p>Satu.</p><table><tr><td>a</td><td>b</td></tr></table><p>Dua &amp; tiga.</p>",
        );
        assert_eq!(blocks, vec!["Satu.", "a b", "Dua & tiga."]);
    }

    #[test]
    fn hyphenation_breaks_are_joined_and_reduplication_kept() {
        // Joining without the hyphen scored best on HistoriKorpus (WER 34.51% vs 36.54% keeping it); the cost is that a
        // real compound split at a line end (`sosial-` + `ekonomi`) loses its hyphen.
        let blocks = html_to_blocks(
            "<p>Nasio-\nnal dan mengu- mumkan, sosial-\nekonomi, kata- kata, sekunder - pertanian, 1945- 1950.</p>",
        );
        assert_eq!(
            blocks,
            vec![
                "Nasional dan mengumumkan, sosialekonomi, kata- kata, sekunder - pertanian, 1945- 1950."
            ]
        );
    }

    #[test]
    fn script_and_style_content_is_dropped() {
        assert_eq!(
            html_to_blocks("<style>p{}</style><p>ok</p><script>x</script>"),
            vec!["ok"]
        );
    }

    #[test]
    fn sentences_do_not_break_on_abbreviations_or_digits() {
        assert_eq!(
            split_sentences("Lihat hlm. 12 di sana. Lalu pergi."),
            vec!["Lihat hlm. 12 di sana.", "Lalu pergi."]
        );
    }

    #[test]
    fn tokens_keep_hyphenated_compounds_and_case_fold() {
        let document = tokenize("<p>Sosio-Ekonomi dan SUMBER.</p>");
        assert_eq!(
            document.sentences,
            vec![vec!["sosio-ekonomi", "dan", "sumber"]]
        );
    }

    #[test]
    fn python_round_half_to_even_is_kept() {
        assert_eq!(crate::corpus::round2(0.125), 0.12);
        assert_eq!(crate::corpus::round2(0.375), 0.38);
    }

    #[test]
    fn tokenize_detects_spelling_only_from_enough_raw_tokens() {
        let short = tokenize("<p>djalan tjerita oentoek</p>");
        assert_eq!(short.spelling, None);
        let modern = tokenize(&format!("<p>{}</p>", "kata ".repeat(300)));
        assert_eq!(modern.spelling, Some(Spelling::Modern));
        let van = tokenize(&format!(
            "<p>{} djalan tjerita {}</p>",
            "kata ".repeat(300),
            "oentoek ".repeat(5)
        ));
        assert_eq!(van.spelling, Some(Spelling::VanOphuijsen));
        let soewandi = tokenize(&format!("<p>{} djalan tjerita</p>", "kata ".repeat(300)));
        assert_eq!(soewandi.spelling, Some(Spelling::Soewandi));
    }
}
