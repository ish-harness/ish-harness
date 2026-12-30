//! What a session gives its tools beside their own sandbox: folders added to the working directory, and the names of
//! variables that hold a secret. It travels with the task, so the tools of a subagent have it too.

use crate::os_sandbox::LocalSandbox;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;

use parking_lot::RwLock;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reach {
    /// Canonical paths.
    pub folders: Vec<PathBuf>,
    /// Kept out of the environment of commands.
    pub secret_env: Vec<String>,
    /// ish's own files and folders in the session's folders: a search leaves them out.
    pub own_files: Vec<PathBuf>,
}

impl Reach {
    /// The added folder that `path` of a call lies in, and the path made absolute; `None`: it is for `sandbox` as it
    /// is, which also says so when no folder holds the path. A link is followed first, so one that leads out of the
    /// folder does not count as in it.
    pub fn folder_of(&self, sandbox: &LocalSandbox, path: &str) -> Option<(PathBuf, String)> {
        if self.folders.is_empty() || sandbox.isolated || sandbox.read_path(path).is_ok() {
            return None;
        }
        let absolute = sandbox.working_dir().join(path).into_os_string();
        let absolute = absolute.into_string().ok()?;
        self.folders.iter().find_map(|folder| {
            let mut there = sandbox.clone();
            there.root_dir.clone_from(folder);
            let holds = there.tool_path(&absolute).is_ok();
            holds.then(|| (folder.clone(), absolute.clone()))
        })
    }

    /// The sandbox that `path` of a call to read is for, `sandbox` itself or one of an added folder, and the path in
    /// it. `Err`: it is a file of ish's own.
    pub fn sandbox_of(
        &self,
        sandbox: &LocalSandbox,
        path: &str,
    ) -> Result<(LocalSandbox, String), String> {
        let mut there = sandbox.clone();
        there.own_files.clone_from(&self.own_files);
        let mut path = path.to_string();
        if let Some((folder, absolute)) = self.folder_of(sandbox, &path) {
            there.root_dir = folder;
            path = there.search_root(&absolute)?.1;
        }
        let own = there.read_path(&path);
        if own.is_ok_and(|resolved| there.is_own_file(&resolved)) {
            return Err(format!("Access denied: '{path}' is a file of ish's own"));
        }
        Ok((there, path))
    }
}

tokio::task_local! {
    static REACH: Arc<RwLock<Reach>>;
}

pub async fn within<F: Future>(reach: Arc<RwLock<Reach>>, future: F) -> F::Output {
    REACH.scope(reach, future).await
}

/// What the running task has, for one it starts.
pub fn carried() -> Arc<RwLock<Reach>> {
    REACH.try_with(Arc::clone).unwrap_or_default()
}

