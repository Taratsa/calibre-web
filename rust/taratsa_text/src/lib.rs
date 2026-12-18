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

pub use constants::{ANALYSIS_VERSION, SENTENCE_TONE_VERSION, TOKEN_CACHE_VERSION};
