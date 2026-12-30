//! Where each open run left jobs, so the end of a run asks only the sandboxes it used.

use super::{Inner, JobController, WeakJobController};
use crate::backend::{SeparateJobs, Shared};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Weak};

#[derive(Default)]
struct Places {
    local: Vec<Weak<Inner>>,
    separate: Vec<Weak<Shared>>,
}

static OPEN: LazyLock<parking_lot::Mutex<HashMap<String, Places>>> =
    LazyLock::new(Default::default);

fn note<T>(kept: &mut Vec<Weak<T>>, used: &Arc<T>) {
    if !kept
        .iter()
        .any(|k| std::ptr::eq(k.as_ptr(), Arc::as_ptr(used)))
    {
        kept.push(Arc::downgrade(used));
    }
}

/// A call of run `run_id` is starting in this place. A run nobody opened is not recorded.
pub(super) fn local(run_id: Option<&str>, used: &Arc<Inner>) {
    if let Some(run) = run_id {
        if let Some(places) = OPEN.lock().get_mut(run) {
            note(&mut places.local, used);
        }
    }
}

pub(crate) fn separate(run_id: Option<&str>, used: &Arc<Shared>) {
    if let Some(run) = run_id {
        if let Some(places) = OPEN.lock().get_mut(run) {
            note(&mut places.separate, used);
        }
    }
}

/// A run whose places of jobs are recorded until this is dropped.
pub struct OpenRun(String);

impl OpenRun {
    pub fn new(run_id: &str) -> Self {
        OPEN.lock().insert(run_id.to_string(), Places::default());
        Self(run_id.to_string())
    }

    /// The controllers and separate sandboxes the run's calls used that are still there.
    pub fn used(&self) -> (Vec<JobController>, Vec<SeparateJobs>) {
        let open = OPEN.lock();
        let Some(places) = open.get(&self.0) else {
            return Default::default();
        };
        (
            places
                .local
                .iter()
                .filter_map(|weak| WeakJobController(weak.clone()).upgrade())
                .collect(),
            places
                .separate
                .iter()
                .filter_map(SeparateJobs::upgrade)
                .collect(),
        )
    }
}

impl Drop for OpenRun {
    fn drop(&mut self) {
        OPEN.lock().remove(&self.0);
    }
}
