//! Embeds the source files listed in `settings_sources.txt` so `ish code settings` can resolve each entry's marker to
//! `file:line` without a source tree at run time. The files are found from this package's own folder
//! (`src/source_paths.rs`), so a build from a packaged crate (`cargo install`) embeds them as a build in a checkout does.
//! A file this build does not have is left out and its entries are reported unresolved.

use std::fmt::Write as _;
use std::path::PathBuf;

#[path = "src/source_paths.rs"]
mod source_paths;

fn main() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let package = std::env::var("CARGO_PKG_NAME").unwrap();
    let version = std::env::var("CARGO_PKG_VERSION").unwrap();
    let list = std::fs::read_to_string(manifest.join("settings_sources.txt")).unwrap_or_default();
    println!("cargo:rerun-if-changed=settings_sources.txt");
    println!("cargo:rerun-if-changed=src/source_paths.rs");
    let mut out = String::from("pub static EMBEDDED_SOURCES: &[(&str, &str)] = &[\n");
    for (line, path) in source_paths::embedded(&manifest, &package, &version, &list) {
        println!("cargo:rerun-if-changed={}", path.display());
        let _ = writeln!(
            out,
            "    ({:?}, include_str!({:?})),",
            line,
            path.display().to_string()
        );
    }
    out.push_str("];\n");
    let dest = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("embedded_sources.rs");
    std::fs::write(dest, out).unwrap();
}
