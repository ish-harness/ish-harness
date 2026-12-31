use super::{
    DurabilityError, LogOperation, SqliteWalLogger, StepSnapshotRecord, WalMode,
    WorkflowStepClaimRecord,
};
use crate::connector::StorageConnector;
use rusqlite::{params, OptionalExtension, TransactionBehavior};

fn remove_workflow_snapshot(
    connector: &dyn StorageConnector,
    snapshot_id: &str,
    expected: &serde_json::Value,
) -> Result<(), String> {
    match connector.get("step_snapshots", snapshot_id)? {
        None => Ok(()),
        Some(current) if &current == expected => {
            if connector.delete("step_snapshots", snapshot_id)? {
                Ok(())
            } else {
                Err(format!(
                    "workflow step snapshot '{snapshot_id}' changed during cleanup"
                ))
            }
        }
        Some(_) => Err(format!(
            "workflow step snapshot '{snapshot_id}' changed before cleanup"
        )),
    }
}

impl SqliteWalLogger {
    #[allow(clippy::too_many_arguments)]
    pub fn save_step_snapshot(
        &self,
        snapshot_id: &str,
        workflow_id: &str,
        step_name: &str,
        step_key: Option<&str>,
        status: &str,
        input_json: Option<&str>,
        output_json: Option<&str>,
        error: Option<&str>,
        duration_ms: f64,
        created_at: f64,
    ) -> Result<(), rusqlite::Error> {
        let op = LogOperation::SaveStepSnapshot {
            record: StepSnapshotRecord {
                snapshot_id: snapshot_id.to_string(),
                workflow_id: workflow_id.to_string(),
                step_name: step_name.to_string(),
                step_key: step_key.map(|s| s.to_string()),
                status: status.to_string(),
                input_json: input_json.map(|s| s.to_string()),
                output_json: output_json.map(|s| s.to_string()),
                error: error.map(|s| s.to_string()),
                duration_ms,
            },
            created_at,
        };
        self.push_op(op).map(|_| ()).map_err(|e| match e {
            DurabilityError::Sqlite(err) => err,
            other => rusqlite::Error::ToSqlConversionFailure(Box::new(other)),
        })
    }

    pub fn get_step_snapshot(
        &self,
        snapshot_id: &str,
    ) -> Result<Option<StepSnapshotRecord>, rusqlite::Error> {
        self.flush_before_tiered_read()?;
        if let Some(connector) = self.storage_connector() {
            return connector
                .get("step_snapshots", snapshot_id)
                .map_err(super::connector_backend::sql_error)?
                .map(super::connector_backend::step_snapshot_from_value)
                .transpose()
                .map_err(super::connector_backend::sql_error);
        }
        let conn = self
            .sqlite_connection()
            .expect("connector path handled before SQLite access")
            .lock();
        let mut stmt = conn.prepare(
            "SELECT snapshot_id, workflow_id, step_name, step_key, status, input_payload, output_payload, error, duration_ms FROM step_snapshots WHERE snapshot_id = ?1 LIMIT 1",
        )?;
        let mut rows = stmt.query(params![snapshot_id])?;
        if let Some(r) = rows.next()? {
            Ok(Some(StepSnapshotRecord {
                snapshot_id: r.get(0)?,
                workflow_id: r.get(1)?,
                step_name: r.get(2)?,
                step_key: r.get(3)?,
                status: r.get(4)?,
                input_json: r.get(5)?,
                output_json: r.get(6)?,
                error: r.get(7)?,
                duration_ms: r.get::<_, Option<f64>>(8)?.unwrap_or(0.0),
            }))
        } else {
            Ok(None)
        }
    }

