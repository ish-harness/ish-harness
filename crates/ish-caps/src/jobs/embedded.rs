//! The supervisor binary embedded in the library, and how it is made executable: from a memory file on
//! Linux, else from a cache-dir file verified by its sha256 before every start.

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

static SUPERVISOR: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/ish-job-supervisor.bin"));

pub fn bytes() -> &'static [u8] {
    SUPERVISOR
}

pub fn available() -> bool {
    !SUPERVISOR.is_empty()
}

pub fn sha256_hex() -> String {
    hex(&Sha256::digest(SUPERVISOR))
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// How a supervisor can be started, tried in this order by the launcher.
#[derive(Debug)]
pub enum Candidate {
    /// `ISH_JOB_SUPERVISOR`: used as is; failing to start it is a configuration error, never a fallback.
    Override(PathBuf),
    /// Linux: a memory file reopened read-only, executed with `fexecve`.
    #[cfg(target_os = "linux")]
    Memfd(std::os::fd::OwnedFd),
    /// A verified file in the cache dir, written only when it comes to be tried.
    Cache,
}

pub fn cache_root(configured: Option<&Path>) -> PathBuf {
    cache_root_with(
        configured,
        &|name| std::env::var_os(name),
        &std::env::temp_dir(),
    )
}

/// [`cache_root`] reading variables through `var` and with `temp` as the temp folder. With no
/// home or cache variable the root is the per-user folder under `temp` (`<temp>/ish-<uid>` on
/// Unix, the folder stored tool output uses), never the shared temp folder itself.
#[doc(hidden)]
pub fn cache_root_with(
    configured: Option<&Path>,
    var: &dyn Fn(&str) -> Option<std::ffi::OsString>,
    temp: &Path,
) -> PathBuf {
    if let Some(p) = configured {
        return p.to_path_buf();
    }
    // An empty variable is an unset one: it would name the current folder.
    let var = |name: &str| var(name).filter(|value| !value.is_empty());
    if let Some(p) = var("ISH_CACHE_DIR") {
        return PathBuf::from(p);
    }
    #[cfg(windows)]
    {
        if let Some(p) = var("LOCALAPPDATA") {
            return PathBuf::from(p);
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(h) = var("HOME") {
            return PathBuf::from(h).join("Library").join("Caches");
        }
    }
    if let Some(p) = var("XDG_CACHE_HOME") {
        return PathBuf::from(p);
    }
    if let Some(h) = var("HOME") {
        return PathBuf::from(h).join(".cache");
    }
    per_user_fallback(temp)
}

/// The per-user folder under the temp folder `temp`; on Windows the temp folder is per-user
/// already.
fn per_user_fallback(temp: &Path) -> PathBuf {
    #[cfg(unix)]
    {
        crate::os_sandbox::per_user_root_in(temp, crate::private::own_uid())
    }
    #[cfg(not(unix))]
    {
        temp.to_path_buf()
    }
}

/// `<cache dir>/ish/<version>/<sha256>/ish-job-supervisor`, written once (temporary file, made executable,
/// then renamed into place, so concurrent processes never see a partial file) and verified by its sha256
/// before every start.
pub fn cache_file(configured: Option<&Path>) -> std::io::Result<PathBuf> {
    let root = cache_root(configured);
    cache_file_in(&root, root == per_user_fallback(&std::env::temp_dir()))
}

/// [`cache_file`] under `root`. `per_user`: `root` is the per-user temp folder, which must be a
/// real folder owned by this user (owner-only; made so when missing), else the cache is refused.
#[doc(hidden)]
pub fn cache_file_in(root: &Path, per_user: bool) -> std::io::Result<PathBuf> {
    #[cfg(unix)]
    if per_user {
        crate::private::ensure_user_dir(root, crate::private::own_uid())?;
    }
    #[cfg(not(unix))]
    let _ = per_user;
    let sha = sha256_hex();
    let dir = root.join("ish").join(env!("CARGO_PKG_VERSION")).join(&sha);
    let name = if cfg!(windows) {
        "ish-job-supervisor.exe"
    } else {
        "ish-job-supervisor"
    };
    let path = dir.join(name);
    if let Ok(existing) = std::fs::read(&path) {
        if hex(&Sha256::digest(&existing)) == sha {
            return Ok(path);
        }
    }
    std::fs::create_dir_all(&dir)?;
    // One temporary file per call: threads of one process (and processes) write concurrently on a cold
    // cache, and a shared name lets one truncate or rename away another's file.
    static WRITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tmp = dir.join(format!(
        "{name}.{}.{}.tmp",
        std::process::id(),
        WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::write(&tmp, SUPERVISOR)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
    }
    if let Err(error) = std::fs::rename(&tmp, &path) {
        // A concurrent caller renamed its identical file into place first and has started it: Windows does
        // not let a running program be replaced (access denied). The file in place is used when it is the
        // right one (checked below); anything else is the rename's error.
        let _ = std::fs::remove_file(&tmp);
        if !std::fs::read(&path).is_ok_and(|existing| hex(&Sha256::digest(&existing)) == sha) {
            return Err(error);
        }
    }
    // Verify what is on disk now (a concurrent writer renamed an identical file, or a hostile one did not).
    let written = std::fs::read(&path)?;
    if hex(&Sha256::digest(&written)) != sha {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "supervisor cache file hash mismatch",
        ));
    }
    Ok(path)
}

#[cfg(target_os = "linux")]
pub fn memfd() -> std::io::Result<std::os::fd::OwnedFd> {
    use std::io::Write;
    use std::os::fd::{AsRawFd, FromRawFd};
    let name = std::ffi::CString::new("ish-job-supervisor").unwrap();
    let raw = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    if raw < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let writable = unsafe { std::os::fd::OwnedFd::from_raw_fd(raw) };
    let mut f = std::fs::File::from(writable.try_clone()?);
    f.write_all(SUPERVISOR)?;
    drop(f);
    // Reopen read-only through /proc and close the writable descriptor, so fexecve does not fail with ETXTBSY.
    let path = std::ffi::CString::new(format!("/proc/self/fd/{}", writable.as_raw_fd())).unwrap();
    let ro = unsafe { libc::open(path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
    if ro < 0 {
        return Err(std::io::Error::last_os_error());
    }
    drop(writable);
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(ro) })
}
