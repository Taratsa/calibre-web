//! Where the `pdf_render` child process (`src/bin/pdf_render.rs`) is.

use std::path::PathBuf;

/// The renderer built beside the running program (test binaries run a few levels below, under `deps/` or `build/`),
/// else the one on `PATH`.
pub(crate) fn program() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| {
            exe.ancestors()
                .skip(1)
                .take(5)
                .map(|directory| directory.join("pdf_render"))
                .find(|candidate| candidate.is_file())
        })
        .unwrap_or_else(|| "pdf_render".into())
}
