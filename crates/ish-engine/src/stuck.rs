//! Stuck guard.
//!
//! A call's fingerprint is its tool, its arguments and a hash of its result.
//! When the same fingerprint occurs [`STUCK_THRESHOLD`] times in a row the
//! model gets one nudge (appended to that call's tool result) for that
//! fingerprint. It never stops the run, and a repeated test command whose result
//! changed after an edit is not a repeat.

use sha2::{Digest, Sha256};
use std::collections::HashSet;

/// Identical consecutive fingerprints that trigger the nudge.
pub const STUCK_THRESHOLD: usize = 3;

/// The nudge text appended to the tool result of the `count`-th identical call.
pub(crate) fn stuck_nudge(count: usize) -> String {
    let ordinal = match count {
        2 => "second".to_string(),
        3 => "third".to_string(),
        n if matches!(n % 10, 1..=3) && !matches!(n % 100, 11..=13) => {
            format!("{n}{}", ["st", "nd", "rd"][n % 10 - 1])
        }
        n => format!("{n}th"),
    };
    format!(
        "[ish] This is the {ordinal} identical call with the same result. \
Repeating it will not change anything: try a different approach, or if you are done, give your final answer."
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Fingerprint {
    tool: String,
    arguments: String,
    result_sha256: [u8; 32],
}

impl Fingerprint {
    pub fn new(tool: &str, arguments: &serde_json::Value, result: &str) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(ish_caps::output_cap::without_stored_paths(result).as_bytes());
        Self {
            tool: tool.to_string(),
            arguments: ish_data_plane::canonical_json::to_string(arguments),
            result_sha256: hasher.finalize().into(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct StuckGuard {
    last: Option<Fingerprint>,
    streak: usize,
    nudged: HashSet<Fingerprint>,
    threshold: usize,
}

impl StuckGuard {
    pub fn new() -> Self {
        Self::with_threshold(STUCK_THRESHOLD)
    }

    pub fn with_threshold(threshold: usize) -> Self {
        Self {
            threshold: threshold.max(2),
            ..Default::default()
        }
    }

    /// Record one executed call. Returns the nudge to append to its tool
    /// result when this call is the threshold-th identical one in a row and
    /// its fingerprint has not been nudged yet.
    pub fn record(&mut self, fingerprint: Fingerprint) -> Option<String> {
        if self.last.as_ref() == Some(&fingerprint) {
            self.streak += 1;
        } else {
            self.streak = 1;
            self.last = Some(fingerprint.clone());
        }
        if self.streak >= self.threshold && self.nudged.insert(fingerprint) {
            return Some(stuck_nudge(self.streak));
        }
        None
    }

    /// Records a call and appends its nudge, when it earns one, to `result`, the text the model
    /// gets for it. Every answered call goes through here: one that ran, and one that was
    /// rejected before it could (an unknown tool, arguments that do not parse or do not fit).
    pub fn answer(&mut self, tool: &str, arguments: &serde_json::Value, result: &mut String) {
        let nudge = self.record(Fingerprint::new(tool, arguments, result));
        append(result, nudge);
    }

    /// [`Self::answer`] for a result the run cut: the calls are compared by `whole`, the result before the cut.
    pub fn answer_cut(
        &mut self,
        tool: &str,
        arguments: &serde_json::Value,
        whole: &str,
        result: &mut String,
    ) {
        let nudge = self.record(Fingerprint::new(tool, arguments, whole));
        append(result, nudge);
    }
}

fn append(result: &mut String, nudge: Option<String>) {
    if let Some(nudge) = nudge {
        result.push_str("\n\n");
        result.push_str(&nudge);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fp(tool: &str, args: serde_json::Value, result: &str) -> Fingerprint {
        Fingerprint::new(tool, &args, result)
    }

    #[test]
    fn same_call_same_result_three_times_gets_one_nudge() {
        let mut g = StuckGuard::new();
        let f = || fp("bash", json!({"command": "ls"}), "a b c");
        assert!(g.record(f()).is_none());
        assert!(g.record(f()).is_none()); // one repeat fewer than the threshold
        assert_eq!(g.record(f()), Some(stuck_nudge(3))); // at the threshold
                                                         // Never again for that fingerprint, however long it continues.
        assert!(g.record(f()).is_none());
        assert!(g.record(f()).is_none());
    }

    #[test]
    fn the_nudge_names_the_threshold_that_was_reached() {
        let mut g = StuckGuard::with_threshold(5);
        let f = || fp("bash", json!({"command": "ls"}), "a b c");
        for _ in 0..4 {
            assert!(g.record(f()).is_none());
        }
        let nudge = g.record(f()).unwrap();
        assert!(nudge.contains("the 5th identical call"), "{nudge}");
        assert!(stuck_nudge(3).contains("the third identical call"));
        assert!(stuck_nudge(12).contains("12th") && stuck_nudge(22).contains("22nd"));
    }

    #[test]
    fn same_call_with_a_different_result_each_time_gets_none() {
        let mut g = StuckGuard::new();
        for i in 0..12 {
            let f = fp(
                "bash",
                json!({"command": "cargo test"}),
                &format!("run {i}"),
            );
            assert!(g.record(f).is_none());
        }
    }

    #[test]
    fn a_second_different_repeated_call_gets_its_own_nudge() {
        let mut g = StuckGuard::new();
        let a = || fp("read", json!({"path": "a"}), "x");
        let b = || fp("read", json!({"path": "b"}), "y");
        g.record(a());
        g.record(a());
        assert!(g.record(a()).is_some());
        g.record(b());
        g.record(b());
        assert!(g.record(b()).is_some());
    }

    #[test]
    fn an_interleaved_call_breaks_the_streak() {
        let mut g = StuckGuard::new();
        let a = || fp("read", json!({"path": "a"}), "x");
        g.record(a());
        g.record(a());
        g.record(fp("read", json!({"path": "b"}), "y"));
        assert!(g.record(a()).is_none());
    }

    #[test]
    fn the_nudge_never_ends_the_run_it_is_text_only() {
        // The guard has no stop signal: its only output is a nudge string.
        let mut g = StuckGuard::new();
        let f = || fp("bash", json!({}), "r");
        let outs: Vec<_> = (0..50).map(|_| g.record(f())).collect();
        assert_eq!(outs.iter().filter(|o| o.is_some()).count(), 1);
    }

    #[test]
    fn the_same_long_output_stored_under_two_names_is_the_same_result() {
        let dir = tempfile::tempdir().unwrap();
        let sandbox = ish_caps::LocalSandbox::new(dir.path().to_str().unwrap())
            .with_output_dir(dir.path().join("outputs"));
        let stored = |text: &str| sandbox.store_and_cap("t", text.as_bytes()).unwrap().0;
        let long = "x".repeat(20_000);
        let (first, second) = (stored(&long), stored(&long));
        assert_ne!(first, second, "each call has its own file");
        let of = |result: &str| fp("bash", json!({}), result);
        assert_eq!(of(&first), of(&second));
        // the two differ only in what was cut away
        let mut middle = long.clone();
        middle.replace_range(10_000..10_001, "y");
        assert_ne!(of(&first), of(&stored(&middle)));
    }
}
