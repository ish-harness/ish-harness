//! Rules that allow, ask about or reject commands of the `bash` tool.
//!
//! A rule is a prefix (the first words of a command: `cargo test` and whatever follows) or the exact text of a whole
//! call. A command line is allowed by prefixes only when **every** simple command in it is covered; a line that is not
//! fully understood ([`parse`]) is covered by none, so it is asked about again. An exact rule is compared byte for byte
//! before anything is read, in the folder it was approved in.
//!
//! What a person allowed by a start is held to what they read: options known to make the program run something else or
//! write elsewhere, and paths outside the session's folders, are asked about although the start matches.
//!
//! A rule limits what runs without a question. It is no sandbox: an allowed `cargo test` runs the project's code.

mod parse;
mod programs;
mod replaces;
#[cfg(test)]
mod tests;

pub use parse::{hidden, parse, quote, Refusal, SimpleCommand, MAX_COMMANDS, MAX_COMMAND_BYTES};

use crate::workspace::FolderSet;
use std::path::{Path, PathBuf};

/// The longest prefix offered to a person.
const MAX_OFFERED_CHARS: usize = 200;
/// The longest whole text offered to a person.
const MAX_OFFERED_EXACT_CHARS: usize = 2_000;
/// The most rules one answer adds.
const MAX_OFFERED_RULES: usize = 5;

/// Where a command line would run.
#[derive(Clone, Copy, Debug)]
pub struct CommandScope<'a> {
    /// The session's folders.
    pub folders: &'a FolderSet,
    /// The folder the call runs in, resolved.
    pub cwd: &'a Path,
    /// The shell the call runs with ([`crate::shell::resolve_shell`]).
    pub shell: &'a Path,
    /// The files hooks and MCP servers are started from ([`crate::workspace::Located::runs_later`]).
    pub programs: &'a [PathBuf],
    /// The value of `PATH` the call runs with ([`crate::shell::shell_environment`]).
    pub path: &'a str,
}

/// Whether the lines of this shell are read here: where not, each command is asked about.
pub fn reads_lines_of(shell: &Path) -> bool {
    readable(shell, cfg!(windows)).is_ok()
}

