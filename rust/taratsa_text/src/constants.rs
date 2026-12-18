//! Tuning constants. This file is the single definition.

/// Version written to new analysis snapshots. Additive optional fields may retain compatibility with older snapshots.
pub const ANALYSIS_VERSION: u32 = 14;
/// Oldest readable `corpus.json`, `book_text.json` and `author_text.json` snapshot. Raise only for incompatible changes;
/// v14 adds optional spelling and word trends, so v13 remains readable without rebuilding the corpus.
pub const MIN_SUPPORTED_ANALYSIS_VERSION: u32 = 13;
/// Version of the per-book tokenization cache written under `<OCR cache dir>/../analysis/token-cache`. Bump it when
/// the tokenizer, HTML-to-blocks output or the binary Tokenized layout changes, so old cache files are ignored and
/// rebuilt; when the change also alters stored statistics, bump `ANALYSIS_VERSION` as well.
pub const TOKEN_CACHE_VERSION: u32 = 1;

/// Words of the stopword-free word cloud, and the shortest word it (and the edges of an n-gram) may show.
pub const CLOUD_WORDS: usize = 100;
pub const CLOUD_MIN_LENGTH: u32 = 3;
/// Per-book text profile (book pages).
pub const BOOK_WORDS: usize = 12;
pub const BOOK_WORD_MIN_COUNT: u32 = 3;
pub const BOOK_WORDS_MIN_SHOWN: usize = 8;
pub const BOOK_CANDIDATES: usize = 200;
pub const BOOK_PHRASES: usize = 8;
pub const BOOK_PHRASE_MIN_COUNT: u32 = 3;
pub const BOOK_PHRASES_MIN_SHOWN: usize = 3;
/// Author pages.
pub const AUTHOR_WORDS: usize = 40;
pub const AUTHOR_MIN_BOOKS: usize = 2;
pub const AUTHOR_WORD_MIN_BOOKS: u32 = 2;
pub const AUTHOR_WORD_MIN_SHARE: f64 = 0.25;
pub const AUTHOR_WORDS_MIN_SHOWN: usize = 12;
/// Similar books.
pub const SIMILAR_BOOKS: usize = 10;
pub const SIMILAR_BOOKS_MIN_SHOWN: usize = 3;
pub const SIMILAR_MIN_SCORE: f64 = 0.10;
pub const SIMILAR_MAX_SCORE: f64 = 0.85;
pub const SIMILAR_MAX_DOCUMENT_SHARE: f64 = 0.10;
/// An n-gram seen once never reaches the ranking.
pub const MIN_NGRAM_COUNT: u32 = 2;
pub const MTLD_THRESHOLD: f64 = 0.72;
/// MTLD of a very short text is dominated by chance.
pub const MTLD_MIN_TOKENS: usize = 1000;
pub const MAX_NGRAM_ENTRIES: usize = 1_000_000;
/// Upper bound on tokenizer threads in `add_many`; the pool also leaves one core free for the web loop.
pub const TOKENIZE_THREADS: usize = 6;
/// Corpus overview.
pub const CORPUS_WORDS: usize = 50;
pub const CORPUS_NGRAMS: usize = 30;
pub const LENGTH_BIN_EDGES: [u64; 4] = [1_000, 5_000, 20_000, 100_000];
/// Word trends by publication decade: candidate volume, minimum document frequency, minimum dated books per bucket,
/// list size, and the minimum tokens/books for an "over" word. Reliable publication years are bounded to
/// [`TREND_YEAR_MIN`]..=`TREND_YEAR_MAX`.
pub const TREND_CANDIDATES: usize = 2000;
pub const TREND_MIN_DOCUMENTS: u32 = 5;
pub const TREND_MIN_BOOKS: u64 = 20;
pub const TREND_LIST: usize = 10;
/// Three-letter words are mostly abbreviations, fragments and function words in another language that the
/// Indonesian/English/Dutch stopword list does not hold (e.g. "par", "des"), so trend candidates need four letters.
pub const TREND_MIN_CHARS: u32 = 4;
pub const TREND_OVER_MIN_TOKENS: u64 = 20;
pub const TREND_OVER_MIN_BOOKS: u32 = 5;
pub const TREND_YEAR_MIN: i32 = 1800;
pub const TREND_YEAR_MAX: i32 = 2029;
/// A tone score needs this many polarity hits before the ratio means anything.
pub const SENTIMENT_MIN_HITS: u64 = 50;
/// Sections of a book for the tone trend, and the hits a section needs before its value is shown.
pub const SENTIMENT_TREND_BUCKETS: usize = 16;
pub const SENTIMENT_TREND_MIN_HITS: u64 = 5;
/// Emotion labels need this many emotion hits before the top three are shown.
pub const SENTIMENT_EMOTION_MIN_HITS: u64 = 30;
/// A trend with fewer scored sections than this is not drawn.
pub const SENTIMENT_TREND_MIN_SHOWN: usize = 8;
/// Sentence-level sentiment sample: at most this many sentences per book (uniform random, deterministic per book).
/// 60 x ~20.7k books is ~1.2M sentences: about two days at the measured ~6 sentences/s of the fp32 model.
pub const SENTIMENT_SAMPLE: usize = 60;
/// A book needs this many scored sample sentences before its transformer tone is shown.
pub const SENTIMENT_SAMPLE_MIN: usize = 30;
/// Sentence-tone store layout and calibration rules; the seed reads this number from this file, and a bump discards
/// the stored file (a new model, sample rule or calibration needs a full rescore).
pub const SENTENCE_TONE_VERSION: u32 = 5;
/// Books per classifier call: 32 books x 60 sentences is ~5 minutes of CPU, a convenient progress and write unit.
pub const SENTENCE_BOOK_BATCH: usize = 32;
/// Books scored before the stored file is rewritten (it is rewritten as a whole, ~1 MB, so not after every batch).
pub const SENTENCE_WRITE_EVERY: usize = 200;
/// Sentences read by the emotion model: a share of the tone sample, enough for a top-three over a book.
pub const EMOTION_SAMPLE: usize = 40;
/// A book needs this many emotionally loaded sentences (by the tone model) before its emotions are shown.
pub const EMOTION_MIN_SENTENCES: usize = 5;

