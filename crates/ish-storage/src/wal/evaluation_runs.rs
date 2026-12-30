use super::{validate_eval_run_id, SqliteWalLogger};
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvaluationRunSummary {
    pub run_id: String,
    pub input_sha256: String,
    pub report_sha256: String,
    pub total: u64,
    pub passed: u64,
    pub failed: u64,
    pub created_at: f64,
}

/// The rule of a time an evaluation run is saved or claimed at.
pub fn validate_eval_time(member: &str, time: f64) -> Result<(), String> {
    if time.is_finite() && time >= 0.0 {
        return Ok(());
    }
    Err(format!("{member} must be finite and non-negative"))
}

/// The rule of the `limit` of a list of runs.
pub fn validate_eval_list_limit(limit: usize) -> Result<(), String> {
    if (1..=1_000).contains(&limit) {
        return Ok(());
    }
    Err("limit must be between 1 and 1000".into())
}

/// Whether an evaluation artifact may be saved: it is one of version 2 that its own source cases give again.
pub fn validate_eval_artifact(artifact_json: &str) -> Result<(), String> {
    let artifact: serde_json::Value = serde_json::from_str(artifact_json)
        .map_err(|error| format!("artifact_json is invalid JSON: {error}"))?;
    evaluation_run_summary("", 0.0, &artifact).map(drop)
}

/// What a claimed save takes of the artifact it is given. It must be whole, and only its version and its
/// `source_cases` are read: the artifact stored is rebuilt from those, so no other member is compared with what was
/// sent.
fn rebuild_claimed_artifact(artifact_json: &str) -> Result<serde_json::Value, String> {
    let submitted: serde_json::Value = serde_json::from_str(artifact_json)
        .map_err(|error| format!("artifact_json is invalid JSON: {error}"))?;
    if submitted
        .get("artifact_version")
        .and_then(serde_json::Value::as_u64)
        != Some(2)
    {
        return Err("evaluation artifact version 2 is required".into());
    }
    let source_cases = submitted
        .get("source_cases")
        .and_then(serde_json::Value::as_array)
        .ok_or("evaluation artifact is missing source_cases")?;
    for member in ["input_sha256", "report_sha256", "aggregate", "cases"] {
        if submitted.get(member).is_none() {
            return Err(format!("evaluation artifact is missing {member}"));
        }
    }
    crate::protocols::evaluate_case_suite(source_cases)
}

/// Whether [`SqliteWalLogger::save_claimed_eval_run`] takes this artifact, checked without a store.
pub fn validate_claimed_eval_artifact(artifact_json: &str) -> Result<(), String> {
    rebuild_claimed_artifact(artifact_json).map(drop)
}

fn evaluation_run_summary(
    run_id: &str,
    created_at: f64,
    artifact: &serde_json::Value,
) -> Result<EvaluationRunSummary, String> {
    let artifact_version = artifact
        .get("artifact_version")
        .and_then(|value| value.as_u64())
        .ok_or("evaluation artifact is missing artifact_version")?;
    if artifact_version == 1 {
        return Err(
            "evaluation artifact version 1 is historical and non-replayable; version 2 is required"
                .into(),
        );
    }
    if artifact_version != 2 {
        return Err(format!(
            "unsupported evaluation artifact version {artifact_version}; version 2 is required"
        ));
    }
    let source_cases = artifact
        .get("source_cases")
        .and_then(serde_json::Value::as_array)
        .ok_or("evaluation artifact is missing source_cases")?;
    let recomputed = crate::protocols::evaluate_case_suite(source_cases)?;
    if !ish_eval::json_semantically_equal(&recomputed, artifact) {
        return Err("evaluation artifact does not match its source_cases or report hash".into());
    }
    let aggregate = artifact
        .get("aggregate")
        .ok_or("evaluation artifact is missing aggregate")?;
    let total = aggregate
        .get("total")
        .and_then(serde_json::Value::as_u64)
        .ok_or("evaluation artifact aggregate.total is invalid")?;
    let passed = aggregate
        .get("passed")
        .and_then(serde_json::Value::as_u64)
        .ok_or("evaluation artifact aggregate.passed is invalid")?;
    let failed = aggregate
        .get("failed")
        .and_then(serde_json::Value::as_u64)
        .ok_or("evaluation artifact aggregate.failed is invalid")?;
    if passed.saturating_add(failed) != total {
        return Err("evaluation artifact aggregate counts are inconsistent".into());
    }
    let digest = |key: &str| -> Result<String, String> {
        let value = artifact
            .get(key)
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| format!("evaluation artifact {key} is missing"))?;
        if value.len() != 64
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        {
            return Err(format!(
                "evaluation artifact {key} is not a lowercase SHA-256 digest"
            ));
        }
        Ok(value.to_string())
    };
    Ok(EvaluationRunSummary {
        run_id: run_id.to_string(),
        input_sha256: digest("input_sha256")?,
        report_sha256: digest("report_sha256")?,
        total,
        passed,
        failed,
        created_at,
    })
}