/// Whether lines for this shell are read at all: `bash`, `sh` and `dash`, not on Windows (where `bash` rewrites
/// arguments and `cmd` and PowerShell read them in ways of their own).
fn readable(shell: &Path, windows: bool) -> Result<(), Refusal> {
    let name = shell.file_name().and_then(|name| name.to_str());
    if windows || !matches!(name, Some("bash" | "sh" | "dash")) {
        return Err(Refusal("commands of this shell are asked about every time"));
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Form {
    Prefix(Vec<String>),
    Exact(String),
}

/// One rule for commands.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CommandRule {
    form: Form,
    /// The one folder it holds in; `None`: every folder of the session.
    folder: Option<PathBuf>,
}

/// Whether a word names a file by a path that depends on the folder: `./build.sh`, `scripts/x.py`.
fn relative_path(word: &str) -> bool {
    let value = word.split_once('=').map_or(word, |(_, value)| value);
    [word, value].iter().any(|text| {
        matches!(*text, "." | "..")
            || text.contains(['/', '\\']) && !Path::new(text).is_absolute() && !text.contains("://")
    })
}

impl CommandRule {
    /// A rule for every command that starts with `words`. `folder`: the only folder it holds in; a rule whose words
    /// hold a relative path needs one before it allows anything.
    pub fn prefix(words: Vec<String>, folder: Option<PathBuf>) -> Result<Self, String> {
        let Some(program) = words.first() else {
            return Err("a prefix has at least one word, the program".into());
        };
        parse::check_program(program).map_err(|refusal| refusal.to_string())?;
        if words.iter().any(|word| word.chars().any(hidden)) {
            return Err("a word holds a line break or a hidden character".into());
        }
        Ok(Self {
            form: Form::Prefix(words),
            folder,
        })
    }

    /// A rule for exactly the text `command` of a whole call.
    pub fn exact(command: String, folder: Option<PathBuf>) -> Result<Self, String> {
        if command.trim().is_empty() || command.len() > MAX_COMMAND_BYTES {
            return Err("the command is empty or too long".into());
        }
        Ok(Self {
            form: Form::Exact(command),
            folder,
        })
    }

    /// The words of a prefix rule.
    pub fn words(&self) -> Option<&[String]> {
        match &self.form {
            Form::Prefix(words) => Some(words),
            Form::Exact(_) => None,
        }
    }

    /// The text of an exact rule.
    pub fn command(&self) -> Option<&str> {
        match &self.form {
            Form::Prefix(_) => None,
            Form::Exact(command) => Some(command),
        }
    }

    pub fn folder(&self) -> Option<&Path> {
        self.folder.as_deref()
    }

    /// Why this rule may not allow anything, if so (every rule may ask or reject).
    pub fn allow_refusal(&self) -> Option<&'static str> {
        const FOLDER: &str = "it depends on the folder; name the one it holds in";
        match &self.form {
            Form::Exact(_) => self.folder.is_none().then_some(FOLDER),
            Form::Prefix(words) => {
                if programs::changes_the_shell(words) {
                    return Some("the shell command changes what follows it");
                }
                programs::start_refusal(words).or_else(|| {
                    let relative = words.iter().any(|word| relative_path(word));
                    (relative && self.folder.is_none()).then_some(FOLDER)
                })
            }
        }
    }

    /// The rule for a person, as in "Always allow …".
    pub fn describe(&self) -> String {
        let mut text = match &self.form {
            Form::Prefix(words) => format!("commands that start with `{}`", quote(words)),
            Form::Exact(command) => format!("exactly the command `{}`", shown(command)),
        };
        if let Some(folder) = &self.folder {
            text.push_str(&format!(" in {}", shown(&folder.to_string_lossy())));
        }
        text
    }

    /// The rule for commands run from `folder` only, unless it is held to one already.
    pub fn held_to(mut self, folder: &Path) -> Self {
        self.folder.get_or_insert_with(|| folder.to_path_buf());
        self
    }

    fn holds_in(&self, cwd: &Path) -> bool {
        self.folder.as_deref().is_none_or(|folder| folder == cwd)
    }

    /// Whether this prefix covers `command` run from `cwd`. `alone`: no other command of the line runs before it or
    /// beside it.
    fn covers(
        &self,
        command: &SimpleCommand,
        alone: bool,
        scope: &CommandScope<'_>,
        cwd: &Path,
    ) -> bool {
        let words = &command.words;
        let Form::Prefix(start) = &self.form else {
            return false;
        };
        if !words.starts_with(start)
            || !self.holds_in(cwd)
            || self.allow_refusal().is_some()
            || command.piped_input && !programs::reads_input_as_data(words)
        {
            return false;
        }
        if programs::may_run_others(words)
            || programs::needs_a_look(words)
            || from_the_workspace(&words[0], alone, scope)
            || programs::base_name(&words[0]) == "git" && meets_a_repository(cwd, scope)
        {
            return false;
        }
        if replaces::replaces_what_runs(words, scope, cwd) {
            return false;
        }
        words[start.len()..]
            .iter()
            .all(|word| stays_inside(word, scope, cwd))
    }
}

/// `text` with every character a person would not see written out.
pub fn shown(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        if hidden(character) {
            out.extend(character.escape_unicode());
        } else {
            out.push(character);
        }
    }
    out
}

/// Whether `PATH` finds the program in a folder of the session (`.venv/bin`, `node_modules/.bin`), where its name says
/// nothing about what it does, or could: an entry is not absolute and depends on the folder
/// ([`crate::shell::shell_environment`] passes on none), or the command is not `alone` in its line and a folder of the
/// session stands before the one the program is in, where another command of the line can put a file.
fn from_the_workspace(program: &str, alone: bool, scope: &CommandScope<'_>) -> bool {
    if program.contains('/') || programs::is_builtin(program) {
        return false;
    }
    let entries: Vec<PathBuf> = std::env::split_paths(scope.path).collect();
    if entries.iter().any(|entry| !entry.is_absolute()) {
        return true;
    }
    for entry in entries {
        if !alone && scope.folders.holds(&entry) {
            return true;
        }
        let found = crate::hook_command::resolve_program(program, &entry.to_string_lossy());
        if let Ok(found) = found {
            return scope.folders.holds(&found);
        }
    }
    false
}

/// Whether git, run in `cwd`, could take a folder other than a session folder's own `.git` for its repository. Such a
/// folder's settings name programs that git runs, and any file tool can write them.
fn meets_a_repository(cwd: &Path, scope: &CommandScope<'_>) -> bool {
    let here = |folder: &Path, name: &str| std::fs::symlink_metadata(folder.join(name)).is_ok();
    let roots: Vec<&Path> = scope.folders.iter().map(|folder| folder.path()).collect();
    cwd.ancestors()
        .take_while(|folder| roots.iter().any(|root| folder.starts_with(root)))
        .any(|folder| {
            // A bare repository, or a linked one, whose objects are elsewhere.
            let bare = here(folder, "HEAD")
                && (here(folder, "commondir") || here(folder, "objects") && here(folder, "refs"));
            bare || here(folder, ".git")
                && !roots.contains(&folder)
                && !is_part_of_a_repository(folder, &roots)
        })
}

