//! Embeds the source files listed in `settings_sources.txt` so `ish code settings` can resolve each entry's marker to
//! `file:line` without a source tree at run time. Files that do not exist (a package built outside the workspace)
//! are left out and their entries are reported unresolved.

use std::fmt::Write as _;
use std::path::PathBuf;

fn main() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let workspace = manifest.join("../..");
    let list = std::fs::read_to_string(manifest.join("settings_sources.txt")).unwrap_or_default();
    println!("cargo:rerun-if-changed=settings_sources.txt");
    let mut out = String::from("pub static EMBEDDED_SOURCES: &[(&str, &str)] = &[\n");
    for line in list
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
    {
        let path = workspace.join(line);
        if let Ok(path) = path.canonicalize() {
            println!("cargo:rerun-if-changed={}", path.display());
            let _ = writeln!(
                out,
                "    ({:?}, include_str!({:?})),",
                line,
                path.display().to_string()
            );
        }
    }
    out.push_str("];\n");
    let dest = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("embedded_sources.rs");
    std::fs::write(dest, out).unwrap();
}
