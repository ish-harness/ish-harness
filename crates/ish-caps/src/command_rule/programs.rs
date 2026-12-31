//! What is known about programs: which ones a person can sensibly allow by how the command starts, and which ones
//! run whatever they are given.

/// A command start that is offered as a rule, and the options that would make it do something else than its name says.
pub(super) struct Known {
    /// The first words, such as `git log`.
    pub start: &'static [&'static str],
    /// Long options (`--output`), refused in every spelling: abbreviated, and with `=value`.
    pub long: &'static [&'static str],
    /// Single letters, refused alone and inside a group (`-uo`).
    pub short: &'static str,
    /// One-dash words (`-exec`), refused as the start of an argument.
    pub dash: &'static [&'static str],
    /// Options that skip a check of the user's: not covered, though they run nothing. A letter counts in a group too.
    pub skips: &'static [&'static str],
    /// Options are accepted only after `--` (a runner reads those before it as its own).
    pub after_dashes: bool,
}

const fn known(start: &'static [&'static str]) -> Known {
    Known {
        start,
        long: &[],
        short: "",
        dash: &[],
        skips: &[],
        after_dashes: false,
    }
}

/// Git options that write a file, run a program or look outside the repository.
const GIT: &[&str] = &[
    "--output",
    "--ext-diff",
    "--textconv",
    "--no-index",
    "--open-files-in-pager",
    "--exec",
    "--upload-pack",
    "--receive-pack",
    "--config",
    "--template",
    "--git-dir",
    "--work-tree",
    "--recurse-submodules",
];

const fn git(start: &'static [&'static str]) -> Known {
    Known {
        start,
        long: GIT,
        short: "O",
        dash: &[],
        skips: &[],
        after_dashes: false,
    }
}

/// `git push` is not in [`KNOWN`]: its start says too little to be offered. Its `-n` is a dry run.
const GIT_PUSH: Known = Known {
    skips: &["--no-verify"],
    ..git(&["git", "push"])
};

/// What holds for every git command, listed below or not.
pub(super) const GIT_OPTIONS: Known = git(&["git"]);

const fn cargo(start: &'static [&'static str]) -> Known {
    Known {
        start,
        // `cargo doc --open` starts a browser, named by a variable or the project's settings.
        long: &["--config", "--open"],
        short: "Z",
        dash: &[],
        skips: &[],
        after_dashes: false,
    }
}

/// Go takes one or two dashes before every option.
const fn go(start: &'static [&'static str]) -> Known {
    Known {
        start,
        long: &[],
        short: "",
        dash: &[
            "-exec",
            "-toolexec",
            "-vettool",
            "-o",
            "-C",
            "-overlay",
            "-modfile",
            "-ldflags",
            "-gccgoflags",
            "-compiler",
            "-pkgdir",
            "--exec",
            "--toolexec",
            "--vettool",
            "--o",
            "--C",
            "--overlay",
            "--modfile",
            "--ldflags",
            "--gccgoflags",
            "--compiler",
            "--pkgdir",
            "-gcflags",
            "-asmflags",
            "--gcflags",
            "--asmflags",
        ],
        skips: &[],
        after_dashes: false,
    }
}

const fn script(start: &'static [&'static str]) -> Known {
    Known {
        start,
        long: &[],
        short: "",
        dash: &[],
        skips: &[],
        after_dashes: true,
    }
}

