//! Build-time inputs: the two reader page templates are embedded by `src/reader.rs` / `src/epub_page.rs`
//! (`include_str!` from `src/templates/`), so a template change rebuilds.

fn main() {
    println!("cargo:rerun-if-changed=src/templates/readpdf.html");
    println!("cargo:rerun-if-changed=src/templates/read.html");
}
