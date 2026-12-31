use super::*;

fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
}

#[test]
fn a_policy_reads_back_from_its_arguments() {
    let policy = apply::Policy {
        write: vec!["/a b".into(), "/c".into()],
        hide: vec!["/a b/x".into()],
        show: vec!["/a b/x/y".into()],
        protect: vec!["/c/y".into()],
        network: true,
        mounts: true,
        terminals: true,
        shared_memory: Some("/d".into()),
        max_abi: 3,
        seatbelt: "(version 1)\n".into(),
    };
    let mut back = apply::Policy::default();
    let arguments = policy.arguments();
    for pair in arguments.chunks(2) {
        back.argument(pair[0].to_str().unwrap(), pair[1].clone())
            .unwrap();
    }
    assert_eq!(back, policy);
    assert!(back.argument("--confine-else", "x".into()).is_err());
    assert!(back.argument("--confine-network", "yes".into()).is_err());
}

#[test]
fn writable_folders_are_resolved_and_none_lies_in_another() {
    let dir = tempfile::tempdir().unwrap();
    let top = ish_data_plane::paths::canonicalize(dir.path()).unwrap();
    for name in ["a/deep", "a-b", "c"] {
        std::fs::create_dir_all(top.join(name)).unwrap();
    }
    let roots = |names: &[&str]| -> Vec<String> {
        names
            .iter()
            .map(|n| top.join(n).to_str().unwrap().to_owned())
            .collect()
    };
    let kept = writable(&roots(&["c", "a/deep", "a", "a-b", "a"])).unwrap();
    assert_eq!(kept, [top.join("a"), top.join("a-b"), top.join("c")]);
    assert!(writable(&roots(&["missing"]))
        .unwrap_err()
        .contains("missing"));
    let whole = top.ancestors().last().unwrap().to_str().unwrap().to_owned();
    assert!(writable(&[whole])
        .unwrap_err()
        .contains("whole file system"));
}

#[test]
fn a_path_is_resolved_also_when_its_end_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let top = ish_data_plane::paths::canonicalize(dir.path()).unwrap();
    std::fs::create_dir(top.join("a")).unwrap();
    let found = resolved(&[top.join("a"), top.join("a/no/such"), "relative".into()]);
    assert_eq!(found, [top.join("a"), top.join("a/no/such")]);
}

#[test]
fn the_users_keys_lie_in_the_home_folder() {
    let home = if cfg!(windows) { "C:\\home" } else { "/home/u" };
    let found = key_paths(&env(&[("HOME", home)]));
    let system = system_home();
    // Also in the folder the system records: `HOME` may be another for this one process.
    for home in [Some(Path::new(home)), system.as_deref()]
        .into_iter()
        .flatten()
    {
        for name in [
            ".ssh",
            ".aws",
            ".config/gcloud",
            ".netrc",
            ".cargo/credentials.toml",
            ".cargo/credentials",
        ]
        .iter()
        .chain(&[".pypirc", ".gem/credentials"])
        {
            assert!(found.contains(&home.join(name)), "{name} in {home:?}");
        }
        assert!(!found.contains(&home.join(".npmrc")));
    }
    assert_eq!(found.len(), 14 * (1 + usize::from(system.is_some())));
    let found = key_paths(&env(&[("HOME", "relative")]));
    assert_eq!(found.len(), 14 * usize::from(system.is_some()));
}