/// The starts that are offered. Everything else is offered as the exact command only.
pub(super) const KNOWN: &[Known] = &[
    known(&["ls"]),
    known(&["cat"]),
    known(&["head"]),
    known(&["tail"]),
    Known {
        start: &["wc"],
        long: &["--files0-from"],
        ..known(&[])
    },
    known(&["grep"]),
    known(&["cut"]),
    known(&["nl"]),
    known(&["cmp"]),
    known(&["diff"]),
    Known {
        start: &["du"],
        long: &["--files0-from"],
        ..known(&[])
    },
    known(&["stat"]),
    known(&["echo"]),
    known(&["pwd"]),
    known(&["true"]),
    known(&["false"]),
    known(&["basename"]),
    known(&["dirname"]),
    known(&["realpath"]),
    known(&["which"]),
    known(&["jq"]),
    Known {
        start: &["rg"],
        long: &["--pre", "--hostname-bin"],
        ..known(&[])
    },
    Known {
        start: &["sort"],
        long: &[
            "--output",
            "--compress-program",
            "--temporary-directory",
            "--files0-from",
        ],
        short: "oT",
        ..known(&[])
    },
    Known {
        start: &["find"],
        dash: &["-exec", "-ok", "-delete", "-fprint", "-fls", "-files0-from"],
        ..known(&[])
    },
    git(&["git", "status"]),
    git(&["git", "diff"]),
    git(&["git", "log"]),
    git(&["git", "show"]),
    git(&["git", "blame"]),
    git(&["git", "grep"]),
    git(&["git", "ls-files"]),
    git(&["git", "rev-parse"]),
    git(&["git", "describe"]),
    git(&["git", "shortlog"]),
    git(&["git", "merge-base"]),
    git(&["git", "add"]),
    Known {
        skips: &["--no-verify", "-n"],
        ..git(&["git", "commit"])
    },
    cargo(&["cargo", "build"]),
    cargo(&["cargo", "check"]),
    cargo(&["cargo", "test"]),
    cargo(&["cargo", "clippy"]),
    cargo(&["cargo", "fmt"]),
    cargo(&["cargo", "bench"]),
    cargo(&["cargo", "doc"]),
    cargo(&["cargo", "tree"]),
    cargo(&["cargo", "run"]),
    go(&["go", "build"]),
    go(&["go", "test"]),
    go(&["go", "vet"]),
    go(&["go", "list"]),
    script(&["npm", "test"]),
    // `npm run <name>`: the name is part of the rule (`super::derive`).
    script(&["npm", "run"]),
    Known {
        start: &["pytest"],
        long: &[
            "--rootdir",
            "--confcutdir",
            "--override-ini",
            "--config-file",
            "--basetemp",
        ],
        short: "pco",
        ..known(&[])
    },
];

/// The entry for `words`, by its first words.
pub(super) fn entry(words: &[String]) -> Option<&'static Known> {
    KNOWN.iter().find(|known| {
        known.start.len() <= words.len() && known.start.iter().zip(words).all(|(a, b)| a == b)
    })
}

impl Known {
    /// Whether an argument after the start is an option that would make the command something else.
    fn refuses(&self, arguments: &[String]) -> bool {
        options(arguments).any(|argument| {
            if self.dash.iter().any(|option| argument.starts_with(option)) {
                return true;
            }
            match argument.strip_prefix("--") {
                Some(_) => abbreviates(argument, self.long),
                None => argument.contains(|letter| self.short.contains(letter)),
            }
        })
    }
}

/// The arguments that look like options, also after `--`: not every program stops there.
fn options(arguments: &[String]) -> impl Iterator<Item = &String> {
    arguments
        .iter()
        .filter(|argument| argument.starts_with('-') && *argument != "--")
}

/// Whether a long option is one of `names`, written out or cut short.
fn abbreviates(argument: &str, names: &[&str]) -> bool {
    let name = argument.split('=').next().unwrap_or(argument);
    names.iter().any(|option| option.starts_with(name))
}

/// Whether the command may run another one that its arguments or its input name, or write where they say: a rule about
/// how it starts does not say what it does then. A rule that allows does not cover such a command, and one that
/// rejects may be about it.
pub(super) fn may_run_others(words: &[String]) -> bool {
    let program = base_name(&words[0]);
    if is_runner(&words[0]) || runs_its_arguments(words) || runs_by_its_command(&program, words) {
        return true;
    }
    if program == "git" {
        return GIT_OPTIONS.refuses(&words[1..]) || names_a_remote_program(&words[1..]);
    }
    let mut plain = words.to_vec();
    plain[0] = program;
    entry(&plain).is_some_and(|known| known.refuses(&plain[known.start.len()..]))
}

