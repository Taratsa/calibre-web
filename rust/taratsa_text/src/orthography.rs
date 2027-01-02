//! Old-spelling Indonesian normalisation (Van Ophuijsen 1901-1947, Soewandi 1947-1972) to modern spelling.
//!
//! The rules were derived on the DOIL corpus (`doi:10.5334/johd.564`, CC BY 4.0): half of its 44 pre-1972 works were
//! used to pick the rules, the other half to test them. Measured (rules, with an earlier detector) exact match against DOIL's human `standardized_eyd`
//! column: held-out works 72.1% -> 98.0%, all 58 works with the per-document detector 78.7% -> 98.0% (modern works
//! stay at 98.7%). Remaining errors are almost all `j` -> `y` on words where `j` is right (`saja`, `menjadi`, `wajan`).
//!
//! Rule order matters: `dj` must be replaced before a bare `j` becomes `y`.
//!
//! Detection: `dj`/`tj` words mean the text predates 1972. Van Ophuijsen also wrote `oe`; Soewandi (1947) had already
//! replaced it with `u`. Only lowercase words count, because names keep old spelling in modern text (`Soeharto`,
//! `Djakarta`). `oe` without `dj`/`tj` is not old spelling.

use crate::text::TOKEN;

/// Tokens per document under which the spelling detector is not applied (a leaflet cannot decide the question).
const DETECT_MIN_TOKENS: usize = 300;
/// Lowercase `dj`/`tj` words in at least this share of the tokens: old spelling, bare `j` included.
const DJ_TJ_SHARE: f64 = 0.004;
/// Lowercase `oe` words in at least this share of old-spelling text: Van Ophuijsen, else Soewandi.
const OE_SHARE: f64 = 0.01;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Spelling {
    Modern,
    /// `dj tj nj sj ch j`: `u` is already written, so `oe` (names) is kept.
    Soewandi,
    /// `dj tj nj sj ch oe j`: the full rule set.
    VanOphuijsen,
}

impl Spelling {
    /// The spelling key stored in the book profile.
    pub(crate) fn key(self) -> &'static str {
        match self {
            Spelling::Modern => "modern",
            Spelling::Soewandi => "soewandi",
            Spelling::VanOphuijsen => "van_ophuijsen",
        }
    }
}

/// Whether a raw token counts as evidence of old spelling: (`dj`/`tj`, `oe`). Capitalised words never do.
pub(crate) fn markers(token: &str) -> (bool, bool) {
    if !token.starts_with(char::is_lowercase) {
        return (false, false);
    }
    (
        token.contains("dj") || token.contains("tj"),
        token.contains("oe"),
    )
}

/// Shared thresholds: enough tokens, then `dj`/`tj` share for old spelling, then `oe` share to tell Van Ophuijsen
/// from Soewandi. `None` below `DETECT_MIN_TOKENS`, where a document cannot decide the question.
pub(crate) fn from_counts(tokens: usize, dj_tj: usize, oe: usize) -> Option<Spelling> {
    if tokens < DETECT_MIN_TOKENS {
        return None;
    }
    let share = |hits: usize| hits as f64 / tokens as f64;
    if share(dj_tj) < DJ_TJ_SHARE {
        Some(Spelling::Modern)
    } else if share(oe) >= OE_SHARE {
        Some(Spelling::VanOphuijsen)
    } else {
        Some(Spelling::Soewandi)
    }
}

/// The spelling system a document is written in.
pub fn detect(text: &str) -> Spelling {
    let (mut tokens, mut dj_tj, mut oe) = (0, 0, 0);
    for found in TOKEN.find_iter(text) {
        let (has_dj_tj, has_oe) = markers(found.as_str());
        tokens += 1;
        dj_tj += usize::from(has_dj_tj);
        oe += usize::from(has_oe);
    }
    from_counts(tokens, dj_tj, oe).unwrap_or(Spelling::Modern)
}