    pub fn get_step_result(
        &self,
        workflow_id: &str,
        step_name: &str,
        step_key: Option<&str>,
    ) -> Result<Option<StepSnapshotRecord>, rusqlite::Error> {
        self.flush_before_tiered_read()?;
        if let Some(connector) = self.storage_connector() {
            let filters = if let Some(key) = step_key {
                vec![
                    ("workflow_id", serde_json::json!(workflow_id)),
                    ("step_name", serde_json::json!(step_name)),
                    ("step_key", serde_json::json!(key)),
                ]
            } else {
                vec![
                    ("workflow_id", serde_json::json!(workflow_id)),
                    ("step_name", serde_json::json!(step_name)),
                ]
            };
            return super::connector_backend::query(
                connector.as_ref(),
                "step_snapshots",
                &filters,
                Some("created_at"),
                true,
                Some(1),
            )
            .map_err(super::connector_backend::sql_error)?
            .into_iter()
            .next()
            .map(super::connector_backend::step_snapshot_from_value)
            .transpose()
            .map_err(super::connector_backend::sql_error);
        }
        let conn = self
            .sqlite_connection()
            .expect("connector path handled before SQLite access")
            .lock();
        let sql = if step_key.is_some() {
            "SELECT snapshot_id, workflow_id, step_name, step_key, status, input_payload, output_payload, error, duration_ms FROM step_snapshots WHERE workflow_id = ?1 AND step_name = ?2 AND step_key = ?3 ORDER BY created_at DESC LIMIT 1"
        } else {
            "SELECT snapshot_id, workflow_id, step_name, step_key, status, input_payload, output_payload, error, duration_ms FROM step_snapshots WHERE workflow_id = ?1 AND step_name = ?2 ORDER BY created_at DESC LIMIT 1"
        };
        let mut stmt = conn.prepare(sql)?;
        let mut rows = if let Some(sk) = step_key {
            stmt.query(params![workflow_id, step_name, sk])?
        } else {
            stmt.query(params![workflow_id, step_name])?
        };
        if let Some(r) = rows.next()? {
            Ok(Some(StepSnapshotRecord {
                snapshot_id: r.get(0)?,
                workflow_id: r.get(1)?,
                step_name: r.get(2)?,
                step_key: r.get(3)?,
                status: r.get(4)?,
                input_json: r.get(5)?,
                output_json: r.get(6)?,
                error: r.get(7)?,
                duration_ms: r.get::<_, Option<f64>>(8)?.unwrap_or(0.0),
            }))
        } else {
            Ok(None)
        }
    }

