//! Stopword lists for the corpus word cloud and n-gram tables, embedded from this directory.

use std::collections::HashSet;
use std::sync::LazyLock;

use serde_json::Value;

use crate::corpus::LanguageWords;

static STOPWORDS: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("text_analysis_stopwords.json"))
        .expect("text_analysis_stopwords.json is valid JSON")
});

/// Function words the word cloud and the n-gram tables leave out: Indonesian, English, Dutch and the extra list.
/// Malay is deliberately absent: it would also remove content words such as "orang", "rakyat" or "negara".
pub fn stopwords() -> HashSet<String> {
    ["id", "en", "nl", "extra"]
        .into_iter()
        .flat_map(|language| {
            STOPWORDS[language]
                .as_array()
                .expect("stopword list")
                .iter()
                .map(|word| word.as_str().expect("stopword").to_owned())
        })
        .collect()
}

/// Indonesian and English function words, used to decide the language of a book Calibre left untagged.
pub fn language_words() -> LanguageWords {
    LanguageWords::from_stopword_json(&STOPWORDS).expect("stopword file has id and en lists")
}

