//! Who may run a status-lookup side effect, and for how long.
//!
//! The worker told to run such a side effect holds it under a claim: an owner token and a short
//! lease in the store. A heartbeat thread of the store renews the lease while the worker runs, so
//! the claim of a live worker does not run out, and that of a process that is gone runs out soon.
//! Every write of a claim is conditional on its token, so a worker that was replaced cannot record
//! over the one that replaced it.

use super::*;
use crate::connector::StorageConnector;
use parking_lot::Condvar;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Weak;
use std::time::Duration;

/// How long a claim lasts after it was last renewed.
pub(super) const LEASE_SECONDS: f64 = 60.0;
/// How often a held claim is renewed. A renewal that fails is tried again at every tick.
const RENEW_SECONDS: f64 = 15.0;
/// How often the heartbeat looks for claims to renew.
const TICK: Duration = Duration::from_secs(1);
/// How often a conditional write of a connector record is tried while renewals move its revision.
const WRITE_ATTEMPTS: usize = 16;

pub(super) type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;

fn unix_seconds() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64 / 1000.0
}

/// A claim this store was given and has not finished.
#[derive(Clone)]
struct Claim {
    owner: String,
    /// Whether the worker is still taken to be running, so the heartbeat renews the lease.
    renewing: bool,
    renew_at: f64,
    failing: bool,
}

#[derive(Default)]
struct State {
    claims: HashMap<String, Claim>,
    /// The heartbeat, while there is a claim to renew.
    thread: Option<std::thread::JoinHandle<()>>,
    running: bool,
    closed: bool,
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    clock: Clock,
    tick: Duration,
}

/// The claims of one store, shared by its clones. Dropping the last one stops the heartbeat.
pub(super) struct Claims {
    shared: Arc<Shared>,
}

/// The store a heartbeat writes to. It does not keep the store open.
#[derive(Clone)]
pub(super) enum WeakBackend {
    Sqlite(Weak<Mutex<Connection>>),
    Connector(Weak<dyn StorageConnector>),
}

enum Renewal {
    Renewed,
    /// The claim is over: finished, replaced, or the intent was moved on.
    Over,
    /// Another write came in between; try again at the next tick.
    Again,
}

impl Default for Claims {
    fn default() -> Self {
        Self::with_timing(Arc::new(unix_seconds), TICK)
    }
}

impl Claims {
    pub(super) fn with_timing(clock: Clock, tick: Duration) -> Self {
        Self {
            shared: Arc::new(Shared {
                state: Mutex::new(State::default()),
                wake: Condvar::new(),
                clock,
                tick,
            }),
        }
    }

    pub(super) fn now(&self) -> f64 {
        (self.shared.clock)()
    }

    /// The token of the claim of `intent_id` this store holds.
    pub(super) fn owner(&self, intent_id: &str) -> Option<String> {
        let state = self.shared.state.lock();
        state.claims.get(intent_id).map(|claim| claim.owner.clone())
    }

    /// The token under which a worker of this store is still taken to be running `intent_id`.
    fn running_owner(&self, intent_id: &str) -> Option<String> {
        let state = self.shared.state.lock();
        let claim = state.claims.get(intent_id).filter(|claim| claim.renewing)?;
        Some(claim.owner.clone())
    }

    /// Renew the claim just written to the store until it is finished.
    pub(super) fn hold(
        &self,
        backend: WeakBackend,
        diagnostics: Arc<Mutex<PersistenceDiagnostics>>,
        intent_id: &str,
        owner: &str,
    ) {
        let renew_at = self.now() + RENEW_SECONDS;
        let mut state = self.shared.state.lock();
        state.claims.insert(
            intent_id.to_string(),
            Claim {
                owner: owner.to_string(),
                renewing: true,
                renew_at,
                failing: false,
            },
        );
        if state.running {
            return;
        }
        let shared = self.shared.clone();
        let spawned = std::thread::Builder::new()
            .name("ish-side-effect-lease".into())
            .spawn(move || heartbeat(&shared, &backend, &diagnostics));
        // Without a thread the lease is not renewed; the next claim tries to start one again.
        if let Ok(thread) = spawned {
            state.running = true;
            state.thread = Some(thread);
        }
    }