/// Whether the folder is a submodule or a worktree of a session folder's own repository: its `.git` is a file that
/// leads into `.git/modules` or `.git/worktrees` there, whose settings are protected as the repository's own.
fn is_part_of_a_repository(folder: &Path, roots: &[&Path]) -> bool {
    use std::io::Read;
    let file = folder.join(".git");
    if !std::fs::symlink_metadata(&file).is_ok_and(|entry| entry.is_file()) {
        return false;
    }
    let mut text = String::new();
    let read = std::fs::File::open(&file).and_then(|open| {
        open.take(MAX_COMMAND_BYTES as u64)
            .read_to_string(&mut text)
    });
    let Some(leads_to) = text.strip_prefix("gitdir: ").filter(|_| read.is_ok()) else {
        return false;
    };
    let leads_to = folder.join(leads_to.trim_end_matches(['\r', '\n']));
    let Ok(leads_to) = ish_data_plane::paths::canonicalize(&leads_to) else {
        return false;
    };
    roots.iter().any(|root| {
        ["modules", "worktrees"].iter().any(|kind| {
            let own = root.join(".git").join(kind);
            leads_to != own && leads_to.starts_with(own)
        })
    })
}

/// Whether an argument, should it name a file, names one in the session's folders, and none that is run later. What
/// cannot be told is outside.
fn stays_inside(word: &str, scope: &CommandScope<'_>, cwd: &Path) -> bool {
    let inside = |path: &str| {
        // `@file`: many programs read the file.
        let path = path.strip_prefix('@').unwrap_or(path);
        path.is_empty()
            || scope
                .folders
                .locate_from(cwd, path)
                .is_ok_and(|located| !located.runs_later(scope.programs))
    };
    if word.starts_with('-') && !word.starts_with("--") {
        // `-oFILE`, also after other letters: what follows any of them may be the value.
        let attached = |(at, _): (usize, char)| {
            let value = &word[at..];
            match scope.folders.locate_from(cwd, value) {
                Ok(located) => !located.runs_later(scope.programs),
                // With a `/` it is part of a path, and the word as a whole is judged below.
                Err(_) => value.contains('/'),
            }
        };
        if !word.char_indices().skip(2).all(attached) {
            return false;
        }
    }
    if !word.starts_with('-') {
        // `name=path`, as in `if=/dev/sda`, besides the whole word.
        return inside(word) && word.split_once('=').is_none_or(|(_, value)| inside(value));
    }
    match word.split_once('=') {
        Some((name, value)) => !name.contains('/') && !name.contains("..") && inside(value),
        // `-I/usr`, `-C../x`: where the path starts depends on the program.
        None => !word.contains('/') && !word.contains(".."),
    }
}

/// Whether the command changes the folder: `chdir` is `cd` in `dash`, and no command in `bash`.
fn moves(command: &SimpleCommand) -> bool {
    matches!(command.words[0].as_str(), "cd" | "chdir")
}

/// The commands of a line, each run in the folder returned: `cd FOLDER && …` at the start of a line is the same as the
/// call's own `cwd` when FOLDER is in the session's folders. Any other `cd` is not understood.
fn placed(
    text: &str,
    scope: &CommandScope<'_>,
    windows: bool,
) -> Result<(PathBuf, Vec<SimpleCommand>), Refusal> {
    readable(scope.shell, windows)?;
    let mut commands = parse(text)?;
    let mut cwd = scope.cwd.to_path_buf();
    if moves(&commands[0]) && commands.len() > 1 {
        const OUTSIDE: Refusal = Refusal("it moves to a folder outside the session's folders");
        let [_, folder] = commands[0].words.as_slice() else {
            return Err(OUTSIDE);
        };
        if folder.starts_with(['-', '+']) {
            return Err(OUTSIDE);
        }
        cwd = scope
            .folders
            .locate_from(&cwd, folder)
            .map_err(|_| OUTSIDE)?
            .path;
        if !cwd.is_dir() {
            return Err(OUTSIDE);
        }
        commands.remove(0);
        // `cd x; a` and `cd x && a; b`: `b` runs also when `cd` failed, in the folder before. In `cd x | a` the
        // folder changes for the left side only.
        if !commands[0].after_success || !commands.iter().all(|c| c.after_success || c.piped_input)
        {
            return Err(Refusal(
                "a command in it runs also when the change of folder fails",
            ));
        }
    }
    if commands.iter().any(moves) {
        return Err(Refusal("it changes the folder after its start"));
    }
    Ok((cwd, commands))
}

