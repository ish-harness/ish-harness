//! The provider keys `ish code login` stores: in the macOS Keychain or the Windows Credential
//! Manager, and on every other system in `credentials.json` in ish code's folder, which only its
//! owner can read.
//!
//! A key is stored for one provider at one address (scheme, host and port), and
//! [`Credentials::read`], the one way a stored key is read, gives it for that address only. Every
//! key that passes through here is withheld from child processes. No error of this module holds a
//! key.

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::time::Duration;

/// The file of the keys, in ish code's folder.
const FILE: &str = "credentials.json";

/// Beside it: locked by the process that changes it. It holds nothing and stays.
const LOCK: &str = "credentials.json.lock";

/// The longest key taken: what the Windows Credential Manager holds.
const LONGEST_KEY: usize = 2560;

/// How long a system store may take to give a key. A turn waits for it.
const READ_LIMIT: Duration = Duration::from_secs(30);

/// How long a system store may take to store or remove a key: it may ask the person first.
const CHANGE_LIMIT: Duration = Duration::from_secs(120);

/// How long a system store is waited for before the person is told that ish code waits for it.
const NOTICE_AFTER: Duration = Duration::from_secs(3);

/// Where the line about such a wait goes: standard error, where ish code writes its notices, in a
/// command and in a terminal session alike. Standard output, with a run's JSON, never has it.
#[derive(Clone)]
struct Tell(Arc<dyn Fn(&str) + Send + Sync>);

impl Tell {
    fn standard_error() -> Self {
        Self(Arc::new(|line| {
            // (A closed standard error ends nothing.)
            let _ = writeln!(std::io::stderr(), "ish code: {line}");
        }))
    }
}

impl std::fmt::Debug for Tell {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("Tell")
    }
}

/// What is said when the store named `store` has not answered after `after`.
struct Waiting {
    store: &'static str,
    after: Duration,
    tell: Tell,
}

impl Waiting {
    /// The store's answer, if it comes within `limit`; says once that ish code waits for it.
    fn answer<T>(&self, result: &Receiver<T>, limit: Duration) -> Option<T> {
        let first = self.after.min(limit);
        match result.recv_timeout(first) {
            Ok(answer) => return Some(answer),
            Err(RecvTimeoutError::Disconnected) => return None,
            Err(RecvTimeoutError::Timeout) => {}
        }
        if first < limit {
            (self.tell.0)(&format!(
                "Waiting for the {} (up to {} s). If it asks for a password where you cannot see \
                 it, stop with Ctrl-C and use `ISH_CREDENTIAL_STORE=file` or the provider's key \
                 variable.",
                self.store,
                limit.as_secs()
            ));
        }
        result.recv_timeout(limit - first).ok()
    }
}

/// A key held in memory: its debug form shows nothing of it.
#[derive(Clone, Default)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: String) -> Self {
        Self(value)
    }
}

impl std::ops::Deref for Secret {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("[redacted]")
    }
}

impl<T: AsRef<str>> PartialEq<T> for Secret {
    fn eq(&self, other: &T) -> bool {
        self.0 == other.as_ref()
    }
}

/// Where a stored key is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Place {
    /// The operating system's credential store, by name.
    System(&'static str),
    File(PathBuf),
}

impl std::fmt::Display for Place {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::System(name) => write!(out, "the {name}"),
            Self::File(path) => write!(out, "the file {}", path.display()),
        }
    }
}

/// The provider of an `ish-models` provider name, for keys: the two OpenAI APIs share one.
pub fn provider_name(provider: &str) -> &'static str {
    match provider {
        "anthropic" => "anthropic",
        "gemini" => "gemini",
        _ => "openai",
    }
}

/// The address a key is bound to: the scheme, host and port of `base_url`, without its user name,
/// password and path. `None` for text that is no http or https URL.
pub fn address(base_url: &str) -> Option<String> {
    let url = url::Url::parse(base_url)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https"))?;
    url.host_str()?;
    Some(url.origin().ascii_serialization())
}

/// The name a key is stored under, such as `openai https://api.openai.com`.
fn account(provider: &str, base_url: &str) -> Option<String> {
    Some(format!(
        "{} {}",
        provider_name(provider),
        address(base_url)?
    ))
}

/// The provider and address of a stored key's name, as a person reads them. `None` for a name
/// [`account`] does not give, as in a file someone edited.
fn readable(name: &str) -> Option<String> {
    let (provider, at) = name.split_once(' ')?;
    (account(provider, at)? == name).then(|| format!("{provider} at {at}"))
}

/// Why a system store did not do what it was asked.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Refusal {
    /// It is locked, or refused.
    #[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
    Refused(String),
    /// It did not answer in time: what it was asked may still happen.
    NoAnswer(Duration),
    /// An earlier change of the same key has not been answered: this one was not begun.
    Pending,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(error) => out.write_str(error),
            Self::NoAnswer(limit) => write!(
                out,
                "it did not answer within {} s (is it waiting for its password?)",
                limit.as_secs()
            ),
            Self::Pending => out.write_str(
                "an earlier change of this key is still waiting for the store to answer (answer \
                 its prompt, then try again)",
            ),
        }
    }
}

/// The operating system's credential store.
trait SystemStore: std::fmt::Debug + Send + Sync {
    fn name(&self) -> &'static str;
    fn read(&self, account: &str) -> Result<Option<String>, Refusal>;
    fn write(&self, account: &str, key: &str) -> Result<(), Refusal>;
    fn remove(&self, account: &str) -> Result<bool, Refusal>;
    /// The names of the keys ish code stored in it. No key is asked for, so it asks the person
    /// nothing.
    fn accounts(&self) -> Result<Vec<String>, Refusal>;
}

/// Runs `work` on a thread of its own and waits for it at most `limit`: a store can wait for a
/// password prompt nobody sees.
fn within<T: Send + 'static>(
    limit: Duration,
    waiting: Waiting,
    work: impl FnOnce() -> Result<T, Refusal> + Send + 'static,
) -> Result<T, Refusal> {
    ish_engine::blocking::off_the_worker(move || {
        let (done, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || done.send(work()));
        waiting
            .answer(&result, limit)
            .unwrap_or(Err(Refusal::NoAnswer(limit)))
    })
}

/// Whether the change a thread was started for has begun. It is begun or given up, never both.
const WAITING: u8 = 0;
const BEGUN: u8 = 1;
const GIVEN_UP: u8 = 2;

