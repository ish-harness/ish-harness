//! What a delete removes, and how one that could not do everything is finished later.
//!
//! The files of a session go before its rows: as long as the rows are there, a delete cut short is found
//! again. When a file cannot be removed or a process of the session is left, which may still write its
//! log, the session's row becomes a stub ([`SessionStore::keep_stub`]): closed as `deleted`, with the
//! paths and processes and nothing else. A session closed as `deleted` is neither found nor listed. Each
//! host that opens the store, or deletes another session, tries again once the processes are gone.
//!
//! [`SessionStore::keep_stub`]: super::store::SessionStore::keep_stub

use super::store::{JobRecord, SessionStore, StoreError};
use super::{open_mark, report, ui_store_error, HostInner, SessionFactory};
use ish_caps::jobs::procid::{may_be_alive, start_time};
use ish_caps::jobs::PersistedCall;
use ish_data_plane::events::UiError;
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
        signal: None,
        tracking: None,
        control: None,
        procs,
        log_path,
    }
}

/// What came of removing what is stored of a session.
pub(super) struct Removed {
    pub warnings: Vec<String>,
    /// Why its rows are still there. Its files are gone, so the row stays closed as deleted, and
    /// [`HostInner::finish_deletes`] removes it.
    pub rows: Result<(), StoreError>,
}

/// A delete to finish, which this host has claimed. Its load lock is held until it is done: who deletes or loads
/// the session meanwhile waits, and finds it gone. The claim (mark and owner row) is given back when this is
/// dropped, however the finishing ended.
pub(super) struct Unfinished {
    id: String,
    mark: Option<open_mark::OpenMark>,
    store: Arc<SessionStore>,
    owner: super::SessionOwner,
    _load_guard: super::LoadGuard,
}

impl Drop for Unfinished {
    fn drop(&mut self) {
        drop(self.mark.take());
        if let Err(error) = self.store.release(&self.id, &self.owner) {
            report(format_args!("cannot release session {}: {error}", self.id));
        }
    }
}

impl HostInner {
    /// The row of session `id`, which this host owns, says that its delete was begun: one that ends early is
    /// found again by its row alone.
    pub(super) fn mark_deleted(&self, id: &str) -> Result<(), StoreError> {
        if self.store.deleted_jobs(id)?.is_none() {
            self.store.begin_delete(id, &self.owner.host)?;
        }
        #[cfg(test)]
        if let Some(hook) = self.store.on_marked.lock().as_ref() {
            hook();
        }
        Ok(())
    }

    /// Remove what is stored of session `id`, which this host owns: its files first, then its rows,
    /// without its log when it is `draining`. `processes` are those that could not be ended. What cannot be
    /// removed is reported and kept as a stub. The answer says it to the user: a warning for each file, and
    /// one for the processes of no job. An error: nothing was removed.
    pub(super) fn remove_stored(
        &self,
        id: &str,
        jobs: &[JobRecord],
        processes: &[u32],
        results: &ish_caps::mcp::McpOutputStore,
        draining: bool,
    ) -> Result<Removed, StoreError> {
        // a session that was taken over keeps its files too
        if (self.store.holder(id)?).is_some_and(|holder| holder.host != self.owner.host) {
            return Err(StoreError::NotOwner);
        }
        // before the first file goes
        self.mark_deleted(id)?;
        #[cfg(test)]
        if let Some(hook) = self.store.on_remove_files.lock().as_ref() {
            hook();
        }
        let mut warnings = Vec::new();
        let mut failed = |error: std::io::Error| {
            let what = format!("a stored output of session {id} could not be removed: {error}");
            report(format_args!("{what}"));
            warnings.push(what);
        };
        let outputs = [
            open_mark::outputs(&self.store, id).remove(),
            results.remove(),
        ];
        let mut all = true;
        for error in outputs.into_iter().filter_map(Result::err) {
            failed(error);
            all = false;
        }
        if let Err(error) = crate::changes::remove_copies(&self.store, id) {
            failed(std::io::Error::other(error));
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
            let _ = removed.map_err(&mut failed);
        }
        let known: Vec<u32> = (left.iter().flat_map(|job| &job.procs))
            .map(|(pid, _)| *pid)
            .collect();
        let others: Vec<u32> = (processes.iter().copied())
            .filter(|pid| !known.contains(pid))
            .collect();
        if !others.is_empty() {
            warnings.push(format!("processes could not be ended: {others:?}"));
        }
        let others: Vec<_> = (others.into_iter())
            .filter_map(|pid| Some((pid, start_time(pid)?)))
            .collect();
        if !others.is_empty() {
            left.push(left_of("", None, others));
        }
        let rows = if !all || !left.is_empty() {
            (self.store).keep_stub(id, &self.owner.host, &left, draining)
        } else if draining {
            self.store.delete_record(id, &self.owner.host)
        } else {
            self.store.delete(id, &self.owner.host)
        };
        if let Err(error) = &rows {
            let what = format!(
                "the rows of session {id} could not be removed: {error}; they are removed later"
            );
            report(format_args!("{what}"));
            warnings.push(what);
        }
        Ok(Removed { warnings, rows })
    }

