use super::handles::{EvalRunState, UniversalHandleRegistry};
use crate::protocols::{
    aggregate_eval_results, evaluate_case_assertions, evaluate_case_execution_failure,
    evaluate_case_result, evaluate_case_suite, validate_eval_cases,
};
use serde_json::{json, Value};

const MAX_ACTIVE_EVAL_TIMERS: usize = 16_384;
const EVAL_TIMER_RETENTION: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);
const MAX_ACTIVE_EVAL_RUNS: usize = 4_096;
const EVAL_RUN_RETENTION: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

fn start_eval_timer(reg: &UniversalHandleRegistry) -> Result<String, String> {
    let now = std::time::Instant::now();
    reg.eval_timers
        .retain(|_, started| started.elapsed() < EVAL_TIMER_RETENTION);
    if reg.eval_timers.len() >= MAX_ACTIVE_EVAL_TIMERS {
        return Err("Too many active evaluation case timers".into());
    }
    let handle = format!("evaltimer_{}", uuid::Uuid::new_v4().simple());
    reg.eval_timers.insert(handle.clone(), now);
    Ok(handle)
}

/// The handle in `member`; `None` when it is absent or null. Anything but text is refused: read as absent,
/// the result would be recorded outside the run it names, or without its timer.
fn named_handle<'a>(args: &'a Value, member: &str) -> Result<Option<&'a str>, String> {
    match args.get(member) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(handle)) => Ok(Some(handle)),
        Some(_) => Err(super::invalid_argument(format!(
            "{member} must be a string"
        ))),
    }
}

/// The timer `handle` names, taken out so that one call at a time can record with it: a call that
/// records nothing puts it back ([`record_case`]).
fn take_eval_timer(
    reg: &UniversalHandleRegistry,
    handle: &str,
) -> Result<(String, std::time::Instant), String> {
    reg.eval_timers
        .remove(handle)
        .ok_or_else(|| "Invalid or expired evaluation case timer".to_string())
}

/// `eval.run.record_case`. The timer and the assignment are used up only by a call that records its
/// case, so a failed call can be made again.
fn record_case(args: &Value, reg: &UniversalHandleRegistry) -> Result<Value, String> {
    let timer = named_handle(args, "timer_handle")?
        .map(|handle| take_eval_timer(reg, handle))
        .transpose()?;
    let duration_ms = match &timer {
        Some((_, started)) => started.elapsed().as_secs_f64() * 1_000.0,
        None => args
            .get("duration_ms")
            .and_then(Value::as_f64)
            .or_else(|| {
                args.get("agent_result")
                    .and_then(|raw| raw.get("duration_ms"))
                    .and_then(Value::as_f64)
            })
            .unwrap_or(0.0),
    };
    let recorded = record_timed_case(args, duration_ms, reg);
    if let (Err(_), Some((handle, started))) = (&recorded, timer) {
        reg.eval_timers.insert(handle, started);
    }
    recorded
}

fn next_eval_assignment(state: &mut EvalRunState) -> Option<Value> {
    if state.next_index >= state.cases.len() || state.assignments.len() >= state.concurrency {
        return None;
    }
    let index = state.next_index;
    state.next_index += 1;
    let assignment_id = format!("evalcase_{}", uuid::Uuid::new_v4().simple());
    state.assignments.insert(assignment_id.clone(), index);
    Some(json!({
        "assignment_id": assignment_id,
        "index": index,
        "case": state.cases[index],
    }))
}

fn evaluation_run_handle(reg: &UniversalHandleRegistry) -> Result<String, String> {
    let mut current = reg
        .eval_run_count
        .load(std::sync::atomic::Ordering::Acquire);
    loop {
        if current >= MAX_ACTIVE_EVAL_RUNS {
            return Err("Too many active evaluation runs".into());
        }
        match reg.eval_run_count.compare_exchange_weak(
            current,
            current + 1,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        ) {
            Ok(_) => break,
            Err(actual) => current = actual,
        }
    }
    Ok(format!("evalrun_{}", uuid::Uuid::new_v4().simple()))
}

fn release_eval_run_slot(reg: &UniversalHandleRegistry) {
    let previous = reg
        .eval_run_count
        .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    debug_assert!(previous > 0, "evaluation run slot underflow");
}

/// The shared state of a prepared run, cloned out of `eval_runs` so the map's shard guard is dropped
/// before the caller locks the state. Lock order: a run's state may be held while `eval_runs` is
/// changed (`remove`), so no `eval_runs` guard may ever be held while waiting for a run's state.
fn eval_run_state(
    reg: &UniversalHandleRegistry,
    handle: &str,
) -> Option<std::sync::Arc<parking_lot::Mutex<EvalRunState>>> {
    reg.eval_runs.get(handle).map(|state| state.value().clone())
}

/// The store `handle` names (the store itself, never a guard of the store map: see
/// [`super::handles::Stores`]).
fn store_of(
    reg: &UniversalHandleRegistry,
    handle: &str,
) -> Result<crate::persistence::SqliteWalLogger, String> {
    reg.persistence
        .get(handle)
        .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))
}

/// Opens the run again if its release unwinds, so that a panic does not leave it finishing for
/// ever. Declared after the run's state is unlocked.
struct Reopen<'a>(&'a parking_lot::Mutex<EvalRunState>);

impl Drop for Reopen<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.lock().finalizing = false;
        }
    }
}

/// The claim a run holds: its store handle, run id and owner token.
type Claim = (Option<String>, Option<String>, Option<String>);

/// Take a prepared run out of use so that its claim can be released with no lock held (the release
/// may call the host): the run is finishing until [`end_release`]. The claim it holds, if any.
fn begin_release(state: &mut EvalRunState) -> Claim {
    state.finalizing = true;
    (
        state.persistence_handle.clone(),
        state.run_id.clone(),
        state.claim_owner.clone(),
    )
}

/// The claim of a run that is over, kept until its release reaches the store.
struct EndedClaim {
    store: String,
    run_id: String,
    ended_at: std::time::Instant,
}

/// The claims of runs that are over whose release has not reached the store (in flight, failed, or
/// the store was closed first), by owner token. The next claim of such a run takes it over. One is
/// kept only for [`crate::persistence::CLAIM_LEASE`]: after that the store gives the run to the next
/// claim by itself.
fn ended_claims() -> &'static parking_lot::Mutex<std::collections::HashMap<String, EndedClaim>> {
    static ENDED: std::sync::OnceLock<
        parking_lot::Mutex<std::collections::HashMap<String, EndedClaim>>,
    > = std::sync::OnceLock::new();
    ENDED.get_or_init(Default::default)
}

/// Claim `run_id` in the store `store` names for `owner`, taking over the claim of a run of this
/// process that is over. It never waits for that run's release: the claim is made on this call, so
/// a host that serves only the calling thread serves it, and the release, landing later, releases
/// its own claim only.
fn claim_run(
    store: &str,
    logger: &crate::persistence::SqliteWalLogger,
    run_id: &str,
    claimed_at: f64,
    owner: &str,
) -> Result<(), String> {
    // The owner taken over may be of this store opened before, under another handle.
    let taken = std::cell::RefCell::new(None);
    logger.claim_eval_run_as(run_id, claimed_at, owner, &|held| {
        let ended = ended_claims().lock().contains_key(held);
        if ended {
            *taken.borrow_mut() = Some(held.to_string());
        }
        ended
    })?;
    let taken = taken.into_inner();
    ended_claims().lock().retain(|held, claim| {
        taken.as_deref() != Some(held.as_str()) && (claim.store != store || claim.run_id != run_id)
    });
    Ok(())
}

/// The claim of a run that is over stays in its store for now: the next claim of the run takes
/// it over.
fn leave_claim(store: String, run_id: String, owner: String) {
    let mut ended = ended_claims().lock();
    ended.retain(|_, claim| age(&claim.run_id, claim.ended_at) < crate::persistence::CLAIM_LEASE);
    let claim = EndedClaim {
        store,
        run_id,
        ended_at: std::time::Instant::now(),
    };
    ended.insert(owner, claim);
}

/// For a test: whether a release of a claim of `run_id` in `store` has not reached the store.
#[cfg(test)]
pub(super) fn release_is_pending(store: &str, run_id: &str) -> bool {
    ended_claims()
        .lock()
        .values()
        .any(|claim| claim.store == store && claim.run_id == run_id)
}

/// Release the claim of a run that ends with no answer from its store (closed, released by its
/// SDK object, or reaped). A store a host connector backs is called on a Rust thread of its own
/// and not waited for: the thread that ends the run may be the host thread that has to answer (a
/// JavaScript thread in a blocking call that does not serve the store), so waiting there would
/// never end. A release that fails there, or that no thread could be started for, is left to the
/// next claim of the run ([`claim_run`]). Any other store is called here, and its error is the
/// caller's.
fn release_claim(
    store: &str,
    run_id: &str,
    owner: String,
    logger: crate::persistence::SqliteWalLogger,
) -> Result<(), String> {
    if !logger.is_connector_backed() {
        logger.release_eval_run_claim_of(run_id, &owner)?;
        ended_claims().lock().remove(&owner);
        return Ok(());
    }
    leave_claim(store.to_owned(), run_id.to_owned(), owner.clone());
    let run_id = run_id.to_owned();
    super::handles::try_off_thread(move || {
        if logger.release_eval_run_claim_of(&run_id, &owner).is_ok() {
            ended_claims().lock().remove(&owner);
        }
    });
    Ok(())
}

/// The end of a release begun with [`begin_release`]: a released run leaves the registry with its
/// slot (whether it was still there), a run whose claim could not be released is open again.
fn end_release(
    reg: &UniversalHandleRegistry,
    handle: &str,
    state: &parking_lot::Mutex<EvalRunState>,
    released: bool,
) -> bool {
    if !released {
        state.lock().finalizing = false;
        return false;
    }
    end_run(reg, handle, state)
}

/// Takes an ended run out of its table and drops its pins now: another caller's reaper may still hold the run's state, and
/// a store released meanwhile must close with the call that ended the run, not when that reader lets go.
fn end_run(
    reg: &UniversalHandleRegistry,
    handle: &str,
    state: &parking_lot::Mutex<EvalRunState>,
) -> bool {
    let pins = {
        let mut state = state.lock();
        state.terminal = true;
        std::mem::take(&mut state._pins)
    };
    let removed = reg.eval_runs.remove(handle).is_some();
    if removed {
        release_eval_run_slot(reg);
        super::uses::forget(handle);
    }
    drop(pins);
    removed
}

#[cfg(test)]
thread_local! {
    /// Set by a test: what it names (a run handle, a run id) is this much older. Ages are added to,
    /// never an `Instant` moved back: one before the machine started cannot be made everywhere.
    static OLDER: std::cell::RefCell<Option<(String, std::time::Duration)>> =
        const { std::cell::RefCell::new(None) };
}

/// How long ago `since` was, for the retention of `name`.
fn age(name: &str, since: std::time::Instant) -> std::time::Duration {
    let age = since.elapsed();
    #[cfg(test)]
    let age = age
        + OLDER.with(|older| match older.borrow().as_ref() {
            Some((named, by)) if named == name => *by,
            _ => std::time::Duration::ZERO,
        });
    let _ = name;
    age
}

/// For a test: run `run` with what `name` names older by `by`.
#[cfg(test)]
fn older<T>(name: &str, by: std::time::Duration, run: impl FnOnce() -> T) -> T {
    OLDER.with(|older| *older.borrow_mut() = Some((name.to_owned(), by)));
    let out = run();
    OLDER.with(|older| *older.borrow_mut() = None);
    out
}

/// For a test: run the reaper with the prepared run `handle` old enough to be taken.
#[cfg(test)]
pub(super) fn reap_for_test(reg: &UniversalHandleRegistry, handle: &str) {
    older(handle, EVAL_RUN_RETENTION, || reap_expired_eval_runs(reg));
}

/// For a test: whether the state of the prepared run `handle` stays locked while the caller waits.
/// Another caller's reaper locks every run for an instant, which is not the caller holding it.
#[cfg(test)]
pub(super) fn run_is_locked(reg: &UniversalHandleRegistry, handle: &str) -> bool {
    eval_run_state(reg, handle).is_some_and(|state| {
        state
            .try_lock_for(std::time::Duration::from_secs(5))
            .is_none()
    })
}

fn pause_at(point: &'static str, handle: &str) {
    super::test_pause::at(point, handle);
}