/// [`within`] for a change of one key, which `turn` names. Changes of a key follow each other,
/// also those of other processes: the thread holds the lock of the file `turn` until the store has
/// answered, also when nobody waits for it any more, and a change that gets no turn in time is
/// never made.
fn in_turn<T: Send + 'static>(
    limit: Duration,
    turn: PathBuf,
    waiting: Waiting,
    work: impl FnOnce() -> Result<T, Refusal> + Send + 'static,
) -> Result<T, Refusal> {
    ish_engine::blocking::off_the_worker(move || {
        let state = Arc::new(AtomicU8::new(WAITING));
        let (done, result) = std::sync::mpsc::channel();
        let theirs = state.clone();
        std::thread::spawn(move || {
            let lock = match lock_file(&turn) {
                Ok(lock) => lock,
                Err(error) => return done.send(Err(Refusal::Refused(error))),
            };
            if theirs
                .compare_exchange(WAITING, BEGUN, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                return Ok(());
            }
            let answer = work();
            drop(lock);
            done.send(answer)
        });
        waiting.answer(&result, limit).unwrap_or_else(|| {
            let not_begun = state
                .compare_exchange(WAITING, GIVEN_UP, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok();
            Err(if not_begun {
                Refusal::Pending
            } else {
                Refusal::NoAnswer(limit)
            })
        })
    })
}

/// The key store of one invocation.
#[derive(Clone, Debug)]
pub struct Credentials {
    /// ish code's folder; `None` when the environment names no home and no folder: no file is
    /// written or read then.
    folder: Option<PathBuf>,
    system: Option<&'static dyn SystemStore>,
    /// How long a change of the system's store is waited for ([`CHANGE_LIMIT`]).
    change_limit: Duration,
    /// How long it is waited for before the person is told ([`NOTICE_AFTER`]), and how.
    notice_after: Duration,
    tell: Tell,
}

impl Credentials {
    /// The store of the environment `env` reads, with `--config-dir`'s folder when given.
    /// `ISH_CREDENTIAL_STORE=file` keeps keys in the file also where the system has a store.
    pub fn of(config_dir: Option<&Path>, env: &dyn Fn(&str) -> Option<String>) -> Self {
        let set = |name: &str| env(name).filter(|value| !value.is_empty());
        let home = set("HOME").is_some() || set("USERPROFILE").is_some();
        let folder = config_dir
            .map(Path::to_path_buf)
            .or_else(|| set("ISH_CONFIG_DIR").map(PathBuf::from))
            .or_else(|| {
                home.then(|| {
                    ish_engine::session::default_store_path_in(&|name| set(name).map(Into::into))
                })
                .and_then(|store| store.parent().map(Path::to_path_buf))
            });
        // the system's store belongs to the user's profile: without one there is none
        let wanted = home && set("ISH_CREDENTIAL_STORE").as_deref() != Some("file");
        Self {
            folder,
            system: wanted.then(system::store).flatten(),
            change_limit: CHANGE_LIMIT,
            notice_after: NOTICE_AFTER,
            tell: Tell::standard_error(),
        }
    }

    /// The file whose lock [`lock`] takes for the changes of `account` in the system's store: it
    /// is named beside the returned path.
    fn turn(&self, account: &str) -> Result<PathBuf, String> {
        let folder = self
            .folder
            .as_ref()
            .ok_or("there is no folder to order changes of keys in: set HOME or --config-dir")?;
        let name: String = account
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .take(120)
            .collect();
        let turn = folder.join(format!("system-{name}"));
        make_folder(&turn)?;
        Ok(turn)
    }

    /// What is said while `system` is slow to answer.
    fn waiting(&self, system: &dyn SystemStore) -> Waiting {
        Waiting {
            store: system.name(),
            after: self.notice_after,
            tell: self.tell.clone(),
        }
    }

    fn file(&self) -> Option<PathBuf> {
        self.folder.as_ref().map(|folder| folder.join(FILE))
    }

    /// The key stored for `provider` at the address of `base_url`, and where it is.
    pub fn read(&self, provider: &str, base_url: &str) -> Result<Option<(Secret, Place)>, String> {
        self.find(provider, base_url, |system, account| {
            Ok(system.read(account)?.map(Secret::new))
        })
    }

    /// Where the key stored for `provider` at the address of `base_url` is. The system's store is
    /// asked for the names of its keys only: it never asks the person for leave to give one.
    pub fn place(&self, provider: &str, base_url: &str) -> Result<Option<Place>, String> {
        let found = self.find(provider, base_url, |system, account| {
            let known = system.accounts()?.iter().any(|name| name == account);
            Ok(known.then(Secret::default))
        })?;
        Ok(found.map(|(_, place)| place))
    }

    fn find(
        &self,
        provider: &str,
        base_url: &str,
        ask: fn(&dyn SystemStore, &str) -> Result<Option<Secret>, Refusal>,
    ) -> Result<Option<(Secret, Place)>, String> {
        let Some(account) = account(provider, base_url) else {
            return Ok(None);
        };
        let mut refused = None;
        let mut found = None;
        if let Some(system) = self.system {
            let asked = account.clone();
            match within(READ_LIMIT, self.waiting(system), move || {
                ask(system, &asked)
            }) {
                Ok(key) => found = key.map(|key| (key, Place::System(system.name()))),
                Err(error) => {
                    refused = Some(format!("the {} could not be read: {error}", system.name()));
                }
            }
        }
        if found.is_none() {
            if let Some(path) = self.file() {
                found = read_file(&path, Others::None)?
                    .remove(&account)
                    .map(|key| (Secret::new(key), Place::File(path)));
            }
        }
        match (found, refused) {
            (Some((key, place)), _) => {
                if !key.is_empty() {
                    ish_caps::shell::withhold_provider_key(&key);
                }
                Ok(Some((key, place)))
            }
            (None, Some(error)) => Err(error),
            (None, None) => Ok(None),
        }
    }

    /// Stores `key` for `provider` at the address of `base_url`, in place of the one stored
    /// before. A system store that refuses is an error, not a reason to use the file: the person
    /// chooses that. The second value is a warning.
    pub fn store(
        &self,
        provider: &str,
        base_url: &str,
        key: &str,
    ) -> Result<(Place, Option<String>), String> {
        let key = key.trim();
        if key.is_empty() {
            return Err("the key is empty".into());
        }
        if key.len() > LONGEST_KEY || key.chars().any(char::is_control) {
            return Err(
                "that is not an API key: it is too long or holds control characters".into(),
            );
        }
        let account = account(provider, base_url)
            .ok_or("the endpoint (--base-url) is not a URL with a host: a key is stored for one")?;
        ish_caps::shell::withhold_provider_key(key);
        if let Some(system) = self.system {
            let (asked, given) = (account.clone(), Secret::new(key.to_string()));
            let turn = self.turn(&account)?;
            match in_turn(self.change_limit, turn, self.waiting(system), move || {
                system.write(&asked, &given)
            }) {
                Ok(()) => {
                    // an older key of the file must not come back after a logout
                    let warning = self.drop_from_file(&account).err();
                    return Ok((Place::System(system.name()), warning));
                }
                Err(error @ Refusal::NoAnswer(_)) => {
                    return Err(format!(
                        "the key may still be stored: the {} was asked, but {error}. Look with \
                         `ish code status`",
                        system.name()
                    ));
                }
                Err(error @ Refusal::Pending) => {
                    return Err(format!("the key was not stored: {error}"));
                }
                Err(error) => {
                    return Err(format!(
                        "the key was not stored: the {} refused it: {error}. Unlock it and try \
                         again, or set ISH_CREDENTIAL_STORE=file to keep keys in a file",
                        system.name()
                    ));
                }
            }
        }
        let path = self
            .file()
            .ok_or("there is nowhere to store the key: set HOME or --config-dir")?;
        make_folder(&path)?;
        let _lock = lock(&path)?;
        let warning = remove_unfinished(&path).err();
        let mut keys = read_file(&path, Others::Read)?;
        keys.insert(account, key.to_string());
        write_file(&path, &keys)?;
        Ok((Place::File(path), warning))
    }

    /// Removes the key of `provider` at the address of `base_url` from everywhere it is stored;
    /// where it was.
    pub fn remove(&self, provider: &str, base_url: &str) -> Result<Vec<Place>, String> {
        let Some(account) = account(provider, base_url) else {
            return Ok(Vec::new());
        };
        let mut removed = Vec::new();
        let mut refused = None;
        if let Some(system) = self.system {
            let asked = account.clone();
            let turn = self.turn(&account)?;
            match in_turn(self.change_limit, turn, self.waiting(system), move || {
                system.remove(&asked)
            }) {
                Ok(true) => removed.push(Place::System(system.name())),
                Ok(false) => {}
                Err(error @ (Refusal::NoAnswer(_) | Refusal::Pending)) => {
                    refused = Some(format!(
                        "the {} may still hold the key: {error}. Look with `ish code status`",
                        system.name()
                    ));
                }
                Err(error) => {
                    refused = Some(format!(
                        "the {} did not remove the key: {error}",
                        system.name()
                    ));
                }
            }
        }
        // also when the system's store refused: one key less is stored
        match self.drop_from_file(&account) {
            Ok(true) => removed.extend(self.file().map(Place::File)),
            Ok(false) => {}
            Err(error) => {
                return Err(match (removed.first(), refused) {
                    (Some(place), _) => format!("the key was removed from {place}, but {error}"),
                    (None, Some(refused)) => format!("{refused}; and {error}"),
                    (None, None) => error,
                });
            }
        }
        match refused {
            Some(error) => Err(error),
            None => Ok(removed),
        }
    }

    fn drop_from_file(&self, account: &str) -> Result<bool, String> {
        self.drop_from_file_after(account, remove_unfinished)
    }

    /// [`Self::drop_from_file`] with the removal of the leftovers as a parameter, which a test makes fail.
    fn drop_from_file_after(
        &self,
        account: &str,
        remove_leftovers: impl FnOnce(&Path) -> Result<(), String>,
    ) -> Result<bool, String> {
        let Some(path) = self.file() else {
            return Ok(false);
        };
        if std::fs::symlink_metadata(&path)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
            && unfinished(&path)?.is_empty()
        {
            return Ok(false);
        }
        let _lock = lock(&path)?;
        // A leftover that cannot be removed (a scanner may still hold it) does not keep the key in the file: it
        // is reported once the key is out.
        let left = remove_leftovers(&path);
        let mut keys = read_file(&path, Others::Read)?;
        if keys.remove(account).is_none() {
            return left.map(|()| false);
        }
        if keys.is_empty() {
            std::fs::remove_file(&path)
                .map_err(|error| format!("could not remove {}: {error}", path.display()))?;
        } else {
            write_file(&path, &keys)?;
        }
        left.map(|()| true)
    }

    /// The providers and addresses the key file holds a key for, with the file. Never a key: a
    /// name that is no provider and address, as in a file someone edited, is left out.
    pub fn in_file(&self) -> Result<Option<(PathBuf, Vec<String>)>, String> {
        let Some(path) = self.file() else {
            return Ok(None);
        };
        let accounts: Vec<String> = read_file(&path, Others::None)?
            .keys()
            .filter_map(|name| readable(name))
            .collect();
        Ok((!accounts.is_empty()).then_some((path, accounts)))
    }

    /// The providers and addresses the system's store holds a key for, with its name. Never a key.
    pub fn in_system(&self) -> Result<Option<(&'static str, Vec<String>)>, String> {
        let Some(system) = self.system else {
            return Ok(None);
        };
        let mut accounts: Vec<String> =
            within(READ_LIMIT, self.waiting(system), move || system.accounts())
                .map_err(|error| format!("the {} could not be asked: {error}", system.name()))?
                .iter()
                .filter_map(|name| readable(name))
                .collect();
        accounts.sort();
        Ok((!accounts.is_empty()).then_some((system.name(), accounts)))
    }
}

/// Makes the folder of the key file at `path`, 0700, when it is not there; the mode of one that
/// is there is left as it is.
fn make_folder(path: &Path) -> Result<(), String> {
    let folder = path.parent().ok_or("the key file has no folder")?;
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(folder)
        .map_err(|error| format!("could not make the folder {}: {error}", folder.display()))
}

/// Held while the key file at `path` is read, changed and replaced: two logins or logouts at once
/// change it one after the other. The system gives the lock back when the process ends.
fn lock(path: &Path) -> Result<std::fs::File, String> {
    lock_file(&path.with_file_name(LOCK))
}

fn lock_file(path: &Path) -> Result<std::fs::File, String> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    options
        .open(path)
        .and_then(|file| file.lock().map(|()| file))
        .map_err(|error| format!("could not lock {}: {error}", path.display()))
}

