//! Per-book entity mentions from an Indonesian token-classification model: people, locations, organizations, events,
//! laws and years.
//!
//! Model: `treamyracle/indobert-ner-gold` (see `MODEL_FILE`), trained on the Indonesian NER Grit tag set with 19
//! entity types; this crate reads its F32 ONNX export, `tokenizer.json` and `config.json` from one directory.
//! Categories are mapped onto what a page can show: `PER` -> person, `GPE`/`LOC`/`FAC` -> location, `ORG`/`NOR` ->
//! organization, `EVT` -> event, `LAW` -> law, `DAT` -> year (only the four-digit years inside a date span). The other
//! tag types (quantities, money, percentages, products, works of art, ...) are dropped.
//!
//! The model reads a deterministic sample of the book's sentences (the same hash reservoir as the sentence-tone
//! sample, but on the raw text: entity names keep their case and historical spelling). Counts therefore mean
//! "mentions in this sample", not exact whole-book counts. Names are shown from `ENTITY_MIN_MENTIONS` mentions, which
//! keeps passing references and most OCR noise out of the profile.
//!
//! Like the tone models this uses ONNX Runtime through `onnx.rs`: `ORT_DYLIB_PATH` must point at
//! `libonnxruntime.so`, and `SENTIMENT_THREADS` (default 4) sets the intra-op threads.

use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

#[cfg(feature = "tensorrt")]
use ort::ep::TensorRT;
use ort::ep::{CUDA, ExecutionProviderDispatch};
use ort::session::Session;
use ort::session::builder::GraphOptimizationLevel;
use ort::value::Tensor;
use rustc_hash::FxHashMap;
use tokenizers::{Encoding, PaddingParams, Tokenizer, TruncationParams};

use crate::constants::{
    ENTITY_CONTINUATION_CONFIDENCE, ENTITY_GAZETTEER_MAX_WORDS, ENTITY_GAZETTEER_MIN_CHARS,
    ENTITY_GAZETTEER_MIN_DOCUMENTS, ENTITY_MAX_NAME_CHARS, ENTITY_MAX_NAME_WORDS, ENTITY_MAX_NAMES,
    ENTITY_MIN_CONFIDENCE, ENTITY_MIN_MENTIONS, ENTITY_YEAR_MAX, ENTITY_YEAR_MIN,
};
use crate::onnx::{environment, softmax, threads};

/// The model file inside the configured directory; the tokenizer and config sit beside it. This is
/// `treamyracle/indobert-ner-gold` exported to F32 ONNX by `docker/export_ner_onnx.py`, with `token_type_ids` as an
/// input. It replaced the int8 `cahya` model (ENTITY_VERSION 4), after a PyTorch-vs-ONNX agreement check.
const MODEL_FILE: &str = "onnx/model.onnx";
/// BERT's `<pad>` and `<unk>` share the same index in this tokenizer (0); padding uses the pad id.
const PAD_ID: u32 = 0;
/// BERT's limit is 512; book sentences are short, and 256 keeps a batch small without cutting real names.
const MAX_TOKENS: usize = 256;
/// Sentences per forward pass, sorted by length like `onnx::OnnxClassifier`.
const BATCH: usize = 16;
/// Sentences of 40-600 characters: below is a heading, above is a paragraph the splitter missed.
const MIN_SENTENCE_CHARS: usize = 40;
const MAX_SENTENCE_CHARS: usize = 600;

/// Organizations the model often tags from context but that are not names of an organization.
const GENERIC_ORGANIZATIONS: &[&str] = &[
    "pemerintah",
    "pemerintahan",
    "polisi",
    "kepolisian",
    "negara",
    "masyarakat",
    "rakyat",
    "publik",
    "tentara",
    "militer",
    "government",
    "police",
    "state",
    "people",
    "public",
    "army",
    "military",
];

static MODEL_PATH: LazyLock<Mutex<Option<PathBuf>>> = LazyLock::new(|| Mutex::new(None));

/// Point the extractor at a directory holding `onnx/model_quantized.onnx`, `tokenizer.json` and `config.json`.
pub fn configure(directory: &str) {
    *MODEL_PATH.lock().expect("entity model path lock") = Some(PathBuf::from(directory));
}

/// One reference name: the category the Pustaka Langka index gives it, its canonical spelling and the number of
/// documents that mention it (used only to break ties between duplicate keys).
#[derive(Debug, Clone, Copy)]
struct Known {
    category: Category,
    display: &'static str,
    documents: u32,
}

