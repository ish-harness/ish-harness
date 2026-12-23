use parking_lot::RwLock;
use serde::Serialize;
use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

#[derive(Clone, Debug)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub content: String,
    pub directory: Option<PathBuf>,
}

#[derive(Default)]
struct SkillCatalogInner {
    skills: HashMap<String, Skill>,
    order: Vec<String>,
    active: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SkillActivation {
    pub name: String,
    pub description: String,
    pub content: String,
    pub active_skills: Vec<String>,
    pub evicted: Vec<String>,
}

#[derive(Clone, Default)]
pub struct SkillCatalog {
    inner: Arc<RwLock<SkillCatalogInner>>,
}

/// Applies a shared active-skill ordering transition. Activation moves the
/// selected skill to the newest position and evicts the oldest entries when
/// the optional capacity is exceeded. Deactivation removes the selected skill.
pub fn skill_activation_transition(
    active_skills: &[String],
    skill_name: &str,
    max_active: Option<usize>,
    activate: bool,
) -> (Vec<String>, Vec<String>) {
    let mut active = Vec::with_capacity(active_skills.len().saturating_add(1));
    for name in active_skills {
        if !active.contains(name) {
            active.push(name.clone());
        }
    }

    if activate {
        active.retain(|name| name != skill_name);
        active.push(skill_name.to_string());
    } else {
        active.retain(|name| name != skill_name);
    }

    let mut evicted = Vec::new();
    if activate {
        if let Some(limit) = max_active {
            while active.len() > limit {
                evicted.push(active.remove(0));
            }
        }
    }
    (active, evicted)
}

/// Name, description and body of a `SKILL.md`; the folder's name stands in for a missing name.
fn manifest_parts(folder: &Path, raw: &str) -> (String, String, String) {
    let (metadata, body) = crate::search::parse_skill_markdown(raw);
    let fallback = folder
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| folder.to_string_lossy().into_owned());
    let given = |key: &str| {
        metadata
            .get(key)
            .and_then(serde_json::Value::as_str)
            .filter(|text| !text.trim().is_empty())
            .map(str::to_owned)
    };
    let description = given("description").unwrap_or_else(|| format!("Skill {fallback}"));
    (given("name").unwrap_or(fallback), description, body)
}

