//! Book descriptions are plain text.
//!
//! Calibre stores descriptions as HTML fragments in `comments.text`; pasted content often has inline styles and empty
//! `&nbsp;` paragraphs. Reuse the backend's HTML5 sanitizer, allowing only tags that contribute readable structure,
//! then turn that fragment into text with paragraph and list breaks preserved.

use crate::filename::strip_whitespaces;
use ammonia::Builder;
use regex::Regex;
use std::collections::HashSet;
use std::sync::LazyLock;

fn pattern(source: &str) -> Regex {
    Regex::new(source).expect("description pattern")
}

static LI_OPEN: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)<li\b[^>]*>"));
static BREAK: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)<br\s*/?>|</(?:div|tr|dd|dt)\s*>"));
static PARAGRAPH_END: LazyLock<Regex> = LazyLock::new(|| {
    pattern(r"(?i)</(?:p|blockquote|h[1-6]|table|pre|section|article)\s*>|<hr\s*/?>")
});
static TAG: LazyLock<Regex> = LazyLock::new(|| pattern(r"<[^>]+>"));

fn plain_builder() -> Builder<'static> {
    let tags: HashSet<&'static str> = [
        "article",
        "blockquote",
        "br",
        "dd",
        "div",
        "dl",
        "dt",
        "figcaption",
        "figure",
        "h1",
        "h2",
        "h3",
        "h4",
        "h5",
        "h6",
        "hr",
        "li",
        "ol",
        "p",
        "pre",
        "section",
        "table",
        "tbody",
        "td",
        "th",
        "thead",
        "tr",
        "ul",
    ]
    .into_iter()
    .collect();
    let mut builder = Builder::empty();
    builder
        .tags(tags)
        .clean_content_tags(["script", "style"].into_iter().collect());
    builder
}

/// Whether the value contains a start tag or comment rather than ordinary angle-bracket text.
pub fn has_markup(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut start = 0;
    while start < bytes.len() {
        let Some(relative) = text[start..].find('<') else {
            return false;
        };
        start += relative;
        if text[start..].starts_with("<!--") {
            return true;
        }
        let mut name = start + 1;
        if bytes.get(name) == Some(&b'/') {
            name += 1;
        }
        if bytes.get(name).is_some_and(u8::is_ascii_alphabetic) {
            return true;
        }
        start += 1;
    }
    false
}

/// Convert an HTML fragment to readable text, preserving paragraphs, line breaks, and list items.
pub fn to_plain(input: &str) -> String {
    if !has_markup(input) {
        return tidy(&input.replace("\r\n", "\n").replace('\r', "\n"));
    }
    let normalized = input
        .chars()
        .filter(|&c| !matches!(c as u32, 0..=8 | 11..=12 | 14..=31 | 127))
        .collect::<String>()
        .replace("\r\n", "\n")
        .replace(['\r', '\n'], " ");
    let safe = plain_builder().clean(&normalized).to_string();
    let safe = LI_OPEN.replace_all(&safe, "\n- ");
    let safe = BREAK.replace_all(&safe, "\n");
    let safe = PARAGRAPH_END.replace_all(&safe, "\n\n");
    let text = TAG.replace_all(&safe, "");
    let decoded = html_escape::decode_html_entities(&text);
    tidy(&decoded)
}

/// What a save stores: HTML is converted to text; plain text keeps literal entities as typed.
pub fn normalize(posted: &str) -> String {
    if has_markup(posted) {
        to_plain(posted)
    } else {
        tidy(&posted.replace("\r\n", "\n").replace('\r', "\n"))
    }
}

fn tidy(text: &str) -> String {
    let mut lines = Vec::new();
    for line in text.split('\n') {
        let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
        let line = strip_whitespaces(&line);
        if line.is_empty() && lines.last().is_none_or(String::is_empty) {
            continue;
        }
        lines.push(line.to_owned());
    }
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::{has_markup, normalize, to_plain};

    #[test]
    fn pasted_spans_with_inline_styles_and_empty_nbsp_paragraphs_are_just_text() {
        let stored = "<p><span style=\"color: rgba(0, 0, 0, 0.92); font-family: -apple-system, 'system-ui', 'Segoe UI'; white-space: pre-line; background-color: #ffffff;\">Digitalisasi oleh Kolektif Taratsa. </span></p><p><span style=\"color: rgba(0, 0, 0, 0.92);\">&nbsp;</span></p>";
        assert_eq!(to_plain(stored), "Digitalisasi oleh Kolektif Taratsa.");
    }

    #[test]
    fn paragraphs_breaks_and_lists_remain_readable() {
        assert_eq!(
            to_plain("<p>Satu</p><p>Dua<br>tiga</p>"),
            "Satu\n\nDua\ntiga"
        );
        assert_eq!(to_plain("<div>a</div><div>b</div>"), "a\nb");
        assert_eq!(to_plain("<ul><li>x</li><li>y</li></ul>"), "- x\n- y");
    }

    #[test]
    fn html_entities_decode_and_nonbreaking_spaces_collapse() {
        assert_eq!(
            to_plain("<p>Tom &amp; Jerry&nbsp;&nbsp;pergi &eacute;&#233;</p>"),
            "Tom & Jerry pergi éé"
        );
    }

    #[test]
    fn unsafe_content_and_comments_are_removed_by_the_html5_sanitizer() {
        assert_eq!(
            to_plain("<p>a<script>alert(1)</script>b<style>p{}</style><!-- x -->c</p>"),
            "abc"
        );
        assert_eq!(to_plain("<script>hidden"), "");
    }

    #[test]
    fn line_breaks_inside_paragraphs_are_spaces() {
        assert_eq!(to_plain("<p>satu\ndua</p>"), "satu dua");
    }

    #[test]
    fn comparisons_and_literal_entities_in_plain_text_are_preserved() {
        assert!(!has_markup("5 < 6 > 4 dan a<3"));
        assert_eq!(normalize("5 < 6 > 4"), "5 < 6 > 4");
        assert_eq!(normalize("Tom &amp; Jerry"), "Tom &amp; Jerry");
        assert!(has_markup("a <b>bold</b>"));
    }

    #[test]
    fn normalizing_twice_changes_nothing() {
        for input in [
            "<p>Satu</p><p>Dua &amp; tiga</p>",
            "a\n\n\n\nb",
            "x &amp; y",
            "<b>x</b>",
        ] {
            let once = normalize(input);
            assert_eq!(normalize(&once), once, "{input:?}");
        }
    }

    #[test]
    fn nothing_but_markup_is_empty() {
        assert_eq!(to_plain("<p><span>&nbsp;</span></p>"), "");
        assert_eq!(normalize("   \r\n  "), "");
    }
}
