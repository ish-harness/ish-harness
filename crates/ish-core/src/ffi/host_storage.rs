//! The names and close of a retained storage connector.

use serde_json::{json, Value};
use std::cell::{Cell, RefCell};
use std::thread::LocalKey;

pub(super) const STORAGE: &str = "__ish_storage";
pub(super) const CLOSE: &str = "__ish_storage_close";
pub(super) const CLOSED: &str = "__ish_storage_closed";

std::thread_local! {
    /// The failed close of a connector that was dropped on this thread.
    static CLOSE_FAILURE: RefCell<Option<String>> = const { RefCell::new(None) };
    /// This thread closes a handle for a caller that waits and is told how it went (`handle.close`).
    static FOR_A_CALLER: Cell<bool> = const { Cell::new(false) };
    /// Nobody waits for the connector's close this thread runs, and no call will name its failure.
    static NOBODY_WAITS: Cell<bool> = const { Cell::new(false) };
}

/// A thread-local flag set until this is dropped.
pub(super) struct Set(&'static LocalKey<Cell<bool>>, bool);

impl Set {
    fn new(flag: &'static LocalKey<Cell<bool>>, value: bool) -> Self {
        Self(flag, flag.replace(value))
    }
}

impl Drop for Set {
    fn drop(&mut self) {
        self.0.set(self.1);
    }
}

/// Run `close`, for a caller that waits for the close. A connector dropped outside of this does not
/// wait for its host: the thread that drops the last share of one may be any thread, a finalizer or
/// the host's only thread included.
pub(super) fn for_a_caller<T>(close: impl FnOnce() -> T) -> T {
    let _set = Set::new(&FOR_A_CALLER, true);
    close()
}

pub(super) fn caller_waits() -> bool {
    FOR_A_CALLER.get()
}

/// Until the answer is dropped, a connector's close run on this thread is one nobody waits for,
/// when `nobody`.
pub(super) fn nobody_waits_if(nobody: bool) -> Set {
    Set::new(&NOBODY_WAITS, nobody)
}

pub(super) fn nobody_waits() -> bool {
    NOBODY_WAITS.get()
}

// One failed close is told once: to the caller of the close that receives it, else in a warning.

/// Warn of a connector's failed close that no caller takes.
pub(super) fn warn_close_failure(failure: &str) {
    crate::warnings::ish_warn!(
        "storage connector close failed: {}",
        ish_data_plane::callback_failure::strip(failure)
    );
}

/// Keep the failed close of a connector for the call on this thread that dropped it. A call answers
/// one failure: one kept before is warned of.
pub(super) fn keep_close_failure(failure: String) {
    if let Some(earlier) = CLOSE_FAILURE.with(|kept| kept.borrow_mut().replace(failure)) {
        warn_close_failure(&earlier);
    }
}

pub(super) fn take_close_failure() -> Option<String> {
    CLOSE_FAILURE.with(|kept| kept.borrow_mut().take())
}

pub(super) fn command(_: Value) -> Result<Value, String> {
    Ok(json!({"storage": STORAGE, "close": CLOSE, "closed": CLOSED}))
}