impl SkillCatalog {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(RwLock::new(SkillCatalogInner::default())),
        }
    }

    pub fn register(&self, name: &str, description: &str, content: &str) {
        let mut inner = self.inner.write();
        if !inner.skills.contains_key(name) {
            inner.order.push(name.to_string());
        }
        inner.skills.insert(
            name.to_string(),
            Skill {
                name: name.to_string(),
                description: description.to_string(),
                content: content.to_string(),
                directory: None,
            },
        );
    }

    fn register_directory(&self, name: &str, description: &str, content: &str, directory: PathBuf) {
        let mut inner = self.inner.write();
        if !inner.skills.contains_key(name) {
            inner.order.push(name.to_string());
        }
        inner.skills.insert(
            name.to_string(),
            Skill {
                name: name.to_string(),
                description: description.to_string(),
                content: content.to_string(),
                directory: Some(directory),
            },
        );
    }

    pub fn remove(&self, name: &str) -> bool {
        let mut inner = self.inner.write();
        let removed = inner.skills.remove(name).is_some();
        if removed {
            inner.order.retain(|item| item != name);
            inner.active.retain(|item| item != name);
        }
        removed
    }

    /// Loads one skill directory or the immediate skill directories beneath a search path.
    /// Malformed or unreadable entries are reported and do not prevent other skills loading.
    pub fn add_search_path(&self, search_path: &str) -> (Vec<String>, Vec<(String, String)>) {
        let root = PathBuf::from(search_path);
        let candidates = if root.join("SKILL.md").is_file() {
            vec![root]
        } else if root.is_dir() {
            let mut entries = match fs::read_dir(&root) {
                Ok(entries) => entries
                    .flatten()
                    .map(|entry| entry.path())
                    .filter(|path| path.is_dir() && path.join("SKILL.md").is_file())
                    .collect::<Vec<_>>(),
                Err(error) => {
                    return (
                        Vec::new(),
                        vec![(search_path.to_string(), error.to_string())],
                    )
                }
            };
            entries.sort();
            entries
        } else {
            return (
                Vec::new(),
                vec![(
                    search_path.to_string(),
                    "Skill search path is not a directory and has no SKILL.md".into(),
                )],
            );
        };

        let mut loaded = Vec::new();
        let mut diagnostics = Vec::new();
        for directory in candidates {
            let manifest = directory.join("SKILL.md");
            match fs::read_to_string(&manifest) {
                Ok(raw) => {
                    let (name, description, body) = manifest_parts(&directory, &raw);
                    self.register_directory(&name, &description, &body, directory.clone());
                    loaded.push(name);
                }
                Err(error) => {
                    diagnostics.push((manifest.to_string_lossy().into_owned(), error.to_string()))
                }
            }
        }
        (loaded, diagnostics)
    }

    /// Adds a skill whose folder is in a sandbox. Its text says where the folder is: the agent reads what
    /// belongs to it with its own tools, and nothing looks for that folder on this machine.
    pub fn add_from_sandbox(&self, folder: &str, manifest: &str) {
        let (name, description, body) = manifest_parts(Path::new(folder), manifest);
        let text = format!(
            "{}\n\nThe files of this skill are in `{folder}`.",
            body.trim_end()
        );
        self.register(&name, &description, &text);
    }

    pub fn get(&self, name: &str) -> Option<String> {
        let inner = self.inner.read();
        inner.skills.get(name).map(|s| s.content.clone())
    }

    /// Returns the discovered manifest directory for filesystem-backed skills.
    pub fn directory(&self, name: &str) -> Option<PathBuf> {
        self.inner
            .read()
            .skills
            .get(name)
            .and_then(|skill| skill.directory.clone())
    }

    /// Reads a reference file from a directory-loaded skill using the shared
    /// traversal and symlink checks. Registered in-memory skills have no files.
    pub fn get_reference(&self, name: &str, relative_path: &str) -> Result<String, String> {
        let directory = self
            .inner
            .read()
            .skills
            .get(name)
            .and_then(|skill| skill.directory.clone())
            .ok_or_else(|| format!("Skill '{name}' has no directory."))?;
        read_skill_reference(&directory.to_string_lossy(), name, relative_path)
            .map_err(|(_, message)| message)
    }

    /// Lists reference files for a directory-backed skill using the same
    /// hidden-file and path traversal policy as skill discovery.
    pub fn list_references(&self, name: &str) -> Vec<String> {
        let inner = self.inner.read();
        inner
            .skills
            .get(name)
            .and_then(|skill| skill.directory.as_ref())
            .map(|directory| list_skill_subdir_files(&directory.to_string_lossy(), "references"))
            .unwrap_or_default()
    }

    /// Activate a catalog skill, updating recency and applying the shared
    /// optional capacity. The returned content is intended for progressive
    /// disclosure in an agent tool result.
    pub fn activate(&self, name: &str, max_active: Option<usize>) -> Option<SkillActivation> {
        let mut inner = self.inner.write();
        let skill = inner.skills.get(name)?.clone();
        let (active_skills, evicted) =
            skill_activation_transition(&inner.active, name, max_active, true);
        inner.active = active_skills.clone();
        Some(SkillActivation {
            name: skill.name,
            description: skill.description,
            content: skill.content,
            active_skills,
            evicted,
        })
    }

    /// Deactivate a catalog skill and return the remaining active order.
    pub fn deactivate(&self, name: &str) -> Vec<String> {
        let mut inner = self.inner.write();
        let (active, _) = skill_activation_transition(&inner.active, name, None, false);
        inner.active = active.clone();
        active
    }

    pub fn active_skills(&self) -> Vec<String> {
        self.inner.read().active.clone()
    }

    pub fn list(&self) -> Vec<(String, String)> {
        let inner = self.inner.read();
        inner
            .order
            .iter()
            .filter_map(|k| {
                inner
                    .skills
                    .get(k)
                    .map(|s| (s.name.clone(), s.description.clone()))
            })
            .collect()
    }

    pub fn search(&self, query: &str, limit: usize) -> Vec<String> {
        let q = query.trim().to_lowercase();
        let inner = self.inner.read();
        inner
            .order
            .iter()
            .filter_map(|k| inner.skills.get(k))
            .filter(|s| {
                s.name.to_lowercase().contains(&q) || s.description.to_lowercase().contains(&q)
            })
            .take(limit)
            .map(|s| s.name.clone())
            .collect()
    }

    pub fn get_catalog_prompt(&self, max_items: usize) -> String {
        self.get_catalog_prompt_with_format(max_items, "standard")
            .expect("standard is a supported skill catalog format")
    }

    pub fn get_catalog_prompt_with_format(
        &self,
        max_items: usize,
        catalog_format: &str,
    ) -> Result<String, String> {
        if !matches!(catalog_format, "standard" | "compact") {
            return Err(format!(
                "Unsupported skill catalog format '{catalog_format}'; expected 'standard' or 'compact'"
            ));
        }
        let list = self.list();
        if list.is_empty() {
            return Ok(String::new());
        }
        if list.len() > max_items {
            Ok(format!(
                "## Available Skills ({} skills cataloged)\nUse `search_skills(query)` or `read_skill(skill_name)`.",
                list.len()
            ))
        } else if catalog_format == "compact" {
            let items: Vec<String> = list
                .into_iter()
                .map(|(name, description)| {
                    format!("- `{name}`: {}", description.trim().trim_end_matches('.'))
                })
                .collect();
            Ok(format!(
                "## Available Skills (use `read_skill(name)`)\n{}",
                items.join("\n")
            ))
        } else {
            let items: Vec<String> = list
                .into_iter()
                .map(|(n, d)| format!("- **{}**: {}", n, d.trim().trim_end_matches('.')))
                .collect();
            Ok(format!(
                "### Available Skills (Progressive Disclosure)\nYou have access to specialized skills:\n{}",
                items.join("\n")
            ))
        }
    }
}

