use ish_data_plane::folder_file::{open_in, open_regular, Unread};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path};
use std::sync::atomic::{AtomicU64, Ordering};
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

/// The most of an instruction file that [`AgentsMdMemory`] reads.
pub const MAX_MEMORY_FILE_BYTES: usize = 1024 * 1024;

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

    /// The instruction file, at most [`MAX_MEMORY_FILE_BYTES`] of it, and whether that is all of it; an error when
    /// it is there and not read. It may come with a cloned repository: only a regular file is read, without a
    /// wait, and one named from the current folder (without `..`) only when no link leads out of that folder.
    fn read_file(&self) -> io::Result<(String, bool)> {
        let path = Path::new(&self.path);
        let own = path
            .components()
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir));
        let file = if own {
            open_in(Path::new("."), path)
        } else {
            open_regular(path)
        };
        let file = match file {
            Ok(file) => file,
            Err(Unread::Absent) => return Ok((String::new(), true)),
            Err(why) => return Err(io::Error::other(why.to_string())),
        };
        let mut bytes = Vec::new();
        file.take(MAX_MEMORY_FILE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        let whole = bytes.len() <= MAX_MEMORY_FILE_BYTES;
        if !whole {
            bytes.truncate(MAX_MEMORY_FILE_BYTES);
            // before a character the limit falls in
            if let Err(error) = std::str::from_utf8(&bytes) {
                if error.error_len().is_none() {
                    bytes.truncate(error.valid_up_to());
                }
            }
        }
        String::from_utf8(bytes)
            .map(|text| (text, whole))
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "it is not UTF-8 text"))
    }

    pub fn load(&self) -> String {
        let base = self.read_file().map(|(text, _)| text).unwrap_or_default();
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

    /// Note a pitfall, here and in the file. A file that exists and cannot be read as text is left
    /// as it is, and that error, like one of the write, is returned.
    pub fn append_pitfall(&self, pitfall: &str, context: &str) -> io::Result<()> {
        let mut pitfalls = self.pitfalls.write();
        if pitfalls
            .iter()
            .any(|entry| entry.0 == pitfall && entry.1 == context)
        {
            return Ok(());
        }

        let item = format!("- {} ({})", pitfall, context);
        let failed = |error: io::Error| {
            let message = format!("could not add the note to '{}': {error}", self.path);
            io::Error::new(error.kind(), message)
        };
        // A file that is not read, or not whole, is not written over.
        let (content, whole) = self.read_file().map_err(failed)?;
        if !whole {
            return Err(failed(io::Error::other(
                "it is too large to be rewritten whole",
            )));
        }
        if !content.lines().any(|line| line.trim() == item) {
            let updated =
                insert_markdown_section_item(&content, "Pitfalls & Lessons Learned", &item);
            replace_file(Path::new(&self.path), updated.as_bytes()).map_err(failed)?;
        }
        pitfalls.push((pitfall.to_string(), context.to_string()));
        Ok(())
    }
}