    /// Atomically claim a workflow step before its handler can cause side
    /// effects. Returns false when an earlier execution is complete, active,
    /// or uncertain; callers must not invoke the handler in that case.
    pub fn claim_workflow_step(
        &self,
        workflow_id: &str,
        step_name: &str,
        step_key: &str,
        input_json: &str,
        updated_at: f64,
    ) -> Result<bool, DurabilityError> {
        self.flush()?;
        if let Some(connector) = self.storage_connector() {
            let key =
                super::connector_backend::workflow_claim_key(workflow_id, step_name, step_key);
            let existing = connector
                .get("workflow_step_claims", &key)
                .map_err(DurabilityError::Connector)?;
            let (record, revision) = match existing {
                None => (
                    serde_json::json!({"workflow_id":workflow_id,"step_name":step_name,"step_key":step_key,"input_payload":input_json,"status":"running","updated_at":updated_at,"revision":1}),
                    None,
                ),
                Some(mut record)
                    if record["status"] == "retry_authorized"
                        && record["input_payload"]
                            .as_str()
                            .is_some_and(|stored| same_input(stored, input_json)) =>
                {
                    let revision = record
                        .get("revision")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(1);
                    record["status"] = serde_json::json!("running");
                    record["error"] = serde_json::Value::Null;
                    record["updated_at"] = serde_json::json!(updated_at);
                    record["revision"] =
                        serde_json::json!(super::connector_backend::next_revision(revision)
                            .map_err(DurabilityError::Connector)?);
                    (record, Some(revision))
                }
                Some(_) => return Ok(false),
            };
            return connector
                .put_if("workflow_step_claims", &key, record, revision)
                .map_err(DurabilityError::Connector);
        }
        let mut conn = self
            .sqlite_connection()
            .expect("connector path handled before SQLite access")
            .lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<(String, String)> = tx
            .query_row(
                "SELECT status, input_payload FROM workflow_step_claims WHERE workflow_id = ?1 AND step_name = ?2 AND step_key = ?3",
                params![workflow_id, step_name, step_key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let claimed = match existing {
            None => {
                tx.execute(
                    "INSERT INTO workflow_step_claims (workflow_id, step_name, step_key, input_payload, status, updated_at) VALUES (?1, ?2, ?3, ?4, 'running', ?5)",
                    params![workflow_id, step_name, step_key, input_json, updated_at],
                )?;
                true
            }
            Some((status, prior_input))
                if status == "retry_authorized" && same_input(&prior_input, input_json) =>
            {
                tx.execute(
                    "UPDATE workflow_step_claims SET status = 'running', error = NULL, updated_at = ?1 WHERE workflow_id = ?2 AND step_name = ?3 AND step_key = ?4",
                    params![updated_at, workflow_id, step_name, step_key],
                )?;
                true
            }
            Some(_) => false,
        };
        tx.commit()?;
        Ok(claimed)
    }

    /// Atomically persist the terminal replay snapshot and close its claim.
    pub fn finish_workflow_step_claim(
        &self,
        record: &StepSnapshotRecord,
        claim_status: &str,
        created_at: f64,
    ) -> Result<(), DurabilityError> {
        self.flush()?;
        if let Some(connector) = self.storage_connector() {
            let claim_key = super::connector_backend::workflow_claim_key(
                &record.workflow_id,
                &record.step_name,
                record.step_key.as_deref().unwrap_or(""),
            );
            let snapshot = super::connector_backend::step_snapshot_value(record, created_at, 0);
            let snapshot_created = match connector.put_if(
                "step_snapshots",
                &record.snapshot_id,
                snapshot.clone(),
                None,
            ) {
                Ok(true) => true,
                Ok(false) => match connector.get("step_snapshots", &record.snapshot_id) {
                    Ok(Some(current)) if current == snapshot => false,
                    Ok(current) => {
                        return Err(DurabilityError::Connector(format!(
                            "workflow step snapshot '{}' already exists with different contents (observed {current:?})",
                            record.snapshot_id
                        )));
                    }
                    Err(read_error) => {
                        return Err(DurabilityError::Connector(format!(
                            "workflow step snapshot '{}' already exists; unable to verify it: {read_error}",
                            record.snapshot_id
                        )));
                    }
                },
                Err(write_error) => match connector.get("step_snapshots", &record.snapshot_id) {
                    Ok(Some(current)) if current == snapshot => false,
                    Ok(current) => {
                        return Err(DurabilityError::Connector(format!(
                            "{write_error}; workflow snapshot write outcome is indeterminate (observed {current:?})"
                        )));
                    }
                    Err(read_error) => {
                        return Err(DurabilityError::Connector(format!(
                            "{write_error}; unable to verify workflow snapshot write: {read_error}"
                        )));
                    }
                },
            };
            let mut claim = match connector.get("workflow_step_claims", &claim_key) {
                Ok(Some(claim)) => claim,
                Ok(None) => {
                    if snapshot_created {
                        remove_workflow_snapshot(
                            connector.as_ref(),
                            &record.snapshot_id,
                            &snapshot,
                        )
                        .map_err(DurabilityError::Connector)?;
                    }
                    return Err(DurabilityError::Sqlite(
                        rusqlite::Error::QueryReturnedNoRows,
                    ));
                }
                Err(read_error) => {
                    if snapshot_created {
                        remove_workflow_snapshot(
                            connector.as_ref(),
                            &record.snapshot_id,
                            &snapshot,
                        )
                        .map_err(|cleanup_error| {
                            DurabilityError::Connector(format!(
                                "{read_error}; failed to remove uncommitted workflow snapshot '{}': {cleanup_error}",
                                record.snapshot_id
                            ))
                        })?;
                    }
                    return Err(DurabilityError::Connector(read_error));
                }
            };
            let revision = claim
                .get("revision")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(1);
            let next_revision = match super::connector_backend::next_revision(revision) {
                Ok(next_revision) => next_revision,
                Err(error) => {
                    if snapshot_created {
                        remove_workflow_snapshot(
                            connector.as_ref(),
                            &record.snapshot_id,
                            &snapshot,
                        )
                        .map_err(DurabilityError::Connector)?;
                    }
                    return Err(DurabilityError::Connector(error));
                }
            };
            let old_claim = claim.clone();
            claim["status"] = serde_json::json!(claim_status);
            claim["output_payload"] = serde_json::json!(record.output_json);
            claim["error"] = serde_json::json!(record.error);
            claim["updated_at"] = serde_json::json!(created_at);
            claim["revision"] = serde_json::json!(next_revision);
            let updated_claim = claim.clone();
            let prior_error =
                match connector.put_if("workflow_step_claims", &claim_key, claim, Some(revision)) {
                    Ok(true) => return Ok(()),
                    Ok(false) => None,
                    Err(error) => Some(error),
                };
            match connector.get("workflow_step_claims", &claim_key) {
                Ok(Some(current)) if current == updated_claim => {}
                Ok(Some(current)) if current == old_claim => {
                    if snapshot_created {
                        remove_workflow_snapshot(
                            connector.as_ref(),
                            &record.snapshot_id,
                            &snapshot,
                        )
                        .map_err(|cleanup_error| {
                            DurabilityError::Connector(format!(
                                "{}; workflow snapshot rollback failed: {cleanup_error}",
                                prior_error
                                    .as_deref()
                                    .unwrap_or("workflow claim CAS returned false")
                            ))
                        })?;
                    }
                    return Err(DurabilityError::Connector(prior_error.unwrap_or_else(
                        || format!("workflow claim CAS failed for '{}'", record.workflow_id),
                    )));
                }
                Ok(current) => {
                    return Err(DurabilityError::Connector(format!(
                        "{}; workflow claim update outcome is indeterminate (observed {current:?})",
                        prior_error
                            .as_deref()
                            .unwrap_or("workflow claim CAS returned false")
                    )));
                }
                Err(read_error) => {
                    return Err(DurabilityError::Connector(format!(
                        "{}; unable to verify workflow claim update: {read_error}",
                        prior_error
                            .as_deref()
                            .unwrap_or("workflow claim CAS returned false")
                    )));
                }
            }
            return Ok(());
        }
        let mut conn = self
            .sqlite_connection()
            .expect("connector path handled before SQLite access")
            .lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT OR REPLACE INTO step_snapshots VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                record.snapshot_id,
                record.workflow_id,
                record.step_name,
                record.step_key,
                record.status,
                record.input_json,
                record.output_json,
                record.error,
                record.duration_ms,
                created_at,
            ],
        )?;
        let updated = tx.execute(
            "UPDATE workflow_step_claims SET status = ?1, output_payload = ?2, error = ?3, updated_at = ?4 WHERE workflow_id = ?5 AND step_name = ?6 AND step_key = ?7",
            params![
                claim_status,
                record.output_json,
                record.error,
                created_at,
                record.workflow_id,
                record.step_name,
                record.step_key,
            ],
        )?;
        if updated != 1 {
            return Err(DurabilityError::Sqlite(
                rusqlite::Error::QueryReturnedNoRows,
            ));
        }
        tx.commit()?;
        Ok(())
    }

