//! The Rust sources as text: which types serialise, and what each call site writes into an error's `details`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Every non-test source file of the runtime crates (not the generated `ish-harness`), as `(crate, path, text)`, the text
/// without its `#[cfg(test)] mod` blocks and comments.
pub fn runtime_sources() -> Vec<(String, PathBuf, String)> {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut found = Vec::new();
    let mut names: Vec<_> = std::fs::read_dir(crates)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name != "ish-harness")
        .collect();
    names.sort();
    for name in names {
        let mut folders = vec![crates.join(&name).join("src")];
        while let Some(folder) = folders.pop() {
            let Ok(entries) = std::fs::read_dir(&folder) else {
                continue;
            };
            for entry in entries {
                let path = entry.unwrap().path();
                let file = path.file_name().unwrap().to_str().unwrap().to_string();
                if path.is_dir() {
                    if file != "tests" {
                        folders.push(path);
                    }
                } else if file.ends_with(".rs") && !file.ends_with("tests.rs") {
                    let text = std::fs::read_to_string(&path).unwrap();
                    found.push((name.clone(), path, without_tests(&without_comments(&text))));
                }
            }
        }
    }
    assert!(found.len() > 100, "only {} source files found", found.len());
    found
}

/// The byte after the string, raw string or character literal starting at `at`, when one starts there.
fn literal_end(bytes: &[u8], at: usize) -> Option<usize> {
    let word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    match bytes[at] {
        b'"' => {
            let mut end = at + 1;
            while bytes[end] != b'"' {
                end += if bytes[end] == b'\\' { 2 } else { 1 };
            }
            Some(end + 1)
        }
        b'r' if at == 0 || !word(bytes[at - 1]) || bytes[at - 1] == b'b' => {
            let hashes = bytes[at + 1..].iter().take_while(|b| **b == b'#').count();
            if bytes.get(at + 1 + hashes) != Some(&b'"') {
                return None;
            }
            let close = [b"\"".to_vec(), vec![b'#'; hashes]].concat();
            let body = at + 2 + hashes;
            let length = bytes[body..]
                .windows(close.len())
                .position(|window| window == close)?;
            Some(body + length + close.len())
        }
        // A character, not a lifetime.
        b'\'' => match bytes.get(at + 1)? {
            b'\\' => {
                let length = bytes[at + 3..].iter().position(|b| *b == b'\'')?;
                Some(at + 3 + length + 1)
            }
            first => {
                let width = match first {
                    0..=0x7f => 1,
                    0xc0..=0xdf => 2,
                    0xe0..=0xef => 3,
                    _ => 4,
                };
                (bytes.get(at + 1 + width) == Some(&b'\'')).then_some(at + 2 + width)
            }
        },
        _ => None,
    }
}

fn without_comments(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut kept = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if let Some(end) = literal_end(bytes, at) {
            kept.extend_from_slice(&bytes[at..end]);
            at = end;
        } else if bytes[at..].starts_with(b"//") {
            while at < bytes.len() && bytes[at] != b'\n' {
                at += 1;
            }
        } else if bytes[at..].starts_with(b"/*") {
            at += 2;
            while !bytes[at..].starts_with(b"*/") {
                at += 1;
            }
            at += 2;
        } else {
            kept.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8(kept).unwrap()
}

/// The offset just after the bracket that closes the one at `open`.
pub fn closing(text: &str, open: usize) -> usize {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut at = open;
    loop {
        if let Some(end) = literal_end(bytes, at) {
            at = end;
            continue;
        }
        match bytes[at] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                depth -= 1;
                if depth == 0 {
                    return at + 1;
                }
            }
            _ => {}
        }
        at += 1;
    }
}

fn without_tests(text: &str) -> String {
    let mut kept = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("#[cfg(test)]") {
        let after = &rest[start + "#[cfg(test)]".len()..];
        let item = after.trim_start();
        let end = after.len() - item.len();
        let is_module = item
            .trim_start_matches("pub(crate) ")
            .trim_start_matches("pub ")
            .starts_with("mod ");
        let brace = item.find('{').unwrap_or(usize::MAX);
        let semicolon = item.find(';').unwrap_or(usize::MAX);
        kept.push_str(&rest[..start]);
        rest = if is_module && brace < semicolon {
            &after[closing(after, end + brace)..]
        } else {
            after
        };
    }
    kept.push_str(rest);
    kept
}

/// `crate::Type` of every struct or enum that derives `Serialize` or `Deserialize`.
pub fn serialised_types() -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    for (krate, path, text) in runtime_sources() {
        for (start, _) in text.match_indices("#[derive(") {
            let open = start + "#[derive".len();
            let end = closing(&text, open);
            if !text[open..end].contains("Serialize") && !text[open..end].contains("Deserialize") {
                continue;
            }
            // Past the rest of this attribute and any others, then `pub(crate) struct Name`.
            let mut rest = text[end..].trim_start_matches(']').trim_start();
            while rest.starts_with("#[") {
                rest = rest[closing(rest, 1)..].trim_start();
            }
            if rest.starts_with("pub(") {
                rest = &rest[closing(rest, 3)..];
            }
            let mut words = rest.split(|c: char| !c.is_alphanumeric() && c != '_');
            let name = loop {
                match words.next() {
                    Some("struct" | "enum") => break words.next().unwrap(),
                    Some("" | "pub") => {}
                    other => panic!("{}: a derive on {other:?}", path.display()),
                }
            };
            // a macro's `$name`: its uses are named below
            if !name.is_empty() {
                found.insert(format!("{krate}::{name}"));
            }
        }
        for (start, matched) in text.match_indices("words! {") {
            let name = text[start + matched.len()..].split('{').next().unwrap();
            let name = name.split_whitespace().last().unwrap();
            if name.starts_with(char::is_uppercase) {
                found.insert(format!("{krate}::{name}"));
            }
        }
    }
    found
}