/// Put `data` in the file `path` names as a whole or not at all: a temporary file beside it is
/// renamed over it. A link stays one, and the file keeps its permissions.
fn replace_file(path: &Path, data: &[u8]) -> io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let mut file = path.to_path_buf();
    for _ in 0..40 {
        let Ok(next) = fs::read_link(&file) else {
            break;
        };
        file = file.parent().unwrap_or(Path::new("")).join(next);
    }
    let permissions = match fs::metadata(&file) {
        Ok(there) if there.permissions().readonly() => {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the file is read-only",
            ))
        }
        Ok(there) => Some(there.permissions()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let mut name = file.file_name().unwrap_or_default().to_os_string();
    name.push(format!(
        ".{}-{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let temporary = file.with_file_name(name);
    let mut open = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    let written = open
        .write_all(data)
        .and_then(|()| permissions.map_or(Ok(()), |kept| open.set_permissions(kept)))
        .and_then(|()| open.sync_all())
        .and_then(|()| {
            drop(open);
            ish_data_plane::paths::replace_file(&temporary, &file)
        });
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

fn insert_markdown_section_item(content: &str, section: &str, item: &str) -> String {
    let heading = format!("## {section}");
    if content.lines().any(|line| line.trim() == item) {
        return content.to_string();
    }

    let mut offset = 0;
    let mut section_start = None;
    let mut section_end = None;
    // The fenced code block the line is in: its fence character and length, and where it starts.
    let mut fence: Option<(char, usize, usize)> = None;
    for line in content.split_inclusive('\n') {
        let clean_line = line.trim_end_matches(['\r', '\n']).trim();
        let mark = clean_line.chars().next().filter(|c| matches!(c, '`' | '~'));
        let run = mark.map_or(0, |mark| {
            clean_line.chars().take_while(|c| *c == mark).count()
        });
        match fence {
            Some((open, length, _)) => {
                if mark == Some(open) && run >= length && clean_line[run..].is_empty() {
                    fence = None;
                }
            }
            // (backticks around words of a line are not a fence)
            None if run >= 3 && !(mark == Some('`') && clean_line[run..].contains('`')) => {
                fence = mark.map(|mark| (mark, run, offset));
            }
            // a line indented four spaces or more is code, not a heading
            None if line.len() - line.trim_start_matches(' ').len() >= 4 => {}
            None if clean_line == heading => section_start = Some(offset + line.len()),
            None if section_start.is_some() && clean_line.starts_with('#') => {
                section_end = Some(offset);
                break;
            }
            None => {}
        }
        offset += line.len();
    }
    // Nothing is added inside a block that is never closed: the note goes before it.
    let end = section_end
        .or(fence.map(|(_, _, start)| start))
        .unwrap_or(content.len());

    if let Some(start) = section_start {
        let section_end = end;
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

    let mut updated = content[..end].trim_end_matches(['\r', '\n']).to_string();
    if !updated.is_empty() {
        updated.push_str("\n\n");
    }
    updated.push_str(&heading);
    updated.push('\n');
    updated.push_str(item);
    updated.push('\n');
    if end < content.len() {
        updated.push('\n');
        updated.push_str(&content[end..]);
    }
    updated
}

#[cfg(test)]
mod section_tests {
    use super::insert_markdown_section_item;

    #[test]
    fn a_comment_in_a_code_block_does_not_end_a_section() {
        for fence in ["```", "~~~~"] {
            let before = format!("## Notes\n- a\n{fence}sh\n# not a heading\n```x\n{fence}\n");
            let content = format!("{before}\n## Other\n");
            assert_eq!(
                insert_markdown_section_item(&content, "Notes", "- b"),
                format!("{before}- b\n\n## Other\n")
            );
        }
        // a heading quoted in a block is not the section
        let content = "```\n## Notes\n```\n";
        assert_eq!(
            insert_markdown_section_item(content, "Notes", "- b"),
            "```\n## Notes\n```\n\n## Notes\n- b\n"
        );
    }

    #[test]
    fn nothing_is_added_inside_a_code_block_that_is_never_closed() {
        assert_eq!(
            insert_markdown_section_item("## Notes\n- a\n```\n# x\n", "Notes", "- b"),
            "## Notes\n- a\n- b\n\n```\n# x\n"
        );
        assert_eq!(
            insert_markdown_section_item("text\n```\n# x\n", "Notes", "- b"),
            "text\n\n## Notes\n- b\n\n```\n# x\n"
        );
    }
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
        memory
            .append_pitfall("Do not block the executor", "runtime")
            .unwrap();
        memory
            .append_pitfall("Do not block the executor", "runtime")
            .unwrap();
        memory
            .append_pitfall("Prefer async I/O", "runtime")
            .unwrap();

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

    #[test]
    fn a_pitfall_does_not_replace_a_file_that_is_not_text() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("AGENTS.md");
        let latin1 = b"# Rules\ncaf\xe9\n";
        std::fs::write(&path, latin1).unwrap();
        let memory = AgentsMdMemory::new(path.to_str().unwrap());

        let error = memory.append_pitfall("p", "c").unwrap_err();
        assert!(error.to_string().contains("AGENTS.md"), "{error}");
        assert_eq!(std::fs::read(&path).unwrap(), latin1);

        // Nothing was noted, so the same note is written once the file is text.
        std::fs::write(&path, "# Rules\n").unwrap();
        memory.append_pitfall("p", "c").unwrap();
        assert!(std::fs::read_to_string(&path).unwrap().contains("- p (c)"));
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_pitfall_that_cannot_be_written_is_an_error() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("none").join("AGENTS.md");
        let memory = AgentsMdMemory::new(path.to_str().unwrap());
        assert!(memory.append_pitfall("p", "c").is_err());

        let path = directory.path().join("AGENTS.md");
        std::fs::write(&path, "kept\n").unwrap();
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&path, permissions).unwrap();
        let memory = AgentsMdMemory::new(path.to_str().unwrap());
        assert!(memory.append_pitfall("p", "c").is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "kept\n");
    }

    #[cfg(unix)]
    #[test]
    fn a_pitfall_keeps_a_link_and_the_mode_of_the_file() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("AGENTS.md");
        let link = directory.path().join("CLAUDE.md");
        std::fs::write(&file, b"caf\xe9\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
        std::os::unix::fs::symlink("AGENTS.md", &link).unwrap();
        let memory = AgentsMdMemory::new(link.to_str().unwrap());
        assert!(memory.append_pitfall("p", "c").is_err());

        std::fs::write(&file, "kept\n").unwrap();
        memory.append_pitfall("p", "c").unwrap();

        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        assert!(std::fs::read_to_string(&file).unwrap().contains("- p (c)"));
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o640);
    }
}

#[cfg(all(test, unix))]
mod agents_md_file_tests {
    use super::{AgentsMdMemory, MAX_MEMORY_FILE_BYTES};
    use std::sync::mpsc;
    use std::time::Duration;

    /// A pipe is not waited for (the test fails after a minute), and a file that is not read whole is not written
    /// over.
    #[test]
    fn only_a_regular_file_is_read_and_one_read_in_part_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let pipe = dir.path().join("pipe.md");
        let status = std::process::Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .unwrap();
        assert!(status.success());
        let large = dir.path().join("large.md");
        let text = "a".repeat(MAX_MEMORY_FILE_BYTES - 1) + "é and more";
        std::fs::write(&large, &text).unwrap();
        let binary = dir.path().join("binary.md");
        std::fs::write(&binary, [0xff]).unwrap();
        let memory = |path: &std::path::Path| AgentsMdMemory::new(path.to_str().unwrap());
        let waits = memory(&pipe);
        let (done, result) = mpsc::channel();
        std::thread::spawn(move || {
            let loaded = waits.load();
            assert!(waits.append_pitfall("p", "c").is_err());
            done.send(loaded)
        });
        let loaded = result
            .recv_timeout(Duration::from_secs(60))
            .expect("no pipe is waited for");
        assert_eq!(loaded, "");
        assert_eq!(memory(&large).load(), "a".repeat(MAX_MEMORY_FILE_BYTES - 1));
        assert!(memory(&large).append_pitfall("p", "c").is_err());
        assert_eq!(std::fs::read_to_string(&large).unwrap(), text);
        assert!(memory(&binary).append_pitfall("p", "c").is_err());
        assert_eq!(std::fs::read(&binary).unwrap(), [0xff]);
    }

    /// A file named from the current folder is not one a link leads to elsewhere.
    #[test]
    fn a_link_out_of_the_current_folder_is_neither_read_nor_written() {
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("kept.md");
        std::fs::write(&target, "kept").unwrap();
        let here = tempfile::Builder::new().tempdir_in(".").unwrap();
        let name = std::path::Path::new(here.path().file_name().unwrap()).join("AGENTS.md");
        std::os::unix::fs::symlink(&target, &name).unwrap();
        let memory = AgentsMdMemory::new(name.to_str().unwrap());
        assert_eq!(memory.load(), "");
        assert!(memory.append_pitfall("p", "c").is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "kept");
    }
}
