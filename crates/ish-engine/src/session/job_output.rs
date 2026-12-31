//! A background job's output, read from a position.
//!
//! The position counts the bytes the job's log ever had, so a reader goes on from
//! `next_position` whatever was rotated away meanwhile (what lies between the position asked for and
//! the one answered is gone). The log holds what was written after the tool call returned, by every job of
//! that call; what came before is in the call's own result.
//!
//! What a tool result has masked is masked here too, with a `*` for each byte of it, so the text is
//! as long as the bytes it was read from. A secret can be cut in two by the ends of a read, or its
//! name can stand on the line before: what is before and after the read is read too, the whole is
//! masked, and only then is it cut. Two ends have nothing beyond them. Where the kept output begins
//! after some was rotated away, the first line is passed over, since a secret may have been cut
//! there. Where the output of a running job ends, a line it has not finished is held back until it
//! is, or until the job ends, and so is a value in quotes that are still open.

use super::store::JobRecord;
use super::{jobs::job_not_found, shutting_down, ui_store_error, Session};
use ish_caps::jobs::output::LogRead;
use ish_caps::output_mask::{CallOutput, Masked, Reach};
use ish_data_plane::events::{limits, JobOutput, JobOutputRequest, JobState, UiError};
use ish_data_plane::redact::Redactor;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::JoinHandle;

/// Bytes of a read that names no limit, and the fewest and most a read can ask for.
const DEFAULT_READ: usize = 64 * 1024;
const MIN_READ: usize = 1024;
const MAX_READ: usize = limits::JOB_OUTPUT_BYTES as usize;

/// How much is read before and after what a read gives: as much as a secret known by its form may be
/// long where output files are masked. A longer secret the agent was given widens it.
const WITHIN: usize = ish_caps::output_mask::OVERLAP;
/// How much of a line a running job has not finished is held back. A key that is longer shows its form
/// by then; a value in quotes is held back as a whole.
const UNFINISHED: usize = 4096;
/// How much is masked before and after what a read gives, unless something goes on beyond it.
const AROUND: usize = 4096;

/// Part of a job's output.
#[derive(Debug, Clone, PartialEq)]
struct Part {
    state: JobState,
    exit_code: Option<i64>,
    /// Masked; a byte that is not UTF-8 is a `?`. As long as `next_position - position`.
    text: String,
    /// Where `text` begins, in bytes of all the job's log ever had. The position asked for, unless
    /// that is no longer kept (then later), is past the end, or is in the middle of a character
    /// (then at its beginning).
    position: u64,
    /// Where the next read goes on.
    next_position: u64,
    /// Bytes between the position asked for and `position`: those no longer kept, and the line
    /// that was cut where the kept output begins.
    skipped: u64,
    /// Where the kept output begins, and where the output ends now. The end is past
    /// `next_position` when there is more to read, or a line the running job has not finished.
    first: u64,
    end: u64,
    /// Nothing follows `next_position` and nothing will: the job has ended and all was read.
    finished: bool,
}

/// Where a value in quotes begins, with its name, whose closing quote is not in `bytes` yet.
fn open_value(bytes: &[u8]) -> Option<usize> {
    let quote = bytes.iter().rposition(|b| matches!(b, b'"' | b'\''))?;
    let joins = |b: &u8| b.is_ascii_whitespace() || matches!(b, b':' | b'=');
    let end = bytes[..quote].iter().rposition(|b| !joins(b))? + 1;
    let names = ["key", "secret", "password", "token"];
    let named = |name: &&str| {
        end >= name.len() && bytes[end - name.len()..end].eq_ignore_ascii_case(name.as_bytes())
    };
    let name = names.iter().find(|name| named(name))?;
    let set = bytes[end..quote].iter().any(|b| matches!(b, b':' | b'='));
    set.then(|| end - name.len())
}

