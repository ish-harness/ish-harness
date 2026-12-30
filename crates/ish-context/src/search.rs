use crate::walk::files_inside;
use ish_data_plane::folder_file::{open_in, Unread};
use parking_lot::RwLock;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::Arc;

#[derive(Default)]
struct Bm25Inner {
    corpus: Vec<Vec<String>>,
    metadata: Vec<Value>,
    doc_lengths: Vec<usize>,
    doc_freqs: HashMap<String, usize>,
    postings: HashMap<String, HashMap<usize, usize>>,
}

#[derive(Clone, Default)]
pub struct Bm25Index {
    pub k1: f64,
    pub b: f64,
    inner: Arc<RwLock<Bm25Inner>>,
}

impl Bm25Index {
    pub fn new(k1: f64, b: f64) -> Self {
        Self {
            k1,
            b,
            inner: Arc::new(RwLock::new(Bm25Inner::default())),
        }
    }

    pub fn tokenize(text: &str) -> Vec<String> {
        text.to_lowercase()
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect()
    }

    pub fn add_document(&self, text: &str) -> usize {
        self.add_document_with_metadata(text, Value::Null)
    }

    /// Add a document and keep its portable JSON metadata beside the Rust-owned
    /// corpus entry. Metadata is indexed atomically with the document so host
    /// SDKs do not need a parallel ID-to-metadata table.
    pub fn add_document_with_metadata(&self, text: &str, metadata: Value) -> usize {
        let tokens = Self::tokenize(text);
        let doc_len = tokens.len();
        let mut term_frequencies = HashMap::new();
        for token in &tokens {
            *term_frequencies.entry(token.clone()).or_insert(0) += 1;
        }

        let mut inner = self.inner.write();
        let idx = inner.corpus.len();
        inner.corpus.push(tokens);
        inner.metadata.push(metadata);
        inner.doc_lengths.push(doc_len);
        for (token, term_frequency) in term_frequencies {
            *inner.doc_freqs.entry(token.clone()).or_insert(0) += 1;
            inner
                .postings
                .entry(token)
                .or_default()
                .insert(idx, term_frequency);
        }
        idx
    }

    pub fn num_docs(&self) -> usize {
        self.inner.read().corpus.len()
    }

    pub fn search(&self, query: &str, top_k: usize) -> Vec<(usize, f64)> {
        let q_tokens = Self::tokenize(query);
        let inner = self.inner.read();
        let num_docs = inner.corpus.len();
        if q_tokens.is_empty() || num_docs == 0 {
            return Vec::new();
        }
        let total_len: usize = inner.doc_lengths.iter().sum();
        let avg_doc_len = (total_len as f64 / num_docs as f64).max(1.0);

        let mut scores = vec![0.0_f64; num_docs];
        for qt in &q_tokens {
            let Some(&df) = inner.doc_freqs.get(qt) else {
                continue;
            };
            let idf = ((num_docs as f64 - df as f64 + 0.5) / (df as f64 + 0.5) + 1.0).ln();
            let Some(term_postings) = inner.postings.get(qt) else {
                continue;
            };
            for (&doc_id, &term_frequency) in term_postings {
                let tf = term_frequency as f64;
                let denom = tf
                    + self.k1
                        * (1.0 - self.b
                            + self.b * (inner.doc_lengths[doc_id] as f64 / avg_doc_len));
                scores[doc_id] += idf * (tf * (self.k1 + 1.0)) / denom;
            }
        }

        let mut ranked: Vec<(usize, f64)> = scores
            .into_iter()
            .enumerate()
            .filter(|&(_, s)| s > 0.0)
            .collect();
        ranked.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        ranked.truncate(top_k);
        ranked
    }

    /// Search and return the Rust-owned metadata associated with each hit.
    pub fn search_with_metadata(&self, query: &str, top_k: usize) -> Vec<(usize, f64, Value)> {
        self.search(query, top_k)
            .into_iter()
            .map(|(doc_id, score)| {
                let metadata = self
                    .inner
                    .read()
                    .metadata
                    .get(doc_id)
                    .cloned()
                    .unwrap_or(Value::Null);
                (doc_id, score, metadata)
            })
            .collect()
    }
}