/// What the session of the running task gives; nothing outside a session.
pub fn current() -> Reach {
    REACH
        .try_with(|reach| reach.read().clone())
        .unwrap_or_default()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::coding_tools::ToolSelection;
    use ish_data_plane::tool_backend::ToolBackend;
    use serde_json::{json, Value};

    struct Work {
        _dir: tempfile::TempDir,
        root: PathBuf,
        tools: Vec<Arc<dyn ToolBackend>>,
        reach: Arc<RwLock<Reach>>,
    }

    fn tools_of(sandbox: &LocalSandbox) -> Vec<Arc<dyn ToolBackend>> {
        let all = ToolSelection {
            glob: true,
            grep: true,
            ..ToolSelection::default()
        };
        sandbox.coding_tools(&all).tools
    }

    /// `main` (the sandbox), `added` and `other` beside each other, a file in each.
    fn work() -> Work {
        let dir = tempfile::tempdir().unwrap();
        let root = ish_data_plane::paths::canonicalize(dir.path()).unwrap();
        for folder in ["main", "added", "other"] {
            std::fs::create_dir(root.join(folder)).unwrap();
            std::fs::write(root.join(folder).join("a.txt"), format!("in {folder}\n")).unwrap();
        }
        let sandbox = LocalSandbox::new(root.join("main").to_str().unwrap());
        let reach = Reach {
            folders: vec![root.join("added")],
            ..Reach::default()
        };
        Work {
            _dir: dir,
            tools: tools_of(&sandbox),
            reach: Arc::new(RwLock::new(reach)),
            root,
        }
    }

    impl Work {
        async fn call(&self, tool: &str, arguments: Value) -> Result<String, String> {
            let tool = self.tools.iter().find(|t| t.name() == tool).unwrap();
            within(self.reach.clone(), tool.call(arguments)).await
        }
        fn path(&self, name: &str) -> String {
            self.root.join(name).to_string_lossy().into_owned()
        }
    }

    /// A search in an added folder names the folder on every line it found, whatever the first name looks like,
    /// and not on what it says about the search.
    #[tokio::test]
    async fn a_found_name_that_looks_like_a_note_keeps_its_folder() {
        let mut work = work();
        let all = ToolSelection {
            ls: true,
            glob: true,
            grep: true,
            ..ToolSelection::default()
        };
        let sandbox = LocalSandbox::new(&work.path("main"));
        work.tools = sandbox.coding_tools(&all).tools;
        let added = work.path("added");
        for (first, pattern) in [("(draft).txt", "*.txt"), ("Errors.md", "[Ea]*")] {
            std::fs::write(work.root.join("added").join(first), "needle\n").unwrap();
            let line = format!("{added}/{first}");
            let listed = work.call("ls", json!({"path": added})).await.unwrap();
            assert!(
                listed.starts_with(&format!("{added}:\n{first}\n")),
                "{listed}"
            );
            let found = work
                .call("glob", json!({"pattern": pattern, "path": added}))
                .await
                .unwrap();
            assert_eq!(found, format!("{line}\n{added}/a.txt"));
            std::fs::write(work.root.join("added/z.bin"), "needle\0").unwrap();
            let grepped = work
                .call("grep", json!({"pattern": "needle", "path": added}))
                .await
                .unwrap();
            assert_eq!(
                grepped,
                format!("{line}:1: needle\n[not searched: 1 binary file]")
            );
            std::fs::remove_file(work.root.join("added").join(first)).unwrap();
            std::fs::remove_file(work.root.join("added/z.bin")).unwrap();
        }
        let none = work
            .call("glob", json!({"pattern": "*.rs", "path": added}))
            .await
            .unwrap();
        assert_eq!(none, "(no matches found)");
    }

    #[tokio::test]
    async fn every_tool_works_in_an_added_folder_and_in_no_other() {
        let work = work();
        std::os::unix::fs::symlink(work.root.join("other"), work.root.join("added/out")).unwrap();
        let calls = |folder: &str| {
            let file = format!("{folder}/a.txt");
            [
                ("read", json!({ "path": file })),
                ("grep", json!({"path": folder, "pattern": "in "})),
                ("glob", json!({"path": folder, "pattern": "*.txt"})),
                (
                    "edit",
                    json!({"path": file, "old_string": "in ", "new_string": "In "}),
                ),
                (
                    "write",
                    json!({"path": format!("{folder}/new.txt"), "content": "n"}),
                ),
                ("bash", json!({"command": "cat a.txt", "cwd": folder})),
            ]
        };
        // by its full path, and from the working folder
        for folder in [work.path("added"), "../added".into()] {
            std::fs::write(work.root.join("added/a.txt"), "in added\n").unwrap();
            for (tool, arguments) in calls(&folder) {
                let done = work.call(tool, arguments).await;
                assert!(done.is_ok(), "{tool} {folder}: {done:?}");
            }
            assert_eq!(
                std::fs::read(work.root.join("added/a.txt")).unwrap(),
                b"In added\n"
            );
        }
        let found = work
            .call("grep", json!({"path": "../added", "pattern": "added"}))
            .await;
        assert!(found.unwrap().contains(&work.path("added/a.txt")));
        for folder in [
            work.path("other"),
            "../other".into(),
            work.path("added/out"),
        ] {
            for (tool, arguments) in calls(&folder) {
                let done = work.call(tool, arguments).await;
                let text = done.clone().unwrap_or_else(|error| error);
                assert!(text.contains("denied"), "{tool} {folder}: {done:?}");
            }
        }
        assert_eq!(
            std::fs::read(work.root.join("other/a.txt")).unwrap(),
            b"in other\n"
        );
        assert!(!work.root.join("other/new.txt").exists());
        // and the sandbox's own folder as before
        let read = work.call("read", json!({"path": "a.txt"})).await.unwrap();
        assert!(read.contains("in main"));
        // a folder that is taken away is out of reach at once
        work.reach.write().folders.clear();
        let gone = json!({"path": work.path("added/a.txt")});
        assert!(work.call("read", gone).await.is_err());
    }

    /// A relative path starts from the working folder, also one that leads into an added folder.
    #[test]
    fn a_relative_path_into_an_added_folder_starts_from_the_working_folder() {
        let work = work();
        std::fs::create_dir(work.root.join("main/sub")).unwrap();
        let sandbox = LocalSandbox::new(&work.path("main"))
            .with_working_dir("sub")
            .unwrap();
        let found = work
            .reach
            .read()
            .folder_of(&sandbox, "../../added/a.txt")
            .map(|(folder, _)| folder);
        assert_eq!(found, Some(work.root.join("added")));
    }

    /// ish's store can lie in a folder of the session. It has the text of every session.
    #[tokio::test]
    async fn a_search_leaves_out_the_files_of_ish_itself() {
        let work = work();
        for folder in ["main", "added"] {
            std::fs::create_dir(work.root.join(folder).join("own")).unwrap();
            std::fs::write(work.root.join(folder).join("own/log"), "in own\n").unwrap();
            std::os::unix::fs::symlink("own/log", work.root.join(folder).join("link")).unwrap();
        }
        let search = |path: String| json!({"path": path, "pattern": "in "});
        let before = work.call("grep", search(work.path("main"))).await.unwrap();
        assert!(before.contains("in own"), "{before}");
        work.reach.write().own_files =
            vec![work.root.join("main/own"), work.root.join("added/own")];
        for folder in ["main", "added"] {
            let found = work.call("grep", search(work.path(folder))).await.unwrap();
            assert!(found.contains(&format!("in {folder}")), "{found}");
            assert!(!found.contains("in own"), "{found}");
            assert!(found.contains("ish's own files"), "{found}");
            for named in ["own", "own/log", "link"] {
                let path = work.path(&format!("{folder}/{named}"));
                let found = work.call("grep", search(path)).await.unwrap();
                assert!(!found.contains("in own"), "{named}: {found}");
                assert!(found.contains("[not searched"), "{named}: {found}");
            }
        }
    }

    /// In an isolated sandbox a command has ish's environment.
    #[tokio::test]
    async fn a_command_does_not_see_the_sessions_secrets() {
        let mut work = work();
        let mut sandbox = LocalSandbox::new(&work.path("main"));
        sandbox.isolated = true;
        work.tools = tools_of(&sandbox);
        const NAME: &str = "ISH_TEST_DECLARED_SECRET";
        // Setting it here would race the tests that run beside this one, so a child of this
        // test binary runs the test with it.
        if std::env::var_os(NAME).is_none() {
            let test = std::thread::current().name().unwrap().to_owned();
            let ran = std::process::Command::new(std::env::current_exe().unwrap())
                .args([test.as_str(), "--exact"])
                .env(NAME, "declared-secret-value")
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&ran.stdout);
            assert!(ran.status.success() && said.contains("1 passed"), "{said}");
            return;
        }
        let value = std::env::var(NAME).unwrap();
        let show = json!({"command": format!("echo \"[${NAME}]\"")});
        let before = work.call("bash", show.clone()).await.unwrap();
        work.reach.write().secret_env = vec![NAME.into()];
        let after = work.call("bash", show).await.unwrap();
        assert!(before.contains(&format!("[{value}]")), "{before}");
        assert!(after.contains("[]"), "{after}");
    }
}
