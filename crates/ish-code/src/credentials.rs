//! The provider keys `ish code login` stores: in the macOS Keychain or the Windows Credential
//! Manager, and where there is neither (Linux) in `credentials.json` in ish code's folder, which
//! only its owner can read. [`Credentials::read`] is the one way a stored key is read; every key
//! that passes through here is withheld from child processes. No error of this module holds a key.

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

/// The file of the keys, in ish code's folder.
const FILE: &str = "credentials.json";

/// The longest key taken.
const LONGEST_KEY: usize = 4096;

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

/// The key stored under a provider's name: the two OpenAI APIs share one.
pub fn account(provider: &str) -> &'static str {
    match provider {
        "anthropic" => "anthropic",
        "gemini" => "gemini",
        _ => "openai",
    }
}

/// The key store of one invocation.
#[derive(Clone, Debug, Default)]
pub struct Credentials {
    /// ish code's folder; `None` when the environment names no home and no folder: nothing is
    /// stored or read then.
    folder: Option<PathBuf>,
    system: bool,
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
        let system = home && set("ISH_CREDENTIAL_STORE").as_deref() != Some("file");
        Self {
            folder,
            system: system && system::NAME.is_some(),
        }
    }

    fn file(&self) -> Option<PathBuf> {
        self.folder.as_ref().map(|folder| folder.join(FILE))
    }

    /// The stored key of `provider`, and where it is.
    pub fn read(&self, provider: &str) -> Result<Option<(Secret, Place)>, String> {
        let account = account(provider);
        let mut refused = None;
        let mut found = None;
        if self.system {
            let name = system::NAME.unwrap_or_default();
            match system::read(account) {
                Ok(key) => found = key.map(|key| (Secret::new(key), Place::System(name))),
                Err(error) => refused = Some(format!("the {name} could not be read: {error}")),
            }
        }
        if found.is_none() {
            if let Some(path) = self.file() {
                found = read_file(&path, true)?
                    .remove(account)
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

    /// Stores `key` for `provider`, in place of the one stored before. The second value says why
    /// the system's store was not used, when it has one that refused.
    pub fn store(&self, provider: &str, key: &str) -> Result<(Place, Option<String>), String> {
        let key = key.trim();
        if key.is_empty() {
            return Err("the key is empty".into());
        }
        if key.len() > LONGEST_KEY || key.chars().any(char::is_control) {
            return Err(
                "that is not an API key: it is too long or holds control characters".into(),
            );
        }
        ish_caps::shell::withhold_provider_key(key);
        let account = account(provider);
        let mut refused = None;
        if self.system {
            let name = system::NAME.unwrap_or_default();
            match system::write(account, key) {
                Ok(()) => {
                    // an older key of the file must not come back after a logout
                    self.drop_from_file(account)?;
                    return Ok((Place::System(name), None));
                }
                Err(error) => refused = Some(format!("the {name} refused the key: {error}")),
            }
        }
        let path = self
            .file()
            .ok_or("there is nowhere to store the key: set HOME or --config-dir")?;
        let mut keys = read_file(&path, false)?;
        keys.insert(account.to_string(), key.to_string());
        write_file(&path, &keys)?;
        Ok((Place::File(path), refused))
    }

    /// Removes `provider`'s stored key; where it was.
    pub fn remove(&self, provider: &str) -> Result<Vec<Place>, String> {
        let account = account(provider);
        let mut removed = Vec::new();
        if self.system {
            let name = system::NAME.unwrap_or_default();
            if system::remove(account)
                .map_err(|error| format!("the {name} could not remove the key: {error}"))?
            {
                removed.push(Place::System(name));
            }
        }
        if self.drop_from_file(account)? {
            removed.extend(self.file().map(Place::File));
        }
        Ok(removed)
    }

    fn drop_from_file(&self, account: &str) -> Result<bool, String> {
        let Some(path) = self.file() else {
            return Ok(false);
        };
        let mut keys = read_file(&path, false)?;
        if keys.remove(account).is_none() {
            return Ok(false);
        }
        if keys.is_empty() {
            std::fs::remove_file(&path)
                .map_err(|error| format!("could not remove {}: {error}", path.display()))?;
        } else {
            write_file(&path, &keys)?;
        }
        Ok(true)
    }
}

/// The keys of the file, none when there is no file. With `private`, a file others can read or
/// that is not this user's is refused.
fn read_file(path: &Path, private: bool) -> Result<BTreeMap<String, String>, String> {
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
    if private {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no preconditions.
        if found.uid() != unsafe { libc::geteuid() } {
            return Err(format!(
                "the key file {shown} belongs to another user: it is not used"
            ));
        }
        let mode = found.mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(format!(
                "the key file {shown} can be used by others (mode {mode:o}): it is not used; \
                 run `chmod 600` on it, or `ish code login` again"
            ));
        }
    }
    #[cfg(not(unix))]
    let _ = private;
    let mut text = String::new();
    file.read_to_string(&mut text)
        .map_err(|error| format!("could not read the key file {shown}: {error}"))?;
    // the parser's own message can quote the text, which holds keys
    serde_json::from_str(&text).map_err(|_| format!("the key file {shown} is not valid"))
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
    use security_framework::passwords;

    pub(super) const NAME: Option<&str> = Some("macOS Keychain");
    const SERVICE: &str = "ish code";
    /// `errSecItemNotFound`.
    const NOT_FOUND: i32 = -25300;

    pub(super) fn read(account: &str) -> Result<Option<String>, String> {
        match passwords::get_generic_password(SERVICE, account) {
            Ok(bytes) => String::from_utf8(bytes)
                .map(Some)
                .map_err(|_| "the stored key is not text".into()),
            Err(error) if error.code() == NOT_FOUND => Ok(None),
            Err(error) => Err(error.to_string()),
        }
    }

    pub(super) fn write(account: &str, key: &str) -> Result<(), String> {
        passwords::set_generic_password(SERVICE, account, key.as_bytes())
            .map_err(|error| error.to_string())
    }

    pub(super) fn remove(account: &str) -> Result<bool, String> {
        match passwords::delete_generic_password(SERVICE, account) {
            Ok(()) => Ok(true),
            Err(error) if error.code() == NOT_FOUND => Ok(false),
            Err(error) => Err(error.to_string()),
        }
    }
}

#[cfg(windows)]
mod system {
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_NOT_FOUND, FILETIME};
    use windows_sys::Win32::Security::Credentials::{
        CredDeleteW, CredFree, CredReadW, CredWriteW, CREDENTIALW, CRED_PERSIST_LOCAL_MACHINE,
        CRED_TYPE_GENERIC,
    };

    pub(super) const NAME: Option<&str> = Some("Windows Credential Manager");

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    fn target(account: &str) -> Vec<u16> {
        wide(&format!("ish code/{account}"))
    }

    fn last_error() -> String {
        std::io::Error::last_os_error().to_string()
    }

    pub(super) fn read(account: &str) -> Result<Option<String>, String> {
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
            .map_err(|_| "the stored key is not text".into())
    }

    pub(super) fn write(account: &str, key: &str) -> Result<(), String> {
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

    pub(super) fn remove(account: &str) -> Result<bool, String> {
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

#[cfg(not(any(target_os = "macos", windows)))]
mod system {
    pub(super) const NAME: Option<&str> = None;

    pub(super) fn read(_account: &str) -> Result<Option<String>, String> {
        Ok(None)
    }
    pub(super) fn write(_account: &str, _key: &str) -> Result<(), String> {
        Err("this system has no credential store".into())
    }
    pub(super) fn remove(_account: &str) -> Result<bool, String> {
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "unit-test-key-0000000000000000";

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
                system: false,
            }
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn keys_are_kept_by_provider_and_removed_one_at_a_time() {
        let folder = Folder::new("providers");
        let store = folder.store();
        store.store("openai-responses", KEY).unwrap();
        store
            .store("anthropic", "another-test-key-111111111111")
            .unwrap();
        // the two OpenAI APIs share a key
        let (key, place) = store.read("openai").unwrap().unwrap();
        assert_eq!(&*key, KEY);
        assert_eq!(place, Place::File(folder.0.join(FILE)));
        assert!(!format!("{key:?}").contains(KEY));
        assert!(store.read("gemini").unwrap().is_none());
        assert_eq!(store.remove("openai").unwrap().len(), 1);
        assert!(store.read("openai").unwrap().is_none());
        assert!(store.read("anthropic").unwrap().is_some());
        store.remove("anthropic").unwrap();
        assert!(!folder.0.join(FILE).exists());
        assert!(store.remove("anthropic").unwrap().is_empty());
        // nothing is left beside the file
        assert_eq!(std::fs::read_dir(&folder.0).unwrap().count(), 0);
    }

    #[test]
    fn an_error_holds_no_key() {
        let folder = Folder::new("errors");
        let store = folder.store();
        store.store("openai", KEY).unwrap();
        std::fs::write(folder.0.join(FILE), format!("{{\"openai\": {KEY}")).unwrap();
        let error = store.read("openai").unwrap_err();
        assert!(!error.contains(KEY), "{error}");
        let error = store.store("openai", &format!("{KEY}\n{KEY}")).unwrap_err();
        assert!(!error.contains(KEY), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn the_file_and_a_new_folder_are_the_owners_only_and_a_link_is_not_followed() {
        use std::os::unix::fs::PermissionsExt;
        let folder = Folder::new("modes");
        let store = folder.store();
        store.store("openai", KEY).unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&folder.0), 0o700);
        assert_eq!(mode(&folder.0.join(FILE)), 0o600);
        std::fs::rename(folder.0.join(FILE), folder.0.join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(folder.0.join("elsewhere"), folder.0.join(FILE)).unwrap();
        assert!(store.read("openai").is_err());
    }

    #[test]
    fn without_a_home_or_a_folder_nothing_is_read() {
        let store = Credentials::of(None, &|_| None);
        assert!(store.read("openai").unwrap().is_none());
        assert!(store.store("openai", KEY).is_err());
    }

    /// A round trip through the system's own store, under an account no `ish code` uses. Run by
    /// name on a desktop session: it writes one item and removes it.
    #[test]
    #[ignore = "writes to the user's credential store"]
    fn the_system_store_takes_gives_and_removes_a_key() {
        if system::NAME.is_none() {
            return;
        }
        let account = format!("test-{}", std::process::id());
        system::write(&account, "not-a-real-key-000000000000").unwrap();
        let read = system::read(&account);
        let removed = system::remove(&account);
        assert_eq!(
            read.unwrap().as_deref(),
            Some("not-a-real-key-000000000000")
        );
        assert!(removed.unwrap());
        assert_eq!(system::read(&account).unwrap(), None);
    }
}
