//! Every HTTPS client of the shipped crates is built from `ish_models::transport::client_builder`: one made
//! another way would not trust the roots `SSL_CERT_FILE` and `SSL_CERT_DIR` name on macOS and Windows.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use std::path::{Path, PathBuf};

fn sources(folder: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            sources(&path, out);
        } else if path.extension().is_some_and(|kind| kind == "rs") {
            out.push(path);
        }
    }
}

/// `text` without its unit tests, which reach servers of their own: the modules at the top level, wherever they lie in
/// the file, each up to the first line that is its closing brace.
fn shipped(text: &str) -> String {
    let mut kept = String::new();
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        let tests = |next: &&str| next.starts_with("mod ") && next.ends_with('{');
        if line == "#[cfg(test)]" && lines.peek().is_some_and(tests) {
            lines.by_ref().find(|line| *line == "}");
        } else {
            kept.push_str(line);
            kept.push('\n');
        }
    }
    kept
}

#[test]
fn every_client_starts_from_the_builder_that_reads_the_named_roots() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut found = Vec::new();
    let mut clients = 0;
    for name in [
        "ish-caps",
        "ish-cli",
        "ish-code",
        "ish-core",
        "ish-engine",
        "ish-models",
        "ish-server",
    ] {
        let mut files = Vec::new();
        sources(&crates.join(name).join("src"), &mut files);
        assert!(!files.is_empty(), "{name}");
        for file in files {
            if file
                .file_stem()
                .unwrap()
                .to_string_lossy()
                .ends_with("tests")
            {
                continue;
            }
            let text = std::fs::read_to_string(&file).unwrap();
            let text = shipped(&text);
            clients += text.matches("client_builder()").count();
            for (index, line) in text.lines().enumerate() {
                let made = [
                    "Client::builder()",
                    "Client::new()",
                    "Client::default()",
                    "ClientBuilder::new()",
                ]
                .iter()
                .any(|made| line.contains(made));
                if made && !line.contains("let mut builder = Client::builder();") {
                    found.push(format!("{}:{}: {line}", file.display(), index + 1));
                }
            }
        }
    }
    assert!(found.is_empty(), "{found:#?}");
    assert!(clients > 0, "this test sees no client");
}
