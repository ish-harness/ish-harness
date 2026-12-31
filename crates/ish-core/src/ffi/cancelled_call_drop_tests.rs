//! A cancelled call answers after its future is dropped, not before: what the drop records (a shell call given
//! up, which the run's end then ends) is there when the caller looks.

use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::Duration;

/// Held by the call's future. Its drop says it began, then waits until the test lets it go on.
struct HeldDrop {
    began: Sender<()>,
    go_on: Receiver<()>,
    done: Arc<AtomicBool>,
}

impl Drop for HeldDrop {
    fn drop(&mut self) {
        let _ = self.began.send(());
        let _ = self.go_on.recv();
        self.done.store(true, Ordering::SeqCst);
    }
}

#[test]
fn a_cancelled_call_answers_after_its_future_is_dropped() {
    let limit = Duration::from_secs(5);
    let (started_tx, started) = channel();
    let (began_tx, began) = channel();
    let (go_on, go_on_rx) = channel();
    let (answer_tx, answer) = channel();
    let done = Arc::new(AtomicBool::new(false));
    let token = CancellationToken::new();
    let held = HeldDrop {
        began: began_tx,
        go_on: go_on_rx,
        done: done.clone(),
    };
    let caller = std::thread::spawn({
        let (token, done) = (token.clone(), done.clone());
        move || {
            let result = with_call_cancellation(Some(token), || {
                run_on_shared_ffi_runtime_no_enter(async move {
                    let _held = held;
                    let _ = started_tx.send(());
                    std::future::pending::<()>().await;
                })
            });
            let _ = answer_tx.send((result, done.load(Ordering::SeqCst)));
        }
    });
    started.recv_timeout(limit).expect("the call starts");
    token.cancel();
    began.recv_timeout(limit).expect("the future is dropped");
    // The drop is held here: the call has no answer until it is let go.
    let early = answer.recv_timeout(Duration::from_secs(1));
    go_on.send(()).unwrap();
    assert!(early.is_err(), "answered during the drop: {early:?}");
    let (result, dropped) = answer.recv_timeout(limit).expect("the call answers");
    assert_eq!(result, Err(OPERATION_CANCELLED.to_string()));
    assert!(dropped, "the call answered before its future was dropped");
    caller.join().unwrap();
}