    /// Finish the deletes that the end of their process cut short, or that could not remove everything, but
    /// for that of `except`. They are claimed here, so that no other host takes one up; what they left is
    /// removed in the background. Only a session whose delete was asked for is removed.
    pub(super) fn finish_deletes(
        self: &Arc<Self>,
        factory: &Arc<dyn SessionFactory>,
        except: Option<&str>,
    ) {
        let mut claimed = match self.unfinished(except) {
            Ok(claimed) if claimed.is_empty() => return,
            Ok(claimed) => claimed.into_iter(),
            Err(error) => {
                return report(format_args!("cannot look for unfinished deletes: {error}"))
            }
        };
        let (host, factory) = (Arc::downgrade(self), factory.clone());
        let work = move || {
            for claim in claimed.by_ref() {
                // (a host that is gone gives up its claims)
                let Some(host) = host.upgrade() else { return };
                if let Err(error) = host.finish_delete(&claim.id, factory.as_ref()) {
                    report(format_args!(
                        "cannot finish the delete of {}: {error}",
                        claim.id
                    ));
                }
            }
        };
        let _ = std::thread::Builder::new()
            .name("ish-finish-deletes".into())
            .spawn(work);
    }

    /// The deletes that are not done and that nobody is doing, each claimed.
    pub(super) fn unfinished(
        self: &Arc<Self>,
        except: Option<&str>,
    ) -> Result<Vec<Unfinished>, StoreError> {
        let mut claimed = Vec::new();
        for id in self.store.unfinished_deletes()? {
            // this host's own: its delete runs, or its log is still read
            let here = |holder: super::SessionOwner| holder.host == self.owner.host;
            if except == Some(&id) || self.store.holder(&id)?.is_some_and(here) {
                continue;
            }
            // a delete or a load of this host has it
            let Some(load_guard) = self.try_lock_session(&id) else {
                continue;
            };
            // open somewhere, or its delete still runs there
            if let Ok(mark) = self.claim_open(&id) {
                claimed.push(Unfinished {
                    id,
                    mark,
                    store: self.store.clone(),
                    owner: self.owner.clone(),
                    _load_guard: load_guard,
                });
            }
        }
        Ok(claimed)
    }

    /// What to add when a restore holds up the delete of a session that nobody can open any more.
    fn why_marked(&self, id: &str, error: &UiError) -> String {
        if error.details["reason"] != super::checkpoints::RESTORE_INCOMPLETE {
            return String::new();
        }
        let files = crate::changes::restoring_files(&self.store, id).join(", ");
        let look = if files.is_empty() {
            String::new()
        } else {
            format!(
                ". Look at {files} and at the files beside it whose names begin with .ish-restore-"
            )
        };
        format!(
            ". The session is marked as deleted: it cannot be opened, and its delete is tried again \
             each time the store is opened{look}"
        )
    }

    /// Whether this host began the delete of session `id` and did not get to its end: the owner row
    /// says so. Not while the last readers of its log have it.
    pub(super) fn left_undone(&self, id: &str) -> Result<bool, UiError> {
        if self.read_out.lock().contains(id) {
            return Ok(false);
        }
        let holder = self.store.holder(id).map_err(ui_store_error)?;
        Ok(holder.as_ref() == Some(&self.owner))
    }

    /// Remove what is left of session `id`, which this host has claimed. What there is to say of it.
    pub(super) fn finish_delete(
        &self,
        id: &str,
        factory: &dyn SessionFactory,
    ) -> Result<Vec<String>, StoreError> {
        let mut warnings = Vec::new();
        // looked at again, now that nobody else can change it
        if let Some((jobs, unread)) = self.store.deleted_jobs(id)? {
            // (one that cannot be read is no stub)
            let was_whole = !matches!(self.store.load_deleted(id), Ok(None));
            let results = open_mark::mcp_outputs(&self.store, id);
            // without its rows and copies nobody can end a restore that was cut short
            let restored = self.end_restore(id).map_err(|error| {
                std::io::Error::other(format!("{error}{}", self.why_marked(id, &error)))
            })?;
            for note in restored.into_iter().chain(unread) {
                report(format_args!("the delete of {id}: {note}"));
                warnings.push(note);
            }
            let removed = self.remove_stored(id, &jobs, &[], &results, false)?;
            warnings.extend(removed.warnings);
            removed.rows?;
            if was_whole {
                factory.session_deleted(id);
            }
        } else if !self.store.exists(id)? {
            // its log alone is left, and maybe files of a delete that took the rows first
            let results = open_mark::mcp_outputs(&self.store, id);
            let removed = open_mark::outputs(&self.store, id).remove();
            for error in [removed, results.remove()]
                .into_iter()
                .filter_map(Result::err)
            {
                warnings.push(format!("an output of {id} could not be removed: {error}"));
            }
            if let Err(error) = crate::changes::remove_copies(&self.store, id) {
                warnings.push(format!(
                    "the file copies of {id} could not be removed: {error}"
                ));
            }
            for what in &warnings {
                report(format_args!("{what}"));
            }
            self.store.delete_events(id)?;
        } else {
            return Ok(warnings);
        }
        Ok(warnings)
    }
}
