//! The provider keys `ish code login` stores: in the system's credential store (macOS Keychain,
//! Windows Credential Manager, the Secret Service of a Linux desktop), and where there is none in
//! `credentials.json` in ish code's folder, which only its owner can read.
//!
//! A key is stored for one provider at one address (scheme, host and port), and
//! [`Credentials::read`], the one way a stored key is read, gives it for that address only. Every
//! key that passes through here is withheld from child processes. No error of this module holds a
//! key.

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The file of the keys, in ish code's folder.
const FILE: &str = "credentials.json";

/// The longest key taken: what the Windows Credential Manager holds.
const LONGEST_KEY: usize = 2560;

/// How long a system store may take to give a key. A turn waits for it.
const READ_LIMIT: Duration = Duration::from_secs(30);

/// How long a system store may take to store or remove a key: it may ask the person first.
const CHANGE_LIMIT: Duration = Duration::from_secs(120);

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
/// password and path. `None` for text that is no such URL.
pub fn address(base_url: &str) -> Option<String> {
    let url = url::Url::parse(base_url).ok()?;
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

/// Why a system store did not do what it was asked.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Refusal {
    /// This system, or this login session, has no such store: a Linux one without a
    /// keyring program. macOS and Windows always have theirs.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    NoStore,
    /// It has one, which is locked, refused, or did not answer.
    Refused(String),
}

/// The operating system's credential store.
trait SystemStore: std::fmt::Debug + Send + Sync {
    fn name(&self) -> &'static str;
    fn read(&self, account: &str) -> Result<Option<String>, Refusal>;
    fn write(&self, account: &str, key: &str) -> Result<(), Refusal>;
    fn remove(&self, account: &str) -> Result<bool, Refusal>;
}

/// Runs `work` on a thread of its own and waits for it at most `limit`: a store can wait for a
/// password prompt nobody sees. The caller's runtime goes on with its other tasks meanwhile.
fn within<T: Send + 'static>(
    limit: Duration,
    work: impl FnOnce() -> Result<T, Refusal> + Send + 'static,
) -> Result<T, Refusal> {
    let wait = move || {
        let (done, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || done.send(work()));
        result.recv_timeout(limit).unwrap_or_else(|_| {
            Err(Refusal::Refused(format!(
                "it did not answer within {} s (is it waiting for its password?)",
                limit.as_secs()
            )))
        })
    };
    let runtime = tokio::runtime::Handle::try_current().map(|handle| handle.runtime_flavor());
    if matches!(runtime, Ok(tokio::runtime::RuntimeFlavor::MultiThread)) {
        tokio::task::block_in_place(wait)
    } else {
        wait()
    }
}