/// Version of the separate entity store (`analysis/entities.json`). Independent of `ANALYSIS_VERSION`: entity
/// extraction is its own job and never invalidates the existing corpus files. 5 added `event`, `law` and `year`;
/// 6 reads every sentence of the book instead of a sample of 120, so counts are whole-text mentions.
pub const ENTITY_VERSION: u32 = 6;
/// An entity name is shown from this many mentions in the book; one mention is mostly OCR noise or a passing reference.
pub const ENTITY_MIN_MENTIONS: u32 = 2;
/// Names kept per category (person, location, organization, event, law, year).
pub const ENTITY_MAX_NAMES: usize = 10;
/// A four-digit number in a date span counts as a year inside this range; outside it is a page, a quantity or OCR noise.
pub const ENTITY_YEAR_MIN: u32 = 1500;
pub const ENTITY_YEAR_MAX: u32 = 2099;
pub const ENTITY_MAX_NAME_CHARS: usize = 60;
pub const ENTITY_MAX_NAME_WORDS: usize = 6;
/// A token starts an entity at this softmax probability; continuation tokens need less because the model is often less
/// sure of `I-` pieces.
pub const ENTITY_MIN_CONFIDENCE: f32 = 0.55;
pub const ENTITY_CONTINUATION_CONFIDENCE: f32 = 0.33;
/// Books processed between whole-store rewrites (the store is a few MB; checkpoints are what makes a resume useful).
pub const ENTITY_WRITE_EVERY: usize = 50;
/// Gazetteer matching: names from the Pustaka Langka index are matched on these word counts, and a candidate needs
/// this many letters. The gazetteer types and spells a known name from an independent reference.
pub const ENTITY_GAZETTEER_MAX_WORDS: usize = 6;
pub const ENTITY_GAZETTEER_MIN_CHARS: usize = 3;
/// A single-word reference name needs this many documents in the index, otherwise sentence-initial common words and
/// OCR fragments that happen to share a rare name inflate the counts. Multi-word names are specific enough.
pub const ENTITY_GAZETTEER_MIN_DOCUMENTS: u32 = 5;
