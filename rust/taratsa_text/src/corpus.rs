//! Corpus statistics over the reader HTML of many books: word and document frequencies, n-gram tables, per-book
//! profiles (top and distinctive words, key phrases, similar books), per-author clouds, and the corpus overview.

use std::cmp::Ordering;
use std::sync::LazyLock;

use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::constants::*;
use crate::orthography::Spelling;
use crate::sentiment;
use crate::text::{Tokenized, lower_tokens, mtld, tokenize};
use crate::value::{Map, Value, list};

/// One document of an `add_many` batch.
pub struct BatchDocument {
    pub markup: String,
    pub book_format: String,
    pub book_id: Option<i64>,
    pub authors: Vec<(i64, String)>,
    pub languages: Vec<String>,
    pub year: Option<i32>,
}

/// One already-tokenized document of an `add_many_tokenized` or `add_trends_tokenized` batch.
pub struct TokenizedDocument {
    pub tokenized: Tokenized,
    pub book_format: String,
    pub book_id: Option<i64>,
    pub authors: Vec<(i64, String)>,
    pub languages: Vec<String>,
    pub year: Option<i32>,
}

/// Publication-decade buckets for word trends, ascending: pre-1900 then 1900..2020 in ten-year steps.
const TREND_BUCKET_COUNT: usize = 14;
const TREND_KEYS: [&str; TREND_BUCKET_COUNT] = [
    "pre1900", "1900", "1910", "1920", "1930", "1940", "1950", "1960", "1970", "1980", "1990",
    "2000", "2010", "2020",
];

fn trend_bucket(year: i32) -> Option<usize> {
    if !(TREND_YEAR_MIN..=TREND_YEAR_MAX).contains(&year) {
        return None;
    }
    if year < 1900 {
        Some(0)
    } else {
        Some(1 + ((year - 1900) / 10) as usize)
    }
}

struct TrendBucket {
    books: u64,
    tokens: u64,
    candidate_tokens: Vec<u64>,
    candidate_books: Vec<u32>,
}

struct Trends {
    candidates: Vec<u32>,
    lookup: FxHashMap<Box<str>, usize>,
    buckets: Vec<TrendBucket>,
    overall_candidate_tokens: Vec<u64>,
}

struct Word {
    text: Box<str>,
    chars: u32,
    is_stop: bool,
    sentiment: sentiment::Word,
}

/// An n-gram of interned word ids: bigrams keep `len == 2`, trigrams `len == 3`.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Gram {
    ids: [u32; 3],
    len: u8,
}

impl Gram {
    fn bi(a: u32, b: u32) -> Self {
        Self {
            ids: [a, b, 0],
            len: 2,
        }
    }

    fn tri(a: u32, b: u32, c: u32) -> Self {
        Self {
            ids: [a, b, c],
            len: 3,
        }
    }

    fn slice(&self) -> &[u32] {
        &self.ids[..self.len as usize]
    }
}

/// Counts keyed by gram, keeping each gram's first-seen sequence number for `Counter.most_common` tie order.
struct GramTable {
    counts: FxHashMap<Gram, (u32, u64)>,
    next_sequence: u64,
    limit: usize,
}

impl GramTable {
    fn new() -> Self {
        Self {
            counts: FxHashMap::default(),
            next_sequence: 0,
            limit: MAX_NGRAM_ENTRIES,
        }
    }

    fn bump(&mut self, gram: Gram) {
        let sequence = &mut self.next_sequence;
        let entry = self.counts.entry(gram).or_insert_with(|| {
            let assigned = *sequence;
            *sequence += 1;
            (0, assigned)
        });
        entry.0 += 1;
    }

    fn len(&self) -> usize {
        self.counts.len()
    }

    fn drop_singletons(&mut self) {
        self.counts.retain(|_, (count, _)| *count > 1);
        self.limit = MAX_NGRAM_ENTRIES.max(2 * self.counts.len());
    }

    /// The most common grams, ties by first appearance (Python's `Counter.most_common`).
    fn most_common(&self, take: usize) -> Vec<(Gram, u32)> {
        let mut entries: Vec<(Gram, u32, u64)> = self
            .counts
            .iter()
            .map(|(&gram, &(count, sequence))| (gram, count, sequence))
            .collect();
        entries.sort_by(|a, b| b.1.cmp(&a.1).then(a.2.cmp(&b.2)));
        entries.truncate(take);
        entries
            .into_iter()
            .map(|(gram, count, _)| (gram, count))
            .collect()
    }
}

struct BookCounts {
    words: u64,
    candidates: Vec<(u32, u32)>,
    phrases: Vec<(Gram, u32)>,
    authors: Vec<i64>,
    /// Reliable publication year, when known.
    year: Option<i32>,
    /// Old-spelling key, only for explicitly Indonesian/Malay books.
    spelling: Option<&'static str>,
    /// (positive, negative) weighted hits, None when the book is not in a scored language or has too few hits.
    sentiment: Option<SentimentScore>,
}

/// An aggregate tone score plus one value per book section (None when the section had too few hits).
struct SentimentScore {
    positive: u64,
    negative: u64,
    trend: Vec<Option<f64>>,
    /// Emotion counts, most frequent first; empty when the book has too few emotion words.
    emotions: Vec<(&'static str, u64)>,
}

/// Polarity configuration parsed from `sentiment_lexicon.json`.
pub struct SentimentConfig {
    pub positive: Vec<String>,
    pub negative: Vec<String>,
    pub negators: Vec<String>,
    pub boosters: Vec<String>,
    pub contrasts: Vec<String>,
    /// Words that open a neutral "one of" phrase ("salah" in "salah satu").
    pub partitive_heads: Vec<String>,
    /// Words that complete it ("satu", "seorang").
    pub partitive_tails: Vec<String>,
    /// Emotion name -> words; names outside `sentiment::EMOTIONS` are ignored.
    pub emotions: std::collections::HashMap<String, Vec<String>>,
}

impl SentimentConfig {
    /// Parse `sentiment_lexicon.json` (keys starting with `_` are notes and ignored).
    pub fn from_json(value: &serde_json::Value) -> Result<Self, String> {
        let list = |key: &str| string_list(value, key);
        let mut emotions = std::collections::HashMap::new();
        if let Some(map) = value.get("emotions").and_then(serde_json::Value::as_object) {
            for name in map.keys() {
                emotions.insert(name.clone(), string_list(&value["emotions"], name)?);
            }
        }
        Ok(Self {
            positive: list("positive")?,
            negative: list("negative")?,
            negators: list("negators")?,
            boosters: list("boosters")?,
            contrasts: list("contrasts")?,
            partitive_heads: list("partitive_heads")?,
            partitive_tails: list("partitive_tails")?,
            emotions,
        })
    }
}

fn string_list(value: &serde_json::Value, key: &str) -> Result<Vec<String>, String> {
    value
        .get(key)
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| format!("`{key}` is missing or not a list"))?
        .iter()
        .map(|item| {
            item.as_str()
                .map(str::to_owned)
                .ok_or_else(|| format!("`{key}` holds a non-string"))
        })
        .collect()
}

/// Per-language function words, used to guess the language of an untagged book (Calibre often has no `ind` tag).
#[derive(Clone)]
pub struct LanguageWords {
    pub ind: Vec<String>,
    pub eng: Vec<String>,
}

impl LanguageWords {
    /// The `id` and `en` lists of `text_analysis_stopwords.json`.
    pub fn from_stopword_json(value: &serde_json::Value) -> Result<Self, String> {
        Ok(Self {
            ind: string_list(value, "id")?,
            eng: string_list(value, "en")?,
        })
    }

    pub(crate) fn indonesian(&self) -> &[String] {
        &self.ind
    }

    pub(crate) fn english(&self) -> &[String] {
        &self.eng
    }
}