/// Rewrite one token to modern spelling. Tokens without old-spelling letters come back unchanged.
pub fn normalize(word: &str, spelling: Spelling) -> String {
    if spelling == Spelling::Modern {
        return word.to_string();
    }
    let mut out = String::with_capacity(word.len() + 1);
    let mut rest = word;
    while let Some(c) = rest.chars().next() {
        let lower: String = rest.chars().take(2).collect::<String>().to_lowercase();
        let upper = c.is_uppercase();
        let push = |text: &str, out: &mut String| {
            for (index, ch) in text.chars().enumerate() {
                if index == 0 && upper {
                    out.extend(ch.to_uppercase());
                } else {
                    out.push(ch);
                }
            }
        };
        let matched = match lower.as_str() {
            "dj" => Some(("j", 2)),
            "tj" => Some(("c", 2)),
            "nj" => Some(("ny", 2)),
            "sj" => Some(("sy", 2)),
            "ch" => Some(("kh", 2)),
            "oe" if spelling == Spelling::VanOphuijsen => Some(("u", 2)),
            _ => None,
        };
        match matched {
            Some((replacement, skip)) => {
                push(replacement, &mut out);
                rest = &rest[skip..];
            }
            None => {
                let text = if c == 'j' || c == 'J' {
                    "y"
                } else {
                    &rest[..c.len_utf8()]
                };
                push(text, &mut out);
                rest = &rest[c.len_utf8()..];
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn van_ophuijsen_tokens_are_rewritten() {
        let cases = [
            ("djalan", "jalan"),
            ("tjerita", "cerita"),
            ("njanji", "nyanyi"),
            ("sjarat", "syarat"),
            ("chabar", "khabar"),
            ("oentoek", "untuk"),
            ("jang", "yang"),
            ("Djakarta", "Jakarta"),
            ("pertjaja", "percaya"),
        ];
        for (old, modern) in cases {
            assert_eq!(normalize(old, Spelling::VanOphuijsen), modern, "{old}");
        }
    }

    #[test]
    fn soewandi_rewrites_letters_but_keeps_oe_names() {
        assert_eq!(normalize("djalan", Spelling::Soewandi), "jalan");
        assert_eq!(normalize("jang", Spelling::Soewandi), "yang");
        assert_eq!(normalize("Soeharto", Spelling::Soewandi), "Soeharto");
    }

    #[test]
    fn modern_text_is_left_alone() {
        for word in ["jalan", "cerita", "yang", "saja", "menjadi"] {
            assert_eq!(normalize(word, Spelling::Modern), word);
        }
    }

    #[test]
    fn counts_below_the_token_floor_are_unknown_and_states_use_the_thresholds() {
        assert_eq!(from_counts(299, 2, 499), None);
        assert_eq!(from_counts(300, 1, 0), Some(Spelling::Modern));
        assert_eq!(from_counts(300, 2, 0), Some(Spelling::Soewandi));
        assert_eq!(from_counts(500, 2, 4), Some(Spelling::Soewandi));
        assert_eq!(from_counts(500, 2, 5), Some(Spelling::VanOphuijsen));
        assert_eq!(from_counts(500, 0, 50), Some(Spelling::Modern));
        assert_eq!(Spelling::Modern.key(), "modern");
        assert_eq!(Spelling::Soewandi.key(), "soewandi");
        assert_eq!(Spelling::VanOphuijsen.key(), "van_ophuijsen");
    }

    #[test]
    fn a_short_document_is_unknown_but_detect_still_calls_it_modern() {
        let short = "djalan tjerita oentoek jang";
        assert_eq!(detect(short), Spelling::Modern);
        let text = format!("{} {short}", "kata ".repeat(300));
        assert_eq!(detect(&text), Spelling::Soewandi);
    }

    #[test]
    fn oe_separates_van_ophuijsen_from_soewandi_and_names_do_not_count() {
        let filler = "kata ".repeat(300);
        let van = format!("{filler} djalan tjerita {}", "oentoek ".repeat(5));
        assert_eq!(detect(&van), Spelling::VanOphuijsen);
        let soewandi = format!("{filler} djalan tjerita Soeharto Soekarno Soemarsono Moerdani");
        assert_eq!(detect(&soewandi), Spelling::Soewandi);
        let modern = format!("{filler} {}", "Soeharto Djakarta Tjipto ".repeat(20));
        assert_eq!(detect(&modern), Spelling::Modern);
    }
}
