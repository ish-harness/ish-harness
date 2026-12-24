//! How a thread of this library that has called the host ends.
//!
//! A host runtime may keep state for a foreign thread that called into it and take it down when the
//! thread ends: the JVM attaches the thread at its first `notify` and detaches it from a
//! thread-local destructor. Windows runs those destructors under the loader lock, which every other
//! thread needs to end too. A thread that ends while the JVM is exiting waits in its detach for the
//! JVM, the JVM waits for its own threads, and those wait for the loader lock: the process never
//! ends. So a thread that has called the host either has ended completely when
//! [`super::completion::quiesce_hosts`] returns, or it does not end by itself any more: it parks,
//! until the system ends it with the process. Elsewhere no such lock exists and a thread just ends.

use std::any::Any;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::thread::{Builder, JoinHandle, Thread};

/// Remember that the calling thread calls the host now.
pub(super) fn called() {
    #[cfg(windows)]
    ending::called();
}

/// The last thing a thread does that may have called the host. Does not return once the hosts were
/// quiesced, so whoever waits for the thread's work must have been given its result before.
pub(super) fn leave() {
    #[cfg(windows)]
    ending::leave();
}

/// Wait until the threads that are ending now have ended; the caller has quiesced the hosts.
pub(super) fn wait_for_ending() {
    #[cfg(windows)]
    ending::wait();
}

/// A thread whose body may call the host. Joining it waits for the body's result, not for the end of
/// the thread, which may never come ([`leave`]).
#[derive(Debug)]
pub(crate) struct HostThread<T> {
    thread: JoinHandle<()>,
    finished: Arc<AtomicBool>,
    result: Receiver<std::thread::Result<T>>,
}

/// Start `body` on a thread of `builder`.
pub(super) fn spawn<T: Send + 'static>(
    builder: Builder,
    body: impl FnOnce() -> T + Send + 'static,
) -> std::io::Result<HostThread<T>> {
    let (sender, result) = channel();
    let finished = Arc::new(AtomicBool::new(false));
    let done = finished.clone();
    let thread = builder.spawn(move || {
        let _ = sender.send(catch_unwind(AssertUnwindSafe(body)));
        // before the thread may park: nothing of the work is held then
        drop(sender);
        done.store(true, Ordering::SeqCst);
        leave();
    })?;
    Ok(HostThread {
        thread,
        finished,
        result,
    })
}

impl<T> HostThread<T> {
    pub(super) fn thread(&self) -> &Thread {
        self.thread.thread()
    }

    /// Whether the body has returned.
    pub(super) fn is_finished(&self) -> bool {
        self.finished.load(Ordering::SeqCst)
    }

    pub(super) fn join(self) -> std::thread::Result<T> {
        self.result
            .recv()
            .unwrap_or_else(|gone| Err(Box::new(gone) as Box<dyn Any + Send>))
    }
}

#[cfg(windows)]
mod ending {
    use super::super::completion::hosts_quiesced;
    use parking_lot::Mutex;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
    use std::time::{Duration, Instant};

