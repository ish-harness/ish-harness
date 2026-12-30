//! Claims of status-lookup side effects, with a clock the test moves.

use super::side_effect_leases::{Claims, LEASE_SECONDS};
use super::*;
use crate::connector::{InMemoryStorageConnector, StorageConnector};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// A heartbeat that looks at the test's clock all the time.
const BEATING: Duration = Duration::from_millis(1);
/// A worker whose heartbeat does not come round: a stopped or stalled process.
const STALLED: Duration = Duration::from_secs(3600);

#[derive(Clone)]
struct Time(Arc<Mutex<f64>>);

impl Time {
    fn pass(&self, seconds: f64) {
        *self.0.lock() += seconds;
    }

    fn now(&self) -> f64 {
        *self.0.lock()
    }
}

/// The host's record store, which can fail or take another write in between.
#[derive(Default)]
struct Host {
    records: InMemoryStorageConnector,
    failures: AtomicUsize,
    interleaved: AtomicUsize,
}

impl Host {
    fn take(counter: &AtomicUsize) -> bool {
        let left = counter.load(Ordering::SeqCst);
        counter.store(left.saturating_sub(1), Ordering::SeqCst);
        left > 0
    }
}

impl StorageConnector for Host {
    fn get(&self, collection: &str, key: &str) -> Result<Option<Value>, String> {
        self.records.get(collection, key)
    }
    fn put(&self, collection: &str, key: &str, record: Value) -> Result<(), String> {
        self.records.put(collection, key, record)
    }
    fn put_if(
        &self,
        collection: &str,
        key: &str,
        record: Value,
        expected_revision: Option<u64>,
    ) -> Result<bool, String> {
        if Self::take(&self.failures) {
            return Err("database is locked".into());
        }
        if Self::take(&self.interleaved) {
            let mut current = self.records.get(collection, key)?.unwrap();
            current["revision"] = serde_json::json!(current["revision"].as_u64().unwrap() + 1);
            self.records.put(collection, key, current)?;
        }
        self.records
            .put_if(collection, key, record, expected_revision)
    }
    fn query(
        &self,
        collection: &str,
        filters: &BTreeMap<String, Value>,
        order_by: Option<&str>,
        descending: bool,
        limit: Option<usize>,
    ) -> Result<Vec<Value>, String> {
        self.records
            .query(collection, filters, order_by, descending, limit)
    }
    fn delete(&self, collection: &str, key: &str) -> Result<bool, String> {
        self.records.delete(collection, key)
    }
}

enum Store {
    File(tempfile::TempDir),
    Host(Arc<Host>),
}

impl Store {
    fn both() -> [(Store, Time); 2] {
        let time = || Time(Arc::new(Mutex::new(1_000_000.0)));
        [
            (Store::File(tempfile::tempdir().unwrap()), time()),
            (Store::Host(Arc::default()), time()),
        ]
    }

    /// A handle on the store, as a process of its own would open it.
    fn open(&self, time: &Time, tick: Duration) -> SqliteWalLogger {
        let mut logger = match self {
            Store::File(directory) => {
                SqliteWalLogger::new(directory.path().join("leases.sqlite")).unwrap()
            }
            Store::Host(host) => SqliteWalLogger::from_connector(
                host.clone(),
                WalMode::DiskSync,
                16,
                OverflowPolicy::Reject,
            ),
        };
        let clock = time.clone();
        logger.claims = Arc::new(SideEffectClaims {
            claims: Claims::with_timing(Arc::new(move || clock.now()), tick),
            wait_on_close: !logger.is_connector_backed(),
        });
        logger
    }
}

fn intent() -> SideEffectIntent {
    SideEffectIntent::pending(
        "i",
        "step",
        "key",
        "tool",
        "{}",
        CapabilityTier::StatusLookup,
    )
}

fn lease_until(logger: &SqliteWalLogger) -> f64 {
    match logger.storage_connector() {
        Some(connector) => connector.get("side_effect_intents", "i").unwrap().unwrap()
            ["lease_until"]
            .as_f64()
            .unwrap(),
        None => logger
            .sqlite_connection()
            .unwrap()
            .lock()
            .query_row("SELECT lease_until FROM side_effect_leases", [], |row| {
                row.get(0)
            })
            .unwrap(),
    }
}