/// The folder the line's commands run in, resolved: the scope's, or the one a leading `cd FOLDER &&` names. A line that
/// is not understood starts in the scope's.
pub fn runs_in(text: &str, scope: &CommandScope<'_>) -> PathBuf {
    placed(text, scope, cfg!(windows)).map_or_else(|_| scope.cwd.to_path_buf(), |(cwd, _)| cwd)
}

/// Whether the rules cover the line: one the whole text, or together every command of it. Returns the places of the
/// rules that do. `Err`: why the line is asked about.
pub fn covered(
    text: &str,
    rules: &[&CommandRule],
    scope: &CommandScope<'_>,
) -> Result<Vec<usize>, Refusal> {
    covered_on(text, rules, scope, cfg!(windows))
}

fn covered_on(
    text: &str,
    rules: &[&CommandRule],
    scope: &CommandScope<'_>,
    windows: bool,
) -> Result<Vec<usize>, Refusal> {
    readable(scope.shell, windows)?;
    let whole = |rule: &&CommandRule| {
        rule.command() == Some(text) && rule.folder.as_deref() == Some(scope.cwd)
    };
    if let Some(at) = rules.iter().position(whole) {
        return Ok(vec![at]);
    }
    let (cwd, commands) = placed(text, scope, windows)?;
    let mut used = Vec::new();
    for command in &commands {
        let at = rules
            .iter()
            .position(|rule| rule.covers(command, commands.len() == 1, scope, &cwd))
            .ok_or(Refusal("no rule covers every command in it"))?;
        if !used.contains(&at) {
            used.push(at);
        }
    }
    Ok(used)
}

/// The rules an "always" answer to this line would add: together with `known` they cover the line. They are prefixes
/// when each command of the line has one that says what it covers, else the one exact text. `Err`: no rule is offered,
/// and why.
pub fn derive(
    text: &str,
    known: &[&CommandRule],
    scope: &CommandScope<'_>,
) -> Result<Vec<CommandRule>, Refusal> {
    derive_on(text, known, scope, cfg!(windows))
}

fn derive_on(
    text: &str,
    known: &[&CommandRule],
    scope: &CommandScope<'_>,
    windows: bool,
) -> Result<Vec<CommandRule>, Refusal> {
    readable(scope.shell, windows)?;
    if let Some(prefixes) = prefixes(text, known, scope, windows) {
        return Ok(prefixes);
    }
    if text.chars().count() > MAX_OFFERED_EXACT_CHARS {
        return Err(Refusal("it is too long to show as a rule"));
    }
    CommandRule::exact(text.to_string(), Some(scope.cwd.to_path_buf()))
        .map(|rule| vec![rule])
        .map_err(|_| Refusal("it is empty"))
}

fn prefixes(
    text: &str,
    known: &[&CommandRule],
    scope: &CommandScope<'_>,
    windows: bool,
) -> Option<Vec<CommandRule>> {
    let (cwd, commands) = placed(text, scope, windows).ok()?;
    let mut offered: Vec<CommandRule> = Vec::new();
    for command in &commands {
        if known
            .iter()
            .copied()
            .chain(&offered)
            .any(|rule| rule.covers(command, commands.len() == 1, scope, &cwd))
        {
            continue;
        }
        let words = &command.words;
        let entry = programs::entry(words)?;
        let named = usize::from(entry.start == ["npm", "run"]);
        let start = words.get(..entry.start.len() + named)?.to_vec();
        let folder = start
            .iter()
            .any(|word| relative_path(word))
            .then(|| cwd.clone());
        let rule = CommandRule::prefix(start, folder).ok()?;
        if !rule.covers(command, commands.len() == 1, scope, &cwd)
            || quote(rule.words()?).chars().count() > MAX_OFFERED_CHARS
        {
            return None;
        }
        offered.push(rule);
    }
    (offered.len() <= MAX_OFFERED_RULES).then_some(offered)
}

/// Whether a rule that asks or rejects applies to a line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Match {
    No,
    Yes,
    /// The line could run the named command in a way that is not understood.
    Unknown,
}