fn walk_relative_files(base: &Path, curr: &Path, out: &mut Vec<String>) {
    let Ok(rd) = fs::read_dir(curr) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        if p.is_dir() {
            walk_relative_files(base, &p, out);
        } else if p.is_file() {
            if let Ok(rel) = p.strip_prefix(base) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
}

pub fn list_skill_subdir_files(skill_dir: &str, subdir: &str) -> Vec<String> {
    let base = Path::new(skill_dir);
    let target = base.join(subdir);
    if !target.is_dir() {
        return Vec::new();
    }
    let mut out = Vec::new();
    walk_relative_files(base, &target, &mut out);
    out.sort();
    out
}

fn normalize_under(base: &Path, rel: &str) -> Result<PathBuf, String> {
    let joined = base.join(rel);
    if let Ok(c) = ish_data_plane::paths::canonicalize(&joined) {
        if ish_data_plane::paths::strip_canonical_prefix(&c, base).is_none() {
            return Err(format!("Access denied: '{}' outside skill directory.", rel));
        }
        return Ok(c);
    }
    let mut norm = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::ParentDir => {
                norm.pop();
            }
            Component::CurDir => {}
            other => norm.push(other.as_os_str()),
        }
    }
    if ish_data_plane::paths::strip_canonical_prefix(&norm, base).is_none() {
        return Err(format!("Access denied: '{}' outside skill directory.", rel));
    }
    Ok(norm)
}

