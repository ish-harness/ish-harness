//! The closed notices of agent hosts come from one thread, in the order the hosts closed, and
//! `ish_ffi_host_quiesce` waits for the one being sent and drops the queued ones. Quiescing holds for
//! the whole process and for good, so this test has a test binary of its own.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_core::ffi::{
    ish_ffi_agent_host_open_completion, ish_ffi_call, ish_ffi_free, ish_ffi_host_quiesce,
    ish_ffi_spawn_completion,
};
use std::collections::HashSet;
use std::ffi::{c_char, c_void, CStr, CString};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::thread::ThreadId;
use std::time::Duration;

/// `ish_ffi_spawn_completion`'s status once the hosts are quiesced.
const SPAWN_HOSTS_QUIESCED: i32 = 6;

/// The notices that began: the host's number and the thread it came on.
static BEGUN: Mutex<Vec<(usize, ThreadId)>> = Mutex::new(Vec::new());
static CHANGED: Condvar = Condvar::new();
/// While set, a notice does not return.
static HELD: Mutex<bool> = Mutex::new(false);
/// `HELD` changed. Apart from `CHANGED`: a condition variable may wait on one mutex only.
static LET_GO: Condvar = Condvar::new();
static RETURNED: AtomicBool = AtomicBool::new(false);

unsafe extern "C" fn notify(id: u64, name: *const c_char, _: *const c_char, user: *mut c_void) {
    assert_eq!(id, 0);
    assert_eq!(CStr::from_ptr(name).to_bytes(), b"__ish_agent_host_closed");
    BEGUN
        .lock()
        .unwrap()
        .push((user as usize, std::thread::current().id()));
    CHANGED.notify_all();
    let mut held = HELD.lock().unwrap();
    while *held {
        held = LET_GO.wait(held).unwrap();
    }
    RETURNED.store(true, Ordering::SeqCst);
}

unsafe fn data(raw: *mut c_char) -> serde_json::Value {
    let envelope: serde_json::Value =
        serde_json::from_slice(CStr::from_ptr(raw).to_bytes()).unwrap();
    ish_ffi_free(raw);
    assert_eq!(envelope["ok"], true, "{envelope}");
    envelope["data"].clone()
}

/// Opens the host number `number` and closes it.
fn open_and_close(number: usize) {
    unsafe {
        let opened = data(ish_ffi_agent_host_open_completion(
            c"{}".as_ptr(),
            Some(notify),
            number as *mut c_void,
            0,
        ));
        let request = serde_json::json!({"handle": opened["handle"]}).to_string();
        let request = CString::new(request).unwrap();
        data(ish_ffi_call(c"handle.close".as_ptr(), request.as_ptr()));
    }
}

fn wait_for(count: usize) {
    let mut begun = BEGUN.lock().unwrap();
    while begun.len() < count {
        let (next, timeout) = CHANGED
            .wait_timeout(begun, Duration::from_secs(30))
            .unwrap();
        assert!(!timeout.timed_out(), "{} of {count} notices", next.len());
        begun = next;
    }
}

/// How many threads of this process have the notifier's name, where the system tells.
fn notifier_threads() -> Option<usize> {
    let tasks = std::fs::read_dir("/proc/self/task").ok()?;
    let named = |task: std::io::Result<std::fs::DirEntry>| {
        std::fs::read_to_string(task.ok()?.path().join("comm")).ok()
    };
    Some(
        tasks
            .filter_map(named)
            .filter(|name| name.trim() == "ish-notifier")
            .count(),
    )
}

fn eventually(check: impl Fn() -> bool) -> bool {
    (0..6000).any(|_| {
        check() || {
            std::thread::sleep(Duration::from_millis(5));
            false
        }
    })
}

#[test]
fn one_thread_sends_the_closed_notices_and_a_quiesce_ends_it() {
    const HOSTS: usize = 200;
    (0..HOSTS).for_each(open_and_close);
    wait_for(HOSTS);
    {
        let begun = BEGUN.lock().unwrap();
        let threads: HashSet<ThreadId> = begun.iter().map(|(_, thread)| *thread).collect();
        assert_eq!(threads.len(), 1, "one notifier thread");
        assert!(!threads.contains(&std::thread::current().id()));
        assert!(
            begun.iter().map(|(host, _)| *host).eq(0..HOSTS),
            "in the order the hosts closed"
        );
    }
    assert!(notifier_threads().is_none_or(|count| count == 1));

    // One notice is running and does not return; more are queued behind it. Closing waits for none.
    *HELD.lock().unwrap() = true;
    open_and_close(HOSTS);
    wait_for(HOSTS + 1);
    RETURNED.store(false, Ordering::SeqCst);
    (HOSTS + 1..HOSTS + 50).for_each(open_and_close);
    let quiesce = std::thread::spawn(|| {
        ish_ffi_host_quiesce();
        RETURNED.load(Ordering::SeqCst)
    });
    let spawn = || unsafe {
        ish_ffi_spawn_completion(
            c"ish_ffi_call".as_ptr(),
            c"{}".as_ptr(),
            None,
            Some(notify),
            std::ptr::null_mut(),
            u64::MAX, // no such token: status 2 until the hosts are quiesced
            0,
            0,
        )
    };
    assert!(
        eventually(|| spawn() == SPAWN_HOSTS_QUIESCED),
        "the quiesce never began"
    );
    assert!(!quiesce.is_finished(), "a notice is still running");
    *HELD.lock().unwrap() = false;
    LET_GO.notify_all();
    assert!(
        quiesce.join().unwrap(),
        "the quiesce returned while a notice was running"
    );

    assert!(
        eventually(|| notifier_threads().is_none_or(|count| count == 0)),
        "the notifier thread ends once the hosts are quiesced"
    );
    assert_eq!(BEGUN.lock().unwrap().len(), HOSTS + 1, "queued notices");
}