/// `git fetch 'ext::sh -c …'`: a remote's address names the program that talks to it. Only the commands that take an
/// address are looked at: `fix Foo::bar` is a message to `git commit`.
fn names_a_remote_program(arguments: &[String]) -> bool {
    let takes_an_address =
        |word: &String| matches!(word.as_str(), "fetch" | "pull" | "push" | "ls-remote");
    // After options of git's own, any word may be the command.
    let command = match arguments.first() {
        Some(first) if first.starts_with('-') => arguments.iter().any(takes_an_address),
        Some(first) => takes_an_address(first),
        None => false,
    };
    let is_address = |text: &str| {
        text.split_once("::").is_some_and(|(program, _)| {
            program.starts_with(|c: char| c.is_ascii_alphanumeric())
                && program
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
        })
    };
    command
        && arguments.iter().any(|word| {
            // `--repo=ext::…`
            let value = word.split_once('=').filter(|_| word.starts_with('-'));
            is_address(word) || value.is_some_and(|(_, value)| is_address(value))
        })
}

/// Whether the command skips a check the user set up, or gives a runner options of its own (`npm test --script-shell`).
pub(super) fn needs_a_look(words: &[String]) -> bool {
    // `/usr/bin/git commit` is `git commit`.
    let mut words = words.to_vec();
    words[0] = base_name(&words[0]);
    let push = words.starts_with(&["git".to_string(), "push".to_string()]);
    let Some(known) = entry(&words).or(push.then_some(&GIT_PUSH)) else {
        return false;
    };
    let arguments = &words[known.start.len()..];
    let own = arguments.iter().take_while(|argument| *argument != "--");
    known.after_dashes && own.into_iter().any(|argument| argument.starts_with('-'))
        || !known.skips.is_empty()
            && options(arguments).any(|argument| match argument.strip_prefix("--") {
                Some(_) => abbreviates(argument, known.skips),
                None => known.skips.iter().any(|skip| {
                    let letter = skip.strip_prefix('-').unwrap_or(skip);
                    letter.len() == 1 && argument.contains(letter)
                }),
            })
}

/// Programs that run what their arguments or their input say. A rule may name such a command exactly, never by how
/// it starts.
pub(super) const RUNNERS: &[&str] = &[
    "ansible",
    "arch",
    "ash",
    "at",
    "awk",
    "bash",
    "batch",
    "bun",
    "bunx",
    "busybox",
    "caffeinate",
    "chroot",
    "chrt",
    "cmake",
    "cmd",
    "conda",
    "crontab",
    "csh",
    "dash",
    "deno",
    "direnv",
    "doas",
    "docker",
    "dotnet",
    "ed",
    "emacs",
    "entr",
    "env",
    "ex",
    "expect",
    "fish",
    "flock",
    "gawk",
    "gchroot",
    "gdb",
    "genv",
    "gmake",
    "gnice",
    "gnohup",
    "gradle",
    "gsed",
    "gstdbuf",
    "gtimeout",
    "gxargs",
    "ionice",
    "ipython",
    "irb",
    "java",
    "julia",
    "just",
    "ksh",
    "kubectl",
    "launchctl",
    "less",
    "lldb",
    "ltrace",
    "lua",
    "luajit",
    "make",
    "man",
    "mawk",
    "mksh",
    "more",
    "mvn",
    "nawk",
    "nerdctl",
    "nice",
    "ninja",
    "node",
    "nodejs",
    "nohup",
    "npx",
    "nsenter",
    "nvim",
    "oc",
    "open",
    "osascript",
    "parallel",
    "perl",
    "php",
    "pipenv",
    "pipx",
    "pkexec",
    "pnpx",
    "podman",
    "poetry",
    "powershell",
    "psql",
    "pwsh",
    "pypy",
    "python",
    "r",
    "rbash",
    "rscript",
    "rsync",
    "ruby",
    "runuser",
    "sandbox-exec",
    "scp",
    "screen",
    "script",
    "sed",
    "setarch",
    "setsid",
    "sftp",
    "sh",
    "socat",
    "sqlite",
    "ssh",
    "start",
    "stdbuf",
    "strace",
    "su",
    "sudo",
    "systemctl",
    "systemd-run",
    "tar",
    "taskset",
    "tclsh",
    "tcsh",
    "timeout",
    "tmux",
    "toybox",
    "ts-node",
    "tsx",
    "unbuffer",
    "unshare",
    "uv",
    "uvx",
    "valgrind",
    "vi",
    "vim",
    "watch",
    "wget",
    "wish",
    "xargs",
    "xcrun",
    "xdg-open",
    "yash",
    "zip",
    "zsh",
];