    /// How long [`wait`] waits in all. A thread that is ending needs microseconds; the bound only
    /// keeps an exit from hanging on one the system does not end.
    const BOUND: Duration = Duration::from_secs(5);
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const WAIT_OBJECT_0: u32 = 0;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentThreadId() -> u32;
        fn OpenThread(access: u32, inherit: i32, thread: u32) -> RawHandle;
        fn WaitForSingleObject(handle: RawHandle, milliseconds: u32) -> u32;
    }

    /// The threads that called the host and are ending.
    static ENDING: Mutex<Vec<OwnedHandle>> = Mutex::new(Vec::new());

    /// Dropped with the thread, also with one that ends without [`leave`].
    struct Called;

    impl Drop for Called {
        fn drop(&mut self) {
            // Under the loader lock: only noted here, never waited.
            note();
        }
    }

    thread_local! {
        static CALLED: std::cell::RefCell<Option<Called>> = const { std::cell::RefCell::new(None) };
    }

    pub(super) fn called() {
        let _ = CALLED.try_with(|called| {
            called.borrow_mut().get_or_insert(Called);
        });
    }

    pub(super) fn leave() {
        let called = CALLED.try_with(|called| called.borrow().is_some());
        if called.unwrap_or(false) && !note() {
            loop {
                std::thread::park();
            }
        }
    }

    /// Note that the calling thread ends now; false once the hosts were quiesced.
    fn note() -> bool {
        let mut ending = ENDING.lock();
        // Read under the lock [`wait`] takes the threads with, after the flag was set.
        if hosts_quiesced() {
            return false;
        }
        ending.retain(|thread| !ended(thread, 0));
        let thread = unsafe { OpenThread(SYNCHRONIZE, 0, GetCurrentThreadId()) };
        if !thread.is_null() {
            ending.push(unsafe { OwnedHandle::from_raw_handle(thread) });
        }
        true
    }

    fn ended(thread: &OwnedHandle, milliseconds: u32) -> bool {
        unsafe { WaitForSingleObject(thread.as_raw_handle(), milliseconds) == WAIT_OBJECT_0 }
    }

    pub(super) fn wait() {
        let threads = std::mem::take(&mut *ENDING.lock());
        let until = Instant::now() + BOUND;
        for thread in &threads {
            let left = until.saturating_duration_since(Instant::now());
            ended(thread, left.as_millis() as u32);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::completion::{notify_host, quiesce_hosts};
    use super::*;
    use std::sync::mpsc::RecvTimeoutError;
    use std::time::Duration;

    const CHILD: &str = "ISH_TEST_HOST_THREADS_CHILD";
    const NAME: &str =
        "ffi::host_threads::tests::no_thread_that_called_the_host_ends_while_it_exits";

    #[test]
    fn a_thread_gives_its_result_or_its_panic_to_whoever_joins_it() {
        let answer = spawn(Builder::new(), || notify_host(|| 7)).unwrap();
        assert_eq!(answer.join().unwrap(), Some(7));
        let panicked = spawn(Builder::new(), || panic!("on purpose")).unwrap();
        assert!(panicked.join().is_err());
    }

    /// In a process of its own: the hosts of a process are quiesced for good.
    #[test]
    fn no_thread_that_called_the_host_ends_while_it_exits() {
        if std::env::var_os(CHILD).is_some() {
            return as_the_child();
        }
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([NAME, "--exact", "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&child.stdout);
        let errors = String::from_utf8_lossy(&child.stderr);
        assert!(child.status.success(), "{said}{errors}");
        assert!(said.contains("1 passed"), "the child ran no test: {said}");
    }

    fn as_the_child() {
        // Threads that end now have ended completely once the hosts are quiesced.
        let early: Vec<_> = (0..20)
            .map(|_| spawn(Builder::new(), || notify_host(|| ())).unwrap())
            .collect();
        let early: Vec<_> = early
            .into_iter()
            .map(|thread| {
                let HostThread { thread, result, .. } = thread;
                assert!(result.recv().unwrap().unwrap().is_some());
                thread
            })
            .collect();
        let (go_on, going_on) = channel::<()>();
        let (called, was_called) = channel();
        let late = spawn(Builder::new(), move || {
            called.send(notify_host(|| ())).unwrap();
            going_on.recv().unwrap();
        })
        .unwrap();
        assert_eq!(was_called.recv().unwrap(), Some(()));
        quiesce_hosts();
        if cfg!(windows) {
            // A thread that has not come to its end yet when the hosts are quiesced parks.
            let parked = early.iter().filter(|thread| !thread.is_finished()).count();
            std::thread::sleep(Duration::from_millis(300));
            let still = early.iter().filter(|thread| !thread.is_finished()).count();
            assert_eq!(
                parked, still,
                "a thread ended after the hosts were quiesced"
            );
        }
        go_on.send(()).unwrap();
        let HostThread { thread, result, .. } = late;
        assert!(result.recv().unwrap().is_ok(), "its result comes first");
        assert_eq!(
            result.recv_timeout(Duration::from_millis(300)).err(),
            Some(RecvTimeoutError::Disconnected)
        );
        std::thread::sleep(Duration::from_millis(300));
        // On Windows it holds no loader lock while the host exits; elsewhere it may end.
        assert_eq!(thread.is_finished(), !cfg!(windows));
        // A thread that never called the host ends as ever.
        let other = spawn(Builder::new(), || ()).unwrap();
        let HostThread { thread, result, .. } = other;
        assert!(result.recv().unwrap().is_ok());
        thread.join().unwrap();
    }
}
