//! What a delete removes, and how one that could not do everything is finished later.
//!
//! The files of a session go before its rows: as long as the rows are there, a delete cut short is found
//! again. When a file cannot be removed or a process of the session is left, which may still write its
//! log, the session's row becomes a stub ([`SessionStore::keep_stub`]): closed as `deleted`, with the
//! paths and processes and nothing else. It is neither found nor listed. Each host that opens the store
//! tries again once the processes are gone.

use super::store::{JobRecord, StoreError};
use super::{open_mark, owner_runs, report, HostInner};
use ish_caps::jobs::procid::{may_be_alive, start_time};
use ish_caps::jobs::PersistedCall;
use std::sync::Arc;

/// The processes of a job that has not ended which still run.
fn running(job: &JobRecord) -> Vec<(u32, u64)> {
    if job.state == "exited" {
        return Vec::new();
    }
    let call: Option<PersistedCall> =
        (job.control.clone()).and_then(|control| serde_json::from_value(control).ok());
    let token = job
        .start_token
        .as_ref()
        .and_then(|token| token.parse().ok());
    let mut processes: Vec<_> = u32::try_from(job.pid)
        .ok()
        .zip(token)
        .into_iter()
        .chain(job.procs.iter().copied())
        .chain(
            (call.into_iter().flat_map(|call| call.jobs))
                .filter(|other| other.id == job.job_id)
                .flat_map(|other| other.procs),
        )
        .filter(|&(pid, start)| may_be_alive(pid, start))
        .collect();
    processes.sort_unstable();
    processes.dedup();
    processes
}

/// What a stub keeps of a job.
fn left_of(job_id: &str, log_path: Option<String>, procs: Vec<(u32, u64)>) -> JobRecord {
    JobRecord {
        job_id: job_id.to_string(),
        pid: procs.first().map_or(0, |(pid, _)| i64::from(*pid)),
        command: String::new(),
        started_at: 0,
        start_token: None,
        state: if procs.is_empty() {
            "exited"
        } else {
            "orphaned"
        }
        .into(),
        exit_code: None,
        tracking: None,
        control: None,
        procs,
        log_path,
    }
}

impl HostInner {
    /// Remove what is stored of session `id`, which this host owns: its files first, then its rows,
    /// without its log when it is `draining`. `processes` are those that could not be ended. What cannot be
    /// removed is reported and kept as a stub; `true`: nothing is left.
    pub(super) fn remove_stored(
        &self,
        id: &str,
        jobs: &[JobRecord],
        processes: &[u32],
        results: &ish_caps::mcp::McpOutputStore,
        draining: bool,
    ) -> Result<bool, StoreError> {
        // a session that was taken over keeps its files too
        if (self.store.holder(id)?).is_some_and(|holder| holder.host != self.owner.host) {
            return Err(StoreError::NotOwner);
        }
        let failed = |error: std::io::Error| {
            report(format_args!(
                "cannot remove a stored output of session {id}: {error}"
            ));
        };
        let outputs = [
            ish_caps::LocalSandbox::remove_session_output_dir(id),
            results.remove(),
        ];
        let mut all = true;
        for error in outputs.into_iter().filter_map(Result::err) {
            failed(error);
            all = false;
        }
        let mut left = Vec::new();
        for job in jobs {
            let log = job.log_path.as_ref();
            let removed = log.map_or(Ok(()), |log| {
                ish_caps::jobs::output::remove_log(log.as_ref())
            });
            let procs = running(job);
            // a process that is left may write its log anew
            if removed.is_err() || !procs.is_empty() {
                left.push(left_of(&job.job_id, job.log_path.clone(), procs));
            }
            let _ = removed.map_err(failed);
        }
        let known: Vec<u32> = (left.iter().flat_map(|job| &job.procs))
            .map(|(pid, _)| *pid)
            .collect();
        let others: Vec<_> = (processes.iter().filter(|pid| !known.contains(pid)))
            .filter_map(|pid| Some((*pid, start_time(*pid)?)))
            .collect();
        if !others.is_empty() {
            left.push(left_of("", None, others));
        }
        all &= left.is_empty();
        if !all {
            (self.store).keep_stub(id, &self.owner.host, &left, draining)?;
        } else if draining {
            self.store.delete_record(id, &self.owner.host)?;
        } else {
            self.store.delete(id, &self.owner.host)?;
        }
        Ok(all)
    }

    /// The store was opened: the deletes that the end of their process cut short, or that could not remove
    /// everything, are finished, in the background. Only a session whose delete was asked for is removed.
    pub(super) fn finish_deletes(self: &Arc<Self>) {
        let ids = match self.store.unfinished_deletes() {
            Ok(ids) if ids.is_empty() => return,
            Ok(ids) => ids,
            Err(error) => {
                return report(format_args!("cannot look for unfinished deletes: {error}"))
            }
        };
        let host = Arc::downgrade(self);
        let work = move || {
            for id in ids {
                let Some(host) = host.upgrade() else { return };
                if let Err(error) = host.finish_delete(&id) {
                    report(format_args!("cannot finish the delete of {id}: {error}"));
                }
            }
        };
        let _ = std::thread::Builder::new()
            .name("ish-finish-deletes".into())
            .spawn(work);
    }

    pub(super) fn finish_delete(&self, id: &str) -> Result<(), StoreError> {
        if !self.store.exists(id)? && self.store.deleted_jobs(id)?.is_none() {
            // its log alone is left, which its last owner may still give to readers
            return match self.store.holder(id)? {
                Some(holder) if owner_runs(&holder) => Ok(()),
                _ => self.store.delete_events(id),
            };
        }
        // open somewhere, or its delete still runs there
        let Ok(mark) = self.claim_open(id) else {
            return Ok(());
        };
        // looked at again, now that nobody else can change it
        let removed = match self.store.deleted_jobs(id)? {
            Some(jobs) => {
                let was_whole = self.store.exists(id)?;
                let results = open_mark::mcp_outputs(&self.store, id);
                self.remove_stored(id, &jobs, &[], &results, false)
                    .map(|_| Some(was_whole))
            }
            None => Ok(None),
        };
        if let Ok(Some(was_whole)) = removed {
            open_mark::remove_mark(&self.store, id);
            if was_whole {
                self.factory.session_deleted(id);
            }
        }
        drop(mark);
        // the owner row of a session that stays
        self.store.release(id, &self.owner)?;
        removed.map(|_| ())
    }
}