struct SentimentSets {
    positive: FxHashSet<Box<str>>,
    negative: FxHashSet<Box<str>>,
    negators: FxHashSet<Box<str>>,
    boosters: FxHashSet<Box<str>>,
    contrasts: FxHashSet<Box<str>>,
    partitive_heads: FxHashSet<Box<str>>,
    partitive_tails: FxHashSet<Box<str>>,
    indonesian: FxHashSet<Box<str>>,
    english: FxHashSet<Box<str>>,
    /// In `sentiment::EMOTIONS` order; bit `i` of a word's mask means it belongs to set `i`.
    emotions: Vec<FxHashSet<Box<str>>>,
}

impl SentimentSets {
    fn new(config: SentimentConfig, language: LanguageWords) -> Self {
        fn set(words: Vec<String>) -> FxHashSet<Box<str>> {
            words
                .into_iter()
                .map(|word| Box::<str>::from(word.to_lowercase()))
                .collect()
        }
        let mut emotions = std::collections::HashMap::new();
        for (name, words) in config.emotions {
            emotions.insert(name, set(words));
        }
        let emotions = sentiment::EMOTIONS
            .iter()
            .map(|name| emotions.remove(*name).unwrap_or_default())
            .collect();
        Self {
            positive: set(config.positive),
            negative: set(config.negative),
            negators: set(config.negators),
            boosters: set(config.boosters),
            contrasts: set(config.contrasts),
            partitive_heads: set(config.partitive_heads),
            partitive_tails: set(config.partitive_tails),
            indonesian: set(language.ind),
            english: set(language.eng),
            emotions,
        }
    }

    /// Whether a book should be scored: a Calibre tag decides when present; an untagged book counts as Indonesian when
    /// its function words are Indonesian (an English book with an Indonesian appendix must not get a tone score).
    fn score_language(&self, languages: &[String], tokens: &[u32], words: &[Word]) -> bool {
        let tagged = languages.iter().any(|code| code == "ind" || code == "msa");
        if !languages.is_empty() {
            return tagged;
        }
        let mut indonesian = 0u64;
        let mut english = 0u64;
        for &token in tokens {
            let text = &*words[token as usize].text;
            indonesian += u64::from(self.indonesian.contains(text));
            english += u64::from(self.english.contains(text));
        }
        indonesian > 0 && indonesian >= english
    }

    fn word(&self, word: &str) -> sentiment::Word {
        // A reduplicated plural ("kesulitan-kesulitan") is one occurrence of its base word.
        let base = reduplicated_base(word).unwrap_or(word);
        let sign = if self.positive.contains(base) {
            1
        } else if self.negative.contains(base) {
            -1
        } else {
            0
        };
        let mut emotions = 0u8;
        for (index, set) in self.emotions.iter().enumerate() {
            if set.contains(base) {
                emotions |= 1 << index;
            }
        }
        sentiment::Word {
            sign,
            negator: self.negators.contains(word),
            booster: self.boosters.contains(word),
            contrast: self.contrasts.contains(word),
            partitive_head: self.partitive_heads.contains(word),
            partitive_tail: self.partitive_tails.contains(word),
            emotions,
        }
    }
}

/// "kata-kata" -> "kata": the base of a token made of one word repeated across a hyphen.
fn reduplicated_base(word: &str) -> Option<&str> {
    let (left, right) = word.split_once('-')?;
    (!left.is_empty() && left == right).then_some(left)
}

enum Median {
    Int(u64),
    Float(f64),
}

fn median(lengths: &[u64]) -> Median {
    let middle = lengths.len() / 2;
    if lengths.len() % 2 == 1 {
        Median::Int(lengths[middle])
    } else {
        Median::Float((lengths[middle - 1] + lengths[middle]) as f64 / 2.0)
    }
}

fn median_of_floats(mut values: Vec<f64>) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
    let middle = values.len() / 2;
    Some(if values.len() % 2 == 1 {
        values[middle]
    } else {
        (values[middle - 1] + values[middle]) / 2.0
    })
}

/// Per-section tone values, None where a section had too few hits; empty when the trend is too sparse to draw.
fn trend(
    positive: &[u64; SENTIMENT_TREND_BUCKETS],
    negative: &[u64; SENTIMENT_TREND_BUCKETS],
) -> Vec<Option<f64>> {
    let values: Vec<Option<f64>> = (0..SENTIMENT_TREND_BUCKETS)
        .map(|index| {
            let hits = positive[index] + negative[index];
            (hits >= SENTIMENT_TREND_MIN_HITS)
                .then(|| round2((positive[index] as f64 - negative[index] as f64) / hits as f64))
        })
        .collect();
    if values.iter().filter(|value| value.is_some()).count() >= SENTIMENT_TREND_MIN_SHOWN {
        values
    } else {
        Vec::new()
    }
}

/// Emotion counts, most frequent first; empty when the book has fewer than `SENTIMENT_EMOTION_MIN_HITS` emotion words.
fn emotions(counts: &[u64; sentiment::EMOTIONS.len()]) -> Vec<(&'static str, u64)> {
    if counts.iter().sum::<u64>() < SENTIMENT_EMOTION_MIN_HITS {
        return Vec::new();
    }
    let mut ranked: Vec<(usize, u64)> = counts
        .iter()
        .copied()
        .enumerate()
        .filter(|(_, count)| *count > 0)
        .collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    ranked
        .into_iter()
        .map(|(bit, count)| (sentiment::EMOTIONS[bit], count))
        .collect()
}

/// Python's `round(value, 2)`: the exact binary value rounded to two decimals, ties to even.
pub(crate) fn round2(value: f64) -> f64 {
    format!("{value:.2}").parse().unwrap_or(value)
}

fn round3(value: f64) -> f64 {
    format!("{value:.3}").parse().unwrap_or(value)
}

pub static AUTHOR_PLACEHOLDERS: LazyLock<FxHashSet<&'static str>> = LazyLock::new(|| {
    [
        "tidak diketahui",
        "unknown",
        "anonim",
        "anonymous",
        "none",
        "external links",
        "dkk",
        "dkk.",
        "dll.",
        "team",
        "-",
        "- -",
    ]
    .into_iter()
    .collect()
});

pub struct Builder {
    stop: FxHashSet<Box<str>>,
    vocab: Vec<Word>,
    ids: FxHashMap<Box<str>, u32>,
    word_counts: Vec<u64>,
    document_frequency: Vec<u32>,
    bigrams: GramTable,
    trigrams: GramTable,
    approximate: bool,
    lengths: Vec<u64>,
    mtlds: Vec<f64>,
    sentences: u64,
    paragraphs: u64,
    characters: u64,
    by_format: Vec<(String, u64, u64)>,
    by_format_index: FxHashMap<String, usize>,
    author_names: FxHashMap<i64, String>,
    books: Vec<(i64, BookCounts)>,
    book_index: FxHashMap<i64, usize>,
    trends: Option<Trends>,
    sentiment: SentimentSets,
    /// Tokenizing workers. Kept below the core count so the gevent web loop (one core) keeps being served.
    pool: rayon::ThreadPool,
}

impl Builder {
    /// A builder for the given stopwords (the caller owns the stopword file; the crate never loads config).
    pub fn with_stopwords(
        stopwords: impl IntoIterator<Item = String>,
        sentiment: SentimentConfig,
        language: LanguageWords,
    ) -> Self {
        Self::new(
            stopwords.into_iter().map(Box::from).collect(),
            sentiment,
            language,
        )
    }

