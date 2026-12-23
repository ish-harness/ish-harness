//! Helpers of the tests that check store files (also compiled into the tests of `ish-storage`).

use std::path::Path;

/// `file:` URI of `path`, as a host would write it, with the query `query`.
pub fn file_uri(path: &Path, query: &str) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    if text.starts_with('/') {
        format!("file:{text}?{query}")
    } else {
        format!("file:///{text}?{query}")
    }
}

#[cfg(unix)]
pub use umask::{with_umask_022, Umask022};

#[cfg(unix)]
mod umask {
    use std::sync::{Mutex, MutexGuard};
    static UMASK: Mutex<()> = Mutex::new(());

    /// Sets the process umask to 022 (the common default) and restores it when dropped, also on panic.
    /// The process umask is global, so every test that sets it holds the lock: they run one at a time.
    /// No other test in this binary depends on the umask.
    pub struct Umask022 {
        old: libc::mode_t,
        _lock: MutexGuard<'static, ()>,
    }

    impl Umask022 {
        pub fn set() -> Umask022 {
            let lock = UMASK.lock().unwrap_or_else(|e| e.into_inner());
            let old = unsafe { libc::umask(0o022) };
            Umask022 { old, _lock: lock }
        }
    }

    impl Drop for Umask022 {
        fn drop(&mut self) {
            unsafe { libc::umask(self.old) };
        }
    }

    pub fn with_umask_022<T>(body: impl FnOnce() -> T) -> T {
        let _umask = Umask022::set();
        body()
    }
}
