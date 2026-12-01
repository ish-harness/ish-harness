use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::Arc;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MemoryEntry {
    pub key: String,
    pub content: String,
    pub scope: String,
}

#[derive(Clone)]
pub struct MemoryStore {
    state: Arc<RwLock<MemoryState>>,
    default_scope: String,
}

#[derive(Default)]
struct MemoryState {
    entries: Vec<MemoryEntry>,
    by_key: HashMap<String, Vec<usize>>,
    by_scoped_key: HashMap<(String, String), usize>,
    by_trigram: HashMap<String, HashSet<usize>>,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::with_default_scope("agent")
    }

    pub fn with_default_scope(default_scope: impl Into<String>) -> Self {
        Self {
            state: Arc::new(RwLock::new(MemoryState::default())),
            default_scope: default_scope.into(),
        }
    }

    pub fn default_scope(&self) -> &str {
        &self.default_scope
    }

    pub fn export_entries(&self) -> Vec<MemoryEntry> {
        self.state.read().entries.clone()
    }

    pub fn import_entries(&self, entries: Vec<MemoryEntry>) {
        self.clear();
        for entry in entries {
            self.store(&entry.scope, &entry.key, &entry.content);
        }
    }

    pub fn store(&self, scope: &str, key: &str, content: &str) {
        let mut state = self.state.write();
        let scoped_key = (scope.to_string(), key.to_string());
        if let Some(&index) = state.by_scoped_key.get(&scoped_key) {
            let old_terms = searchable_trigrams(&state.entries[index]);
            for term in old_terms {
                if let Some(postings) = state.by_trigram.get_mut(&term) {
                    postings.remove(&index);
                    if postings.is_empty() {
                        state.by_trigram.remove(&term);
                    }
                }
            }
            state.entries[index].content = content.to_string();
            // Keep the key-level recency index aligned with the latest write,
            // including an update to an existing scoped entry.
            if let Some(indices) = state.by_key.get_mut(key) {
                indices.retain(|candidate| *candidate != index);
                indices.push(index);
            }
            for term in searchable_trigrams(&state.entries[index]) {
                state.by_trigram.entry(term).or_default().insert(index);
            }
        } else {
            let index = state.entries.len();
            let entry = MemoryEntry {
                key: key.to_string(),
                content: content.to_string(),
                scope: scope.to_string(),
            };
            state.by_key.entry(key.to_string()).or_default().push(index);
            state.by_scoped_key.insert(scoped_key, index);
            for term in searchable_trigrams(&entry) {
                state.by_trigram.entry(term).or_default().insert(index);
            }
            state.entries.push(entry);
        }
    }

    pub fn get(&self, key: &str, scope: Option<&str>) -> Option<String> {
        let state = self.state.read();
        let index = if let Some(scope) = scope {
            state
                .by_scoped_key
                .get(&(scope.to_string(), key.to_string()))
                .copied()
        } else {
            state
                .by_key
                .get(key)
                // An unscoped lookup should return the most recently stored
                // value for a key. Scoped entries remain independently
                // addressable through the explicit `scope` argument.
                .and_then(|indices| indices.last())
                .copied()
        }?;
        state.entries.get(index).map(|entry| entry.content.clone())
    }

    pub fn search(&self, query: &str, scope: Option<&str>) -> Vec<MemoryEntry> {
        let q = query.to_lowercase();
        let state = self.state.read();
        let candidates = if q.chars().count() >= 3 {
            let grams = trigrams(&q);
            let postings = grams
                .iter()
                .filter_map(|gram| state.by_trigram.get(gram))
                .min_by_key(|posting| posting.len());
            match postings {
                Some(postings) => {
                    let mut indices = postings
                        .iter()
                        .copied()
                        .filter(|index| {
                            grams.iter().all(|gram| {
                                state
                                    .by_trigram
                                    .get(gram)
                                    .is_some_and(|posting| posting.contains(index))
                            })
                        })
                        .collect::<Vec<_>>();
                    indices.sort_unstable();
                    indices
                }
                None => Vec::new(),
            }
        } else {
            (0..state.entries.len()).collect()
        };

        candidates
            .into_iter()
            .filter_map(|index| state.entries.get(index))
            .filter(|entry| {
                scope.is_none_or(|scope| entry.scope == scope)
                    && (entry.content.to_lowercase().contains(&q)
                        || entry.key.to_lowercase().contains(&q))
            })
            .cloned()
            .collect()
    }

    pub fn recall_formatted(&self, query: &str, scope: Option<&str>) -> String {
        self.search(query, scope)
            .into_iter()
            .map(|e| format!("[{}] {}: {}", e.scope.to_uppercase(), e.key, e.content))
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn get_system_prompt_block(&self) -> String {
        let state = self.state.read();
        let list = &state.entries;
        if list.is_empty() {
            return String::new();
        }
        let mut keys = list
            .iter()
            .map(|entry| (entry.key.clone(), entry.scope.clone()))
            .collect::<Vec<_>>();
        keys.sort();
        let keys = keys
            .into_iter()
            .map(|(key, _)| format!("`{key}`"))
            .collect::<Vec<_>>();
        format!(
            "[Available Memories ({} items): {}. Use `recall_memory` to fetch details.]",
            list.len(),
            keys.join(", ")
        )
    }

    pub fn clear(&self) {
        *self.state.write() = MemoryState::default();
    }
}