fn reap_expired_eval_runs(reg: &UniversalHandleRegistry) {
    // Clone every run out first: the iterator holds a shard guard, and a closing path holds a run's
    // state while it removes the run from the map.
    let runs: Vec<_> = reg
        .eval_runs
        .iter()
        .map(|entry| (entry.key().clone(), entry.value().clone()))
        .collect();
    for (handle, state_arc) in runs {
        pause_at("reap.before_state_lock", &handle);
        let mut state = state_arc.lock();
        if age(&handle, state.created_at) < EVAL_RUN_RETENTION || state.terminal || state.finalizing
        {
            continue;
        }
        let claim = begin_release(&mut state);
        drop(state);
        let _reopen = Reopen(&state_arc);
        let released = match claim {
            (Some(persistence_handle), Some(run_id), Some(owner)) => {
                match store_of(reg, &persistence_handle) {
                    Ok(logger) => {
                        release_claim(&persistence_handle, &run_id, owner, logger).is_ok()
                    }
                    // A store closed since cannot be asked to release.
                    Err(_) => {
                        leave_claim(persistence_handle, run_id, owner);
                        true
                    }
                }
            }
            _ => true,
        };
        end_release(reg, &handle, &state_arc, released);
    }
}

/// `handle.close` of an `EvalRun`: releases the prepared run (its slot and, when a persistence claim
/// is still held, the claim) unless it is already finished or finishing. Answers whether a run was
/// released.
pub(super) fn close_eval_run(reg: &UniversalHandleRegistry, handle: &str) -> Result<bool, String> {
    let Some(state_arc) = eval_run_state(reg, handle) else {
        return Ok(false);
    };
    let mut state = state_arc.lock();
    if state.terminal || state.finalizing {
        return Ok(false);
    }
    pause_at("close.state_held", handle);
    let claim = begin_release(&mut state);
    drop(state);
    let _reopen = Reopen(&state_arc);
    pause_at("release.begun", handle);
    if let (Some(persistence_handle), Some(run_id), Some(owner)) = claim {
        match store_of(reg, &persistence_handle) {
            Ok(logger) => {
                if let Err(error) = release_claim(&persistence_handle, &run_id, owner, logger) {
                    end_release(reg, handle, &state_arc, false);
                    return Err(error);
                }
            }
            Err(_) => leave_claim(persistence_handle, run_id, owner),
        }
    }
    Ok(end_release(reg, handle, &state_arc, true))
}

/// `handle.release` of an eval run: takes the run out of the table and gives its concurrency slot
/// back; the result releases the run's claim in its store. From now the claim can be taken over, so
/// a claim made when the release returns does not find it in progress. `None` when the run is not
/// open (finished, finishing or unknown).
pub(super) fn detach_eval_run(
    reg: &'static UniversalHandleRegistry,
    handle: &str,
) -> Option<Box<dyn FnOnce() + Send>> {
    let state_arc = eval_run_state(reg, handle)?;
    // The run's pins stay with the claim's release: a store released meanwhile closes after it.
    let (claim, pins) = {
        let mut state = state_arc.lock();
        if state.terminal || state.finalizing {
            return None;
        }
        let pins = std::mem::take(&mut state._pins);
        (begin_release(&mut state), pins)
    };
    if let (Some(store), Some(run_id), Some(owner)) = &claim {
        leave_claim(store.clone(), run_id.clone(), owner.clone());
    }
    end_release(reg, handle, &state_arc, true);
    let held = handle.to_string();
    Some(Box::new(move || {
        pause_at("release.begun", &held);
        if let (Some(store), Some(run_id), Some(owner)) = claim {
            // A release that fails, or a store closed since, leaves the claim to the next one of the run.
            if let Ok(logger) = store_of(reg, &store) {
                let _ = release_claim(&store, &run_id, owner, logger);
            }
        }
        drop(pins);
    }))
}

fn unix_time_seconds() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

fn record_timed_case(
    args: &Value,
    duration_ms: f64,
    reg: &UniversalHandleRegistry,
) -> Result<Value, String> {
    let raw = args
        .get("agent_result")
        .ok_or_else(|| super::invalid_argument("eval.run.record_case requires agent_result"))?;
    if let Some(run_handle) = named_handle(args, "run_handle")? {
        let state_arc = eval_run_state(reg, run_handle).ok_or_else(|| {
            crate::ffi::invalid_argument("Invalid or completed evaluation run handle")
        })?;
        pause_at("record_case.before_state_lock", run_handle);
        let mut state = state_arc.lock();
        if state.terminal || state.finalizing {
            return Err("Evaluation run is already terminal or finalizing".into());
        }
        // Without an `assignment_id` the result belongs to the run's next case (the one with the
        // lowest index still waiting), which is how an `EvalRun` records cases in order.
        let assignment_id = match args.get("assignment_id") {
            None | Some(Value::Null) => state
                .assignments
                .iter()
                .min_by_key(|(_, index)| **index)
                .map(|(id, _)| id.clone())
                .ok_or("Invalid or already recorded evaluation assignment")?,
            Some(Value::String(id)) => id.clone(),
            Some(_) => return Err(super::invalid_argument("assignment_id must be a string")),
        };
        let index = *state
            .assignments
            .get(&assignment_id)
            .ok_or("Invalid or already recorded evaluation assignment")?;
        let case = state.cases[index].clone();
        let case_output = dispatch(
            "eval.case",
            &json!({"case": case, "agent_result": raw, "duration_ms": duration_ms}),
            reg,
        )
        .ok_or("eval.case operation is unavailable")??;
        let case_id = case
            .get("id")
            .and_then(Value::as_str)
            .ok_or("Evaluation case is missing normalized id")?
            .to_owned();
        let observed = case_output
            .get("observed")
            .cloned()
            .ok_or("eval.case did not return observed data")?;
        let result = case_output
            .get("result")
            .cloned()
            .ok_or("eval.case did not return a result")?;
        let capture = json!({"id": case_id, "observed": observed});
        state.assignments.remove(&assignment_id);
        state.captures[index] = Some(capture.clone());
        let next_assignment = next_eval_assignment(&mut state);
        Ok(json!({
            "id": case_id,
            "result": result,
            "capture": capture,
            "next_assignment": next_assignment,
            "completed": state.next_index == state.cases.len() && state.assignments.is_empty(),
        }))
    } else {
        let raw_case = args
            .get("case")
            .ok_or_else(|| crate::ffi::invalid_argument("eval.run.record_case requires case"))?;
        let normalized_cases = validate_eval_cases(std::slice::from_ref(raw_case))
            .map_err(crate::ffi::invalid_argument)?;
        let case = normalized_cases.first().ok_or_else(|| {
            crate::ffi::invalid_argument("eval.run.record_case requires a valid case")
        })?;
        let case_output = dispatch(
            "eval.case",
            &json!({"case": case, "agent_result": raw, "duration_ms": duration_ms}),
            reg,
        )
        .ok_or("eval.case operation is unavailable")??;
        let case_id = case.get("id").and_then(Value::as_str).ok_or_else(|| {
            crate::ffi::invalid_argument("eval.run.record_case requires a normalized case id")
        })?;
        let observed = case_output
            .get("observed")
            .cloned()
            .ok_or("eval.case did not return observed data")?;
        let result = case_output
            .get("result")
            .cloned()
            .ok_or("eval.case did not return a result")?;
        Ok(json!({
            "id": case_id,
            "result": result,
            "capture": {"id": case_id, "observed": observed},
        }))
    }
}

/// The cases of a captured suite, validated, with their assertions beside `input`. A case is declared with them under
/// `expected` (and may name `tags`), as in a suite that is scored from what the cases observed; a claimed run's finish
/// gives them beside `input`.
fn captured_cases(cases: &[Value]) -> Result<Vec<Value>, String> {
    let mut tags = Vec::with_capacity(cases.len());
    let flat = cases
        .iter()
        .map(|case| {
            let mut case = case.clone();
            let Some(members) = case.as_object_mut() else {
                tags.push(None);
                return Ok(case);
            };
            tags.push(members.remove("tags").filter(|tags| !tags.is_null()));
            match members.remove("expected") {
                None | Some(Value::Null) => {}
                Some(Value::Object(expected)) => members.extend(expected),
                Some(_) => return Err(super::invalid_type("expected must be an object")),
            }
            Ok(case)
        })
        .collect::<Result<Vec<_>, String>>()?;
    let mut normalized = validate_eval_cases(&flat).map_err(crate::ffi::invalid_argument)?;
    for (case, tags) in normalized.iter_mut().zip(tags) {
        if let Some(tags) = tags {
            case["tags"] = tags;
        }
    }
    Ok(normalized)
}

/// Refuses a member of an evaluation case that is of another type than it takes, where it is.
fn case_types(args: &Value) -> Result<(), String> {
    use super::request_walk::{readable, Kind};
    for (n, case) in args["cases"].as_array().into_iter().flatten().enumerate() {
        let at = format!("cases[{n}]");
        readable(case, &at, &[("id", Kind::Text), ("input", Kind::Text)])?;
        readable(&case["observed"], &format!("{at}.observed"), &[])?;
        readable(
            &case["expected"],
            &format!("{at}.expected"),
            &[
                ("expected_tools", Kind::Texts),
                ("forbidden_tools", Kind::Texts),
                ("expected_tool_sequence", Kind::Texts),
                ("expected_output_contains", Kind::Text),
                ("expected_regex", Kind::Text),
                ("max_turns", Kind::Number),
                ("max_tokens", Kind::Number),
                ("expected_tool_calls", Kind::Rows),
            ],
        )?;
    }
    Ok(())
}

/// The `run_id` of an operation on a saved run.
fn run_id_of(args: &Value) -> Result<&str, String> {
    let run_id = args.get("run_id").and_then(Value::as_str).unwrap_or("");
    crate::persistence::validate_eval_run_id(run_id).map_err(crate::ffi::invalid_argument)?;
    Ok(run_id)
}

/// What a save of a run is given, checked before the store is asked: each save's artifact as that save takes it.
fn checked_eval_save(
    artifact_json: &str,
    created_at: f64,
    artifact: fn(&str) -> Result<(), String>,
) -> Result<(), String> {
    crate::persistence::validate_eval_time("created_at", created_at)
        .and_then(|()| artifact(artifact_json))
        .map_err(crate::ffi::invalid_argument)
}