    pub fn get_workflow_step_claims(
        &self,
        workflow_id: &str,
    ) -> Result<Vec<WorkflowStepClaimRecord>, rusqlite::Error> {
        if self.wal_mode == WalMode::Tiered {
            self.flush().map_err(|error| match error {
                DurabilityError::Sqlite(sqlite) => sqlite,
                other => rusqlite::Error::ToSqlConversionFailure(Box::new(other)),
            })?;
        }
        if let Some(connector) = self.storage_connector() {
            return super::connector_backend::query(
                connector.as_ref(),
                "workflow_step_claims",
                &[("workflow_id", serde_json::json!(workflow_id))],
                Some("updated_at"),
                false,
                None,
            )
            .map_err(super::connector_backend::sql_error)?
            .into_iter()
            .map(super::connector_backend::workflow_claim_from_value)
            .collect();
        }
        let conn = self
            .sqlite_connection()
            .expect("connector path handled before SQLite access")
            .lock();
        let mut stmt = conn.prepare(
            "SELECT workflow_id, step_name, step_key, input_payload, status, output_payload, error, updated_at FROM workflow_step_claims WHERE workflow_id = ?1 ORDER BY updated_at ASC",
        )?;
        let rows = stmt.query_map(params![workflow_id], |row| {
            Ok(WorkflowStepClaimRecord {
                workflow_id: row.get(0)?,
                step_name: row.get(1)?,
                step_key: row.get(2)?,
                input_json: row.get(3)?,
                status: row.get(4)?,
                output_json: row.get(5)?,
                error: row.get(6)?,
                updated_at: row.get(7)?,
            })
        })?;
        rows.collect()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn resolve_workflow_step_claim(
        &self,
        workflow_id: &str,
        step_name: &str,
        step_key: &str,
        resolution: &str,
        snapshot_id: Option<&str>,
        output_json: Option<&str>,
        updated_at: f64,
    ) -> Result<(), DurabilityError> {
        if !matches!(resolution, "retry" | "completed") {
            return Err(DurabilityError::WorkflowClaimResolution(format!(
                "unsupported resolution '{resolution}'"
            )));
        }
        if resolution == "completed" && (snapshot_id.is_none() || output_json.is_none()) {
            return Err(DurabilityError::WorkflowClaimResolution(
                "completed resolution requires a snapshot ID and output".into(),
            ));
        }

        self.flush()?;
        if let Some(connector) = self.storage_connector() {
            let claim_key =
                super::connector_backend::workflow_claim_key(workflow_id, step_name, step_key);
            let Some(mut claim) = connector
                .get("workflow_step_claims", &claim_key)
                .map_err(DurabilityError::Connector)?
            else {
                return Err(DurabilityError::WorkflowClaimResolution(
                    "claim does not exist".into(),
                ));
            };
            let status = claim["status"].as_str().unwrap_or_default().to_string();
            let input = claim["input_payload"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            if !matches!(status.as_str(), "running" | "uncertain" | "failed") {
                return Err(DurabilityError::WorkflowClaimResolution(format!(
                    "claim is '{status}', expected a running or unresolved claim"
                )));
            }
            let revision = claim
                .get("revision")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(1);
            let next_revision = super::connector_backend::next_revision(revision)
                .map_err(DurabilityError::Connector)?;
            if resolution == "retry" {
                claim["status"] = serde_json::json!("retry_authorized");
                claim["output_payload"] = serde_json::Value::Null;
                claim["error"] =
                    serde_json::json!("Manually reconciled: retry declared safe by caller");
                claim["updated_at"] = serde_json::json!(updated_at);
                claim["revision"] = serde_json::json!(next_revision);
                if !connector
                    .put_if("workflow_step_claims", &claim_key, claim, Some(revision))
                    .map_err(DurabilityError::Connector)?
                {
                    return Err(DurabilityError::WorkflowClaimResolution(
                        "claim revision conflict".into(),
                    ));
                }
            } else {
                let snapshot = StepSnapshotRecord {
                    snapshot_id: snapshot_id.unwrap().to_string(),
                    workflow_id: workflow_id.into(),
                    step_name: step_name.into(),
                    step_key: Some(step_key.into()),
                    status: "completed".into(),
                    input_json: Some(input),
                    output_json: output_json.map(str::to_owned),
                    error: None,
                    duration_ms: 0.0,
                };
                let snapshot_value =
                    super::connector_backend::step_snapshot_value(&snapshot, updated_at, 0);
                match connector.put_if(
                    "step_snapshots",
                    snapshot_id.unwrap(),
                    snapshot_value.clone(),
                    None,
                ) {
                    Ok(true) => {}
                    Ok(false) => match connector
                        .get("step_snapshots", snapshot_id.unwrap())
                        .map_err(DurabilityError::Connector)?
                    {
                        Some(current) if current == snapshot_value => {}
                        _ => {
                            return Err(DurabilityError::WorkflowClaimResolution(
                                "snapshot already exists with different contents".into(),
                            ));
                        }
                    },
                    Err(write_error) => match connector.get("step_snapshots", snapshot_id.unwrap())
                    {
                        Ok(Some(current)) if current == snapshot_value => {}
                        Ok(current) => {
                            return Err(DurabilityError::Connector(format!(
                                "{write_error}; workflow reconciliation snapshot outcome is indeterminate (observed {current:?})"
                            )));
                        }
                        Err(read_error) => {
                            return Err(DurabilityError::Connector(format!(
                                "{write_error}; unable to verify workflow reconciliation snapshot: {read_error}"
                            )));
                        }
                    },
                }
                let old_claim = claim.clone();
                claim["status"] = serde_json::json!("completed");
                claim["output_payload"] = serde_json::json!(output_json);
                claim["error"] = serde_json::Value::Null;
                claim["updated_at"] = serde_json::json!(updated_at);
                claim["revision"] = serde_json::json!(next_revision);
                let updated_claim = claim.clone();
                match connector.put_if("workflow_step_claims", &claim_key, claim, Some(revision)) {
                    Ok(true) => {}
                    result @ (Ok(false) | Err(_)) => {
                        match connector.get("workflow_step_claims", &claim_key) {
                            Ok(Some(current)) if current == updated_claim => {}
                            Ok(Some(current)) if current == old_claim => {
                                return Err(DurabilityError::WorkflowClaimResolution(format!(
                                    "claim revision conflict after {result:?}; the identical reconciliation snapshot is retained so this operation can be retried"
                                )));
                            }
                            Ok(current) => {
                                return Err(DurabilityError::Connector(format!(
                                    "claim update outcome is indeterminate after {result:?} (observed {current:?})"
                                )));
                            }
                            Err(read_error) => {
                                return Err(DurabilityError::Connector(format!(
                                    "claim update outcome is indeterminate after {result:?}: {read_error}"
                                )));
                            }
                        }
                    }
                }
            }
            return Ok(());
        }
        let mut conn = self
            .sqlite_connection()
            .expect("connector path handled before SQLite access")
            .lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let claim: Option<(String, String)> = tx
            .query_row(
                "SELECT status, input_payload FROM workflow_step_claims WHERE workflow_id = ?1 AND step_name = ?2 AND step_key = ?3",
                params![workflow_id, step_name, step_key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((status, input_json)) = claim else {
            return Err(DurabilityError::WorkflowClaimResolution(
                "claim does not exist".into(),
            ));
        };
        if !matches!(status.as_str(), "running" | "uncertain" | "failed") {
            return Err(DurabilityError::WorkflowClaimResolution(format!(
                "claim is '{status}', expected a running or unresolved claim"
            )));
        }

        if resolution == "retry" {
            tx.execute(
                "UPDATE workflow_step_claims SET status = 'retry_authorized', output_payload = NULL, error = 'Manually reconciled: retry declared safe by caller', updated_at = ?1 WHERE workflow_id = ?2 AND step_name = ?3 AND step_key = ?4",
                params![updated_at, workflow_id, step_name, step_key],
            )?;
        } else {
            tx.execute(
                "INSERT INTO step_snapshots (snapshot_id, workflow_id, step_name, step_key, status, input_payload, output_payload, error, duration_ms, created_at) VALUES (?1, ?2, ?3, ?4, 'completed', ?5, ?6, NULL, 0.0, ?7)",
                params![snapshot_id, workflow_id, step_name, step_key, input_json, output_json, updated_at],
            )?;
            tx.execute(
                "UPDATE workflow_step_claims SET status = 'completed', output_payload = ?1, error = NULL, updated_at = ?2 WHERE workflow_id = ?3 AND step_name = ?4 AND step_key = ?5",
                params![output_json, updated_at, workflow_id, step_name, step_key],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn get_workflow_steps(
        &self,
        workflow_id: &str,
    ) -> Result<Vec<StepSnapshotRecord>, rusqlite::Error> {
        self.flush_before_tiered_read()?;
        if let Some(connector) = self.storage_connector() {
            return super::connector_backend::query(
                connector.as_ref(),
                "step_snapshots",
                &[("workflow_id", serde_json::json!(workflow_id))],
                Some("created_at"),
                false,
                None,
            )
            .map_err(super::connector_backend::sql_error)?
            .into_iter()
            .map(super::connector_backend::step_snapshot_from_value)
            .map(|row| row.map_err(super::connector_backend::sql_error))
            .collect();
        }
        let conn = self
            .sqlite_connection()
            .expect("connector path handled before SQLite access")
            .lock();
        let mut stmt = conn.prepare(
            "SELECT snapshot_id, workflow_id, step_name, step_key, status, input_payload, output_payload, error, duration_ms FROM step_snapshots WHERE workflow_id = ?1 ORDER BY created_at ASC",
        )?;
        let rows = stmt.query_map(params![workflow_id], |r| {
            Ok(StepSnapshotRecord {
                snapshot_id: r.get(0)?,
                workflow_id: r.get(1)?,
                step_name: r.get(2)?,
                step_key: r.get(3)?,
                status: r.get(4)?,
                input_json: r.get(5)?,
                output_json: r.get(6)?,
                error: r.get(7)?,
                duration_ms: r.get::<_, Option<f64>>(8)?.unwrap_or(0.0),
            })
        })?;
        rows.collect()
    }

    pub fn list_workflows(&self, limit: usize) -> Result<Vec<(String, usize)>, rusqlite::Error> {
        let limit = limit.min(super::MAX_LIST_LIMIT);
        self.flush_before_tiered_read()?;
        if let Some(connector) = self.storage_connector() {
            let rows = super::connector_backend::query(
                connector.as_ref(),
                "step_snapshots",
                &[],
                Some("created_at"),
                false,
                None,
            )
            .map_err(super::connector_backend::sql_error)?;
            let mut counts = std::collections::BTreeMap::<String, usize>::new();
            for row in rows {
                let id = row
                    .get("workflow_id")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| {
                        super::connector_backend::sql_error("snapshot missing workflow_id")
                    })?;
                *counts.entry(id.to_string()).or_default() += 1;
            }
            return Ok(counts.into_iter().take(limit).collect());
        }
        let conn = self
            .sqlite_connection()
            .expect("connector path handled before SQLite access")
            .lock();
        let mut stmt = conn.prepare(
            "SELECT workflow_id, COUNT(*) FROM step_snapshots GROUP BY workflow_id LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, usize>(1)?))
        })?;
        rows.collect()
    }
}

/// Whether two stored step inputs are the same JSON value. Key order is not compared: rows written with
/// sorted keys and rows written in a host's insertion order name the same input. Text that is not JSON is
/// compared as text.
fn same_input(stored: &str, input_json: &str) -> bool {
    match (
        serde_json::from_str::<serde_json::Value>(stored),
        serde_json::from_str::<serde_json::Value>(input_json),
    ) {
        (Ok(stored), Ok(input)) => stored == input,
        _ => stored == input_json,
    }
}