    pub(crate) fn new(
        stopwords: FxHashSet<Box<str>>,
        sentiment: SentimentConfig,
        language: LanguageWords,
    ) -> Self {
        Self {
            stop: stopwords,
            vocab: Vec::new(),
            ids: FxHashMap::default(),
            word_counts: Vec::new(),
            document_frequency: Vec::new(),
            bigrams: GramTable::new(),
            trigrams: GramTable::new(),
            approximate: false,
            lengths: Vec::new(),
            mtlds: Vec::new(),
            sentences: 0,
            paragraphs: 0,
            characters: 0,
            by_format: Vec::new(),
            by_format_index: FxHashMap::default(),
            author_names: FxHashMap::default(),
            books: Vec::new(),
            book_index: FxHashMap::default(),
            trends: None,
            sentiment: SentimentSets::new(sentiment, language),
            pool: rayon::ThreadPoolBuilder::new()
                .num_threads(
                    TOKENIZE_THREADS.min(
                        std::thread::available_parallelism()
                            .map_or(1, std::num::NonZero::get)
                            .saturating_sub(1)
                            .max(1),
                    ),
                )
                .thread_name(|index| format!("taratsa-tokenize-{index}"))
                .build()
                .expect("tokenizer pool"),
        }
    }

    fn intern(&mut self, word: &str) -> u32 {
        if let Some(&id) = self.ids.get(word) {
            return id;
        }
        let id = self.vocab.len() as u32;
        let is_stop = self.stop.contains(word);
        let chars = word.chars().count() as u32;
        self.vocab.push(Word {
            text: Box::from(word),
            chars,
            is_stop,
            sentiment: self.sentiment.word(word),
        });
        self.ids.insert(Box::from(word), id);
        self.word_counts.push(0);
        self.document_frequency.push(0);
        id
    }

    fn word(&self, id: u32) -> &str {
        &self.vocab[id as usize].text
    }

