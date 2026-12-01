//! Corpus text analysis and sentence tone. The crate is plain Rust (`rlib`, used by `rust/backend`); with the default
//! feature `python` it is also the PyO3 module `taratsa_text` (`cdylib`, built by maturin).

pub mod classifier;
pub mod constants;
pub mod corpus;
pub mod data;
pub mod emotions;
mod onnx;
mod orthography;
mod sentiment;
pub mod text;
pub mod tone;
pub mod value;

#[cfg(feature = "python")]
mod python;
pub use constants::{ANALYSIS_VERSION, SENTENCE_TONE_VERSION};
