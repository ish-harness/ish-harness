//! The one thread that sends the closed notices of agent hosts ([`super::agent_host`]).
//!
//! The last share of a host may go inside a call the host's only thread waits in (Node), or with a
//! task of the runtime, and neither may wait for the host: the notice is queued and sent from here,
//! in the order the hosts closed. A host that keeps its `notify` waiting delays the notices behind
//! it, never the thread that closed.

use super::completion;
use super::IshCompletionCallback;
use parking_lot::Mutex;
use std::sync::mpsc::{channel, Sender};

struct Notice {
    notify: IshCompletionCallback,
    user_data: usize,
    name: &'static str,
}

impl Notice {
    fn send(&self) {
        completion::send_notice(self.notify, self.user_data, self.name);
    }
}

/// The queue of the running notifier thread: started by the first notice, gone once quiesced.
static QUEUE: Mutex<Option<Sender<Notice>>> = Mutex::new(None);

/// Send the reserved notice `name` through `notify` from the notifier thread. Never waits for the
/// host, unless that thread cannot be started: then the notice is sent here.
pub(super) fn send(notify: IshCompletionCallback, user_data: usize, name: &'static str) {
    let notice = Notice {
        notify,
        user_data,
        name,
    };
    if let Some(notice) = queued(notice) {
        super::off_the_worker(|| notice.send());
    }
}

/// Queue `notice` (dropped once the hosts are quiesced); given back when there is no thread for it.
fn queued(notice: Notice) -> Option<Notice> {
    let mut queue = QUEUE.lock();
    // Under the lock [`stop`] takes after the hosts were quiesced: no thread is started behind it.
    if completion::hosts_quiesced() {
        return None;
    }
    if queue.is_none() {
        *queue = start();
    }
    match queue.as_ref() {
        Some(running) => running.send(notice).err().map(|unsent| unsent.0),
        None => Some(notice),
    }
}

fn start() -> Option<Sender<Notice>> {
    let (sender, notices) = channel::<Notice>();
    std::thread::Builder::new()
        .name("ish-notifier".into())
        .spawn(move || {
            notices.iter().for_each(|notice| notice.send());
            super::host_threads::leave();
        })
        .ok()
        .map(|_| sender)
}

/// End the notifier thread's work once the hosts are quiesced: what is still queued is dropped,
/// because [`completion::notify_host`] calls no host any more. Waits for nothing.
pub(super) fn stop() {
    *QUEUE.lock() = None;
}