impl Default for MemoryStore {
    fn default() -> Self {
        Self::new()
    }
}

fn searchable_trigrams(entry: &MemoryEntry) -> HashSet<String> {
    let mut terms = trigrams(&entry.key.to_lowercase());
    terms.extend(trigrams(&entry.content.to_lowercase()));
    terms
}

fn trigrams(text: &str) -> HashSet<String> {
    let chars = text.chars().collect::<Vec<_>>();
    chars
        .windows(3)
        .map(|window| window.iter().collect())
        .collect()
}

#[derive(Clone)]
pub struct AgentsMdMemory {
    pub path: String,
    pub store: MemoryStore,
    pitfalls: Arc<RwLock<Vec<(String, String)>>>,
}

impl AgentsMdMemory {
    /// Select the instruction-file path from the shared SDK options. `file_path`
    /// is the compatibility alias and takes precedence when non-empty.
    pub fn from_paths(path: Option<&str>, file_path: Option<&str>) -> Self {
        let selected = file_path
            .filter(|value| !value.is_empty())
            .or_else(|| path.filter(|value| !value.is_empty()))
            .unwrap_or("AGENTS.md");
        Self::new(selected)
    }

    pub fn new(path: &str) -> Self {
        Self {
            path: path.to_string(),
            store: MemoryStore::new(),
            pitfalls: Arc::new(RwLock::new(Vec::new())),
        }
    }

    pub fn load(&self) -> String {
        let base = if Path::new(&self.path).exists() {
            fs::read_to_string(&self.path).unwrap_or_default()
        } else {
            String::new()
        };
        let notes = self.store.get("notes", Some("agents_md"));
        let pf = self.pitfalls.read();
        if pf.is_empty() && notes.is_none() {
            base
        } else {
            let mut out = base;
            if let Some(notes) = notes {
                if !out.is_empty() {
                    out.push_str("\n\n");
                }
                out.push_str("## Notes\n");
                out.push_str(&notes);
            }
            let missing_pitfalls = pf
                .iter()
                .map(|(pitfall, context)| format!("- {} ({})", pitfall, context))
                .filter(|line| !out.contains(line))
                .collect::<Vec<_>>();
            if !missing_pitfalls.is_empty() {
                if !out
                    .lines()
                    .any(|line| line.trim() == "## Pitfalls & Lessons Learned")
                {
                    out.push_str("\n## Pitfalls & Lessons Learned\n");
                } else if !out.ends_with('\n') {
                    out.push('\n');
                }
                for line in missing_pitfalls {
                    out.push_str(&line);
                    out.push('\n');
                }
            }
            out
        }
    }

    pub fn append(&self, text: &str) {
        if text.is_empty() {
            return;
        }
        let mut notes = self
            .store
            .get("notes", Some("agents_md"))
            .unwrap_or_default();
        if !notes.is_empty() {
            notes.push('\n');
        }
        notes.push_str(text);
        self.store.store("agents_md", "notes", &notes);
    }

    pub fn append_pitfall(&self, pitfall: &str, context: &str) {
        let mut pitfalls = self.pitfalls.write();
        if pitfalls
            .iter()
            .any(|entry| entry.0 == pitfall && entry.1 == context)
        {
            return;
        }
        pitfalls.push((pitfall.to_string(), context.to_string()));

        let item = format!("- {} ({})", pitfall, context);
        let content = fs::read_to_string(&self.path).unwrap_or_default();
        if content.lines().any(|line| line.trim() == item) {
            return;
        }
        let updated = insert_markdown_section_item(&content, "Pitfalls & Lessons Learned", &item);
        let _ = fs::write(&self.path, updated);
    }
}

fn insert_markdown_section_item(content: &str, section: &str, item: &str) -> String {
    let heading = format!("## {section}");
    if content.lines().any(|line| line.trim() == item) {
        return content.to_string();
    }

    let mut offset = 0;
    let mut section_start = None;
    let mut section_end = content.len();
    for line in content.split_inclusive('\n') {
        let clean_line = line.trim_end_matches(['\r', '\n']).trim();
        if clean_line == heading {
            section_start = Some(offset + line.len());
        } else if section_start.is_some() && clean_line.starts_with('#') {
            section_end = offset;
            break;
        }
        offset += line.len();
    }

    if let Some(start) = section_start {
        let section_body = content[start..section_end].trim_end_matches(['\r', '\n']);
        let suffix = &content[section_end..];
        let mut updated = String::with_capacity(content.len() + item.len() + 2);
        updated.push_str(&content[..start]);
        if !section_body.is_empty() {
            updated.push_str(section_body);
            updated.push('\n');
        }
        updated.push_str(item);
        updated.push('\n');
        if !suffix.is_empty() {
            updated.push('\n');
            updated.push_str(suffix.trim_start_matches(['\r', '\n']));
        }
        return updated;
    }

    let mut updated = content.trim_end_matches(['\r', '\n']).to_string();
    if !updated.is_empty() {
        updated.push_str("\n\n");
    }
    updated.push_str(&heading);
    updated.push('\n');
    updated.push_str(item);
    updated.push('\n');
    updated
}