    /// The worker is not running any more: stop renewing. The token is kept, so that a later
    /// finish is still checked against it.
    pub(super) fn stop_renewing(&self, intent_id: &str) {
        if let Some(claim) = self.shared.state.lock().claims.get_mut(intent_id) {
            claim.renewing = false;
        }
        self.shared.wake.notify_all();
    }

    /// The claim `owner` was finished.
    pub(super) fn forget(&self, intent_id: &str, owner: &str) {
        let mut state = self.shared.state.lock();
        if state
            .claims
            .get(intent_id)
            .is_some_and(|claim| claim.owner == owner)
        {
            state.claims.remove(intent_id);
        }
        self.shared.wake.notify_all();
    }

    /// Whether the heartbeat thread is there.
    #[cfg(test)]
    pub(super) fn beating(&self) -> impl Fn() -> bool {
        let shared = self.shared.clone();
        move || shared.state.lock().running
    }

    /// Stop the heartbeat. `wait` for it when its writes cannot call the host: a host callback
    /// may need the very thread that closes the store.
    pub(super) fn close(&self, wait: bool) {
        let thread = {
            let mut state = self.shared.state.lock();
            state.closed = true;
            state.thread.take()
        };
        self.shared.wake.notify_all();
        if let Some(thread) = thread.filter(|_| wait) {
            if thread.thread().id() != std::thread::current().id() {
                let _ = thread.join();
            }
        }
    }
}

fn heartbeat(shared: &Shared, backend: &WeakBackend, diagnostics: &Mutex<PersistenceDiagnostics>) {
    let mut state = shared.state.lock();
    let over = |state: &State| state.closed || !state.claims.values().any(|claim| claim.renewing);
    loop {
        if !over(&state) {
            shared.wake.wait_for(&mut state, shared.tick);
        }
        if over(&state) {
            state.running = false;
            return;
        }
        let now = (shared.clock)();
        let due: Vec<(String, String)> = state
            .claims
            .iter()
            .filter(|(_, claim)| claim.renewing && claim.renew_at <= now)
            .map(|(id, claim)| (id.clone(), claim.owner.clone()))
            .collect();
        for (intent_id, owner) in due {
            if state.closed {
                break;
            }
            let now = (shared.clock)();
            let renewal = parking_lot::MutexGuard::unlocked(&mut state, || {
                renew(backend, &intent_id, &owner, now + LEASE_SECONDS)
            });
            let Some(claim) = state
                .claims
                .get_mut(&intent_id)
                .filter(|claim| claim.owner == owner)
            else {
                continue;
            };
            match renewal {
                Ok(Renewal::Renewed) => {
                    claim.renew_at = now + RENEW_SECONDS;
                    claim.failing = false;
                }
                Ok(Renewal::Over) => claim.renewing = false,
                Ok(Renewal::Again) => {}
                Err(error) => {
                    if !std::mem::replace(&mut claim.failing, true) {
                        let mut diagnostics = diagnostics.lock();
                        if diagnostics.entries.len() >= diagnostics.capacity {
                            diagnostics.entries.pop_front();
                        }
                        diagnostics.entries.push_back(json!({
                            "operation": "side_effect.lease.renew",
                            "error_type": "PersistenceError",
                            "message": error.chars().take(1000).collect::<String>(),
                            "timestamp": now,
                        }));
                    }
                }
            }
        }
    }
}