/// Programs with commands of their own that run others: the second word must be named and not be one of these.
const GIT_RUNNERS: &[&str] = &[
    "alias",
    "archive",
    "bisect",
    "clone",
    "config",
    "credential",
    "daemon",
    "difftool",
    "fast-import",
    "filter-branch",
    "for-each-repo",
    "hook",
    "instaweb",
    "maintenance",
    "mergetool",
    "p4",
    "rebase",
    "remote",
    "send-email",
    "shell",
    "submodule",
    "svn",
    "worktree",
];

/// The program's name without its folder, version and `.exe`.
pub(super) fn base_name(program: &str) -> String {
    let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
    let name = name.to_ascii_lowercase();
    let name = name.strip_suffix(".exe").unwrap_or(&name);
    name.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.')
        .trim_end_matches('-')
        .to_string()
}

pub(super) fn is_runner(program: &str) -> bool {
    RUNNERS.contains(&base_name(program).as_str())
}

/// Programs whose first argument is a command of their own: a start must name it.
const WITH_COMMANDS: &[&str] = &[
    "apt",
    "apt-get",
    "aws",
    "az",
    "brew",
    "bundle",
    "cargo",
    "composer",
    "dnf",
    "gcloud",
    "gem",
    "gh",
    "git",
    "go",
    "helm",
    "npm",
    "pacman",
    "pip",
    "pnpm",
    "rustup",
    "terraform",
    "yarn",
    "yum",
];

/// Whether the program's own command `sub` runs what it is given. `rest`: how many words follow it.
fn command_runs(program: &str, sub: &str, rest: usize) -> bool {
    match program {
        "git" => GIT_RUNNERS.contains(&sub),
        "npm" | "pnpm" | "yarn" => {
            matches!(sub, "exec" | "x" | "dlx" | "explore")
                || matches!(sub, "run" | "run-script") && rest == 0
        }
        "go" => matches!(sub, "run" | "generate" | "tool" | "env"),
        "bundle" => sub == "exec",
        "rustup" => sub == "run",
        _ => false,
    }
}

/// [`command_runs`] for a whole command. After options before the program's own command any word may be that one.
fn runs_by_its_command(program: &str, words: &[String]) -> bool {
    let arguments = &words[1..];
    match arguments.first() {
        Some(first) if first.starts_with('-') => arguments.iter().any(|word| {
            command_runs(program, word, 1) || program == "git" && word.starts_with("-c")
        }),
        Some(first) => command_runs(program, first, arguments.len() - 1),
        None => false,
    }
}