#[cfg(test)]
mod memory_store_tests {
    use super::MemoryStore;

    #[test]
    fn indexed_get_prefers_latest_unscoped_value_and_search_preserves_insertion_order() {
        let store = MemoryStore::new();
        store.store("project", "config", "Enable the fast cache path");
        store.store("user", "config", "Disable the fast cache path");
        store.store("project", "notes", "The fast cache path is safe");
        store.store("project", "config", "Use the updated fast cache setting");

        assert_eq!(
            store.get("config", None).as_deref(),
            Some("Use the updated fast cache setting")
        );
        assert_eq!(
            store.get("config", Some("user")).as_deref(),
            Some("Disable the fast cache path")
        );
        assert_eq!(store.get("config", Some("missing")), None);
        let results = store.search("FAST CACHE", Some("project"));
        assert_eq!(
            results
                .iter()
                .map(|entry| entry.key.as_str())
                .collect::<Vec<_>>(),
            vec!["config", "notes"]
        );
    }

    #[test]
    fn system_prompt_memory_keys_are_deterministic_across_insertion_orders() {
        let left = MemoryStore::new();
        left.store("team", "zeta", "Z");
        left.store("team", "alpha", "A");
        let right = MemoryStore::new();
        right.store("team", "alpha", "A");
        right.store("team", "zeta", "Z");

        assert_eq!(
            left.get_system_prompt_block(),
            right.get_system_prompt_block()
        );
        assert!(left.get_system_prompt_block().contains("`alpha`, `zeta`"));
    }

    #[test]
    fn updates_and_clear_keep_indexes_consistent_across_clones() {
        let store = MemoryStore::new();
        let clone = store.clone();
        store.store("scope", "key", "old searchable phrase");
        store.store("scope", "key", "new searchable phrase");

        assert!(store.search("old searchable", None).is_empty());
        assert_eq!(clone.search("new searchable", None).len(), 1);
        clone.clear();
        assert!(store.search("new searchable", None).is_empty());
        assert_eq!(store.get("key", Some("scope")), None);
    }

    #[test]
    fn short_and_unicode_queries_keep_substring_semantics() {
        let store = MemoryStore::new();
        store.store("scope", "café", "東京の天気");

        assert_eq!(store.search("fé", None).len(), 1);
        assert_eq!(store.search("東京の", None).len(), 1);
        assert!(store.search("大阪", None).is_empty());
    }
}

#[cfg(test)]
mod agents_md_tests {
    use super::AgentsMdMemory;

    #[test]
    fn path_options_are_normalized_in_core() {
        assert_eq!(AgentsMdMemory::from_paths(None, None).path, "AGENTS.md");
        assert_eq!(
            AgentsMdMemory::from_paths(Some("custom.md"), Some("alias.md")).path,
            "alias.md"
        );
        assert_eq!(
            AgentsMdMemory::from_paths(Some("custom.md"), Some("")).path,
            "custom.md"
        );
        assert_eq!(AgentsMdMemory::from_paths(Some(""), None).path, "AGENTS.md");
    }

    #[test]
    fn append_notes_are_visible_ordered_and_pitfalls_are_not_duplicated() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("AGENTS.md");
        std::fs::write(&path, "# Project Rules\nFollow the checklist.").unwrap();

        let memory = AgentsMdMemory::new(path.to_str().unwrap());
        memory.append("Prefer small reviewable changes.");
        memory.append("");
        memory.append("Keep portable policy in Rust.");
        memory.append_pitfall("Do not block the executor", "runtime");
        memory.append_pitfall("Do not block the executor", "runtime");
        memory.append_pitfall("Prefer async I/O", "runtime");

        let loaded = memory.load();
        assert!(loaded.starts_with("# Project Rules\nFollow the checklist."));
        let first = loaded.find("Prefer small reviewable changes.").unwrap();
        let second = loaded.find("Keep portable policy in Rust.").unwrap();
        assert!(first < second);
        assert_eq!(
            loaded
                .matches("Do not block the executor (runtime)")
                .count(),
            1
        );
        assert_eq!(loaded.matches("## Pitfalls & Lessons Learned").count(), 1);
        assert_eq!(loaded.matches("Prefer async I/O (runtime)").count(), 1);

        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert_eq!(on_disk.matches("## Pitfalls & Lessons Learned").count(), 1);
        assert_eq!(
            on_disk
                .matches("- Do not block the executor (runtime)")
                .count(),
            1
        );
        assert_eq!(on_disk.matches("- Prefer async I/O (runtime)").count(), 1);
    }
}
