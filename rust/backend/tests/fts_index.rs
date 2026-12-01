//! Real-input parity of `fts_index::ensure_fresh` with Flask's `_rebuild_fts_index`.
//!
//! Ignored by default: set `FTS_PARITY_DIR` to a directory holding copies `metadata.db` and `rust_app.db` (never the
//! live files). It prints the rebuilt row count and fingerprint for the Python comparison.

use std::path::PathBuf;
use taratsa_backend::fts_index::ensure_fresh;

#[test]
#[ignore = "needs FTS_PARITY_DIR with copies of the real databases"]
fn rebuild_on_a_copy_of_the_real_catalog() {
    let dir = PathBuf::from(std::env::var("FTS_PARITY_DIR").expect("FTS_PARITY_DIR"));
    let started = std::time::Instant::now();
    let count = ensure_fresh(&dir.join("rust_app.db"), &dir.join("metadata.db")).unwrap();
    println!("rebuilt {count} books in {:?}", started.elapsed());
    let started = std::time::Instant::now();
    assert_eq!(
        ensure_fresh(&dir.join("rust_app.db"), &dir.join("metadata.db")).unwrap(),
        count
    );
    println!("fresh check {:?}", started.elapsed());
}