    fn gram_text(&self, gram: &Gram) -> String {
        gram.slice()
            .iter()
            .map(|&id| self.word(id))
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn gram_edges_ok(&self, gram: &Gram) -> bool {
        let first = &self.vocab[gram.ids[0] as usize];
        let last = &self.vocab[gram.ids[gram.len as usize - 1] as usize];
        !first.is_stop
            && !last.is_stop
            && first.chars >= CLOUD_MIN_LENGTH
            && last.chars >= CLOUD_MIN_LENGTH
    }

    fn cmp_gram(&self, a: &Gram, b: &Gram) -> Ordering {
        let (left, right) = (a.slice(), b.slice());
        for (&one, &other) in left.iter().zip(right) {
            let order = self.word(one).cmp(self.word(other));
            if order != Ordering::Equal {
                return order;
            }
        }
        left.len().cmp(&right.len())
    }

    fn contains_gram(&self, outer: &Gram, inner: &Gram) -> bool {
        let (outer, inner) = (outer.slice(), inner.slice());
        inner.len() <= outer.len() && outer.windows(inner.len()).any(|window| window == inner)
    }

    fn rank_phrases(
        &self,
        bigrams: &FxHashMap<Gram, u32>,
        trigrams: &FxHashMap<Gram, u32>,
    ) -> Vec<(Gram, u32)> {
        let mut ranked: Vec<(f64, Gram, u32)> = Vec::new();
        for (&gram, &count) in bigrams {
            if count >= BOOK_PHRASE_MIN_COUNT {
                ranked.push((count as f64, gram, count));
            }
        }
        for (&gram, &count) in trigrams {
            if count >= BOOK_PHRASE_MIN_COUNT {
                ranked.push((count as f64 * 1.5, gram, count));
            }
        }
        ranked.sort_by(|a, b| {
            a.0.partial_cmp(&b.0)
                .unwrap_or(Ordering::Equal)
                .then_with(|| self.cmp_gram(&a.1, &b.1))
                .then_with(|| a.2.cmp(&b.2))
        });
        ranked.reverse();
        let mut phrases: Vec<(Gram, u32)> = Vec::new();
        for (_, gram, count) in ranked {
            if phrases.len() == BOOK_PHRASES {
                break;
            }
            if !phrases
                .iter()
                .any(|(kept, _)| self.contains_gram(&gram, kept) || self.contains_gram(kept, &gram))
            {
                phrases.push((gram, count));
            }
        }
        if phrases.len() >= BOOK_PHRASES_MIN_SHOWN {
            phrases
        } else {
            Vec::new()
        }
    }

    /// Add one document; False when it holds no words.
    pub fn add(
        &mut self,
        markup: &str,
        book_format: &str,
        book_id: Option<i64>,
        authors: &[(i64, String)],
        languages: &[String],
    ) -> bool {
        self.add_with_year(markup, book_format, book_id, authors, languages, None)
    }

    /// Add one document with a reliable publication year; False when it holds no words.
    pub fn add_with_year(
        &mut self,
        markup: &str,
        book_format: &str,
        book_id: Option<i64>,
        authors: &[(i64, String)],
        languages: &[String],
        year: Option<i32>,
    ) -> bool {
        self.add_tokenized(
            &tokenize(markup),
            book_format,
            book_id,
            authors,
            languages,
            year,
        )
    }

    /// Tokenize markup on the builder's worker pool without changing builder state. Used by the corpus job on token
    /// cache misses, so the same pool and thread cap serve markup and cached inputs.
    pub fn tokenize_batch(&self, markups: &[&str]) -> Vec<Tokenized> {
        self.pool
            .install(|| markups.par_iter().map(|d| tokenize(d)).collect())
    }

    /// Add a batch. Tokenizing is pure, so it runs on the pool; the counting stays serial and in input order, because
    /// the n-gram tables drop singletons depending on insertion order. The result is identical to calling `add` in a
    /// loop.
    pub fn add_many(&mut self, documents: &[BatchDocument]) -> Vec<bool> {
        let markups: Vec<&str> = documents.iter().map(|d| d.markup.as_str()).collect();
        let tokenized = self.tokenize_batch(&markups);
        documents
            .iter()
            .zip(tokenized)
            .map(|(d, document)| {
                self.add_tokenized(
                    &document,
                    &d.book_format,
                    d.book_id,
                    &d.authors,
                    &d.languages,
                    d.year,
                )
            })
            .collect()
    }

    /// Add an already-tokenized document; False when it holds no words. Identical to [`Builder::add_with_year`]
    /// given the same markup.
    pub fn add_tokenized(
        &mut self,
        document: &Tokenized,
        book_format: &str,
        book_id: Option<i64>,
        authors: &[(i64, String)],
        languages: &[String],
        year: Option<i32>,
    ) -> bool {
        let spelling = document
            .spelling
            .filter(|_| languages.iter().any(|code| code == "ind" || code == "msa"))
            .map(Spelling::key);
        let mut sentences: Vec<Vec<u32>> = Vec::with_capacity(document.sentences.len());
        let mut flat: Vec<u32> = Vec::new();
        for sentence in &document.sentences {
            let mut ids = Vec::with_capacity(sentence.len());
            for token in sentence {
                let id = self.intern(token);
                ids.push(id);
                flat.push(id);
            }
            sentences.push(ids);
        }
        if flat.is_empty() {
            return false;
        }
        let mut counts: FxHashMap<u32, u32> = FxHashMap::default();
        for &id in &flat {
            *counts.entry(id).or_insert(0) += 1;
        }
        for (&id, &count) in &counts {
            self.word_counts[id as usize] += u64::from(count);
            self.document_frequency[id as usize] += 1;
        }

        // Word-valence tone: only for Indonesian (or Malay) books; an English book scored by an Indonesian lexicon is
        // noise. Untagged books are decided from their function words. Hits are also bucketed by position in the book
        // so the page can draw a trend.
        let score_language = self.sentiment.score_language(languages, &flat, &self.vocab);
        let (mut positive, mut negative) = (0u64, 0u64);
        let mut trend_positive = [0u64; SENTIMENT_TREND_BUCKETS];
        let mut trend_negative = [0u64; SENTIMENT_TREND_BUCKETS];
        let mut emotion_counts = [0u64; sentiment::EMOTIONS.len()];
        if score_language {
            let total = flat.len();
            let mut offset = 0;
            for sentence in &sentences {
                let (one, other) = sentiment::score(
                    sentence,
                    |id| self.vocab[id as usize].sentiment,
                    |index, sign, weight, negated| {
                        if sign != 0 {
                            let bucket = ((offset + index) * SENTIMENT_TREND_BUCKETS / total)
                                .min(SENTIMENT_TREND_BUCKETS - 1);
                            if sign > 0 {
                                trend_positive[bucket] += weight;
                            } else {
                                trend_negative[bucket] += weight;
                            }
                        }
                        // A negated emotion word ("tidak takut") says the emotion is absent, so it is not counted.
                        let mask = self.vocab[sentence[index] as usize].sentiment.emotions;
                        if mask != 0 && !negated {
                            for (bit, count) in emotion_counts.iter_mut().enumerate() {
                                if mask & (1 << bit) != 0 {
                                    *count += weight;
                                }
                            }
                        }
                    },
                );
                positive += one;
                negative += other;
                offset += sentence.len();
            }
        }

        let mut document_bigrams: FxHashMap<Gram, u32> = FxHashMap::default();
        for sentence in &sentences {
            for window in sentence.windows(2) {
                let gram = Gram::bi(window[0], window[1]);
                if self.gram_edges_ok(&gram) {
                    self.bigrams.bump(gram);
                    *document_bigrams.entry(gram).or_insert(0) += 1;
                }
            }
        }
        if self.bigrams.len() > self.bigrams.limit {
            self.bigrams.drop_singletons();
            self.approximate = true;
        }
        let mut document_trigrams: FxHashMap<Gram, u32> = FxHashMap::default();
        for sentence in &sentences {
            for window in sentence.windows(3) {
                let gram = Gram::tri(window[0], window[1], window[2]);
                if self.gram_edges_ok(&gram) {
                    self.trigrams.bump(gram);
                    *document_trigrams.entry(gram).or_insert(0) += 1;
                }
            }
        }
        if self.trigrams.len() > self.trigrams.limit {
            self.trigrams.drop_singletons();
            self.approximate = true;
        }

        if let Some(book_id) = book_id {
            let mut candidates: Vec<(u32, u32)> = counts
                .iter()
                .filter(|&(&id, &count)| {
                    let word = &self.vocab[id as usize];
                    count >= BOOK_WORD_MIN_COUNT && word.chars >= CLOUD_MIN_LENGTH && !word.is_stop
                })
                .map(|(&id, &count)| (id, count))
                .collect();
            candidates.sort_by(|a, b| {
                b.1.cmp(&a.1).then_with(|| {
                    self.vocab[a.0 as usize]
                        .text
                        .cmp(&self.vocab[b.0 as usize].text)
                })
            });
            candidates.truncate(BOOK_CANDIDATES);
            let phrases = self.rank_phrases(&document_bigrams, &document_trigrams);
            for (author_id, name) in authors {
                self.author_names.insert(*author_id, name.clone());
            }
            let book = BookCounts {
                words: flat.len() as u64,
                candidates,
                phrases,
                authors: authors.iter().map(|(id, _)| *id).collect(),
                year,
                spelling,
                sentiment: (positive + negative >= SENTIMENT_MIN_HITS).then(|| SentimentScore {
                    positive,
                    negative,
                    trend: trend(&trend_positive, &trend_negative),
                    emotions: emotions(&emotion_counts),
                }),
            };
            match self.book_index.get(&book_id) {
                Some(&index) => self.books[index].1 = book,
                None => {
                    self.book_index.insert(book_id, self.books.len());
                    self.books.push((book_id, book));
                }
            }
        }

        self.lengths.push(flat.len() as u64);
        if let Some(value) = mtld(&flat) {
            self.mtlds.push(value);
        }
        self.sentences += document.sentences.len() as u64;
        self.paragraphs += document.paragraphs;
        self.characters += document.characters;
        let name = book_format.to_lowercase();
        match self.by_format_index.get(&name) {
            Some(&index) => {
                self.by_format[index].1 += 1;
                self.by_format[index].2 += flat.len() as u64;
            }
            None => {
                self.by_format_index
                    .insert(name.clone(), self.by_format.len());
                self.by_format.push((name, 1, flat.len() as u64));
            }
        }
        true
    }

    pub fn similar_books(&self) -> FxHashMap<i64, Vec<(i64, f64)>> {
        let documents = self.books.len();
        let mut similar: FxHashMap<i64, Vec<(i64, f64)>> = FxHashMap::default();
        if documents == 0 {
            return similar;
        }
        let mut frequency: FxHashMap<u32, u32> = FxHashMap::default();
        for (_, book) in &self.books {
            for (word, _) in &book.candidates {
                *frequency.entry(*word).or_insert(0) += 1;
            }
        }
        let ceiling = documents as f64 * SIMILAR_MAX_DOCUMENT_SHARE;
        let mut vectors: Vec<(i64, Vec<(u32, f64)>)> = Vec::new();
        let mut postings: FxHashMap<u32, Vec<(i64, f64)>> = FxHashMap::default();
        for (book_id, book) in &self.books {
            let weights: Vec<(u32, f64)> = book
                .candidates
                .iter()
                .filter_map(|&(word, count)| {
                    let used = f64::from(frequency[&word]);
                    (used >= 2.0 && used <= ceiling).then(|| {
                        (
                            word,
                            (1.0 + f64::from(count).ln()) * (documents as f64 / used).ln(),
                        )
                    })
                })
                .collect();
            let norm = weights
                .iter()
                .map(|(_, weight)| weight * weight)
                .sum::<f64>()
                .sqrt();
            if norm == 0.0 {
                continue;
            }
            let vector: Vec<(u32, f64)> = weights
                .iter()
                .map(|&(word, weight)| (word, weight / norm))
                .collect();
            for &(word, weight) in &vector {
                postings.entry(word).or_default().push((*book_id, weight));
            }
            vectors.push((*book_id, vector));
        }

        for (book_id, vector) in &vectors {
            let mut scores: FxHashMap<i64, f64> = FxHashMap::default();
            for &(word, weight) in vector {
                if let Some(other_weights) = postings.get(&word) {
                    for &(other, other_weight) in other_weights {
                        *scores.entry(other).or_insert(0.0) += weight * other_weight;
                    }
                }
            }
            let mut ranked: Vec<(f64, i64)> = scores
                .into_iter()
                .filter_map(|(other, score)| {
                    (other != *book_id && (SIMILAR_MIN_SCORE..SIMILAR_MAX_SCORE).contains(&score))
                        .then_some((score, other))
                })
                .collect();
            ranked.sort_by(|a, b| {
                b.0.partial_cmp(&a.0)
                    .unwrap_or(Ordering::Equal)
                    .then_with(|| b.1.cmp(&a.1))
            });
            ranked.truncate(SIMILAR_BOOKS);
            if ranked.len() >= SIMILAR_BOOKS_MIN_SHOWN {
                similar.insert(
                    *book_id,
                    ranked
                        .into_iter()
                        .map(|(score, other)| (other, round2(score)))
                        .collect(),
                );
            }
        }
        similar
    }

    fn word_counts_json(&self, counts: &[(u32, u32)]) -> Vec<Value> {
        counts
            .iter()
            .map(|&(word, count)| list([self.word(word).into(), count.into()]))
            .collect()
    }

    /// Select the trend candidate vocabulary and record each dated profile's decade totals. Call after the normal
    /// add pass; [`Builder::add_trends`] then counts the candidates on a second pass over the dated documents.
    pub fn prepare_trends(&mut self) {
        let mut candidates: Vec<u32> = (0..self.vocab.len() as u32)
            .filter(|&id| {
                let word = &self.vocab[id as usize];
                !word.is_stop
                    && word.chars >= TREND_MIN_CHARS
                    && self.document_frequency[id as usize] >= TREND_MIN_DOCUMENTS
            })
            .collect();
        candidates.sort_by(|&a, &b| {
            self.document_frequency[b as usize]
                .cmp(&self.document_frequency[a as usize])
                .then_with(|| self.word(a).cmp(self.word(b)))
        });
        candidates.truncate(TREND_CANDIDATES);
        let count = candidates.len();
        let lookup = candidates
            .iter()
            .enumerate()
            .map(|(index, &id)| (Box::<str>::from(self.word(id)), index))
            .collect();
        let mut buckets: Vec<TrendBucket> = (0..TREND_BUCKET_COUNT)
            .map(|_| TrendBucket {
                books: 0,
                tokens: 0,
                candidate_tokens: vec![0; count],
                candidate_books: vec![0; count],
            })
            .collect();
        for (_, book) in &self.books {
            let Some(index) = book.year.and_then(trend_bucket) else {
                continue;
            };
            buckets[index].books += 1;
            buckets[index].tokens += book.words;
        }
        self.trends = Some(Trends {
            candidates,
            lookup,
            buckets,
            overall_candidate_tokens: vec![0; count],
        });
    }

    /// Add a tokenized batch. The result is identical to calling [`Builder::add_tokenized`] in a loop.
    pub fn add_many_tokenized(&mut self, documents: &[TokenizedDocument]) -> Vec<bool> {
        documents
            .iter()
            .map(|d| {
                self.add_tokenized(
                    &d.tokenized,
                    &d.book_format,
                    d.book_id,
                    &d.authors,
                    &d.languages,
                    d.year,
                )
            })
            .collect()
    }

    /// Count trend candidates for the dated profiled documents of a second pass. Normal corpus statistics are not
    /// changed; only documents with a book id, a reliable year in range and a decade bucket are counted.
    pub fn add_trends(&mut self, documents: &[BatchDocument]) {
        if self.trends.is_none() {
            return;
        }
        let eligible: Vec<(&BatchDocument, usize)> = documents
            .iter()
            .filter_map(|document| {
                document.book_id?;
                Some((document, document.year.and_then(trend_bucket)?))
            })
            .collect();
        if eligible.is_empty() {
            return;
        }
        let tokenized: Vec<Tokenized> = self.pool.install(|| {
            eligible
                .par_iter()
                .map(|(document, _)| tokenize(&document.markup))
                .collect()
        });
        self.count_trend_documents(
            tokenized
                .iter()
                .zip(eligible.iter().map(|(_, bucket_index)| *bucket_index)),
        );
    }

    /// Count trend candidates from already-tokenized dated documents; identical to [`Builder::add_trends`].
    pub fn add_trends_tokenized(&mut self, documents: &[TokenizedDocument]) {
        if self.trends.is_none() {
            return;
        }
        let eligible: Vec<(&Tokenized, usize)> = documents
            .iter()
            .filter_map(|document| {
                document.book_id?;
                Some((&document.tokenized, document.year.and_then(trend_bucket)?))
            })
            .collect();
        if eligible.is_empty() {
            return;
        }
        self.count_trend_documents(eligible);
    }

    fn count_trend_documents<'a>(
        &mut self,
        documents: impl IntoIterator<Item = (&'a Tokenized, usize)>,
    ) {
        let Some(trends) = self.trends.as_mut() else {
            return;
        };
        let mut counts = vec![0u32; trends.candidates.len()];
        let mut touched: Vec<usize> = Vec::new();
        for (tokenized, bucket_index) in documents {
            touched.clear();
            for sentence in &tokenized.sentences {
                for token in sentence {
                    if let Some(&index) = trends.lookup.get(token.as_str()) {
                        if counts[index] == 0 {
                            touched.push(index);
                        }
                        counts[index] += 1;
                    }
                }
            }
            for &index in &touched {
                let count = u64::from(counts[index]);
                trends.buckets[bucket_index].candidate_tokens[index] += count;
                trends.buckets[bucket_index].candidate_books[index] += 1;
                trends.overall_candidate_tokens[index] += count;
                counts[index] = 0;
            }
        }
    }

    /// The `word_trends` corpus result, `None` until [`Builder::prepare_trends`] has run.
    pub fn trends_result(&self) -> Option<Value> {
        let trends = self.trends.as_ref()?;
        let overall_tokens: u64 = trends.buckets.iter().map(|bucket| bucket.tokens).sum();
        let overall_share = |index: usize| -> f64 {
            if overall_tokens == 0 {
                0.0
            } else {
                trends.overall_candidate_tokens[index] as f64 / overall_tokens as f64
            }
        };
        let mut buckets: Vec<Value> = Vec::new();
        for (bucket_index, bucket) in trends.buckets.iter().enumerate() {
            if bucket.books < TREND_MIN_BOOKS {
                continue;
            }
            let bucket_tokens = bucket.tokens as f64;
            let mut rows: Vec<(&str, u64, u32, f64, u64)> =
                Vec::with_capacity(trends.candidates.len());
            for (index, &word_id) in trends.candidates.iter().enumerate() {
                let tokens = bucket.candidate_tokens[index];
                let books = bucket.candidate_books[index];
                let overall = trends.overall_candidate_tokens[index];
                let base = overall_share(index);
                let ratio = if base > 0.0 && bucket_tokens > 0.0 {
                    round3((tokens as f64 / bucket_tokens) / base)
                } else {
                    0.0
                };
                rows.push((self.word(word_id), tokens, books, ratio, overall));
            }
            let mut over: Vec<&(&str, u64, u32, f64, u64)> = rows
                .iter()
                .filter(|row| {
                    row.1 >= TREND_OVER_MIN_TOKENS && row.2 >= TREND_OVER_MIN_BOOKS && row.3 > 1.0
                })
                .collect();
            over.sort_by(|a, b| {
                b.3.partial_cmp(&a.3)
                    .unwrap_or(Ordering::Equal)
                    .then_with(|| b.1.cmp(&a.1))
                    .then_with(|| a.0.cmp(b.0))
            });
            over.truncate(TREND_LIST);
            let mut under: Vec<&(&str, u64, u32, f64, u64)> =
                rows.iter().filter(|row| row.3 < 1.0).collect();
            under.sort_by(|a, b| {
                a.3.partial_cmp(&b.3)
                    .unwrap_or(Ordering::Equal)
                    .then_with(|| b.4.cmp(&a.4))
                    .then_with(|| a.0.cmp(b.0))
            });
            under.truncate(TREND_LIST);
            let rows_json = |items: &[&(&str, u64, u32, f64, u64)]| -> Vec<Value> {
                items
                    .iter()
                    .map(|row| list([row.0.into(), row.1.into(), row.2.into(), row.3.into()]))
                    .collect()
            };
            let mut entry = Map::new();
            entry.set("key", TREND_KEYS[bucket_index]);
            entry.set("books", bucket.books);
            entry.set("tokens", bucket.tokens);
            entry.set("over", rows_json(&over));
            entry.set("under", rows_json(&under));
            buckets.push(entry.into());
        }
        let mut result = Map::new();
        result.set("candidates", trends.candidates.len());
        result.set("buckets", buckets);
        Some(result.into())
    }

    /// Per-book profiles keyed by book id (the keys are written as decimal text, as `json.dumps` writes int keys).
    pub fn book_text(&self, similar: FxHashMap<i64, Vec<(i64, f64)>>) -> Map {
        let documents = self.lengths.len();
        let mut sorted_lengths = self.lengths.clone();
        sorted_lengths.sort_unstable();
        let mut profiles = Map::new();
        for (book_id, book) in &self.books {
            let enough = book.candidates.len() >= BOOK_WORDS_MIN_SHOWN;
            let mut distinct: Vec<(f64, u32, u32)> = book
                .candidates
                .iter()
                .filter(|&&(word, _)| self.document_frequency[word as usize] >= 2)
                .map(|&(word, count)| {
                    let used = f64::from(self.document_frequency[word as usize]);
                    (
                        f64::from(count) * (documents as f64 / used).ln(),
                        word,
                        count,
                    )
                })
                .collect();
            distinct.sort_by(|a, b| {
                b.0.partial_cmp(&a.0)
                    .unwrap_or(Ordering::Equal)
                    .then_with(|| self.word(b.1).cmp(self.word(a.1)))
                    .then_with(|| b.2.cmp(&a.2))
            });
            distinct.truncate(BOOK_WORDS);

            let mut profile = Map::new();
            if let Some(spelling) = book.spelling {
                profile.set("spelling", spelling);
            }
            profile.set("words", book.words);
            let lower = sorted_lengths.partition_point(|&length| length < book.words);
            profile.set("longer_than", 100 * lower as u64 / documents as u64);
            let top = if enough {
                self.word_counts_json(&book.candidates[..BOOK_WORDS.min(book.candidates.len())])
            } else {
                Vec::new()
            };
            profile.set("top", top);
            let words = if distinct.len() >= BOOK_WORDS_MIN_SHOWN {
                let rows: Vec<(u32, u32)> = distinct
                    .iter()
                    .map(|&(_, word, count)| (word, count))
                    .collect();
                self.word_counts_json(&rows)
            } else {
                Vec::new()
            };
            profile.set("distinct", words);
            let phrases: Vec<Value> = book
                .phrases
                .iter()
                .map(|&(gram, count)| list([self.gram_text(&gram).into(), count.into()]))
                .collect();
            profile.set("phrases", phrases);
            let matches: Vec<Value> = similar
                .get(book_id)
                .map(|items| {
                    items
                        .iter()
                        .map(|&(other, score)| list([other.into(), score.into()]))
                        .collect()
                })
                .unwrap_or_default();
            profile.set("similar", matches);
            match &book.sentiment {
                Some(score) => {
                    let hits = (score.positive + score.negative) as f64;
                    let mut entry = Map::new();
                    entry.set(
                        "score",
                        round2((score.positive as f64 - score.negative as f64) / hits),
                    );
                    entry.set("positive", score.positive);
                    entry.set("negative", score.negative);
                    let trend: Vec<Value> =
                        score.trend.iter().map(|value| (*value).into()).collect();
                    entry.set("trend", trend);
                    let emotions: Vec<Value> = score
                        .emotions
                        .iter()
                        .map(|&(name, count)| list([name.into(), count.into()]))
                        .collect();
                    entry.set("emotions", emotions);
                    profile.set("sentiment", entry);
                }
                None => profile.set("sentiment", Value::Null),
            }
            profiles.set(book_id.to_string(), profile);
        }
        profiles
    }

    /// Per-author word clouds keyed by author id.
    pub fn author_text(&self) -> Map {
        let documents = self.lengths.len();
        let mut members: FxHashMap<i64, Vec<&BookCounts>> = FxHashMap::default();
        let mut order: Vec<i64> = Vec::new();
        for (_, book) in &self.books {
            for author_id in &book.authors {
                members
                    .entry(*author_id)
                    .or_insert_with(|| {
                        order.push(*author_id);
                        Vec::new()
                    })
                    .push(book);
            }
        }
        let mut profiles = Map::new();
        for author_id in order {
            let books = &members[&author_id];
            let name = self
                .author_names
                .get(&author_id)
                .map(String::as_str)
                .unwrap_or("");
            if books.len() < AUTHOR_MIN_BOOKS
                || AUTHOR_PLACEHOLDERS.contains(name.trim().to_lowercase().as_str())
            {
                continue;
            }
            let mut counts: FxHashMap<u32, u64> = FxHashMap::default();
            let mut used: FxHashMap<u32, u32> = FxHashMap::default();
            for book in books {
                for &(word, count) in &book.candidates {
                    *counts.entry(word).or_insert(0) += u64::from(count);
                    *used.entry(word).or_insert(0) += 1;
                }
            }
            let own_name: FxHashSet<String> = lower_tokens(name).into_iter().collect();
            let minimum =
                f64::from(AUTHOR_WORD_MIN_BOOKS).max(AUTHOR_WORD_MIN_SHARE * books.len() as f64);
            let mut ranked: Vec<(f64, u32)> = counts
                .iter()
                .filter(|(word, _)| {
                    f64::from(used[word]) >= minimum && !own_name.contains(self.word(**word))
                })
                .map(|(&word, &count)| {
                    let frequency = f64::from(self.document_frequency[word as usize]);
                    (count as f64 * (documents as f64 / frequency).ln(), word)
                })
                .collect();
            ranked.sort_by(|a, b| {
                b.0.partial_cmp(&a.0)
                    .unwrap_or(Ordering::Equal)
                    .then_with(|| self.word(b.1).cmp(self.word(a.1)))
            });
            ranked.truncate(AUTHOR_WORDS);
            if ranked.len() < AUTHOR_WORDS_MIN_SHOWN {
                continue;
            }
            let cloud: Vec<Value> = ranked
                .iter()
                .map(|&(_, word)| {
                    list([
                        self.word(word).into(),
                        counts[&word].into(),
                        used[&word].into(),
                    ])
                })
                .collect();
            let mut profile = Map::new();
            profile.set("books", books.len());
            profile.set("cloud", cloud);
            profiles.set(author_id.to_string(), profile);
        }
        profiles
    }

    /// Documents successfully added; what `rebuild_corpus` reports back to the task.
    pub fn document_count(&self) -> usize {
        self.lengths.len()
    }

    /// The corpus overview, `None` before the first document.
    pub fn result(&self) -> Option<Map> {
        if self.lengths.is_empty() {
            return None;
        }
        let total: u64 = self.lengths.iter().sum();
        let vocabulary = self.vocab.len() as u64;
        let hapax = self.word_counts.iter().filter(|&&count| count == 1).count() as u64;
        let mut sorted_lengths = self.lengths.clone();
        sorted_lengths.sort_unstable();

        let mut bin_rows: Vec<Value> = Vec::new();
        let mut bounds: Vec<u64> = vec![0];
        bounds.extend(LENGTH_BIN_EDGES);
        for (index, &lower) in bounds.iter().enumerate() {
            let upper = LENGTH_BIN_EDGES.get(index).copied();
            let count = self
                .lengths
                .iter()
                .filter(|&&length| length >= lower && upper.is_none_or(|limit| length < limit))
                .count();
            bin_rows.push(list([lower.into(), upper.into(), count.into()]));
        }

        let mut cloud: Vec<(u64, u32)> = self
            .vocab
            .iter()
            .enumerate()
            .filter(|(_, word)| word.chars >= CLOUD_MIN_LENGTH && !word.is_stop)
            .map(|(id, _)| (self.word_counts[id], id as u32))
            .collect();
        cloud.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| self.word(b.1).cmp(self.word(a.1)))
        });
        cloud.truncate(CLOUD_WORDS);

        let mut frequent: Vec<u32> = (0..self.vocab.len() as u32).collect();
        frequent.sort_by(|&a, &b| {
            self.word_counts[b as usize]
                .cmp(&self.word_counts[a as usize])
                .then(a.cmp(&b))
        });
        frequent.truncate(CORPUS_WORDS);

        let mut result = Map::new();
        result.set("books", self.lengths.len());
        result.set("approximate_ngrams", self.approximate);

        let mut basic = Map::new();
        basic.set("tokens", total);
        basic.set("unique_tokens", vocabulary);
        basic.set("sentences", self.sentences);
        basic.set("paragraphs", self.paragraphs);
        basic.set("characters", self.characters);
        result.set("basic", basic);

        let mut by_format = Map::new();
        for (name, books, tokens) in &self.by_format {
            let mut entry = Map::new();
            entry.set("books", *books);
            entry.set("tokens", *tokens);
            by_format.set(name.clone(), entry);
        }
        result.set("by_format", by_format);

        let mut lengths = Map::new();
        lengths.set("min", sorted_lengths[0]);
        match median(&sorted_lengths) {
            Median::Int(value) => lengths.set("median", value),
            Median::Float(value) => lengths.set("median", value),
        }
        lengths.set("mean", total as f64 / self.lengths.len() as f64);
        lengths.set("max", sorted_lengths[sorted_lengths.len() - 1]);
        lengths.set("bins", bin_rows);
        result.set("lengths", lengths);

        let mut lexical = Map::new();
        lexical.set("hapax", hapax);
        lexical.set("hapax_ratio", hapax as f64 / vocabulary as f64);
        lexical.set("mtld_median", median_of_floats(self.mtlds.clone()));
        lexical.set("mtld_books", self.mtlds.len());
        result.set("lexical", lexical);

        let ngram_rows = |table: &GramTable| -> Vec<Value> {
            table
                .most_common(CORPUS_NGRAMS * 4)
                .into_iter()
                .filter(|(_, count)| *count >= MIN_NGRAM_COUNT)
                .take(CORPUS_NGRAMS)
                .map(|(gram, count)| list([self.gram_text(&gram).into(), count.into()]))
                .collect()
        };
        let mut ngrams = Map::new();
        ngrams.set("bigrams", ngram_rows(&self.bigrams));
        ngrams.set("trigrams", ngram_rows(&self.trigrams));
        result.set("ngrams", ngrams);

        let cloud_rows: Vec<Value> = cloud
            .iter()
            .map(|&(count, word)| {
                list([
                    self.word(word).into(),
                    count.into(),
                    self.document_frequency[word as usize].into(),
                ])
            })
            .collect();
        result.set("cloud", cloud_rows);

        let frequency_rows: Vec<Value> = frequent
            .iter()
            .map(|&word| {
                let count = self.word_counts[word as usize];
                list([
                    self.word(word).into(),
                    count.into(),
                    (count as f64 / total as f64).into(),
                    self.document_frequency[word as usize].into(),
                ])
            })
            .collect();
        result.set("frequency", frequency_rows);
        if let Some(trends) = self.trends_result() {
            result.set("word_trends", trends);
        }
        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn builder() -> Builder {
        Builder::new(
            ["dan", "yang"].into_iter().map(Box::from).collect(),
            SentimentConfig {
                positive: vec!["baik".into()],
                negative: vec!["buruk".into()],
                negators: vec!["tidak".into()],
                boosters: vec!["sangat".into()],
                contrasts: vec!["tetapi".into()],
                partitive_heads: vec!["salah".into()],
                partitive_tails: vec!["satu".into()],
                emotions: Default::default(),
            },
            LanguageWords {
                ind: vec!["dan".into(), "yang".into()],
                eng: vec!["the".into()],
            },
        )
    }

    fn documents() -> Vec<BatchDocument> {
        let texts = [
            "<p>Pembangunan nasional yang baik dan sangat baik.</p><p>Tetapi hasilnya tidak baik, buruk sekali.</p>",
            "<p>Nasio-\nnal dan mengu- mumkan hasil pembangunan nasional dan sosial.</p>",
            "<p>The quick brown fox jumps over the lazy dog.</p>",
            "<p></p>",
            "<p>Pembangunan nasional yang baik dan hasil pembangunan nasional.</p>",
        ];
        texts
            .iter()
            .enumerate()
            .map(|(index, text)| BatchDocument {
                markup: (*text).to_string(),
                book_format: if index % 2 == 0 { "EPUB" } else { "PDF" }.to_string(),
                book_id: Some(index as i64 + 1),
                authors: vec![(7, "Penulis".to_string())],
                languages: vec!["ind".to_string()],
                year: None,
            })
            .collect()
    }

    /// `add_many` tokenizes on several threads but must leave the builder exactly as a serial `add` loop would: the
    /// vocabulary order, every counter and the n-gram tables depend on documents being counted in input order.
    #[test]
    fn add_many_equals_a_serial_add_loop() {
        let documents = documents();
        let mut serial = builder();
        let serial_flags: Vec<bool> = documents
            .iter()
            .map(|d| {
                serial.add(
                    &d.markup,
                    &d.book_format,
                    d.book_id,
                    &d.authors,
                    &d.languages,
                )
            })
            .collect();
        let mut batched = builder();
        let batched_flags = batched.add_many(&documents);

        assert_eq!(serial_flags, batched_flags);
        assert_eq!(serial_flags, vec![true, true, true, false, true]);
        let words =
            |b: &Builder| -> Vec<String> { b.vocab.iter().map(|w| w.text.to_string()).collect() };
        assert_eq!(words(&serial), words(&batched));
        assert_eq!(serial.word_counts, batched.word_counts);
        assert_eq!(serial.document_frequency, batched.document_frequency);
        assert_eq!(serial.lengths, batched.lengths);
        assert_eq!(serial.sentences, batched.sentences);
        assert_eq!(serial.paragraphs, batched.paragraphs);
        assert_eq!(serial.characters, batched.characters);
        assert_eq!(serial.bigrams.len(), batched.bigrams.len());
        assert_eq!(serial.trigrams.len(), batched.trigrams.len());
        assert_eq!(serial.books.len(), batched.books.len());
        assert_eq!(serial.document_count(), 4);
        assert_eq!(batched.document_count(), 4);
    }

    fn tokenized_documents(
        documents: &[BatchDocument],
        worker: &Builder,
    ) -> Vec<TokenizedDocument> {
        let markups: Vec<&str> = documents.iter().map(|d| d.markup.as_str()).collect();
        let tokenized = worker.tokenize_batch(&markups);
        documents
            .iter()
            .zip(tokenized)
            .map(|(d, tokenized)| TokenizedDocument {
                tokenized,
                book_format: d.book_format.clone(),
                book_id: d.book_id,
                authors: d.authors.clone(),
                languages: d.languages.clone(),
                year: d.year,
            })
            .collect()
    }

    fn output_dumps(builder: &Builder) -> (String, String, String) {
        (
            builder
                .result()
                .map_or_else(String::new, |m| Value::Map(m).dumps()),
            Value::Map(builder.book_text(FxHashMap::default())).dumps(),
            Value::Map(builder.author_text()).dumps(),
        )
    }

    #[test]
    fn tokenized_inputs_match_serial_markup_and_batched_add() {
        let documents = documents();
        let tokenized = tokenized_documents(&documents, &builder());

        let mut markup = builder();
        let markup_flags = markup.add_many(&documents);

        let mut serial = builder();
        let serial_flags: Vec<bool> = tokenized
            .iter()
            .map(|d| {
                serial.add_tokenized(
                    &d.tokenized,
                    &d.book_format,
                    d.book_id,
                    &d.authors,
                    &d.languages,
                    d.year,
                )
            })
            .collect();

        let mut batched = builder();
        let batched_flags = batched.add_many_tokenized(&tokenized);

        assert_eq!(markup_flags, serial_flags);
        assert_eq!(markup_flags, batched_flags);
        assert_eq!(output_dumps(&markup), output_dumps(&serial));
        assert_eq!(output_dumps(&markup), output_dumps(&batched));
        assert_eq!(serial.document_count(), markup.document_count());
    }

    #[test]
    fn tokenized_trends_match_markup_and_serial_passes() {
        let documents = trend_documents();
        let tokenized = tokenized_documents(&documents, &builder());

        let mut markup = builder();
        markup.add_many(&documents);
        markup.prepare_trends();
        markup.add_trends(&documents);

        let mut serial = builder();
        for d in &tokenized {
            serial.add_tokenized(
                &d.tokenized,
                &d.book_format,
                d.book_id,
                &d.authors,
                &d.languages,
                d.year,
            );
        }
        serial.prepare_trends();
        for d in &tokenized {
            serial.add_trends_tokenized(std::slice::from_ref(d));
        }

        let mut batched = builder();
        batched.add_many_tokenized(&tokenized);
        batched.prepare_trends();
        batched.add_trends_tokenized(&tokenized);

        let expected = output_dumps(&markup);
        assert_eq!(expected, output_dumps(&serial));
        assert_eq!(expected, output_dumps(&batched));
        let result = markup.result().unwrap();
        assert!(result.0.iter().any(|(key, _)| key == "word_trends"));
    }

    fn profile_entry<'a>(profiles: &'a Map, book_id: i64, key: &str) -> Option<&'a Value> {
        let profile = match &profiles
            .0
            .iter()
            .find(|(id, _)| *id == book_id.to_string())?
            .1
        {
            Value::Map(profile) => profile,
            _ => return None,
        };
        profile
            .0
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value)
    }

    #[test]
    fn spelling_is_profile_only_for_explicit_indonesian_or_malay() {
        let old = format!("<p>{} djalan tjerita oentoek</p>", "kata ".repeat(300));
        let modern = format!("<p>{}</p>", "kata ".repeat(300));
        let short = "<p>djalan tjerita</p>";
        let mut builder = builder();
        let ind = vec!["ind".to_string()];
        let msa = vec!["msa".to_string()];
        let eng = vec!["eng".to_string()];
        let none: Vec<String> = Vec::new();
        assert!(builder.add(&old, "EPUB", Some(1), &[], &ind));
        assert!(builder.add(&old, "EPUB", Some(2), &[], &msa));
        assert!(builder.add(&old, "EPUB", Some(3), &[], &eng));
        assert!(builder.add(&old, "EPUB", Some(4), &[], &none));
        assert!(builder.add(short, "EPUB", Some(5), &[], &ind));
        assert!(builder.add(&modern, "EPUB", Some(6), &[], &ind));
        let profiles = builder.book_text(FxHashMap::default());
        assert_eq!(
            profile_entry(&profiles, 1, "spelling"),
            Some(&Value::Str("van_ophuijsen".into()))
        );
        assert_eq!(
            profile_entry(&profiles, 2, "spelling"),
            Some(&Value::Str("van_ophuijsen".into()))
        );
        assert_eq!(profile_entry(&profiles, 3, "spelling"), None);
        assert_eq!(profile_entry(&profiles, 4, "spelling"), None);
        assert_eq!(profile_entry(&profiles, 5, "spelling"), None);
        assert_eq!(
            profile_entry(&profiles, 6, "spelling"),
            Some(&Value::Str("modern".into()))
        );
    }

    fn trend_documents() -> Vec<BatchDocument> {
        let mut documents: Vec<BatchDocument> = Vec::new();
        let mut add_group = |start: i64, count: i64, year: Option<i32>, words: &str| {
            for offset in 0..count {
                documents.push(BatchDocument {
                    markup: format!("<p>{words}</p>"),
                    book_format: "PDF".to_string(),
                    book_id: Some(start + offset),
                    authors: Vec::new(),
                    languages: vec!["ind".to_string()],
                    year,
                });
            }
        };
        add_group(
            1,
            20,
            Some(1950),
            "modern dan yang kata kata kata kata kata kata kata kata",
        );
        add_group(
            21,
            20,
            Some(1960),
            "lama sering sering kata kata kata kata kata kata kata kata",
        );
        add_group(
            41,
            19,
            Some(1980),
            "dan yang dan kata kata kata kata kata kata kata kata",
        );
        add_group(60, 1, None, "dan yang");
        documents
    }

    #[test]
    fn trends_rank_over_and_under_words_per_eligible_decade() {
        let documents = trend_documents();
        let mut batched = builder();
        batched.add_many(&documents);
        let plain = batched.result().unwrap();
        assert!(plain.0.iter().all(|(key, _)| key != "word_trends"));

        batched.prepare_trends();
        let before = batched.result().unwrap();
        batched.add_trends(&documents);
        let after = batched.result().unwrap();
        let without_trends = |map: &Map| {
            let mut copy = map.clone();
            copy.0.retain(|(key, _)| key != "word_trends");
            Value::Map(copy).dumps()
        };
        assert_eq!(without_trends(&before), without_trends(&after));

        let trends = after
            .0
            .iter()
            .find(|(key, _)| key == "word_trends")
            .map(|(_, value)| value.clone())
            .expect("word_trends");
        let Value::Map(trends) = trends else {
            panic!("trends object");
        };
        let field = |map: &Map, key: &str| -> Value {
            map.0
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.clone())
                .unwrap_or(Value::Null)
        };
        assert_eq!(field(&trends, "candidates"), Value::Int(4));
        let Value::List(buckets) = field(&trends, "buckets") else {
            panic!("bucket list");
        };
        let keys: Vec<String> = buckets
            .iter()
            .map(|bucket| match bucket {
                Value::Map(bucket) => match field(bucket, "key") {
                    Value::Str(key) => key,
                    _ => panic!("bucket key"),
                },
                _ => panic!("bucket object"),
            })
            .collect();
        assert_eq!(keys, vec!["1950", "1960"]);

        let bucket = |key: &str| -> Map {
            buckets
                .iter()
                .find_map(|bucket| match bucket {
                    Value::Map(bucket) if field(bucket, "key") == Value::Str(key.into()) => {
                        Some(bucket.clone())
                    }
                    _ => None,
                })
                .expect("bucket")
        };
        let buckets_1950 = bucket("1950");
        let buckets_1960 = bucket("1960");
        assert_eq!(field(&buckets_1950, "books"), Value::Int(20));
        assert_eq!(field(&buckets_1950, "tokens"), Value::Int(220));
        assert_eq!(field(&buckets_1960, "books"), Value::Int(20));
        assert_eq!(field(&buckets_1960, "tokens"), Value::Int(220));
        assert_eq!(
            field(&buckets_1950, "over").dumps(),
            "[[\"modern\",20,20,2.95]]"
        );
        assert_eq!(
            field(&buckets_1950, "under").dumps(),
            "[[\"sering\",0,0,0.0],[\"lama\",0,0,0.0]]"
        );
        assert_eq!(
            field(&buckets_1960, "over").dumps(),
            "[[\"sering\",40,20,2.95],[\"lama\",20,20,2.95]]"
        );
        assert_eq!(
            field(&buckets_1960, "under").dumps(),
            "[[\"modern\",0,0,0.0]]"
        );

        let mut serial = builder();
        for document in &documents {
            serial.add_with_year(
                &document.markup,
                &document.book_format,
                document.book_id,
                &document.authors,
                &document.languages,
                document.year,
            );
        }
        serial.prepare_trends();
        serial.add_trends(&documents);
        assert_eq!(
            Value::Map(serial.result().unwrap()).dumps(),
            Value::Map(after).dumps()
        );
    }

    #[test]
    fn a_reduplicated_word_scores_as_its_base() {
        let sets = SentimentSets::new(
            SentimentConfig {
                positive: vec!["baik".into()],
                negative: vec!["buruk".into()],
                negators: Vec::new(),
                boosters: Vec::new(),
                contrasts: Vec::new(),
                partitive_heads: Vec::new(),
                partitive_tails: Vec::new(),
                emotions: Default::default(),
            },
            LanguageWords {
                ind: Vec::new(),
                eng: Vec::new(),
            },
        );
        assert_eq!(sets.word("buruk-buruk").sign, -1);
        assert_eq!(sets.word("baik-baik").sign, 1);
        // Two different words are not a reduplication.
        assert_eq!(sets.word("baik-buruk").sign, 0);
    }
}
