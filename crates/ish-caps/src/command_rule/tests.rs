use super::*;

/// A `PATH` as the system writes it. On Windows `/usr/bin:/bin` is one entry, and none that names a folder.
const SYSTEM_PATH: &str = if cfg!(windows) {
    r"C:\Windows\System32;C:\Windows"
} else {
    "/usr/bin:/bin"
};

struct Place {
    _dir: tempfile::TempDir,
    folders: FolderSet,
}

/// `main` (the working folder, with `sub/` and `a.txt`), `extra` (a second folder) and `outside`.
fn place() -> Place {
    let dir = tempfile::tempdir().unwrap();
    for folder in ["main/sub", "extra", "outside"] {
        std::fs::create_dir_all(dir.path().join(folder)).unwrap();
        std::fs::write(dir.path().join(folder).join("a.txt"), "x").unwrap();
    }
    let mut folders = FolderSet::new(&dir.path().join("main")).unwrap();
    folders.add(&dir.path().join("extra")).unwrap();
    Place { _dir: dir, folders }
}

impl Place {
    fn scope(&self) -> CommandScope<'_> {
        CommandScope {
            folders: &self.folders,
            cwd: self.folders.cwd().path(),
            shell: Path::new("/bin/bash"),
            programs: &[],
            path: SYSTEM_PATH,
        }
    }

    fn exact(&self, text: &str) -> CommandRule {
        let folder = self.folders.cwd().path().to_path_buf();
        CommandRule::exact(text.into(), Some(folder)).unwrap()
    }

    fn covered(&self, rules: &[CommandRule], text: &str) -> bool {
        let rules: Vec<&CommandRule> = rules.iter().collect();
        covered_on(text, &rules, &self.scope(), false).is_ok()
    }

    /// The offered rules: prefixes end in ` *`.
    fn offers(&self, text: &str) -> Result<Vec<String>, Refusal> {
        derive_on(text, &[], &self.scope(), false).map(|rules| rules.iter().map(written).collect())
    }
}

fn written(rule: &CommandRule) -> String {
    match rule.words() {
        Some(words) => format!("{} *", quote(words)),
        None => rule.command().unwrap().to_string(),
    }
}

/// Prefix rules, from their words as a command line.
fn rules(texts: &[&str]) -> Vec<CommandRule> {
    texts
        .iter()
        .map(|text| {
            let words = parse(text).unwrap().remove(0).words;
            CommandRule::prefix(words, None).unwrap_or_else(|e| panic!("{text}: {e}"))
        })
        .collect()
}

#[test]
fn a_rule_covers_the_commands_it_states() {
    let place = place();
    let rules = rules(&["cargo test", "ls", "mytool lint", "git status", "tail"]);
    for text in [
        "cargo test",
        "cargo test -p ish-caps --lib folders",
        "  cargo\ttest  ",
        "cargo 'test' \"--lib\"",
        "c\\argo test",
        "cargo test 2>&1 | tail -20",
        "cargo test > /dev/null 2>&1",
        "cargo test && mytool lint; ls -la || git status",
        "cargo test\nls\n\nmytool lint\n",
        "cargo test &&\n  ls",
        "cd sub && cargo test",
        "cd ./sub && ls ../a.txt",
        "cd sub && ls | tail && ls",
        "chdir sub && cargo test",
        "ls 'a && rm b' \"; rm c\"",
        "cargo test -- 'name with $dollar and `tick`'",
        "ls 'ünï'",
    ] {
        assert!(place.covered(&rules, text), "{text:?}");
    }
    for text in [
        "cargo build",
        "cargo",
        "cargo testing",
        "cargo --config x test",
        "mytool",
        "./cargo test",
        "/tmp/cargo test",
        "Cargo test",
        "git -c core.pager=evil status",
        "git -C /tmp status",
        "",
        "   \n ",
    ] {
        assert!(!place.covered(&rules, text), "{text:?}");
    }
}

/// Every form that could run or reach something the rule does not state, each with the rule's command in it.
#[test]
fn no_compound_form_slips_past_a_rule() {
    let place = place();
    let rules = rules(&["safe", "cat", "ls", "echo"]);
    for ok in ["safe", "safe x", "echo x | cat", "ls; safe"] {
        assert!(place.covered(&rules, ok), "{ok:?}");
    }
    for text in [
        // operators
        "safe && evil",
        "safe || evil",
        "safe; evil",
        "safe ;evil",
        "safe & evil",
        "safe & safe",
        "safe &",
        "safe &>/dev/null",
        "safe&evil",
        "safe\nevil",
        "safe | evil",
        "safe |& evil",
        "safe|evil",
        "evil && safe",
        "evil | cat",
        "safe && cd sub && evil",
        "safe;;evil",
        "&& safe",
        "safe &&",
        "safe |",
        // substitutions and expansions
        "safe $(evil)",
        "safe \"$(evil)\"",
        "safe `evil`",
        "safe \"`evil`\"",
        "safe <(evil)",
        "safe >(evil)",
        "safe $HOME",
        "safe ${x:=evil}",
        "safe \"${x@P}\"",
        "safe $((1+1))",
        "safe $[1+1]",
        "safe $'\\x3bevil'",
        "safe $\"evil\"",
        "$(echo evil)",
        "$SAFE",
        // files
        "safe > file",
        "safe >file",
        "safe >> file",
        "safe >| file",
        "safe 2> file",
        "safe &> file",
        "safe &>> /dev/null",
        "safe >& file",
        "safe < file",
        "safe <> file",
        "safe 3>&1",
        "safe >/dev/nullx",
        "safe >/dev/null/../sda",
        "safe >'/dev/null'",
        "safe x>/dev/null",
        "> file safe",
        ">/dev/null",
        // `dash` runs what follows `&>/dev/null` as a command
        "echo &>/dev/null evil",
        "echo &>/dev/null &>/dev/null evil",
        // here-documents
        "cat <<EOF\nx\nEOF",
        "cat <<'EOF' | sh\nevil\nEOF",
        "cat <<< evil",
        // assignments
        "PATH=. safe",
        "X=1 safe",
        "X=1",
        "X+=1 safe",
        "X[0]=1 safe",
        "LD_PRELOAD=./evil.so safe",
        // groups, functions, control flow
        "(evil)",
        "( safe )",
        "{ evil; }",
        "{ safe; }",
        "safe() { evil; }; safe",
        "function safe { evil; }",
        "if safe; then evil; fi",
        "while safe; do evil; done",
        "for x in a; do evil; done",
        "case x in x) evil;; esac",
        "[[ -n x ]]",
        "! safe",
        "time safe",
        "coproc evil",
        // patterns, braces, home folder, comments
        "safe *",
        "safe ?",
        "safe [ab]",
        "safe a{b,c}",
        "safe ~/x",
        "safe ~root",
        "safe a=~/x",
        "safe # x",
        "#safe",
        // escapes and line continuation
        "safe \\\nevil",
        "safe \"a\\\nb\"",
        "sa\\\nfe",
        "safe \\",
        "safe 'open",
        "safe \"open",
        // white space and characters that are not what they seem
        "safe\u{a0}x",
        "safe\rx",
        "safe\u{2028}evil",
        "safe\u{b}x",
        "safe \0x",
        "safe \u{202e}x",
        "safe '\u{200b}'",
        "safe\u{ff1b}evil",
        "safe \u{e9}",
        "s\u{430}fe x",
        "\u{ff53}afe",
        // the shell's own commands change what follows
        "alias safe=evil; safe",
        "export PATH=.; safe",
        "eval safe",
        "source safe",
        ". safe",
        "exec safe",
        "command safe",
        "builtin echo x",
        "hash -p ./evil safe; safe",
        "set -- x; safe",
        "printf -v PATH .; safe",
        "test -v 'a[$(evil)]'",
        "[ -v x ]",
        "trap evil EXIT",
        "read x",
        "cd /tmp && safe",
        "cd ../outside && safe",
        "cd - && safe",
        "cd && safe",
        "cd sub sub && safe",
        "cd sub; safe",
        "cd sub\nsafe",
        // Runs in the first folder when `cd` fails.
        "cd sub && safe; safe",
        "cd sub && safe || safe",
        // The folder changes for the left side of a pipe only.
        "cd sub | cat a.txt",
        "cd sub | cat ../a.txt",
        "chdir sub | cat",
        "chdir sub; safe",
        "safe && chdir sub",
        "+safe",
        "cd sub && cd .. && safe",
        "cd $PWD && safe",
        "cd sub || safe",
        "cd sub",
        "safe && cd sub",
        "pushd sub && safe",
    ] {
        assert!(!place.covered(&rules, text), "{text:?}");
    }
}

