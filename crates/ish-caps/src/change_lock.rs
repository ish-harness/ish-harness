//! One change of a file at a time, across the sessions and processes of one user.
//!
//! The lock is on a file of the user's own, chosen by the changed file's path, never on the changed
//! file: a program that locks its files is not held up, and a file not yet there is covered. It
//! holds back only what takes it; what does not (an editor, a command) is found by the file tools,
//! which compare the file with what they read before they replace it.

use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How many lock files there are: paths that share one only take turns.
const LOCKS: u64 = 256;

/// How long another change is waited for.
const LIMIT: Duration = Duration::from_secs(30);

fn folder() -> Option<PathBuf> {
    #[cfg(unix)]
    {
        // Not `TMPDIR`: processes of one user may be given different ones.
        let uid = crate::private::own_uid();
        let folder = PathBuf::from(format!("/tmp/ish-changes-{uid}"));
        crate::private::ensure_user_dir(&folder, uid).ok()?;
        Some(folder)
    }
    #[cfg(not(unix))]
    {
        let folder = std::env::temp_dir().join("ish-changes");
        std::fs::create_dir_all(&folder).ok()?;
        Some(folder)
    }
}

fn open(path: &Path) -> Option<File> {
    // FNV-1a: the same in every process and version.
    let hash = path
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
        });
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
        .open(folder()?.join(format!("{:02x}", hash % LOCKS)))
        .ok()
}

/// Waits for the right to change `path`, asking `stop` while it does; held until the value is
/// dropped. `None` where the system gives no such lock: the comparison before the replace is what
/// guards then.
pub(crate) fn hold(
    path: &Path,
    stop: impl Fn() -> Result<(), String>,
) -> Result<Option<File>, String> {
    let Some(lock) = open(path) else {
        return Ok(None);
    };
    let end = Instant::now() + LIMIT;
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(Some(lock)),
            Err(TryLockError::WouldBlock) if Instant::now() < end => {
                stop()?;
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(TryLockError::WouldBlock) => {
                return Err(format!(
                    "another change of a file is still running after {} s; nothing was written. \
                     Try again.",
                    LIMIT.as_secs()
                ));
            }
            Err(TryLockError::Error(_)) => return Ok(None),
        }
    }
}
