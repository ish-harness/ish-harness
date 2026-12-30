//! What git is asked. Every command here only reads the repository.

use super::reasons::Why;
use super::scan::{Seen, Stop};
use ish_caps::own_program::{commands_write_in, own_program, NoProgram};
use ish_caps::quiet_pipe::without_sigpipe;
use ish_data_plane::events::RecordReason;
use parking_lot::Mutex;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A git command that takes longer is ended, unless its scan has more time left.
const GIT_LIMIT: Duration = Duration::from_secs(10);
/// Reading the objects of changed files, all together, takes no longer.
const OBJECTS_LIMIT: Duration = Duration::from_secs(300);

const NO_PIPE: Why = Why::known(RecordReason::GitFailed, "git cannot be talked to");

/// How long a git command may take when its scan has time until `until`.
pub(crate) fn limit(until: Option<Instant>) -> Duration {
    let left = until.map(|until| until.saturating_duration_since(Instant::now()));
    left.map_or(GIT_LIMIT, |left| left.max(GIT_LIMIT))
}

/// The mode of a nested repository's entry in an index.
pub(crate) const NESTED_REPOSITORY: &str = "160000";

/// Git, where no session's command can have put or changed it.
///
/// A filter of the repository's configuration (`filter.*.clean`, `.process`) is not switched off here: what keeps it from
/// running is that ish calls only commands that read no content of the work tree, and `diff-files` with
/// [`without_filters`]. A new call of `status`, `diff`, `add` or another command that reads files there needs that too.
pub(super) fn command(dir: &Path, args: &[&str]) -> Result<Command, NoProgram> {
    let mut command = Command::new(own_program("git")?);
    command
        .current_dir(dir)
        // no program the repository's configuration names is run, nothing is fetched and no
        // index is refreshed
        .args([
            "--no-pager",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        // A git that does not know the line above fetches a missing object: over no protocol, whatever the
        // configuration allows, so no command for a transport, a remote helper or credentials is started.
        .env("GIT_ALLOW_PROTOCOL", "none")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .stderr(Stdio::piped())
        .stdout(Stdio::piped());
    // ish may itself have been started by git (a hook): these name that repository, not this one
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
        "GIT_PREFIX",
        "GIT_LITERAL_PATHSPECS",
        "GIT_GLOB_PATHSPECS",
        "GIT_NOGLOB_PATHSPECS",
        "GIT_ICASE_PATHSPECS",
    ] {
        command.env_remove(name);
    }
    // the settings of the machine the tests run on do not count
    #[cfg(test)]
    {
        command.env("GIT_CONFIG_NOSYSTEM", "1");
        command.env("HOME", super::hooks::home(dir));
        command.env_remove("XDG_CONFIG_HOME");
        command.env_remove("GIT_CONFIG_GLOBAL");
    }
    // a Ctrl-C in the terminal is not for it
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    // CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0200);
    Ok(command)
}

/// Ends the command when it is dropped before it was waited for, or when its time is up.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Why git, which is there, is not asked about `folder`: a session's commands could change the program. `None` when git
/// can be asked, is not installed, or there is nothing to ask it about.
pub(crate) fn not_ours(folder: &Path) -> Option<Why> {
    // What is asked about is what commands write in.
    commands_write_in(folder);
    let why = own_program("git").err()?;
    let in_repository = || folder.ancestors().any(|above| above.join(".git").exists());
    (matches!(why, NoProgram::Changeable { .. }) && in_repository())
        .then(|| Why::new(RecordReason::GitFailed, why.to_string()))
}

/// Runs git in `dir`; stdout on success, else what it said.
pub(crate) fn git(dir: &Path, args: &[&str], input: Option<Vec<u8>>) -> Result<Vec<u8>, Why> {
    git_within(limit(None), &Stop::default(), dir, args, input)
}

fn git_within(
    limit: Duration,
    stop: &Stop,
    dir: &Path,
    args: &[&str],
    input: Option<Vec<u8>>,
) -> Result<Vec<u8>, Why> {
    let set = args.chunks(2).take_while(|pair| pair[0] == "-c").count();
    let name = args.get(set * 2).copied().unwrap_or("");
    let failed =
        |error: std::io::Error| Why::io("could not run git", &error, RecordReason::GitFailed);
    let mut child = Running(
        command(dir, args)
            .map_err(|why| failed(why.into()))?
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .spawn()
            .map_err(failed)?,
    );
    // git answers while it reads: each pipe has its own thread, or both sides block once one is
    // full
    let stdin = child.0.stdin.take();
    let mut stdout = child.0.stdout.take().ok_or(NO_PIPE)?;
    let mut stderr = child.0.stderr.take().ok_or(NO_PIPE)?;
    if let (Some(input), Some(mut stdin)) = (input, stdin) {
        std::thread::spawn(move || {
            let _ = without_sigpipe(&mut stdin, |pipe| pipe.write_all(&input));
        });
    }
    let said = std::thread::spawn(move || {
        let mut said = Vec::new();
        let _ = stderr.read_to_end(&mut said);
        said
    });
    let (done, answer) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut answer = Vec::new();
        let read = stdout.read_to_end(&mut answer).map(|_| answer);
        let _ = done.send(read);
    });
    let began = Instant::now();
    let output = loop {
        let left = limit.saturating_sub(began.elapsed());
        match answer.recv_timeout(left.min(Duration::from_millis(20))) {
            Ok(output) => break output.map_err(failed)?,
            // (dropping `child` ends it)
            Err(_) if stop.now() => {
                let text = format!("git {name} was stopped");
                return Err(Why::new(RecordReason::Interrupted, text));
            }
            Err(RecvTimeoutError::Timeout) if began.elapsed() < limit => {}
            Err(_) => {
                let limit = limit.as_secs();
                let text = format!("git {name} did not answer within {limit} s");
                return Err(Why::new(RecordReason::TooSlow, text));
            }
        }
    };
    let status = child.0.wait().map_err(failed)?;
    if status.success() {
        return Ok(output);
    }
    let said = said.join().unwrap_or_default();
    let said = String::from_utf8_lossy(&said);
    let text = format!("git {name} failed: {}", said.trim());
    Err(Why::new(RecordReason::GitFailed, text))
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .trim_end_matches(['\n', '\r'])
        .to_string()
}

