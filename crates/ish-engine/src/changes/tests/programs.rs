//! What git is started, and what git starts: nothing a session's command put there.

use super::*;
use ish_caps::own_program::commands_write_in;
use std::os::unix::fs::PermissionsExt as _;

/// The folder a stand-in is written to, the workspace, and the store's file.
const CASE: &str = "ISH_TEST_PLANTED_PROGRAM";

/// A program that only tells that it ran.
fn telltale(program: &Path, marker: &Path) {
    std::fs::create_dir_all(program.parent().unwrap()).unwrap();
    let text = format!("#!/bin/sh\necho \"$0\" >>'{}'\nexit 1\n", marker.display());
    std::fs::write(program, text).unwrap();
    std::fs::set_permissions(program, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// The session's part of the test below, in a process with its own `PATH`.
#[test]
fn a_command_plants_a_git() {
    let Ok(case) = std::env::var(CASE) else {
        return;
    };
    let parts: Vec<&Path> = case.split('|').map(Path::new).collect();
    let [planted, root, store, marker] = parts[..] else {
        panic!("{case}");
    };
    // A mount of a container is written by commands as the workspace is.
    commands_write_in(planted.ancestors().nth(3).unwrap());
    let sessions = Space::sessions_of(&store.join("sessions.db"), "p");
    let folders = [root.to_path_buf()];
    let tracker = ChangeTracker::open(&sessions, "p", &folders, Limits::default()).unwrap();
    let first = tracker.turn();
    tracker.command(|| {
        telltale(planted, marker);
        std::fs::write(root.join("a.txt"), "by a command\n").unwrap();
    });
    tracker.turn();
    tracker.command(|| {});
    let unwatched = tracker.unwatched();
    if std::env::var_os("ISH_TEST_ONLY_PLANTED").is_some() {
        // Not a word about a program that is missing: it is there, and not started.
        let why = &unwatched.first().unwrap().1;
        let why = why.to_string();
        assert!(why.contains("commands can write"), "{why}");
        assert!(why.contains(&*planted.to_string_lossy()), "{why}");
        return;
    }
    assert!(unwatched.is_empty());
    let back = tracker.back(first, true);
    assert!(
        back.contains(&("a.txt".to_string(), "restored".to_string())),
        "{back:?}"
    );
}

/// `PATH` of a developer often names folders of the project (`.venv/bin`, `node_modules/.bin`, `./bin`). A command
/// that writes `git` there, in the workspace or in a folder mounted into its container, has it started by nobody.
#[test]
fn git_a_command_wrote_is_not_started() {
    let system = std::env::var("PATH").unwrap();
    for (mounted, only) in [(false, false), (true, false), (false, true), (true, true)] {
        let space = repo();
        let marker = space.store.with_file_name("ran");
        let base = match mounted {
            true => space.store.with_file_name("mounted"),
            false => space.root.clone(),
        };
        let planted = base.join(".venv/bin/git");
        std::fs::create_dir_all(planted.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&space.store).unwrap();
        let bin = planted.parent().unwrap().display();
        let path = match only {
            true => format!("{bin}:.venv/bin::."),
            false => format!("{bin}:.venv/bin::.:{system}"),
        };
        let case = [&planted, &space.root, &space.store, &marker];
        let case = case.map(|path| path.display().to_string()).join("|");
        let mut child = Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "changes::tests::programs::a_command_plants_a_git",
            ])
            // Relative entries lead into the workspace.
            .current_dir(&space.root)
            .env("PATH", path)
            .env(CASE, case);
        if only {
            child.env("ISH_TEST_ONLY_PLANTED", "1");
        }
        let output = child.output().unwrap();
        let said = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{mounted} {only}: {said}");
        assert!(said.contains("1 passed"), "{said}");
        assert!(planted.is_file());
        assert!(!marker.exists(), "{mounted} {only}: it was started");
    }
}

/// Every program that git starts because a repository's own configuration names it. A command may have written that
/// configuration, and git runs outside the sandbox.
#[test]
fn git_starts_nothing_the_repository_names() {
    let space = repo();
    let ran = space.store.with_file_name("ran");
    let script = space.store.with_file_name("script");
    telltale(&script, &ran);
    let script = script.to_str().unwrap();
    // An object that only a fetch would bring, by a transport that is a command.
    space.write("gone.txt", "gone\n");
    space.write("kept.own", "kept\n");
    space.write(".gitattributes", "*.own filter=own diff=own\n");
    run(&space.root, &["add", "."]);
    run(&space.root, &["commit", "-q", "-m", "second"]);
    let gone = run(&space.root, &["rev-parse", "HEAD:gone.txt"]);
    let gone = gone.trim().to_string();
    let object = format!(".git/objects/{}/{}", &gone[..2], &gone[2..]);
    std::fs::remove_file(space.root.join(object)).unwrap();
    let remote = format!("ext::{script} %S");
    for (key, value) in [
        ("core.fsmonitor", script),
        ("core.pager", script),
        ("core.editor", script),
        ("core.askPass", script),
        ("core.sshCommand", script),
        ("core.gitProxy", script),
        ("core.alternateRefsCommand", script),
        ("pager.config", script),
        ("pager.ls-files", script),
        ("pager.diff-files", script),
        ("pager.cat-file", script),
        ("diff.external", script),
        ("diff.own.command", script),
        ("diff.own.textconv", script),
        ("filter.own.clean", script),
        ("filter.own.smudge", script),
        ("filter.own.process", script),
        ("filter.own.required", "true"),
        ("credential.helper", script),
        ("gpg.program", script),
        ("remote.origin.url", &remote),
        ("remote.origin.uploadpack", script),
        ("remote.origin.promisor", "true"),
        ("remote.origin.partialclonefilter", "blob:none"),
        ("extensions.partialClone", "origin"),
        ("core.repositoryformatversion", "1"),
        ("protocol.allow", "always"),
        ("protocol.ext.allow", "always"),
    ] {
        run(&space.root, &["config", key, value]);
    }
    let hooks = space.root.join(".git/hooks");
    for hook in ["post-index-change", "reference-transaction", "pre-auto-gc"] {
        telltale(&hooks.join(hook), &ran);
    }
    let _ = std::fs::remove_file(&ran);

    let tracker = space.tracker("s");
    let first = tracker.turn();
    tracker.command(|| {
        space.write("a.txt", "a2\n");
        space.write("kept.own", "KEPT\n");
        space.write("gone.txt", "GONE\n");
    });
    tracker.turn();
    let _ = tracker.all_changes(None);
    tracker.back(first, true);
    let mut read = Vec::new();
    let _ = git::each_blob(&space.root, std::slice::from_ref(&gone), |_, blob| {
        read.push(blob)
    });
    // As a git that does not know GIT_NO_LAZY_FETCH.
    let older = git::command(&space.root, &["cat-file", "blob", &gone])
        .unwrap()
        .env_remove("GIT_NO_LAZY_FETCH")
        .output()
        .unwrap();
    assert!(!older.status.success());
    let started = std::fs::read_to_string(&ran).unwrap_or_default();
    assert_eq!(started, "", "git started what the repository names");

    // The same questions asked without that care do start them.
    for args in [
        &["cat-file", "blob", &gone][..],
        &["diff-files", "--name-only"],
    ] {
        let _ = std::fs::remove_file(&ran);
        let _ = Command::new("git")
            .current_dir(&space.root)
            .args(args)
            .output();
        assert!(ran.exists(), "git {args:?} starts a program");
    }
}