pub(super) fn dispatch(
    op: &str,
    args: &Value,
    reg: &UniversalHandleRegistry,
) -> Option<Result<Value, String>> {
    if matches!(op, "eval.suite" | "eval.run.prepare" | "eval.run.begin") {
        if let Err(refusal) = case_types(args) {
            return Some(Err(refusal));
        }
    }
    if !matches!(
        op,
        "eval.case_id"
            | "eval.normalize_concurrency"
            | "eval.validate_cases"
            | "eval.parse_jsonl"
            | "eval.format_scoreboard"
            | "eval.replay_artifact"
            | "eval.case"
            | "eval.aggregate"
            | "eval.suite"
            | "eval.diff"
            | "eval.quality_gate"
            | "eval.aggregate_by_tag"
            | "eval.run.claim"
            | "eval.run.release"
            | "eval.run.save"
            | "eval.run.save_claimed"
            | "eval.run.prepare"
            | "eval.run.record_case"
            | "eval.run.finish"
            | "eval.run.get"
            | "eval.run.list"
            | "eval.assert"
    ) {
        return None;
    }

    Some((|| match op {
        "eval.parse_jsonl" => {
            let text = args
                .get("text")
                .and_then(Value::as_str)
                .ok_or_else(|| crate::ffi::invalid_argument("eval.parse_jsonl requires text"))?;
            let mut cases = Vec::new();
            for (index, line) in text.lines().enumerate() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                let value: Value = serde_json::from_str(line).map_err(|error| {
                    crate::ffi::invalid_argument(format!(
                        "Invalid evaluation JSONL at line {}: {error}",
                        index + 1
                    ))
                })?;
                if !value.is_object() || !value.get("input").is_some_and(Value::is_string) {
                    return Err(crate::ffi::invalid_type(format!(
                        "Evaluation JSONL line {} must be an object with string input",
                        index + 1
                    )));
                }
                cases.push(value);
            }
            Ok(json!({"cases": validate_eval_cases(&cases).map_err(crate::ffi::invalid_argument)?}))
        }
        "eval.format_scoreboard" => {
            let suite = args.get("suite").ok_or_else(|| {
                crate::ffi::invalid_argument("eval.format_scoreboard requires suite")
            })?;
            {
                use super::request_walk::{readable, Kind};
                readable(
                    suite,
                    "suite",
                    &[
                        ("results", Kind::Rows),
                        ("passed", Kind::Count),
                        ("total", Kind::Count),
                        ("accuracy_pct", Kind::Number),
                        ("avg_duration_ms", Kind::Number),
                    ],
                )?;
                for row in suite["results"].as_array().into_iter().flatten() {
                    readable(
                        row,
                        "suite.results",
                        &[
                            ("case_id", Kind::Text),
                            ("passed", Kind::Flag),
                            ("duration_ms", Kind::Number),
                            ("tools_called", Kind::Texts),
                            ("failure_reasons", Kind::Texts),
                        ],
                    )?;
                }
            }
            let headers = [
                "Case ID",
                "Status",
                "Turns",
                "Duration",
                "Tokens",
                "Tools Called",
                "Notes",
            ];
            let rows = suite
                .get("results")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(|row| {
                    let strings = |key: &str| {
                        row.get(key).and_then(Value::as_array).map(|a| {
                            a.iter()
                                .filter_map(Value::as_str)
                                .collect::<Vec<_>>()
                                .join(", ")
                        })
                    };
                    vec![
                        row.get("case_id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        if row.get("passed").and_then(Value::as_bool).unwrap_or(false) {
                            "PASS"
                        } else {
                            "FAIL"
                        }
                        .to_string(),
                        row.get("turns")
                            .map(Value::to_string)
                            .unwrap_or_else(|| "0".into()),
                        format!(
                            "{:.1}ms",
                            row.get("duration_ms")
                                .and_then(Value::as_f64)
                                .unwrap_or(0.0)
                        ),
                        row.get("tokens")
                            .map(Value::to_string)
                            .unwrap_or_else(|| "0".into()),
                        strings("tools_called")
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| "-".into()),
                        strings("failure_reasons")
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| "All assertions met".into()),
                    ]
                })
                .collect::<Vec<_>>();
            let widths = (0..headers.len())
                .map(|i| {
                    rows.iter()
                        .map(|r| r[i].len())
                        .fold(headers[i].len(), usize::max)
                })
                .collect::<Vec<_>>();
            let render = |cells: &[String]| {
                format!(
                    "| {} |",
                    cells
                        .iter()
                        .enumerate()
                        .map(|(i, cell)| format!("{cell:<width$}", width = widths[i]))
                        .collect::<Vec<_>>()
                        .join(" | ")
                )
            };
            let header = headers.iter().map(|s| s.to_string()).collect::<Vec<_>>();
            let divider = format!(
                "| {} |",
                widths
                    .iter()
                    .map(|w| "-".repeat(*w))
                    .collect::<Vec<_>>()
                    .join(" | ")
            );
            let summary = format!(
                "{}/{} passed ({:.1}%) | Avg latency: {:.1}ms | Total tokens: {}",
                suite.get("passed").and_then(Value::as_u64).unwrap_or(0),
                suite.get("total").and_then(Value::as_u64).unwrap_or(0),
                suite
                    .get("accuracy_pct")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0),
                suite
                    .get("avg_duration_ms")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0),
                suite
                    .get("total_tokens")
                    .map(Value::to_string)
                    .unwrap_or_else(|| "0".into())
            );
            let mut table = vec![render(&header), divider];
            table.extend(rows.iter().map(|row| render(row)));
            table.push(String::new());
            table.push(summary);
            Ok(json!({"scoreboard": table.join("\n")}))
        }
        "eval.replay_artifact" => {
            let require_replayable = match args.get("require_replayable") {
                None | Some(Value::Null) => false,
                Some(Value::Bool(value)) => *value,
                Some(_) => {
                    return Err(crate::ffi::invalid_type(
                        "require_replayable must be a boolean",
                    ))
                }
            };
            let artifact = args.get("artifact").ok_or_else(|| {
                crate::ffi::invalid_argument("eval.replay_artifact requires artifact")
            })?;
            let version = artifact
                .get("artifact_version")
                .and_then(Value::as_u64)
                .ok_or_else(|| {
                    crate::ffi::invalid_argument("Unsupported evaluation artifact version")
                })?;
            if version == 1 {
                return Err(crate::ffi::invalid_argument(
                    "Evaluation artifact version 1 lacks replay inputs and cannot be replayed",
                ));
            }
            if version != 2 {
                return Err(crate::ffi::invalid_argument(
                    "Unsupported evaluation artifact version",
                ));
            }
            let cases = artifact
                .get("source_cases")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    crate::ffi::invalid_argument(
                        "Evaluation artifact version 2 requires source_cases",
                    )
                })?;
            if require_replayable
                && cases
                    .iter()
                    .any(|case| !case.get("input").is_some_and(Value::is_string))
            {
                return Err(crate::ffi::invalid_argument(
                    "re-execution requires an artifact created with input capture",
                ));
            }
            let replayed = evaluate_case_suite(cases).map_err(crate::ffi::invalid_argument)?;
            let input_digest_matches = replayed.get("input_sha256") == artifact.get("input_sha256");
            let report_digest_matches =
                replayed.get("report_sha256") == artifact.get("report_sha256");
            let mut supplied_body = artifact.clone();
            let mut replayed_body = replayed.clone();
            if let Some(body) = supplied_body.as_object_mut() {
                body.remove("report_sha256");
            }
            if let Some(body) = replayed_body.as_object_mut() {
                body.remove("report_sha256");
            }
            let report_body_matches = crate::protocols::normalize_integral_numbers(&supplied_body)
                == crate::protocols::normalize_integral_numbers(&replayed_body);
            if !input_digest_matches || !report_digest_matches || !report_body_matches {
                return Err(crate::ffi::invalid_argument(
                    "Evaluation artifact replay digest mismatch",
                ));
            }
            let mut replay_cases = Vec::with_capacity(cases.len());
            for (index, source) in cases.iter().enumerate() {
                let Some(input) = source.get("input").and_then(Value::as_str) else {
                    return Ok(json!({"artifact": replayed, "replayable": false, "cases": []}));
                };
                let id = source.get("id").and_then(Value::as_str).ok_or_else(|| {
                    crate::ffi::invalid_argument(format!(
                        "Evaluation source case at index {index} lacks a captured string id"
                    ))
                })?;
                let expected = source
                    .get("expected")
                    .and_then(Value::as_object)
                    .ok_or_else(|| {
                        crate::ffi::invalid_argument(format!(
                            "Evaluation source case '{id}' has invalid expected assertions"
                        ))
                    })?;
                let mut normalized = serde_json::Map::new();
                normalized.insert("id".into(), Value::String(id.to_string()));
                normalized.insert("input".into(), Value::String(input.to_string()));
                for (key, value) in expected {
                    normalized.insert(key.clone(), value.clone());
                }
                replay_cases.push(Value::Object(normalized));
            }
            Ok(
                json!({"artifact": replayed, "replayable": true, "cases": validate_eval_cases(&replay_cases).map_err(crate::ffi::invalid_argument)?}),
            )
        }
        "eval.normalize_concurrency" => {
            let concurrency = crate::eval::normalize_suite_concurrency(args.get("concurrency"))?;
            Ok(json!({"concurrency": concurrency}))
        }
        "eval.case_id" => {
            // An explicit, non-empty case id is kept; otherwise the id is derived from the text.
            if let Some(id) = args
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            {
                return Ok(json!({"id": id}));
            }
            let text = args.get("text").and_then(Value::as_str).unwrap_or("");
            Ok(json!({"id": crate::protocols::evaluation_case_id(text)}))
        }
        "eval.validate_cases" => {
            let cases = args
                .get("cases")
                .and_then(Value::as_array)
                .ok_or_else(|| crate::ffi::invalid_type("Evaluation cases must be an array"))?;
            Ok(json!({"cases": validate_eval_cases(cases).map_err(crate::ffi::invalid_argument)?}))
        }
        "eval.case" => {
            if let (Some(raw), Some(case)) = (args.get("agent_result"), args.get("case")) {
                use super::request_walk::{readable, Kind};
                readable(
                    raw,
                    "agent_result",
                    &[
                        ("content", Kind::Text),
                        ("total_tokens", Kind::Count),
                        ("total_cost_usd", Kind::Number),
                        ("duration_ms", Kind::Number),
                        ("cancelled", Kind::Flag),
                        ("execution_error", Kind::Text),
                    ],
                )?;
                readable(
                    case,
                    "case",
                    &[
                        ("id", Kind::Text),
                        ("expected_tools", Kind::Texts),
                        ("forbidden_tools", Kind::Texts),
                        ("expected_tool_sequence", Kind::Texts),
                        ("expected_output_contains", Kind::Text),
                        ("expected_regex", Kind::Text),
                        ("max_turns", Kind::Count),
                        ("max_tokens", Kind::Count),
                    ],
                )?;
                // Every assertion the case names is one that is run: a misspelt one is refused, not passed over.
                for (key, value) in case.as_object().into_iter().flatten() {
                    if key != "id" && key != "input" {
                        crate::protocols::check_assertion(
                            case["id"].as_str().unwrap_or("unknown"),
                            key,
                            value,
                        )
                        .map_err(crate::ffi::invalid_argument)?;
                    }
                }
                let duration = args
                    .get("duration_ms")
                    .and_then(Value::as_f64)
                    .or_else(|| raw.get("duration_ms").and_then(Value::as_f64))
                    .unwrap_or(0.0);
                let case_id = case.get("id").and_then(Value::as_str).unwrap_or("unknown");
                let expected = case
                    .as_object()
                    .map(|fields| {
                        Value::Object(
                            fields
                                .iter()
                                .filter(|(key, value)| {
                                    key.as_str() != "id"
                                        && key.as_str() != "input"
                                        && !value.is_null()
                                })
                                .map(|(key, value)| (key.clone(), value.clone()))
                                .collect(),
                        )
                    })
                    .unwrap_or_else(|| json!({}));
                let cancelled = raw.get("cancelled").and_then(Value::as_bool) == Some(true);
                if cancelled || raw.get("execution_error").and_then(Value::as_str).is_some() {
                    let error = raw
                        .get("execution_error")
                        .and_then(Value::as_str)
                        .filter(|_| !cancelled)
                        .unwrap_or("Evaluation cancelled");
                    let mut result =
                        evaluate_case_execution_failure(Some(case_id), error, duration);
                    let observed = json!({"content":"","history":[],"duration_ms":duration,"total_tokens":0,"total_cost_usd":0.0,"execution_error":result.get("execution_error")});
                    result["case_id"] = json!(case_id);
                    // A run that failed is still checked: `no_execution_error` fails on it, and every other check too.
                    crate::protocols::apply_safety_assertions(
                        &mut result,
                        &case["safety_assertions"],
                        &observed,
                        case_id,
                    )
                    .map_err(crate::ffi::invalid_argument)?;
                    return Ok(json!({"result":result,"observed":observed,"expected":expected}));
                }
                let content = raw.get("content").and_then(Value::as_str).unwrap_or("");
                let history: Vec<crate::types::ChatMessage> = serde_json::from_value(
                    raw.get("history").cloned().unwrap_or_else(|| json!([])),
                )
                .map_err(crate::ffi::invalid_argument)?;
                let expected_tools =
                    case.get("expected_tools")
                        .and_then(Value::as_array)
                        .map(|xs| {
                            xs.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect::<Vec<_>>()
                        });
                let forbidden_tools =
                    case.get("forbidden_tools")
                        .and_then(Value::as_array)
                        .map(|xs| {
                            xs.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect::<Vec<_>>()
                        });
                let expected_tool_sequence = case
                    .get("expected_tool_sequence")
                    .and_then(Value::as_array)
                    .map(|xs| {
                        xs.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect::<Vec<_>>()
                    });
                let expected_tool_calls: Option<Vec<crate::protocols::ExpectedToolCall>> = case
                    .get("expected_tool_calls")
                    .filter(|value| !value.is_null())
                    .cloned()
                    .map(serde_json::from_value)
                    .transpose()
                    .map_err(|error| {
                        crate::ffi::invalid_argument(format!(
                            "Invalid expected_tool_calls: {error}"
                        ))
                    })?;
                let mut result = evaluate_case_result(
                    content,
                    &history,
                    duration,
                    raw.get("total_tokens").and_then(Value::as_u64).unwrap_or(0) as usize,
                    raw.get("total_cost_usd")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0),
                    expected_tools.as_deref(),
                    forbidden_tools.as_deref(),
                    case.get("expected_output_contains").and_then(Value::as_str),
                    case.get("expected_regex").and_then(Value::as_str),
                    case.get("expected_output_schema")
                        .filter(|value| !value.is_null()),
                    expected_tool_sequence.as_deref(),
                    expected_tool_calls.as_deref(),
                    case.get("max_turns")
                        .and_then(Value::as_u64)
                        .map(|v| v as usize),
                    case.get("max_tokens")
                        .and_then(Value::as_u64)
                        .map(|v| v as usize),
                );
                result["case_id"] = json!(case_id);
                let observed = json!({"content":content,"history":raw.get("history").cloned().unwrap_or_else(||json!([])),"duration_ms":duration,"total_tokens":raw.get("total_tokens").cloned().unwrap_or(json!(0)),"total_cost_usd":raw.get("total_cost_usd").cloned().unwrap_or(json!(0.0))});
                crate::protocols::apply_safety_assertions(
                    &mut result,
                    &case["safety_assertions"],
                    &observed,
                    case_id,
                )
                .map_err(crate::ffi::invalid_argument)?;
                return Ok(json!({"result":result,"observed":observed,"expected":expected}));
            }
            // The form below reads no case: its safety checks would be passed over.
            if args
                .get("case")
                .and_then(|case| case.get("safety_assertions"))
                .is_some_and(|checks| !checks.is_null())
            {
                return Err(crate::ffi::invalid_argument(
                    "eval.case runs the safety_assertions of a case only with agent_result",
                ));
            }
            if let Some(execution_error) = args.get("execution_error").and_then(Value::as_str) {
                return Ok(evaluate_case_execution_failure(
                    args.get("case_id").and_then(Value::as_str),
                    execution_error,
                    args.get("duration_ms")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0),
                ));
            }
            let content = args.get("content").and_then(Value::as_str).unwrap_or("");
            let history: Vec<crate::types::ChatMessage> =
                serde_json::from_value(args.get("history").cloned().unwrap_or_else(|| json!([])))
                    .map_err(crate::ffi::invalid_argument)?;
            let expected_tools =
                args.get("expected_tools")
                    .and_then(Value::as_array)
                    .map(|array| {
                        array
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect::<Vec<_>>()
                    });
            let forbidden_tools =
                args.get("forbidden_tools")
                    .and_then(Value::as_array)
                    .map(|array| {
                        array
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect::<Vec<_>>()
                    });
            let expected_tool_sequence = args
                .get("expected_tool_sequence")
                .and_then(Value::as_array)
                .map(|array| {
                    array
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                });
            let expected_tool_calls: Option<Vec<crate::protocols::ExpectedToolCall>> = args
                .get("expected_tool_calls")
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .map_err(|error| {
                    crate::ffi::invalid_argument(format!("Invalid expected_tool_calls: {error}"))
                })?;
            Ok(evaluate_case_result(
                content,
                &history,
                args.get("duration_ms")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0),
                super::overrides::nonnegative_u64(args, "total_tokens")?.unwrap_or(0) as usize,
                args.get("total_cost_usd")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0),
                expected_tools.as_deref(),
                forbidden_tools.as_deref(),
                args.get("expected_output_contains").and_then(Value::as_str),
                args.get("expected_regex").and_then(Value::as_str),
                args.get("expected_output_schema"),
                expected_tool_sequence.as_deref(),
                expected_tool_calls.as_deref(),
                super::overrides::nonnegative_u64(args, "max_turns")?.map(|value| value as usize),
                super::overrides::nonnegative_u64(args, "max_tokens")?.map(|value| value as usize),
            ))
        }
        "eval.aggregate" => {
            let results = args
                .get("results")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for row in &results {
                use super::request_walk::{readable, Kind};
                if !row.is_object() {
                    return Err(super::invalid_type("results must be a list of objects"));
                }
                readable(
                    row,
                    "results",
                    &[
                        ("passed", Kind::Flag),
                        ("tokens", Kind::Count),
                        ("cost_usd", Kind::Number),
                        ("duration_ms", Kind::Number),
                    ],
                )?;
            }
            Ok(aggregate_eval_results(&results))
        }
        "eval.suite" => {
            let cases = args
                .get("cases")
                .and_then(Value::as_array)
                .ok_or_else(|| crate::ffi::invalid_argument("eval.suite requires a cases array"))?;
            // Finalize a host-scheduled run in Rust. Host SDKs may execute agent
            // callbacks concurrently, but they return captures keyed by case id;
            // Rust restores canonical input order, assembles the artifact source,
            // aggregates results, and performs claimed persistence.
            if let Some(captures) = args.get("captures").and_then(Value::as_array) {
                let normalized = captured_cases(cases)?;
                if captures.len() != normalized.len() {
                    return Err(crate::ffi::invalid_argument(
                        "eval.suite captures must contain one entry per case",
                    ));
                }
                let mut by_id = std::collections::HashMap::with_capacity(captures.len());
                for capture in captures {
                    let id = capture.get("id").and_then(Value::as_str).ok_or_else(|| {
                        crate::ffi::invalid_argument("eval.suite capture requires id")
                    })?;
                    if by_id.insert(id, capture).is_some() {
                        return Err(crate::ffi::invalid_argument(format!(
                            "eval.suite contains duplicate capture for case '{id}'"
                        )));
                    }
                }
                let capture_inputs = args
                    .get("capture_inputs")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let mut source_cases = Vec::with_capacity(normalized.len());
                for case in &normalized {
                    let id = case.get("id").and_then(Value::as_str).unwrap_or_default();
                    let capture = by_id.remove(id).ok_or_else(|| {
                        crate::ffi::invalid_argument(format!(
                            "eval.suite is missing capture for case '{id}'"
                        ))
                    })?;
                    let observed = capture
                        .get("observed")
                        .filter(|v| v.is_object())
                        .ok_or_else(|| {
                            crate::ffi::invalid_argument(format!(
                                "eval.suite capture for '{id}' requires observed object"
                            ))
                        })?;
                    let mut source = json!({
                        "id": id,
                        "observed": observed,
                        "expected": case.as_object().map(|fields| Value::Object(fields.iter()
                            .filter(|(key, value)| !matches!(key.as_str(), "id" | "input" | "tags") && !value.is_null())
                            .map(|(key, value)| (key.clone(), value.clone())).collect())).unwrap_or_else(|| json!({}))
                    });
                    if capture_inputs {
                        if let Some(input) = case.get("input") {
                            source["input"] = input.clone();
                        }
                    }
                    if let Some(tags) = case.get("tags") {
                        source["tags"] = tags.clone();
                    }
                    source_cases.push(source);
                }
                if !by_id.is_empty() {
                    return Err(crate::ffi::invalid_argument(
                        "eval.suite received captures for unknown cases",
                    ));
                }
                let include_artifact = args
                    .get("capture_artifact")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    // A `handle` member that is null names no store.
                    || args.get("handle").is_some_and(|handle| !handle.is_null());
                let mut finalized =
                    evaluate_case_suite(&source_cases).map_err(crate::ffi::invalid_argument)?;
                let ordered_results = finalized["cases"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|item| {
                        let mut result = item.get("result")?.clone();
                        result["case_id"] = item.get("id")?.clone();
                        Some(result)
                    })
                    .collect::<Vec<_>>();
                let mut output = aggregate_eval_results(&ordered_results);
                output["results"] = Value::Array(ordered_results);
                let mut artifact = include_artifact.then_some(finalized.clone());
                match (
                    args.get("handle").and_then(Value::as_str),
                    args.get("run_id").and_then(Value::as_str),
                ) {
                    (Some(handle), Some(run_id)) => {
                        let logger = store_of(reg, handle)?;
                        let encoded = serde_json::to_string(&finalized).map_err(|error| {
                            format!("Could not serialize evaluation artifact: {error}")
                        })?;
                        let created_at = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|duration| duration.as_secs_f64())
                            .unwrap_or(0.0);
                        let saved = logger.save_claimed_eval_run(run_id, &encoded, created_at)?;
                        finalized = serde_json::from_str(&saved).map_err(|error| {
                            format!("Could not decode saved evaluation artifact: {error}")
                        })?;
                        artifact = Some(finalized.clone());
                        output["run_id"] = json!(run_id);
                    }
                    (None, None) => {}
                    _ => {
                        return Err(crate::ffi::invalid_argument(
                            "eval.suite requires both persistence and run_id to save a run",
                        ));
                    }
                }
                if let Some(artifact) = artifact {
                    output["artifact"] = artifact;
                }
                return Ok(output);
            }
            let artifact = evaluate_case_suite(cases).map_err(crate::ffi::invalid_argument)?;
            match (
                args.get("handle").and_then(Value::as_str),
                args.get("run_id").and_then(Value::as_str),
            ) {
                (Some(handle), Some(run_id)) => {
                    let logger = store_of(reg, handle)?;
                    let encoded = serde_json::to_string(&artifact).map_err(|error| {
                        format!("Could not serialize evaluation artifact: {error}")
                    })?;
                    let created_at = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|duration| duration.as_secs_f64())
                        .unwrap_or(0.0);
                    logger.save_eval_run(run_id, &encoded, created_at)?;
                }
                (None, None) => {}
                _ => {
                    return Err(crate::ffi::invalid_argument(
                        "eval.suite requires both persistence and run_id to save a run",
                    ))
                }
            }
            Ok(artifact)
        }
        "eval.diff" => {
            let (before, after) =
                match (args.get("before_cases"), args.get("after_cases")) {
                    (Some(before), Some(after)) => (
                        evaluate_case_suite(before.as_array().ok_or_else(|| {
                            crate::ffi::invalid_type("before_cases must be an array")
                        })?)
                        .map_err(crate::ffi::invalid_argument)?,
                        evaluate_case_suite(after.as_array().ok_or_else(|| {
                            crate::ffi::invalid_type("after_cases must be an array")
                        })?)
                        .map_err(crate::ffi::invalid_argument)?,
                    ),
                    (None, None) => {
                        let before = args.get("before_artifact").ok_or_else(|| {
                            crate::ffi::invalid_argument(
                            "eval.diff requires before_cases and after_cases, or both artifacts",
                        )
                        })?;
                        let after = args.get("after_artifact").ok_or_else(|| {
                            crate::ffi::invalid_argument("eval.diff requires both artifacts")
                        })?;
                        for artifact in [before, after] {
                            let size = serde_json::to_vec(artifact)
                                .map_err(|error| {
                                    crate::ffi::invalid_argument(format!(
                                        "Invalid evaluation artifact: {error}"
                                    ))
                                })?
                                .len();
                            if size > crate::eval_diff::MAX_EVAL_ARTIFACT_JSON_BYTES {
                                return Err(crate::ffi::invalid_argument(format!(
                                    "eval.diff artifacts exceed {} bytes",
                                    crate::eval_diff::MAX_EVAL_ARTIFACT_JSON_BYTES
                                )));
                            }
                        }
                        (before.clone(), after.clone())
                    }
                    _ => {
                        return Err(crate::ffi::invalid_argument(
                            "eval.diff requires both before_cases and after_cases",
                        ))
                    }
                };
            crate::eval_diff::diff_eval_artifacts(&before, &after)
        }
        "eval.quality_gate" => {
            let artifact = args.get("artifact").ok_or_else(|| {
                crate::ffi::invalid_argument("eval.quality_gate requires artifact")
            })?;
            let artifact_bytes = serde_json::to_vec(artifact).map_err(|error| {
                crate::ffi::invalid_argument(format!("Invalid eval.quality_gate artifact: {error}"))
            })?;
            if artifact_bytes.len() > crate::eval_diff::MAX_EVAL_ARTIFACT_JSON_BYTES {
                return Err(crate::ffi::invalid_argument(format!(
                    "eval.quality_gate artifact exceeds {} bytes",
                    crate::eval_diff::MAX_EVAL_ARTIFACT_JSON_BYTES
                )));
            }
            let policy = args
                .get("policy")
                .ok_or_else(|| crate::ffi::invalid_argument("eval.quality_gate requires policy"))?;
            crate::eval_quality::evaluate_eval_quality_gate(artifact, policy)
        }
        "eval.aggregate_by_tag" => {
            let artifact = args.get("artifact").ok_or_else(|| {
                crate::ffi::invalid_argument("eval.aggregate_by_tag requires artifact")
            })?;
            crate::eval_aggregate::aggregate_eval_artifact_by_tag(artifact)
                .map_err(crate::ffi::invalid_argument)
        }
        "eval.run.save" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = store_of(reg, handle)?;
            let run_id = run_id_of(args)?;
            let artifact_json =
                serde_json::to_string(args.get("artifact").ok_or_else(|| {
                    crate::ffi::invalid_argument("eval.run.save requires artifact")
                })?)
                .map_err(|error| {
                    crate::ffi::invalid_argument(format!("Invalid evaluation artifact: {error}"))
                })?;
            let artifact_json = artifact_json.as_str();
            let created_at = match args.get("created_at") {
                None => std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|duration| duration.as_secs_f64())
                    .unwrap_or(0.0),
                Some(value) => value.as_f64().ok_or_else(|| {
                    crate::ffi::invalid_argument(
                        "eval.run.save created_at must be a finite non-negative number",
                    )
                })?,
            };
            checked_eval_save(
                artifact_json,
                created_at,
                crate::persistence::validate_eval_artifact,
            )?;
            logger.save_eval_run(run_id, artifact_json, created_at)?;
            Ok(json!({"saved": true, "run_id": run_id}))
        }
        "eval.run.claim" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = store_of(reg, handle)?;
            let run_id = run_id_of(args)?;
            let claimed_at = match args.get("claimed_at") {
                None => std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|duration| duration.as_secs_f64())
                    .unwrap_or(0.0),
                Some(value) => value.as_f64().ok_or_else(|| {
                    crate::ffi::invalid_argument(
                        "eval.run.claim claimed_at must be a finite non-negative number",
                    )
                })?,
            };
            crate::persistence::validate_eval_time("claimed_at", claimed_at)
                .map_err(crate::ffi::invalid_argument)?;
            let owner = uuid::Uuid::new_v4().simple().to_string();
            claim_run(handle, &logger, run_id, claimed_at, &owner)?;
            Ok(json!({"claimed": true, "run_id": run_id}))
        }
        "eval.run.release" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = store_of(reg, handle)?;
            let run_id = run_id_of(args)?;
            let released = logger.release_eval_run_claim(run_id)?;
            Ok(json!({"released": released, "run_id": run_id}))
        }
        "eval.run.save_claimed" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = store_of(reg, handle)?;
            let run_id = run_id_of(args)?;
            let artifact_json = serde_json::to_string(args.get("artifact").ok_or_else(|| {
                crate::ffi::invalid_argument("eval.run.save_claimed requires artifact")
            })?)
            .map_err(|error| {
                crate::ffi::invalid_argument(format!("Invalid evaluation artifact: {error}"))
            })?;
            let artifact_json = artifact_json.as_str();
            let created_at = match args.get("created_at") {
                None => std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|duration| duration.as_secs_f64())
                    .unwrap_or(0.0),
                Some(value) => value.as_f64().ok_or_else(|| {
                    crate::ffi::invalid_argument(
                        "eval.run.save_claimed created_at must be a finite non-negative number",
                    )
                })?,
            };
            checked_eval_save(
                artifact_json,
                created_at,
                crate::persistence::validate_claimed_eval_artifact,
            )?;
            let canonical_artifact_json =
                logger.save_claimed_eval_run(run_id, artifact_json, created_at)?;
            Ok(json!({
                "saved": true,
                "run_id": run_id,
                "artifact": serde_json::from_str::<Value>(&canonical_artifact_json)
                    .map_err(|error| format!("Stored evaluation artifact is invalid: {error}"))?,
            }))
        }
        "eval.run.prepare" => {
            let cases = args.get("cases").and_then(Value::as_array).ok_or_else(|| {
                crate::ffi::invalid_argument("eval.run.prepare requires a cases array")
            })?;
            let cases = validate_eval_cases(cases).map_err(crate::ffi::invalid_argument)?;
            let concurrency = crate::eval::normalize_suite_concurrency(args.get("concurrency"))?;
            let handle = args.get("handle").and_then(Value::as_str);
            let run_id = args.get("run_id").and_then(Value::as_str);
            if handle.is_some() != run_id.is_some() {
                return Err(crate::ffi::invalid_argument("eval.run.prepare requires both persistence and run_id to claim a persisted run"),
                );
            }
            let logger = match handle {
                Some(handle) => Some(store_of(reg, handle)?),
                None => None,
            };
            let claimed_at = if handle.is_some() {
                Some(match args.get("claimed_at") {
                    None => unix_time_seconds(),
                    Some(value) => value
                        .as_f64()
                        .filter(|v| v.is_finite() && *v >= 0.0)
                        .ok_or_else(|| {
                            crate::ffi::invalid_argument(
                                "eval.run.prepare claimed_at must be a finite non-negative number",
                            )
                        })?,
                })
            } else {
                None
            };
            // Reserve capacity before claiming persistence so a saturated run
            // registry cannot strand a persisted run claim.
            reap_expired_eval_runs(reg);
            let run_handle = evaluation_run_handle(reg)?;
            let claim_owner = handle.map(|_| uuid::Uuid::new_v4().simple().to_string());
            if let (Some(logger), Some(run_id), Some(claimed_at)) =
                (logger.as_ref(), run_id, claimed_at)
            {
                if let Err(error) = claim_run(
                    handle.unwrap_or(""),
                    logger,
                    run_id,
                    claimed_at,
                    claim_owner.as_deref().unwrap_or(""),
                ) {
                    release_eval_run_slot(reg);
                    return Err(error);
                }
            }
            let capture_artifact = args
                .get("capture_artifact")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || handle.is_some();
            let capture_inputs = args
                .get("capture_inputs")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let mut state = EvalRunState {
                captures: vec![None; cases.len()],
                cases: cases.clone(),
                concurrency,
                next_index: 0,
                assignments: std::collections::HashMap::new(),
                capture_artifact,
                capture_inputs,
                persistence_handle: handle.map(str::to_owned),
                run_id: run_id.map(str::to_owned),
                claim_owner,
                terminal: false,
                finalizing: false,
                created_at: std::time::Instant::now(),
                _pins: super::handles::Pins::of(args),
            };
            let mut assignments = Vec::with_capacity(concurrency.min(cases.len()));
            for _ in 0..concurrency.min(cases.len()) {
                if let Some(assignment) = next_eval_assignment(&mut state) {
                    assignments.push(assignment);
                }
            }
            reg.eval_runs.insert(
                run_handle.clone(),
                std::sync::Arc::new(parking_lot::Mutex::new(state)),
            );
            let mut response = json!({
                "cases": cases,
                "concurrency": concurrency,
                "capture_artifact": capture_artifact,
                "capture_inputs": capture_inputs,
                "claimed": handle.is_some(),
            });
            if let Some(run_id) = run_id {
                response["run_id"] = json!(run_id);
            }
            response["run_handle"] = json!(run_handle);
            response["assignments"] = json!(assignments);
            Ok(response)
        }
        "eval.run.record_case" => {
            if args.get("start_timer").and_then(Value::as_bool) == Some(true) {
                return Ok(json!({"timer_handle": start_eval_timer(reg)?}));
            }
            record_case(args, reg)
        }
        "eval.run.finish" => {
            let status = args
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("completed");
            if !matches!(status, "completed" | "failed" | "cancelled") {
                return Err(crate::ffi::invalid_argument(
                    "eval.run.finish status must be completed, failed, or cancelled",
                ));
            }
            if let Some(run_handle) = named_handle(args, "run_handle")? {
                let state_arc = eval_run_state(reg, run_handle).ok_or_else(|| {
                    crate::ffi::invalid_argument("Invalid or completed evaluation run handle")
                })?;
                let mut state = state_arc.lock();
                if state.terminal || state.finalizing {
                    return Err("Evaluation run is already terminal or finalizing".into());
                }
                pause_at("finish.state_held", run_handle);
                let handle = state.persistence_handle.clone();
                let run_id = state.run_id.clone();
                if status != "completed" {
                    // Its own claim only: another runner may hold one made since.
                    let (_, _, owner) = begin_release(&mut state);
                    drop(state);
                    let _reopen = Reopen(&state_arc);
                    let released = match (handle.as_deref(), run_id.as_deref(), owner.as_deref()) {
                        (Some(handle), Some(run_id), Some(owner)) => store_of(reg, handle)
                            .and_then(|logger| logger.release_eval_run_claim_of(run_id, owner)),
                        (None, None, None) => Ok(false),
                        _ => Err("Invalid evaluation persistence claim state".into()),
                    };
                    end_release(reg, run_handle, &state_arc, released.is_ok());
                    let released = released?;
                    return Ok(
                        json!({"finished": false, "status": status, "released": released, "run_id": run_id}),
                    );
                }
                if state.next_index != state.cases.len()
                    || !state.assignments.is_empty()
                    || state.captures.iter().any(Option::is_none)
                {
                    return Err(
                        "Cannot complete evaluation run before all assigned cases are recorded"
                            .into(),
                    );
                }
                state.finalizing = true;
                let captures = state
                    .captures
                    .iter()
                    .filter_map(Clone::clone)
                    .collect::<Vec<_>>();
                let suite_args = json!({
                    "cases": state.cases.clone(),
                    "captures": captures,
                    "capture_artifact": state.capture_artifact,
                    "capture_inputs": state.capture_inputs,
                    "handle": handle,
                    "run_id": run_id,
                });
                drop(state);
                let _reopen = Reopen(&state_arc);
                let finalized = dispatch("eval.suite", &suite_args, reg)
                    .ok_or("eval.suite operation is unavailable")?;
                return match finalized {
                    Ok(output) => {
                        end_run(reg, run_handle, &state_arc);
                        Ok(json!({"finished": true, "status": "completed", "result": output}))
                    }
                    Err(error) => {
                        state_arc.lock().finalizing = false;
                        Err(error)
                    }
                };
            }
            let handle = args.get("handle").and_then(Value::as_str);
            let run_id = args.get("run_id").and_then(Value::as_str);
            // A finish without `run_handle` holds no claim token, so it releases nobody's claim: whoever
            // claimed the run may still be working on it. `eval.run.release` is the explicit release.
            if status != "completed" {
                match (handle, run_id) {
                    (Some(handle), Some(_)) => drop(store_of(reg, handle)?),
                    (None, None) => {}
                    _ => {
                        return Err(crate::ffi::invalid_argument(
                            "eval.run.finish requires both persistence and run_id",
                        ))
                    }
                }
                return Ok(
                    json!({"finished": false, "status": status, "released": false, "run_id": run_id}),
                );
            }
            let suite_args = json!({
                "cases": args.get("cases").cloned().ok_or_else(|| crate::ffi::invalid_argument("eval.run.finish requires cases"))?,
                "captures": args.get("captures").cloned().ok_or_else(|| crate::ffi::invalid_argument("eval.run.finish requires captures"))?,
                "capture_artifact": args.get("capture_artifact").and_then(Value::as_bool).unwrap_or(false) || handle.is_some(),
                "capture_inputs": args.get("capture_inputs").and_then(Value::as_bool).unwrap_or(true),
                "handle": handle,
                "run_id": run_id,
            });
            let output = dispatch("eval.suite", &suite_args, reg)
                .ok_or("eval.suite operation is unavailable")??;
            Ok(json!({"finished": true, "status": "completed", "result": output}))
        }
        "eval.run.get" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = store_of(reg, handle)?;
            let run_id = run_id_of(args)?;
            let artifact = match logger.get_eval_run(run_id)? {
                Some(text) => serde_json::from_str::<Value>(&text)
                    .map_err(|error| format!("Stored evaluation artifact is invalid: {error}"))?,
                None => Value::Null,
            };
            Ok(json!({"artifact": artifact}))
        }
        "eval.run.list" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = store_of(reg, handle)?;
            let limit = match args.get("limit") {
                None => 100,
                Some(value) => value.as_u64().ok_or_else(|| {
                    super::invalid_argument(
                        "eval.run.list limit must be an integer between 1 and 1000",
                    )
                })? as usize,
            };
            crate::persistence::validate_eval_list_limit(limit)
                .map_err(crate::ffi::invalid_argument)?;
            let runs = logger.list_eval_runs(limit)?;
            Ok(json!({"runs": runs}))
        }
        "eval.assert" => {
            let content = args.get("content").and_then(|v| v.as_str()).unwrap_or("");
            let turns = super::overrides::nonnegative_u64(args, "turns")?.unwrap_or(1) as usize;
            let tokens =
                super::overrides::nonnegative_u64(args, "total_tokens")?.unwrap_or(0) as usize;
            let called: Vec<String> = args
                .get("tools_called")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let string_list = |key: &str| -> Option<Vec<String>> {
                args.get(key).and_then(Value::as_array).map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
            };
            let expected_tools = string_list("expected_tools");
            let forbidden_tools = string_list("forbidden_tools");
            let expected_output = args.get("expected_output_contains").and_then(Value::as_str);
            let expected_regex = args.get("expected_regex").and_then(Value::as_str);
            let expected_output_schema = args.get("expected_output_schema");
            let expected_tool_sequence = string_list("expected_tool_sequence");
            let expected_tool_calls: Option<Vec<crate::protocols::ExpectedToolCall>> = args
                .get("expected_tool_calls")
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .map_err(|error| {
                    crate::ffi::invalid_argument(format!("Invalid expected_tool_calls: {error}"))
                })?;
            let observed_tool_calls: Option<Vec<crate::types::ToolCall>> = args
                .get("observed_tool_calls")
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .map_err(|error| {
                    crate::ffi::invalid_argument(format!("Invalid observed_tool_calls: {error}"))
                })?;
            let max_turns =
                super::overrides::nonnegative_u64(args, "max_turns")?.map(|v| v as usize);
            let max_tokens =
                super::overrides::nonnegative_u64(args, "max_tokens")?.map(|v| v as usize);
            let mut failures = evaluate_case_assertions(
                content,
                turns,
                tokens,
                &called,
                expected_tools.as_deref(),
                forbidden_tools.as_deref(),
                expected_output,
                expected_regex,
                expected_output_schema,
                expected_tool_sequence.as_deref(),
                max_turns,
                max_tokens,
            );
            if let Some(expected) = expected_tool_calls.as_deref() {
                failures.extend(crate::protocols::evaluate_expected_tool_calls(
                    observed_tool_calls.as_deref().unwrap_or_default(),
                    expected,
                ));
            }
            Ok(json!({"passed": failures.is_empty(), "failures": failures}))
        }
        _ => unreachable!("operation name was checked above"),
    })())
}