/// The `\0`-ended fields of git's `-z` output.
pub(crate) fn fields(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes
        .split(|byte| *byte == 0)
        .filter(|field| !field.is_empty())
}

/// The repository a folder lies in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Repository {
    pub(crate) top: PathBuf,
    /// The folder from the top (`""`, or `sub/folder/`).
    pub(crate) prefix: String,
    /// `info/exclude` of the repository.
    pub(crate) exclude: PathBuf,
    /// The file its index is in.
    index: PathBuf,
    /// When the time of the scan that asks is over.
    pub(crate) until: Option<Instant>,
    /// Ends a command of the scan that asks.
    pub(crate) stop: Arc<Stop>,
    /// The time a command may take instead.
    #[cfg(test)]
    pub(crate) limit: Option<Duration>,
}

impl Repository {
    /// What tells that the index is still the one that was read.
    pub(crate) fn index_stamp(&self) -> Option<Seen> {
        stamp(&self.index)
    }

    fn git(&self, args: &[&str], input: Option<Vec<u8>>) -> Result<Vec<u8>, Why> {
        let limit = limit(self.until);
        #[cfg(test)]
        let limit = self.limit.unwrap_or(limit);
        git_within(limit, &self.stop, &self.top, args, input)
    }
}

/// What tells two folders from one another, links resolved. `None` when it is not there.
#[cfg(unix)]
fn identity(folder: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    // by number: a file system that ignores case answers to any spelling
    let found = std::fs::metadata(folder).ok()?;
    Some((found.dev(), found.ino()))
}

/// What tells two folders from one another, links resolved. `None` when it is not there.
#[cfg(not(unix))]
fn identity(folder: &Path) -> Option<PathBuf> {
    // (spelt as the file system has it)
    ish_data_plane::paths::canonicalize(folder).ok()
}