#[cfg(test)]
mod bm25_index_tests {
    use super::Bm25Index;

    fn scan_reference(
        documents: &[&str],
        query: &str,
        top_k: usize,
        k1: f64,
        b: f64,
    ) -> Vec<(usize, f64)> {
        let corpus = documents
            .iter()
            .map(|doc| Bm25Index::tokenize(doc))
            .collect::<Vec<_>>();
        let query_tokens = Bm25Index::tokenize(query);
        let count = corpus.len();
        if count == 0 || query_tokens.is_empty() {
            return Vec::new();
        }
        let lengths = corpus.iter().map(Vec::len).collect::<Vec<_>>();
        let avg_len = (lengths.iter().sum::<usize>() as f64 / count as f64).max(1.0);
        let mut scores = vec![0.0; count];
        for query_token in query_tokens {
            let df = corpus
                .iter()
                .filter(|doc| doc.iter().any(|token| token == &query_token))
                .count();
            if df == 0 {
                continue;
            }
            let idf = ((count as f64 - df as f64 + 0.5) / (df as f64 + 0.5) + 1.0).ln();
            for (doc_id, doc) in corpus.iter().enumerate() {
                let tf = doc.iter().filter(|token| *token == &query_token).count() as f64;
                if tf > 0.0 {
                    let denom = tf + k1 * (1.0 - b + b * (lengths[doc_id] as f64 / avg_len));
                    scores[doc_id] += idf * (tf * (k1 + 1.0)) / denom;
                }
            }
        }
        let mut ranked = scores
            .into_iter()
            .enumerate()
            .filter(|&(_, score)| score > 0.0)
            .collect::<Vec<_>>();
        ranked.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        ranked.truncate(top_k);
        ranked
    }

    fn assert_same_scores(actual: &[(usize, f64)], expected: &[(usize, f64)]) {
        assert_eq!(actual.len(), expected.len());
        for ((actual_id, actual_score), (expected_id, expected_score)) in
            actual.iter().zip(expected)
        {
            assert_eq!(actual_id, expected_id);
            assert!((actual_score - expected_score).abs() < 1e-12);
        }
    }

    #[test]
    fn postings_search_matches_full_scan_with_repeated_query_terms_and_ties() {
        let documents = [
            "rust agent rust",
            "agent harness",
            "rust harness agent",
            "unrelated document",
            "agent rust",
        ];
        let index = Bm25Index::new(1.5, 0.75);
        for document in documents {
            index.add_document(document);
        }

        for (query, top_k) in [("rust agent", 10), ("rust rust agent", 3), ("missing", 5)] {
            assert_same_scores(
                &index.search(query, top_k),
                &scan_reference(&documents, query, top_k, 1.5, 0.75),
            );
        }
    }

    #[test]
    fn metadata_is_stored_and_returned_by_the_rust_owned_corpus() {
        let index = Bm25Index::new(1.5, 0.75);
        let first = serde_json::json!({"source": "runbook", "revision": 3});
        let second = serde_json::json!({"source": "incident"});

        assert_eq!(
            index.add_document_with_metadata("router deployment", first.clone()),
            0
        );
        assert_eq!(
            index.add_document_with_metadata("router incident", second.clone()),
            1
        );
        assert_eq!(
            index.search_with_metadata("deployment", 5),
            vec![(0, index.search("deployment", 5)[0].1, first)]
        );
        assert_eq!(index.search_with_metadata("incident", 5)[0].2, second);
    }

    #[test]
    fn postings_index_tracks_documents_added_after_search_and_clones() {
        let index = Bm25Index::new(1.5, 0.75);
        index.add_document("rust agent");
        assert_eq!(index.search("rust", 10).len(), 1);

        let clone = index.clone();
        assert_eq!(clone.add_document("rust rust tool"), 1);
        assert_same_scores(
            &index.search("rust", 10),
            &scan_reference(&["rust agent", "rust rust tool"], "rust", 10, 1.5, 0.75),
        );
    }
}

#[derive(Clone, Debug)]
pub struct LwwEntry {
    pub value_json: String,
    pub timestamp: f64,
    pub node_id: String,
}

