//! Every flag the documentation names for `ish code` is one its parser takes.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_code::cli::parse_options_from;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Flags of other programs that the same pages name: cargo, uv, npm, git, `ish run`, `ish-server`, a hook's and a
/// server's own, and the repository's scripts.
const OTHER_PROGRAMS: &[&str] = &[
    "--all-targets",
    "--directory",
    "--example",
    "--extra",
    "--features",
    "--git-dir",
    "--global",
    "--host",
    "--ish",
    "--limit",
    "--locked",
    "--no-default-features",
    "--path",
    "--port",
    "--prefix",
    "--release",
    "--require-complete",
    "--require-surface-complete",
    "--sdk",
    "--stdin",
    "--stdio",
    "--strict",
    "--tarball",
    "--task",
    "--ui-dir",
];

fn markdown(folder: &Path, pages: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            markdown(&path, pages);
        } else if path.extension().is_some_and(|extension| extension == "md") {
            pages.push(path);
        }
    }
}

/// The `--flags` that `text` names.
fn flags(text: &str) -> impl Iterator<Item = &str> {
    let in_a_flag = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
    text.split(move |c: char| !in_a_flag(c)).filter(|word| {
        let name = word.strip_prefix("--").unwrap_or_default();
        name.starts_with(|c: char| c.is_ascii_lowercase()) && !word.ends_with('-')
    })
}

fn taken(flag: &str) -> bool {
    let args = ["run", flag].map(String::from);
    !matches!(parse_options_from(args.into_iter()), Err(error) if error.starts_with("unknown argument"))
}

#[test]
fn every_documented_flag_is_one_the_parser_takes() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut pages = vec![root.join("README.md")];
    markdown(&root.join("crates/ish-code/docs"), &mut pages);
    for entry in std::fs::read_dir(root.join("crates")).unwrap() {
        let readme = entry.unwrap().path().join("README.md");
        if readme.exists() {
            pages.push(readme);
        }
    }
    let mut unknown = BTreeSet::new();
    for page in &pages {
        let text = std::fs::read_to_string(page).unwrap();
        for flag in flags(&text) {
            if !OTHER_PROGRAMS.contains(&flag) && !taken(flag) {
                unknown.insert(format!("{flag} in {}", page.display()));
            }
        }
    }
    assert!(pages.len() > 15, "{pages:?}");
    assert!(unknown.is_empty(), "{unknown:#?}");
    assert!(!taken("--no-planner") && taken("--planner"));
}