/// The top of the repository of `folder`, which git says is `top`, as the folder's own path
/// spells it: the folder or one that contains it. The repository's configuration can name any
/// folder as its work tree (`core.worktree`): the files there are not this folder's. `None` for
/// such a one, and when git, run at the top as the scan runs it, would find another repository.
fn holding(folder: &Path, top: &str) -> Option<PathBuf> {
    let named = identity(Path::new(top))?;
    let top = folder
        .ancestors()
        .find(|above| identity(above).as_ref() == Some(&named))?;
    if top != folder {
        let own = |from: &Path| git(from, &["rev-parse", "--absolute-git-dir"], None).ok();
        let here = own(folder)?;
        if own(top) != Some(here) {
            return None;
        }
    }
    Some(top.to_path_buf())
}

/// The repository whose files `folder` holds. `None` outside one, where git is not installed or
/// refuses the repository, where the repository's work tree is not `folder` or around it, and in
/// a folder the repository around it ignores.
pub(crate) fn repository(folder: &Path) -> Option<Repository> {
    if not_ours(folder).is_some() {
        return None;
    }
    let ask = |args: &[&str]| git(folder, args, None).ok().map(|answer| text(&answer));
    let top = ask(&["rev-parse", "--show-toplevel"]).filter(|top| !top.is_empty())?;
    let prefix = ask(&["rev-parse", "--show-prefix"])?;
    let exclude = PathBuf::from(ask(&["rev-parse", "--git-path", "info/exclude"])?);
    let index = PathBuf::from(ask(&["rev-parse", "--git-path", "index"])?);
    if !prefix.is_empty() && git(folder, &["check-ignore", "-q", "."], None).is_ok() {
        return None;
    }
    Some(Repository {
        top: holding(folder, &top)?,
        prefix,
        // relative to the folder git ran in; an absolute path stays itself
        exclude: folder.join(exclude),
        index: folder.join(index),
        until: None,
        stop: Arc::default(),
        #[cfg(test)]
        limit: None,
    })
}

/// An entry of the repository's index.
pub(crate) struct Staged {
    /// `ls-files -v`'s tag: `H` for an entry git compares with the file as usual.
    pub(crate) tag: u8,
    pub(crate) mode: String,
    pub(crate) id: String,
}

fn pathspec(repo: &Repository) -> String {
    format!(":(top,literal){}", repo.prefix)
}

/// The entries of the index below the folder (of an unmerged path, one of its stages), and what
/// names them all.
pub(crate) fn staged(repo: &Repository) -> Result<(BTreeMap<Vec<u8>, Staged>, String), Why> {
    let listing = repo.git(&["ls-files", "-z", "-s", "-v", "--", &pathspec(repo)], None)?;
    let mut entries = BTreeMap::new();
    for field in fields(&listing) {
        // `<tag> <mode> <id> <stage>\t<name>`
        let Some(tab) = field.iter().position(|byte| *byte == b'\t') else {
            continue;
        };
        let mut parts = field[..tab].split(|byte| *byte == b' ');
        let tag = parts.next().and_then(|tag| tag.first().copied());
        let (Some(tag), Some(mode), Some(id)) = (tag, parts.next(), parts.next()) else {
            continue;
        };
        entries.insert(
            field[tab + 1..].to_vec(),
            Staged {
                tag,
                mode: text(mode),
                id: text(id),
            },
        );
    }
    Ok((entries, super::objects::hash(&listing)))
}

/// The files git neither tracks nor ignores; a nested repository ends in `/`.
pub(crate) fn untracked(repo: &Repository) -> Result<Vec<u8>, Why> {
    repo.git(
        &[
            "ls-files",
            "-z",
            "-o",
            "--exclude-standard",
            "--",
            &pathspec(repo),
        ],
        None,
    )
}

/// The `.gitignore` files that git reads and ignores itself, from the top: they are not listed as
/// files of the workspace. Those in a folder that is ignored as a whole decide nothing.
pub(crate) fn ignored_rules(repo: &Repository) -> Result<Vec<u8>, Why> {
    let prefix: String = repo
        .prefix
        .chars()
        .flat_map(|char| {
            ['\\']
                .into_iter()
                .filter(move |_| "*?[\\".contains(char))
                .chain([char])
        })
        .collect();
    repo.git(
        &[
            "ls-files",
            "-z",
            "-o",
            "-i",
            "--exclude-standard",
            "--directory",
            "--",
            &format!(":(top,glob){prefix}**/.gitignore"),
        ],
        None,
    )
}