#[derive(Clone, Default)]
pub struct LwwScratchpad {
    pub node_id: String,
    store: Arc<RwLock<HashMap<String, LwwEntry>>>,
}

impl LwwScratchpad {
    pub fn new(node_id: &str) -> Self {
        Self {
            node_id: node_id.to_string(),
            store: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub fn set(&self, key: &str, value_json: &str, timestamp: f64) {
        self.store.write().insert(
            key.to_string(),
            LwwEntry {
                value_json: value_json.to_string(),
                timestamp,
                node_id: self.node_id.clone(),
            },
        );
    }

    /// Validate and canonicalize a JSON value before storing it. Bindings use
    /// this entry point so unsupported host values cannot silently stringify.
    pub fn set_json(&self, key: &str, value_json: &str, timestamp: f64) -> Result<(), String> {
        if !timestamp.is_finite() {
            return Err("scratchpad timestamp must be finite".into());
        }
        let value: serde_json::Value = serde_json::from_str(value_json)
            .map_err(|error| format!("scratchpad value must be finite JSON: {error}"))?;
        let canonical = ish_data_plane::canonical_json::to_string(&value);
        self.set(key, &canonical, timestamp);
        Ok(())
    }

    pub fn get(&self, key: &str) -> Option<String> {
        self.store.read().get(key).map(|e| e.value_json.clone())
    }

    pub fn export_entries(&self) -> HashMap<String, (String, f64, String)> {
        self.store
            .read()
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    (v.value_json.clone(), v.timestamp, v.node_id.clone()),
                )
            })
            .collect()
    }

    pub fn merge_entry(&self, key: &str, value_json: &str, timestamp: f64, node_id: &str) {
        let _ = self.merge_entry_if_newer(key, value_json, timestamp, node_id);
    }

    pub fn merge_entry_if_newer(
        &self,
        key: &str,
        value_json: &str,
        timestamp: f64,
        node_id: &str,
    ) -> bool {
        let mut store = self.store.write();
        let should_update = match store.get(key) {
            None => true,
            Some(loc) => {
                timestamp > loc.timestamp
                    || (timestamp == loc.timestamp && node_id > loc.node_id.as_str())
            }
        };
        if should_update {
            store.insert(
                key.to_string(),
                LwwEntry {
                    value_json: value_json.to_string(),
                    timestamp,
                    node_id: node_id.to_string(),
                },
            );
            true
        } else {
            false
        }
    }

    pub fn merge_entry_json_if_newer(
        &self,
        key: &str,
        value_json: &str,
        timestamp: f64,
        node_id: &str,
    ) -> Result<bool, String> {
        if !timestamp.is_finite() {
            return Err("scratchpad timestamp must be finite".into());
        }
        let value: serde_json::Value = serde_json::from_str(value_json)
            .map_err(|error| format!("scratchpad value must be finite JSON: {error}"))?;
        let canonical = ish_data_plane::canonical_json::to_string(&value);
        Ok(self.merge_entry_if_newer(key, &canonical, timestamp, node_id))
    }
}

pub fn parse_skill_markdown(content: &str) -> (HashMap<String, serde_json::Value>, String) {
    let Some((opening, after_opening)) = content.split_once("\n") else {
        return (HashMap::new(), content.to_string());
    };
    if opening.trim_start_matches('\u{feff}').trim() != "---" {
        return (HashMap::new(), content.to_string());
    }
    let mut closing = None;
    let mut offset = 0;
    for line in after_opening.split_inclusive('\n') {
        let marker = line.trim_end_matches(['\r', '\n']).trim();
        if marker == "---" {
            closing = Some((
                &after_opening[..offset],
                &after_opening[offset + line.len()..],
            ));
            break;
        }
        offset += line.len();
    }
    let Some((frontmatter, body)) = closing else {
        return (HashMap::new(), content.to_string());
    };

    let metadata = match serde_yaml::from_str::<serde_yaml::Value>(frontmatter)
        .ok()
        .and_then(|value| serde_json::to_value(value).ok())
        .and_then(|value| value.as_object().cloned())
    {
        Some(object) => object.into_iter().collect(),
        None => return (HashMap::new(), content.to_string()),
    };
    (metadata, body.trim().to_string())
}