/// Names of people, organizations and places from the Pustaka Langka index (https://langka.logosid.app), an
/// independent reference for the same Indonesian rare-archive corpus. The site's Content-Signal is
/// `use=reference, ai-train=no`: this is used to match and type names, never to train a model. A known name is
/// typed and spelled by the reference; the model only supplies names the reference does not have.
static GAZETTEER: LazyLock<FxHashMap<String, Known>> = LazyLock::new(|| {
    let mut map: FxHashMap<String, Known> = FxHashMap::default();
    for line in include_str!("entities_gazetteer.tsv").lines() {
        let mut fields = line.split('\t');
        let (Some(name), Some(kind), Some(documents)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let name = match name.split_once(" (") {
            Some((base, _)) => base.trim(),
            None => name.trim(),
        };
        if name.is_empty() {
            continue;
        }
        let category = match kind {
            "person" => Category::Person,
            "organization" => Category::Organization,
            "location" => Category::Location,
            _ => continue,
        };
        let Some(key) = match_key(name) else {
            continue;
        };
        let known = Known {
            category,
            display: name,
            documents: documents.trim().parse().unwrap_or(0),
        };
        match map.get(&key) {
            Some(existing) if existing.documents >= known.documents => {}
            _ => {
                map.insert(key, known);
            }
        }
    }
    map
});

/// Function words (Indonesian, English, Dutch) that are never a name on their own. A single-word reference entry is
/// skipped for them, because a sentence-initial "Dalam ..." would otherwise count as the surname "Dalam".
static FUNCTION_WORDS: LazyLock<rustc_hash::FxHashSet<String>> = LazyLock::new(|| {
    crate::data::stopwords()
        .into_iter()
        .map(|word| fold_word(&word))
        .collect()
});

/// Whether the model files and ONNX Runtime are present. Loading is deferred to the first [`counts`] call.
pub fn available(directory: &Path) -> bool {
    directory.join(MODEL_FILE).is_file()
        && directory.join("tokenizer.json").is_file()
        && directory.join("config.json").is_file()
        && std::env::var_os("ORT_DYLIB_PATH").is_some_and(|value| !value.is_empty())
}

/// A book's entity names and sampled mention counts, already sorted and capped. `year` holds four-digit years read
/// from the model's date spans (the name is the year, e.g. `"1965"`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Counts {
    pub person: Vec<(String, u32)>,
    pub location: Vec<(String, u32)>,
    pub organization: Vec<(String, u32)>,
    pub event: Vec<(String, u32)>,
    pub law: Vec<(String, u32)>,
    pub year: Vec<(String, u32)>,
}

impl Counts {
    pub fn is_empty(&self) -> bool {
        self.person.is_empty()
            && self.location.is_empty()
            && self.organization.is_empty()
            && self.event.is_empty()
            && self.law.is_empty()
            && self.year.is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Category {
    Person,
    Location,
    Organization,
    /// `EVT`: named events ("Pemilu 2024").
    Event,
    /// `LAW`: laws and regulations ("UUD 1945").
    Law,
    /// `DAT`: dates. Only the four-digit years inside the span are kept.
    Date,
}

impl Category {
    /// Every category, in the order the remote service must be able to send them.
    pub const ALL: [Category; 6] = [
        Self::Person,
        Self::Location,
        Self::Organization,
        Self::Event,
        Self::Law,
        Self::Date,
    ];

    /// The name the remote NER service sends and the profile/store uses.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Person => "person",
            Self::Location => "location",
            Self::Organization => "organization",
            Self::Event => "event",
            Self::Law => "law",
            Self::Date => "date",
        }
    }

    /// Parse a category name; `None` for anything else.
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|category| category.as_str() == name)
    }
}

#[derive(Debug, Clone, Copy)]
enum Label {
    Start(Category),
    Inside(Category),
    Outside,
}

struct Loaded {
    session: Session,
    tokenizer: Tokenizer,
    labels: Vec<Label>,
}

/// One session for the whole process.
///
/// This used to be a `thread_local!`, which tied the session's life to the thread that first used it. The remote
/// NER service runs inference on tokio's `spawn_blocking` pool, and those threads exit after 10 s idle; the session
/// went with the thread, so the first request after every quiet spell reloaded the model (about 1.6 s with the
/// TensorRT engine already built) while the traffic in between ran in 8 ms. A process-wide session survives the
/// pool, and `preload` can build it before the first request. The mutex serialises inference, which the service
/// already does with its own permit.
static MODEL: LazyLock<Mutex<Option<Loaded>>> = LazyLock::new(|| Mutex::new(None));

/// Lock the session slot. A panic inside inference poisons the mutex but leaves the session intact, so the next
/// request takes the guard back instead of failing for the rest of the process's life.
fn model_slot() -> std::sync::MutexGuard<'static, Option<Loaded>> {
    MODEL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// True once the model session exists, i.e. the next `spans` call does not have to load anything.
pub fn loaded() -> bool {
    model_slot().is_some()
}

/// Build the model session now and run one short sentence through it, so the first real request pays for neither the
/// load nor the engine's first execution. Safe to call more than once; a second call only runs the warm-up sentence.
pub fn preload() -> Result<(), String> {
    let mut slot = model_slot();
    if slot.is_none() {
        *slot = Some(load()?);
    }
    predict(
        slot.as_mut().expect("entity model loaded"),
        &["Soekarno memproklamasikan kemerdekaan di Jakarta.".to_string()],
    )
    .map(|_| ())
}