#[cfg(test)]
mod tests {
    use super::{dispatch, unix_time_seconds, EVAL_RUN_RETENTION, MAX_ACTIVE_EVAL_RUNS};
    use crate::ffi::handles::UniversalHandleRegistry;
    use serde_json::{json, Value};

    /// Two threads that meet at pause points: each waits (bounded) until the other arrived.
    fn rendezvous() -> (impl Fn() + Send + Sync, impl Fn() + Send + Sync) {
        let (a_tx, a_rx) = std::sync::mpsc::channel::<()>();
        let (b_tx, b_rx) = std::sync::mpsc::channel::<()>();
        let a_rx = std::sync::Mutex::new(a_rx);
        let b_rx = std::sync::Mutex::new(b_rx);
        let wait = std::time::Duration::from_secs(10);
        let first = move || {
            a_tx.send(()).unwrap();
            b_rx.lock()
                .unwrap()
                .recv_timeout(wait)
                .expect("the other path never arrived");
        };
        let second = move || {
            b_tx.send(()).unwrap();
            a_rx.lock()
                .unwrap()
                .recv_timeout(wait)
                .expect("the other path never arrived");
        };
        (first, second)
    }

    fn prepared_run(registry: &UniversalHandleRegistry) -> String {
        dispatch(
            "eval.run.prepare",
            &json!({"cases":[{"input":"x"}]}),
            registry,
        )
        .unwrap()
        .unwrap()["run_handle"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    /// Runs `left` and `right` on two threads and fails when they do not both return in time.
    fn run_both(
        registry: &std::sync::Arc<UniversalHandleRegistry>,
        left: impl FnOnce(&UniversalHandleRegistry) -> Result<Value, String> + Send + 'static,
        right: impl FnOnce(&UniversalHandleRegistry) -> Result<Value, String> + Send + 'static,
    ) -> (Result<Value, String>, Result<Value, String>) {
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let threads = [
            (
                0,
                Box::new(left) as Box<dyn FnOnce(&UniversalHandleRegistry) -> _ + Send>,
            ),
            (1, Box::new(right)),
        ]
        .map(|(side, body)| {
            let registry = registry.clone();
            let done_tx = done_tx.clone();
            std::thread::spawn(move || {
                let result = body(&registry);
                let _ = done_tx.send((side, result));
            })
        });
        let mut results = [None, None];
        for _ in 0..2 {
            let (side, result) = done_rx
                .recv_timeout(std::time::Duration::from_secs(20))
                .expect("the two evaluation-run paths deadlocked");
            results[side] = Some(result);
        }
        for thread in threads {
            thread.join().unwrap();
        }
        let [left, right] = results;
        (left.unwrap(), right.unwrap())
    }

    #[test]
    fn reaping_while_a_run_closes_does_not_deadlock() {
        let registry = std::sync::Arc::new(UniversalHandleRegistry::default());
        let handle = prepared_run(&registry);
        let (closer_arrived, reaper_arrived) = rendezvous();
        // The close holds the run's state and waits for the reaper to be about to lock it; then it
        // removes the run from the map.
        crate::ffi::test_pause::set("close.state_held", &handle, closer_arrived);
        crate::ffi::test_pause::set("reap.before_state_lock", &handle, reaper_arrived);
        let close_handle = handle.clone();
        let (closed, reaped) = run_both(
            &registry,
            move |reg| super::close_eval_run(reg, &close_handle).map(Value::Bool),
            |reg| {
                super::reap_expired_eval_runs(reg);
                Ok(Value::Null)
            },
        );
        crate::ffi::test_pause::clear(&handle);
        assert_eq!(closed.unwrap(), Value::Bool(true));
        reaped.unwrap();
        assert!(!registry.eval_runs.contains_key(&handle));
        assert_eq!(
            registry
                .eval_run_count
                .load(std::sync::atomic::Ordering::Acquire),
            0
        );
    }

    #[test]
    fn recording_a_case_while_the_run_fails_does_not_deadlock() {
        let registry = std::sync::Arc::new(UniversalHandleRegistry::default());
        let handle = prepared_run(&registry);
        let (finisher_arrived, recorder_arrived) = rendezvous();
        crate::ffi::test_pause::set("finish.state_held", &handle, finisher_arrived);
        crate::ffi::test_pause::set("record_case.before_state_lock", &handle, recorder_arrived);
        let finish_handle = handle.clone();
        let record_handle = handle.clone();
        let (finished, recorded) = run_both(
            &registry,
            move |reg| {
                dispatch(
                    "eval.run.finish",
                    &json!({"run_handle": finish_handle, "status": "failed"}),
                    reg,
                )
                .unwrap()
            },
            move |reg| {
                dispatch(
                    "eval.run.record_case",
                    &json!({"run_handle": record_handle, "agent_result": {"text": "x"}}),
                    reg,
                )
                .unwrap()
            },
        );
        crate::ffi::test_pause::clear(&handle);
        assert_eq!(finished.unwrap()["status"], "failed");
        assert_eq!(
            recorded.unwrap_err(),
            "Evaluation run is already terminal or finalizing"
        );
        assert!(!registry.eval_runs.contains_key(&handle));
    }

    #[test]
    fn replay_artifact_owns_required_input_check() {
        let registry = UniversalHandleRegistry::default();
        let error = dispatch(
            "eval.replay_artifact",
            &json!({
                "require_replayable": true,
                "artifact": {
                    "artifact_version": 2,
                    "source_cases": [{"id":"case-1","expected":{}}]
                }
            }),
            &registry,
        )
        .expect("eval.replay_artifact is registered")
        .unwrap_err();
        assert_eq!(
            error,
            crate::ffi::invalid_argument(
                "re-execution requires an artifact created with input capture"
            )
        );
    }

    #[test]
    fn eval_case_returns_rust_normalized_expected_assertions() {
        let registry = UniversalHandleRegistry::default();
        let outcome = dispatch(
            "eval.case",
            &json!({
                "case": {
                    "id": "case-1",
                    "input": "prompt",
                    "expected_output_contains": "answer",
                    "expected_tools": ["lookup"],
                    "max_tokens": 12,
                    "forbidden_tools": null
                },
                "agent_result": {"content": "answer", "history": [], "total_tokens": 2},
                "duration_ms": 1.25
            }),
            &registry,
        )
        .expect("eval.case is registered")
        .expect("eval.case succeeds");

        assert_eq!(
            outcome["expected"],
            json!({
                "expected_output_contains": "answer",
                "expected_tools": ["lookup"],
                "max_tokens": 12
            })
        );
        assert_eq!(outcome["observed"]["duration_ms"], json!(1.25));
    }

    #[test]
    fn eval_case_owns_cancellation_failure_message() {
        let registry = UniversalHandleRegistry::default();
        let outcome = dispatch(
            "eval.case",
            &json!({
                "case": {"id": "cancelled-case", "input": "prompt"},
                "agent_result": {"cancelled": true},
                "duration_ms": 3.0
            }),
            &registry,
        )
        .expect("eval.case is registered")
        .expect("eval.case accepts cancellation marker");

        assert_eq!(outcome["result"]["execution_error"], "Evaluation cancelled");
        assert_eq!(
            outcome["observed"]["execution_error"],
            "Evaluation cancelled"
        );
        assert_eq!(outcome["observed"]["duration_ms"], 3.0);
    }

    #[test]
    fn eval_suite_finalizes_host_captures_in_case_order() {
        let registry = UniversalHandleRegistry::default();
        let outcome = dispatch("eval.suite", &json!({
            "cases": [
                {"id":"first", "input":"one", "expected_output_contains":"1"},
                {"id":"second", "input":"two", "expected_output_contains":"2"}
            ],
            "captures": [
                {"id":"second", "result":{"case_id":"second", "passed":true, "duration_ms":20.0}, "observed":{"content":"2","history":[],"duration_ms":20.0}},
                {"id":"first", "result":{"case_id":"first", "passed":false, "duration_ms":10.0}, "observed":{"content":"0","history":[],"duration_ms":10.0}}
            ],
            "capture_artifact":true,
            "capture_inputs":false
        }), &registry).unwrap().unwrap();

        assert_eq!(outcome["results"][0]["case_id"], "first");
        assert_eq!(outcome["results"][1]["case_id"], "second");
        assert_eq!(outcome["total"], 2);
        assert_eq!(outcome["passed"], 1);
        let source = outcome["artifact"]["source_cases"].as_array().unwrap();
        assert_eq!(source[0]["id"], "first");
        assert!(source[0].get("input").is_none());
    }

    #[test]
    fn eval_suite_scores_captured_cases_as_they_are_declared() {
        let registry = UniversalHandleRegistry::default();
        let request = json!({
            "cases": [{"id": "a", "input": "i", "tags": ["smoke"], "expected": {"expected_output_contains": "x"}}],
            "captures": [{"id": "a", "observed": {"content": "x"}}],
            "capture_artifact": true,
        });
        let outcome: Value = serde_json::from_str(&crate::ffi::ish_invoke_json(
            "eval.suite",
            &request.to_string(),
        ))
        .unwrap();
        assert_eq!(outcome["ok"], true, "{outcome}");
        assert_eq!(outcome["data"]["passed"], 1, "{outcome}");
        let case = &outcome["data"]["artifact"]["source_cases"][0];
        assert_eq!(case["expected"], json!({"expected_output_contains": "x"}));
        assert_eq!(case["tags"], json!(["smoke"]));
        let wrong = json!({"cases": [{"id": "a", "input": "i", "expected": 3}], "captures": []});
        assert!(dispatch("eval.suite", &wrong, &registry).unwrap().is_err());
    }

    #[test]
    fn eval_suite_rejects_missing_or_duplicate_host_captures() {
        let registry = UniversalHandleRegistry::default();
        let base = json!({"cases":[{"id":"case-1","input":"x"}], "captures":[]});
        assert!(dispatch("eval.suite", &base, &registry).unwrap().is_err());
        let duplicate = json!({"cases":[{"id":"case-1","input":"x"}], "captures":[
            {"id":"case-1","result":{},"observed":{}},
            {"id":"case-1","result":{},"observed":{}}
        ]});
        assert!(dispatch("eval.suite", &duplicate, &registry)
            .unwrap()
            .is_err());
    }

    fn invoked(operation: &str, payload: Value) -> Value {
        serde_json::from_str(&crate::ffi::ish_invoke_json(
            operation,
            &payload.to_string(),
        ))
        .unwrap()
    }

    fn created(operation: &str) -> String {
        let envelope = invoked(operation, json!({}));
        envelope["data"]["handle"].as_str().unwrap().to_string()
    }

    /// `eval.suite` of one case into the store `handle` names.
    fn suite_into(handle: &str) -> Value {
        let cases = json!([{"id": "only", "observed": {"content": "1"},
            "expected": {"expected_output_contains": "1"}}]);
        invoked(
            "eval.suite",
            json!({"handle": handle, "run_id": "r1", "cases": cases}),
        )
    }

    #[test]
    fn eval_suite_stores_the_suite_in_the_persistence_store_it_names() {
        let store = created("persistence.create");
        let envelope = suite_into(&store);
        assert_eq!(envelope["ok"], true, "{envelope}");
        let stored = invoked("eval.run.get", json!({"handle": store, "run_id": "r1"}));
        assert_eq!(
            stored["data"]["artifact"]["cases"][0]["id"], "only",
            "{stored}"
        );
    }

    fn assert_no_store(handle: &str) {
        let envelope = suite_into(handle);
        assert_eq!(envelope["ok"], false, "{envelope}");
        let error = envelope["error"].as_str().unwrap();
        assert!(error.contains("Invalid persistence handle"), "{envelope}");
    }

    #[test]
    fn eval_suite_refuses_a_handle_of_another_kind() {
        assert_no_store(&created("skills.create"));
    }

    #[test]
    fn eval_suite_refuses_a_closed_persistence_store() {
        let store = created("persistence.create");
        invoked("handle.close", json!({"handle": store}));
        assert_no_store(&store);
    }

    #[test]
    fn a_claimed_save_takes_a_whole_artifact_and_reads_its_source_cases_alone() {
        let store = created("persistence.create");
        let claimed = invoked(
            "eval.run.claim",
            json!({"handle": store, "run_id": "short", "claimed_at": 1}),
        );
        assert_eq!(claimed["ok"], true, "{claimed}");
        let short = json!({"artifact_version": 2, "source_cases": [{"id": "c1", "input": "hello",
            "observed": {"content": "hello world"},
            "expected": {"expected_output_contains": "hello"}}]});
        let refused = invoked(
            "eval.run.save_claimed",
            json!({"handle": store, "run_id": "short", "artifact": short}),
        );
        assert_eq!(refused["code"], "invalid_argument", "{refused}");
        assert!(
            refused["error"]
                .as_str()
                .unwrap()
                .contains("missing input_sha256"),
            "{refused}"
        );
        // Present is enough: the values of the members Rust rebuilds are not read.
        let mut unread = short.clone();
        for member in ["input_sha256", "report_sha256", "aggregate", "cases"] {
            unread[member] = json!("unread");
        }
        let saved = invoked(
            "eval.run.save_claimed",
            json!({"handle": store, "run_id": "short", "artifact": unread, "created_at": 2}),
        );
        assert_eq!(saved["ok"], true, "{saved}");
        assert_eq!(saved["data"]["artifact"]["cases"][0]["id"], "c1", "{saved}");
        // The other save takes a whole artifact only.
        let whole = invoked(
            "eval.run.save",
            json!({"handle": store, "run_id": "other", "artifact": short}),
        );
        assert_eq!(whole["ok"], false, "{whole}");
        // What the store refuses of a claimed artifact stays the caller's mistake.
        let refused = invoked(
            "eval.run.save_claimed",
            json!({"handle": store, "run_id": "short", "artifact": {"artifact_version": 2}}),
        );
        assert_eq!(refused["code"], "invalid_argument", "{refused}");
    }

    /// An artifact as 0.2.0 stored it: a message's `content` is text, an assistant message that calls a tool has
    /// none, and the cases hold floats, non-ASCII text and members that are not in alphabetical order. A 0.2.0 run
    /// itself gives every other message text, but 0.2.0 kept an observed history as it was given, so one holds
    /// messages of other roles without `content`, left out and null.
    const ARTIFACT_0_2_0: &str = include_str!("eval_artifact_0_2_0.json");

    #[test]
    fn an_artifact_stored_by_0_2_0_is_taken_with_its_own_hashes() {
        let artifact: Value = serde_json::from_str(ARTIFACT_0_2_0).unwrap();
        assert!(artifact["source_cases"][0]["observed"]["history"][1]["content"].is_string());
        let by_hand = &artifact["source_cases"][1]["observed"]["history"];
        assert_eq!(by_hand[3], json!({"role": "assistant"}));
        assert_eq!(by_hand[4], json!({"role": "user", "content": null}));
        assert_eq!(by_hand[5], json!({"role": "tool", "tool_call_id": "t1"}));
        let same = |held: &Value| {
            assert_eq!(held["input_sha256"], artifact["input_sha256"], "{held}");
            assert_eq!(held["report_sha256"], artifact["report_sha256"], "{held}");
            assert_eq!(held["source_cases"], artifact["source_cases"], "{held}");
        };
        let store = created("persistence.create");
        let saved = invoked(
            "eval.run.save",
            json!({"handle": store, "run_id": "old", "artifact": artifact}),
        );
        assert_eq!(saved["ok"], true, "{saved}");
        let held = invoked("eval.run.get", json!({"handle": store, "run_id": "old"}));
        same(&held["data"]["artifact"]);
        invoked(
            "eval.run.claim",
            json!({"handle": store, "run_id": "again", "claimed_at": 1}),
        );
        let claimed = invoked(
            "eval.run.save_claimed",
            json!({"handle": store, "run_id": "again", "artifact": artifact, "created_at": 2}),
        );
        assert_eq!(claimed["ok"], true, "{claimed}");
        same(&claimed["data"]["artifact"]);
        let replayed = invoked(
            "eval.replay_artifact",
            json!({"artifact": artifact, "require_replayable": true}),
        );
        assert_eq!(replayed["ok"], true, "{replayed}");
        same(&replayed["data"]["artifact"]);
        for (operation, payload) in taking(&artifact) {
            let taken = invoked(operation, payload);
            assert_eq!(taken["ok"], true, "{operation}: {taken}");
        }
    }

    /// The operations besides the saves and the replay that read a stored artifact.
    fn taking(artifact: &Value) -> [(&'static str, Value); 3] {
        [
            (
                "eval.quality_gate",
                json!({"artifact": artifact, "policy": {"max_failed_cases": 1}}),
            ),
            (
                "eval.diff",
                json!({"before_artifact": artifact, "after_artifact": artifact}),
            ),
            ("eval.aggregate_by_tag", json!({"artifact": artifact})),
        ]
    }

    #[test]
    fn a_changed_artifact_of_0_2_0_is_refused() {
        let mut changed: Value = serde_json::from_str(ARTIFACT_0_2_0).unwrap();
        changed["source_cases"][0]["observed"]["history"][1]["content"] = json!("changed");
        let store = created("persistence.create");
        let save = (
            "eval.run.save",
            json!({"handle": store, "run_id": "old", "artifact": changed}),
        );
        let replay = ("eval.replay_artifact", json!({"artifact": changed}));
        for (operation, payload) in taking(&changed).into_iter().chain([save, replay]) {
            let refused = invoked(operation, payload);
            assert_eq!(refused["ok"], false, "{operation}: {refused}");
        }
    }

    #[test]
    fn eval_run_prepare_normalizes_cases_and_concurrency() {
        let registry = UniversalHandleRegistry::default();
        let prepared = dispatch(
            "eval.run.prepare",
            &json!({
                "cases": [{"input":"hello", "expected_output_contains":"world"}],
                "concurrency": 2,
                "capture_artifact": true,
                "capture_inputs": false
            }),
            &registry,
        )
        .unwrap()
        .unwrap();
        assert_eq!(prepared["concurrency"], 2);
        assert_eq!(prepared["cases"][0]["id"], "case_2cf24dba");
        assert!(prepared["capture_artifact"].as_bool().unwrap());
        assert!(!prepared["capture_inputs"].as_bool().unwrap());
        assert!(!prepared["claimed"].as_bool().unwrap());
    }

    #[test]
    fn eval_run_scheduler_orders_results_and_keeps_incomplete_runs_abortable() {
        let registry = UniversalHandleRegistry::default();
        let prepared = dispatch(
            "eval.run.prepare",
            &json!({
                "concurrency": 2,
                "cases": [
                    {"id":"first", "input":"one", "expected_output_contains":"one"},
                    {"id":"second", "input":"two", "expected_output_contains":"two"},
                    {"id":"third", "input":"three", "expected_output_contains":"three"}
                ]
            }),
            &registry,
        )
        .unwrap()
        .unwrap();
        let run_handle = prepared["run_handle"].as_str().unwrap();
        let assignments = prepared["assignments"].as_array().unwrap();
        assert_eq!(assignments.len(), 2);
        assert_eq!(assignments[0]["index"], 0);
        assert_eq!(assignments[1]["index"], 1);

        let record = |assignment: &Value, output: &str| {
            dispatch(
                "eval.run.record_case",
                &json!({
                    "run_handle": run_handle,
                    "assignment_id": assignment["assignment_id"],
                    "agent_result": {"content": output, "history": []},
                    "duration_ms": 1.0
                }),
                &registry,
            )
            .unwrap()
            .unwrap()
        };
        let second = record(&assignments[1], "two");
        assert_eq!(second["next_assignment"]["index"], 2);
        let first = record(&assignments[0], "one");
        assert!(first["next_assignment"].is_null());
        assert!(dispatch(
            "eval.run.record_case",
            &json!({
                "run_handle": run_handle,
                "assignment_id": assignments[0]["assignment_id"],
                "agent_result": {"content":"one", "history":[]},
                "duration_ms": 1.0
            }),
            &registry,
        )
        .unwrap()
        .is_err());
        let third = record(&second["next_assignment"], "three");
        assert!(third["completed"].as_bool().unwrap());

        let finished = dispatch(
            "eval.run.finish",
            &json!({"run_handle":run_handle}),
            &registry,
        )
        .unwrap()
        .unwrap();
        let results = finished["result"]["results"].as_array().unwrap();
        assert_eq!(results[0]["case_id"], "first");
        assert_eq!(results[1]["case_id"], "second");
        assert_eq!(results[2]["case_id"], "third");
        assert_eq!(
            registry
                .eval_run_count
                .load(std::sync::atomic::Ordering::Acquire),
            0
        );

        let incomplete = dispatch(
            "eval.run.prepare",
            &json!({
                "cases": [{"input":"pending"}]
            }),
            &registry,
        )
        .unwrap()
        .unwrap();
        let pending_handle = incomplete["run_handle"].as_str().unwrap();
        assert!(dispatch(
            "eval.run.finish",
            &json!({"run_handle":pending_handle}),
            &registry
        )
        .unwrap()
        .is_err());
        assert!(registry.eval_runs.contains_key(pending_handle));
        let aborted = dispatch(
            "eval.run.finish",
            &json!({"run_handle":pending_handle,"status":"cancelled"}),
            &registry,
        )
        .unwrap()
        .unwrap();
        assert_eq!(aborted["status"], "cancelled");
        assert!(!registry.eval_runs.contains_key(pending_handle));
        assert_eq!(
            registry
                .eval_run_count
                .load(std::sync::atomic::Ordering::Acquire),
            0
        );
    }

    #[test]
    fn eval_run_scheduler_capacity_rejection_does_not_claim_persistence() {
        let registry = UniversalHandleRegistry::default();
        let logger = crate::persistence::SqliteWalLogger::in_memory().unwrap();
        registry
            .persistence
            .insert("wal_eval_capacity".into(), logger.clone());
        registry
            .eval_run_count
            .store(MAX_ACTIVE_EVAL_RUNS, std::sync::atomic::Ordering::Release);
        let result = dispatch(
            "eval.run.prepare",
            &json!({
                "handle": "wal_eval_capacity",
                "run_id": "capacity-rejected",
                "cases": [{"input":"x"}],
            }),
            &registry,
        )
        .unwrap();
        assert!(result.is_err());
        assert!(logger
            .claim_eval_run("capacity-rejected", unix_time_seconds())
            .is_ok());
        logger.release_eval_run_claim("capacity-rejected").unwrap();
        registry
            .eval_run_count
            .store(0, std::sync::atomic::Ordering::Release);
    }

    #[test]
    fn eval_run_scheduler_reaps_abandoned_run_and_releases_claim() {
        let registry = UniversalHandleRegistry::default();
        let logger = crate::persistence::SqliteWalLogger::in_memory().unwrap();
        registry
            .persistence
            .insert("wal_eval_reaper".into(), logger.clone());
        let prepared = dispatch(
            "eval.run.prepare",
            &json!({
                "handle":"wal_eval_reaper", "run_id":"abandoned",
                "cases":[{"input":"wait"}]
            }),
            &registry,
        )
        .unwrap()
        .unwrap();
        let old_handle = prepared["run_handle"].as_str().unwrap();
        let fresh = super::older(old_handle, EVAL_RUN_RETENTION, || {
            dispatch(
                "eval.run.prepare",
                &json!({
                    "cases":[{"input":"fresh"}]
                }),
                &registry,
            )
        })
        .unwrap()
        .unwrap();
        assert!(!registry.eval_runs.contains_key(old_handle));
        assert!(logger
            .claim_eval_run("abandoned", unix_time_seconds())
            .is_ok());
        logger.release_eval_run_claim("abandoned").unwrap();
        dispatch(
            "eval.run.finish",
            &json!({
                "run_handle": fresh["run_handle"], "status":"cancelled"
            }),
            &registry,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            registry
                .eval_run_count
                .load(std::sync::atomic::Ordering::Acquire),
            0
        );
    }

    #[test]
    fn eval_run_record_case_uses_canonical_case_and_observation_logic() {
        let registry = UniversalHandleRegistry::default();
        let prepared = dispatch(
            "eval.run.prepare",
            &json!({"cases":[{"id":"case-1","input":"answer","expected_output_contains":"42"}],"concurrency":4}),
            &registry,
        )
        .unwrap()
        .unwrap();
        let recorded = dispatch(
            "eval.run.record_case",
            &json!({
                "case": prepared["cases"][0],
                "agent_result": {"content":"The answer is 42", "history":[], "total_tokens":3, "total_cost_usd":0.25},
                "duration_ms":12.5
            }),
            &registry,
        )
        .unwrap()
        .unwrap();
        assert_eq!(recorded["id"], "case-1");
        assert!(recorded["result"]["passed"].as_bool().unwrap());
        assert_eq!(recorded["capture"]["observed"]["duration_ms"], 12.5);
        assert_eq!(recorded["capture"]["observed"]["total_tokens"], 3);

        let raw_case = dispatch(
            "eval.run.record_case",
            &json!({
                "case": {"input":"single case", "expected_output_contains":"yes"},
                "agent_result": {"content":"yes", "history":[]}
            }),
            &registry,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            raw_case["id"],
            crate::protocols::evaluation_case_id("single case")
        );
    }

    #[test]
    fn eval_run_finish_canonicalizes_order_and_releases_failed_run_claims() {
        let registry = UniversalHandleRegistry::default();
        let prepared = dispatch(
            "eval.run.prepare",
            &json!({"cases":[{"id":"first","input":"one"},{"id":"second","input":"two"}],"concurrency":2}),
            &registry,
        )
        .unwrap()
        .unwrap();
        let first = dispatch(
            "eval.run.record_case",
            &json!({"case":prepared["cases"][0],"agent_result":{"content":"one","history":[]},"duration_ms":1.0}),
            &registry,
        )
        .unwrap()
        .unwrap();
        let second = dispatch(
            "eval.run.record_case",
            &json!({"case":prepared["cases"][1],"agent_result":{"content":"two","history":[]},"duration_ms":2.0}),
            &registry,
        )
        .unwrap()
        .unwrap();
        let finished = dispatch(
            "eval.run.finish",
            &json!({
                "cases":prepared["cases"],
                "captures":[second["capture"], first["capture"]],
                "capture_artifact":true
            }),
            &registry,
        )
        .unwrap()
        .unwrap();
        assert!(finished["finished"].as_bool().unwrap());
        assert_eq!(finished["result"]["results"][0]["case_id"], "first");
        assert_eq!(finished["result"]["results"][1]["case_id"], "second");

        let aborted = dispatch("eval.run.finish", &json!({"status":"cancelled"}), &registry)
            .unwrap()
            .unwrap();
        assert_eq!(aborted["status"], "cancelled");
        assert!(!aborted["released"].as_bool().unwrap());
    }

    #[test]
    fn eval_run_prepare_and_finish_claim_and_persist_atomically() {
        let registry = UniversalHandleRegistry::default();
        registry.persistence.insert(
            "wal_eval_run_test".into(),
            crate::persistence::SqliteWalLogger::in_memory().unwrap(),
        );
        let prepared = dispatch(
            "eval.run.prepare",
            &json!({
                "handle":"wal_eval_run_test",
                "run_id":"run-1",
                "cases":[{"id":"case-1","input":"hello"}],
                "concurrency":1
            }),
            &registry,
        )
        .unwrap()
        .unwrap();
        assert!(prepared["claimed"].as_bool().unwrap());

        let recorded = dispatch(
            "eval.run.record_case",
            &json!({
                "case":prepared["cases"][0],
                "agent_result":{"content":"world","history":[]},
                "duration_ms":5.0
            }),
            &registry,
        )
        .unwrap()
        .unwrap();
        let finished = dispatch(
            "eval.run.finish",
            &json!({
                "handle":"wal_eval_run_test",
                "run_id":"run-1",
                "cases":prepared["cases"],
                "captures":[recorded["capture"]]
            }),
            &registry,
        )
        .unwrap()
        .unwrap();
        assert!(finished["finished"].as_bool().unwrap());
        assert_eq!(finished["result"]["run_id"], "run-1");
        let logger = registry.persistence.get("wal_eval_run_test").unwrap();
        assert!(logger.get_eval_run("run-1").unwrap().is_some());
        assert!(!logger.release_eval_run_claim("run-1").unwrap());
    }

    /// A finish that names a run by `handle` and `run_id` holds no claim token: however it ends, the claim
    /// another runner holds on the run stays.
    #[test]
    fn a_finish_without_a_run_handle_releases_no_claim() {
        let registry = UniversalHandleRegistry::default();
        registry.persistence.insert(
            "wal_eval_claimed".into(),
            crate::persistence::SqliteWalLogger::in_memory().unwrap(),
        );
        let claim = || {
            dispatch(
                "eval.run.claim",
                &json!({"handle":"wal_eval_claimed","run_id":"r","claimed_at":1.0}),
                &registry,
            )
            .unwrap()
        };
        claim().unwrap();
        for status in ["failed", "cancelled"] {
            let ended = dispatch(
                "eval.run.finish",
                &json!({"handle":"wal_eval_claimed","run_id":"r","status":status}),
                &registry,
            )
            .unwrap()
            .unwrap();
            assert_eq!(ended["released"], false, "{ended}");
            assert!(claim().is_err(), "a {status} finish released the claim");
        }
        assert!(dispatch(
            "eval.run.finish",
            &json!({"handle":"wal_eval_claimed","run_id":"r","cases":[{}],"captures":[]}),
            &registry,
        )
        .unwrap()
        .is_err());
        assert!(claim().is_err(), "a finish that failed released the claim");
    }

    /// A handle that is not text must not count as none, which records outside the run or without the timer.
    #[test]
    fn a_run_or_timer_handle_that_is_not_text_is_refused() {
        let registry = UniversalHandleRegistry::default();
        let record = |member: &str| {
            let mut args = json!({
                "case": {"id": "c", "input": "p"},
                "agent_result": {"content": "done", "history": []}
            });
            args[member] = json!(5);
            dispatch("eval.run.record_case", &args, &registry).unwrap()
        };
        for member in ["run_handle", "timer_handle"] {
            let refused = record(member).unwrap_err();
            assert!(
                refused.contains(&format!("{member} must be a string")),
                "{refused}"
            );
        }
        let finish = json!({"run_handle": 5, "status": "failed"});
        let refused = dispatch("eval.run.finish", &finish, &registry)
            .unwrap()
            .unwrap_err();
        assert!(refused.contains("run_handle must be a string"), "{refused}");
    }

    #[test]
    fn eval_run_record_case_owns_monotonic_duration_and_consumes_timer_once() {
        let registry = UniversalHandleRegistry::default();
        let timer = dispatch(
            "eval.run.record_case",
            &json!({"start_timer":true}),
            &registry,
        )
        .unwrap()
        .unwrap()["timer_handle"]
            .as_str()
            .unwrap()
            .to_owned();
        std::thread::sleep(std::time::Duration::from_millis(3));
        let recorded = dispatch(
            "eval.run.record_case",
            &json!({
                "case":{"id":"timed","input":"prompt"},
                "agent_result":{"content":"done","history":[],"total_tokens":1},
                "timer_handle":timer.clone()
            }),
            &registry,
        )
        .unwrap()
        .unwrap();
        let duration = recorded["capture"]["observed"]["duration_ms"]
            .as_f64()
            .unwrap();
        assert!(duration >= 1.0, "Rust timer recorded only {duration} ms");
        assert!(!registry.eval_timers.contains_key(&timer));
        assert!(dispatch(
            "eval.run.record_case",
            &json!({
                "case":{"id":"timed","input":"prompt"},
                "agent_result":{"content":"done"},"timer_handle":timer
            }),
            &registry,
        )
        .unwrap()
        .is_err());
    }

    #[test]
    fn finish_returns_an_artifact_only_when_asked_for_or_saved() {
        let registry = UniversalHandleRegistry::default();
        let invoke = |op: &str, args: Value| dispatch(op, &args, &registry).unwrap().unwrap();
        for capture_artifact in [false, true] {
            let prepared = invoke(
                "eval.run.prepare",
                json!({"cases":[{"id":"a","input":"x"}], "capture_artifact":capture_artifact}),
            );
            let run = &prepared["run_handle"];
            let recorded = invoke(
                "eval.run.record_case",
                json!({"run_handle":run, "agent_result":{"content":"x"}}),
            );
            let by_handle = invoke("eval.run.finish", json!({"run_handle":run}));
            let by_captures = invoke(
                "eval.run.finish",
                json!({
                    "cases":prepared["cases"],
                    "captures":[recorded["capture"]],
                    "capture_artifact":capture_artifact
                }),
            );
            let suite = invoke(
                "eval.suite",
                json!({
                    "cases":prepared["cases"],
                    "captures":[recorded["capture"]],
                    "capture_artifact":capture_artifact,
                    "handle":null,
                    "run_id":null
                }),
            );
            for output in [&by_handle["result"], &by_captures["result"], &suite] {
                assert_eq!(
                    output.get("artifact").is_some(),
                    capture_artifact,
                    "{output}"
                );
            }
        }
    }

    #[test]
    fn a_failed_record_case_keeps_its_assignment_and_timer_for_a_retry() {
        let registry = UniversalHandleRegistry::default();
        let prepared = dispatch(
            "eval.run.prepare",
            &json!({"cases":[{"input":"x"}]}),
            &registry,
        )
        .unwrap()
        .unwrap();
        let timer = dispatch(
            "eval.run.record_case",
            &json!({"start_timer":true}),
            &registry,
        )
        .unwrap()
        .unwrap();
        let record = |agent_result: Value| {
            dispatch(
                "eval.run.record_case",
                &json!({
                    "run_handle": prepared["run_handle"],
                    "assignment_id": prepared["assignments"][0]["assignment_id"],
                    "timer_handle": timer["timer_handle"],
                    "agent_result": agent_result,
                }),
                &registry,
            )
            .unwrap()
        };
        assert!(record(json!({"history": 5})).is_err());
        let recorded = record(json!({"content": "x"})).expect("the retry is accepted");
        assert_eq!(recorded["completed"], true);
        assert!(record(json!({"content": "x"})).is_err());
    }

    #[test]
    fn a_claim_left_in_a_closed_store_is_forgotten_once_its_lease_ran_out() {
        let registry = UniversalHandleRegistry::default();
        // Ends a run whose store was closed first, which leaves its claim behind.
        let leave = |store: &str, run_id: &str| {
            registry.persistence.insert(
                store.into(),
                crate::persistence::SqliteWalLogger::in_memory().unwrap(),
            );
            let prepared = dispatch(
                "eval.run.prepare",
                &json!({"handle":store, "run_id":run_id, "cases":[{"input":"x"}]}),
                &registry,
            )
            .unwrap()
            .unwrap();
            registry.persistence.remove(store);
            let run = prepared["run_handle"].as_str().unwrap();
            assert!(super::close_eval_run(&registry, run).unwrap());
        };
        leave("wal_eval_left_first", "left-first");
        assert!(super::release_is_pending(
            "wal_eval_left_first",
            "left-first"
        ));
        // The next claim that is left behind drops the ones whose lease ran out.
        super::older("left-first", crate::persistence::CLAIM_LEASE, || {
            leave("wal_eval_left_second", "left-second")
        });
        assert!(!super::release_is_pending(
            "wal_eval_left_first",
            "left-first"
        ));
        assert!(super::release_is_pending(
            "wal_eval_left_second",
            "left-second"
        ));
    }
}