/// A worktree's `.git` opens its repository only when the repository names the worktree back.
#[test]
fn a_worktree_file_opens_only_the_repository_that_records_it() {
    let dir = tempfile::tempdir().unwrap();
    let top = ish_data_plane::paths::canonicalize(dir.path()).unwrap();
    let (work, common) = (top.join("work"), top.join("main/.git"));
    let own = common.join("worktrees/work");
    std::fs::create_dir_all(&own).unwrap();
    std::fs::create_dir_all(common.join("objects")).unwrap();
    std::fs::create_dir(&work).unwrap();
    std::fs::write(common.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(own.join("commondir"), "../..\n").unwrap();
    std::fs::write(
        own.join("gitdir"),
        format!("{}\n", work.join(".git").display()),
    )
    .unwrap();
    assert!(linked_worktree_folders(&work).is_empty(), "no .git");
    std::fs::write(work.join(".git"), format!("gitdir: {}\n", own.display())).unwrap();
    assert_eq!(
        linked_worktree_folders(&work),
        std::slice::from_ref(&common)
    );
    // Another folder's `.git` file that says the same.
    let other = top.join("other");
    std::fs::create_dir(&other).unwrap();
    std::fs::copy(work.join(".git"), other.join(".git")).unwrap();
    assert!(linked_worktree_folders(&other).is_empty(), "not recorded");
    // And one that names a folder that is no repository's.
    let plain = top.join("plain");
    std::fs::create_dir(&plain).unwrap();
    std::fs::write(work.join(".git"), format!("gitdir: {}\n", plain.display())).unwrap();
    assert!(linked_worktree_folders(&work).is_empty(), "no repository");
}

#[test]
fn caches_move_to_the_temporary_folder_unless_they_are_writable() {
    let dir = tempfile::tempdir().unwrap();
    let top = ish_data_plane::paths::canonicalize(dir.path()).unwrap();
    let (temp, work) = (top.join("tmp"), top.join("work"));
    std::fs::create_dir_all(work.join("cache")).unwrap();
    let cache = work.join("cache");
    let vars = env(&[
        ("GOCACHE", cache.to_str().unwrap()),
        ("PIP_CACHE_DIR", top.to_str().unwrap()),
    ]);
    let set: BTreeMap<_, _> = environment(&temp, &[work], &vars).into_iter().collect();
    assert_eq!(set["TMPDIR"], temp.to_str().unwrap());
    assert_eq!(
        set["PIP_CACHE_DIR"],
        temp.join("cache/pip").to_str().unwrap()
    );
    assert!(!set.contains_key("GOCACHE"));
}

#[test]
fn a_failed_commands_note_names_the_setting_and_says_what_held_it() {
    let settings = ConfinementSettings {
        setting: "`sandbox`".into(),
        ..Default::default()
    };
    let mut status = ConfinementStatus {
        files: true,
        network: true,
        ..Default::default()
    };
    let note = failure_note(&settings, &status, "npm install", false);
    for part in [
        "no network",
        "localhost",
        "package caches",
        "set by `sandbox`",
    ] {
        assert!(note.contains(part), "{part}: {note}");
    }
    assert!(!note.contains("git") && !note.contains("job"));
    for command in ["kill $(cat pid)", "pkill -f vite", "npm stop; killall node"] {
        let note = failure_note(&settings, &status, command, false);
        assert!(note.contains("ask the user to end the job"), "{note}");
    }
    assert!(!failure_note(&settings, &status, "cat skills", false).contains("job"));
    assert_eq!(note.contains("/usr/bin/mktemp"), cfg!(target_os = "macos"));
    assert!(failure_note(&settings, &status, " git config a.b c", false).contains("git's settings"));
    assert!(!note.contains("unconfined"));
    assert!(failure_note(&settings, &status, "true", true).contains("`unconfined`"));
    status.network = false;
    assert!(!failure_note(&settings, &status, "true", false).contains("network"));
}

#[test]
fn every_limit_has_a_word_and_a_sentence_of_its_own() {
    let words: std::collections::BTreeSet<String> = Limit::ALL
        .iter()
        .map(|limit| serde_json::to_value(limit).unwrap().to_string())
        .collect();
    let sentences: std::collections::BTreeSet<_> =
        Limit::ALL.iter().map(|limit| limit.sentence()).collect();
    assert_eq!((words.len(), sentences.len()), (8, 8));
}

/// ish's own folder is closed but for the sandbox's own outputs, and said to be open when it cannot be.
#[test]
fn ishs_own_folders_are_closed_or_named_as_open() {
    let dir = tempfile::tempdir().unwrap();
    let top = ish_data_plane::paths::canonicalize(dir.path()).unwrap();
    let (work, state) = (top.join("work"), top.join("state"));
    let output = state.join("outputs/one");
    std::fs::create_dir_all(&output).unwrap();
    std::fs::create_dir(&work).unwrap();
    let mut paths = Paths::default();
    own_paths(
        &mut paths,
        std::slice::from_ref(&state),
        std::slice::from_ref(&work),
        &output,
    );
    assert!(paths.own.contains(&state) && paths.limits.is_empty());
    assert_eq!(paths.show, std::slice::from_ref(&output));
    let mut paths = Paths::default();
    let writable = std::slice::from_ref(&top);
    own_paths(&mut paths, std::slice::from_ref(&state), writable, &output);
    assert!(!paths.own.contains(&state));
    assert_eq!(paths.limits, [Limit::CredentialsReadable]);
}

/// The profile refuses by default; the rules for a folder come before those for what lies in it.
#[cfg(unix)]
#[test]
fn a_seatbelt_profile_ends_with_the_rules_that_decide() {
    let policy = apply::Policy {
        write: vec!["/work \"q\"".into(), "/state/a/tmp".into()],
        hide: vec!["/state".into()],
        show: vec!["/state/a".into()],
        protect: vec!["/work \"q\"/.git/hooks".into()],
        ..Default::default()
    };
    let text = seatbelt::profile(&policy).unwrap();
    assert!(text.starts_with("(version 1)\n(deny default)\n"));
    assert!(!text.contains("(allow network") && !text.contains("mDNSResponder"));
    let expected = r##"(allow file-read* file-write* (subpath "/work \"q\""))
(deny file-write-create (literal "/work \"q\""))
(deny file-write-unlink (literal "/work \"q\""))
(deny file-read* file-write* (regex #"^/[sS][tT][aA][tT][eE](/|$)"))
(deny file-read* file-write* (subpath "/state"))
(allow file-read-metadata (literal "/state"))
(allow file-read* (subpath "/state/a"))
(deny file-write-unlink (literal "/work \"q\"/.git"))
(allow file-read-metadata (literal "/state/a"))
(allow file-read* file-write* (subpath "/state/a/tmp"))
(deny file-write* (regex #"^/[wW][oO][rR][kK] [^/][qQ][^/]/\.[gG][iI][tT]/[hH][oO][oO][kK][sS](/|$)"))
(deny file-write* (subpath "/work \"q\"/.git/hooks"))
(deny file-write-create (literal "/state/a/tmp"))
(deny file-write-unlink (literal "/state/a/tmp"))
"##;
    assert!(text.ends_with(expected), "{text}");
    let on = apply::Policy {
        network: true,
        ..policy.clone()
    };
    assert!(seatbelt::profile(&on)
        .unwrap()
        .contains("(allow network-outbound (remote ip))"));
    let bad = apply::Policy {
        write: vec!["/a\n(allow default)".into()],
        ..policy
    };
    assert!(seatbelt::profile(&bad).is_err());
}

/// No Apple event goes to another application, which would act for the command unconfined.
#[cfg(unix)]
#[test]
fn a_seatbelt_profile_lets_no_apple_event_out() {
    for network in [false, true] {
        let policy = apply::Policy {
            network,
            ..Default::default()
        };
        let text = seatbelt::profile(&policy).unwrap();
        assert!(!text.contains("appleevent-send"));
        assert!(!text.contains("com.apple.coreservices.appleevents"));
    }
}

/// The expression for a protected path takes that path in any case, what lies in it, and nothing else.
#[cfg(unix)]
/// The marks that are nothing special in an expression stand in a class, with no backslash before them.
#[test]
fn an_expression_escapes_only_what_needs_it() {
    let text = any_case(Path::new("/a~b,c@d'e=f (1)"));
    let expected = r"^/[aA][~][bB][,][cC][@][dD]['][eE][=][fF] \(1\)(/|$)";
    assert_eq!(text, expected);
}

/// What a call would write in is what the session was opened with, or the call is refused.
#[cfg(unix)]
#[test]
fn a_link_in_the_place_of_a_writable_folder_is_refused() {
    use std::os::unix::fs::symlink;
    if status().reason.is_some() {
        println!("not run here: no confinement");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let top = dir.path().canonicalize().unwrap();
    for name in ["work", "more", "output", "outside"] {
        std::fs::create_dir(top.join(name)).unwrap();
    }
    let (work, more, output) = (top.join("work"), top.join("more"), top.join("output"));
    let settings = ConfinementSettings {
        folders: vec![more.clone()],
        ..Default::default()
    };
    let plan = || for_call(&settings, &[], &work, &output, &Default::default()).map(drop);
    plan().unwrap();
    for name in CALL_FOLDERS {
        let folder = output.join(name);
        if !folder.exists() {
            continue; // not one of this system's
        }
        std::fs::remove_dir_all(&folder).unwrap();
        symlink(top.join("outside"), &folder).unwrap();
        let error = plan().unwrap_err();
        assert!(error.contains("is not a folder"), "{name}: {error}");
        std::fs::remove_file(&folder).unwrap();
        plan().unwrap();
    }
    for folder in [&work, &more] {
        std::fs::remove_dir(folder).unwrap();
        symlink(top.join("outside"), folder).unwrap();
        let error = plan().unwrap_err();
        assert!(error.contains("no longer the folder it was"), "{error}");
        std::fs::remove_file(folder).unwrap();
        std::fs::create_dir(folder).unwrap();
        plan().unwrap();
    }
    assert_eq!(top.join("outside").read_dir().unwrap().count(), 0);
}

/// A folder named through a link is the one the link led to when the sandbox was made.
#[cfg(unix)]
#[test]
fn where_a_folder_lies_is_settled_with_the_sandbox() {
    let dir = tempfile::tempdir().unwrap();
    let top = dir.path().canonicalize().unwrap();
    for name in ["work", "one", "two"] {
        std::fs::create_dir(top.join(name)).unwrap();
    }
    let named = top.join("named");
    std::os::unix::fs::symlink(top.join("one"), &named).unwrap();
    let settings = ConfinementSettings {
        folders: vec![named.clone()],
        ..Default::default()
    };
    let sandbox = crate::LocalSandbox::new(top.join("work").to_str().unwrap());
    let sandbox = sandbox.with_confinement(settings);
    let settled = sandbox.confinement.as_deref().unwrap().clone();
    assert_eq!(settled.folders, [top.join("one")]);
    // Given its own settings again, it does not look a second time.
    std::fs::rename(top.join("one"), top.join("moved")).unwrap();
    std::os::unix::fs::symlink(top.join("two"), top.join("one")).unwrap();
    let again = sandbox.with_confinement(settled);
    let folders = &again.confinement.as_deref().unwrap().folders;
    assert_eq!(folders, &[top.join("one")]);
}

#[test]
fn a_protected_path_in_any_case_is_that_path_alone() {
    let matches = |path: &str, tried: &str| {
        let expression = any_case(Path::new(path));
        regex::bytes::Regex::new(&format!("(?-u){expression}"))
            .unwrap()
            .is_match(tried.as_bytes())
    };
    for (path, same, others) in [
        (
            "/w/.ish",
            &["/w/.ish", "/W/.ISH", "/w/.Ish/settings"][..],
            &[
                "/w/dist/publish/x",
                "/w/finish",
                "/w/xish",
                "/w/.ishes",
                "/w/a/.ish",
            ][..],
        ),
        (
            "/w/.git/config",
            &["/w/.git/config", "/w/.GIT/Config"],
            &[
                "/w/sub/.git/config",
                "/w/a.git/config",
                "/w/.git/config.lock",
                "/w/xgit/config",
            ],
        ),
        (
            "/a (1)+[b]{2}*?^$|\\~@,'=/x",
            &["/A (1)+[B]{2}*?^$|\\~@,'=/X/y"],
            &["/a 1b2/x", "/a (1)++[b]{2}*?^$|\\~@,'=/x"],
        ),
        ("/w/é\"/h", &["/w/é\"/h", "/w/É\"/H"], &["/w/a/b/h", "/w/h"]),
    ] {
        for tried in same {
            assert!(matches(path, tried), "{path} is {tried}");
        }
        for tried in others {
            assert!(!matches(path, tried), "{path} is not {tried}");
        }
    }
}

/// Where a file can be kept from being made, the ones git would take other settings from are named too.
#[test]
fn files_git_may_yet_find_are_named_where_they_can_be_kept_away() {
    let dir = tempfile::tempdir().unwrap();
    let git = dir.path().join(".git");
    std::fs::create_dir_all(git.join("worktrees/w")).unwrap();
    for missing in [false, true] {
        let found = git_paths(dir.path(), None, missing);
        for name in [
            "commondir",
            "config.worktree",
            "worktrees/w/config.worktree",
        ] {
            assert_eq!(found.contains(&git.join(name)), missing, "{name}");
        }
    }
}

#[test]
fn the_commands_folders_go_and_the_stored_outputs_stay() {
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("output");
    remove_call_folders(&output).unwrap();
    for name in CALL_FOLDERS {
        std::fs::create_dir_all(output.join(name).join("deep")).unwrap();
    }
    std::fs::write(output.join("bash-1.out"), "x").unwrap();
    remove_call_folders(&output).unwrap();
    let left: Vec<_> = std::fs::read_dir(&output).unwrap().flatten().collect();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].file_name(), "bash-1.out");
}

/// A view that cannot be made says which option runs the commands all the same.
#[cfg(target_os = "linux")]
#[test]
fn the_error_of_a_failed_view_names_the_way_out() {
    assert!(apply::Prepared::step(2).contains("--sandbox off"));
}

#[test]
fn ishs_settings_and_sessions_are_among_its_own_folders() {
    let top = if cfg!(windows) { "C:\\" } else { "/" };
    let at = |name: &str| Path::new(top).join(name);
    let text = |name: &str| at(name).to_str().unwrap().to_owned();
    let (home, data) = (text("home"), text("data"));
    let found = own_folders(
        &[at("chosen")],
        &env(&[("HOME", home.as_str()), ("XDG_DATA_HOME", data.as_str())]),
    );
    let sessions = if cfg!(target_os = "macos") {
        "home/Library/Application Support/ish"
    } else if cfg!(windows) {
        "home/AppData/Roaming/ish"
    } else {
        "home/.local/share/ish"
    };
    for name in ["chosen", "home/.ish", "data/ish", sessions] {
        assert!(found.contains(&at(name)), "{name}: {found:?}");
    }
}

/// A folder that is both ish's own and a workspace cannot be closed, and is said to be open.
#[test]
fn an_own_folder_that_is_the_workspace_is_named_as_open() {
    let dir = tempfile::tempdir().unwrap();
    let work = ish_data_plane::paths::canonicalize(dir.path()).unwrap();
    let work = std::slice::from_ref(&work);
    let mut paths = Paths::default();
    own_paths(&mut paths, work, work, Path::new("/elsewhere"));
    assert!(paths.own.is_empty());
    assert_eq!(paths.limits, [Limit::CredentialsReadable]);
}

/// Submodules (a name with a slash, one in another, one of a linked worktree) bring settings and hooks.
#[test]
fn the_settings_of_submodules_are_gits_too() {
    let dir = tempfile::tempdir().unwrap();
    let git = dir.path().join(".git");
    let modules = [
        "modules/a",
        "modules/b/c",
        "modules/a/modules/d",
        "worktrees/w/modules/e",
    ];
    for module in modules {
        std::fs::create_dir_all(git.join(module)).unwrap();
        std::fs::write(git.join(module).join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(git.join(module).join("config.worktree"), "").unwrap();
    }
    let found = git_paths(dir.path(), None, false);
    for module in [""].iter().chain(&modules) {
        for name in ["config", "hooks"] {
            assert!(
                found.contains(&git.join(module).join(name)),
                "{module}/{name}"
            );
        }
    }
    for module in modules {
        assert!(
            found.contains(&git.join(module).join("config.worktree")),
            "{module}"
        );
    }
    let deep = git.join("modules").join(["x"; 40].join("/"));
    std::fs::create_dir_all(&deep).unwrap();
    std::fs::write(deep.join("HEAD"), "").unwrap();
    let found = git_paths(dir.path(), None, false);
    assert!(found
        .iter()
        .any(|path| path.ends_with("x") && deep.starts_with(path)));
}

mod starting_programs {
    use super::super::programs::{decide, ProgramPlace, ProgramStart};
    use super::*;
    use sha2::{Digest, Sha256};

    struct Work {
        _dir: tempfile::TempDir,
        work: PathBuf,
        copies: PathBuf,
        trusted: BTreeMap<PathBuf, String>,
    }

    impl Work {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let top = ish_data_plane::paths::canonicalize(dir.path()).unwrap();
            let (work, outside) = (top.join("work"), top.join("outside"));
            for folder in [&work, &outside] {
                std::fs::create_dir(folder).unwrap();
                std::fs::write(folder.join("hook.sh"), "trusted").unwrap();
            }
            let hash = Sha256::digest(b"trusted");
            let hash = hash.iter().map(|b| format!("{b:02x}")).collect();
            Work {
                trusted: [(work.join("hook.sh"), hash)].into(),
                copies: top.join("copies"),
                _dir: dir,
                work,
            }
        }

        fn start(&self, words: &[&str], trusted: bool, keeps: bool) -> ProgramStart {
            let words: Vec<String> = words.iter().map(|word| word.to_string()).collect();
            let place = ProgramPlace {
                base: &self.work,
                folders: std::slice::from_ref(&self.work),
                trusted: trusted.then_some(&self.trusted),
                copies: &self.copies,
            };
            decide(&words, &place, keeps).unwrap()
        }
    }

    fn not_started(start: ProgramStart, why: &str) {
        match start {
            ProgramStart::NotStarted(text) => assert!(text.contains(why), "{text}"),
            other => panic!("started: {other:?}"),
        }
    }

    #[test]
    fn a_file_of_a_trusted_project_starts_from_a_copy_of_what_was_trusted() {
        let at = Work::new();
        for words in [
            ["./hook.sh", "x"],
            ["python3", "hook.sh"],
            ["node", "--file=hook.sh"],
        ] {
            let ProgramStart::Copied(copied) = at.start(&words, true, false) else {
                panic!("{words:?}")
            };
            let n = usize::from(words[0] != "./hook.sh");
            assert_eq!(copied[1 - n], words[1 - n]);
            let file = Path::new(copied[n].trim_start_matches("--file="));
            assert!(
                file.starts_with(&at.copies) && file.ends_with("hook.sh"),
                "{file:?}"
            );
            assert_eq!(std::fs::read(file).unwrap(), b"trusted");
        }
        // A copy that is not what it should be is made again.
        let ProgramStart::Copied(copied) = at.start(&["./hook.sh"], true, false) else {
            panic!()
        };
        std::fs::remove_file(&copied[0]).unwrap();
        std::fs::write(&copied[0], "other").unwrap();
        at.start(&["./hook.sh"], true, false);
        assert_eq!(std::fs::read(&copied[0]).unwrap(), b"trusted");
        // Changed since, and a file that was never shown.
        std::fs::write(at.work.join("hook.sh"), "changed").unwrap();
        not_started(at.start(&["./hook.sh"], true, false), "any more");
        std::fs::write(at.work.join("new.sh"), "x").unwrap();
        not_started(at.start(&["sh", "new.sh"], true, false), "not among");
    }

    #[test]
    fn only_a_file_of_a_workspace_folder_that_can_be_changed_is_held_back() {
        let at = Work::new();
        not_started(at.start(&["./hook.sh"], false, false), "cannot prevent");
        let outside = at.work.parent().unwrap().join("outside/hook.sh");
        for words in [
            vec!["hook.sh"], // a program on PATH, whatever lies in the folder
            vec!["npx", "-y", "server"],
            vec![outside.to_str().unwrap()],
            vec!["server", "."],
        ] {
            let start = at.start(&words, false, false);
            assert_eq!(start, ProgramStart::AsNamed, "{words:?}");
        }
        // Where the file can be kept as it is, it starts as it is.
        assert_eq!(at.start(&["./hook.sh"], false, true), ProgramStart::AsNamed);
    }

    /// What a link in the workspace leads to can be another file the next time, wherever that lies.
    #[cfg(unix)]
    #[test]
    fn a_link_in_the_workspace_is_held_back_everywhere() {
        let at = Work::new();
        let link = |to: &str, name: &str| {
            std::os::unix::fs::symlink(to, at.work.join(name)).unwrap();
        };
        link("../outside/hook.sh", "out");
        link("hook.sh", "in");
        link("../outside", "folder");
        for name in ["./out", "./in", "folder/hook.sh"] {
            not_started(at.start(&[name], false, true), "cannot prevent");
        }
        assert!(matches!(
            at.start(&["./in"], true, true),
            ProgramStart::Copied(_)
        ));
    }

    #[test]
    fn copies_do_not_lie_in_a_workspace_folder() {
        let mut at = Work::new();
        at.copies = at.work.join("copies");
        let words = ["./hook.sh".to_string()];
        let place = ProgramPlace {
            base: &at.work,
            folders: std::slice::from_ref(&at.work),
            trusted: Some(&at.trusted),
            copies: &at.copies,
        };
        assert!(decide(&words, &place, false)
            .unwrap_err()
            .contains("workspace folder"));
        assert!(!at.copies.exists());
    }
}

/// A CI job that allows user namespaces says so with `ISH_REQUIRE_MOUNT_NAMESPACE=1`: without one its tests would show
/// the weaker protection only.
#[test]
fn a_machine_that_is_to_have_a_mount_namespace_keeps_files() {
    if std::env::var_os("ISH_REQUIRE_MOUNT_NAMESPACE").is_some_and(|v| v == "1") {
        assert!(keeps_files(), "{:?}", status());
    }
    let open = SandboxLimit::open_files(&limits_in(&[], &[]));
    assert_eq!(open.is_some(), status().files && !keeps_files(), "{open:?}");
}

/// Where the machine allows no mount namespace a command has no pseudo-terminals, and all else works.
#[cfg(all(target_os = "linux", feature = "test-hooks"))]
#[test]
fn without_a_mount_view_there_are_no_terminals() {
    if let Some(reason) = status().reason {
        assert!(
            std::env::var_os("ISH_REQUIRE_CONFINEMENT").is_none_or(|v| v != "1"),
            "{reason}"
        );
        println!("not run here: {reason}");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().canonicalize().unwrap();
    let env = std::env::vars().collect();
    let (planned, _) = for_call(&Default::default(), &[], &work, &work, &env).unwrap();
    let script = "(exec 3<>/dev/ptmx) 2>/dev/null && echo terminal; echo x > made; cat made";
    let output = planned
        .limited_to(u32::MAX, false)
        .command("/bin/sh".as_ref(), &["-c".into(), script.into()], &work)
        .unwrap()
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&output.stdout);
    assert_eq!(said, "x\n", "{output:?}");
}

/// A second reading of the same limits, such as for a client that loads the session while a call waits to run, takes
/// nothing back; other limits do.
#[test]
fn a_release_stays_while_the_limits_are_the_same() {
    let sandbox = SessionSandbox::new(SandboxMode::Workspace, vec![], true);
    if !status().files {
        eprintln!("not run here: a_release_stays_while_the_limits_are_the_same");
        return;
    }
    let call = vec!["c1".to_string()];
    sandbox.let_out(call.clone(), "run");
    sandbox.set(SandboxMode::Workspace, vec![], vec![], true);
    assert!(sandbox.lets_out(&call, "run"));
    sandbox.set(SandboxMode::WorkspaceNetwork, vec![], vec![], true);
    assert!(!sandbox.lets_out(&call, "run"));
}

/// A permission to run outside holds once, for the call it was given for: ids of the model are unique within a run
/// only, so a subagent's call may carry its parent's, and one of a later turn an earlier one's.
#[tokio::test]
async fn a_release_is_for_its_own_call_and_ends_with_it() {
    use crate::jobs::{current_job_owner, with_job_call, with_job_owner, JobOwner};
    let sandbox = std::sync::Arc::new(SessionSandbox::new(SandboxMode::Off, vec![], true));
    let ids = |ids: &[&str]| ids.iter().map(|id| id.to_string()).collect::<Vec<_>>();
    let (parent, child, sibling) = (ids(&["c1"]), ids(&["c1", "c1"]), ids(&["c2"]));
    sandbox.let_out(child.clone(), "run");
    assert!(!sandbox.take_let_out(&parent, "run") && !sandbox.take_let_out(&sibling, "run"));
    assert!(sandbox.take_let_out(&child, "run"));
    assert!(!sandbox.take_let_out(&child, "run"), "once");
    sandbox.let_out(parent.clone(), "run");
    assert!(!sandbox.take_let_out(&child, "run") && !sandbox.take_let_out(&sibling, "run"));
    sandbox.turn_ended();
    assert!(!sandbox.lets_out(&parent, "run"), "a later turn");
    let owner = JobOwner {
        id: "session".into(),
        sandbox: Some(sandbox.clone()),
        call: Vec::new(),
    };
    let given = async {
        let call = current_job_owner().unwrap().call;
        sandbox.let_out(call.clone(), "run");
        assert!(sandbox.lets_out(&call, "run"));
    };
    with_job_owner(Some(owner), with_job_call("c1", given)).await;
    assert!(!sandbox.lets_out(&parent, "run"), "the call is over");
}

/// Naming a path for a file rule opens nothing: a named pipe nobody writes to would hold it up for good. The static
/// builds use another C library, whose `O_ACCMODE` has the flag in it.
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[test]
fn a_path_is_named_for_a_rule_without_opening_it() {
    use std::os::fd::AsRawFd;
    let dir = tempfile::tempdir().unwrap();
    let pipe = dir.path().join("pipe");
    let text = std::ffi::CString::new(pipe.to_str().unwrap()).unwrap();
    // SAFETY: `text` is a NUL-terminated string.
    assert_eq!(unsafe { libc::mkfifo(text.as_ptr(), 0o600) }, 0);
    let (done, waited) = std::sync::mpsc::channel();
    std::thread::spawn(move || done.send(apply::name(&pipe)));
    let limit = std::time::Duration::from_secs(20);
    let file = waited.recv_timeout(limit).expect("no wait").unwrap();
    // SAFETY: `file` is an open descriptor.
    let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
    assert_eq!(flags & 0x20_0000, 0x20_0000, "{flags:#o}");
}