/// How long a claim holds with nobody releasing it, so that a process that ended
/// does not keep a run id for ever. It is as long as a prepared run is retained,
/// and an abandoned run is only reaped when another is prepared: a run that lasts
/// longer can lose its run id to another claim.
pub const CLAIM_LEASE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

fn new_claim_owner() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

fn unix_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

fn is_released(claim: &serde_json::Value) -> bool {
    claim["released"] == true
}

impl SqliteWalLogger {
    /// Atomically reserve an evaluation run ID before host callbacks execute.
    /// A claim remains until it is consumed by `save_claimed_eval_run`,
    /// explicitly released after failure/recovery, or its lease runs out.
    pub fn claim_eval_run(&self, run_id: &str, claimed_at: f64) -> Result<(), String> {
        self.claim_eval_run_as(run_id, claimed_at, &new_claim_owner(), &|_| false)
    }

    /// [`Self::claim_eval_run`] for the owner `owner`. A claim already there is
    /// taken over, by compare-and-swap, when its owner is one `ended` answers
    /// for (the caller knows that run is over, whether or not its release has
    /// reached the store), when its lease ran out ([`CLAIM_LEASE`]), or when it
    /// was released.
    pub fn claim_eval_run_as(
        &self,
        run_id: &str,
        claimed_at: f64,
        owner: &str,
        ended: &dyn Fn(&str) -> bool,
    ) -> Result<(), String> {
        validate_eval_run_id(run_id)?;
        validate_eval_time("claimed_at", claimed_at)?;
        let now = unix_now();
        let lease_until = now + CLAIM_LEASE.as_secs_f64();
        let in_progress = || format!("evaluation run '{run_id}' is already in progress");
        if let Some(connector) = self.storage_connector() {
            if connector.get("evaluation_runs", run_id)?.is_some() {
                return Err(format!("evaluation run '{run_id}' already exists"));
            }
            let claim = |revision: u64| serde_json::json!({"run_id":run_id,"claimed_at":claimed_at,"revision":revision,"owner":owner,"lease_until":lease_until});
            if connector.put_if("evaluation_run_claims", run_id, claim(1), None)? {
                return Ok(());
            }
            // The record changes under a release that is just landing: read again.
            for _ in 0..3 {
                let Some(held) = connector.get("evaluation_run_claims", run_id)? else {
                    if connector.put_if("evaluation_run_claims", run_id, claim(1), None)? {
                        return Ok(());
                    }
                    continue;
                };
                let free = is_released(&held)
                    || held["owner"].as_str().is_some_and(ended)
                    || held["lease_until"]
                        .as_f64()
                        .is_some_and(|until| until < now);
                let Some(revision) = held["revision"].as_u64().filter(|_| free) else {
                    break;
                };
                if connector.put_if(
                    "evaluation_run_claims",
                    run_id,
                    claim(revision + 1),
                    Some(revision),
                )? {
                    return Ok(());
                }
            }
            return Err(in_progress());
        }
        let mut conn = self
            .sqlite_connection()
            .expect("connector path handled before SQLite access")
            .lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let completed: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM evaluation_runs WHERE run_id = ?1)",
                params![run_id],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        if completed {
            return Err(format!("evaluation run '{run_id}' already exists"));
        }
        let held: Option<(Option<String>, Option<f64>)> = tx
            .query_row(
                "SELECT o.owner, o.lease_until FROM evaluation_run_claims c \
                 LEFT JOIN evaluation_run_claim_owners o ON o.run_id = c.run_id WHERE c.run_id = ?1",
                params![run_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        if let Some((held_by, until)) = held {
            if !(held_by.as_deref().is_some_and(ended) || until.is_some_and(|until| until < now)) {
                return Err(in_progress());
            }
        }
        tx.execute(
            "INSERT OR REPLACE INTO evaluation_run_claims (run_id, claimed_at) VALUES (?1, ?2)",
            params![run_id, claimed_at],
        )
        .map_err(|error| error.to_string())?;
        tx.execute(
            "INSERT OR REPLACE INTO evaluation_run_claim_owners (run_id, owner, lease_until) VALUES (?1, ?2, ?3)",
            params![run_id, owner, lease_until],
        )
        .map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(())
    }

    /// Release a failed or abandoned evaluation reservation. Returns whether
    /// a claim was present. Callers may use this to recover after a process exit.
    pub fn release_eval_run_claim(&self, run_id: &str) -> Result<bool, String> {
        validate_eval_run_id(run_id)?;
        if let Some(connector) = self.storage_connector() {
            let released = connector
                .get("evaluation_run_claims", run_id)?
                .is_some_and(|held| is_released(&held));
            let deleted = connector.delete("evaluation_run_claims", run_id)?;
            return Ok(deleted && !released);
        }
        let conn = self
            .sqlite_connection()
            .expect("connector path handled before SQLite access")
            .lock();
        let deleted = conn
            .execute(
                "DELETE FROM evaluation_run_claims WHERE run_id = ?1",
                params![run_id],
            )
            .map_err(|error| error.to_string())?;
        Ok(deleted > 0)
    }

    /// Release the claim of `run_id` only while `owner` holds it, for a release
    /// that may land late: a claim made since stays. A connector store has no
    /// conditional delete, so the record is marked released by compare-and-swap
    /// (a released record is no claim). Returns whether this released it.
    pub fn release_eval_run_claim_of(&self, run_id: &str, owner: &str) -> Result<bool, String> {
        validate_eval_run_id(run_id)?;
        if let Some(connector) = self.storage_connector() {
            let Some(held) = connector.get("evaluation_run_claims", run_id)? else {
                return Ok(false);
            };
            let Some(revision) = held["revision"]
                .as_u64()
                .filter(|_| held["owner"] == owner && !is_released(&held))
            else {
                return Ok(false);
            };
            return connector.put_if(
                "evaluation_run_claims",
                run_id,
                serde_json::json!({"run_id":run_id,"revision":revision + 1,"released":true}),
                Some(revision),
            );
        }
        let conn = self
            .sqlite_connection()
            .expect("connector path handled before SQLite access")
            .lock();
        let deleted = conn
            .execute(
                "DELETE FROM evaluation_run_claims WHERE run_id = ?1 AND EXISTS(\
                 SELECT 1 FROM evaluation_run_claim_owners WHERE run_id = ?1 AND owner = ?2)",
                params![run_id, owner],
            )
            .map_err(|error| error.to_string())?;
        Ok(deleted > 0)
    }

    /// Atomically persist the artifact and consume its pre-execution claim.
    pub fn save_claimed_eval_run(
        &self,
        run_id: &str,
        artifact_json: &str,
        created_at: f64,
    ) -> Result<String, String> {
        validate_eval_run_id(run_id)?;
        validate_eval_time("created_at", created_at)?;
        // Rebuild in Rust after crossing the language boundary. JSON serializers
        // differ in how they preserve integral floating-point values (for example,
        // `0.0` may become `0`), which otherwise changes the report hash.
        let artifact = rebuild_claimed_artifact(artifact_json)?;
        let canonical_artifact_json =
            serde_json::to_string(&artifact).map_err(|error| error.to_string())?;
        let summary = evaluation_run_summary(run_id, created_at, &artifact)?;
        if let Some(connector) = self.storage_connector() {
            let record = serde_json::json!({
                "run_id":summary.run_id,"artifact_json":canonical_artifact_json,"input_sha256":summary.input_sha256,
                "report_sha256":summary.report_sha256,"total":summary.total,"passed":summary.passed,
                "failed":summary.failed,"created_at":summary.created_at
            });
            let existing = connector.get("evaluation_runs", run_id)?;
            if existing.is_none()
                && connector
                    .get("evaluation_run_claims", run_id)?
                    .is_none_or(|held| is_released(&held))
            {
                return Err(format!("evaluation run '{run_id}' has no active claim"));
            }
            match existing {
                Some(existing) if existing == record => {}
                Some(_) => return Err(format!("evaluation run '{run_id}' already exists")),
                None => match connector.put_if("evaluation_runs", run_id, record.clone(), None) {
                    Ok(true) => {}
                    Ok(false) => match connector.get("evaluation_runs", run_id)? {
                        Some(existing) if existing == record => {}
                        _ => return Err(format!("evaluation run '{run_id}' already exists")),
                    },
                    Err(write_error) => match connector.get("evaluation_runs", run_id) {
                        Ok(Some(existing)) if existing == record => {}
                        Ok(current) => {
                            return Err(format!(
                                "{write_error}; evaluation run write outcome is indeterminate (observed {current:?})"
                            ));
                        }
                        Err(read_error) => {
                            return Err(format!(
                                "{write_error}; unable to verify evaluation run write: {read_error}"
                            ));
                        }
                    },
                },
            }
            let delete_result = connector.delete("evaluation_run_claims", run_id);
            match delete_result {
                Ok(true) => {}
                delete_result @ (Ok(false) | Err(_)) => {
                    match connector.get("evaluation_run_claims", run_id) {
                        Ok(None) => {}
                        Ok(Some(_)) => {
                            return Err(format!(
                            "evaluation run '{run_id}' was saved but its claim remains after {delete_result:?}; retry to finalize"
                        ));
                        }
                        Err(read_error) => {
                            return Err(format!(
                            "evaluation run '{run_id}' was saved but claim deletion outcome is indeterminate ({delete_result:?}): {read_error}"
                        ));
                        }
                    }
                }
            }
            return Ok(canonical_artifact_json);
        }
        let mut conn = self
            .sqlite_connection()
            .expect("connector path handled before SQLite access")
            .lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let claimed: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM evaluation_run_claims WHERE run_id = ?1)",
                params![run_id],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        if !claimed {
            return Err(format!("evaluation run '{run_id}' has no active claim"));
        }
        tx.execute(
            "INSERT INTO evaluation_runs (run_id, artifact_json, input_sha256, report_sha256, total, passed, failed, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                summary.run_id,
                canonical_artifact_json,
                summary.input_sha256,
                summary.report_sha256,
                summary.total,
                summary.passed,
                summary.failed,
                summary.created_at,
            ],
        )
        .map_err(|error| {
            if matches!(error, rusqlite::Error::SqliteFailure(ref code, _)
                if code.code == rusqlite::ErrorCode::ConstraintViolation)
            {
                format!("evaluation run '{run_id}' already exists")
            } else {
                error.to_string()
            }
        })?;
        tx.execute(
            "DELETE FROM evaluation_run_claims WHERE run_id = ?1",
            params![run_id],
        )
        .map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(canonical_artifact_json)
    }

    /// Persist a validated deterministic evaluation artifact without replacing
    /// an existing run. Artifacts remain opaque to storage after validation so
    /// retrieval returns the exact JSON string submitted by the caller.
    pub fn save_eval_run(
        &self,
        run_id: &str,
        artifact_json: &str,
        created_at: f64,
    ) -> Result<(), String> {
        validate_eval_run_id(run_id)?;
        validate_eval_time("created_at", created_at)?;
        let artifact: serde_json::Value = serde_json::from_str(artifact_json)
            .map_err(|error| format!("artifact_json is invalid JSON: {error}"))?;
        let summary = evaluation_run_summary(run_id, created_at, &artifact)?;
        if let Some(connector) = self.storage_connector() {
            let record = serde_json::json!({
                "run_id":summary.run_id,"artifact_json":artifact_json,"input_sha256":summary.input_sha256,
                "report_sha256":summary.report_sha256,"total":summary.total,"passed":summary.passed,
                "failed":summary.failed,"created_at":summary.created_at
            });
            if !connector.put_if("evaluation_runs", run_id, record, None)? {
                return Err(format!("evaluation run '{run_id}' already exists"));
            }
            return Ok(());
        }
        let conn = self
            .sqlite_connection()
            .expect("connector path handled before SQLite access")
            .lock();
        conn.execute(
            "INSERT INTO evaluation_runs (run_id, artifact_json, input_sha256, report_sha256, total, passed, failed, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                summary.run_id,
                artifact_json,
                summary.input_sha256,
                summary.report_sha256,
                summary.total,
                summary.passed,
                summary.failed,
                summary.created_at,
            ],
        ).map_err(|error| {
            if matches!(error, rusqlite::Error::SqliteFailure(ref code, _)
                if code.code == rusqlite::ErrorCode::ConstraintViolation)
            {
                format!("evaluation run '{run_id}' already exists")
            } else {
                error.to_string()
            }
        })?;
        Ok(())
    }

    pub fn get_eval_run(&self, run_id: &str) -> Result<Option<String>, String> {
        validate_eval_run_id(run_id)?;
        if self.wal_mode == super::WalMode::Tiered {
            self.flush().map_err(|error| error.to_string())?;
        }
        if let Some(connector) = self.storage_connector() {
            return connector
                .get("evaluation_runs", run_id)?
                .map(|row| {
                    row.get("artifact_json")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned)
                        .ok_or_else(|| "evaluation record is missing artifact_json".to_string())
                })
                .transpose();
        }
        let conn = self
            .sqlite_connection()
            .expect("connector path handled before SQLite access")
            .lock();
        conn.query_row(
            "SELECT artifact_json FROM evaluation_runs WHERE run_id = ?1",
            params![run_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())
    }

    /// List newest runs first, with run_id as a stable tie-breaker.
    pub fn list_eval_runs(&self, limit: usize) -> Result<Vec<EvaluationRunSummary>, String> {
        validate_eval_list_limit(limit)?;
        if self.wal_mode == super::WalMode::Tiered {
            self.flush().map_err(|error| error.to_string())?;
        }
        if let Some(connector) = self.storage_connector() {
            let mut rows = super::connector_backend::query(
                connector.as_ref(),
                "evaluation_runs",
                &[],
                None,
                false,
                None,
            )?;
            rows.sort_by(|a, b| {
                b.get("created_at")
                    .and_then(serde_json::Value::as_f64)
                    .partial_cmp(&a.get("created_at").and_then(serde_json::Value::as_f64))
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| {
                        a.get("run_id")
                            .and_then(serde_json::Value::as_str)
                            .cmp(&b.get("run_id").and_then(serde_json::Value::as_str))
                    })
            });
            return rows
                .into_iter()
                .take(limit)
                .map(|row| {
                    Ok(EvaluationRunSummary {
                        run_id: row
                            .get("run_id")
                            .and_then(serde_json::Value::as_str)
                            .ok_or("evaluation record missing run_id")?
                            .to_string(),
                        input_sha256: row
                            .get("input_sha256")
                            .and_then(serde_json::Value::as_str)
                            .ok_or("evaluation record missing input_sha256")?
                            .to_string(),
                        report_sha256: row
                            .get("report_sha256")
                            .and_then(serde_json::Value::as_str)
                            .ok_or("evaluation record missing report_sha256")?
                            .to_string(),
                        total: row
                            .get("total")
                            .and_then(serde_json::Value::as_u64)
                            .ok_or("evaluation record missing total")?,
                        passed: row
                            .get("passed")
                            .and_then(serde_json::Value::as_u64)
                            .ok_or("evaluation record missing passed")?,
                        failed: row
                            .get("failed")
                            .and_then(serde_json::Value::as_u64)
                            .ok_or("evaluation record missing failed")?,
                        created_at: row
                            .get("created_at")
                            .and_then(serde_json::Value::as_f64)
                            .ok_or("evaluation record missing created_at")?,
                    })
                })
                .collect();
        }
        let conn = self
            .sqlite_connection()
            .expect("connector path handled before SQLite access")
            .lock();
        let mut statement = conn
            .prepare("SELECT run_id, input_sha256, report_sha256, total, passed, failed, created_at FROM evaluation_runs ORDER BY created_at DESC, run_id ASC LIMIT ?1")
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map(params![limit as u64], |row| {
                Ok(EvaluationRunSummary {
                    run_id: row.get(0)?,
                    input_sha256: row.get(1)?,
                    report_sha256: row.get(2)?,
                    total: row.get(3)?,
                    passed: row.get(4)?,
                    failed: row.get(5)?,
                    created_at: row.get(6)?,
                })
            })
            .map_err(|error| error.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod evaluation_run_store_tests {
    use super::SqliteWalLogger;
    use crate::protocols::evaluate_case_suite;
    use serde_json::{json, Value};

    fn artifact(content: &str) -> String {
        let cases = vec![json!({
            "id": "case-1",
            "observed": {"content": content, "history": [], "duration_ms": 1.25},
            "expected": {"expected_output_contains": "answer"}
        })];
        serde_json::to_string(&evaluate_case_suite(&cases).unwrap()).unwrap()
    }

    #[test]
    fn a_claimed_artifact_without_a_member_is_refused_by_name() {
        let whole = serde_json::json!({"artifact_version": 2, "source_cases": [], "input_sha256": "",
            "report_sha256": "", "aggregate": {}, "cases": []});
        for member in ["input_sha256", "report_sha256", "aggregate", "cases"] {
            let mut short = whole.clone();
            short.as_object_mut().unwrap().remove(member);
            let error = super::validate_claimed_eval_artifact(&short.to_string()).unwrap_err();
            assert_eq!(error, format!("evaluation artifact is missing {member}"));
        }
    }

    #[test]
    fn eval_run_store_reopens_verifies_and_returns_exact_artifact_json() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("eval-runs.sqlite");
        let exact_artifact = artifact("the answer is 42");
        {
            let logger = SqliteWalLogger::new(&path).unwrap();
            logger
                .save_eval_run("run-1", &exact_artifact, 10.5)
                .unwrap();
            let error = logger
                .save_eval_run("run-1", &exact_artifact, 11.0)
                .unwrap_err();
            assert!(error.contains("already exists"));
            assert!(logger.get_eval_run("missing-run").unwrap().is_none());
        }

        let reopened = SqliteWalLogger::new(&path).unwrap();
        assert_eq!(
            reopened.get_eval_run("run-1").unwrap().as_deref(),
            Some(exact_artifact.as_str())
        );
        let replay_source: Value =
            serde_json::from_str(reopened.get_eval_run("run-1").unwrap().as_deref().unwrap())
                .unwrap();
        let replayed =
            evaluate_case_suite(replay_source["source_cases"].as_array().unwrap()).unwrap();
        assert_eq!(replayed, replay_source);
        let summary = reopened.list_eval_runs(1).unwrap();
        assert_eq!(summary.len(), 1);
        assert_eq!(summary[0].run_id, "run-1");
        assert_eq!(summary[0].total, 1);
        assert_eq!(summary[0].passed, 1);
    }

    #[test]
    fn concurrent_eval_run_saves_across_sqlite_connections_persist_only_one_artifact() {
        use std::sync::{Arc, Barrier};

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("eval-run-race.sqlite");
        let first = SqliteWalLogger::new(&path).unwrap();
        let second = SqliteWalLogger::new(&path).unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let first_barrier = Arc::clone(&barrier);
        let second_barrier = Arc::clone(&barrier);
        let first_artifact = artifact("first concurrent result");
        let second_artifact = artifact("second concurrent result");

        let first_save = std::thread::spawn(move || {
            first_barrier.wait();
            first.save_eval_run("concurrent-run", &first_artifact, 1.0)
        });
        let second_save = std::thread::spawn(move || {
            second_barrier.wait();
            second.save_eval_run("concurrent-run", &second_artifact, 2.0)
        });
        let outcomes = [first_save.join().unwrap(), second_save.join().unwrap()];

        assert_eq!(outcomes.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(outcomes.iter().filter(|result| result.is_err()).count(), 1);
        assert!(outcomes
            .iter()
            .filter_map(|result| result.as_ref().err())
            .next()
            .unwrap()
            .contains("already exists"));

        let reopened = SqliteWalLogger::new(&path).unwrap();
        assert_eq!(reopened.list_eval_runs(10).unwrap().len(), 1);
        let stored = reopened.get_eval_run("concurrent-run").unwrap().unwrap();
        assert!(
            stored == artifact("first concurrent result")
                || stored == artifact("second concurrent result")
        );
    }

    #[test]
    fn evaluation_run_claim_is_atomic_across_sqlite_connections_and_consumed_on_save() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("eval-claims.sqlite");
        let first = SqliteWalLogger::new(&path).unwrap();
        let second = SqliteWalLogger::new(&path).unwrap();

        first.claim_eval_run("claimed-run", 1.0).unwrap();
        let duplicate = second.claim_eval_run("claimed-run", 2.0).unwrap_err();
        assert!(duplicate.contains("already in progress"), "{duplicate}");

        assert!(first.release_eval_run_claim("claimed-run").unwrap());
        assert!(!first.release_eval_run_claim("claimed-run").unwrap());
        second.claim_eval_run("claimed-run", 3.0).unwrap();
        let artifact = artifact("claimed winner answer");
        second
            .save_claimed_eval_run("claimed-run", &artifact, 4.0)
            .unwrap();

        assert_eq!(
            first.get_eval_run("claimed-run").unwrap().as_deref(),
            Some(artifact.as_str())
        );
        assert!(first
            .claim_eval_run("claimed-run", 5.0)
            .unwrap_err()
            .contains("already exists"));
    }

    /// A claim left by a process that is gone is free once its lease ran out, and not before;
    /// a release for another owner leaves a claim alone.
    #[test]
    fn an_evaluation_claim_is_free_once_its_lease_ran_out() {
        let connector = SqliteWalLogger::from_connector(
            std::sync::Arc::new(crate::connector::InMemoryStorageConnector::default()),
            crate::wal::WalMode::Tiered,
            64,
            crate::wal::OverflowPolicy::Reject,
        );
        for logger in [SqliteWalLogger::in_memory().unwrap(), connector] {
            logger
                .claim_eval_run_as("left", 1.0, "gone", &|_| false)
                .unwrap();
            let held = logger.claim_eval_run("left", 2.0).unwrap_err();
            assert!(held.contains("already in progress"), "{held}");
            assert!(!logger.release_eval_run_claim_of("left", "another").unwrap());

            if let Some(store) = logger.storage_connector() {
                let mut claim = store.get("evaluation_run_claims", "left").unwrap().unwrap();
                claim["lease_until"] = json!(1.0);
                store.put("evaluation_run_claims", "left", claim).unwrap();
            } else {
                logger
                    .sqlite_connection()
                    .unwrap()
                    .lock()
                    .execute(
                        "UPDATE evaluation_run_claim_owners SET lease_until = 1.0",
                        [],
                    )
                    .unwrap();
            }
            logger.claim_eval_run("left", 3.0).unwrap();
        }
    }

    /// The owner of a claim goes with the claim, however it ends.
    #[test]
    fn a_claim_that_ends_takes_its_owner_record_with_it() {
        let logger = SqliteWalLogger::in_memory().unwrap();
        let sql = |statement: &str| {
            logger
                .sqlite_connection()
                .unwrap()
                .lock()
                .query_row(statement, [], |row| row.get::<_, i64>(0))
                .unwrap()
        };
        let owners = || sql("SELECT COUNT(*) FROM evaluation_run_claim_owners");

        logger
            .claim_eval_run_as("a", 1.0, "one", &|_| false)
            .unwrap();
        assert!(logger.release_eval_run_claim_of("a", "one").unwrap());
        assert_eq!(owners(), 0, "release of an owner");
        logger.claim_eval_run("a", 1.0).unwrap();
        assert!(logger.release_eval_run_claim("a").unwrap());
        assert_eq!(owners(), 0, "release");
        let cases = vec![json!(
            {"id": "c", "input": "x", "observed": {"output": "x"}, "expected": {"expected_output_contains": "x"}}
        )];
        let artifact = crate::protocols::evaluate_case_suite(&cases).unwrap();
        logger.claim_eval_run("saved", 1.0).unwrap();
        logger
            .save_claimed_eval_run("saved", &artifact.to_string(), 2.0)
            .unwrap();
        assert_eq!(owners(), 0, "save");
    }

    /// A claim made by a process that records no owner is not taken over because of an owner
    /// record an earlier claim of the run id left behind.
    #[test]
    fn a_claim_with_no_owner_is_not_judged_by_a_record_left_behind() {
        let logger = SqliteWalLogger::in_memory().unwrap();
        logger
            .sqlite_connection()
            .unwrap()
            .lock()
            .execute_batch(
                "INSERT INTO evaluation_run_claim_owners (run_id, owner, lease_until) \
                 VALUES ('old', 'gone', 1.0); \
                 INSERT INTO evaluation_run_claims (run_id, claimed_at) VALUES ('old', 2.0);",
            )
            .unwrap();
        let held = logger.claim_eval_run("old", 3.0).unwrap_err();
        assert!(held.contains("already in progress"), "{held}");
    }

    #[test]
    fn claimed_eval_run_rebuilds_artifact_after_json_number_normalization() {
        let logger = SqliteWalLogger::in_memory().unwrap();
        let cases = vec![json!({
            "id": "numeric-case",
            "input": "check number serialization",
            "observed": {
                "content": "answer",
                "history": [],
                "duration_ms": 1.25,
                "total_tokens": 1,
                "total_cost_usd": 0.0
            },
            "expected": {"expected_output_contains": "answer"}
        })];
        let artifact = crate::protocols::evaluate_case_suite(&cases).unwrap();
        let mut wire_artifact = artifact;
        // JavaScript JSON.stringify emits `0` for a Rust-produced `0.0`.
        wire_artifact["source_cases"][0]["observed"]["total_cost_usd"] = json!(0);
        let wire_json = serde_json::to_string(&wire_artifact).unwrap();

        logger.claim_eval_run("numeric-roundtrip", 1.0).unwrap();
        let saved = logger
            .save_claimed_eval_run("numeric-roundtrip", &wire_json, 2.0)
            .unwrap();
        let saved_value: Value = serde_json::from_str(&saved).unwrap();
        let expected =
            crate::protocols::evaluate_case_suite(saved_value["source_cases"].as_array().unwrap())
                .unwrap();
        assert_eq!(saved_value, expected);
        assert_eq!(
            logger.get_eval_run("numeric-roundtrip").unwrap().as_deref(),
            Some(saved.as_str())
        );
    }

    #[test]
    fn unclaimed_eval_run_accepts_safe_float_integer_json_roundtrip_and_rejects_tampering() {
        let logger = SqliteWalLogger::in_memory().unwrap();
        let mut wire_artifact: Value = serde_json::from_str(&artifact("answer")).unwrap();

        fn json_stringify_number_normalization(value: &mut Value) {
            match value {
                Value::Number(number) if number.is_f64() => {
                    if let Some(float) = number.as_f64() {
                        if float.is_finite()
                            && float.fract() == 0.0
                            && float.abs() <= 9_007_199_254_740_991.0
                        {
                            *value = json!(float as i64);
                        }
                    }
                }
                Value::Array(items) => {
                    for item in items {
                        json_stringify_number_normalization(item);
                    }
                }
                Value::Object(fields) => {
                    for item in fields.values_mut() {
                        json_stringify_number_normalization(item);
                    }
                }
                _ => {}
            }
        }

        json_stringify_number_normalization(&mut wire_artifact);
        let wire_json = serde_json::to_string(&wire_artifact).unwrap();
        logger
            .save_eval_run("normalized-run", &wire_json, 1.0)
            .unwrap();

        wire_artifact["report_sha256"] = Value::String("0".repeat(64));
        let tampered_json = serde_json::to_string(&wire_artifact).unwrap();
        assert!(logger
            .save_eval_run("tampered-normalized-run", &tampered_json, 1.0)
            .unwrap_err()
            .contains("does not match"));
    }

    #[test]
    fn eval_run_store_rejects_invalid_ids_artifacts_and_list_limits() {
        let logger = SqliteWalLogger::in_memory().unwrap();
        let exact_artifact = artifact("the answer is 42");
        let mut historical_v1: Value = serde_json::from_str(&exact_artifact).unwrap();
        historical_v1["artifact_version"] = json!(1);
        assert!(logger
            .save_eval_run("historical-v1", &historical_v1.to_string(), 1.0)
            .unwrap_err()
            .contains("historical and non-replayable"));
        for run_id in ["", " padded ", "line\nbreak", &"x".repeat(129)] {
            assert!(logger.save_eval_run(run_id, &exact_artifact, 1.0).is_err());
        }
        let mut corrupt: Value = serde_json::from_str(&exact_artifact).unwrap();
        corrupt["report_sha256"] = Value::String("0".repeat(64));
        assert!(logger
            .save_eval_run("corrupt", &corrupt.to_string(), 1.0)
            .unwrap_err()
            .contains("does not match"));
        assert!(logger
            .save_eval_run("bad-time", &exact_artifact, f64::NAN)
            .is_err());
        assert!(logger.list_eval_runs(0).is_err());
        assert!(logger.list_eval_runs(1_001).is_err());
    }

    #[test]
    fn eval_run_listing_is_newest_first_and_stable_for_equal_timestamps() {
        let logger = SqliteWalLogger::in_memory().unwrap();
        let artifact = artifact("answer");
        logger.save_eval_run("b", &artifact, 5.0).unwrap();
        logger.save_eval_run("a", &artifact, 5.0).unwrap();
        logger.save_eval_run("c", &artifact, 6.0).unwrap();
        let runs = logger.list_eval_runs(10).unwrap();
        assert_eq!(
            runs.iter()
                .map(|run| run.run_id.as_str())
                .collect::<Vec<_>>(),
            ["c", "a", "b"]
        );
        assert_eq!(logger.list_eval_runs(1).unwrap()[0].run_id, "c");
    }
}
