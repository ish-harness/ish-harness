//! The server's own threads for database work.
//!
//! A SQLite call can wait for a lock (five seconds by default) and a query can take as long as the
//! stored data makes it. Neither may happen on a worker of the async runtime, where every other
//! request would wait behind it, nor on the runtime's blocking pool, which the server does not
//! size. So database work is a job on one of two queues:
//!
//! - the write queue (`run(true, ..)`): one thread, jobs in arrival order. Every write of the server runs
//!   here, so one writer never starves another inside the process and none of them waits for a
//!   lock another of them holds.
//! - the read queue (`run(false, ..)`): a few threads for reads (SQLite readers do not block each other).
//!
//! Both queues are bounded. A job that does not fit is refused ([`Busy`]) and the caller answers
//! 503, so waiting work never grows without limit.

use std::future::Future;
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};

type Job = Box<dyn FnOnce() + Send + 'static>;

/// The queue is full, or its threads are gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Busy;

/// The read threads and the write thread. Dropping it ends the threads once their queued jobs
/// are done.
pub(crate) struct DbThreads {
    read: SyncSender<Job>,
    write: SyncSender<Job>,
}

impl DbThreads {
    /// Start `readers` read threads and the write thread, each queue holding at most `queue`
    /// waiting jobs.
    pub(crate) fn start(readers: usize, queue: usize) -> std::io::Result<Self> {
        Ok(Self {
            read: start_queue("ish-db-read", readers.max(1), queue)?,
            write: start_queue("ish-db-write", 1, queue)?,
        })
    }

    /// Queue `job` for the write thread when `writes` (it runs behind the writes queued before
    /// it), else for a read thread. The future gives its result, or [`Busy`] when the queue is
    /// full.
    pub(crate) fn run<R: Send + 'static>(
        &self,
        writes: bool,
        job: impl FnOnce() -> R + Send + 'static,
    ) -> impl Future<Output = Result<R, Busy>> + Send + 'static {
        run(if writes { &self.write } else { &self.read }, job)
    }
}

/// The job is queued (or refused) here, not when the future is first polled, so jobs run in the
/// order of the calls.
fn run<R: Send + 'static>(
    queue: &SyncSender<Job>,
    job: impl FnOnce() -> R + Send + 'static,
) -> impl Future<Output = Result<R, Busy>> + Send + 'static {
    let (reply, result) = tokio::sync::oneshot::channel();
    let job: Job = Box::new(move || {
        // The caller may have gone (its client hung up); the job's work is done all the same.
        let _ = reply.send(job());
    });
    let queued = match queue.try_send(job) {
        Ok(()) => true,
        Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => false,
    };
    async move {
        if queued {
            result.await.map_err(|_| Busy)
        } else {
            Err(Busy)
        }
    }
}

fn start_queue(name: &str, threads: usize, queue: usize) -> std::io::Result<SyncSender<Job>> {
    let (sender, receiver) = sync_channel::<Job>(queue.max(1));
    let receiver = Arc::new(Mutex::new(receiver));
    for index in 0..threads {
        let receiver = Arc::clone(&receiver);
        std::thread::Builder::new()
            .name(format!("{name}-{index}"))
            .spawn(move || serve_queue(&receiver))?;
    }
    Ok(sender)
}

fn serve_queue(receiver: &Mutex<Receiver<Job>>) {
    loop {
        // The lock is held only to take the next job, never while one runs.
        let next = match receiver.lock() {
            Ok(queue) => queue.recv(),
            Err(_) => return,
        };
        let Ok(job) = next else {
            return;
        };
        // A job that panics loses its reply (its caller answers 503); the thread goes on.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::channel;

    #[tokio::test]
    async fn writes_run_one_at_a_time_in_arrival_order_and_reads_beside_them() {
        let threads = DbThreads::start(2, 8).unwrap();
        let (release, held) = channel::<()>();
        let order = Arc::new(Mutex::new(Vec::new()));
        let first = {
            let order = Arc::clone(&order);
            threads.run(true, move || {
                let _ = held.recv();
                order.lock().unwrap().push(1);
            })
        };
        let second = {
            let order = Arc::clone(&order);
            threads.run(true, move || order.lock().unwrap().push(2))
        };
        let both = tokio::spawn(async move { (first.await, second.await) });
        // a read is answered while the first write is still held
        assert_eq!(threads.run(false, || 7).await, Ok(7));
        assert!(order.lock().unwrap().is_empty());
        release.send(()).unwrap();
        assert_eq!(both.await.unwrap(), (Ok(()), Ok(())));
        assert_eq!(*order.lock().unwrap(), vec![1, 2]);
    }

    #[tokio::test]
    async fn a_full_queue_refuses_and_a_panicking_job_does_not_end_its_thread() {
        let threads = DbThreads::start(1, 1).unwrap();
        let (release, held) = channel::<()>();
        let (entered, started) = channel::<()>();
        let running = threads.run(true, move || {
            entered.send(()).unwrap();
            let _ = held.recv();
        });
        let running = tokio::spawn(running);
        tokio::task::spawn_blocking(move || started.recv().unwrap())
            .await
            .unwrap();
        // one job runs, one waits, the third does not fit
        let ran = Arc::new(AtomicUsize::new(0));
        let waiting = {
            let ran = Arc::clone(&ran);
            tokio::spawn(threads.run(true, move || ran.fetch_add(1, Ordering::SeqCst)))
        };
        let refused = {
            let ran = Arc::clone(&ran);
            threads
                .run(true, move || ran.fetch_add(1, Ordering::SeqCst))
                .await
        };
        assert_eq!(refused, Err(Busy));
        release.send(()).unwrap();
        assert_eq!(running.await.unwrap(), Ok(()));
        assert_eq!(waiting.await.unwrap(), Ok(0));
        assert_eq!(ran.load(Ordering::SeqCst), 1);

        assert_eq!(
            threads.run(true, || panic!("job failed")).await,
            Err::<(), _>(Busy)
        );
        assert_eq!(threads.run(true, || 3).await, Ok(3));
    }
}