/// Execution providers for the model session: TensorRT first, CUDA always behind it.
///
/// TensorRT compiles the graph into an engine (fp16, batch 16, sequence 1..512) and runs it at
/// ~1.7x the CUDA provider's rate on this model. It needs NVIDIA's TensorRT runtime libraries at
/// run time, so it is optional: `NER_TRT=0` turns it off, and the session builder retries with
/// CUDA alone when the provider cannot be registered. The engine is cached under
/// `NER_TRT_ENGINE_DIR` (default `<model dir>/trt`); the first run without a cached engine pays a
/// build of roughly a minute, later runs load it.
fn execution_providers(directory: &Path) -> Vec<ExecutionProviderDispatch> {
    let mut providers = Vec::new();
    #[cfg(feature = "tensorrt")]
    if std::env::var("NER_TRT").map_or(true, |value| value != "0") {
        let engines = std::env::var("NER_TRT_ENGINE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| directory.join("trt"));
        if std::fs::create_dir_all(&engines).is_ok() {
            let batch = BATCH;
            providers.push(
                TensorRT::default()
                    .with_fp16(true)
                    .with_engine_cache(true)
                    .with_engine_cache_path(engines.display().to_string())
                    .with_timing_cache(true)
                    .with_max_workspace_size(2 << 30)
                    .with_profile_min_shapes(
                        "input_ids:1x1,attention_mask:1x1,token_type_ids:1x1".to_string(),
                    )
                    .with_profile_opt_shapes(format!(
                        "input_ids:{batch}x64,attention_mask:{batch}x64,token_type_ids:{batch}x64"
                    ))
                    .with_profile_max_shapes(format!(
                        "input_ids:{batch}x{MAX_TOKENS},attention_mask:{batch}x{MAX_TOKENS},token_type_ids:{batch}x{MAX_TOKENS}"
                    ))
                    .build(),
            );
        }
    }
    providers.push(CUDA::default().build());
    providers
}

fn load() -> Result<Loaded, String> {
    let directory = MODEL_PATH
        .lock()
        .expect("entity model path lock")
        .clone()
        .ok_or_else(|| "entity model directory not configured".to_string())?;
    let config = std::fs::read_to_string(directory.join("config.json"))
        .map_err(|error| format!("entity config.json: {error}"))?;
    let json: serde_json::Value =
        serde_json::from_str(&config).map_err(|error| error.to_string())?;
    let mut pairs: Vec<(usize, Label)> = json
        .get("id2label")
        .and_then(|value| value.as_object())
        .map(|map| {
            map.iter()
                .map(|(index, label)| {
                    (
                        index.parse().unwrap_or(usize::MAX),
                        parse_label(label.as_str().unwrap_or_default()),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    pairs.sort_by_key(|pair| pair.0);
    let size = pairs.last().map_or(0, |pair| pair.0 + 1);
    let mut labels = vec![Label::Outside; size];
    for (index, label) in pairs {
        if index < labels.len() {
            labels[index] = label;
        }
    }
    let builder = || -> Result<_, String> {
        Session::builder(environment()?)
            .map_err(|error| error.to_string())?
            .with_optimization_level(GraphOptimizationLevel::Level3)
            .map_err(|error| error.to_string())?
            .with_intra_threads(threads())
            .map_err(|error| error.to_string())
    };
    let providers = execution_providers(&directory);
    let mut session_builder = match builder()?.with_execution_providers(providers.clone()) {
        Ok(builder) => builder,
        Err(error) if providers.len() > 1 => {
            // TensorRT is registered first, so a failure here is almost always its libraries
            // being absent; CUDA alone is the shipped configuration and still works.
            eprintln!("entities: TensorRT execution provider unavailable ({error}); using CUDA");
            builder()?
                .with_execution_providers([CUDA::default().build()])
                .map_err(|error| error.to_string())?
        }
        Err(error) => return Err(error.to_string()),
    };
    let session = session_builder
        .commit_from_file(directory.join(MODEL_FILE))
        .map_err(|error| format!("{MODEL_FILE}: {error}"))?;
    let mut tokenizer = Tokenizer::from_file(directory.join("tokenizer.json"))
        .map_err(|error| format!("tokenizer.json: {error}"))?;
    tokenizer
        .with_truncation(Some(TruncationParams {
            max_length: MAX_TOKENS,
            ..Default::default()
        }))
        .map_err(|error| error.to_string())?;
    tokenizer.with_padding(Some(PaddingParams {
        pad_id: PAD_ID,
        ..Default::default()
    }));
    Ok(Loaded {
        session,
        tokenizer,
        labels,
    })
}

fn parse_label(label: &str) -> Label {
    let Some((bio, name)) = label.split_once('-') else {
        return Label::Outside;
    };
    let category = match name {
        "PER" => Category::Person,
        "GPE" | "LOC" | "FAC" => Category::Location,
        "ORG" | "NOR" => Category::Organization,
        "EVT" => Category::Event,
        "LAW" => Category::Law,
        "DAT" => Category::Date,
        _ => return Label::Outside,
    };
    match bio {
        "B" => Label::Start(category),
        "I" => Label::Inside(category),
        _ => Label::Outside,
    }
}

/// Entity names with mention counts over the whole text of one book. Starts the model on first use.
pub fn counts(markup: &str) -> Result<Counts, String> {
    let sentences = book_sentences(markup);
    let mentions = spans(&sentences)?;
    Ok(summarize(&sentences, &mentions))
}

/// Raw model spans per sentence, in the input order. Starts the model on first use; this is what the remote NER
/// service exposes, and what `counts` adds the gazetteer and the aggregation to.
pub fn spans(sentences: &[String]) -> Result<Vec<Vec<Mention>>, String> {
    if sentences.is_empty() {
        return Ok(Vec::new());
    }
    let mut slot = model_slot();
    if slot.is_none() {
        *slot = Some(load()?);
    }
    predict(slot.as_mut().expect("entity model loaded"), sentences)
}

/// Aggregate raw model spans into the per-book profile: model spans are typed and spelled by the reference where it
/// knows the name, and known names the model missed in the same sentences are added. Counts are sampled mentions.
pub fn summarize(sentences: &[String], mentions: &[Vec<Mention>]) -> Counts {
    let mut names = Names::default();
    for (sentence, mentions) in sentences.iter().zip(mentions) {
        for mention in mentions {
            if let Some(surface) = sentence.get(mention.start..mention.end) {
                names.add(mention.category, surface);
            }
        }
        // Names the reference knows but the model missed, in the same sentences. A span the model already found is
        // not counted twice.
        for (category, display) in known_mentions(sentence, mentions) {
            names.add_known(category, display);
        }
    }
    names.finish()
}

/// Every sentence of the book that the model should read, in text order: the raw sentences of 40-600 characters.
///
/// Unlike the tone sample this keeps the original case and spelling (`Soekarno` stays searchable instead of becoming
/// `Sukarno`) and it does not sample: counts are mentions in the whole text. Shorter pieces are page references,
/// running headers and bibliography fragments (about 10% of the characters of a typical book); longer ones are
/// paragraphs the splitter missed (about 1.5%).
pub fn book_sentences(markup: &str) -> Vec<String> {
    crate::text::html_to_blocks(markup)
        .iter()
        .flat_map(|block| crate::text::split_sentences(block))
        .filter(|sentence| {
            (MIN_SENTENCE_CHARS..=MAX_SENTENCE_CHARS).contains(&sentence.chars().count())
        })
        .collect()
}

/// One decoded entity span, in byte offsets of its sentence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mention {
    pub category: Category,
    pub start: usize,
    pub end: usize,
}

/// One WordPiece word: its first subtoken's label/probability and the union of its subtoken offsets.
struct Word {
    id: u32,
    start: usize,
    end: usize,
    label: usize,
    probability: f32,
}

fn predict(loaded: &mut Loaded, texts: &[String]) -> Result<Vec<Vec<Mention>>, String> {
    let mut order: Vec<usize> = (0..texts.len()).collect();
    order.sort_by_key(|&index| texts[index].len());
    let mut out: Vec<Vec<Mention>> = vec![Vec::new(); texts.len()];
    for chunk in order.chunks(BATCH) {
        let batch: Vec<&str> = chunk.iter().map(|&index| texts[index].as_str()).collect();
        let encoded = loaded
            .tokenizer
            .encode_batch(batch, true)
            .map_err(|error| error.to_string())?;
        let (rows, len) = (encoded.len(), encoded[0].get_ids().len());
        let ids: Vec<i64> = encoded
            .iter()
            .flat_map(|e| e.get_ids().iter().map(|&value| i64::from(value)))
            .collect();
        let mask: Vec<i64> = encoded
            .iter()
            .flat_map(|e| e.get_attention_mask().iter().map(|&value| i64::from(value)))
            .collect();
        let types: Vec<i64> = encoded
            .iter()
            .flat_map(|e| {
                let types = e.get_type_ids();
                if types.is_empty() {
                    vec![0; len]
                } else {
                    types.iter().map(|&value| i64::from(value)).collect()
                }
            })
            .collect();
        let outputs = loaded
            .session
            .run(ort::inputs![
                "input_ids" => Tensor::from_array(([rows, len], ids)).map_err(|error| error.to_string())?,
                "attention_mask" => Tensor::from_array(([rows, len], mask)).map_err(|error| error.to_string())?,
                "token_type_ids" => Tensor::from_array(([rows, len], types)).map_err(|error| error.to_string())?,
            ])
            .map_err(|error| error.to_string())?;
        let (shape, values) = outputs[0]
            .try_extract_tensor::<f32>()
            .map_err(|error| error.to_string())?;
        let classes = shape.last().copied().unwrap_or(0).max(0) as usize;
        let sequence = shape.get(1).copied().unwrap_or(0).max(0) as usize;
        if classes == 0 || sequence != len || values.len() != rows * len * classes {
            return Err(format!(
                "unexpected entity logits shape {shape:?} for {rows} rows of {len} tokens"
            ));
        }
        for (row, &slot) in chunk.iter().enumerate() {
            let start = row * len * classes;
            out[slot] = decode(
                &encoded[row],
                &values[start..start + len * classes],
                classes,
                &loaded.labels,
            );
        }
    }
    Ok(out)
}

/// Decode one sentence's per-token logits with strict BIO rules.
///
/// The first subtoken's prediction names a word; its continuation pieces only extend the word's character span. A
/// `B-` token starts an entity when its probability reaches `ENTITY_MIN_CONFIDENCE`; `I-` extends the open entity of
/// the same category above `ENTITY_CONTINUATION_CONFIDENCE`. A stray `I-` is dropped rather than guessed.
fn decode(encoding: &Encoding, logits: &[f32], classes: usize, labels: &[Label]) -> Vec<Mention> {
    let mut words: Vec<Word> = Vec::new();
    let mut current: Option<Word> = None;
    for (index, word_id) in encoding.get_word_ids().iter().enumerate() {
        let Some(word_id) = *word_id else {
            continue;
        };
        let Some(&(start, end)) = encoding.get_offsets().get(index) else {
            continue;
        };
        let probabilities = softmax(&logits[index * classes..(index + 1) * classes]);
        let (label, probability) = probabilities
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.partial_cmp(b.1).unwrap_or(std::cmp::Ordering::Equal))
            .map(|(label, &probability)| (label, probability))
            .unwrap_or((0, 0.0));
        match &mut current {
            Some(word) if word.id == word_id => {
                word.start = word.start.min(start);
                word.end = word.end.max(end);
            }
            _ => {
                if let Some(word) = current.take() {
                    words.push(word);
                }
                current = Some(Word {
                    id: word_id,
                    start,
                    end,
                    label,
                    probability,
                });
            }
        }
    }
    if let Some(word) = current {
        words.push(word);
    }
    assemble(&words, labels)
}

/// Turn per-word predictions into non-overlapping entities. Split out from [`decode`] so the BIO rules are testable
/// without an ONNX session or a tokenizer.
fn assemble(words: &[Word], labels: &[Label]) -> Vec<Mention> {
    let mut mentions: Vec<Mention> = Vec::new();
    let mut open: Option<Mention> = None;
    let flush = |open: &mut Option<Mention>, mentions: &mut Vec<Mention>| {
        if let Some(mention) = open.take() {
            mentions.push(mention);
        }
    };
    for word in words {
        let label = labels.get(word.label).copied().unwrap_or(Label::Outside);
        match label {
            Label::Start(category) if word.probability >= ENTITY_MIN_CONFIDENCE => {
                flush(&mut open, &mut mentions);
                open = Some(Mention {
                    category,
                    start: word.start,
                    end: word.end,
                });
            }
            Label::Inside(category)
                if word.probability >= ENTITY_CONTINUATION_CONFIDENCE
                    && open.is_some_and(|mention| mention.category == category) =>
            {
                if let Some(mention) = open.as_mut() {
                    mention.end = word.end;
                }
            }
            _ => flush(&mut open, &mut mentions),
        }
    }
    flush(&mut open, &mut mentions);
    mentions
}

#[derive(Default)]
struct Names {
    entries: FxHashMap<(Category, String), FxHashMap<String, u32>>,
}

impl Names {
    /// A model span. A name the reference knows is typed and spelled from the reference, so "Soekarno" is shown as
    /// the reference's "Sukarno" and a model that calls a known place a person is corrected (this also moves "Indonesia"
    /// out of the noisy event type). A date span contributes only the four-digit years inside it.
    fn add(&mut self, category: Category, surface: &str) {
        if category == Category::Date {
            for year in years_in(surface) {
                self.insert(Category::Date, year.clone(), &year);
            }
            return;
        }
        let Some((_, display)) = normalize(surface) else {
            return;
        };
        match match_key(&display).and_then(|key| GAZETTEER.get(&key)) {
            Some(known) => self.push(known.category, known.display),
            None => self.push(category, &display),
        }
    }

    /// A mention found by the gazetteer; the display is already the reference's spelling.
    fn add_known(&mut self, category: Category, display: &str) {
        self.push(category, display);
    }

    fn push(&mut self, category: Category, display: &str) {
        let Some(key) = match_key(display) else {
            return;
        };
        if category == Category::Organization && GENERIC_ORGANIZATIONS.contains(&key.as_str()) {
            return;
        }
        self.insert(category, key, display);
    }

    fn insert(&mut self, category: Category, key: String, display: &str) {
        *self
            .entries
            .entry((category, key))
            .or_default()
            .entry(display.to_owned())
            .or_insert(0) += 1;
    }

    fn finish(self) -> Counts {
        let mut counts = Counts::default();
        for ((category, _), displays) in self.entries {
            let mentions: u32 = displays.values().sum();
            if mentions < ENTITY_MIN_MENTIONS {
                continue;
            }
            let (display, _) = displays
                .into_iter()
                .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
                .unwrap_or_default();
            let rows = match category {
                Category::Person => &mut counts.person,
                Category::Location => &mut counts.location,
                Category::Organization => &mut counts.organization,
                Category::Event => &mut counts.event,
                Category::Law => &mut counts.law,
                Category::Date => &mut counts.year,
            };
            rows.push((display, mentions));
        }
        for rows in [
            &mut counts.person,
            &mut counts.location,
            &mut counts.organization,
            &mut counts.event,
            &mut counts.law,
            &mut counts.year,
        ] {
            sort_and_cap(rows);
        }
        counts
    }
}

fn sort_and_cap(rows: &mut Vec<(String, u32)>) {
    rows.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase()))
            .then_with(|| a.0.cmp(&b.0))
    });
    rows.truncate(ENTITY_MAX_NAMES);
}