/// Programs that run other commands: no rule states how they start, and an allowed inner command does not allow them.
#[test]
fn a_program_that_runs_others_is_allowed_exactly_or_not_at_all() {
    let place = place();
    let inner = rules(&["safe", "cat", "echo"]);
    for text in [
        "env safe",
        "env X=1 safe",
        "xargs safe",
        "cat a.txt | xargs safe",
        "sh -c safe",
        "bash -c 'safe'",
        "/bin/sh -c safe",
        "sudo safe",
        "timeout 5 safe",
        "nice -n 5 safe",
        "nohup safe",
        "ssh host safe",
        "find . -exec safe ';'",
        "git -c alias.x='!evil' x",
        "python -c 'print(1)'",
        "python3.12 -c 'print(1)'",
        "node -e 1",
        "perl -e 1",
        "awk 'BEGIN{system(\"evil\")}'",
        "sed 's/x/evil/e'",
    ] {
        assert!(!place.covered(&inner, text), "{text:?}");
        let start = text.split(' ').next().unwrap();
        // `git *` and `find *` have lists of their own.
        if !matches!(start, "find" | "git" | "cat") {
            let wide = CommandRule::prefix(vec![start.into()], None).unwrap();
            assert!(wide.allow_refusal().is_some(), "{start}");
            assert!(!place.covered(&[wide], text), "{start}");
        }
        // Allowed as the whole text: that text, and nothing more.
        assert_eq!(place.offers(text).unwrap(), [text]);
        let exact = [place.exact(text)];
        assert!(place.covered(&exact, text), "{text:?}");
        for other in [
            format!("{text} more"),
            format!("{text} "),
            format!("{text}; ls"),
        ] {
            assert!(!place.covered(&exact, &other), "{other}");
        }
    }
}

#[test]
fn no_rule_allows_a_program_that_runs_others_by_its_start() {
    let place = place();
    for program in programs::RUNNERS {
        let wide = CommandRule::prefix(vec![program.to_string()], None).unwrap();
        assert!(wide.allow_refusal().is_some(), "{program}");
        assert!(
            !place.covered(&[wide], &format!("{program} safe")),
            "{program}"
        );
        let reject = &rules(&["git push"])[0];
        let text = format!("{program} git push");
        let found = restricts_on(reject, &text, Path::new("/bin/bash"), false);
        assert_eq!(found, Match::Unknown, "{program}");
    }
}

/// The text is compared before it is read: nothing in it has a meaning, and nothing but itself is covered.
#[test]
fn an_exact_rule_is_one_text_in_one_folder() {
    let place = place();
    for text in ["echo $(date) > f", "cat <<EOF\nx\nEOF", "a & b", "X=1 make"] {
        let rule = [place.exact(text)];
        assert!(place.covered(&rule, text), "{text}");
        assert!(!place.covered(&rule, &format!("cd sub && {text}")));
        assert!(!place.covered(&rule, &text.replace(' ', "  ")));
        // The same text in another folder is another command.
        let sub = place.folders.cwd().path().join("sub");
        let there = CommandScope {
            cwd: &sub,
            ..place.scope()
        };
        assert!(covered_on(text, &[&rule[0]], &there, false).is_err());
    }
    let unbound = CommandRule::exact("make".into(), None).unwrap();
    assert!(unbound.allow_refusal().is_some());
    assert!(!place.covered(&[unbound], "make"));
    // What a person cannot see is written out.
    assert!(place
        .exact("a\u{202e}b\nc")
        .describe()
        .contains("a\\u{202e}b\\u{a}c"));
}

/// `./build.sh` allowed in one folder is another program in the next.
#[test]
fn a_rule_with_a_relative_path_holds_in_its_folder_only() {
    let place = place();
    let words = || vec!["./build.sh".to_string()];
    let unbound = CommandRule::prefix(words(), None).unwrap();
    assert!(unbound.allow_refusal().is_some());
    assert!(!place.covered(&[unbound], "./build.sh"));
    let sub = place.folders.cwd().path().join("sub");
    let rule = [CommandRule::prefix(words(), Some(sub.clone())).unwrap()];
    assert!(rule[0]
        .describe()
        .ends_with(&format!("in {}", sub.display())));
    assert!(place.covered(&rule, "cd sub && ./build.sh x"));
    for text in ["./build.sh", "cd ../extra && ./build.sh", "sub/build.sh"] {
        assert!(!place.covered(&rule, text), "{text}");
    }
    let bound = |words: &[&str]| {
        let words = words.iter().map(|w| w.to_string()).collect();
        CommandRule::prefix(words, None)
            .unwrap()
            .allow_refusal()
            .is_some()
    };
    assert!(bound(&["mytool", "scripts/x.py"]) && bound(&["mytool", "--file=a/b"]));
    assert!(!bound(&["mytool", "https://example.com/x"]));
    // On Windows a path without a drive depends on the folder: it is on that folder's drive.
    assert_eq!(bound(&["/usr/bin/mytool"]), cfg!(windows));
}