fn eventually(what: &str, done: impl Fn() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < Duration::from_secs(10), "no {what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Let `seconds` pass in steps a heartbeat keeps up with.
fn run_for(time: &Time, seconds: u32, watching: &SqliteWalLogger) {
    for _ in 0..seconds / 20 {
        time.pass(20.0);
        eventually("renewal", || {
            lease_until(watching) == time.now() + LEASE_SECONDS
        });
    }
}

fn miss(logger: &SqliteWalLogger) -> Result<SideEffectPreparation, DurabilityError> {
    logger.resolve_side_effect_status_lookup("i", Ok(None))
}

fn assert_held(outcome: Result<SideEffectPreparation, DurabilityError>) {
    let error = outcome.expect_err("a second worker may run it");
    assert!(error.to_string().contains("held by a worker"), "{error}");
}

fn assert_taken(outcome: Result<(), DurabilityError>) {
    let error = outcome.expect_err("recorded over another worker");
    assert!(error.to_string().contains("taken over"), "{error}");
}

fn assert_runs(outcome: Result<SideEffectPreparation, DurabilityError>) {
    assert!(
        matches!(outcome, Ok(SideEffectPreparation::Execute { .. })),
        "{outcome:?}"
    );
}

fn stored(logger: &SqliteWalLogger) -> (SideEffectStatus, Option<String>) {
    let intent = logger.get_intent("i").unwrap().unwrap();
    (intent.status, intent.result_json)
}

#[test]
fn a_tool_running_longer_than_the_lease_keeps_it() {
    for (store, time) in Store::both() {
        let first = store.open(&time, BEATING);
        let second = store.open(&time, BEATING);
        let outcome = first.execute_transactional_side_effect(
            &mut intent(),
            |_| {
                run_for(&time, 600, &second);
                let other = second.execute_transactional_side_effect(
                    &mut intent(),
                    |_| panic!("the tool ran twice"),
                    Some(|_: &str| Ok(None)),
                );
                assert!(other.is_err(), "{other:?}");
                Ok("1".into())
            },
            None::<fn(&str) -> Result<Option<String>, String>>,
        );
        assert_eq!(outcome.unwrap(), "1");
        eventually("end of the heartbeat", || !first.claims.beating()());
    }
}

#[test]
fn the_lease_of_a_retry_is_renewed_too() {
    for (store, time) in Store::both() {
        let first = store.open(&time, STALLED);
        first.prepare_transactional_side_effect(&intent()).unwrap();
        first
            .finish_transactional_side_effect("i", None, Err("timed out"))
            .unwrap();
        let retrying = store.open(&time, BEATING);
        let other = store.open(&time, BEATING);
        assert_runs(miss(&retrying));
        run_for(&time, 120, &other);
        assert_held(miss(&other));
    }
}

#[test]
fn a_crashed_worker_is_taken_over_after_the_lease() {
    for (store, time) in Store::both() {
        let first = store.open(&time, BEATING);
        first.prepare_transactional_side_effect(&intent()).unwrap();
        let beating = first.claims.beating();
        drop(first);
        eventually("end of the heartbeat", || !beating());
        if let Store::Host(host) = &store {
            eventually("release of the host's store", || {
                Arc::strong_count(host) == 1
            });
        }
        let next = store.open(&time, STALLED);
        // About a minute, not longer.
        time.pass(59.0);
        assert_held(miss(&next));
        time.pass(2.0);
        assert_runs(miss(&next));
    }
}

#[test]
fn a_worker_that_lost_its_lease_cannot_record() {
    for (store, time) in Store::both() {
        let stalled = store.open(&time, STALLED);
        stalled
            .prepare_transactional_side_effect(&intent())
            .unwrap();
        time.pass(LEASE_SECONDS + 1.0);
        let next = store.open(&time, STALLED);
        assert_runs(miss(&next));
        assert_taken(stalled.finish_transactional_side_effect("i", None, Ok("\"old\"")));
        assert_taken(stalled.finish_transactional_side_effect("i", None, Err("old")));
        // Nor after it opened the store again, when it has no token to show.
        let reopened = store.open(&time, STALLED);
        assert_taken(reopened.finish_transactional_side_effect("i", None, Ok("\"old\"")));
        assert_eq!(stored(&next), (SideEffectStatus::Executed, None));
        next.finish_transactional_side_effect("i", None, Ok("\"new\""))
            .unwrap();
        assert!(stalled
            .finish_transactional_side_effect("i", None, Ok("\"old\""))
            .is_err());
        assert_eq!(
            stored(&next),
            (SideEffectStatus::Completed, Some("\"new\"".into()))
        );
    }
}

#[test]
fn workers_sharing_a_store_handle_are_fenced() {
    for (store, time) in Store::both() {
        let store_handle = store.open(&time, STALLED);
        let shared = store_handle.clone();
        // While the handle's worker has not finished, a stalled heartbeat does not give it away.
        store_handle
            .prepare_transactional_side_effect(&intent())
            .unwrap();
        time.pass(LEASE_SECONDS * 10.0);
        assert_held(miss(&shared));
        shared
            .finish_transactional_side_effect("i", None, Err("timed out"))
            .unwrap();

        // A run keeps its own token: set to failed and retried under it, it records nothing.
        let outcome = store_handle.execute_transactional_side_effect(
            &mut intent(),
            |_| {
                shared
                    .update_intent_status("i", SideEffectStatus::Failed, None, None)
                    .unwrap();
                assert_runs(miss(&shared));
                Ok("\"old\"".into())
            },
            Some(|_: &str| Ok(None)),
        );
        assert_taken(outcome.map(|_| ()));
        shared
            .finish_transactional_side_effect("i", None, Ok("\"new\""))
            .unwrap();
        assert_eq!(stored(&shared).1.as_deref(), Some("\"new\""));
    }
}

#[test]
fn an_abandoned_claim_is_given_up_by_setting_the_intent_to_failed() {
    for (store, time) in Store::both() {
        let abandoned = store.open(&time, BEATING);
        let other = store.open(&time, STALLED);
        abandoned
            .prepare_transactional_side_effect(&intent())
            .unwrap();
        run_for(&time, 600, &other);
        assert_held(miss(&other));
        other
            .update_intent_status("i", SideEffectStatus::Failed, None, None)
            .unwrap();
        time.pass(20.0);
        eventually("end of the heartbeat", || !abandoned.claims.beating()());
        assert_runs(miss(&other));
    }
}

#[test]
fn a_renewal_that_fails_is_tried_again_and_other_writes_pass_it() {
    let host = Arc::new(Host::default());
    let store = Store::Host(host.clone());
    let time = Time(Arc::new(Mutex::new(1_000_000.0)));
    let worker = store.open(&time, BEATING);
    worker.prepare_transactional_side_effect(&intent()).unwrap();
    host.failures.store(5, Ordering::SeqCst);
    run_for(&time, 20, &worker);
    assert_eq!(host.failures.load(Ordering::SeqCst), 0);
    assert_eq!(
        worker.diagnostics()[0]["operation"],
        "side_effect.lease.renew"
    );
    // A renewal between the read and the write of a status update or a finish.
    host.interleaved.store(1, Ordering::SeqCst);
    worker
        .update_intent_status("i", SideEffectStatus::Executed, None, None)
        .unwrap();
    host.interleaved.store(1, Ordering::SeqCst);
    worker
        .finish_transactional_side_effect("i", None, Ok("1"))
        .unwrap();
    assert_eq!(stored(&worker).1.as_deref(), Some("1"));
}

fn token(outcome: Result<SideEffectPreparation, DurabilityError>) -> String {
    match outcome.unwrap() {
        SideEffectPreparation::Execute {
            claim_token: Some(token),
            ..
        } => token,
        other => panic!("no claim was given: {other:?}"),
    }
}

#[test]
fn a_worker_replaced_on_the_same_store_handle_is_refused_by_its_claim_token() {
    for (store, time) in Store::both() {
        let handle = store.open(&time, STALLED);
        let first = token(handle.prepare_transactional_side_effect(&intent()));
        // The first worker still runs when the intent is given up and claimed again.
        handle
            .update_intent_status("i", SideEffectStatus::Failed, None, None)
            .unwrap();
        let second = token(miss(&handle));
        assert_ne!(first, second);
        assert_taken(handle.finish_transactional_side_effect("i", Some(&first), Ok("\"old\"")));
        assert_taken(handle.finish_transactional_side_effect("i", Some(&first), Err("old")));
        assert_eq!(stored(&handle), (SideEffectStatus::Executed, None));
        // The claim of the second worker is still renewed and is what its token records on.
        handle
            .finish_transactional_side_effect("i", Some(&second), Ok("\"new\""))
            .unwrap();
        assert!(handle
            .finish_transactional_side_effect("i", Some(&first), Ok("\"old\""))
            .is_err());
        assert_eq!(
            stored(&handle),
            (SideEffectStatus::Completed, Some("\"new\"".into()))
        );
    }
}

#[test]
fn a_token_that_was_not_given_records_nothing() {
    for (store, time) in Store::both() {
        let handle = store.open(&time, STALLED);
        let irreversible =
            SideEffectIntent::pending("n", "step", "other", "tool", "{}", CapabilityTier::Neither);
        let prepared = handle
            .prepare_transactional_side_effect(&irreversible)
            .unwrap();
        assert!(matches!(
            prepared,
            SideEffectPreparation::Execute {
                claim_token: None,
                ..
            }
        ));
        assert_taken(handle.finish_transactional_side_effect("n", Some("made-up"), Ok("1")));
        handle
            .finish_transactional_side_effect("n", None, Ok("1"))
            .unwrap();
        // Nor on a status-lookup intent that was committed by hand, which nobody claimed.
        handle.persist_intent(&intent()).unwrap();
        handle
            .update_intent_status("i", SideEffectStatus::CommittedIntent, None, None)
            .unwrap();
        assert_taken(handle.finish_transactional_side_effect("i", Some("made-up"), Ok("1")));
        handle
            .finish_transactional_side_effect("i", None, Ok("1"))
            .unwrap();
    }
}