/// Read a reference file of a directory-backed skill. The failure is the stable error code of the
/// catalogue (`permission_denied` for a path outside the skill directory, `file_not_found` for a
/// missing file) and the bare message.
pub fn read_skill_reference(
    skill_dir: &str,
    skill_name: &str,
    rel_path: &str,
) -> Result<String, (&'static str, String)> {
    let base =
        ish_data_plane::paths::canonicalize(skill_dir).unwrap_or_else(|_| PathBuf::from(skill_dir));
    let candidates = [
        rel_path.to_string(),
        format!("references/{}", rel_path),
        format!("scripts/{}", rel_path),
    ];
    for cand_rel in candidates {
        match normalize_under(&base, &cand_rel) {
            Ok(p) => {
                if p.exists() && p.is_file() {
                    if let Ok(content) = fs::read_to_string(&p) {
                        return Ok(content);
                    }
                }
            }
            Err(msg) => return Err(("permission_denied", msg)),
        }
    }
    Err((
        "file_not_found",
        format!(
            "Skill file '{}' not found in skill '{}'.",
            rel_path, skill_name
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::{skill_activation_transition, SkillCatalog};
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn a_skill_of_a_sandbox_names_its_folder_and_has_none_here() {
        let catalog = SkillCatalog::new();
        catalog.add_from_sandbox(
            "/work/skills/trace",
            "---\ndescription: Traces\n---\nLook.\n",
        );
        assert_eq!(
            catalog.list(),
            [("trace".to_string(), "Traces".to_string())]
        );
        let text = catalog.get("trace").unwrap();
        assert!(text.starts_with("Look."), "{text}");
        assert!(text.ends_with("`/work/skills/trace`."), "{text}");
        assert_eq!(catalog.directory("trace"), None);
        assert!(catalog
            .get_reference("trace", "references/a.md")
            .is_err());
    }

    #[test]
    fn catalog_loads_skill_directories_and_reports_invalid_search_paths() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after epoch")
            .as_nanos();
        let root = std::env::temp_dir().join(format!("ish-skills-{unique}"));
        let skill_dir = root.join("incident-review");
        fs::create_dir_all(&skill_dir).expect("create skill directory");
        fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: incident-review\ndescription: Verify incident evidence\n---\nRead the timeline.",
        )
        .expect("write skill manifest");
        fs::create_dir_all(skill_dir.join("references")).expect("create reference directory");
        fs::write(skill_dir.join("references/trace.md"), "trace-id: span-7\n")
            .expect("write skill reference");

        let catalog = SkillCatalog::new();
        let (loaded, diagnostics) = catalog.add_search_path(root.to_str().expect("utf8 temp path"));
        assert_eq!(loaded, vec!["incident-review"]);
        assert!(diagnostics.is_empty());
        assert_eq!(
            catalog.get("incident-review").as_deref(),
            Some("Read the timeline.")
        );
        assert_eq!(
            catalog
                .get_reference("incident-review", "references/trace.md")
                .unwrap(),
            "trace-id: span-7\n"
        );
        assert!(catalog
            .get_reference("incident-review", "../../outside.txt")
            .is_err());
        assert!(catalog.remove("incident-review"));
        assert_eq!(catalog.get("incident-review"), None);
        let (none, errors) = catalog.add_search_path(root.join("missing").to_str().unwrap());
        assert!(none.is_empty());
        assert_eq!(errors.len(), 1);
        fs::remove_dir_all(root).expect("remove temporary skill directory");
    }

    #[test]
    fn skill_activation_moves_recent_entries_and_evicts_oldest() {
        let (active, evicted) =
            skill_activation_transition(&["alpha".into(), "beta".into()], "alpha", Some(2), true);
        assert_eq!(active, ["beta", "alpha"]);
        assert!(evicted.is_empty());

        let (active, evicted) = skill_activation_transition(&active, "gamma", Some(2), true);
        assert_eq!(active, ["alpha", "gamma"]);
        assert_eq!(evicted, ["beta"]);

        let (active, evicted) = skill_activation_transition(&active, "alpha", None, false);
        assert_eq!(active, ["gamma"]);
        assert!(evicted.is_empty());
    }

    #[test]
    fn skill_activation_deduplicates_and_zero_capacity_evicts_the_activation() {
        let (active, evicted) =
            skill_activation_transition(&["alpha".into(), "alpha".into()], "beta", Some(0), true);
        assert!(active.is_empty());
        assert_eq!(evicted, ["alpha", "beta"]);
    }

    #[test]
    fn catalog_prompt_formats_are_shared_and_unknown_formats_rejected() {
        let catalog = SkillCatalog::new();
        catalog.register(
            "incident-review",
            "Review incident evidence.",
            "Read the timeline.",
        );
        let standard = catalog.get_catalog_prompt(40);
        assert_eq!(
            standard,
            "### Available Skills (Progressive Disclosure)\nYou have access to specialized skills:\n- **incident-review**: Review incident evidence"
        );
        assert_eq!(
            catalog
                .get_catalog_prompt_with_format(40, "compact")
                .unwrap(),
            "## Available Skills (use `read_skill(name)`)\n- `incident-review`: Review incident evidence"
        );
        assert!(catalog
            .get_catalog_prompt_with_format(40, "unknown")
            .unwrap_err()
            .contains("expected 'standard' or 'compact'"));
        assert_eq!(
            catalog
                .get_catalog_prompt_with_format(0, "compact")
                .unwrap(),
            "## Available Skills (1 skills cataloged)\nUse `search_skills(query)` or `read_skill(skill_name)`."
        );
    }
}
