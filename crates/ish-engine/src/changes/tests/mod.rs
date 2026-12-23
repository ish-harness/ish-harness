//! Tests of checkpoints, undo and changed files. The helpers here build a workspace and act in it
//! as a session's calls, as the user or as another session do.

mod basics;
mod files;
mod record;
mod reviewed;
mod rules;
mod undo;

use super::*;
use std::path::{Path, PathBuf};
use std::process::Command;

/// A workspace and a store folder of their own.
pub(super) struct Space {
    _dir: tempfile::TempDir,
    pub(super) root: PathBuf,
    pub(super) store: PathBuf,
}

pub(super) fn run(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@localhost",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// A folder without git.
pub(super) fn plain() -> Space {
    let dir = tempfile::tempdir().unwrap();
    let base = ish_data_plane::paths::canonicalize(dir.path()).unwrap();
    let (root, store) = (base.join("work"), base.join("store"));
    std::fs::create_dir(&root).unwrap();
    Space {
        _dir: dir,
        root,
        store,
    }
}

/// A repository with `a.txt` and `sub/b.txt` committed (`a\n` and `b\n`), and `*.log` ignored.
pub(super) fn repo() -> Space {
    let space = plain();
    run(&space.root, &["init", "-q", "-b", "main"]);
    run(&space.root, &["config", "core.autocrlf", "false"]);
    space.write("a.txt", "a\n");
    space.write("sub/b.txt", "b\n");
    space.write(".gitignore", "*.log\n");
    run(&space.root, &["add", "."]);
    run(&space.root, &["commit", "-q", "-m", "first"]);
    space
}

/// The journal's clock goes on by `ms`. (Each test has a thread of its own.)
pub(super) fn later(ms: i64) {
    hooks::AHEAD_MS.set(hooks::AHEAD_MS.get() + ms);
}

/// As [`repo`], with `count` files `many/0000.txt` and so on.
pub(super) fn many(count: usize) -> Space {
    let space = repo();
    for at in 0..count {
        space.write(&format!("many/{at:04}.txt"), format!("file {at}\n"));
    }
    run(&space.root, &["add", "."]);
    run(&space.root, &["commit", "-q", "-m", "many"]);
    space
}

/// A link to a folder; on Windows a junction.
pub(super) fn link_folder(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    {
        // a junction, which needs no privilege
        let made = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
    }
}

impl Space {
    pub(super) fn write(&self, name: &str, text: impl AsRef<[u8]>) {
        let path = self.root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// The text of a file, `None` when it is not there.
    pub(super) fn read(&self, name: &str) -> Option<String> {
        std::fs::read(self.root.join(name))
            .ok()
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
    }

    pub(super) fn tracker(&self, session: &str) -> ChangeTracker {
        self.tracker_with(session, Limits::default())
    }

    pub(super) fn tracker_with(&self, session: &str, limits: Limits) -> ChangeTracker {
        let folders = std::slice::from_ref(&self.root);
        let tracker = ChangeTracker::open(&self.store, session, folders, limits).unwrap();
        // the tests do not depend on the machine's disk
        tracker
            .inner
            .objects
            .ask_space(Box::new(|_| Some(u64::MAX)));
        tracker
    }
}

impl ChangeTracker {
    /// A prompt.
    pub(super) fn turn(&self) -> i64 {
        self.begin_turn(None, None, None).unwrap()
    }

    /// A `write` call of the session.
    pub(super) fn tool(&self, space: &Space, name: &str, text: &str) {
        self.tool_with(space, name, || space.write(name, text));
    }

    /// A file tool call that does `act` to `name`.
    pub(super) fn tool_with(&self, space: &Space, name: &str, act: impl FnOnce()) {
        let watch = self.watch_file(&space.root.join(name), None).unwrap();
        act();
        watch.finish().unwrap();
    }

    /// A command of the session that does `act`.
    pub(super) fn command(&self, act: impl FnOnce()) {
        let watch = self.begin_command(None).unwrap();
        act();
        watch.finish(false).unwrap();
    }

    /// What going back to `checkpoint` does to each file: its path and the outcome in short,
    /// with what commands changed when `commands`.
    pub(super) fn back(&self, checkpoint: i64, commands: bool) -> Vec<(String, String)> {
        let selection = Selection {
            paths: None,
            include_command_changes: commands,
        };
        outcomes(&self.restore(checkpoint, &selection).unwrap())
    }

    /// As [`Self::back`], for the files named.
    pub(super) fn back_named(
        &self,
        space: &Space,
        checkpoint: i64,
        names: &[&str],
    ) -> Vec<(String, String)> {
        let selection = Selection {
            paths: Some(names.iter().map(|name| space.root.join(name)).collect()),
            include_command_changes: false,
        };
        outcomes(&self.restore(checkpoint, &selection).unwrap())
    }
}

/// `restored`, `removed`, or the decision (`leave`, `conflict`, `unavailable`, `blocked`).
pub(super) fn outcomes(report: &Report) -> Vec<(String, String)> {
    report
        .files
        .iter()
        .map(|file| {
            let outcome = match &file.outcome {
                Outcome::Restored => "restored",
                Outcome::Removed => "removed",
                Outcome::NotRestored { why } => match why {
                    Decision::Restore => "restore",
                    Decision::Leave { .. } => "leave",
                    Decision::Conflict { .. } => "conflict",
                    Decision::Unavailable { .. } => "unavailable",
                    Decision::Blocked { .. } => "blocked",
                },
            };
            (file.path.clone(), outcome.to_string())
        })
        .collect()
}

pub(super) fn pairs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect()
}

/// Every file below the workspace with its bytes, git's own files included; and the times of
/// the files outside `.git`.
pub(super) fn everything(root: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    let mut found = std::collections::BTreeMap::new();
    let mut todo = vec![root.to_path_buf()];
    while let Some(folder) = todo.pop() {
        for entry in std::fs::read_dir(folder).unwrap().flatten() {
            let path = entry.path();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                todo.push(path);
            } else if kind.is_symlink() {
                let target = std::fs::read_link(&path).unwrap();
                found.insert(path, target.to_string_lossy().into_owned().into_bytes());
            } else {
                let bytes = std::fs::read(&path).unwrap();
                found.insert(path, bytes);
            }
        }
    }
    found
}