/// What git said `core.excludesFile` is, and the configuration it said that under.
struct Excludes {
    stamps: Vec<(PathBuf, Option<Seen>)>,
    file: Option<PathBuf>,
}

/// By the top of the repository.
static EXCLUDES: Mutex<BTreeMap<PathBuf, Excludes>> = Mutex::new(BTreeMap::new());

fn stamp(file: &Path) -> Option<Seen> {
    Seen::through(file).ok()
}

/// The file `core.excludesFile` names. `configs`: the files that may hold git's configuration.
/// git is asked again only when one of them, or another it reads, changed.
pub(crate) fn excludes_file(repo: &Repository, configs: Vec<PathBuf>) -> Option<PathBuf> {
    if let Some(known) = EXCLUDES.lock().get(&repo.top) {
        let same = |(file, seen): &(PathBuf, Option<Seen>)| stamp(file) == *seen;
        if known.stamps.iter().all(same) {
            return known.file.clone();
        }
    }
    let files = config_files(repo, configs);
    let stamps: Option<Vec<_>> = files.map(|files| {
        let stamped = files.into_iter().map(|file| {
            let seen = stamp(&file);
            (file, seen)
        });
        stamped.collect()
    });
    #[cfg(test)]
    ASKED.lock().push(repo.top.clone());
    let args = ["config", "--get", "--type=path", "core.excludesFile"];
    let file = repo
        .git(&args, None)
        .ok()
        .map(|answer| text(&answer))
        .filter(|file| !file.is_empty())
        .map(|file| repo.top.join(file));
    // one written a moment ago may be written again without looking any different
    let settled = |stamps: &Vec<(PathBuf, Option<Seen>)>| {
        !stamps
            .iter()
            .any(|(_, seen)| seen.is_some_and(|seen| seen.too_recent() || !seen.proves()))
    };
    let mut known = EXCLUDES.lock();
    match stamps.filter(settled) {
        Some(stamps) => {
            let file = file.clone();
            known.insert(repo.top.clone(), Excludes { stamps, file });
        }
        None => {
            known.remove(&repo.top);
        }
    }
    file
}

/// The repositories that were asked for `core.excludesFile`, once for each time.
#[cfg(test)]
pub(crate) static ASKED: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// The files that decide git's configuration: `configs`, those git says it read, and those that
/// these include, whether they are there and count now or not. `None` when a file cannot be named
/// from here, or can come to count without a change of these: with `includeIf.onbranch` when the
/// branch changes, with `extensions.worktreeConfig` when the working tree gets its own file.
fn config_files(repo: &Repository, configs: Vec<PathBuf>) -> Option<BTreeSet<PathBuf>> {
    let listing = ["config", "-z", "--show-origin", "--list"];
    let listing = repo.git(&listing, None).ok()?;
    let mut files: BTreeSet<PathBuf> = configs.into_iter().collect();
    // `<origin>\0<key>\n<value>\0`, or `<origin>\0<key>\0`
    let listing: Vec<&[u8]> = fields(&listing).collect();
    for pair in listing.as_chunks::<2>().0 {
        let origin = pair[0].strip_prefix(b"file:");
        let origin = origin.map(|file| repo.top.join(super::paths::from_stored(file)));
        let end = pair[1].iter().position(|byte| *byte == b'\n');
        let (key, value) = pair[1].split_at(end.unwrap_or(pair[1].len()));
        if key == b"extensions.worktreeconfig" || key.starts_with(b"includeif.onbranch:") {
            return None;
        }
        if key == b"include.path" || key.starts_with(b"includeif.") && key.ends_with(b".path") {
            files.insert(included(origin.as_deref()?, value.get(1..)?)?);
        }
        files.extend(origin);
    }
    // the system's file is named only when there is something in it
    let system = repo
        .git(&["var", "GIT_CONFIG_SYSTEM"], None)
        .map_or_else(|_| "/etc/gitconfig".into(), |answer| text(&answer));
    files.insert(system.into());
    Some(files)
}