/// The member names of the struct `name`, those of its flattened members' types among them, as its source says.
pub fn fields_with_flattened(name: &str) -> BTreeSet<String> {
    let head = format!("struct {name} {{");
    let sources = runtime_sources();
    let text = sources
        .iter()
        .find_map(|(_, _, text)| text.split_once(&head));
    let body = text.unwrap_or_else(|| panic!("no source has {head}")).1;
    let body = body.split_once("\n}").unwrap().0;
    let mut names = BTreeSet::new();
    let mut attributes = String::new();
    for line in body.lines().map(str::trim) {
        if line.starts_with("#[serde(") {
            attributes.push_str(line);
        } else if let Some((field, kind)) =
            line.strip_prefix("pub ").and_then(|l| l.split_once(": "))
        {
            if attributes.contains("flatten") {
                names.extend(fields_with_flattened(kind.trim_end_matches(',')));
            } else {
                let renamed = attributes.split_once("rename = \"").map(|(_, rest)| rest);
                let renamed = renamed.map(|rest| rest.split_once('"').unwrap().0);
                names.insert(renamed.unwrap_or(field).to_string());
            }
            attributes.clear();
        }
    }
    names
}

/// One place that writes an error's `details`.
#[derive(Debug)]
pub struct DetailsSite {
    /// `crate/file.rs` below `src`.
    pub file: String,
    /// The error code, when the call site names it.
    pub code: Option<String>,
    /// The member names, when the details are an object literal.
    pub members: Option<Vec<String>>,
    pub text: String,
}

/// The string literals before a `:` at the top level of the object literal `{...}` that starts `object`.
fn literal_members(object: &str) -> Vec<String> {
    let bytes = object.as_bytes();
    let mut members = Vec::new();
    let mut at = 1;
    while bytes[at] != b'}' {
        if let Some(end) = literal_end(bytes, at) {
            if object[end..].trim_start().starts_with(':') {
                members.push(object[at + 1..end - 1].to_string());
            }
            at = end;
        } else if matches!(bytes[at], b'(' | b'[' | b'{') {
            at = closing(object, at);
        } else {
            at += 1;
        }
    }
    members
}

fn snake(name: &str) -> String {
    let mut text = String::new();
    for character in name.chars() {
        if character.is_uppercase() && !text.is_empty() {
            text.push('_');
        }
        text.push(character.to_ascii_lowercase());
    }
    text
}

/// Every call of `with_details` and `coded_error_with_details` in the runtime crates.
pub fn details_sites() -> Vec<DetailsSite> {
    let mut sites = Vec::new();
    for (krate, path, text) in runtime_sources() {
        let path = path.to_str().unwrap().replace('\\', "/");
        let file = format!("{krate}/{}", path.rsplit_once("/src/").unwrap().1);
        for (start, _) in text.match_indices("with_details(") {
            let head = text[..start].trim_end_matches("coded_error_");
            if head.trim_end().ends_with("fn")
                || text[..start].ends_with('_') && head.len() == start
            {
                continue;
            }
            let open = start + "with_details".len();
            let arguments = &text[open + 1..closing(&text, open) - 1];
            let code = if head.len() < start {
                let first = arguments.trim_start();
                first
                    .starts_with('"')
                    .then(|| first[1..].split('"').next().unwrap().to_string())
            } else {
                // The error the method is called on: the nearest constructor before it.
                let before = &text[start.saturating_sub(900).max(floor(&text, start))..start];
                [
                    before.rfind("UiErrorCode::").map(|at| {
                        let name: String = before[at + "UiErrorCode::".len()..]
                            .chars()
                            .take_while(|c| c.is_alphanumeric())
                            .collect();
                        (at, snake(&name))
                    }),
                    constructor(before, "bad(", "invalid_request"),
                    constructor(before, "invalid_request(", "invalid_request"),
                    constructor(before, "invalid_argument(", "invalid_argument"),
                    constructor(before, "conflict(", "conflict"),
                    constructor(before, "forbidden(", "forbidden"),
                ]
                .into_iter()
                .flatten()
                .max()
                .map(|(_, code)| code)
            };
            let members = arguments.find("json!(").and_then(|at| {
                let object = arguments[at + "json!(".len()..].trim_start();
                object.starts_with('{').then(|| literal_members(object))
            });
            sites.push(DetailsSite {
                file: file.clone(),
                code,
                members,
                text: arguments.split_whitespace().collect::<Vec<_>>().join(" "),
            });
        }
    }
    sites
}

/// The last call of `name` in `before`, and the error code it makes.
fn constructor(before: &str, name: &str, code: &str) -> Option<(usize, String)> {
    before.rfind(name).map(|at| (at, code.to_string()))
}

/// Where the function around `at` starts, so a neighbour's code is not taken.
fn floor(text: &str, at: usize) -> usize {
    text[..at].rfind("fn ").unwrap_or(0)
}