/// What other users may be able to do with a key file that is still used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Others {
    /// Nothing: its keys are about to be sent.
    None,
    /// Read it: a login writes it anew, for its owner only. A file others can write may hold
    /// keys that are not this user's.
    Read,
}

/// Why a key file of the user `owner` with the permissions `mode` is not used by the user `me`.
#[cfg(unix)]
fn unsafe_file(owner: u32, mode: u32, me: u32, others: Others) -> Option<String> {
    if owner != me {
        return Some("belongs to another user".into());
    }
    let mode = mode & 0o777;
    let forbidden = match others {
        Others::None => 0o077,
        Others::Read => 0o022,
    };
    (mode & forbidden != 0).then(|| {
        format!("can be used by others (mode {mode:o}): look at it, then run `chmod 600` on it")
    })
}

/// The keys of the file, none when there is no file. A file that is not this user's, or that
/// other users can do more with than `others`, is refused.
fn read_file(path: &Path, others: Others) -> Result<BTreeMap<String, String>, String> {
    let shown = path.display();
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // never through a link, and never waiting on a pipe put in its place
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(format!("could not open the key file {shown}: {error}")),
    };
    let found = file
        .metadata()
        .map_err(|error| format!("could not look at the key file {shown}: {error}"))?;
    if !found.is_file() {
        return Err(format!("the key file {shown} is not a file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no preconditions.
        let me = unsafe { libc::geteuid() };
        if let Some(why) = unsafe_file(found.uid(), found.mode(), me, others) {
            return Err(format!("the key file {shown} is not used: it {why}"));
        }
    }
    #[cfg(not(unix))]
    let _ = others;
    let mut text = String::new();
    file.read_to_string(&mut text)
        .map_err(|error| format!("could not read the key file {shown}: {error}"))?;
    // the parser's own message can quote the text, which holds keys
    serde_json::from_str(&text).map_err(|_| {
        format!("the key file {shown} is not valid: remove it and run `ish code login` again")
    })
}

/// What a process killed while it wrote the key file at `path` left beside it: files of exactly the
/// name [`write_file`] gives. Each holds every key.
fn unfinished(path: &Path) -> Result<Vec<PathBuf>, String> {
    let number = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    let ours = |name: &std::ffi::OsStr| {
        name.to_str()
            .and_then(|name| {
                name.strip_prefix('.')?
                    .strip_prefix(FILE)?
                    .strip_prefix('.')
            })
            .and_then(|rest| rest.split_once('-'))
            .is_some_and(|(pid, nanos)| number(pid) && number(nanos))
    };
    let folder = path.parent().ok_or("the key file has no folder")?;
    let entries = match std::fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(format!(
                "could not look for unfinished key files in {}: {error}",
                folder.display()
            ))
        }
    };
    Ok(entries
        .flatten()
        .filter(|entry| ours(&entry.file_name()) && entry.file_type().is_ok_and(|t| t.is_file()))
        .map(|entry| entry.path())
        .collect())
}

/// Removes them. The lock of the key file is held: no process is writing one.
fn remove_unfinished(path: &Path) -> Result<(), String> {
    for left in unfinished(path)? {
        std::fs::remove_file(&left).map_err(|error| {
            format!(
                "could not remove {}, which holds keys: {error}",
                left.display()
            )
        })?;
    }
    Ok(())
}