/// The file that `include.path = <value>` in the file `origin` names, as git reads it.
fn included(origin: &Path, value: &[u8]) -> Option<PathBuf> {
    // of these git's own folder and another user's home are known to git only
    if value.is_empty() || value.starts_with(b"%(") {
        return None;
    }
    let Some(rest) = value.strip_prefix(b"~") else {
        return Some(origin.parent()?.join(super::paths::from_stored(value)));
    };
    let rest = rest.strip_prefix(b"/")?;
    let home = PathBuf::from(std::env::var_os("HOME").filter(|home| !home.is_empty())?);
    Some(home.join(super::paths::from_stored(rest)))
}

/// What keeps git from running the programs its configuration names for filters: an empty
/// command is none. `None` when one cannot be named on the command line.
pub(crate) fn without_filters(repo: &Repository) -> Option<Vec<String>> {
    let keys = ["config", "-z", "--name-only", "--list"];
    let keys = repo.git(&keys, None).ok()?;
    let mut names = BTreeSet::new();
    for key in fields(&keys) {
        let Some(rest) = key.strip_prefix(b"filter.") else {
            continue;
        };
        let Some(dot) = rest.iter().rposition(|byte| *byte == b'.') else {
            continue;
        };
        let name = std::str::from_utf8(&rest[..dot]).ok()?;
        if name.contains('=') {
            return None;
        }
        names.insert(name);
    }
    let mut set = Vec::new();
    for name in names {
        for value in ["clean=", "process=", "required=false"] {
            set.push("-c".into());
            set.push(format!("filter.{name}.{value}"));
        }
    }
    Some(set)
}

/// The tracked files whose object holds exactly the bytes of the file: those git finds unchanged,
/// that are as long as their object and that no filter, keyword or encoding converts. (Converting
/// line endings only takes bytes away: the same length is the same bytes.) `length` tells a file's
/// length.
pub(crate) fn unconverted<'a>(
    repo: &Repository,
    index: &'a BTreeMap<Vec<u8>, Staged>,
    length: &(dyn Fn(&[u8]) -> Option<u64> + Sync),
) -> Result<HashSet<&'a [u8]>, Why> {
    let mut clean: HashSet<&[u8]> = index
        .iter()
        .filter(|(_, entry)| entry.tag == b'H' && entry.mode.starts_with("100"))
        .map(|(name, _)| name.as_slice())
        .collect();
    if clean.is_empty() {
        return Ok(clean);
    }
    let mut input = Vec::new();
    for name in &clean {
        input.extend_from_slice(name);
        input.push(0);
    }
    let said = repo.git(
        &[
            "check-attr",
            "-z",
            "--stdin",
            "filter",
            "ident",
            "working-tree-encoding",
        ],
        Some(input),
    )?;
    // `<name>\0<attribute>\0<value>\0`, one after another.
    let said: Vec<&[u8]> = said.split(|byte| *byte == 0).collect();
    let mut filtered = false;
    for answer in said.as_chunks::<3>().0 {
        if answer[2] != b"unspecified" && answer[2] != b"unset" {
            filtered |= answer[1] == b"filter";
            clean.remove(answer[0]);
        }
    }
    // To compare a file that has a filter git would run the program its configuration names.
    let without = if filtered {
        match without_filters(repo) {
            Some(without) => without,
            None => return Ok(HashSet::new()),
        }
    } else {
        Vec::new()
    };
    let pathspec = pathspec(repo);
    let mut args: Vec<&str> = without.iter().map(String::as_str).collect();
    // Whatever the repository configures: another file with the same date is not the same file.
    // (On Windows git has no such thing to compare.)
    if cfg!(unix) {
        args.extend(["-c", "core.trustctime=true", "-c", "core.checkStat=default"]);
    }
    args.extend([
        "diff-files",
        "-z",
        "--name-only",
        "--ignore-submodules=all",
        "--",
        &pathspec,
    ]);
    let changed = repo.git(&args, None)?;
    for name in fields(&changed) {
        clean.remove(name);
    }
    // A file whose line endings were converted when it was checked out is longer than its object.
    let names: Vec<&[u8]> = clean.iter().copied().collect();
    let mut ids = String::new();
    for name in &names {
        ids.push_str(&index[*name].id);
        ids.push('\n');
    }
    let sizes = repo.git(
        &["cat-file", "--batch-check=%(objectsize)"],
        Some(ids.into_bytes()),
    )?;
    let sizes = text(&sizes);
    let mut lines = sizes.lines();
    for name in names {
        let stored = lines.next().and_then(|size| size.parse::<u64>().ok());
        if stored.is_none() || stored != length(name) {
            clean.remove(name);
        }
    }
    Ok(clean)
}

