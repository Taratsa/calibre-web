//! The PyO3 module `taratsa_text` (feature `python`): a thin binding over the crate's pure Rust types.

use std::collections::HashSet;

use pyo3::prelude::*;
use pyo3::types::PyDict;

use crate::corpus::{BatchDocument, Builder, LanguageWords, SentimentConfig};
use crate::value::Value;
use crate::{classifier, emotions, tone};

/// A statistics value as Python objects. `int_keys` turns the keys of the top-level map (book and author ids) back
/// into ints, which is what the Python builder returned.
fn to_python(py: Python<'_>, value: &Value, int_keys: bool) -> PyResult<Py<PyAny>> {
    use pyo3::IntoPyObjectExt;
    use pyo3::types::PyList;
    match value {
        Value::Null => Ok(py.None()),
        Value::Bool(flag) => flag.into_py_any(py),
        Value::Int(number) => number.into_py_any(py),
        Value::Float(number) => number.into_py_any(py),
        Value::Str(text) => text.into_py_any(py),
        Value::List(items) => {
            let converted = items
                .iter()
                .map(|item| to_python(py, item, false))
                .collect::<PyResult<Vec<_>>>()?;
            Ok(PyList::new(py, converted)?.into_any().unbind())
        }
        Value::Map(map) => {
            let dict = PyDict::new(py);
            for (key, item) in &map.0 {
                let item = to_python(py, item, false)?;
                if int_keys {
                    let id: i64 = key
                        .parse()
                        .map_err(|_| pyo3::exceptions::PyValueError::new_err(key.clone()))?;
                    dict.set_item(id, item)?;
                } else {
                    dict.set_item(key, item)?;
                }
            }
            Ok(dict.into_any().unbind())
        }
    }
}

#[pyclass(name = "CorpusBuilder", module = "taratsa_text")]
struct PyCorpusBuilder {
    builder: Builder,
}

#[pymethods]
impl PyCorpusBuilder {
    /// `stopwords` and `sentiment` are passed in by `cps/text_analysis.py`, which owns the data files; the crate never
    /// loads config.
    #[new]
    fn new(
        stopwords: HashSet<String>,
        sentiment: SentimentConfig,
        language: LanguageWords,
    ) -> Self {
        Self {
            builder: Builder::new(
                stopwords.into_iter().map(Box::from).collect(),
                sentiment,
                language,
            ),
        }
    }

    /// Add one document (reader HTML); False when it holds no words. The parser and counters run with the GIL
    /// released, so a long build does not stall the gevent web loop.
    #[pyo3(signature = (markup, book_format, book_id=None, authors=None, languages=None))]
    fn add(
        &mut self,
        py: Python<'_>,
        markup: String,
        book_format: String,
        book_id: Option<i64>,
        authors: Option<Vec<(i64, String)>>,
        languages: Option<Vec<String>>,
    ) -> PyResult<bool> {
        let authors = authors.unwrap_or_default();
        let languages = languages.unwrap_or_default();
        Ok(py.detach(|| {
            self.builder
                .add(&markup, &book_format, book_id, &authors, &languages)
        }))
    }

    /// Add a batch of `(markup, book_format, book_id, authors, languages)` documents; returns, per document, whether
    /// it held words. Tokenizing runs on several threads without the GIL; counting stays serial and in order, so the
    /// result equals calling `add` for each document in turn.
    #[allow(clippy::type_complexity)]
    fn add_many(
        &mut self,
        py: Python<'_>,
        documents: Vec<(String, String, Option<i64>, Vec<(i64, String)>, Vec<String>)>,
    ) -> PyResult<Vec<bool>> {
        let batch: Vec<BatchDocument> = documents
            .into_iter()
            .map(
                |(markup, book_format, book_id, authors, languages)| BatchDocument {
                    markup,
                    book_format,
                    book_id,
                    authors,
                    languages,
                },
            )
            .collect();
        Ok(py.detach(|| self.builder.add_many(&batch)))
    }

    fn result(&self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
        self.builder
            .result()
            .map(|map| to_python(py, &Value::Map(map), false))
            .transpose()
    }

    /// Documents successfully added (books with cached text and at least one word).
    fn documents(&self) -> usize {
        self.builder.document_count()
    }

    /// Per-book profiles. The similarity pass (the slow half) runs without the GIL; the dicts need it.
    fn book_text(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let similar = py.detach(|| self.builder.similar_books());
        to_python(py, &Value::Map(self.builder.book_text(similar)), true)
    }

    fn author_text(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        to_python(py, &Value::Map(self.builder.author_text()), true)
    }
}

