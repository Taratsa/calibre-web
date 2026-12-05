//! Build-time inputs: page templates embedded from `src/templates/`.

fn main() {
    println!("cargo:rerun-if-changed=src/templates/readpdf.html");
    println!("cargo:rerun-if-changed=src/templates/read.html");
    println!("cargo:rerun-if-changed=templates/admin_dashboard.html");
}