/// Writes the file whole, for its owner only: beside it, then renamed over it.
fn write_file(path: &Path, keys: &BTreeMap<String, String>) -> Result<(), String> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let beside = path.with_file_name(format!(".{FILE}.{}-{nanos}", std::process::id()));
    let written = (|| {
        let mut file = new_private_file(&beside)?;
        file.write_all(serde_json::to_string(keys)?.as_bytes())?;
        file.sync_all()?;
        drop(file);
        ish_data_plane::paths::replace_file(&beside, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&beside);
    }
    written.map_err(|error| format!("could not write the key file {}: {error}", path.display()))
}

/// A new file at `path` that only this user can use.
#[cfg(unix)]
fn new_private_file(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(any(unix, windows)))]
fn new_private_file(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::File::create_new(path)
}

/// A new file at `path` whose access list names this user alone and takes nothing from the
/// folder. A rename keeps the list.
#[cfg(windows)]
fn new_private_file(path: &Path) -> std::io::Result<std::fs::File> {
    use std::io::Error;
    use std::os::windows::ffi::OsStrExt as _;
    use std::os::windows::io::FromRawHandle as _;
    use windows_sys::Win32::Foundation::{
        CloseHandle, LocalFree, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{
        GetTokenInformation, TokenUser, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY,
        TOKEN_USER,
    };
    use windows_sys::Win32::Storage::FileSystem::{CreateFileW, CREATE_NEW, FILE_ATTRIBUTE_NORMAL};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    // TOKEN_USER and the SID after it, aligned as the structure needs
    let mut user = [0_u64; 32];
    // SAFETY: every pointer handed over is valid for the call it is handed to, `user` has the
    // size given with it, and what the calls allocate or open is freed or closed once, here.
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(Error::last_os_error());
        }
        let mut size = 0;
        let found = GetTokenInformation(
            token,
            TokenUser,
            user.as_mut_ptr().cast(),
            std::mem::size_of_val(&user) as u32,
            &mut size,
        );
        let failed = Error::last_os_error();
        CloseHandle(token);
        if found == 0 {
            return Err(failed);
        }
        let mut text: *mut u16 = std::ptr::null_mut();
        let sid = (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        if ConvertSidToStringSidW(sid, &mut text) == 0 {
            return Err(Error::last_os_error());
        }
        let length = (0..).take_while(|at| *text.add(*at) != 0).count();
        let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, length));
        LocalFree(text.cast());
        // protected (nothing inherited), full access for this user, no other entry
        let list: Vec<u16> = format!("D:P(A;;FA;;;{sid})")
            .encode_utf16()
            .chain([0])
            .collect();
        let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            list.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            std::ptr::null_mut(),
        ) == 0
        {
            return Err(Error::last_os_error());
        }
        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        let file = CreateFileW(
            path.as_ptr(),
            GENERIC_WRITE,
            0,
            &attributes,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        );
        let failed = Error::last_os_error();
        LocalFree(descriptor);
        if file == INVALID_HANDLE_VALUE {
            return Err(failed);
        }
        Ok(std::fs::File::from_raw_handle(file))
    }
}

#[cfg(target_os = "macos")]
mod system {
    use super::{Refusal, SystemStore};
    use security_framework::item::{ItemClass, ItemSearchOptions, Limit};
    use security_framework::os::macos::keychain::SecKeychain;
    use security_framework::passwords;
    use std::sync::{PoisonError, RwLock};

    const SERVICE: &str = "ish code";
    /// `errSecItemNotFound`.
    const NOT_FOUND: i32 = -25300;

    fn refused(error: security_framework::base::Error) -> Refusal {
        Refusal::Refused(error.to_string())
    }

    /// Whether the Keychain may ask the person is one setting of the whole process: written while it
    /// is off, read while a key is asked for.
    static PROMPTS: RwLock<()> = RwLock::new(());

    #[derive(Debug)]
    struct Keychain;

    pub(super) fn store() -> Option<&'static dyn SystemStore> {
        Some(&Keychain)
    }

    impl SystemStore for Keychain {
        fn name(&self) -> &'static str {
            "macOS Keychain"
        }

        fn read(&self, account: &str) -> Result<Option<String>, Refusal> {
            let _asks = PROMPTS.read().unwrap_or_else(PoisonError::into_inner);
            match passwords::get_generic_password(SERVICE, account) {
                Ok(bytes) => String::from_utf8(bytes)
                    .map(Some)
                    .map_err(|_| Refusal::Refused("the stored key is not text".into())),
                Err(error) if error.code() == NOT_FOUND => Ok(None),
                Err(error) => Err(refused(error)),
            }
        }

        fn write(&self, account: &str, key: &str) -> Result<(), Refusal> {
            let _asks = PROMPTS.read().unwrap_or_else(PoisonError::into_inner);
            passwords::set_generic_password(SERVICE, account, key.as_bytes()).map_err(refused)
        }

        fn remove(&self, account: &str) -> Result<bool, Refusal> {
            let _asks = PROMPTS.read().unwrap_or_else(PoisonError::into_inner);
            match passwords::delete_generic_password(SERVICE, account) {
                Ok(()) => Ok(true),
                Err(error) if error.code() == NOT_FOUND => Ok(false),
                Err(error) => Err(refused(error)),
            }
        }

        /// Attributes only, which the Keychain gives without leave. With its prompts off it fails
        /// where it would ask.
        fn accounts(&self) -> Result<Vec<String>, Refusal> {
            let _alone = PROMPTS.write().unwrap_or_else(PoisonError::into_inner);
            let _silent = SecKeychain::disable_user_interaction().map_err(refused)?;
            let found = ItemSearchOptions::new()
                .class(ItemClass::generic_password())
                .service(SERVICE)
                .load_attributes(true)
                .limit(Limit::All)
                .search();
            match found {
                // `kSecAttrAccount` is "acct"
                Ok(items) => Ok(items
                    .iter()
                    .filter_map(|item| item.simplify_dict()?.remove("acct"))
                    .collect()),
                Err(error) if error.code() == NOT_FOUND => Ok(Vec::new()),
                Err(error) => Err(refused(error)),
            }
        }
    }
}