/// Four-digit years (1500-2099) inside a date span: "17 Agustus 1945" gives `1945`, "1965-1966" gives both. A number
/// with more digits around it is not a year ("125-135", "19651966", a phone number), so the digits must stand alone.
fn years_in(span: &str) -> Vec<String> {
    let bytes = span.as_bytes();
    let mut years = Vec::new();
    let mut index = 0;
    while index + 4 <= bytes.len() {
        let digits = bytes[index..index + 4].iter().all(u8::is_ascii_digit);
        let alone = (index == 0 || !bytes[index - 1].is_ascii_digit())
            && bytes
                .get(index + 4)
                .is_none_or(|next| !next.is_ascii_digit());
        if digits && alone {
            let year: u32 = span[index..index + 4].parse().unwrap_or(0);
            if (ENTITY_YEAR_MIN..=ENTITY_YEAR_MAX).contains(&year) {
                years.push(year.to_string());
            }
            index += 4;
        } else {
            index += 1;
        }
    }
    years
}

/// "Statuta Roma (2000" -> "Statuta Roma": a span that opens a bracket it never closes was cut off by the model's
/// window, and the tail ("(2000") would otherwise split one name into two rows.
fn cut_unclosed_bracket(text: &str) -> &str {
    for (open, close) in [('(', ')'), ('[', ']')] {
        if let Some(at) = text.rfind(open)
            && !text[at..].contains(close)
        {
            return text[..at].trim_end();
        }
    }
    text
}