/// Move the lease of `intent_id` to `until`, only while `owner` holds it and the intent is running.
fn renew(
    backend: &WeakBackend,
    intent_id: &str,
    owner: &str,
    until: f64,
) -> Result<Renewal, String> {
    match backend {
        WeakBackend::Sqlite(connection) => {
            let Some(connection) = connection.upgrade() else {
                return Ok(Renewal::Over);
            };
            let changed = connection
                .lock()
                .execute(
                    "UPDATE side_effect_leases SET lease_until = ?1 WHERE intent_id = ?2 AND owner = ?3 AND released = 0
                     AND EXISTS (SELECT 1 FROM side_effect_intents WHERE intent_id = ?2 AND status IN ('committed_intent', 'executed'))",
                    params![until, intent_id, owner],
                )
                .map_err(|error| error.to_string())?;
            Ok(match changed {
                0 => Renewal::Over,
                _ => Renewal::Renewed,
            })
        }
        WeakBackend::Connector(connector) => {
            let Some(connector) = connector.upgrade() else {
                return Ok(Renewal::Over);
            };
            let Some(mut record) = connector.get("side_effect_intents", intent_id)? else {
                return Ok(Renewal::Over);
            };
            let lease = Lease::of(&record);
            if lease.owner.as_deref() != Some(owner) || lease.released || !is_running(&record) {
                return Ok(Renewal::Over);
            }
            let revision = revision_of(&record);
            record["lease_until"] = json!(until);
            record["revision"] = json!(connector_backend::next_revision(revision)?);
            Ok(
                match connector.put_if("side_effect_intents", intent_id, record, Some(revision))? {
                    true => Renewal::Renewed,
                    false => Renewal::Again,
                },
            )
        }
    }
}

/// The claim written on a connector's intent record.
struct Lease {
    until: Option<f64>,
    owner: Option<String>,
    released: bool,
    replaced: bool,
}

impl Lease {
    fn of(record: &Value) -> Self {
        let flag = |name: &str| record.get(name).and_then(Value::as_bool) == Some(true);
        Self {
            until: record.get("lease_until").and_then(Value::as_f64),
            owner: record
                .get("lease_owner")
                .and_then(Value::as_str)
                .map(str::to_owned),
            released: flag("lease_released"),
            replaced: flag("lease_replaced"),
        }
    }
}

fn revision_of(record: &Value) -> u64 {
    record.get("revision").and_then(Value::as_u64).unwrap_or(1)
}

fn status_of(record: &Value) -> Option<&str> {
    record.get("status").and_then(Value::as_str)
}

fn is_running(record: &Value) -> bool {
    matches!(status_of(record), Some("committed_intent" | "executed"))
}

/// Write a new claim of `owner` on a connector record. It replaces a worker when the claim before
/// it was never finished.
pub(super) fn claim_record(record: &mut Value, owner: &str, now: f64) {
    let lease = Lease::of(record);
    record["lease_replaced"] = json!(lease.replaced || (lease.owner.is_some() && !lease.released));
    record["lease_owner"] = json!(owner);
    record["lease_released"] = json!(false);
    record["lease_until"] = json!(now + LEASE_SECONDS);
}

/// [`claim_record`] for SQLite, in the transaction that moves the intent.
pub(super) fn claim_row(
    conn: &Connection,
    intent_id: &str,
    owner: &str,
    now: f64,
) -> Result<(), rusqlite::Error> {
    conn.execute(
        "INSERT INTO side_effect_leases (intent_id, lease_until, owner) VALUES (?1, ?2, ?3)
         ON CONFLICT(intent_id) DO UPDATE SET lease_until = excluded.lease_until, owner = excluded.owner,
         replaced = replaced OR released = 0, released = 0",
        params![intent_id, now + LEASE_SECONDS, owner],
    )?;
    Ok(())
}

pub(super) fn new_owner() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// The refusal of a result from a worker whose claim is not the intent's.
pub(super) fn taken_over(intent_id: &str) -> DurabilityError {
    DurabilityError::WorkflowClaimResolution(format!(
        "Side-effect intent '{intent_id}' was taken over by another worker; this result is not recorded"
    ))
}

/// Why `caller` (the token this store holds, if any) may not record on a claim of `owner`.
fn refusal(
    intent_id: &str,
    caller: Option<&str>,
    owner: Option<&str>,
    released: bool,
    replaced: bool,
) -> Option<DurabilityError> {
    let refused = match (caller, owner) {
        (_, None) => false,
        (Some(caller), Some(owner)) => caller != owner,
        // A caller without a claim may be the worker that was replaced.
        (None, Some(_)) => replaced && !released,
    };
    refused.then(|| taken_over(intent_id))
}

