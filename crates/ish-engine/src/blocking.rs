//! Work that blocks its thread, called from a task.

use tokio::runtime::{Handle, RuntimeFlavor};

/// Run `work`, which waits, with the other tasks of this runtime worker moved to another thread.
/// It stays on the thread of the caller, whose locks stay held. Outside a runtime `work` simply
/// runs.
///
/// A runtime of one thread has no worker to hand its tasks to: they all wait until `work` is done.
/// On a multi-thread runtime, tasks of a `LocalSet` that the thread of `block_on` drives must not
/// come here: tokio panics.
pub fn off_the_worker<T>(work: impl FnOnce() -> T) -> T {
    match Handle::try_current() {
        Ok(runtime) if runtime.runtime_flavor() == RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(work)
        }
        _ => work(),
    }
}