/// The tuning constants, so Python re-exports them instead of keeping a second copy that can drift.
#[pyfunction]
fn settings(py: Python<'_>) -> PyResult<Py<PyDict>> {
    use crate::constants as c;
    let values = PyDict::new(py);
    values.set_item("CORPUS_WORDS", c::CORPUS_WORDS)?;
    values.set_item("CORPUS_NGRAMS", c::CORPUS_NGRAMS)?;
    values.set_item("CLOUD_WORDS", c::CLOUD_WORDS)?;
    values.set_item("CLOUD_MIN_LENGTH", c::CLOUD_MIN_LENGTH)?;
    values.set_item("BOOK_WORDS", c::BOOK_WORDS)?;
    values.set_item("BOOK_WORD_MIN_COUNT", c::BOOK_WORD_MIN_COUNT)?;
    values.set_item("BOOK_WORDS_MIN_SHOWN", c::BOOK_WORDS_MIN_SHOWN)?;
    values.set_item("BOOK_CANDIDATES", c::BOOK_CANDIDATES)?;
    values.set_item("BOOK_PHRASES", c::BOOK_PHRASES)?;
    values.set_item("BOOK_PHRASE_MIN_COUNT", c::BOOK_PHRASE_MIN_COUNT)?;
    values.set_item("BOOK_PHRASES_MIN_SHOWN", c::BOOK_PHRASES_MIN_SHOWN)?;
    values.set_item("AUTHOR_WORDS", c::AUTHOR_WORDS)?;
    values.set_item("AUTHOR_MIN_BOOKS", c::AUTHOR_MIN_BOOKS)?;
    values.set_item("AUTHOR_WORD_MIN_BOOKS", c::AUTHOR_WORD_MIN_BOOKS)?;
    values.set_item("AUTHOR_WORD_MIN_SHARE", c::AUTHOR_WORD_MIN_SHARE)?;
    values.set_item("AUTHOR_WORDS_MIN_SHOWN", c::AUTHOR_WORDS_MIN_SHOWN)?;
    values.set_item(
        "AUTHOR_PLACEHOLDERS",
        crate::corpus::AUTHOR_PLACEHOLDERS
            .iter()
            .copied()
            .collect::<Vec<_>>(),
    )?;
    values.set_item("SIMILAR_BOOKS", c::SIMILAR_BOOKS)?;
    values.set_item("SIMILAR_BOOKS_MIN_SHOWN", c::SIMILAR_BOOKS_MIN_SHOWN)?;
    values.set_item("SIMILAR_MIN_SCORE", c::SIMILAR_MIN_SCORE)?;
    values.set_item("SIMILAR_MAX_SCORE", c::SIMILAR_MAX_SCORE)?;
    values.set_item("SIMILAR_MAX_DOCUMENT_SHARE", c::SIMILAR_MAX_DOCUMENT_SHARE)?;
    values.set_item("MIN_NGRAM_COUNT", c::MIN_NGRAM_COUNT)?;
    values.set_item("MTLD_THRESHOLD", c::MTLD_THRESHOLD)?;
    values.set_item("MTLD_MIN_TOKENS", c::MTLD_MIN_TOKENS)?;
    values.set_item("MAX_NGRAM_ENTRIES", c::MAX_NGRAM_ENTRIES)?;
    values.set_item("LENGTH_BIN_EDGES", c::LENGTH_BIN_EDGES.to_vec())?;
    values.set_item("SENTIMENT_MIN_HITS", c::SENTIMENT_MIN_HITS)?;
    values.set_item("SENTIMENT_EMOTION_MIN_HITS", c::SENTIMENT_EMOTION_MIN_HITS)?;
    values.set_item("SENTIMENT_TREND_BUCKETS", c::SENTIMENT_TREND_BUCKETS)?;
    values.set_item("SENTIMENT_SAMPLE", c::SENTIMENT_SAMPLE)?;
    values.set_item("SENTIMENT_SAMPLE_MIN", c::SENTIMENT_SAMPLE_MIN)?;
    Ok(values.unbind())
}

/// Split reader HTML into whitespace-normalised text blocks (paragraphs, headings, list items, rows).
#[pyfunction]
fn html_to_blocks(markup: &str) -> Vec<String> {
    crate::text::html_to_blocks(markup)
}

/// Point the sentence classifier at its model directory (`model.safetensors`, `tokenizer.json`, `config.json`).
#[pyfunction]
fn configure_sentiment_model(directory: &str) {
    classifier::configure(directory);
}

/// Point the emotion classifier at its per-language model directories ("id", "en").
#[pyfunction]
fn configure_emotion_models(id: &str, en: &str) {
    emotions::configure("id", id);
    emotions::configure("en", en);
}

/// The spelling system a text is written in: `modern`, `soewandi` or `van_ophuijsen`.
#[pyfunction]
fn spelling_of(markup: &str) -> &'static str {
    classifier::spelling_name(markup)
}

/// Scores books with the transformer models and keeps `sentiment_sentences.json` up to date. The Python seam
/// (`cps/sentiment_store.py`) reads the OCR cache and reports progress; sampling, inference, the emotion rules,
/// calibration and the store file all live here.
#[pyclass(name = "ToneScorer", module = "taratsa_text")]
struct PyToneScorer {
    scorer: tone::Scorer,
}

#[pymethods]
impl PyToneScorer {
    #[new]
    fn new(store_path: String, language: LanguageWords) -> Self {
        Self {
            scorer: tone::Scorer::new(store_path.into(), language),
        }
    }

    /// Sample and queue one book's markup; False when it has too few usable sentences. Model work runs without the GIL.
    fn add(
        &mut self,
        py: Python<'_>,
        book_id: i64,
        markup: String,
        languages: Vec<String>,
    ) -> PyResult<bool> {
        py.detach(|| self.scorer.add(book_id, &markup, &languages))
            .map_err(pyo3::exceptions::PyRuntimeError::new_err)
    }

    /// Books scored so far in this run.
    fn scored(&self) -> usize {
        self.scorer.scored()
    }

    /// Flush the last batch, write the store, and return how many books got a record in this run.
    fn finish(&mut self, py: Python<'_>) -> PyResult<usize> {
        py.detach(|| self.scorer.finish())
            .map_err(pyo3::exceptions::PyRuntimeError::new_err)
    }
}

#[pymodule]
fn taratsa_text(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<PyCorpusBuilder>()?;
    module.add_class::<PyToneScorer>()?;
    module.add_function(wrap_pyfunction!(html_to_blocks, module)?)?;
    module.add_function(wrap_pyfunction!(settings, module)?)?;
    module.add_function(wrap_pyfunction!(configure_sentiment_model, module)?)?;
    module.add_function(wrap_pyfunction!(spelling_of, module)?)?;
    module.add_function(wrap_pyfunction!(configure_emotion_models, module)?)?;
    Ok(())
}