#[cfg(windows)]
mod system {
    use super::{Refusal, SystemStore};
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_NOT_FOUND, FILETIME};
    use windows_sys::Win32::Security::Credentials::{
        CredDeleteW, CredEnumerateW, CredFree, CredReadW, CredWriteW, CREDENTIALW,
        CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC,
    };

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    const PREFIX: &str = "ish code/";

    fn target(account: &str) -> Vec<u16> {
        wide(&format!("{PREFIX}{account}"))
    }

    fn last_error() -> Refusal {
        Refusal::Refused(std::io::Error::last_os_error().to_string())
    }

    /// Overwrites the key in a credential Windows allocated: freed memory keeps its bytes.
    ///
    /// # Safety
    /// `credential` points to a credential whose blob has `CredentialBlobSize` writable bytes.
    pub(super) unsafe fn wipe(credential: *mut CREDENTIALW) {
        let credential = &mut *credential;
        for at in 0..credential.CredentialBlobSize as usize {
            // Volatile: nothing reads the bytes again, so a plain write could be left out.
            credential.CredentialBlob.add(at).write_volatile(0);
        }
    }

    #[derive(Debug)]
    struct CredentialManager;

    pub(super) fn store() -> Option<&'static dyn SystemStore> {
        Some(&CredentialManager)
    }

    impl SystemStore for CredentialManager {
        fn name(&self) -> &'static str {
            "Windows Credential Manager"
        }

        fn read(&self, account: &str) -> Result<Option<String>, Refusal> {
            let name = target(account);
            let mut found: *mut CREDENTIALW = std::ptr::null_mut();
            // SAFETY: `name` is NUL-terminated and `found` receives an allocation freed below.
            if unsafe { CredReadW(name.as_ptr(), CRED_TYPE_GENERIC, 0, &mut found) } == 0 {
                // SAFETY: reads the calling thread's error code.
                return match unsafe { GetLastError() } {
                    ERROR_NOT_FOUND => Ok(None),
                    _ => Err(last_error()),
                };
            }
            // SAFETY: CredReadW succeeded: `found` points to a credential whose blob has
            // `CredentialBlobSize` bytes.
            let bytes = unsafe {
                let credential = &*found;
                let bytes = if credential.CredentialBlobSize == 0 {
                    Vec::new()
                } else {
                    std::slice::from_raw_parts(
                        credential.CredentialBlob,
                        credential.CredentialBlobSize as usize,
                    )
                    .to_vec()
                };
                wipe(found);
                CredFree(found.cast());
                bytes
            };
            String::from_utf8(bytes)
                .map(Some)
                .map_err(|_| Refusal::Refused("the stored key is not text".into()))
        }

        fn write(&self, account: &str, key: &str) -> Result<(), Refusal> {
            let mut name = target(account);
            let mut user = wide(account);
            let mut blob = key.as_bytes().to_vec();
            let credential = CREDENTIALW {
                Flags: 0,
                Type: CRED_TYPE_GENERIC,
                TargetName: name.as_mut_ptr(),
                Comment: std::ptr::null_mut(),
                LastWritten: FILETIME {
                    dwLowDateTime: 0,
                    dwHighDateTime: 0,
                },
                CredentialBlobSize: blob.len() as u32,
                CredentialBlob: blob.as_mut_ptr(),
                Persist: CRED_PERSIST_LOCAL_MACHINE,
                AttributeCount: 0,
                Attributes: std::ptr::null_mut(),
                TargetAlias: std::ptr::null_mut(),
                UserName: user.as_mut_ptr(),
            };
            // SAFETY: every pointer of `credential` lives until the call returns.
            if unsafe { CredWriteW(&credential, 0) } == 0 {
                return Err(last_error());
            }
            Ok(())
        }

        fn remove(&self, account: &str) -> Result<bool, Refusal> {
            let name = target(account);
            // SAFETY: `name` is NUL-terminated.
            if unsafe { CredDeleteW(name.as_ptr(), CRED_TYPE_GENERIC, 0) } == 0 {
                // SAFETY: reads the calling thread's error code.
                return match unsafe { GetLastError() } {
                    ERROR_NOT_FOUND => Ok(false),
                    _ => Err(last_error()),
                };
            }
            Ok(true)
        }

        fn accounts(&self) -> Result<Vec<String>, Refusal> {
            let filter = target("*");
            let mut count = 0;
            let mut found: *mut *mut CREDENTIALW = std::ptr::null_mut();
            // SAFETY: `filter` is NUL-terminated; `found` receives an allocation freed below.
            if unsafe { CredEnumerateW(filter.as_ptr(), 0, &mut count, &mut found) } == 0 {
                // SAFETY: reads the calling thread's error code.
                return match unsafe { GetLastError() } {
                    ERROR_NOT_FOUND => Ok(Vec::new()),
                    _ => Err(last_error()),
                };
            }
            // SAFETY: CredEnumerateW succeeded: `found` points to `count` pointers to credentials,
            // whose names are NUL-terminated.
            let names: Vec<String> = unsafe {
                let credentials = std::slice::from_raw_parts(found, count as usize);
                let names = credentials
                    .iter()
                    .map(|credential| {
                        let name = (**credential).TargetName;
                        let length = (0..).take_while(|at| *name.add(*at) != 0).count();
                        String::from_utf16_lossy(std::slice::from_raw_parts(name, length))
                    })
                    .collect();
                // Windows gives the keys with the names.
                credentials.iter().for_each(|credential| wipe(*credential));
                CredFree(found.cast());
                names
            };
            Ok(names
                .iter()
                .filter_map(|name| Some(name.strip_prefix(PREFIX)?.to_string()))
                .collect())
        }
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
mod system {
    pub(super) fn store() -> Option<&'static dyn super::SystemStore> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    const KEY: &str = "unit-test-key-0000000000000000";
    const OPENAI: &str = "https://api.openai.com/v1";
    const ANTHROPIC: &str = "https://api.anthropic.com/v1";

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let folder =
                std::env::temp_dir().join(format!("ish-code-key-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&folder);
            Self(folder)
        }
        fn store(&self) -> Credentials {
            Credentials {
                folder: Some(self.0.clone()),
                system: None,
                change_limit: CHANGE_LIMIT,
                notice_after: NOTICE_AFTER,
                tell: Tell::standard_error(),
            }
        }
        fn with(&self, system: &'static FakeStore) -> Credentials {
            Credentials {
                folder: Some(self.0.clone()),
                system: Some(system),
                change_limit: CHANGE_LIMIT,
                notice_after: NOTICE_AFTER,
                tell: Tell::standard_error(),
            }
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A system store that can refuse everything.
    #[derive(Debug, Default)]
    struct FakeStore {
        keys: Mutex<BTreeMap<String, String>>,
        refusal: Mutex<Option<Refusal>>,
        /// What the next write waits for, as for a prompt the person has not answered.
        held: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        /// How often it was asked for a key.
        reads: std::sync::atomic::AtomicUsize,
    }

    impl FakeStore {
        fn new(refusal: Option<Refusal>) -> &'static Self {
            Box::leak(Box::new(Self {
                refusal: Mutex::new(refusal),
                ..Self::default()
            }))
        }
        fn asked(&self) -> Result<std::sync::MutexGuard<'_, BTreeMap<String, String>>, Refusal> {
            match self.refusal.lock().unwrap().clone() {
                Some(refusal) => Err(refusal),
                None => Ok(self.keys.lock().unwrap()),
            }
        }
    }