/// Whether the line runs a command that `rule` names. Unlike an allowing rule this one is read widely, and in every
/// folder: the program is found under any folder and version, and a line, or a command that runs others, whose meaning
/// is not certain is [`Match::Unknown`], never [`Match::No`]. On Windows nothing is certain.
///
/// It keeps a model from a command by mistake. A program that wants to run the command can always do it (`make`, a
/// script): only the operating system's sandbox prevents that.
pub fn restricts(rule: &CommandRule, text: &str, shell: &Path) -> Match {
    restricts_on(rule, text, shell, cfg!(windows))
}

fn restricts_on(rule: &CommandRule, text: &str, shell: &Path, windows: bool) -> Match {
    let least = if readable(shell, windows).is_ok() {
        Match::No
    } else {
        Match::Unknown
    };
    if rule.command() == Some(text) {
        return Match::Yes;
    }
    let Ok(commands) = parse(text) else {
        return Match::Unknown;
    };
    let (wanted, exact) = match &rule.form {
        Form::Prefix(words) => (words.clone(), false),
        // The one command of the text, however it is written elsewhere.
        Form::Exact(command) => match parse(command) {
            Ok(mut own) if own.len() == 1 => (own.remove(0).words, true),
            _ => return least,
        },
    };
    let mut found = least;
    for command in &commands {
        match names(&command.words, &wanted, exact) {
            Match::Yes => return Match::Yes,
            Match::Unknown => found = Match::Unknown,
            Match::No if carries(command, &wanted, exact) => found = Match::Unknown,
            Match::No => {}
        }
    }
    found
}

/// Whether a command is the one a rule names with `wanted` (`exact`: and nothing after it).
fn names(words: &[String], wanted: &[String], exact: bool) -> Match {
    if programs::base_name(&words[0]) != programs::base_name(&wanted[0]) {
        return if programs::may_run_others(words) {
            Match::Unknown
        } else {
            Match::No
        };
    }
    let (rest, wanted) = (&words[1..], &wanted[1..]);
    let same = rest.iter().zip(wanted).take_while(|(a, b)| a == b).count();
    if same == wanted.len() {
        return if !exact || rest.len() == same {
            Match::Yes
        } else {
            Match::Unknown
        };
    }
    let option = |word: &String| word.starts_with('-');
    // `git -C . push`, `docker compose -f x up`: options in between; `rm -fr`: other spellings;
    // `rm x -rf`: the option comes later.
    let later = option(&wanted[same]) && rest[same..].iter().any(option);
    // Of a runner the rule names itself, what it is given says which command is meant, unless that is
    // another runner.
    let others = if programs::is_runner(&words[0]) {
        rest.iter().any(|word| programs::is_runner(word))
    } else {
        programs::may_run_others(words)
    };
    if later || rest.get(same).is_some_and(option) || others {
        Match::Unknown
    } else {
        Match::No
    }
}

/// Whether a command of another program is given the one a rule names, or a program that runs others. There are more
/// wrappers than any list has: every program that is not known to take its words as data may be one.
fn carries(command: &SimpleCommand, wanted: &[String], exact: bool) -> bool {
    let named = |words: &[String]| {
        if programs::base_name(&words[0]) != programs::base_name(&wanted[0]) {
            return false;
        }
        // `… | wrapper git`: the rest of the command may come from the input.
        let begun = command.piped_input && words.len() < wanted.len() && wanted.starts_with(words);
        begun || names(words, wanted, exact) != Match::No
    };
    // A path that depends on the folder is a file, not the system's program.
    let runner = |words: &[String]| {
        (words.len() > 1 || command.piped_input)
            && (words[0].starts_with('/') || !words[0].contains('/'))
            && programs::is_runner(&words[0])
    };
    let given = programs::may_be_run(&command.words);
    (0..given.len()).any(|at| {
        let mut words = given[at..].to_vec();
        // `--run=git push`
        if let Some((_, value)) = words[0]
            .split_once('=')
            .filter(|_| words[0].starts_with('-'))
        {
            words[0] = value.to_string();
        }
        if named(&words) || runner(&words) {
            return true;
        }
        // `-c 'cd x; git push'`: a line in one word.
        let cut = |c: char| c.is_whitespace() || ";|&()<>{}`$\"'=".contains(c);
        let line = words[0].split(cut).filter(|word| !word.is_empty());
        let line: Vec<String> = line.map(str::to_string).collect();
        line.len() > 1 && (0..line.len()).any(|at| named(&line[at..]))
    })
}