#[test]
fn a_line_too_long_to_read_is_not_covered() {
    let place = place();
    let rules = rules(&["ls"]);
    let line = |n: usize| vec!["ls"; n].join(";");
    assert!(place.covered(&rules, &line(MAX_COMMANDS)));
    assert!(!place.covered(&rules, &line(MAX_COMMANDS + 1)));
    let long = |n: usize| format!("ls '{}'", "x".repeat(n - 5));
    assert!(parse(&long(MAX_COMMAND_BYTES)).is_ok());
    assert!(parse(&long(MAX_COMMAND_BYTES + 1)).is_err());
}

/// An allowed command cannot be used on what git, ish, a hook or a server runs next.
#[test]
fn a_prefix_covers_no_argument_that_is_run_later() {
    let place = place();
    let rules = rules(&["cp", "ls"]);
    let program = [place.folders.cwd().path().join("check.sh")];
    let scope = CommandScope {
        programs: &program,
        ..place.scope()
    };
    let covered = |text: &str| covered_on(text, &[&rules[0], &rules[1]], &scope, false).is_ok();
    assert!(covered("cp a.txt b.txt"));
    for text in [
        "cp a.txt .git/hooks/pre-commit",
        "cp a.txt .ish/settings.json",
        "cp a.txt check.sh",
        "cp a.txt sub/../check.sh",
    ] {
        assert!(!covered(text), "{text}");
    }
}

/// The value of a one-dash option may be attached to its letter, also after other letters: `-oFILE`, `-sSoFILE`.
#[test]
fn a_prefix_covers_no_attached_value_that_is_run_later() {
    let place = place();
    let rules = rules(&["curl"]);
    let program = [place.folders.cwd().path().join("hook.sh")];
    let scope = CommandScope {
        programs: &program,
        ..place.scope()
    };
    let covered = |text: &str| covered_on(text, &[&rules[0]], &scope, false).is_ok();
    for text in [
        "curl -o page.html x",
        "curl -opage.html x",
        "curl -sS x",
        "curl -ohook.txt x",
    ] {
        assert!(covered(text), "{text}");
    }
    for text in [
        "curl -o hook.sh x",
        "curl --output=hook.sh x",
        "curl -ohook.sh x",
        "curl -sSohook.sh x",
        "curl -o.git x",
        "curl -o.ish x",
    ] {
        assert!(!covered(text), "{text}");
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("/etc/hosts", place.folders.cwd().path().join("away")).unwrap();
        assert!(!covered("curl -oaway x"));
    }
}