/// A display surface and its case-folded aggregation key, or `None` for something that is not a proper name.
///
/// Lower-case spans are dropped: the model tags generic nouns (`pemerintah`, `polisi`) as organizations from context,
/// and proper names keep their case in both EPUB text and OCR. A script without case is kept.
fn normalize(surface: &str) -> Option<(String, String)> {
    let edge = |c: char| c.is_whitespace() || ".,;:!?…\"“”‘’'«»()[]{}-–—".contains(c);
    let trimmed = surface.trim_matches(edge);
    let display = cut_unclosed_bracket(trimmed)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if display.is_empty() {
        return None;
    }
    let has_lower = display.chars().any(char::is_lowercase);
    let has_upper = display.chars().any(char::is_uppercase);
    if has_lower && !has_upper {
        return None;
    }
    let key = match_key(&display)?;
    let alphabetic = key.chars().filter(|c| c.is_alphabetic()).count();
    if alphabetic < 3 || key.chars().count() > ENTITY_MAX_NAME_CHARS {
        return None;
    }
    Some((key, display))
}

/// Matching key of a name: case-folded, punctuation removed, old spelling folded to modern, words joined by spaces.
///
/// Folding `oe -> u`, `dj -> j`, `tj -> c`, `nj -> ny`, `sj -> sy` and `ch -> kh` makes the OCR's "Soekarno" and the
/// reference's "Sukarno" one key. A bare `j -> y` rule is NOT applied: modern names use `j` legitimately.
fn match_key(name: &str) -> Option<String> {
    let words: Vec<String> = name
        .split_whitespace()
        .map(fold_word)
        .filter(|word| !word.is_empty())
        .collect();
    if words.is_empty() || words.len() > ENTITY_MAX_NAME_WORDS {
        return None;
    }
    let key = words.join(" ");
    (key.chars().filter(|c| c.is_alphabetic()).count() >= ENTITY_GAZETTEER_MIN_CHARS).then_some(key)
}

