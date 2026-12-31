//! The walk of a folder that links cannot lead out of it or around in it.

use ish_data_plane::paths::{canonicalize, strip_canonical_prefix};
use std::collections::{HashSet, VecDeque};
use std::fs;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

/// Where `path` really lies, when that is `root` or in it. `root` is canonical.
pub(crate) fn real_inside(root: &Path, path: &Path) -> Option<PathBuf> {
    let real = canonicalize(path).ok()?;
    strip_canonical_prefix(&real, root)
        .is_some()
        .then_some(real)
}

/// Calls `file` for the files under `start`, by the names that lead to them from there, until it
/// breaks off. `root` is canonical: nothing that is not in it is listed, whatever a link says.
/// Each real folder is looked into once, so links cannot make the walk go round: first the folders
/// that are reached without a link, each under its own name, then those only a link leads to.
/// Entries are taken in the order of their names; those `skip` names are left out.
pub(crate) fn files_inside(
    root: &Path,
    start: &Path,
    skip: fn(&str) -> bool,
    file: &mut dyn FnMut(&Path) -> ControlFlow<()>,
) {
    let mut walk = Walk {
        root,
        skip,
        file,
        seen: HashSet::new(),
        links: VecDeque::from([start.to_path_buf()]),
    };
    while let Some(folder) = walk.links.pop_front() {
        if walk.folder(&folder).is_break() {
            return;
        }
    }
}

struct Walk<'a> {
    root: &'a Path,
    skip: fn(&str) -> bool,
    file: &'a mut dyn FnMut(&Path) -> ControlFlow<()>,
    /// The real folders that were looked into.
    seen: HashSet<PathBuf>,
    /// The links to folders that wait.
    links: VecDeque<PathBuf>,
}

impl Walk<'_> {
    fn folder(&mut self, folder: &Path) -> ControlFlow<()> {
        let Some(real) = real_inside(self.root, folder) else {
            return ControlFlow::Continue(());
        };
        if !self.seen.insert(real) {
            return ControlFlow::Continue(());
        }
        let Ok(entries) = fs::read_dir(folder) else {
            return ControlFlow::Continue(());
        };
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            if (self.skip)(&entry.file_name().to_string_lossy()) {
                continue;
            }
            let path = entry.path();
            let link = entry.file_type().is_ok_and(|kind| kind.is_symlink());
            if path.is_dir() {
                if link {
                    self.links.push_back(path);
                } else {
                    self.folder(&path)?;
                }
            } else if path.is_file() && (!link || real_inside(self.root, &path).is_some()) {
                (self.file)(&path)?;
            }
        }
        ControlFlow::Continue(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use crate::{capture_environment_fingerprint, list_skill_subdir_files, SkillCatalog};
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};
    use std::sync::mpsc;
    use std::time::Duration;

    /// What `work` returns. Work that takes a minute fails the test instead of holding it.
    fn within<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
        let (done, result) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(work());
        });
        result
            .recv_timeout(Duration::from_secs(60))
            .expect("the walk ends")
    }

    fn write(path: PathBuf, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// `folder/a` and `folder/b` lead to `folder`: followed, they make a tree of 2^40 paths.
    fn knot(folder: &Path) {
        symlink(".", folder.join("a")).unwrap();
        symlink(".", folder.join("b")).unwrap();
    }

    #[test]
    fn links_do_not_hold_up_a_listing_or_lead_it_out() {
        let dir = tempfile::tempdir().unwrap();
        let skill = dir.path().join("skill");
        let references = skill.join("references");
        write(references.join("real/one.md"), "1");
        write(skill.join("assets/two.md"), "2");
        write(dir.path().join("outside/secret.md"), "3");
        knot(&references);
        symlink("../assets", references.join("shared")).unwrap();
        symlink("real", references.join("again")).unwrap();
        symlink("../../outside", references.join("out")).unwrap();
        symlink("../../outside/secret.md", references.join("out.md")).unwrap();
        let listed = within(move || {
            let skill = skill.to_str().unwrap();
            let above = list_skill_subdir_files(skill, "../outside");
            (list_skill_subdir_files(skill, "references"), above)
        });
        assert_eq!(
            listed.0,
            ["references/real/one.md", "references/shared/two.md"]
        );
        assert!(listed.1.is_empty(), "{:?}", listed.1);
    }

    #[test]
    fn links_do_not_hold_up_a_fingerprint_or_lead_it_out() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        write(base.join("src/main.rs"), "main");
        write(base.join("node_modules/dep/index.js"), "dep");
        write(dir.path().join("outside/secret"), "3");
        knot(&base);
        symlink("node_modules/dep", base.join("dep")).unwrap();
        symlink("../outside", base.join("out")).unwrap();
        symlink("../outside/secret", base.join("out.txt")).unwrap();
        let hashes = within(move || capture_environment_fingerprint(base.to_str().unwrap(), 100));
        let mut names: Vec<_> = hashes.into_keys().collect();
        names.sort();
        assert_eq!(names, ["dep/index.js", "src/main.rs"]);
    }

    #[test]
    fn a_link_out_of_the_search_path_gives_no_skill() {
        let dir = tempfile::tempdir().unwrap();
        let text = |name: &str| format!("---\nname: {name}\n---\n{name} text");
        let workspace = dir.path().join("workspace");
        let skills = workspace.join("skills");
        write(skills.join("own/SKILL.md"), &text("own"));
        write(workspace.join("shared/near/SKILL.md"), &text("near"));
        write(dir.path().join("elsewhere/far/SKILL.md"), &text("far"));
        write(dir.path().join("elsewhere/note.md"), &text("note"));
        symlink("../../elsewhere/far", skills.join("far")).unwrap();
        symlink("../shared/near", skills.join("near")).unwrap();
        symlink("own", skills.join("alias")).unwrap();
        fs::create_dir(skills.join("borrowed")).unwrap();
        symlink(
            "../../../elsewhere/note.md",
            skills.join("borrowed/SKILL.md"),
        )
        .unwrap();
        let load = |bound: Option<&Path>| {
            let catalog = SkillCatalog::new();
            let path = skills.to_str().unwrap();
            let (mut loaded, diagnostics) = match bound {
                Some(bound) => catalog.add_search_path_within(path, bound.to_str().unwrap()),
                None => catalog.add_search_path(path),
            };
            loaded.sort();
            (loaded, diagnostics.len())
        };
        // the search path is all there is to it: `near` leads out of it, into the workspace
        assert_eq!(load(None), (vec!["own".to_string()], 3));
        let both = vec!["near".to_string(), "own".to_string()];
        assert_eq!(load(Some(&workspace)), (both, 2));
        // a search path that leads out of the workspace, and one that is itself a link
        symlink("../elsewhere", workspace.join("linked")).unwrap();
        let (catalog, path) = (SkillCatalog::new(), workspace.join("linked"));
        let path = path.to_str().unwrap();
        let (loaded, diagnostics) =
            catalog.add_search_path_within(path, workspace.to_str().unwrap());
        assert_eq!((loaded.len(), diagnostics.len()), (0, 1), "{diagnostics:?}");
        assert_eq!(catalog.add_search_path(path).0, ["far"]);
    }
}
