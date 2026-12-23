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

#[cfg(test)]
mod tests {
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn the_only_worker_goes_on_while_the_work_blocks() {
        let on_the_worker = tokio::spawn(async {
            let (ran, seen) = std::sync::mpsc::channel();
            tokio::spawn(async move { ran.send(()) });
            super::off_the_worker(|| seen.recv_timeout(std::time::Duration::from_secs(5)))
        });
        assert_eq!(on_the_worker.await.unwrap(), Ok(()));
    }
}