fn fold_word(word: &str) -> String {
    let chars: Vec<char> = word
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect();
    let mut out = String::with_capacity(chars.len());
    let mut index = 0;
    while index < chars.len() {
        let pair: String = chars[index..(index + 2).min(chars.len())].iter().collect();
        let replacement = match pair.as_str() {
            "dj" => Some("j"),
            "tj" => Some("c"),
            "nj" => Some("ny"),
            "sj" => Some("sy"),
            "ch" => Some("kh"),
            "oe" => Some("u"),
            _ => None,
        };
        match replacement {
            Some(text) => {
                out.push_str(text);
                index += 2;
            }
            None => {
                out.push(chars[index]);
                index += 1;
            }
        }
    }
    out
}

/// Reference names inside one sentence, except spans the model already reported.
fn known_mentions(sentence: &str, covered: &[Mention]) -> Vec<(Category, &'static str)> {
    let tokens: Vec<(usize, usize)> = crate::text::TOKEN
        .find_iter(sentence)
        .map(|found| (found.start(), found.end()))
        .collect();
    let folded: Vec<String> = tokens
        .iter()
        .map(|&(start, end)| fold_word(&sentence[start..end]))
        .collect();
    let mut found = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        let (start, _) = tokens[index];
        let uppercase = sentence[start..]
            .chars()
            .next()
            .is_some_and(char::is_uppercase);
        let mut matched = None;
        if uppercase {
            let longest = ENTITY_GAZETTEER_MAX_WORDS.min(tokens.len() - index);
            for words in (1..=longest).rev() {
                let key = folded[index..index + words].join(" ");
                if key.chars().filter(|c| c.is_alphabetic()).count() < ENTITY_GAZETTEER_MIN_CHARS {
                    continue;
                }
                let Some(known) = GAZETTEER.get(&key) else {
                    continue;
                };
                if words == 1
                    && (known.documents < ENTITY_GAZETTEER_MIN_DOCUMENTS
                        || FUNCTION_WORDS.contains(&key))
                {
                    continue;
                }
                matched = Some((words, known));
                break;
            }
        }
        match matched {
            Some((words, known)) => {
                let end = tokens[index + words - 1].1;
                let overlaps = covered
                    .iter()
                    .any(|mention| start < mention.end && mention.start < end);
                if !overlaps {
                    found.push((known.category, known.display));
                }
                index += words;
            }
            None => index += 1,
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn word(id: u32, start: usize, end: usize, label: usize, probability: f32) -> Word {
        Word {
            id,
            start,
            end,
            label,
            probability,
        }
    }

    fn labels() -> Vec<Label> {
        vec![
            Label::Outside,
            Label::Start(Category::Person),
            Label::Inside(Category::Person),
            Label::Start(Category::Location),
            Label::Start(Category::Organization),
        ]
    }

    fn decode_words(words: &[Word]) -> Vec<Mention> {
        assemble(words, &labels())
    }

    #[test]
    fn labels_map_the_profile_categories_and_drop_the_rest() {
        assert!(matches!(
            parse_label("B-PER"),
            Label::Start(Category::Person)
        ));
        assert!(matches!(
            parse_label("I-GPE"),
            Label::Inside(Category::Location)
        ));
        assert!(matches!(
            parse_label("B-FAC"),
            Label::Start(Category::Location)
        ));
        assert!(matches!(
            parse_label("I-NOR"),
            Label::Inside(Category::Organization)
        ));
        assert!(matches!(
            parse_label("B-EVT"),
            Label::Start(Category::Event)
        ));
        assert!(matches!(parse_label("I-LAW"), Label::Inside(Category::Law)));
        assert!(matches!(parse_label("B-DAT"), Label::Start(Category::Date)));
        for dropped in [
            "B-MON", "B-PRC", "B-QTY", "B-CRD", "B-ORD", "B-TIM", "B-PRD", "B-WOA", "B-LAN",
            "B-REG", "O",
        ] {
            assert!(matches!(parse_label(dropped), Label::Outside), "{dropped}");
        }
    }

    #[test]
    fn every_category_round_trips_through_its_service_name() {
        for category in Category::ALL {
            assert_eq!(Category::parse(category.as_str()), Some(category));
        }
        assert_eq!(Category::parse("quantity"), None);
    }

    #[test]
    fn a_date_span_gives_only_standalone_years() {
        assert_eq!(years_in("17 Agustus 1945"), ["1945"]);
        assert_eq!(years_in("1965-1966"), ["1965", "1966"]);
        assert_eq!(
            years_in("tahun 1998, 1999 dan 2004"),
            ["1998", "1999", "2004"]
        );
        // Longer digit runs, page ranges and out-of-range numbers are not years.
        assert!(years_in("19651966").is_empty());
        assert!(years_in("125-135").is_empty());
        assert!(years_in("0612345678901").is_empty());
        assert!(years_in("1499").is_empty());
        assert!(years_in("2100").is_empty());
        assert!(years_in("Januari").is_empty());
    }

    #[test]
    fn events_laws_and_years_are_counted_apart_and_a_cut_off_bracket_is_trimmed() {
        let mut names = Names::default();
        for _ in 0..2 {
            names.add(Category::Event, "Pemilu Serentak 2024");
            names.add(Category::Law, "Statuta Roma (2000");
        }
        names.add(Category::Law, "Statuta Roma");
        names.add(Category::Law, "pasal 5"); // lower case, dropped like any lower-case name
        names.add(Category::Date, "17 Agustus 1945");
        names.add(Category::Date, "1945");
        names.add(Category::Date, "Agustus 1946"); // seen once: below the minimum
        let counts = names.finish();
        assert_eq!(counts.event, vec![("Pemilu Serentak 2024".to_string(), 2)]);
        assert_eq!(counts.law, vec![("Statuta Roma".to_string(), 3)]);
        assert_eq!(counts.year, vec![("1945".to_string(), 2)]);
        assert!(
            counts.person.is_empty()
                && counts.location.is_empty()
                && counts.organization.is_empty()
        );
    }

    #[test]
    fn the_reference_wins_over_the_model_for_a_known_name_typed_as_an_event() {
        // "Indonesia" is tagged EVT in real text; the reference knows it as a place, so it is counted there.
        let mut names = Names::default();
        names.add(Category::Event, "Indonesia");
        names.add(Category::Event, "Indonesia");
        let counts = names.finish();
        assert!(counts.event.is_empty(), "{counts:?}");
        assert_eq!(counts.location, vec![("Indonesia".to_string(), 2)]);
    }

    #[test]
    fn bio_keeps_confident_names_and_drops_low_confidence_or_stray_pieces() {
        let words = [
            word(0, 0, 8, 1, 0.91),   // B-PER Soekarno
            word(1, 9, 14, 2, 0.70),  // I-PER Hatta
            word(2, 15, 19, 3, 0.20), // low-confidence B-LOC
            word(3, 20, 27, 2, 0.90), // stray I-PER
            word(4, 28, 35, 3, 0.88), // B-LOC Jakarta
        ];
        let mentions = decode_words(&words);
        assert_eq!(
            mentions,
            vec![
                Mention {
                    category: Category::Person,
                    start: 0,
                    end: 14
                },
                Mention {
                    category: Category::Location,
                    start: 28,
                    end: 35
                }
            ]
        );
    }

    #[test]
    fn aggregation_merges_case_variants_and_hides_one_off_names() {
        // "Soekarno" is spelled "Sukarno" in the reference, so both variants merge onto that name.
        let mut names = Names::default();
        names.add(Category::Person, "Soekarno");
        names.add(Category::Person, "SOEKARNO");
        names.add(Category::Person, "Soekarno");
        names.add(Category::Person, "Hatta");
        names.add(Category::Organization, "pemerintah");
        assert_eq!(names.finish().person, vec![("Sukarno".to_string(), 3)]);
        let mut names = Names::default();
        names.add(Category::Organization, "pemerintah");
        names.add(Category::Organization, "Pemerintah");
        assert!(names.finish().is_empty());
    }

    #[test]
    fn the_reference_types_spells_and_rescues_known_names() {
        // "Sukarno" is a person in the reference; the model's "location" label must not win (two mentions clear the
        // minimum-count gate).
        let mut names = Names::default();
        names.add(Category::Location, "Sukarno");
        names.add(Category::Location, "Sukarno");
        let counts = names.finish();
        assert_eq!(counts.person, vec![("Sukarno".to_string(), 2)]);
        assert!(counts.location.is_empty());

        // A name the model missed is found in the sentence, but only in its proper-noun case.
        let sentence = "Kartini menulis surat kepada Belanda tentang pendidikan.";
        let found = known_mentions(sentence, &[]);
        assert!(
            found
                .iter()
                .any(|&(category, name)| category == Category::Person && name == "Kartini"),
            "{found:?}"
        );
        assert!(
            found
                .iter()
                .any(|&(category, name)| category == Category::Location && name == "Belanda"),
            "{found:?}"
        );
        assert!(known_mentions("kartini menulis surat.", &[]).is_empty());

        // A span the model already reported is not counted again by the reference scan.
        let covered = [Mention {
            category: Category::Person,
            start: 0,
            end: 7,
        }];
        assert!(
            !known_mentions(sentence, &covered)
                .iter()
                .any(|&(_, name)| name == "Kartini")
        );
    }

    #[test]
    fn old_spelling_folds_to_the_reference_key() {
        assert_eq!(match_key("Soekarno"), Some("sukarno".to_string()));
        assert_eq!(match_key("Tjokroaminoto"), Some("cokroaminoto".to_string()));
        assert_eq!(match_key("Moh. Yamin"), Some("moh yamin".to_string()));
        assert!(
            known_mentions("Sukarno berbicara di Jakarta.", &[])
                .iter()
                .any(|&(_, name)| name == "Sukarno")
        );
    }

    #[test]
    fn a_sentence_initial_common_word_is_not_a_name() {
        // "Dalam" is a one-document surname in the index; as the first word of a sentence it must not count.
        let found = known_mentions("Dalam perjalanan itu Sukarno berbicara.", &[]);
        assert!(!found.iter().any(|&(_, name)| name == "Dalam"), "{found:?}");
        assert!(
            found.iter().any(|&(_, name)| name == "Sukarno"),
            "{found:?}"
        );
    }

    #[test]
    fn the_gazetteer_is_the_langka_index() {
        let count = |category: Category| {
            GAZETTEER
                .values()
                .filter(|known| known.category == category)
                .count()
        };
        assert!(
            count(Category::Person) > 3000,
            "{}",
            count(Category::Person)
        );
        assert!(
            count(Category::Organization) > 2000,
            "{}",
            count(Category::Organization)
        );
        assert!(
            count(Category::Location) > 1000,
            "{}",
            count(Category::Location)
        );
        assert_eq!(
            GAZETTEER.get("sukarno").map(|known| known.category),
            Some(Category::Person)
        );
    }

    #[test]
    fn a_name_needs_letters_and_a_sane_length() {
        assert!(normalize("123").is_none());
        assert!(normalize("ab").is_none());
        assert!(normalize("Kartini").is_some());
        assert!(normalize(&"a".repeat(ENTITY_MAX_NAME_CHARS + 1)).is_none());
        assert_eq!(
            normalize("\"Jakarta\""),
            Some(("jakarta".to_string(), "Jakarta".to_string()))
        );
    }

    #[test]
    fn every_sentence_is_read_in_order_and_short_or_very_long_ones_are_skipped() {
        let mut markup = String::new();
        for index in 0..300 {
            markup.push_str(&format!(
                "<p>Soekarno berbicara tentang kemerdekaan Indonesia pada tahun 1945 di Jakarta nomor {index}.</p>"
            ));
            markup.push_str("<p>Pendek.</p>");
        }
        markup.push_str(&format!("<p>{}.</p>", "kata ".repeat(200)));
        let sentences = book_sentences(&markup);
        assert_eq!(sentences.len(), 300, "no sampling: all of them, once");
        assert!(sentences[0].ends_with("nomor 0."));
        assert!(sentences[299].ends_with("nomor 299."));
        assert!(
            sentences
                .iter()
                .all(|sentence| sentence.starts_with("Soekarno"))
        );
    }

    /// End-to-end model check, gated on files that only the Docker build provides:
    /// `NER_TEST_MODEL_ROOT=<dir>` plus `ORT_DYLIB_PATH=<libonnxruntime.so>`.
    #[test]
    fn real_model_finds_known_people_places_and_organizations() {
        let Some(root) = std::env::var_os("NER_TEST_MODEL_ROOT") else {
            return;
        };
        if std::env::var_os("ORT_DYLIB_PATH").is_none() {
            return;
        }
        configure(&root.to_string_lossy());
        let markup = "<p>Soekarno dan Mohammad Hatta memproklamasikan kemerdekaan Indonesia di Jakarta pada 1945.</p>\
                      <p>Soekarno kembali ke Jakarta dan Partai Komunis Indonesia dibentuk di Semarang.</p>\
                      <p>Partai Komunis Indonesia tumbuh saat Soekarno memimpin Indonesia dari Jakarta.</p>";
        let counts = counts(markup).expect("entity model ran");
        assert!(
            counts.person.iter().any(|(name, _)| name == "Soekarno"),
            "{counts:?}"
        );
        assert!(
            counts.location.iter().any(|(name, _)| name == "Jakarta"),
            "{counts:?}"
        );
        assert!(
            counts
                .organization
                .iter()
                .any(|(name, _)| name.contains("Partai Komunis Indonesia")),
            "{counts:?}"
        );
    }
}
