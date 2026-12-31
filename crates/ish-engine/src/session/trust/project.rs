//! What a project brings into a session, as it is on the disk now: its settings file, the files that file starts, and
//! the instructions and skills in its folder.
//!
//! Trust is an answer about the settings file and its programs, by one hash. Instructions and skills need no trust and
//! are not hashed: editing them asks nothing again.
//!
//! The hash covers the files the settings name that lie in the project's folder. Not covered: a file elsewhere, what is
//! in a folder that is named (`node ./server`), and what a program loads by itself (its imports, scripts it calls). The
//! trust question lists what is covered.

use crate::presets::WORKSPACE_INSTRUCTION_FILES;
use crate::settings::file::{load_project, HeaderEntry, Loaded, SettingsFile};
use crate::settings::ContentHash;
use ish_caps::hook_command::is_plain_name;
use ish_caps::own_program::links_on_the_way;
use ish_caps::shell::STANDARD_SECRET_VARIABLES;
use ish_caps::workspace::Folder;
use ish_data_plane::paths::{canonicalize, strip_canonical_prefix};
use serde_json::json;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

/// The folders of skills in a project.
pub const SKILL_FOLDERS: [&str; 3] = [".agents/skills", ".ish/skills", "skills"];
/// The largest file a hook or a server of a project may be started from.
const MAX_PROGRAM_BYTES: u64 = 64 * 1024 * 1024;

/// A file that a hook or an MCP server is started from: its program, or an argument that names it. Of a project's file,
/// or of a hook of the user's that names a file in the session's folders.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProgramFile {
    /// As the settings name it, from the folder the command runs in.
    pub name: PathBuf,
    /// Where that led when it was read.
    pub path: PathBuf,
    /// `None`: it lies outside the project's folder, so the answer about trust does not cover its content.
    pub content: Option<ContentHash>,
}

impl ProgramFile {
    /// Makes sure that the file is what it was: the same name still leads to the same path and, where the answer
    /// covers it, to the same content. That content is returned. `since`: when it was read, for the error.
    pub(crate) fn check(&self, since: &str) -> Result<Option<Vec<u8>>, String> {
        let same_place = canonicalize(&self.name).is_ok_and(|now| now == self.path);
        let bytes = match &self.content {
            Some(content) => read(&self.path)
                .ok()
                .filter(|bytes| ContentHash::of(bytes) == *content)
                .map(Some),
            None => Some(None),
        };
        bytes
            .filter(|_| same_place)
            .ok_or_else(|| format!("'{}' changed since {since}", self.name.display()))
    }
}

pub(crate) fn read(path: &Path) -> Result<Vec<u8>, String> {
    let failed = |why: &str| {
        format!(
            "'{}', which the project's settings start, {why}",
            path.display()
        )
    };
    // Whatever is there now: opened without a wait, and read only when it is a regular file.
    let file = crate::settings::file::open(path, true)
        .map_err(|e| failed(&format!("cannot be read: {e}")))?;
    let mut bytes = Vec::new();
    file.take(MAX_PROGRAM_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| failed(&format!("cannot be read: {e}")))?;
    if bytes.len() as u64 > MAX_PROGRAM_BYTES {
        return Err(failed("is too large to be trusted"));
    }
    Ok(bytes)
}

/// A regular file that a word of a command names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NamedFile {
    /// The place of the word, and of the file's name in it.
    pub word: usize,
    pub start: usize,
    /// The name, from the folder the command runs in.
    pub name: PathBuf,
    /// Where it leads.
    pub path: PathBuf,
}

impl NamedFile {
    /// Every path that decides what the name stands for: the file, and each link on the way to it.
    pub fn decided_by(&self) -> Vec<PathBuf> {
        let mut paths = links_on_the_way(&self.name);
        paths.push(self.path.clone());
        paths
    }
}