/// A folder written by the model whose settings name programs: `cd x && git status` ran one of them.
#[test]
fn git_is_covered_only_in_a_session_folders_own_repository() {
    let place = place();
    let main = place.folders.cwd().path().to_path_buf();
    let rules = rules(&["git status", "ls"]);
    std::fs::create_dir(main.join(".git")).unwrap();
    std::fs::write(main.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    for text in ["git status", "cd sub && git status"] {
        assert!(place.covered(&rules, text), "{text}");
    }
    let make = |folder: &str, names: &[&str]| {
        std::fs::create_dir_all(main.join(folder).join("in")).unwrap();
        for name in names {
            std::fs::write(main.join(folder).join(name), "x").unwrap();
        }
    };
    make("bare", &["HEAD", "objects", "refs", "config"]);
    make("linked", &["HEAD", "commondir"]);
    make("own", &[".git"]);
    make("plain", &["HEAD", "objects"]);
    for folder in ["bare", "bare/in", "linked/in", "own", "own/in"] {
        let line = |command: &str| format!("cd {folder} && {command}");
        assert!(!place.covered(&rules, &line("git status")), "{folder}");
        assert!(place.covered(&rules, &line("ls")), "{folder}");
        assert_eq!(
            place.offers(&line("git status")).unwrap(),
            [line("git status")]
        );
    }
    assert!(place.covered(&rules, "cd plain/in && git status"));
    // The session's folder is a bare repository itself.
    let mut folders = FolderSet::new(&main.join("bare")).unwrap();
    folders.add(&main.join("own")).unwrap();
    let scope = CommandScope {
        folders: &folders,
        cwd: folders.cwd().path(),
        ..place.scope()
    };
    let covered = |text: &str| covered_on(text, &[&rules[0]], &scope, false).is_ok();
    assert!(!covered("git status"));
    // A folder of the session has its own repository.
    assert!(covered("cd ../own && git status"));
}

/// `cd vendored && git status` in a submodule, and in a folder that only says it is one.
#[test]
fn git_is_covered_in_a_submodule_of_the_sessions_repository() {
    let place = place();
    let main = place.folders.cwd().path().to_path_buf();
    let rules = rules(&["git status"]);
    for folder in [
        "main/.git/modules/lib",
        "main/.git/worktrees/tree",
        "main/.git/other/lib",
        "main/lib",
        "main/tree",
        "main/fake",
        "main/fake.git/modules/lib",
        "outside/.git/modules/lib",
    ] {
        std::fs::create_dir_all(main.parent().unwrap().join(folder)).unwrap();
    }
    let covered = |folder: &str, gitdir: &str| {
        std::fs::write(main.join(folder).join(".git"), gitdir).unwrap();
        place.covered(&rules, &format!("cd {folder} && git status"))
    };
    let worktree = main.join(".git/worktrees/tree");
    assert!(covered("lib", "gitdir: ../.git/modules/lib\n"));
    assert!(covered(
        "tree",
        &format!("gitdir: {}\n", worktree.display())
    ));
    for gitdir in [
        "gitdir: ../.git\n",
        "gitdir: ../.git/modules\n",
        "gitdir: ../.git/other/lib\n",
        "gitdir: ../.git/modules/missing\n",
        "gitdir: ../.git/modules/../../fake.git/modules/lib\n",
        "gitdir: ../fake.git/modules/lib\n",
        "gitdir: ../../outside/.git/modules/lib\n",
        "../.git/modules/lib\n",
        "",
    ] {
        assert!(!covered("fake", gitdir), "{gitdir:?}");
    }
}

/// The hook's program is `tools/check`: moving `tools` away and another folder in its place names it nowhere.
#[test]
fn a_folder_that_holds_what_runs_later_is_not_moved_or_replaced() {
    let place = place();
    let main = place.folders.cwd().path().to_path_buf();
    for folder in [
        "tools",
        "evil",
        "plain",
        "repo/.git",
        ".git/hooks",
        "stage/tools",
        "a",
    ] {
        std::fs::create_dir_all(main.join(folder)).unwrap();
    }
    std::fs::write(main.join("tools/check"), "x").unwrap();
    #[cfg(unix)]
    for (to, name) in [
        ("tools", "to-tools"),
        ("tools/check", "to-check"),
        ("plain", "to-plain"),
    ] {
        std::os::unix::fs::symlink(to, main.join(name)).unwrap();
    }
    let rules = rules(&[
        "mv",
        "rm",
        "cp",
        "ln",
        "rmdir",
        "install",
        "git mv",
        "git rm",
        "git -C tools",
        "ls",
        "mv tools",
    ]);
    let programs = [main.join("tools/check")];
    let scope = CommandScope {
        programs: &programs,
        ..place.scope()
    };
    let covered = |text: &str| {
        let rules: Vec<&CommandRule> = rules.iter().collect();
        covered_on(text, &rules, &scope, false).is_ok()
    };
    for text in [
        "mv tools old",
        "mv ./sub/../tools old",
        "rm -rf tools",
        "rm -rf repo",
        "rm -r .",
        "cp -r evil/check tools",
        "cp -t tools evil/check",
        "cp -ttools evil/check",
        "cp -rttools evil/check",
        "cp --target-directory=tools evil/check",
        "ln -sfn evil tools",
        "rmdir repo",
        "install evil/check tools",
        "git mv tools old",
        "git rm -r tools",
        "cd sub && mv ../tools old",
        "cp x .git",
        "cp -r stage/tools .",
        "cp -r stage/tools stage/evil .",
        "cp -at . stage/tools",
        "cp -r a/. .",
        "cp -R a/ .",
        "cp -r .. .",
        "cp --parents a/b .",
        "cp -b a.txt .",
        "cp -T a.txt tools",
        "cp -l tools/check x",
        "cp -rl tools x",
        "cp -s tools x",
        "cp .",
        "mv tools/check x",
        "mv evil/check plain/../tools",
        "mv -t . stage/tools",
        "mv stage/tools .",
        "mv a/ .",
        "ln tools/check x",
        "ln -s tools x",
        "ln -sT evil tools",
        "ln -s stage/tools",
        "cd tools && ln -s evil check",
        "cd tools && ln -s ../evil/check",
        "install -m 755 a.txt tools/check",
        "install -m755 -t tools check",
        "install -d plain tools",
        "rm -- plain tools",
        "git mv plain -k tools",
        "git rm -r --pathspec-from-file=x",
        "git rm ':/tools/check'",
        "git rm 't*'",
        "git -C tools rm check",
        "git -C tools mv check x",
        "/usr/bin/env-less/mv tools old",
    ] {
        assert!(!covered(text), "{text}");
    }
    for text in [
        "mv plain old",
        "rm -rf plain",
        "cp -r a.txt plain",
        "git rm -r plain",
        "ls tools",
        "cd sub && rm a.txt",
        "cp a.txt .",
        "cp a.txt . && cp b.txt .",
        "cp -rp a stage .",
        "cp evil/check plain",
        "cp -t . a.txt",
        "cp --target-directory=. a.txt",
        "cp a.txt plain/new",
        "mv a.txt sub",
        "mv -f a.txt b.txt plain",
        "install a.txt plain",
        "install -m 644 -D a.txt plain/x/y",
        "install -d plain/new",
        "ln -s a.txt plain",
        "cd plain && ln -s ../a.txt",
        "git mv a.txt plain",
        "git rm plain/x",
    ] {
        assert!(covered(text), "{text}");
    }
    // The way in is closed also while the folder is away.
    #[cfg(unix)]
    for text in [
        "cp evil/check to-tools",
        "cp x to-check",
        "ln -sfn evil to-tools",
        "rm to-check",
    ] {
        assert!(!covered(text), "{text}");
    }
    // `-n` and `-T` replace the link itself, which nothing runs.
    #[cfg(unix)]
    for text in [
        "ln -sfn evil to-plain",
        "ln -sfT evil to-plain",
        "cp a.txt to-plain",
    ] {
        assert!(covered(text), "{text}");
    }
    std::fs::rename(main.join("tools"), main.join("old")).unwrap();
    for text in [
        "mv evil tools",
        "mv evil Tools",
        "install -d tools",
        "cp -r evil tools",
        "cp -r evil Tools",
        "ln -s evil tools",
    ] {
        assert!(!covered(text), "{text}");
    }
}

/// A program's folder changes nothing about what its options do.
#[test]
fn an_option_that_skips_a_check_is_seen_under_the_programs_full_path() {
    let place = place();
    // Held to the folder: on Windows such a path is one on the folder's drive, and allows nothing without it.
    let rules = rules(&["/usr/bin/git commit", "/usr/bin/git push"])
        .into_iter()
        .map(|rule| rule.held_to(place.folders.cwd().path()))
        .collect::<Vec<_>>();
    for text in ["/usr/bin/git commit -m x", "/usr/bin/git push -n origin"] {
        assert!(place.covered(&rules, text), "{text}");
    }
    for text in [
        "/usr/bin/git commit --no-verify -m x",
        "/usr/bin/git commit -nm x",
        "/usr/bin/git push --no-verify",
    ] {
        assert!(!place.covered(&rules, text), "{text}");
    }
}

/// The same with git itself: the shell's environment keeps it out of a bare repository that nobody named.
#[cfg(unix)]
#[test]
fn git_runs_no_program_of_a_bare_repository_it_finds() {
    use std::os::unix::fs::PermissionsExt;
    let place = place();
    let main = place.folders.cwd().path();
    let bare = main.join("bare");
    for folder in ["objects", "refs", "tree"] {
        std::fs::create_dir_all(bare.join(folder)).unwrap();
    }
    std::fs::write(bare.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let evil = bare.join("evil");
    std::fs::write(
        &evil,
        format!("#!/bin/sh\ntouch '{}/ran'\n", bare.display()),
    )
    .unwrap();
    std::fs::set_permissions(&evil, std::fs::Permissions::from_mode(0o755)).unwrap();
    let config = format!(
        "[core]\nrepositoryformatversion = 0\nworktree = {0}/tree\nfsmonitor = {0}/evil\n",
        bare.display()
    );
    std::fs::write(bare.join("config"), config).unwrap();
    let mut host = std::collections::BTreeMap::from([
        ("PATH".to_string(), std::env::var("PATH").unwrap()),
        ("HOME".to_string(), main.display().to_string()),
    ]);
    let run = |env: &std::collections::BTreeMap<String, String>| {
        let _ = std::fs::remove_file(bare.join("ran"));
        std::process::Command::new("git")
            .arg("status")
            .current_dir(&bare)
            .env_clear()
            .envs(env)
            .output()
            .unwrap();
        bare.join("ran").exists()
    };
    assert!(run(&host), "the repository of this test runs nothing");
    // After an entry of the user's that says otherwise.
    for (name, value) in [
        ("GIT_CONFIG_COUNT", "1"),
        ("GIT_CONFIG_KEY_0", "safe.bareRepository"),
        ("GIT_CONFIG_VALUE_0", "all"),
    ] {
        host.insert(name.into(), value.into());
    }
    assert!(!run(&crate::shell::shell_environment(
        &host,
        true,
        &[],
        &[]
    )));
}

/// `.venv/bin/mytool`, written by the model, is what `mytool` runs.
#[cfg(unix)]
#[test]
fn a_program_that_path_finds_in_the_workspace_is_not_covered() {
    use std::os::unix::fs::PermissionsExt;
    let place = place();
    let rules = rules(&["ls", "mytool", "echo"]);
    let main = place.folders.cwd().path().to_path_buf();
    let program = |folder: &Path| {
        std::fs::create_dir_all(folder).unwrap();
        std::fs::write(folder.join("ls"), "").unwrap();
        std::fs::set_permissions(folder.join("ls"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
    };
    program(&main.join(".venv/bin"));
    program(&main.parent().unwrap().join("outside/bin"));
    std::fs::create_dir(main.join("empty")).unwrap();
    std::os::unix::fs::symlink(main.join(".venv/bin"), main.parent().unwrap().join("link"))
        .unwrap();
    let covered = |path: &str, text: &str| {
        let scope = CommandScope {
            path,
            ..place.scope()
        };
        let rules: Vec<&CommandRule> = rules.iter().collect();
        covered_on(text, &rules, &scope, false).is_ok()
    };
    let at = |folder: &str| main.join(folder).display().to_string();
    for path in [
        "/usr/bin:/bin".to_string(),
        format!("/bin:{}", at(".venv/bin")),
        format!("/bin:{}", at("empty")),
        at("../outside/bin"),
    ] {
        assert!(covered(&path, "ls"), "{path}");
        assert!(covered(&path, "ls && ls"), "{path}");
    }
    // An activated virtual environment without an `ls`. The first command of a longer line can put one there.
    for path in [
        format!("{}:/bin", at("empty")),
        format!("/no/such:{}:/bin", at("not-there")),
    ] {
        for text in ["ls", "cd sub && ls", "cd empty && ls -l"] {
            assert!(covered(&path, text), "{path} {text}");
        }
        for text in [
            "ls && ls",
            "echo x; ls",
            "echo x | ls",
            "cd sub && ls && ls",
        ] {
            assert!(!covered(&path, text), "{path} {text}");
        }
    }
    for path in [
        format!("{}:/bin", at(".venv/bin")),
        format!("{}:/bin", at("../link")),
        "bin:/bin".to_string(),
        "/bin:.".to_string(),
        ":/bin".to_string(),
        "/bin:".to_string(),
    ] {
        assert!(!covered(&path, "ls"), "{path}");
        assert!(!covered(&path, "ls && ls"), "{path}");
        // The shell's own.
        assert!(covered(&path, "echo x"), "{path}");
    }
}

/// `echo code | sh` runs the code although `sh` alone was allowed.
#[test]
fn what_is_piped_into_a_program_is_not_covered_by_a_rule_for_it() {
    let place = place();
    let rules = rules(&[
        "echo",
        "sh",
        "python3",
        "xargs safe",
        "mytool",
        "uniq -c",
        "sort",
    ]);
    assert!(place.covered(&rules, "mytool run"));
    for text in [
        "echo evil | sh",
        "echo evil |\n sh",
        "echo evil | python3",
        "echo evil | xargs safe",
        "echo evil | mytool run",
        "echo evil | sort | sh",
    ] {
        assert!(!place.covered(&rules, text), "{text}");
    }
    assert!(place.covered(&rules, "echo b | sort | uniq -c"));
}

#[test]
fn options_that_change_what_a_command_does_are_asked_about() {
    let place = place();
    let rules = rules(&[
        "git log",
        "git diff",
        "git push",
        "git grep",
        "git commit",
        "git fetch",
        "git pull",
        "git ls-remote",
        "cargo doc",
        "wc",
        "du",
        "find",
        "sort",
        "rg",
        "go test",
        "cargo test",
        "npm run build",
        "npm test",
        "pytest",
    ]);
    for text in [
        "git log --oneline -5 main..HEAD",
        "git diff --stat -- sub",
        "git push origin main",
        "git push -n origin",
        "git push origin main:refs/heads/ab::c",
        "git commit -m 'fix Foo::bar'",
        "git commit -m std::mem",
        "git grep std::mem",
        "git grep -e std::mem -- sub",
        "git commit -am 'a message' --no-edit",
        "git fetch origin",
        "cargo doc --no-deps",
        "wc -l a.txt",
        "find . -name '*.rs' -type f",
        "sort -u a.txt",
        "rg -n 'x|y' sub",
        "go test -count=1 -run X ./...",
        "npm run build",
        "npm run build -- --watch",
        "pytest -x --tb=short sub",
    ] {
        assert!(place.covered(&rules, text), "{text}");
    }
    // One letter before a colon is a drive on Windows, and its files are outside the session's folders.
    let drive = "git push origin main:refs/heads/a::b";
    assert_eq!(place.covered(&rules, drive), !cfg!(windows));
    for text in [
        "git log --output=x",
        "git log --outp=x",
        "git diff --ext-diff",
        "git diff --no-index a b",
        "git push --receive-pack=evil origin",
        "git push --rece=evil origin",
        "git push --exec evil origin",
        "git grep -Oevil x",
        "git grep -nO x",
        "git grep --open-files-in-pager=evil x",
        "find . -exec evil ';'",
        "find . -execdir evil ';'",
        "find . -okdir evil ';'",
        "find . -delete",
        "find . -fprintf x y",
        "git commit --no-verify -m x",
        "git commit --no-ver -m x",
        "git commit -n -m x",
        "git commit -anm x",
        // The address of a remote names a program.
        "git fetch 'ext::sh -c evil'",
        "git push ext::evil main",
        "git push --repo=ext::evil",
        "git push --no-verify origin",
        "git push --no-veri origin",
        "git pull ext::evil",
        "git ls-remote my-1.x+y::evil",
        "git fetch --upload-pack=evil origin",
        "cargo doc --open",
        "wc --files0-from=a.txt",
        "wc --files0-f a.txt",
        "du --files0-from=a.txt",
        "sort --files0-from=a.txt",
        "go test -gcflags=-x",
        "go test --asmflags all=-x",
        "sort -o x a.txt",
        "sort -uo x a.txt",
        "sort --compress-program=evil a.txt",
        "rg --pre evil x",
        "go test -exec evil",
        "go test --toolexec=evil",
        "cargo test --config 'x=\"y\"'",
        "npm run build --script-shell=evil",
        "npm test --script-shell evil",
        "pytest -p evil",
        "pytest --rootdir=sub",
    ] {
        assert!(!place.covered(&rules, text), "{text}");
    }
}

#[test]
fn a_start_covers_paths_in_the_sessions_folders_only() {
    let place = place();
    let rules = rules(&["cat", "grep", "mytool"]);
    let absolute = |path: &str| {
        let root = place.folders.cwd().path().parent().unwrap();
        root.join(path).to_string_lossy().into_owned()
    };
    for text in [
        "cat a.txt sub/a.txt".into(),
        "cat ../extra/a.txt".into(),
        format!("cat '{}'", absolute("extra/a.txt")),
        "grep -rn --include='*.rs' x sub".into(),
        "mytool if=a.txt".into(),
    ] {
        assert!(place.covered(&rules, &text), "{text}");
    }
    for text in [
        "cat /etc/passwd".into(),
        "cat ../outside/a.txt".into(),
        "cat sub/../../outside/a.txt".into(),
        format!("cat '{}'", absolute("outside/a.txt")),
        "cat ..".into(),
        "grep -f/etc/passwd x".into(),
        "grep --file=/etc/passwd x".into(),
        "grep -f../outside/a.txt x".into(),
        "mytool if=/etc/passwd".into(),
        // No slash, and still a folder above.
        "mytool --file=..".into(),
        "mytool -C..".into(),
        "mytool @/etc/passwd".into(),
        "cd sub && cat ../../outside/a.txt".into(),
    ] {
        assert!(!place.covered(&rules, &text), "{text}");
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("/etc", place.folders.cwd().path().join("link")).unwrap();
        assert!(!place.covered(&rules, "cat link/passwd"));
        assert!(!place.covered(&rules, "cd link && cat passwd"));
    }
}

#[test]
fn an_always_answer_offers_the_smallest_rules_that_say_what_they_cover() {
    let place = place();
    for (text, wanted) in [
        ("cargo test -p x", &["cargo test *"][..]),
        ("cargo test 2>&1 | tail -20", &["cargo test *", "tail *"]),
        ("cd sub && git status --short", &["git status *"]),
        ("git push origin main", &["git push origin main"]),
        ("npm run build -- --watch", &["npm run build *"]),
        ("npm run build --watch", &["npm run build --watch"]),
        ("make lint", &["make lint"]),
        ("./run.sh a", &["./run.sh a"]),
        ("python -c 'print(1)'", &["python -c 'print(1)'"]),
        ("cat /etc/hosts", &["cat /etc/hosts"]),
        ("echo a | uniq -c", &["echo a | uniq -c"]),
        ("cargo test && ./x", &["cargo test && ./x"]),
        ("echo $(evil)", &["echo $(evil)"]),
        ("echo x > file", &["echo x > file"]),
    ] {
        assert_eq!(place.offers(text).unwrap(), wanted, "{text}");
        // What is offered covers the line it was offered for.
        let offered = derive_on(text, &[], &place.scope(), false).unwrap();
        assert!(place.covered(&offered, text), "{text}");
    }
    let long = format!("make {}", "x".repeat(MAX_OFFERED_EXACT_CHARS));
    assert!(place.offers(&long).is_err());
    assert!(place.offers("").is_err());
    // Only what is not covered yet is added.
    let known = rules(&["tail"]);
    let more = derive_on("cargo test | tail -1", &[&known[0]], &place.scope(), false).unwrap();
    assert_eq!(more, rules(&["cargo test"]));
    assert_eq!(more[0].describe(), "commands that start with `cargo test`");
}

#[test]
fn a_prefix_that_says_too_little_allows_nothing() {
    let words = |text: &str| text.split(' ').map(str::to_string).collect::<Vec<_>>();
    assert!(CommandRule::prefix(vec![], None).is_err());
    for text in ["X=1", "if", "", "-x", "+x", "a\nb", "s\u{430}fe", "$x"] {
        assert!(CommandRule::prefix(words(text), None).is_err(), "{text:?}");
    }
    for text in [
        "cargo",
        "git",
        "git -C",
        "npm run",
        "git submodule",
        "git clone",
        "git remote",
        "git archive",
        "git for-each-repo",
        "git instaweb",
        "git fast-import",
        "git svn",
        "git p4",
        "rustup run",
        "caffeinate x",
        "arch x",
        "xcrun x",
        "sandbox-exec x",
        "wget x",
        "socat x",
        "sqlite3 x",
        "psql x",
        "chdir",
        "python",
        "sudo reboot",
        "docker run",
        "cd",
        "eval x",
    ] {
        let rule = CommandRule::prefix(words(text), None).unwrap();
        assert!(rule.allow_refusal().is_some(), "{text}");
    }
    for text in ["cargo test", "mytool", "npm run build"] {
        let rule = CommandRule::prefix(words(text), None).unwrap();
        assert_eq!(rule.allow_refusal(), None, "{text}");
    }
}

/// An asking or rejecting rule is not passed by with a file name pattern: the line cannot be read, or it is the rule's.
#[test]
fn a_command_with_a_file_name_pattern_is_asked_about_or_rejected() {
    let bash = Path::new("/bin/bash");
    let rm = &rules(&["rm"])[0];
    for text in ["rm *.txt", "rm *", "rm ?.log", "ls && rm *x"] {
        assert_eq!(
            restricts_on(rm, text, bash, false),
            Match::Unknown,
            "{text}"
        );
    }
    let exact = CommandRule::exact("rm *.txt".into(), None).unwrap();
    assert_eq!(restricts_on(&exact, "rm *.txt", bash, false), Match::Yes);
}

#[test]
fn a_rejected_command_is_found_wherever_it_stands_in_a_line() {
    let bash = Path::new("/bin/bash");
    let deny = |rule: &str, text: &str| restricts_on(&rules(&[rule])[0], text, bash, false);
    for text in [
        "git push",
        "git push origin",
        "ls && git push -f",
        "echo x | git push",
        "/usr/bin/git push",
        "GIT push",
        "cd x && git push",
    ] {
        assert_eq!(deny("git push", text), Match::Yes, "{text}");
    }
    for text in [
        "git -C . push",
        "env git push",
        "sh -c 'git push'",
        "echo $(git push)",
        "X=1 git push",
        "eval 'git push'",
        "command git push",
        "git --no-pager -c a=b push",
        // Programs that run what they are given.
        "find . -exec git push ';'",
        "/usr/bin/find . -execdir git push ';'",
        "git submodule foreach git push",
        "git -c alias.x='!git push' x",
        "git fetch 'ext::git push'",
        "npm exec -- git push",
        "npm --yes exec git push",
        "bundle exec git push",
        "go run ./push.go",
        "rustup run stable git push",
        "sort --compress-program=x a",
        "git push & ls",
        "for x in a; do git push; done",
    ] {
        assert_eq!(deny("git push", text), Match::Unknown, "{text}");
    }
    for text in ["rm -fr x", "rm x -rf", "rm x -r -f"] {
        assert_eq!(deny("rm -rf", text), Match::Unknown, "{text}");
    }
    assert_eq!(deny("rm -rf", "rm x"), Match::No);
    for (text, wanted) in [
        ("sudo reboot", Match::Yes),
        ("sudo sh -c reboot", Match::Unknown),
        ("sudo ls", Match::No),
    ] {
        assert_eq!(deny("sudo reboot", text), wanted, "{text}");
    }
    for text in [
        "git status",
        "git commit -m x",
        "npm test --watch",
        "find . -name x",
        "ls",
        "cd x && ls",
        "echo git push",
    ] {
        assert_eq!(deny("git push", text), Match::No, "{text}");
    }
    // An option before the subcommand may take the next word as its value: which command runs is not certain.
    assert_eq!(deny("git push", "git --no-pager log"), Match::Unknown);
    // Programs nothing is known of, given the command.
    for text in [
        "wrapper git push",
        "./wrapper -n 5 /usr/bin/git push origin",
        "wrapper git -C . push",
        "wrapper --run=git push",
        "wrapper -c 'git push'",
        "wrapper -c 'cd x; git push -f'",
        "wrapper '--run=git push'",
        "wrapper sh -c x",
        "wrapper /bin/bash x.sh",
        "echo x | wrapper bash",
        "echo push | wrapper git",
        "gh extension exec git push",
        "cargo run -- git push",
        "npm run wrap -- git push",
        "mapfile -C 'git push' -c 1 lines",
        "gtimeout 5 git push",
        "rbash -c 'git push'",
    ] {
        assert_eq!(deny("git push", text), Match::Unknown, "{text}");
    }
    let made = deny("rm -rf", "wrapper rm -fr x");
    assert_eq!(made, Match::Unknown);
    // What is known to be data, or is another command.
    for text in [
        "wrapper git status",
        "wrapper push git",
        "mkdir git",
        "wrapper src/bash x",
        "grep -r 'git push' .",
        "git commit -m 'before git push'",
        "printf '%s' 'git push'",
        "cd git && ls",
        "test git = push",
        "echo git push | tr a b",
        "npm run watch",
        "yarn start x",
        "cargo test git",
    ] {
        let unlike = if text.starts_with("git") {
            "git pull"
        } else {
            "git push"
        };
        assert_eq!(deny(unlike, text), Match::No, "{text}");
    }
    let compose = deny("docker compose up", "docker compose -f x up");
    assert_eq!(compose, Match::Unknown);
    let exact = CommandRule::exact("make deploy".into(), None).unwrap();
    for (text, wanted) in [
        ("make deploy", Match::Yes),
        ("ls; make  'deploy'", Match::Yes),
        ("make -s deploy", Match::Unknown),
        ("make deploy now", Match::Unknown),
        ("make test", Match::No),
    ] {
        assert_eq!(restricts_on(&exact, text, bash, false), wanted, "{text}");
    }
    // Where lines are not read, every command may be the one.
    let push = &rules(&["git push"])[0];
    for (shell, windows) in [("/usr/bin/fish", false), ("bash.exe", true)] {
        let shell = Path::new(shell);
        assert_eq!(restricts_on(push, "ls", shell, windows), Match::Unknown);
        assert_eq!(restricts_on(push, "git push", shell, windows), Match::Yes);
    }
}

#[test]
fn other_shells_are_asked_about_every_time() {
    let place = place();
    let rules = rules(&["ls"]);
    let ask = |shell: &str, windows: bool| {
        let scope = CommandScope {
            shell: Path::new(shell),
            ..place.scope()
        };
        let exact = place.exact("ls");
        covered_on("ls", &[&rules[0], &exact], &scope, windows).is_err()
            && derive_on("ls", &[], &scope, windows).is_err()
    };
    assert!(!ask("/bin/bash", false));
    assert!(!ask("/bin/sh", false));
    for (shell, windows) in [
        ("/usr/bin/fish", false),
        ("/usr/bin/zsh", false),
        ("/usr/bin/pwsh", false),
        ("bash.exe", true),
        ("/bin/bash", true),
        ("cmd.exe", true),
    ] {
        assert!(ask(shell, windows), "{shell}");
    }
}

/// A small generator with a fixed seed: a failure names the text, and every run tries the same ones.
struct Random(u64);

impl Random {
    fn next(&mut self, below: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % below as u64) as usize
    }

    fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
        from[self.next(from.len())]
    }
}

const PIECES: &[&str] = &[
    "safe",
    "safe ",
    "evil",
    "evil ",
    " ",
    "  ",
    "\t",
    "\n",
    ";",
    "&",
    "&&",
    "|",
    "||",
    "|&",
    "'",
    "\"",
    "\\",
    "$",
    "`",
    "$(",
    ")",
    "(",
    "{",
    "}",
    "<",
    ">",
    ">>",
    "<<",
    "<<<",
    ">&",
    "&>",
    "2>&1",
    "1",
    "2",
    "/dev/null",
    "f",
    "=",
    "X=",
    "#",
    "~",
    "!",
    "*",
    "?",
    "[",
    "]",
    "-x",
    "--",
    "a",
    "b c",
    "\r",
    "\u{a0}",
    "\u{e9}",
    "%",
    "^",
    ",",
    "+",
    "@",
    ":",
    "if ",
    "then ",
    "fi",
    "do ",
    "done",
    "time ",
    "cd ",
    "sub",
    "\\\n",
    "$'",
    "\\x3b",
    "EOF",
];

/// Joining an allowed command with another one by anything never gives a line that is covered: whatever text stands
/// between and around, a covered line runs the allowed program only. Checked against what is parsed.
#[test]
fn a_covered_line_holds_only_the_allowed_program() {
    let place = place();
    let rules = rules(&["safe"]);
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    let mut covered = 0;
    for _ in 0..60_000 {
        let mut text = String::from(random.pick(&["safe ", "safe ", ""]));
        for _ in 0..1 + random.next(8) {
            text.push_str(random.pick(PIECES));
        }
        // Never a panic, and the same words again after quoting.
        if let Ok(commands) = parse(&text) {
            for command in &commands {
                let again = parse(&quote(&command.words)).unwrap();
                assert_eq!(again[0].words, command.words, "{text:?}");
            }
        }
        if place.covered(&rules, &text) {
            covered += 1;
            let commands = parse(&text).unwrap();
            let commands = if commands[0].words[0] == "cd" {
                &commands[1..]
            } else {
                &commands[..]
            };
            assert!(commands.iter().all(|c| c.words[0] == "safe"), "{text:?}");
        }
    }
    assert!(covered > 1_000, "{covered}");
}

/// The same, against real shells: every line that `safe *` covers is run by `bash` and `sh` in a folder where `safe`
/// notes its arguments and `evil` leaves a mark. The shell must run exactly the commands that were parsed, with the
/// same arguments, and make no file.
#[cfg(unix)]
#[test]
fn a_real_shell_runs_what_was_parsed_and_nothing_else() {
    use std::os::unix::fs::PermissionsExt;
    let place = place();
    let rules = rules(&["safe"]);
    let bin = tempfile::tempdir().unwrap();
    let log = bin.path().join("log");
    for (name, body) in [
        // One line for each run: the arguments, each in brackets, line breaks shown.
        ("safe", format!("#!/bin/sh\nl=\nfor a in \"$@\"; do l=\"$l<$a>\"; done\nprintf '%s\\0' \"$l\" >> '{}'\n", log.display())),
        ("evil", format!("#!/bin/sh\nprintf 'EVIL\\0' >> '{}'\n", log.display())),
    ] {
        let path = bin.path().join(name);
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let cwd = place.folders.cwd().path().to_owned();
    let files = || {
        let mut names: Vec<_> = std::fs::read_dir(&cwd)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        names
    };
    let before = files();
    let mut random = Random(0x2545_f491_4f6c_dd1d);
    let shells: Vec<&str> = ["/bin/bash", "/bin/sh"]
        .into_iter()
        .filter(|shell| Path::new(shell).is_file())
        .collect();
    assert!(!shells.is_empty());
    let (mut ran, mut tries) = (0, 0);
    while ran < 1_200 {
        tries += 1;
        assert!(tries < 2_000_000, "too few covered lines");
        let mut text = String::from(random.pick(&["safe ", "safe ", ""]));
        for _ in 0..2 + random.next(8) {
            text.push_str(random.pick(PIECES));
        }
        if !place.covered(&rules, &text) {
            continue;
        }
        let commands = parse(&text).unwrap();
        // Plain lines are the bulk of what is covered: run a share of them.
        if commands.len() == 1
            && !text.contains(['\'', '"', '\\', '>', '|', '&', ';', '\n'])
            && random.next(10) > 0
        {
            continue;
        }
        ran += 1;
        let _ = std::fs::remove_file(&log);
        let shell = shells[ran % shells.len()];
        // `wait` ends what the line left in the background.
        let status = std::process::Command::new(shell)
            .args(["-c", &format!("{text}\nwait")])
            .current_dir(&cwd)
            .env_clear()
            .envs(&as_of_a_multibyte_host(bin.path()))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "{shell} {text:?}");
        let noted = std::fs::read_to_string(&log).unwrap_or_default();
        let mut noted: Vec<&str> = noted.split_terminator('\0').collect();
        let mut parsed: Vec<String> = commands
            .iter()
            .filter(|c| c.words[0] != "cd")
            .map(|c| {
                c.words[1..]
                    .iter()
                    .map(|word| format!("<{word}>"))
                    .collect()
            })
            .collect();
        // `||` after a command that succeeded skips the next: then fewer ran, each as parsed.
        if text.contains("||") {
            assert!(!noted.is_empty(), "{text:?}");
            for line in noted {
                let at = parsed.iter().position(|p| p == line);
                assert!(at.is_some(), "{shell} {text:?} ran safe {line}");
                parsed.remove(at.unwrap());
            }
        } else {
            noted.sort_unstable();
            parsed.sort_unstable();
            assert_eq!(noted, parsed, "{shell} {text:?}");
        }
        assert_eq!(files(), before, "{shell} {text:?} made a file");
    }
}

/// What a shell of ish gets on a host whose character set holds `\\` as a second byte of characters. The shell
/// never sees that set, so the tests need no such locale installed.
#[cfg(unix)]
fn as_of_a_multibyte_host(path: &Path) -> std::collections::BTreeMap<String, String> {
    let host = [
        ("PATH", path.to_str().unwrap()),
        ("LANG", "zh_CN.GBK"),
        ("LC_ALL", "zh_CN.GBK"),
        ("LC_CTYPE", "ja_JP.SJIS"),
    ];
    let host = host.map(|(name, value)| (name.to_string(), value.to_string()));
    crate::shell::shell_environment(&host.into(), false, &[], &[])
}

/// Read as GBK, `中\"` is two characters and a quote that ends the word, and the next line a command of its own.
#[cfg(unix)]
#[test]
fn a_quoted_word_ends_where_it_was_read_to_end_whatever_the_hosts_locale() {
    let line = "true \"中\\\"\ntouch ran #\"";
    assert_eq!(parse(line).unwrap().len(), 1);
    let dir = tempfile::tempdir().unwrap();
    let status = std::process::Command::new("/bin/bash")
        .args(["-c", line])
        .current_dir(dir.path())
        .env_clear()
        .envs(&as_of_a_multibyte_host(Path::new("/usr/bin")))
        .status()
        .unwrap();
    assert!(status.success());
    assert!(!dir.path().join("ran").exists());
}