/// The key store of one invocation.
#[derive(Clone, Debug)]
pub struct Credentials {
    /// ish code's folder; `None` when the environment names no home and no folder: no file is
    /// written or read then.
    folder: Option<PathBuf>,
    system: Option<&'static dyn SystemStore>,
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
            system: wanted.then(|| system::store(&set)).flatten(),
        }
    }

    fn file(&self) -> Option<PathBuf> {
        self.folder.as_ref().map(|folder| folder.join(FILE))
    }

    /// The key stored for `provider` at the address of `base_url`, and where it is.
    pub fn read(&self, provider: &str, base_url: &str) -> Result<Option<(Secret, Place)>, String> {
        let Some(account) = account(provider, base_url) else {
            return Ok(None);
        };
        let mut refused = None;
        let mut found = None;
        if let Some(system) = self.system {
            let asked = account.clone();
            match within(READ_LIMIT, move || system.read(&asked)) {
                Ok(key) => found = key.map(|key| (Secret::new(key), Place::System(system.name()))),
                Err(Refusal::NoStore) => {}
                Err(Refusal::Refused(error)) => {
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
                ish_caps::shell::withhold_provider_key(&key);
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
            match within(CHANGE_LIMIT, move || system.write(&asked, &given)) {
                Ok(()) => {
                    // an older key of the file must not come back after a logout
                    let warning = self.drop_from_file(&account).err();
                    return Ok((Place::System(system.name()), warning));
                }
                Err(Refusal::NoStore) => {}
                Err(Refusal::Refused(error)) => {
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
        let mut keys = read_file(&path, Others::Read)?;
        keys.insert(account, key.to_string());
        write_file(&path, &keys)?;
        Ok((Place::File(path), None))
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
            match within(CHANGE_LIMIT, move || system.remove(&asked)) {
                Ok(true) => removed.push(Place::System(system.name())),
                Ok(false) | Err(Refusal::NoStore) => {}
                Err(Refusal::Refused(error)) => {
                    refused = Some(format!(
                        "the {} did not remove the key: {error}",
                        system.name()
                    ));
                }
            }
        }
        // also when the system's store refused: one key less is stored
        if self.drop_from_file(&account)? {
            removed.extend(self.file().map(Place::File));
        }
        match refused {
            Some(error) => Err(error),
            None => Ok(removed),
        }
    }

    fn drop_from_file(&self, account: &str) -> Result<bool, String> {
        let Some(path) = self.file() else {
            return Ok(false);
        };
        let mut keys = read_file(&path, Others::Read)?;
        if keys.remove(account).is_none() {
            return Ok(false);
        }
        if keys.is_empty() {
            match std::fs::remove_file(&path) {
                // another process signed out at the same time
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(format!("could not remove {}: {error}", path.display()));
                }
                _ => {}
            }
        } else {
            write_file(&path, &keys)?;
        }
        Ok(true)
    }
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

/// Writes the file whole, readable by its owner only: beside it, then renamed over it. The
/// folder is made 0700 when it is not there; the mode of one that is there is left as it is.
fn write_file(path: &Path, keys: &BTreeMap<String, String>) -> Result<(), String> {
    let failed =
        |error: std::io::Error| format!("could not write the key file {}: {error}", path.display());
    let folder = path.parent().ok_or("the key file has no folder")?;
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(folder).map_err(failed)?;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let beside = folder.join(format!(".{FILE}.{}-{nanos}", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let written = (|| {
        let mut file = options.open(&beside)?;
        file.write_all(serde_json::to_string(keys)?.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&beside, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&beside);
    }
    written.map_err(failed)
}

#[cfg(target_os = "macos")]
mod system {
    use super::{Refusal, SystemStore};
    use security_framework::passwords;

    const SERVICE: &str = "ish code";
    /// `errSecItemNotFound`.
    const NOT_FOUND: i32 = -25300;

    fn refused(error: security_framework::base::Error) -> Refusal {
        Refusal::Refused(error.to_string())
    }

    #[derive(Debug)]
    struct Keychain;

    pub(super) fn store(_env: &dyn Fn(&str) -> Option<String>) -> Option<&'static dyn SystemStore> {
        Some(&Keychain)
    }

    impl SystemStore for Keychain {
        fn name(&self) -> &'static str {
            "macOS Keychain"
        }

        fn read(&self, account: &str) -> Result<Option<String>, Refusal> {
            match passwords::get_generic_password(SERVICE, account) {
                Ok(bytes) => String::from_utf8(bytes)
                    .map(Some)
                    .map_err(|_| Refusal::Refused("the stored key is not text".into())),
                Err(error) if error.code() == NOT_FOUND => Ok(None),
                Err(error) => Err(refused(error)),
            }
        }

        fn write(&self, account: &str, key: &str) -> Result<(), Refusal> {
            passwords::set_generic_password(SERVICE, account, key.as_bytes()).map_err(refused)
        }

        fn remove(&self, account: &str) -> Result<bool, Refusal> {
            match passwords::delete_generic_password(SERVICE, account) {
                Ok(()) => Ok(true),
                Err(error) if error.code() == NOT_FOUND => Ok(false),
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
        CredDeleteW, CredFree, CredReadW, CredWriteW, CREDENTIALW, CRED_PERSIST_LOCAL_MACHINE,
        CRED_TYPE_GENERIC,
    };

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    fn target(account: &str) -> Vec<u16> {
        wide(&format!("ish code/{account}"))
    }

    fn last_error() -> Refusal {
        Refusal::Refused(std::io::Error::last_os_error().to_string())
    }

    #[derive(Debug)]
    struct CredentialManager;

    pub(super) fn store(_env: &dyn Fn(&str) -> Option<String>) -> Option<&'static dyn SystemStore> {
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
    }
}

#[cfg(target_os = "linux")]
mod system {
    use super::{Refusal, SystemStore};
    use secret_service::{EncryptionType, Error, SecretService};
    use std::collections::HashMap;
    use std::future::Future;

    /// The Secret Service of the desktop session (GNOME Keyring, KWallet, KeePassXC), over D-Bus.
    #[derive(Debug)]
    struct SecretServiceStore;

    /// A session without a message bus has no Secret Service.
    pub(super) fn store(env: &dyn Fn(&str) -> Option<String>) -> Option<&'static dyn SystemStore> {
        let bus = env("DBUS_SESSION_BUS_ADDRESS").is_some()
            || env("XDG_RUNTIME_DIR")
                .is_some_and(|dir| std::path::Path::new(&dir).join("bus").exists());
        bus.then_some(&SecretServiceStore as &dyn SystemStore)
    }

    fn refused(error: Error) -> Refusal {
        Refusal::Refused(match error {
            Error::Locked => "it is locked: unlock your keyring and try again".into(),
            Error::Prompt => "its prompt was dismissed".into(),
            other => other.to_string(),
        })
    }

    /// The error of the first contact: nothing answers on the bus, or no program of the session
    /// provides the service.
    fn unreachable(error: Error) -> Refusal {
        let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(&error);
        while let Some(found) = cause {
            if found.is::<std::io::Error>() {
                return Refusal::NoStore;
            }
            cause = found.source();
        }
        let text = format!("{error:?}");
        let nobody = ["ServiceUnknown", "NameHasNoOwner", "Spawn."]
            .iter()
            .any(|name| text.contains(name));
        if nobody || matches!(error, Error::Unavailable) {
            Refusal::NoStore
        } else {
            refused(error)
        }
    }

    fn run<T>(work: impl Future<Output = Result<T, Refusal>>) -> Result<T, Refusal> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| Refusal::Refused(error.to_string()))?
            .block_on(work)
    }

    /// The session's secrets are encrypted between the service and ish.
    async fn connect() -> Result<SecretService<'static>, Refusal> {
        SecretService::connect(EncryptionType::Dh)
            .await
            .map_err(unreachable)
    }

    fn attributes(account: &str) -> HashMap<&str, &str> {
        HashMap::from([("application", "ish code"), ("account", account)])
    }

    impl SystemStore for SecretServiceStore {
        fn name(&self) -> &'static str {
            "Secret Service keyring"
        }

        fn read(&self, account: &str) -> Result<Option<String>, Refusal> {
            run(async {
                let service = connect().await?;
                let found = service
                    .search_items(attributes(account))
                    .await
                    .map_err(refused)?;
                let Some(item) = found.unlocked.first() else {
                    // a read never opens a prompt: it may be a server's
                    return if found.locked.is_empty() {
                        Ok(None)
                    } else {
                        Err(refused(Error::Locked))
                    };
                };
                String::from_utf8(item.get_secret().await.map_err(refused)?)
                    .map(Some)
                    .map_err(|_| Refusal::Refused("the stored key is not text".into()))
            })
        }

        fn write(&self, account: &str, key: &str) -> Result<(), Refusal> {
            run(async {
                let service = connect().await?;
                let keyring = match service.get_default_collection().await {
                    // a service with no keyring that lasts
                    Err(Error::NoResult) => return Err(Refusal::NoStore),
                    found => found.map_err(refused)?,
                };
                if keyring.is_locked().await.map_err(refused)? {
                    keyring.unlock().await.map_err(refused)?;
                }
                keyring
                    .create_item(
                        &format!("ish code: API key of {account}"),
                        attributes(account),
                        key.as_bytes(),
                        true,
                        "text/plain",
                    )
                    .await
                    .map(drop)
                    .map_err(refused)
            })
        }

        fn remove(&self, account: &str) -> Result<bool, Refusal> {
            run(async {
                let service = connect().await?;
                let found = service
                    .search_items(attributes(account))
                    .await
                    .map_err(refused)?;
                let mut removed = false;
                for item in found.unlocked.iter().chain(&found.locked) {
                    item.delete().await.map_err(refused)?;
                    removed = true;
                }
                Ok(removed)
            })
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
mod system {
    pub(super) fn store(
        _env: &dyn Fn(&str) -> Option<String>,
    ) -> Option<&'static dyn super::SystemStore> {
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
            }
        }
        fn with(&self, system: &'static FakeStore) -> Credentials {
            Credentials {
                folder: Some(self.0.clone()),
                system: Some(system),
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
            Ok(self.asked()?.get(account).cloned())
        }
        fn write(&self, account: &str, key: &str) -> Result<(), Refusal> {
            self.asked()?.insert(account.into(), key.into());
            Ok(())
        }
        fn remove(&self, account: &str) -> Result<bool, Refusal> {
            Ok(self.asked()?.remove(account).is_some())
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
        // nothing is left beside the file
        assert_eq!(std::fs::read_dir(&folder.0).unwrap().count(), 0);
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
    fn a_session_without_a_system_store_uses_the_file() {
        let folder = Folder::new("nostore");
        let store = folder.with(FakeStore::new(Some(Refusal::NoStore)));
        let (place, _) = store.store("openai_chat", OPENAI, KEY).unwrap();
        assert_eq!(place, Place::File(folder.0.join(FILE)));
        assert_eq!(store.read("openai_chat", OPENAI).unwrap().unwrap().0, KEY);
        assert_eq!(store.remove("openai_chat", OPENAI).unwrap().len(), 1);
    }

    #[test]
    fn a_system_store_that_does_not_answer_is_given_up_on() {
        let (_hold, held) = std::sync::mpsc::channel::<()>();
        let slow = within(Duration::from_millis(50), move || {
            let _ = held.recv();
            Ok(())
        });
        let Err(Refusal::Refused(error)) = slow else {
            panic!("{slow:?}");
        };
        assert!(error.contains("did not answer"), "{error}");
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
    fn without_a_home_or_a_folder_nothing_is_read() {
        let store = Credentials::of(None, &|_| None);
        assert!(store.read("openai_chat", OPENAI).unwrap().is_none());
        assert!(store.store("openai_chat", OPENAI, KEY).is_err());
    }

    /// A round trip through the system's own store, under an account no `ish code` uses. Run by
    /// name on a desktop session: it writes one item and removes it.
    #[test]
    #[ignore = "writes to the user's credential store"]
    fn the_system_store_takes_gives_and_removes_a_key() {
        let system = system::store(&|name| std::env::var(name).ok()).expect("a credential store");
        let account = format!("test-{} https://example.org", std::process::id());
        assert_eq!(system.read(&account).unwrap(), None);
        system
            .write(&account, "not-a-real-key-000000000000")
            .unwrap();
        system
            .write(&account, "not-a-real-key-111111111111")
            .unwrap();
        let read = system.read(&account);
        let removed = system.remove(&account);
        assert_eq!(
            read.unwrap().as_deref(),
            Some("not-a-real-key-111111111111")
        );
        assert!(removed.unwrap());
        assert_eq!(system.read(&account).unwrap(), None);
        assert!(!system.remove(&account).unwrap());
    }
}