impl SqliteWalLogger {
    pub(super) fn weak_backend(&self) -> WeakBackend {
        match &self.backend {
            WalBackend::Sqlite(connection) => WeakBackend::Sqlite(Arc::downgrade(connection)),
            WalBackend::Connector(connector) => WeakBackend::Connector(Arc::downgrade(connector)),
        }
    }

    /// Renew the claim of `owner`, just written to the store, until it is finished.
    pub(super) fn hold_claim(&self, intent_id: &str, owner: &str) {
        self.claims.hold(
            self.weak_backend(),
            self.diagnostics.clone(),
            intent_id,
            owner,
        );
    }

    /// Take the retry that a missed status lookup allows: the intent becomes `executed`, claimed
    /// by this caller, whose token is answered. `None` when a worker may still be running it: the
    /// one first told to (`committed_intent`) or an earlier retry (`executed`), while its lease
    /// lasts or while it runs in this process on this store.
    pub(super) fn authorize_retry(
        &self,
        intent_id: &str,
    ) -> Result<Option<String>, DurabilityError> {
        self.flush()?;
        let now = self.claims.now();
        let running = self.claims.running_owner(intent_id);
        let owner = new_owner();
        if let Some(connector) = self.storage_connector() {
            let Some(mut record) = connector
                .get("side_effect_intents", intent_id)
                .map_err(DurabilityError::Connector)?
            else {
                return Ok(None);
            };
            let lease = Lease::of(&record);
            let held_here = is_running(&record)
                && running.is_some()
                && running.as_deref() == lease.owner.as_deref();
            let open = !held_here
                && match status_of(&record) {
                    Some("pending_intent" | "failed") => true,
                    Some("committed_intent") => lease.until.is_none_or(|until| until < now),
                    // Without a lease, what says it was executed is not a retry that was given up.
                    Some("executed") => lease.until.is_some_and(|until| until < now),
                    _ => false,
                };
            if !open {
                return Ok(None);
            }
            let revision = revision_of(&record);
            record["status"] = json!("executed");
            record["updated_at"] = json!(now);
            claim_record(&mut record, &owner, now);
            record["revision"] =
                json!(connector_backend::next_revision(revision)
                    .map_err(DurabilityError::Connector)?);
            let taken = connector
                .put_if("side_effect_intents", intent_id, record, Some(revision))
                .map_err(DurabilityError::Connector)?;
            if !taken {
                return Ok(None);
            }
        } else {
            let mut conn = self
                .sqlite_connection()
                .expect("connector path handled before SQLite access")
                .lock();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let changed = tx.execute(
                "UPDATE side_effect_intents SET status = 'executed', updated_at = ?1 WHERE intent_id = ?2 AND (
                     status IN ('pending_intent', 'failed')
                     OR (status = 'committed_intent' AND NOT EXISTS (SELECT 1 FROM side_effect_leases WHERE intent_id = ?2 AND (lease_until >= ?1 OR owner = ?3)))
                     OR (status = 'executed' AND EXISTS (SELECT 1 FROM side_effect_leases WHERE intent_id = ?2 AND lease_until < ?1 AND owner IS NOT ?3)))",
                params![now, intent_id, running],
            )?;
            if changed != 1 {
                return Ok(None);
            }
            claim_row(&tx, intent_id, &owner, now)?;
            tx.commit()?;
        }
        self.hold_claim(intent_id, &owner);
        Ok(Some(owner))
    }

    /// Record the outcome of a status-lookup side effect in one conditional write, unless the
    /// claim was taken over. A worker that shows its `claim_token` must hold the intent's claim;
    /// one that does not is taken to hold the claim of this store.
    pub(super) fn finish_claimed_side_effect(
        &self,
        intent_id: &str,
        claim_token: Option<&str>,
        status: SideEffectStatus,
        result_json: Option<&str>,
        error_message: Option<&str>,
    ) -> Result<(), DurabilityError> {
        let started = std::time::Instant::now();
        self.flush()?;
        let now = self.claims.now();
        let held = match claim_token {
            Some(_) => None,
            None => self.claims.owner(intent_id),
        };
        let caller = claim_token.or(held.as_deref());
        let refused = |owner: Option<&str>, released, replaced| match claim_token {
            Some(token) => (owner != Some(token)).then(|| taken_over(intent_id)),
            None => refusal(intent_id, caller, owner, released, replaced),
        };
        let allowed = |current: &str| {
            matches!(current, "committed_intent" | "executed")
                || (status == SideEffectStatus::Completed
                    && current == "manual_reconciliation_required")
        };
        let moved_on = |current: &str| {
            DurabilityError::WorkflowClaimResolution(format!(
                "Side-effect intent '{intent_id}' cannot be completed from status {:?}",
                parse_side_effect_status(current)
            ))
        };
        if let Some(connector) = self.storage_connector() {
            let mut attempts = 0;
            loop {
                let mut record = connector
                    .get("side_effect_intents", intent_id)
                    .map_err(DurabilityError::Connector)?
                    .ok_or_else(|| moved_on(""))?;
                let lease = Lease::of(&record);
                if let Some(error) = refused(lease.owner.as_deref(), lease.released, lease.replaced)
                {
                    return Err(error);
                }
                let current = status_of(&record).unwrap_or_default();
                if !allowed(current) {
                    return Err(moved_on(current));
                }
                let revision = revision_of(&record);
                record["status"] = json!(side_effect_status_name(status));
                if let Some(result_json) = result_json {
                    record["result_json"] = json!(result_json);
                }
                if let Some(error_message) = error_message {
                    record["error_message"] = json!(error_message);
                }
                record["updated_at"] = json!(now);
                record["lease_released"] = json!(true);
                record["revision"] = json!(connector_backend::next_revision(revision)
                    .map_err(DurabilityError::Connector)?);
                if connector
                    .put_if("side_effect_intents", intent_id, record, Some(revision))
                    .map_err(DurabilityError::Connector)?
                {
                    break;
                }
                attempts += 1;
                if attempts == WRITE_ATTEMPTS {
                    return Err(DurabilityError::Connector(format!(
                        "side-effect intent revision conflict for '{intent_id}'"
                    )));
                }
            }
        } else {
            let mut conn = self
                .sqlite_connection()
                .expect("connector path handled before SQLite access")
                .lock();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let lease: Option<(String, bool, bool)> = tx
                .query_row(
                    "SELECT owner, released, replaced FROM side_effect_leases WHERE intent_id = ?1",
                    params![intent_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            let (owner, released, replaced) = match lease {
                Some((owner, released, replaced)) => (Some(owner), released, replaced),
                None => (None, false, false),
            };
            if let Some(error) = refused(owner.as_deref(), released, replaced) {
                return Err(error);
            }
            let current: String = tx.query_row(
                "SELECT status FROM side_effect_intents WHERE intent_id = ?1",
                params![intent_id],
                |row| row.get(0),
            )?;
            if !allowed(&current) {
                return Err(moved_on(&current));
            }
            tx.execute(
                "UPDATE side_effect_intents SET status = ?1, result_json = COALESCE(?2, result_json), error_message = COALESCE(?3, error_message), updated_at = ?4 WHERE intent_id = ?5",
                params![side_effect_status_name(status), result_json, error_message, now, intent_id],
            )?;
            tx.execute(
                "UPDATE side_effect_leases SET released = 1 WHERE intent_id = ?1",
                params![intent_id],
            )?;
            tx.commit()?;
        }
        if let Some(caller) = caller {
            self.claims.forget(intent_id, caller);
        }
        let _ = self.record_commit_latency(started.elapsed().as_secs_f64() * 1000.0);
        Ok(())
    }
}