/// Why no rule may say "every command that starts with `words`".
pub(super) fn start_refusal(words: &[String]) -> Option<&'static str> {
    let program = base_name(&words[0]);
    if is_runner(&words[0]) {
        return Some("the program runs what it is given; name the exact command");
    }
    if WITH_COMMANDS.contains(&program.as_str()) {
        match words.get(1) {
            Some(sub) if !sub.starts_with('-') => {
                if command_runs(&program, sub, words.len() - 2) {
                    return Some("this command runs what it is given; name the exact command");
                }
            }
            _ => return Some("name the program's own command too, as in `git status *`"),
        }
    }
    None
}

/// Commands of the shell itself that change what later commands of the line mean, or evaluate their arguments: no
/// rule covers them. (`cd` at the start of a line is read by the caller.)
const SHELL_STATE: &[&str] = &[
    ".",
    "[",
    "alias",
    "bg",
    "bind",
    "break",
    "builtin",
    "caller",
    "cd",
    "chdir",
    "command",
    "compgen",
    "complete",
    "compopt",
    "continue",
    "declare",
    "dirs",
    "disown",
    "enable",
    "eval",
    "exec",
    "exit",
    "export",
    "fc",
    "fg",
    "getopts",
    "hash",
    "help",
    "history",
    "jobs",
    "kill",
    "let",
    "local",
    "logout",
    "mapfile",
    "popd",
    "pushd",
    "read",
    "readarray",
    "readonly",
    "return",
    "set",
    "shift",
    "shopt",
    "source",
    "suspend",
    "test",
    "times",
    "trap",
    "type",
    "typeset",
    "ulimit",
    "umask",
    "unalias",
    "unset",
    "wait",
];

pub(super) fn changes_the_shell(words: &[String]) -> bool {
    SHELL_STATE.contains(&words[0].as_str())
        // `printf -v NAME` sets a variable.
        || words[0] == "printf" && words.get(1).is_some_and(|word| word.starts_with('-'))
}

/// Commands of the shell that run their arguments, or make another name stand for a command.
pub(super) fn runs_its_arguments(words: &[String]) -> bool {
    matches!(
        words[0].as_str(),
        "." | "alias"
            | "bind"
            | "builtin"
            | "command"
            | "compgen"
            | "complete"
            | "enable"
            | "eval"
            | "exec"
            | "fc"
            | "hash"
            | "jobs"
            | "source"
            | "trap"
    )
}

/// Programs that only copy or count what is piped into them, besides the known starts.
const FILTERS: &[&str] = &[
    "column",
    "fold",
    "rev",
    "sum",
    "sha256sum",
    "tac",
    "tr",
    "uniq",
];

/// Whether `words` may read another command's output without running it.
pub(super) fn reads_input_as_data(words: &[String]) -> bool {
    entry(words).is_some() || FILTERS.contains(&words[0].as_str())
}

/// The words of a command that may be a command for it to run: what its program is given, unless that is known to
/// be data for it. Of a program that is not known nothing else can be said.
pub(super) fn may_be_run(words: &[String]) -> &[String] {
    let callback = matches!(words[0].as_str(), "mapfile" | "readarray");
    let data = changes_the_shell(words) && !callback || is_builtin(&words[0]);
    if data || FILTERS.contains(&words[0].as_str()) {
        return &[];
    }
    // The project's script or program gets what stands after `--`.
    let after_dashes = |from: usize| {
        let dashes = words[from..].iter().position(|word| word == "--");
        dashes.map_or(&[][..], |at| &words[from + at + 1..])
    };
    match entry(words) {
        Some(known) if known.after_dashes || known.start == ["cargo", "run"] => {
            after_dashes(known.start.len())
        }
        Some(_) => &[],
        // `gh pr`, `yarn start`: a command of the program's own.
        None if WITH_COMMANDS.contains(&base_name(&words[0]).as_str()) => {
            words.get(2..).unwrap_or(&[])
        }
        None => &words[1..],
    }
}

/// Commands every shell here has in itself: `PATH` has no say in what they run.
pub(super) fn is_builtin(name: &str) -> bool {
    matches!(name, "echo" | "false" | "printf" | "pwd" | "true")
}