    impl SystemStore for FakeStore {
        fn name(&self) -> &'static str {
            "test keyring"
        }
        fn read(&self, account: &str) -> Result<Option<String>, Refusal> {
            self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(self.asked()?.get(account).cloned())
        }
        fn write(&self, account: &str, key: &str) -> Result<(), Refusal> {
            let held = self.held.lock().unwrap().take();
            if let Some(held) = held {
                let _ = held.recv();
            }
            self.asked()?.insert(account.into(), key.into());
            Ok(())
        }
        fn remove(&self, account: &str) -> Result<bool, Refusal> {
            Ok(self.asked()?.remove(account).is_some())
        }
        fn accounts(&self) -> Result<Vec<String>, Refusal> {
            Ok(self.asked()?.keys().cloned().collect())
        }
    }

    fn locked() -> Option<Refusal> {
        Some(Refusal::Refused("it is locked".into()))
    }

    #[test]
    fn keys_are_kept_by_provider_and_removed_one_at_a_time() {
        let folder = Folder::new("providers");
        let store = folder.store();
        store.store("openai_responses", OPENAI, KEY).unwrap();
        let other = "another-test-key-111111111111";
        store.store("anthropic", ANTHROPIC, other).unwrap();
        // the two OpenAI APIs share a key
        let (key, place) = store.read("openai_chat", OPENAI).unwrap().unwrap();
        assert_eq!(&*key, KEY);
        assert_eq!(place, Place::File(folder.0.join(FILE)));
        assert!(!format!("{key:?}").contains(KEY));
        assert!(store
            .read("gemini", "https://generativelanguage.googleapis.com/v1beta")
            .unwrap()
            .is_none());
        assert_eq!(store.remove("openai_chat", OPENAI).unwrap().len(), 1);
        assert!(store.read("openai_chat", OPENAI).unwrap().is_none());
        assert!(store.read("anthropic", ANTHROPIC).unwrap().is_some());
        store.remove("anthropic", ANTHROPIC).unwrap();
        assert!(!folder.0.join(FILE).exists());
        assert!(store.remove("anthropic", ANTHROPIC).unwrap().is_empty());
        // nothing is left but the empty lock file
        let left: Vec<_> = std::fs::read_dir(&folder.0)
            .unwrap()
            .map(|entry| entry.unwrap())
            .collect();
        assert_eq!(left.len(), 1, "{left:?}");
        assert_eq!(left[0].file_name(), LOCK);
        assert_eq!(left[0].metadata().unwrap().len(), 0);
    }

    #[test]
    fn a_key_is_given_for_the_address_it_was_stored_for_only() {
        let folder = Folder::new("address");
        let system = FakeStore::new(None);
        for store in [folder.store(), folder.with(system)] {
            store.store("openai_chat", OPENAI, KEY).unwrap();
            for elsewhere in [
                "https://api.openai.com.example.org/v1",
                "https://api.openai.com:8443/v1",
                "https://api.openai.com@example.org/v1",
                "http://api.openai.com/v1",
                "http://127.0.0.1:1234/v1",
                "not a url",
            ] {
                assert!(
                    store.read("openai_chat", elsewhere).unwrap().is_none(),
                    "{elsewhere}"
                );
            }
            // nor for another provider's API at the same address
            assert!(store.read("anthropic", OPENAI).unwrap().is_none());
            // the path, the case of the host and the default port change no address
            for same in ["https://API.openai.com/other", "https://api.openai.com:443"] {
                assert!(store.read("openai_chat", same).unwrap().is_some(), "{same}");
            }
        }
        // a user name and password of the URL are not in the name the key is stored under
        folder
            .store()
            .store("openai_chat", "https://user:hidden@gateway.test/v1", KEY)
            .unwrap();
        let text = std::fs::read_to_string(folder.0.join(FILE)).unwrap();
        assert!(text.contains("https://gateway.test"), "{text}");
        assert!(!text.contains("hidden"), "{text}");
    }

    #[test]
    fn a_login_that_timed_out_cannot_bring_the_key_back_after_a_logout() {
        let folder = Folder::new("pending");
        let system = FakeStore::new(None);
        let (answer, held) = std::sync::mpsc::channel();
        *system.held.lock().unwrap() = Some(held);
        let mut store = folder.with(system);
        store.change_limit = Duration::from_millis(200);
        let error = store.store("openai_chat", OPENAI, KEY).unwrap_err();
        assert!(error.contains("may still be stored"), "{error}");
        // the store has not answered: a logout cannot say that the key is gone
        let error = store.remove("openai_chat", OPENAI).unwrap_err();
        assert!(error.contains("still waiting"), "{error}");
        // nor a second login that it is stored
        let error = store.store("openai_chat", OPENAI, KEY).unwrap_err();
        assert!(error.contains("still waiting"), "{error}");
        // another account does not wait for this one
        store.store("anthropic", ANTHROPIC, KEY).unwrap();
        answer.send(()).unwrap();
        // once the prompt is answered the logout comes after the write
        store.change_limit = Duration::from_secs(20);
        assert_eq!(store.remove("openai_chat", OPENAI).unwrap().len(), 1);
        assert!(store.read("openai_chat", OPENAI).unwrap().is_none());
    }

    #[test]
    fn the_system_store_comes_first_and_leaves_no_copy_in_the_file() {
        let folder = Folder::new("system");
        let system = FakeStore::new(None);
        folder
            .store()
            .store("openai_chat", OPENAI, "older-key-000000000000")
            .unwrap();
        let store = folder.with(system);
        let (place, warning) = store.store("openai_chat", OPENAI, KEY).unwrap();
        assert_eq!(
            (place, warning),
            (Place::System("test keyring"), None::<String>)
        );
        assert!(!folder.0.join(FILE).exists());
        assert_eq!(store.read("openai_chat", OPENAI).unwrap().unwrap().0, KEY);
        assert_eq!(store.remove("openai_chat", OPENAI).unwrap().len(), 1);
        assert!(store.read("openai_chat", OPENAI).unwrap().is_none());
    }

    #[test]
    fn a_locked_system_store_is_an_error_and_no_reason_to_write_a_file() {
        let folder = Folder::new("locked");
        let system = FakeStore::new(None);
        let store = folder.with(system);
        store.store("openai_chat", OPENAI, KEY).unwrap();
        *system.refusal.lock().unwrap() = locked();
        let read = store.read("openai_chat", OPENAI).unwrap_err();
        let write = store
            .store("openai_chat", OPENAI, "newer-key-000000000000")
            .unwrap_err();
        let removed = store.remove("openai_chat", OPENAI).unwrap_err();
        for error in [&read, &write, &removed] {
            assert!(error.contains("test keyring"), "{error}");
            assert!(error.contains("it is locked"), "{error}");
            assert!(!error.contains("-key-0000"), "{error}");
        }
        assert!(write.contains("not stored"), "{write}");
        assert!(!folder.0.join(FILE).exists());
        // unlocked again, nothing was changed
        *system.refusal.lock().unwrap() = None;
        assert_eq!(store.read("openai_chat", OPENAI).unwrap().unwrap().0, KEY);
    }

    #[test]
    fn logins_and_logouts_at_once_lose_no_key() {
        let folder = Folder::new("at-once");
        let gone = "https://gone.test/v1";
        folder.store().store("openai_chat", gone, KEY).unwrap();
        let at = |n: usize, round: usize| format!("https://host-{n}-{round}.test/v1");
        std::thread::scope(|scope| {
            for n in 0..8 {
                let (store, at) = (folder.store(), &at);
                scope.spawn(move || {
                    for round in 0..5 {
                        store.store("openai_chat", &at(n, round), KEY).unwrap();
                        store.remove("openai_chat", gone).unwrap();
                    }
                });
            }
        });
        let (_, kept) = folder.store().in_file().unwrap().unwrap();
        assert_eq!(kept.len(), 40, "{kept:?}");
    }

    #[test]
    fn a_store_that_does_not_answer_in_time_may_still_have_done_it() {
        let folder = Folder::new("late");
        let system = FakeStore::new(Some(Refusal::NoAnswer(Duration::from_secs(120))));
        let store = folder.with(system);
        let written = store.store("openai_chat", OPENAI, KEY).unwrap_err();
        assert!(written.contains("may still be stored"), "{written}");
        assert!(!written.contains("not stored"), "{written}");
        let removed = store.remove("openai_chat", OPENAI).unwrap_err();
        assert!(removed.contains("may still hold the key"), "{removed}");
        for error in [written, removed] {
            assert!(error.contains("within 120 s"), "{error}");
            assert!(error.contains("`ish code status`"), "{error}");
        }
    }

    #[test]
    fn a_refused_file_does_not_hide_that_the_systems_key_was_removed() {
        let folder = Folder::new("half");
        let store = folder.with(FakeStore::new(None));
        store.store("openai_chat", OPENAI, KEY).unwrap();
        std::fs::create_dir_all(&folder.0).unwrap();
        std::fs::write(folder.0.join(FILE), "not a key file").unwrap();
        // whatever the umask is, only the contents are wrong with the file
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let own = std::fs::Permissions::from_mode(0o600);
            std::fs::set_permissions(folder.0.join(FILE), own).unwrap();
        }
        let error = store.remove("openai_chat", OPENAI).unwrap_err();
        assert!(error.contains("removed from the test keyring"), "{error}");
        assert!(error.contains("is not valid"), "{error}");
    }

    #[test]
    fn only_http_and_https_addresses_have_a_key() {
        let folder = Folder::new("schemes");
        for other in [
            "ftp://api.openai.com/v1",
            "ws://api.openai.com",
            "file://x/y",
        ] {
            assert_eq!(address(other), None);
            assert!(folder.store().store("openai_chat", other, KEY).is_err());
        }
        assert!(address("http://127.0.0.1:1234/v1").is_some());
    }

    /// A key someone wrote where the name belongs is not listed.
    #[test]
    fn the_list_of_the_files_accounts_holds_no_key() {
        let folder = Folder::new("list");
        let store = folder.store();
        assert_eq!(store.in_file().unwrap(), None);
        store.store("openai_chat", OPENAI, KEY).unwrap();
        store.store("anthropic", ANTHROPIC, KEY).unwrap();
        let path = folder.0.join(FILE);
        let mut keys = read_file(&path, Others::None).unwrap();
        for wrong in [
            KEY.to_string(),
            format!("openai {KEY}"),
            format!("{KEY} {OPENAI}"),
        ] {
            keys.insert(wrong, "x".into());
        }
        write_file(&path, &keys).unwrap();
        let (_, accounts) = store.in_file().unwrap().unwrap();
        assert_eq!(
            accounts,
            [
                "anthropic at https://api.anthropic.com",
                "openai at https://api.openai.com"
            ]
        );
    }

    /// In a folder every user may use, the file is this user's alone.
    #[cfg(windows)]
    #[test]
    fn the_file_has_an_access_list_with_its_owner_only() {
        let folder = Folder::new("access");
        std::fs::create_dir_all(&folder.0).unwrap();
        let icacls = |path: &Path, args: &[&str]| {
            let out = std::process::Command::new("icacls")
                .arg(path)
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        // every user, for what is made in the folder too
        icacls(&folder.0, &["/grant", "*S-1-1-0:(OI)(CI)F"]);
        let store = folder.store();
        store.store("openai_chat", OPENAI, KEY).unwrap();
        let shown = icacls(&folder.0.join(FILE), &[]);
        assert_eq!(shown.matches(":(").count(), 1, "{shown}");
        assert!(shown.contains(":(F)"), "{shown}");
        assert_eq!(store.read("openai_chat", OPENAI).unwrap().unwrap().0, KEY);
        store.store("anthropic", ANTHROPIC, KEY).unwrap();
        assert!(store.read("openai_chat", OPENAI).unwrap().is_some());
    }

    fn collected() -> (Tell, Arc<Mutex<Vec<String>>>) {
        let told = Arc::new(Mutex::new(Vec::new()));
        let lines = told.clone();
        let tell = Tell(Arc::new(move |line: &str| {
            lines.lock().unwrap().push(line.to_string())
        }));
        (tell, told)
    }

    #[test]
    fn a_store_that_answers_late_is_said_to_be_waited_for_once() {
        let folder = Folder::new("late");
        let system = FakeStore::new(None);
        let (answer, held) = std::sync::mpsc::channel();
        *system.held.lock().unwrap() = Some(held);
        let told = Arc::new(Mutex::new(Vec::new()));
        let lines = told.clone();
        let answer = Mutex::new(answer);
        let mut store = folder.with(system);
        store.notice_after = Duration::from_millis(20);
        // the store answers only after the line was said
        store.tell = Tell(Arc::new(move |line: &str| {
            lines.lock().unwrap().push(line.to_string());
            let _ = answer.lock().unwrap().send(());
        }));
        store.store("openai_chat", OPENAI, KEY).unwrap();
        assert_eq!(
            *told.lock().unwrap(),
            [
                "Waiting for the test keyring (up to 120 s). If it asks for a password where you \
              cannot see it, stop with Ctrl-C and use `ISH_CREDENTIAL_STORE=file` or the \
              provider's key variable."
            ]
        );
        // a store that answers at once is not spoken of
        let (tell, told) = collected();
        store.tell = tell;
        store.notice_after = Duration::from_secs(20);
        store.store("anthropic", ANTHROPIC, KEY).unwrap();
        assert!(store.read("anthropic", ANTHROPIC).unwrap().is_some());
        assert!(told.lock().unwrap().is_empty());
    }

    #[test]
    fn a_system_store_that_does_not_answer_is_given_up_on() {
        let (_hold, held) = std::sync::mpsc::channel::<()>();
        let (tell, told) = collected();
        let waiting = Waiting {
            store: "test keyring",
            after: Duration::from_millis(10),
            tell,
        };
        let slow = within(Duration::from_millis(50), waiting, move || {
            let _ = held.recv();
            Ok(())
        });
        assert_eq!(told.lock().unwrap().len(), 1);
        assert_eq!(slow, Err(Refusal::NoAnswer(Duration::from_millis(50))));
    }

    #[test]
    fn an_error_holds_no_key() {
        let folder = Folder::new("errors");
        let store = folder.store();
        store.store("openai_chat", OPENAI, KEY).unwrap();
        std::fs::write(folder.0.join(FILE), format!("{{\"openai\": {KEY}")).unwrap();
        let error = store.read("openai_chat", OPENAI).unwrap_err();
        assert!(!error.contains(KEY), "{error}");
        let error = store
            .store("openai_chat", OPENAI, &format!("{KEY}\n{KEY}"))
            .unwrap_err();
        assert!(!error.contains(KEY), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn the_file_and_a_new_folder_are_the_owners_only_and_a_link_is_not_followed() {
        use std::os::unix::fs::PermissionsExt;
        let folder = Folder::new("modes");
        let store = folder.store();
        store.store("openai_chat", OPENAI, KEY).unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&folder.0), 0o700);
        assert_eq!(mode(&folder.0.join(FILE)), 0o600);
        std::fs::rename(folder.0.join(FILE), folder.0.join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(folder.0.join("elsewhere"), folder.0.join(FILE)).unwrap();
        assert!(store.read("openai_chat", OPENAI).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_file_of_another_user_or_open_to_others_is_not_used() {
        for others in [Others::None, Others::Read] {
            assert_eq!(unsafe_file(1000, 0o100600, 1000, others), None);
            let owner = unsafe_file(1001, 0o100600, 1000, others).unwrap();
            assert!(owner.contains("another user"), "{owner}");
            let written = unsafe_file(1000, 0o100620, 1000, others).unwrap();
            assert!(written.contains("mode 620"), "{written}");
        }
        assert!(unsafe_file(1000, 0o100644, 1000, Others::None).is_some());
        // a login over a file others can read makes it private
        assert_eq!(unsafe_file(1000, 0o100644, 1000, Others::Read), None);
        use std::os::unix::fs::PermissionsExt;
        let folder = Folder::new("open");
        let store = folder.store();
        store.store("openai_chat", OPENAI, KEY).unwrap();
        let file = folder.0.join(FILE);
        let set =
            |mode| std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
        set(0o644);
        assert!(store.read("openai_chat", OPENAI).is_err());
        store.store("anthropic", ANTHROPIC, KEY).unwrap();
        assert!(store.read("openai_chat", OPENAI).unwrap().is_some());
        set(0o666);
        assert!(store.store("anthropic", ANTHROPIC, KEY).is_err());
    }

    #[test]
    fn where_a_key_is_and_which_there_are_is_told_without_asking_for_a_key() {
        let folder = Folder::new("names");
        let system = FakeStore::new(None);
        let store = folder.with(system);
        assert!(store.in_system().unwrap().is_none());
        store.store("openai_chat", OPENAI, KEY).unwrap();
        store
            .store("anthropic", "https://gateway.test/v1", KEY)
            .unwrap();
        // a name ish code does not give is not shown
        system.write("someone else's", KEY).unwrap();
        let there = Place::System("test keyring");
        assert_eq!(
            store.place("openai_responses", OPENAI).unwrap(),
            Some(there.clone())
        );
        assert_eq!(store.place("gemini", OPENAI).unwrap(), None);
        assert_eq!(
            store.in_system().unwrap(),
            Some((
                "test keyring",
                vec![
                    "anthropic at https://gateway.test".to_string(),
                    "openai at https://api.openai.com".to_string()
                ]
            ))
        );
        // what `ish code status` and `ish code settings` say comes from the names too
        assert_eq!(
            crate::login::listed(&store),
            "\nKeys in the test keyring:\n  anthropic at https://gateway.test\n  \
             openai at https://api.openai.com"
        );
        let settings = crate::config::RunSettings::resolve(
            &Default::default(),
            &|_| None,
            Path::new("/"),
            false,
        )
        .unwrap();
        let source = crate::login::stored(&settings, &store).unwrap();
        assert_eq!(
            source.unwrap().to_string(),
            crate::config::KeySource::Stored(there).to_string()
        );
        assert_eq!(system.reads.load(std::sync::atomic::Ordering::SeqCst), 0);
        *system.refusal.lock().unwrap() = locked();
        assert!(store.in_system().unwrap_err().contains("it is locked"));
        assert!(store.place("openai_chat", OPENAI).is_err());
        // a key of the file is found where the system's store refuses
        folder.store().store("openai_chat", OPENAI, KEY).unwrap();
        assert_eq!(
            store.place("openai_chat", OPENAI).unwrap(),
            Some(Place::File(folder.0.join(FILE)))
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_key_windows_gave_is_overwritten() {
        let mut key = KEY.as_bytes().to_vec();
        // SAFETY: every member of the struct may be zero.
        let mut credential: windows_sys::Win32::Security::Credentials::CREDENTIALW =
            unsafe { std::mem::zeroed() };
        credential.CredentialBlob = key.as_mut_ptr();
        credential.CredentialBlobSize = key.len() as u32 - 1;
        // SAFETY: the blob is `key`, which is longer than the size given.
        unsafe { system::wipe(&mut credential) };
        assert!(key[..key.len() - 1].iter().all(|byte| *byte == 0));
        assert_eq!(key.last(), KEY.as_bytes().last());
    }

    #[test]
    fn a_leftover_that_cannot_be_removed_does_not_keep_the_key_in_the_file() {
        let folder = Folder::new("leftover-held");
        let store = folder.store();
        store.store("openai", OPENAI, KEY).unwrap();
        store.store("anthropic", ANTHROPIC, KEY).unwrap();
        let account = account("openai", OPENAI).unwrap();
        let held = |_: &Path| Err("could not remove the leftover".to_string());
        let said = store.drop_from_file_after(&account, held).unwrap_err();
        assert_eq!(said, "could not remove the leftover");
        let (_, left) = store.in_file().unwrap().unwrap();
        assert!(!left.contains(&account) && left.len() == 1, "{left:?}");
        // With no key to take out, the leftover is still reported.
        let said = store.drop_from_file_after(&account, held).unwrap_err();
        assert_eq!(said, "could not remove the leftover");
    }

    #[test]
    fn a_login_or_logout_removes_what_a_killed_one_left() {
        let folder = Folder::new("unfinished");
        let store = folder.store();
        let left = [
            folder.0.join(".credentials.json.41-1700000000000000000"),
            folder.0.join(".credentials.json.7-1"),
        ];
        let others = [
            ".credentials.json.41",
            ".credentials.json.41-",
            ".credentials.json.-17",
            ".credentials.json.41-17.bak",
            ".credentials.json.4a-17",
            ".credentials.json.41-17-3",
            "credentials.json.41-17",
        ];
        let leave = || {
            std::fs::create_dir_all(&folder.0).unwrap();
            for path in &left {
                std::fs::write(
                    path,
                    format!(r#"{{"openai https://api.openai.com":"{KEY}"}}"#),
                )
                .unwrap();
            }
        };
        leave();
        for name in others {
            std::fs::write(folder.0.join(name), "kept").unwrap();
        }
        std::fs::create_dir(folder.0.join(".credentials.json.1-1")).unwrap();
        // a logout with no key file, a login, a login into the system's store, a logout
        let actions: [&dyn Fn(); 4] = [
            &|| assert!(store.remove("openai_chat", OPENAI).unwrap().is_empty()),
            &|| assert_eq!(store.store("anthropic", ANTHROPIC, KEY).unwrap().1, None),
            &|| {
                let system = folder.with(FakeStore::new(None));
                assert_eq!(system.store("openai_chat", OPENAI, KEY).unwrap().1, None);
            },
            &|| assert_eq!(store.remove("anthropic", ANTHROPIC).unwrap().len(), 1),
        ];
        for (at, action) in actions.iter().enumerate() {
            leave();
            action();
            for path in &left {
                assert!(!path.exists(), "action {at} left {}", path.display());
            }
        }
        for name in others {
            assert!(folder.0.join(name).exists(), "{name}");
        }
        assert!(folder.0.join(".credentials.json.1-1").is_dir());
    }

    #[test]
    fn without_a_home_or_a_folder_nothing_is_read() {
        let store = Credentials::of(None, &|_| None);
        assert!(store.read("openai_chat", OPENAI).unwrap().is_none());
        assert!(store.store("openai_chat", OPENAI, KEY).is_err());
    }

    /// A round trip through the system's own store, under an account no `ish code` uses. Run by
    /// name on a desktop session: it writes one item and removes it.
    #[test]
    #[cfg(any(target_os = "macos", windows))]
    #[ignore = "writes to the user's credential store"]
    fn the_system_store_takes_gives_and_removes_a_key() {
        let system = system::store().expect("a credential store");
        let account = format!("test-{} https://example.org", std::process::id());
        let waiting = || Waiting {
            store: system.name(),
            after: NOTICE_AFTER,
            tell: Tell::standard_error(),
        };
        // Each call is waited for as the product waits, and named: one that waits for a prompt
        // nobody sees fails the test and says which it was.
        macro_rules! ask {
            ($what:literal, |$system:ident, $account:ident| $call:expr) => {{
                eprintln!("{}: {}", system.name(), $what);
                let ($system, $account) = (system, account.clone());
                within(READ_LIMIT, waiting(), move || $call)
                    .unwrap_or_else(|refusal| panic!("{}: {refusal}", $what))
            }};
        }
        assert_eq!(ask!("read", |system, account| system.read(&account)), None);
        ask!("write", |system, account| system
            .write(&account, "not-a-real-key-000000000000"));
        ask!("write over it", |system, account| system
            .write(&account, "not-a-real-key-111111111111"));
        // The item is removed before anything is asserted about it.
        eprintln!("{}: read and list", system.name());
        let (asked, listed) = (account.clone(), system);
        let read = within(READ_LIMIT, waiting(), move || listed.read(&asked));
        let names = within(READ_LIMIT, waiting(), move || listed.accounts());
        let removed = ask!("remove", |system, account| system.remove(&account));
        assert_eq!(
            read.unwrap().as_deref(),
            Some("not-a-real-key-111111111111")
        );
        assert!(names.unwrap().contains(&account));
        assert!(removed);
        assert!(!ask!("list", |system, _account| system.accounts()).contains(&account));
        assert_eq!(ask!("read", |system, account| system.read(&account)), None);
        assert!(!ask!("remove again", |system, account| system.remove(&account)));
    }
}