/// Reads the objects `ids` in order and hands each to `take`; `None` for one that is not there.
pub(crate) fn each_blob(
    top: &Path,
    ids: &[String],
    take: impl FnMut(usize, Option<Vec<u8>>),
) -> Result<(), Why> {
    each_blob_within(OBJECTS_LIMIT, top, ids, take)
}

pub(super) fn each_blob_within(
    limit: Duration,
    top: &Path,
    ids: &[String],
    mut take: impl FnMut(usize, Option<Vec<u8>>),
) -> Result<(), Why> {
    let began = Instant::now();
    let mut child = Running(
        command(top, &["cat-file", "--batch"])
            .map_err(|why| unread(why.into()))?
            .stdin(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(unread)?,
    );
    let mut stdin = child.0.stdin.take().ok_or(NO_PIPE)?;
    let mut stdout = std::io::BufReader::new(child.0.stdout.take().ok_or(NO_PIPE)?);
    let input = ids.join("\n") + "\n";
    std::thread::spawn(move || {
        let _ = without_sigpipe(&mut stdin, |pipe| pipe.write_all(input.as_bytes()));
    });
    // git may stop answering in the middle of an object: a thread of its own waits for it
    let (found, blobs) = std::sync::mpsc::sync_channel(1);
    let count = ids.len();
    std::thread::spawn(move || {
        for _ in 0..count {
            let blob = next_blob(&mut stdout);
            let last = blob.is_err();
            if found.send(blob).is_err() || last {
                return;
            }
        }
    });
    for position in 0..count {
        let left = limit.saturating_sub(began.elapsed());
        let blob = blobs.recv_timeout(left).map_err(|_| {
            Why::known(
                RecordReason::TooSlow,
                "reading the changed files from git took too long",
            )
        })?;
        take(position, blob?);
    }
    Ok(())
}

fn unread(error: std::io::Error) -> Why {
    Why::io("could not read from git", &error, RecordReason::GitFailed)
}

/// The next answer of `git cat-file --batch`: `<id> <type> <size>\n<bytes>\n`, or
/// `<id> missing\n`.
fn next_blob(stdout: &mut impl BufRead) -> Result<Option<Vec<u8>>, Why> {
    let mut header = String::new();
    if stdout.read_line(&mut header).map_err(unread)? == 0 {
        return Err(Why::known(
            RecordReason::GitFailed,
            "git cat-file ended early",
        ));
    }
    let size = header.trim_end().rsplit(' ').next();
    let Some(size) = size.and_then(|size| size.parse::<usize>().ok()) else {
        return Ok(None);
    };
    let mut bytes = vec![0; size];
    stdout.read_exact(&mut bytes).map_err(unread)?;
    stdout.read_exact(&mut [0]).map_err(unread)?;
    Ok(header.contains(" blob ").then_some(bytes))
}

/// What `HEAD` names, in words: the branch (none when detached) and the commit (none before
/// the first one).
pub(crate) fn head(top: &Path) -> String {
    let ask = |args: &[&str]| git(top, args, None).ok().map(|answer| text(&answer));
    let commit = ask(&["rev-parse", "-q", "--verify", "HEAD"]);
    let commit = commit.as_deref().unwrap_or("no commit");
    match ask(&["symbolic-ref", "-q", "HEAD"]) {
        Some(branch) => format!("{branch} at {commit}"),
        None => format!("{commit} (detached)"),
    }
}