const IGNORED_DIRS: &[&str] = &[
    ".git",
    ".venv",
    "venv",
    "target",
    "build",
    "dist",
    "__pycache__",
    ".pytest_cache",
    ".cargo",
    "node_modules",
];

fn left_out_of_fingerprints(name: &str) -> bool {
    name.starts_with('.') || IGNORED_DIRS.contains(&name)
}

/// The SHA-256 of the file `name` of the folder `base`. Only a regular file that lies in the folder once every link is
/// resolved, and never with a wait ([`open_in`]).
fn hash_file(base: &Path, name: &Path) -> Result<String, Unread> {
    Ok(hash_in_blocks(open_in(base, name)?)?)
}

/// The SHA-256 of `reader`, read a block at a time: a file of any size takes the same memory.
fn hash_in_blocks(mut reader: impl std::io::Read) -> std::io::Result<String> {
    let mut hasher = Sha256::new();
    let mut block = vec![0; 64 * 1024];
    loop {
        match reader.read(&mut block) {
            Ok(0) => return Ok(hex::encode(hasher.finalize())),
            Ok(read) => hasher.update(&block[..read]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

/// The SHA-256 of up to `max_files` files of `base_dir`, by their names from it. Links are
/// followed within `base_dir` only, and a real folder is looked into once.
pub fn capture_environment_fingerprint(
    base_dir: &str,
    max_files: usize,
) -> HashMap<String, String> {
    let base = Path::new(base_dir);
    let mut hashes = HashMap::new();
    let Ok(real_base) = ish_data_plane::paths::canonicalize(base) else {
        return hashes;
    };
    if max_files == 0 {
        return hashes;
    }
    files_inside(&real_base, base, left_out_of_fingerprints, &mut |path| {
        if let Ok(rel) = path.strip_prefix(base) {
            let Ok(hash) = hash_file(&real_base, rel) else {
                return ControlFlow::Continue(());
            };
            // Keys use `/` on every platform so fingerprints compare across hosts.
            let key = rel
                .components()
                .map(|part| part.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            hashes.insert(key, hash);
        }
        if hashes.len() < max_files {
            ControlFlow::Continue(())
        } else {
            ControlFlow::Break(())
        }
    });
    hashes
}

pub fn verify_environment_integrity(
    expected: &HashMap<String, String>,
    base_dir: &str,
) -> HashMap<String, (String, String)> {
    let base = Path::new(base_dir);
    let mut drift = HashMap::new();
    for (rel_p, exp_h) in expected {
        let p = base.join(rel_p);
        if !p.exists() {
            drift.insert(rel_p.clone(), (exp_h.clone(), "DELETED".to_string()));
        } else {
            // A file that cannot be read, or a folder in its place, is not the file expected.
            let cur =
                hash_file(base, Path::new(rel_p)).unwrap_or_else(|_| "UNREADABLE".to_string());
            if &cur != exp_h {
                drift.insert(rel_p.clone(), (exp_h.clone(), cur));
            }
        }
    }
    drift
}

#[cfg(test)]
mod hash_tests {
    use super::{hash_in_blocks, Digest, Sha256};
    use std::io::Read;

    /// Refuses to be read into more than a block.
    struct Blocks(usize);

    impl Read for Blocks {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            assert!(buffer.len() <= 64 * 1024, "{}", buffer.len());
            let read = buffer.len().min(self.0);
            buffer[..read].fill(b'a');
            self.0 -= read;
            Ok(read)
        }
    }

    #[test]
    fn a_large_file_is_hashed_a_block_at_a_time() {
        let expected = hex::encode(Sha256::digest(vec![b'a'; 1_000_000]));
        assert_eq!(hash_in_blocks(Blocks(1_000_000)).unwrap(), expected);
    }
}

#[cfg(test)]
mod scratchpad_json_tests {
    use super::LwwScratchpad;

    #[test]
    fn scratchpad_json_entry_points_validate_and_canonicalize_values() {
        let scratchpad = LwwScratchpad::new("node-a");
        scratchpad
            .set_json("k", r#"{"z":2,"a":[true,null]}"#, 1.0)
            .unwrap();
        assert_eq!(
            scratchpad.get("k").as_deref(),
            Some(r#"{"a":[true,null],"z":2}"#)
        );
        assert!(scratchpad.set_json("bad", "NaN", 2.0).is_err());
        assert!(scratchpad.set_json("bad", "null", f64::NAN).is_err());
        assert!(scratchpad
            .merge_entry_json_if_newer("bad", "{}", f64::INFINITY, "node-b")
            .is_err());
        assert!(scratchpad
            .merge_entry_json_if_newer("k", "false", 2.0, "node-b")
            .unwrap());
        assert_eq!(scratchpad.get("k").as_deref(), Some("false"));
        assert!(scratchpad
            .merge_entry_json_if_newer("k", "\"tie-winner\"", 2.0, "node-z")
            .unwrap());
        assert!(!scratchpad
            .merge_entry_json_if_newer("k", "\"tie-loser\"", 2.0, "node-y")
            .unwrap());
        assert_eq!(scratchpad.get("k").as_deref(), Some("\"tie-winner\""));
    }
}

#[cfg(test)]
mod skill_markdown_tests {
    use super::parse_skill_markdown;

    #[test]
    fn parses_nested_yaml_frontmatter_and_preserves_markdown_body() {
        let markdown = "---\nname: review\ntags:\n  - rust\n  - safety\nmetadata:\n  enabled: true\n  retries: 3\n---\n# Instructions\nRun checks.";
        let (metadata, body) = parse_skill_markdown(markdown);

        assert_eq!(metadata["name"], "review");
        assert_eq!(metadata["tags"][0], "rust");
        assert_eq!(metadata["metadata"]["enabled"], true);
        assert_eq!(metadata["metadata"]["retries"], 3);
        assert_eq!(body, "# Instructions\nRun checks.");
    }

    #[test]
    fn malformed_or_unclosed_frontmatter_is_left_as_body() {
        for markdown in ["---\nname: [unterminated\n---\nbody", "---\nname: no-close"] {
            let (metadata, body) = parse_skill_markdown(markdown);
            assert!(metadata.is_empty());
            assert_eq!(body, markdown);
        }
    }
}

#[cfg(test)]
mod integrity_tests {
    use super::{capture_environment_fingerprint, verify_environment_integrity};

    #[test]
    fn a_folder_in_the_place_of_a_file_is_drift() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.txt");
        std::fs::write(&file, "one").unwrap();
        let base = dir.path().to_str().unwrap();
        let expected = capture_environment_fingerprint(base, 10);
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        let drift = verify_environment_integrity(&expected, base);
        assert_eq!(drift["config.txt"].1, "UNREADABLE");
    }
}

#[cfg(all(test, unix))]
mod confined_fingerprint_tests {
    use super::{capture_environment_fingerprint, verify_environment_integrity};
    use std::sync::mpsc;
    use std::time::Duration;

    /// A file of a fingerprint that became a pipe, or a link out of the folder, is not read through; the read of
    /// a pipe fails the test after a minute instead of holding it.
    #[test]
    fn a_file_that_became_a_pipe_or_a_link_out_is_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        std::fs::create_dir(&base).unwrap();
        std::fs::write(base.join("pipe"), "one").unwrap();
        std::fs::write(base.join("out"), "two").unwrap();
        std::fs::write(dir.path().join("elsewhere"), "two").unwrap();
        let base_text = base.to_str().unwrap().to_string();
        let expected = capture_environment_fingerprint(&base_text, 10);
        std::fs::remove_file(base.join("pipe")).unwrap();
        let status = std::process::Command::new("mkfifo")
            .arg(base.join("pipe"))
            .status()
            .unwrap();
        assert!(status.success());
        std::fs::remove_file(base.join("out")).unwrap();
        std::os::unix::fs::symlink("../elsewhere", base.join("out")).unwrap();
        let (done, result) = mpsc::channel();
        std::thread::spawn(move || done.send(verify_environment_integrity(&expected, &base_text)));
        let drift = result
            .recv_timeout(Duration::from_secs(60))
            .expect("no pipe is waited for");
        for name in ["pipe", "out"] {
            assert_eq!(drift[name].1, "UNREADABLE", "{name}");
        }
    }
}
