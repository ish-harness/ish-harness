//! How long ending processes may take, so that ish has the supervisor's answer before it stops waiting for it.
//! Compiled into ish and, as a module of `supervisor/main.rs`, into the job supervisor: `std` only.
//! Each side uses its own part of these.
#![allow(dead_code)]

use std::time::Duration;

/// How long ish waits for the answer to `ENDALL`.
pub const ENDALL_REPLY: Duration = Duration::from_secs(15);

/// The answer to one `ENDALL` is out within this, clearly before ish stops waiting.
pub const ENDALL_ANSWERED: Duration = Duration::from_secs(10);

/// Every wait of one `ENDALL` for processes to stop or to go ends by this long after it starts, however many
/// times the call is looked at; what is there then is reported as a survivor.
pub const END_ALL_BUDGET: Duration = Duration::from_secs(6);

/// The longest wait for processes to stop, and then to go after the kill.
pub const STOP_WAIT: Duration = Duration::from_secs(2);
pub const GONE_WAIT: Duration = Duration::from_secs(2);

/// The longest the look that records the exits of what was killed goes on.
pub const RECORD_WAIT: Duration = Duration::from_secs(1);

/// The part of the budget a wait for processes to stop leaves, so that what is killed then has time to go.
pub const KILL_RESERVE: Duration = Duration::from_secs(1);

/// What follows the budget before the answer is out: a new job's process gets this long to run its command,
pub const SETTLE: Duration = Duration::from_millis(50);

/// and a client that does not read holds a write of the answer up this long.
pub const REPLY_WRITE: Duration = Duration::from_secs(2);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_end_all_answers_well_before_ish_stops_waiting() {
        let worst = END_ALL_BUDGET + SETTLE + REPLY_WRITE;
        assert!(
            worst + Duration::from_millis(1500) <= ENDALL_ANSWERED
                && ENDALL_ANSWERED < ENDALL_REPLY,
            "{worst:?}"
        );
        // An `ENDALL` asked while the supervisor ends one job is still answered in time.
        let behind_an_end = STOP_WAIT + GONE_WAIT + RECORD_WAIT + worst;
        assert!(
            behind_an_end + Duration::from_millis(1500) <= ENDALL_REPLY,
            "{behind_an_end:?}"
        );
        // A wait for processes to stop cannot use up the time they then have to go.
        assert!(STOP_WAIT + KILL_RESERVE <= END_ALL_BUDGET && KILL_RESERVE < END_ALL_BUDGET);
    }
}