/// Where a private key begins whose end is not in `bytes` yet.
fn open_key(bytes: &[u8]) -> Option<usize> {
    let last = |of: &[u8]| bytes.windows(of.len()).rposition(|window| window == of);
    let begins = last(b"-----BEGIN ")?;
    (last(b"-----END ").is_none_or(|ends| ends < begins)).then_some(begins)
}

/// The part of `bytes` to mask so that `part` of it is masked as in the whole: with [`AROUND`] of
/// it (or the longest secret there is), and further where a word, a value in quotes or a private
/// key goes on.
fn around(bytes: &[u8], part: &std::ops::Range<usize>, longest: usize) -> std::ops::Range<usize> {
    let near = AROUND.max(longest);
    let space = |b: &u8| b.is_ascii_whitespace();
    let mut from = part.start.saturating_sub(near);
    // the word it is in, and the one before, which can say what the word is
    for _ in 0..2 {
        let word = bytes[..from].iter().rposition(|b| !space(b)).unwrap_or(0);
        let before = bytes[..word].iter().rposition(space);
        from = before.map_or(0, |at| at + 1);
    }
    let open = [open_value(&bytes[..from]), open_key(&bytes[..from])];
    from = open.into_iter().flatten().fold(from, usize::min);

    let mut to = bytes.len().min(part.end + near);
    let rest = |to: usize, ends: &dyn Fn(&u8) -> bool| {
        (bytes[to..].iter().position(ends)).map_or(bytes.len(), |at| to + at + 1)
    };
    to = rest(to, &space);
    if open_value(&bytes[from..to]).is_some() {
        to = rest(to, &|b| matches!(b, b'"' | b'\''));
    }
    if open_key(&bytes[from..to]).is_some() {
        let end = b"-----END ";
        let ends = bytes[to..].windows(end.len()).position(|w| w == end);
        to = ends.map_or(bytes.len(), |at| rest(to + at, &|b| *b == b'\n'));
    }
    from..to
}

/// What a read gives of the bytes that were read, as a range of them, and its text, masked.
/// `start` is the position of the first byte, `position` the one asked for; at most `max`
/// bytes are given, and `within` were read before and after them where there are as many. A job
/// that has `ended` writes no more.
fn part_of(
    read: &LogRead,
    masker: &Redactor,
    (position, max, within): (u64, usize, usize),
    ended: bool,
) -> (String, std::ops::Range<usize>) {
    let bytes = &read.bytes;
    let mut text = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        text.push_str(chunk.valid());
        text.extend(chunk.invalid().iter().map(|_| '?'));
    }
    let more = read.start + (bytes.len() as u64) < read.end;
    let breaks = |b: &u8| matches!(b, b'\n' | b'\r');
    let mut from = position.saturating_sub(read.start).min(bytes.len() as u64) as usize;
    while !text.is_char_boundary(from) {
        from -= 1;
    }
    if read.first > 0 && read.start == read.first {
        let near = &bytes[..bytes.len().min(within)];
        let line = near.iter().position(breaks).map(|at| at + 1);
        let mut whole = match line {
            Some(line) => line,
            // the line goes on, and may still be a secret
            None if !ended && !more && bytes.len() <= within => return (String::new(), from..from),
            None => near.len(),
        };
        whole = whole.max(masker.cut_secret_at_start(bytes));
        while !text.is_char_boundary(whole) {
            whole += 1;
        }
        from = from.max(whole);
    }
    let mut to = bytes.len().min(from + max);
    // What the job writes next may make a secret of what stands at the end.
    let open = !ended && !more;
    if open {
        let line = bytes.iter().rposition(breaks).map_or(0, |at| at + 1);
        to = to
            .min(
                line.max(
                    bytes
                        .len()
                        .saturating_sub(UNFINISHED.max(masker.longest_secret())),
                ),
            )
            .max(from);
    }
    if to < bytes.len() || more {
        let line = bytes[from..to].iter().rposition(breaks);
        to = line.map_or(to, |line| from + line + 1);
    }
    if open {
        let near = bytes.len().saturating_sub(within);
        let value = open_value(&bytes[near..]).map(|at| near + at);
        let secret = bytes.len() - masker.cut_secret_at_end(bytes);
        to = to.min(value.unwrap_or(to)).min(secret).max(from);
    }
    while !text.is_char_boundary(to) {
        to -= 1;
    }
    let mut whole = around(bytes, &(from..to), masker.longest_secret());
    while !text.is_char_boundary(whole.start) {
        whole.start -= 1;
    }
    while !text.is_char_boundary(whole.end) {
        whole.end += 1;
    }
    let masked = masker.mask_in_place(&text[whole.clone()]);
    let page = masked[from - whole.start..to - whole.start].to_string();
    (page, from..to)
}