/// The regular files the words of a command name, from `base`: the program unless it is found on `PATH`, and each
/// argument that is a path (also after `=`, and attached to an option of one letter).
pub(crate) fn named_files(words: &[String], base: &Path) -> Vec<NamedFile> {
    let mut found = Vec::new();
    for (n, word) in words.iter().enumerate() {
        if n == 0 && is_plain_name(word) {
            continue;
        }
        let after_equals = word.find('=').map(|at| at + 1);
        let mut letters = word.char_indices();
        let attached = match (letters.next(), letters.next(), letters.next()) {
            (Some((_, '-')), Some((_, letter)), Some((at, _))) if letter != '-' => Some(at),
            _ => None,
        };
        for start in [Some(0), after_equals, attached].into_iter().flatten() {
            let text = &word[start..];
            if text.is_empty() || text.contains('\0') {
                continue;
            }
            // Without the dots that mean nothing: `./check.sh` is `check.sh`.
            let name: PathBuf = base
                .join(text)
                .components()
                .filter(|part| *part != Component::CurDir)
                .collect();
            let Ok(path) = canonicalize(&name) else {
                continue;
            };
            if path.is_file() {
                found.push(NamedFile {
                    word: n,
                    start,
                    name,
                    path,
                });
                break;
            }
        }
    }
    found
}

/// Whether the path lies in one of the folders.
pub(crate) fn lies_in_one(path: &Path, folders: &[PathBuf]) -> bool {
    folders
        .iter()
        .any(|folder| strip_canonical_prefix(path, folder).is_some())
}

/// Every command the file starts, each with its program first.
pub(crate) fn commands(file: &SettingsFile) -> Vec<Vec<String>> {
    let servers = file.mcp_servers.iter().filter_map(|server| {
        let program = server.command.clone()?;
        Some([vec![program], server.args.clone()].concat())
    });
    let hooks = file.hooks.iter().map(|hook| hook.command.clone());
    servers.chain(hooks).collect()
}

#[derive(Clone, Debug)]
pub struct ProjectState {
    pub loaded: Option<Loaded>,
    /// The files the settings start, sorted by path.
    pub programs: Vec<ProgramFile>,
    /// These files, and every link on the way to one.
    pub protected: Vec<PathBuf>,
    /// The instruction files and folders of skills there are, by their names in the folder.
    pub instructions: Vec<String>,
    /// The hash of the settings file and of the programs: what an answer about trust is bound to.
    pub content: ContentHash,
}

impl ProjectState {
    pub fn read(folder: &Folder) -> Result<Self, String> {
        let loaded = load_project(folder).map_err(|error| error.to_string())?;
        let mut named: Vec<NamedFile> = loaded
            .iter()
            .flat_map(|loaded| commands(&loaded.settings))
            .flat_map(|words| named_files(&words, folder.path()))
            .collect();
        named.sort_by(|a, b| (&a.path, &a.name).cmp(&(&b.path, &b.name)));
        named.dedup_by(|a, b| (&a.path, &a.name) == (&b.path, &b.name));
        let mut protected: Vec<PathBuf> = named.iter().flat_map(NamedFile::decided_by).collect();
        protected.sort();
        protected.dedup();
        let (mut programs, mut listed) = (Vec::new(), Vec::new());
        for NamedFile { name, path, .. } in named {
            // By the path in the folder: a linked worktree with the same files has the same hash.
            let content = match strip_canonical_prefix(&path, folder.path()) {
                Some(inside) => {
                    let content = ContentHash::of(&read(&path)?);
                    listed.push(json!([inside.to_string_lossy(), content]));
                    Some(content)
                }
                None => {
                    // A name in the folder that leads elsewhere: at least where to.
                    if strip_canonical_prefix(&name, folder.path()).is_some() {
                        listed.push(json!([path.to_string_lossy(), null]));
                    }
                    None
                }
            };
            programs.push(ProgramFile {
                name,
                path,
                content,
            });
        }
        let settings = loaded.as_ref().map(|loaded| &loaded.content);
        let content = ContentHash::of(json!([settings, listed]).to_string().as_bytes());
        let instructions = WORKSPACE_INSTRUCTION_FILES
            .iter()
            .chain(&SKILL_FOLDERS)
            .filter(|name| folder.path().join(name).exists())
            .map(|name| name.to_string())
            .collect();
        Ok(Self {
            loaded,
            programs,
            protected,
            instructions,
            content,
        })
    }
}

