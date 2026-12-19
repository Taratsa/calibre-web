//! Corpus text analysis and sentence tone: a plain Rust library used by `rust/backend`.

pub mod classifier;
pub mod constants;
pub mod corpus;
pub mod data;
pub mod emotions;
pub mod entities;
mod onnx;
pub(crate) mod orthography;
mod sentiment;
pub mod text;
pub mod token_cache;
pub mod tone;
pub mod value;

/// The process-wide ONNX Runtime environment (`ORT_DYLIB_PATH`), shared with other crates that run ONNX sessions: ONNX
/// Runtime allows one environment per process.
pub fn onnx_environment() -> Result<&'static ort::environment::Environment, String> {
    onnx::environment()
}

pub use constants::{ANALYSIS_VERSION, SENTENCE_TONE_VERSION, TOKEN_CACHE_VERSION};