/// Whether nothing of an orphaned job runs any more. Nobody tells ish of its end: its files are masked
/// when that is seen first.
fn orphan_ended(job: &JobRecord, log: &Path, masker: &Redactor) -> bool {
    use ish_caps::jobs::procid::may_be_alive;
    let token = job.start_token.as_ref().and_then(|t| t.parse().ok());
    let first = token.zip(u32::try_from(job.pid).ok());
    let known: Vec<_> = first
        .map(|(start, pid)| (pid, start))
        .into_iter()
        .chain(job.procs.iter().copied())
        .collect();
    !known.is_empty()
        && !known.iter().any(|&(pid, start)| may_be_alive(pid, start))
        && !ish_caps::output_mask::is_written(log)
        && CallOutput::of_log(log)
            .and_then(|call| call.mask(masker, Reach::Session).ok())
            .is_none_or(|masked| !matches!(masked, Masked::Written | Masked::Busy))
}

impl Session {
    /// A job's output from a position (its beginning when `None`), at most `max_bytes` of it: 64 KiB
    /// when `None`, and never held under 1 KiB, so that every read can go on. A job that has ended
    /// is read like one that runs, for as long as its log is kept.
    pub async fn job_output(
        &self,
        job_id: &str,
        request: JobOutputRequest,
    ) -> Result<JobOutput, UiError> {
        if request.max_bytes == Some(0) {
            return Err(UiError::invalid_argument("max_bytes must be at least 1"));
        }
        let max = request
            .max_bytes
            .map(|max| usize::try_from(max).unwrap_or(usize::MAX));
        let part = self
            .read_job(job_id, request.position.unwrap_or(0), max)
            .await;
        // A delete takes the jobs and their logs away: that is the reason then, not what it left to read.
        if !self.host.store.exists(&self.id).map_err(ui_store_error)? {
            return Err(UiError::session_not_found(&self.id));
        }
        let part = part?;
        Ok(JobOutput {
            text: part.text,
            position: part.position,
            next_position: part.next_position,
            first_available: part.first,
            end: part.finished,
            state: part.state,
            exit_code: part.exit_code,
        })
    }