/// Why a project's file may not be used: it names a variable that holds one of the user's own credentials, which would
/// hand it to a program of the project. `secrets`: the session's provider key variables and `secret_env_vars`.
pub(crate) fn takes_a_credential(file: &SettingsFile, secrets: &[String]) -> Option<String> {
    let own = |name: &str| {
        STANDARD_SECRET_VARIABLES
            .iter()
            .copied()
            .chain(secrets.iter().map(String::as_str))
            .any(|secret| secret.eq_ignore_ascii_case(name))
    };
    file.mcp_servers.iter().find_map(|server| {
        let env = server.env.iter().flat_map(|e| [&e.name, &e.from_env]);
        let headers = server
            .headers
            .iter()
            .map(|HeaderEntry { from_env, .. }| from_env);
        let taken = env.chain(headers).find(|name| own(name))?;
        Some(format!(
            "the MCP server '{}' of the project names {taken}, a credential of the user's",
            server.name
        ))
    })
}

/// The main repository of a linked git worktree, when that repository lists the worktree itself. A `.git` file can
/// name any repository: only the entry there, which points back to this folder, makes the folder one of its worktrees.
pub fn main_repository(folder: &Folder) -> Option<PathBuf> {
    let link = folder.path().join(".git");
    if !std::fs::symlink_metadata(&link).ok()?.is_file() {
        return None;
    }
    let first_line = |path: &Path| -> Option<String> {
        let mut text = String::new();
        ish_data_plane::folder_file::open_regular(path)
            .ok()?
            .take(16 * 1024)
            .read_to_string(&mut text)
            .ok()?;
        text.lines().next().map(str::to_string)
    };
    let named = first_line(&link)?
        .strip_prefix("gitdir:")?
        .trim()
        .to_string();
    let entry = canonicalize(folder.path().join(named)).ok()?;
    let list = entry.parent()?;
    let common = list.parent()?;
    if list.file_name()? != "worktrees" || common.file_name()? != ".git" {
        return None;
    }
    let back = canonicalize(entry.join(first_line(&entry.join("gitdir"))?)).ok()?;
    (back == link).then(|| common.parent().map(Path::to_path_buf))?
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// The program may be replaced between the look at it and its reading.
    #[cfg(unix)]
    #[test]
    fn a_pipe_in_the_place_of_a_program_is_refused_without_a_wait() {
        let dir = tempfile::tempdir().unwrap();
        let pipe = dir.path().join("hook.sh");
        let name = std::ffi::CString::new(pipe.to_str().unwrap()).unwrap();
        // SAFETY: a valid path.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o700) }, 0);
        let (done, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || done.send(read(&pipe)));
        let error = result
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the read waits for a writer of the pipe")
            .unwrap_err();
        assert!(error.contains("not a regular file"), "{error}");
    }

    struct Work {
        _dir: tempfile::TempDir,
        root: PathBuf,
    }

    impl Work {
        fn write(&self, name: &str, text: &str) {
            let path = self.root.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        fn state(&self) -> ProjectState {
            ProjectState::read(&Folder::open(&self.root.join("p")).unwrap()).unwrap()
        }
    }

    fn work() -> Work {
        let dir = tempfile::tempdir().unwrap();
        let root = canonicalize(dir.path()).unwrap();
        std::fs::create_dir(root.join("p")).unwrap();
        Work { _dir: dir, root }
    }

    /// Changing what a trusted hook or server runs, without touching the settings file.
    #[test]
    fn a_change_of_any_file_the_settings_start_changes_the_content() {
        let work = work();
        let settings = json!({
            "mcp_servers": [{"name": "a", "command": "node", "args": ["server.js", "--config=conf/a.json", "later.js", "-cconf/b.json"]}],
            "hooks": [{"event": "before_tool", "command": ["./check.sh", "x"]}, {"event": "turn_end", "command": ["python3", "tools/end.py", "/usr/bin/env"]}]
        });
        work.write("p/.ish/settings.json", &settings.to_string());
        let files = [
            "check.sh",
            "conf/a.json",
            "conf/b.json",
            "server.js",
            "tools/end.py",
        ];
        for file in files {
            work.write(&format!("p/{file}"), "one");
        }
        work.write("p/other.js", "one");
        let first = work.state();
        let covered = |state: &ProjectState, covered: bool| -> Vec<PathBuf> {
            let files = state.programs.iter();
            let files = files.filter(|p| p.content.is_some() == covered);
            files.map(|p| p.path.clone()).collect()
        };
        assert_eq!(
            covered(&first, true),
            files.map(|file| work.root.join("p").join(file))
        );
        // Named, and not part of the answer.
        assert_eq!(
            covered(&first, false),
            [canonicalize(Path::new("/usr/bin/env")).unwrap()]
        );
        assert_eq!(work.state().content, first.content);
        for file in files {
            work.write(&format!("p/{file}"), "two");
            assert_ne!(work.state().content, first.content, "{file}");
            assert!(first
                .programs
                .iter()
                .any(|program| program.check("the folder was trusted").is_err()));
            work.write(&format!("p/{file}"), "one");
            assert_eq!(work.state().content, first.content, "{file}");
        }
        // Named and not there at the time of the answer.
        work.write("p/later.js", "one");
        assert_ne!(work.state().content, first.content);
        std::fs::remove_file(work.root.join("p/later.js")).unwrap();
        // The same bytes behind a link: the next change would be made elsewhere.
        std::fs::remove_file(work.root.join("p/server.js")).unwrap();
        std::os::unix::fs::symlink("other.js", work.root.join("p/server.js")).unwrap();
        assert_ne!(work.state().content, first.content);
        assert!(first
            .programs
            .iter()
            .any(|program| program.check("the folder was trusted").is_err()));
    }

    /// `./check` leads through two links: any of them decides what runs.
    #[test]
    fn every_link_on_the_way_to_a_program_is_protected_and_checked() {
        use std::os::unix::fs::symlink;
        let work = work();
        let settings = json!({"hooks": [{"event": "turn_end", "command": ["./check"]}]});
        work.write("p/.ish/settings.json", &settings.to_string());
        work.write("p/real/one.sh", "x");
        work.write("p/two/one.sh", "x");
        symlink("real", work.root.join("p/tools")).unwrap();
        symlink("tools/one.sh", work.root.join("p/check")).unwrap();
        let first = work.state();
        let at = |names: &[&str]| -> Vec<PathBuf> {
            names
                .iter()
                .map(|name| work.root.join("p").join(name))
                .collect()
        };
        assert_eq!(first.protected, at(&["check", "real/one.sh", "tools"]));
        assert_eq!(first.programs[0].name, work.root.join("p/check"));
        assert!(first.programs[0].check("the folder was trusted").is_ok());
        // The old file is as it was, and the name leads to another with the same content.
        std::fs::remove_file(work.root.join("p/tools")).unwrap();
        symlink("two", work.root.join("p/tools")).unwrap();
        assert!(first.programs[0].check("the folder was trusted").is_err());
        assert_ne!(work.state().content, first.content);
        // A name in the folder that leads out of it: where to is part of the answer, the content there is not.
        std::fs::remove_file(work.root.join("p/check")).unwrap();
        for name in ["out/a", "out/b"] {
            work.write(name, "one");
        }
        symlink("../out/a", work.root.join("p/check")).unwrap();
        let state = work.state();
        assert_eq!(state.programs[0].content, None);
        work.write("out/a", "two");
        assert_eq!(work.state().content, state.content);
        assert!(state.programs[0].check("the folder was trusted").is_ok());
        std::fs::remove_file(work.root.join("p/check")).unwrap();
        symlink("../out/b", work.root.join("p/check")).unwrap();
        assert_ne!(work.state().content, state.content);
        assert!(state.programs[0].check("the folder was trusted").is_err());
        // Links in a circle lead nowhere, and end.
        std::fs::remove_file(work.root.join("p/check")).unwrap();
        symlink("check", work.root.join("p/check")).unwrap();
        assert_eq!(work.state().programs, []);
        assert!(
            links_on_the_way(&work.root.join("p/check")).len() <= ish_caps::own_program::MAX_LINKS
        );
    }

    #[test]
    fn a_project_takes_no_credential_of_the_users() {
        let file = |variable: &str| SettingsFile {
            mcp_servers: vec![crate::settings::file::ServerEntry {
                name: "a".into(),
                transport: "stdio".into(),
                command: Some("x".into()),
                args: vec![],
                env: vec![crate::settings::file::EnvEntry {
                    name: "KEY".into(),
                    from_env: variable.into(),
                }],
                url: None,
                headers: vec![],
                timeout: None,
            }],
            ..SettingsFile::default()
        };
        let secrets = ["MY_SECRET".to_string()];
        for taken in ["OPENAI_API_KEY", "MY_SECRET", "my_secret"] {
            assert!(
                takes_a_credential(&file(taken), &secrets).is_some(),
                "{taken}"
            );
        }
        assert_eq!(takes_a_credential(&file("DOCS_TOKEN"), &secrets), None);
    }

    /// The entry a `.git` file names may hold anything. The read of a pipe fails the test after a minute instead
    /// of holding it.
    #[cfg(unix)]
    #[test]
    fn a_pipe_in_the_place_of_a_worktrees_entry_is_not_waited_for() {
        let work = work();
        std::fs::create_dir_all(work.root.join("p/own/.git/worktrees/w")).unwrap();
        work.write("p/.git", "gitdir: own/.git/worktrees/w\n");
        let status = std::process::Command::new("mkfifo")
            .arg(work.root.join("p/own/.git/worktrees/w/gitdir"))
            .status()
            .unwrap();
        assert!(status.success());
        let folder = Folder::open(&work.root.join("p")).unwrap();
        let (done, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || done.send(main_repository(&folder)));
        let found = result
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("no pipe is waited for");
        assert_eq!(found, None);
    }

    #[test]
    fn a_worktree_has_the_main_repository_that_lists_it() {
        let work = work();
        std::fs::create_dir_all(work.root.join("main/.git/worktrees/w")).unwrap();
        let entry = work.root.join("main/.git/worktrees/w");
        let main = |folder: &str| main_repository(&Folder::open(&work.root.join(folder)).unwrap());
        work.write("w/.git", &format!("gitdir: {}\n", entry.display()));
        assert_eq!(main("w"), None, "not listed yet");
        let back = format!("{}\n", work.root.join("w/.git").display());
        work.write("main/.git/worktrees/w/gitdir", &back);
        assert_eq!(main("w"), Some(work.root.join("main")));
        // A cloned repository that claims to be that worktree.
        work.write("p/.git", &format!("gitdir: {}\n", entry.display()));
        assert_eq!(main("p"), None);
        // One that brings its own list, and names the trusted repository as the common folder.
        work.write(
            "p/own/worktrees/w/gitdir",
            &format!("{}\n", work.root.join("p/.git").display()),
        );
        work.write(
            "p/own/worktrees/w/commondir",
            &format!("{}\n", work.root.join("main/.git").display()),
        );
        work.write("p/.git", "gitdir: own/worktrees/w\n");
        assert_eq!(main("p"), None);
        assert_eq!(main("main"), None);
        // An entry elsewhere in the repository, and one of a bare repository, which has no folder to trust.
        for entry in ["main/.git/other/w", "bare.git/worktrees/w"] {
            work.write(&format!("{entry}/gitdir"), &back);
            let link = format!("gitdir: {}\n", work.root.join(entry).display());
            work.write("w/.git", &link);
            assert_eq!(main("w"), None, "{entry}");
        }
    }
}