    /// [`Self::job_output`]; a negative `position` counts from the end.
    async fn read_job(
        &self,
        job_id: &str,
        position: i64,
        max_bytes: Option<usize>,
    ) -> Result<Part, UiError> {
        // Whether the job has ended is looked at before its log is read: what an ended job wrote
        // is then all there.
        let recorded = {
            let state = self.state.lock();
            state.jobs.iter().find(|job| job.job_id == job_id).cloned()
        };
        let (state, exit_code, log) = match &recorded {
            Some(job) => (job.state.clone(), job.exit_code, job.log_path.clone()),
            // a job is listed a moment before the session has recorded it
            None => {
                let listed = self.jobs_listed().await;
                let job = listed.into_iter().find(|job| job.job_id == job_id);
                let job = job.ok_or_else(|| job_not_found(job_id))?;
                (job.state, job.exit_code, job.log_path)
            }
        };
        let Some(log) = log.map(PathBuf::from) else {
            return Err(UiError::unavailable(
                "no_log",
                format!("the output of job '{job_id}' is not kept"),
            ));
        };
        let masker = self.known_masker().map_err(|error| {
            let why = format!(
                "the output of job '{job_id}' is not given: the session's secrets, which are \
                 masked in it, cannot be loaded: {}",
                error.message
            );
            UiError {
                message: why,
                ..error
            }
        })?;
        let max = max_bytes.unwrap_or(DEFAULT_READ).clamp(MIN_READ, MAX_READ);
        let exited = state == "exited";
        let orphan = recorded.filter(|job| job.state == "orphaned");
        let (read, position, ended, (text, part)) = tokio::task::spawn_blocking(move || {
            let ended = exited || orphan.is_some_and(|job| orphan_ended(&job, &log, &masker));
            let within = WITHIN.max(masker.longest_secret());
            let position = match u64::try_from(position) {
                Ok(position) => position,
                Err(_) => {
                    let end = ish_caps::jobs::output::read_log(&log, u64::MAX, 0)?.end;
                    end.saturating_sub(position.unsigned_abs())
                }
            };
            // what is passed over where the kept output begins is read besides
            let read = ish_caps::jobs::output::read_log(
                &log,
                position.saturating_sub(within as u64),
                max + 3 * within,
            )?;
            let part = part_of(&read, &masker, (position, max, within), ended);
            Ok::<_, std::io::Error>((read, position, ended, part))
        })
        .await
        .map_err(|_| shutting_down())?
        .map_err(|error| {
            UiError::invalid_request(format!(
                "the output of job '{job_id}' cannot be read: {error}"
            ))
        })?;
        let next_position = read.start + part.end as u64;
        let begins = read.start + part.start as u64;
        Ok(Part {
            text,
            state: JobState::parse(&state).unwrap_or(JobState::Orphaned),
            exit_code,
            position: begins,
            next_position,
            skipped: begins.saturating_sub(position),
            first: read.first,
            end: read.end,
            finished: ended && next_position == read.end,
        })
    }

    /// The session's agent is known for the first time in this process, and with it its secrets:
    /// mask the output files left by an earlier one, on a thread of their own.
    pub(super) fn mask_earlier_outputs(&self, masker: Arc<Redactor>) -> Option<JoinHandle<()>> {
        let (outputs, results) = (self.outputs.clone(), self.mcp_outputs.clone());
        let logs: Vec<_> = {
            let state = self.state.lock();
            state
                .jobs
                .iter()
                .filter_map(|j| j.log_path.clone())
                .collect()
        };
        let work = move || {
            outputs.mask(&masker);
            results.mask(&masker);
            for log in logs {
                if let Some(call) = CallOutput::of_log(log.as_ref()) {
                    let _ = call.mask(&masker, Reach::Session);
                }
            }
        };
        std::thread::Builder::new()
            .name("ish-output-mask".into())
            .spawn(work)
            .ok()
    }

    /// The session may know more secrets than when its files were last masked: hide those too.
    pub(super) fn hide_new_secrets(&self) {
        // Before the agent is known, the first look at the files is still to come.
        let Some(masker) = self.output_masker.lock().clone() else {
            return;
        };
        let known = masker.known();
        let mut hidden = self.hidden_in_files.lock();
        if hidden.0 != known {
            *hidden = (known, self.mask_earlier_outputs(masker));
        }
    }

    /// What hides secrets in the session's events, once it also knows those the session's agent was given.
    pub(super) fn known_masker(&self) -> Result<Arc<Redactor>, UiError> {
        if let Some(masker) = self.output_masker.lock().clone() {
            return Ok(masker);
        }
        // no turn has run since the session was loaded
        let agent = self.agent_now(&tokio_util::sync::CancellationToken::new())?;
        if let Some(host) = &agent.host {
            host.finish();
        }
        Ok(self.output_masker.lock().clone().unwrap_or_default())
    }
}

#[cfg(test)]
#[path = "job_output_tests.rs"]
mod tests;
