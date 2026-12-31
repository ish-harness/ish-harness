use super::SqliteWalLogger;
use crate::connector::StorageConnector;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

fn delete_snapshot(
    connector: &dyn StorageConnector,
    snapshot_id: &str,
    expected: &serde_json::Value,
) -> Result<(), String> {
    match connector.get("snapshots", snapshot_id)? {
        None => Ok(()),
        Some(current) if &current == expected => {
            if connector.delete("snapshots", snapshot_id)? {
                Ok(())
            } else {
                Err(format!(
                    "approval snapshot '{snapshot_id}' changed during cleanup"
                ))
            }
        }
        Some(_) => Err(format!(
            "approval snapshot '{snapshot_id}' changed before cleanup"
        )),
    }
}

fn rollback_snapshot(
    connector: &dyn StorageConnector,
    snapshot_id: &str,
    old_snapshot: serde_json::Value,
    advanced_revision: i64,
) -> Result<(), String> {
    match connector.put_if(
        "snapshots",
        snapshot_id,
        old_snapshot.clone(),
        Some(advanced_revision as u64),
    ) {
        Ok(true) => Ok(()),
        Ok(false) | Err(_) => match connector.get("snapshots", snapshot_id)? {
            Some(current) if current == old_snapshot => Ok(()),
            Some(current) => Err(format!(
                "snapshot rollback did not complete; observed {current:?}"
            )),
            None => Err("snapshot disappeared during rollback".into()),
        },
    }
}

/// Whether a claim in this state keeps its snapshot from being saved over.
fn holds_its_snapshot(claim: &serde_json::Value) -> bool {
    matches!(
        claim.get("status").and_then(serde_json::Value::as_str),
        Some("running" | "uncertain" | "retry_authorized" | "approve" | "reject")
    )
}

/// Gives up the claim `made` that was just written over `before`, unless somebody else has changed it since.
fn give_up_claim(
    connector: &dyn StorageConnector,
    snapshot_id: &str,
    made: &serde_json::Value,
    before: Option<serde_json::Value>,
) -> Result<(), String> {
    if connector
        .get("approval_resume_claims", snapshot_id)?
        .as_ref()
        != Some(made)
    {
        return Ok(());
    }
    let done = match before {
        None => connector.delete("approval_resume_claims", snapshot_id)?,
        Some(mut before) => {
            let revision = made.get("revision").and_then(serde_json::Value::as_u64);
            let revision = revision.unwrap_or(1);
            before["revision"] =
                serde_json::json!(super::connector_backend::next_revision(revision)?);
            connector.put_if(
                "approval_resume_claims",
                snapshot_id,
                before,
                Some(revision),
            )?
        }
    };
    if done {
        Ok(())
    } else {
        Err(format!(
            "approval claim of '{snapshot_id}' changed while it was given up"
        ))
    }
}

/// Writes the claim `made` over `before` (none: a new one), and keeps it only if the snapshot is still at
/// `expected_revision`. A connector has no transaction over both records: a save that read no claim before this one
/// was written may have gone through in between.
fn write_claim(
    connector: &dyn StorageConnector,
    snapshot_id: &str,
    expected_revision: i64,
    made: serde_json::Value,
    before: Option<serde_json::Value>,
) -> Result<bool, String> {
    let at = before.as_ref().map(|before| {
        let revision = before.get("revision").and_then(serde_json::Value::as_u64);
        revision.unwrap_or(1)
    });
    if !connector.put_if("approval_resume_claims", snapshot_id, made.clone(), at)? {
        return Ok(false);
    }
    let snapshot = connector.get("snapshots", snapshot_id);
    let stands = match &snapshot {
        Ok(Some(snapshot)) => {
            let revision = snapshot.get("revision").and_then(serde_json::Value::as_i64);
            revision == Some(expected_revision)
        }
        _ => false,
    };
    if !stands {
        give_up_claim(connector, snapshot_id, &made, before)?;
    }
    snapshot.map(|_| stands)
}

impl SqliteWalLogger {
    /// Atomically save the next approval pause and complete its predecessor's
    /// resume claim. A failed ownership check rolls back the new snapshot.
    pub fn save_reapproval_and_finish(
        &self,
        previous_snapshot_id: &str,
        claim_token: &str,
        next_snapshot_id: &str,
        payload_json: &str,
        updated_at: f64,
    ) -> Result<bool, rusqlite::Error> {
        if let Some(connector) = self.storage_connector() {
            let next = serde_json::json!({"snapshot_id":next_snapshot_id,"payload_json":payload_json,"updated_at":updated_at,"revision":1});
            let snapshot_created = match connector.put_if(
                "snapshots",
                next_snapshot_id,
                next.clone(),
                None,
            ) {
                Ok(true) => true,
                Ok(false) => return Err(rusqlite::Error::QueryReturnedNoRows),
                Err(write_error) => match connector.get("snapshots", next_snapshot_id) {
                    Ok(Some(current)) if current == next => false,
                    Ok(current) => {
                        return Err(super::connector_backend::sql_error(format!(
                            "{write_error}; approval snapshot write outcome is indeterminate (observed {current:?})"
                        )));
                    }
                    Err(read_error) => {
                        return Err(super::connector_backend::sql_error(format!(
                            "{write_error}; unable to verify approval snapshot write: {read_error}"
                        )));
                    }
                },
            };
            let mut claim = match connector.get("approval_resume_claims", previous_snapshot_id) {
                Ok(Some(claim)) => claim,
                Ok(None) => {
                    if snapshot_created {
                        delete_snapshot(connector.as_ref(), next_snapshot_id, &next)
                            .map_err(super::connector_backend::sql_error)?;
                    }
                    return Ok(false);
                }
                Err(read_error) => {
                    if snapshot_created {
                        delete_snapshot(connector.as_ref(), next_snapshot_id, &next)
                            .map_err(|cleanup_error| {
                                super::connector_backend::sql_error(format!(
                                    "{read_error}; failed to remove uncommitted approval snapshot '{next_snapshot_id}': {cleanup_error}"
                                ))
                            })?;
                    }
                    return Err(super::connector_backend::sql_error(read_error));
                }
            };
            if claim.get("claim_token").and_then(serde_json::Value::as_str) != Some(claim_token)
                || claim.get("status").and_then(serde_json::Value::as_str) != Some("running")
            {
                if snapshot_created {
                    delete_snapshot(connector.as_ref(), next_snapshot_id, &next)
                        .map_err(super::connector_backend::sql_error)?;
                }
                return Ok(false);
            }
            let revision = claim
                .get("revision")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(1);
            let Some(next_revision) = revision.checked_add(1) else {
                if snapshot_created {
                    delete_snapshot(connector.as_ref(), next_snapshot_id, &next)
                        .map_err(super::connector_backend::sql_error)?;
                }
                return Err(super::connector_backend::sql_error(
                    "storage connector revision overflow",
                ));
            };
            let old_claim = claim.clone();
            claim["status"] = serde_json::json!("completed");
            claim["updated_at"] = serde_json::json!(updated_at);
            claim["revision"] = serde_json::json!(next_revision);
            let updated_claim = claim.clone();
            match connector.put_if(
                "approval_resume_claims",
                previous_snapshot_id,
                claim,
                Some(revision),
            ) {
                Ok(true) => {}
                Ok(false) => match connector.get("approval_resume_claims", previous_snapshot_id) {
                    Ok(Some(current)) if current == updated_claim => {}
                    Ok(Some(current)) if current == old_claim => {
                        if snapshot_created {
                            delete_snapshot(connector.as_ref(), next_snapshot_id, &next)
                                .map_err(super::connector_backend::sql_error)?;
                        }
                        return Ok(false);
                    }
                    Ok(current) => {
                        return Err(super::connector_backend::sql_error(format!(
                            "approval claim changed during completion (observed {current:?})"
                        )));
                    }
                    Err(read_error) => {
                        return Err(super::connector_backend::sql_error(format!(
                            "approval claim CAS failed; unable to verify state: {read_error}"
                        )));
                    }
                },
                Err(write_error) => {
                    match connector.get("approval_resume_claims", previous_snapshot_id) {
                        Ok(Some(current)) if current == updated_claim => {}
                        Ok(Some(current)) if current == old_claim => {
                            if snapshot_created {
                                delete_snapshot(connector.as_ref(), next_snapshot_id, &next)
                                .map_err(|cleanup_error| {
                                    super::connector_backend::sql_error(format!(
                                        "{write_error}; failed to remove uncommitted approval snapshot: {cleanup_error}"
                                    ))
                                })?;
                            }
                            return Err(super::connector_backend::sql_error(write_error));
                        }
                        Ok(current) => {
                            return Err(super::connector_backend::sql_error(format!(
                            "{write_error}; approval claim update outcome is indeterminate (observed {current:?})"
                        )));
                        }
                        Err(read_error) => {
                            return Err(super::connector_backend::sql_error(format!(
                            "{write_error}; unable to verify approval claim update: {read_error}"
                        )));
                        }
                    }
                }
            }
            return Ok(true);
        }
        let mut conn = self
            .sqlite_connection()
            .expect("connector path handled before SQLite access")
            .lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO snapshots (snapshot_id, payload_json, updated_at, revision) VALUES (?1, ?2, ?3, 1)",
            params![next_snapshot_id, payload_json, updated_at],
        )?;
        let finished = tx.execute(
            "UPDATE approval_resume_claims SET status = 'completed', updated_at = ?1 WHERE snapshot_id = ?2 AND claim_token = ?3 AND status = 'running'",
            params![updated_at, previous_snapshot_id, claim_token],
        )?;
        if finished != 1 {
            return Ok(false);
        }
        tx.commit()?;
        Ok(true)
    }

    pub fn save_snapshot(
        &self,
        snapshot_id: &str,
        payload_json: &str,
        updated_at: f64,
    ) -> Result<(), rusqlite::Error> {
        if let Some(connector) = self.storage_connector() {
            if let Some(mut existing) = connector.get("snapshots", snapshot_id).map_err(super::connector_backend::sql_error)? {
                let claim = connector.get("approval_resume_claims", snapshot_id).map_err(super::connector_backend::sql_error)?;
                if claim.as_ref().is_some_and(holds_its_snapshot) { return Err(rusqlite::Error::QueryReturnedNoRows); }
                let old_snapshot = existing.clone();
                let revision = existing.get("revision").and_then(serde_json::Value::as_u64).unwrap_or(1);
                let next_revision = super::connector_backend::next_revision(revision).map_err(super::connector_backend::sql_error)?;
                existing["payload_json"] = serde_json::json!(payload_json); existing["updated_at"] = serde_json::json!(updated_at); existing["revision"] = serde_json::json!(next_revision);
                if !connector.put_if("snapshots", snapshot_id, existing, Some(revision)).map_err(super::connector_backend::sql_error)? { return Err(rusqlite::Error::QueryReturnedNoRows); }
                // A claim written since the look above is one on the payload that was just replaced: the save is taken
                // back. One on the new revision is a claim on what is stored.
                let claim = connector.get("approval_resume_claims", snapshot_id);
                let overtaken = match &claim {
                    Ok(claim) => claim.as_ref().is_some_and(|claim| {
                        let claimed = claim.get("snapshot_revision").and_then(serde_json::Value::as_u64);
                        holds_its_snapshot(claim) && claimed != Some(next_revision)
                    }),
                    Err(_) => true,
                };
                if overtaken {
                    rollback_snapshot(connector.as_ref(), snapshot_id, old_snapshot, next_revision as i64).map_err(super::connector_backend::sql_error)?;
                    return Err(claim.map_or_else(super::connector_backend::sql_error, |_| rusqlite::Error::QueryReturnedNoRows));
                }
            } else if !connector.put_if("snapshots", snapshot_id, serde_json::json!({"snapshot_id":snapshot_id,"payload_json":payload_json,"updated_at":updated_at,"revision":1}), None).map_err(super::connector_backend::sql_error)? { return Err(rusqlite::Error::QueryReturnedNoRows); }
            return Ok(());
        }
        let conn = self
            .sqlite_connection()
            .expect("connector path handled before SQLite access")
            .lock();
        let changed = conn.execute(
            "INSERT INTO snapshots (snapshot_id, payload_json, updated_at, revision) VALUES (?1, ?2, ?3, 1) ON CONFLICT(snapshot_id) DO UPDATE SET payload_json = excluded.payload_json, updated_at = excluded.updated_at, revision = snapshots.revision + 1 WHERE snapshots.revision < 9223372036854775807 AND NOT EXISTS (SELECT 1 FROM approval_resume_claims WHERE snapshot_id = excluded.snapshot_id AND status IN ('running', 'uncertain', 'retry_authorized', 'approve', 'reject'))",
            params![snapshot_id, payload_json, updated_at],
        )?;
        if changed != 1 {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        Ok(())
    }

    pub fn save_snapshot_claimed(
        &self,
        snapshot_id: &str,
        expected_revision: i64,
        claim_token: &str,
        payload_json: &str,
        updated_at: f64,
    ) -> Result<Option<i64>, rusqlite::Error> {
        let next_revision = expected_revision
            .checked_add(1)
            .ok_or_else(|| super::connector_backend::sql_error("snapshot revision overflow"))?;
        if let Some(connector) = self.storage_connector() {
            let Some(mut snapshot) = connector
                .get("snapshots", snapshot_id)
                .map_err(super::connector_backend::sql_error)?
            else {
                return Ok(None);
            };
            let Some(mut claim) = connector
                .get("approval_resume_claims", snapshot_id)
                .map_err(super::connector_backend::sql_error)?
            else {
                return Ok(None);
            };
            let revision = snapshot
                .get("revision")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(1);
            let claimed_snapshot_revision = claim
                .get("snapshot_revision")
                .and_then(serde_json::Value::as_i64);
            if claim.get("claim_token").and_then(serde_json::Value::as_str) != Some(claim_token)
                || claim.get("status").and_then(serde_json::Value::as_str) != Some("running")
            {
                return Ok(None);
            }
            let old_claim = claim.clone();
            let claim_revision = claim
                .get("revision")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(1);
            let next_claim_revision = super::connector_backend::next_revision(claim_revision)
                .map_err(super::connector_backend::sql_error)?;
            let old_snapshot = snapshot.clone();
            let snapshot_already_advanced = revision == next_revision
                && claimed_snapshot_revision == Some(expected_revision)
                && snapshot
                    .get("payload_json")
                    .and_then(serde_json::Value::as_str)
                    == Some(payload_json)
                && snapshot
                    .get("updated_at")
                    .and_then(serde_json::Value::as_f64)
                    == Some(updated_at);
            let snapshot_written = if snapshot_already_advanced {
                // Recover a crash after the snapshot CAS but before the claim CAS.
                // The same running claim token proves this transition is still ours.
                false
            } else {
                if revision != expected_revision
                    || claimed_snapshot_revision != Some(expected_revision)
                {
                    return Ok(None);
                }
                snapshot["payload_json"] = serde_json::json!(payload_json);
                snapshot["updated_at"] = serde_json::json!(updated_at);
                snapshot["revision"] = serde_json::json!(next_revision);
                let updated_snapshot = snapshot.clone();
                match connector.put_if(
                    "snapshots",
                    snapshot_id,
                    snapshot,
                    Some(expected_revision as u64),
                ) {
                    Ok(true) => true,
                    Ok(false) => return Ok(None),
                    Err(write_error) => match connector.get("snapshots", snapshot_id) {
                        Ok(Some(current)) if current == updated_snapshot => true,
                        Ok(Some(current)) if current == old_snapshot => {
                            return Err(super::connector_backend::sql_error(write_error));
                        }
                        Ok(current) => {
                            return Err(super::connector_backend::sql_error(format!(
                                "{write_error}; snapshot update outcome is indeterminate (observed {current:?})"
                            )));
                        }
                        Err(read_error) => {
                            return Err(super::connector_backend::sql_error(format!(
                                "{write_error}; unable to verify snapshot update: {read_error}"
                            )));
                        }
                    },
                }
            };
            claim["snapshot_revision"] = serde_json::json!(next_revision);
            claim["updated_at"] = serde_json::json!(updated_at);
            claim["revision"] = serde_json::json!(next_claim_revision);
            let updated_claim = claim.clone();
            match connector.put_if(
                "approval_resume_claims",
                snapshot_id,
                claim,
                Some(claim_revision),
            ) {
                Ok(true) => {}
                Ok(false) => match connector.get("approval_resume_claims", snapshot_id) {
                    Ok(Some(current)) if current == updated_claim => {
                        return Ok(Some(next_revision))
                    }
                    Ok(Some(current)) if current == old_claim => {
                        if snapshot_written {
                            rollback_snapshot(
                                connector.as_ref(),
                                snapshot_id,
                                old_snapshot,
                                next_revision,
                            )
                            .map_err(super::connector_backend::sql_error)?;
                        }
                        return Ok(None);
                    }
                    Ok(current) => {
                        return Err(super::connector_backend::sql_error(format!(
                            "approval claim changed during snapshot update (observed {current:?})"
                        )));
                    }
                    Err(read_error) => {
                        return Err(super::connector_backend::sql_error(format!(
                            "approval claim CAS failed; unable to verify state: {read_error}"
                        )));
                    }
                },
                Err(write_error) => match connector.get("approval_resume_claims", snapshot_id) {
                    Ok(Some(current)) if current == updated_claim => {}
                    Ok(Some(current)) if current == old_claim => {
                        if snapshot_written {
                            rollback_snapshot(
                                connector.as_ref(),
                                snapshot_id,
                                old_snapshot,
                                next_revision,
                            )
                            .map_err(|rollback_error| {
                                super::connector_backend::sql_error(format!(
                                    "{write_error}; approval claim was unchanged but snapshot rollback failed: {rollback_error}"
                                ))
                            })?;
                        }
                        return Err(super::connector_backend::sql_error(write_error));
                    }
                    Ok(current) => {
                        return Err(super::connector_backend::sql_error(format!(
                            "{write_error}; approval claim update outcome is indeterminate (observed {current:?})"
                        )));
                    }
                    Err(read_error) => {
                        return Err(super::connector_backend::sql_error(format!(
                            "{write_error}; unable to verify approval claim update: {read_error}"
                        )));
                    }
                },
            }
            return Ok(Some(next_revision));
        }
        let mut conn = self
            .sqlite_connection()
            .expect("connector path handled before SQLite access")
            .lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE snapshots SET payload_json = ?1, updated_at = ?2, revision = revision + 1 WHERE snapshot_id = ?3 AND revision = ?4 AND EXISTS (SELECT 1 FROM approval_resume_claims WHERE snapshot_id = ?3 AND snapshot_revision = ?4 AND claim_token = ?5 AND status = 'running')",
            params![payload_json, updated_at, snapshot_id, expected_revision, claim_token],
        )?;
        if changed != 1 {
            return Ok(None);
        }
        let updated = tx.execute(
            "UPDATE approval_resume_claims SET snapshot_revision = ?1, updated_at = ?2 WHERE snapshot_id = ?3 AND claim_token = ?4 AND status = 'running'",
            params![next_revision, updated_at, snapshot_id, claim_token],
        )?;
        if updated != 1 {
            return Ok(None);
        }
        tx.commit()?;
        Ok(Some(next_revision))
    }

    /// The payloads of the stored snapshots that hold `text`.
    pub fn snapshots_holding(&self, text: &str) -> Result<Vec<String>, rusqlite::Error> {
        self.flush_before_tiered_read()?;
        if let Some(connector) = self.storage_connector() {
            let rows = connector
                .query("snapshots", &Default::default(), None, false, None)
                .map_err(super::connector_backend::sql_error)?;
            return Ok(rows
                .iter()
                .filter_map(|row| row.get("payload_json").and_then(serde_json::Value::as_str))
                .filter(|payload| payload.contains(text))
                .map(str::to_owned)
                .collect());
        }
        let conn = self
            .sqlite_connection()
            .expect("connector path handled before SQLite access")
            .lock();
        let mut held =
            conn.prepare("SELECT payload_json FROM snapshots WHERE instr(payload_json, ?1) > 0")?;
        let payloads = held.query_map(params![text], |row| row.get(0))?;
        payloads.collect()
    }

    pub fn get_snapshot(&self, snapshot_id: &str) -> Result<Option<String>, rusqlite::Error> {
        self.flush_before_tiered_read()?;
        if let Some(connector) = self.storage_connector() {
            return connector
                .get("snapshots", snapshot_id)
                .map_err(super::connector_backend::sql_error)?
                .map(|row| {
                    row.get("payload_json")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned)
                        .ok_or_else(|| {
                            super::connector_backend::sql_error(
                                "snapshot record is missing payload_json",
                            )
                        })
                })
                .transpose();
        }
        let conn = self
            .sqlite_connection()
            .expect("connector path handled before SQLite access")
            .lock();
        conn.query_row(
            "SELECT payload_json FROM snapshots WHERE snapshot_id = ?1 LIMIT 1",
            params![snapshot_id],
            |row| row.get(0),
        )
        .optional()
    }

    pub fn get_snapshot_with_revision(
        &self,
        snapshot_id: &str,
    ) -> Result<Option<(String, i64)>, rusqlite::Error> {
        self.flush_before_tiered_read()?;
        if let Some(connector) = self.storage_connector() {
            return connector
                .get("snapshots", snapshot_id)
                .map_err(super::connector_backend::sql_error)?
                .map(|row| {
                    let payload = row
                        .get("payload_json")
                        .and_then(serde_json::Value::as_str)
                        .ok_or_else(|| {
                            super::connector_backend::sql_error(
                                "snapshot record is missing payload_json",
                            )
                        })?
                        .to_string();
                    let revision = row
                        .get("revision")
                        .and_then(serde_json::Value::as_i64)
                        .ok_or_else(|| {
                            super::connector_backend::sql_error(
                                "snapshot record is missing revision",
                            )
                        })?;
                    Ok((payload, revision))
                })
                .transpose();
        }
        let conn = self
            .sqlite_connection()
            .expect("connector path handled before SQLite access")
            .lock();
        conn.query_row(
            "SELECT payload_json, revision FROM snapshots WHERE snapshot_id = ?1",
            params![snapshot_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
    }

    /// Claim a persisted approval snapshot exactly once. A reviewer's `approve`
    /// and a reconciliation's `retry_authorized` permit the claim; a `reject`
    /// does not. A claim is never silently expired: after a crash, explicit
    /// reconciliation is required.
    pub fn claim_approval_resume(
        &self,
        snapshot_id: &str,
        expected_revision: i64,
        claim_token: &str,
        updated_at: f64,
    ) -> Result<bool, rusqlite::Error> {
        self.flush()
            .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
        if let Some(connector) = self.storage_connector() {
            let Some(snapshot) = connector
                .get("snapshots", snapshot_id)
                .map_err(super::connector_backend::sql_error)?
            else {
                return Ok(false);
            };
            if snapshot.get("revision").and_then(serde_json::Value::as_i64)
                != Some(expected_revision)
            {
                return Ok(false);
            }
            let before = connector
                .get("approval_resume_claims", snapshot_id)
                .map_err(super::connector_backend::sql_error)?;
            let claim = match &before {
                None => {
                    serde_json::json!({"snapshot_id":snapshot_id,"snapshot_revision":expected_revision,"claim_token":claim_token,"status":"running","updated_at":updated_at,"revision":1})
                }
                Some(before)
                    if matches!(
                        before.get("status").and_then(serde_json::Value::as_str),
                        Some("retry_authorized" | "approve")
                    ) =>
                {
                    let claim_revision = before
                        .get("revision")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(1);
                    let next_claim_revision =
                        super::connector_backend::next_revision(claim_revision)
                            .map_err(super::connector_backend::sql_error)?;
                    let mut claim = before.clone();
                    claim["snapshot_revision"] = serde_json::json!(expected_revision);
                    claim["claim_token"] = serde_json::json!(claim_token);
                    claim["status"] = serde_json::json!("running");
                    claim["updated_at"] = serde_json::json!(updated_at);
                    claim["revision"] = serde_json::json!(next_claim_revision);
                    claim
                }
                Some(_) => return Ok(false),
            };
            return write_claim(
                connector.as_ref(),
                snapshot_id,
                expected_revision,
                claim,
                before,
            )
            .map_err(super::connector_backend::sql_error);
        }
        let mut conn = self
            .sqlite_connection()
            .expect("connector path handled before SQLite access")
            .lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM snapshots WHERE snapshot_id = ?1 AND revision = ?2)",
            params![snapshot_id, expected_revision],
            |row| row.get(0),
        )?;
        if !exists {
            return Ok(false);
        }
        let existing: Option<String> = tx
            .query_row(
                "SELECT status FROM approval_resume_claims WHERE snapshot_id = ?1",
                params![snapshot_id],
                |row| row.get(0),
            )
            .optional()?;
        let claimed = match existing.as_deref() {
            None => {
                tx.execute(
                    "INSERT OR IGNORE INTO approval_resume_claims (snapshot_id, snapshot_revision, claim_token, status, updated_at) VALUES (?1, ?2, ?3, 'running', ?4)",
                    params![snapshot_id, expected_revision, claim_token, updated_at],
                )? == 1
            }
            Some("retry_authorized" | "approve") => {
                tx.execute(
                    "UPDATE approval_resume_claims SET snapshot_revision = ?1, claim_token = ?2, status = 'running', updated_at = ?3 WHERE snapshot_id = ?4 AND status IN ('retry_authorized', 'approve')",
                    params![expected_revision, claim_token, updated_at, snapshot_id],
                )? == 1
            }
            Some(_) => false,
        };
        tx.commit()?;
        Ok(claimed)
    }

    /// Close a claim only when the caller still owns it. `completed` includes
    /// an approval pause created by the continuation; `uncertain` requires
    /// operator reconciliation before another attempt.
    pub fn finish_approval_resume(
        &self,
        snapshot_id: &str,
        claim_token: &str,
        status: &str,
        updated_at: f64,
    ) -> Result<bool, rusqlite::Error> {
        if let Some(connector) = self.storage_connector() {
            let Some(mut claim) = connector
                .get("approval_resume_claims", snapshot_id)
                .map_err(super::connector_backend::sql_error)?
            else {
                return Ok(false);
            };
            if claim.get("claim_token").and_then(serde_json::Value::as_str) != Some(claim_token)
                || claim.get("status").and_then(serde_json::Value::as_str) != Some("running")
            {
                return Ok(false);
            }
            let revision = claim
                .get("revision")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(1);
            let next_revision = super::connector_backend::next_revision(revision)
                .map_err(super::connector_backend::sql_error)?;
            claim["status"] = serde_json::json!(status);
            claim["updated_at"] = serde_json::json!(updated_at);
            claim["revision"] = serde_json::json!(next_revision);
            return connector
                .put_if("approval_resume_claims", snapshot_id, claim, Some(revision))
                .map_err(super::connector_backend::sql_error);
        }
        let conn = self
            .sqlite_connection()
            .expect("connector path handled before SQLite access")
            .lock();
        let updated = conn.execute(
            "UPDATE approval_resume_claims SET status = ?1, updated_at = ?2 WHERE snapshot_id = ?3 AND claim_token = ?4 AND status = 'running'",
            params![status, updated_at, snapshot_id, claim_token],
        )?;
        Ok(updated == 1)
    }

    pub fn get_approval_resume_claim(
        &self,
        snapshot_id: &str,
    ) -> Result<Option<(String, f64)>, rusqlite::Error> {
        if let Some(connector) = self.storage_connector() {
            return connector
                .get("approval_resume_claims", snapshot_id)
                .map_err(super::connector_backend::sql_error)?
                .map(|row| {
                    let status = row
                        .get("status")
                        .and_then(serde_json::Value::as_str)
                        .ok_or_else(|| {
                            super::connector_backend::sql_error("approval claim is missing status")
                        })?
                        .to_string();
                    let updated = row
                        .get("updated_at")
                        .and_then(serde_json::Value::as_f64)
                        .ok_or_else(|| {
                            super::connector_backend::sql_error(
                                "approval claim is missing updated_at",
                            )
                        })?;
                    Ok((status, updated))
                })
                .transpose();
        }
        let conn = self
            .sqlite_connection()
            .expect("connector path handled before SQLite access")
            .lock();
        conn.query_row(
            "SELECT status, updated_at FROM approval_resume_claims WHERE snapshot_id = ?1",
            params![snapshot_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
    }

    /// Resolve an interrupted claim after the caller has stopped the old
    /// executor and reconciled any external effects. `retry` grants exactly
    /// one later claimant permission to resume; `completed` permanently
    /// consumes the approval snapshot.
    pub fn reconcile_approval_resume(
        &self,
        snapshot_id: &str,
        resolution: &str,
        process_stopped: bool,
        safe_to_retry: bool,
        updated_at: f64,
    ) -> Result<bool, rusqlite::Error> {
        if !process_stopped || (resolution == "retry" && !safe_to_retry) {
            return Ok(false);
        }
        let status = match resolution {
            "retry" => "retry_authorized",
            "completed" => "completed",
            _ => return Ok(false),
        };
        if let Some(connector) = self.storage_connector() {
            let Some(mut claim) = connector
                .get("approval_resume_claims", snapshot_id)
                .map_err(super::connector_backend::sql_error)?
            else {
                return Ok(false);
            };
            if !matches!(
                claim.get("status").and_then(serde_json::Value::as_str),
                Some("running" | "uncertain")
            ) {
                return Ok(false);
            }
            let revision = claim
                .get("revision")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(1);
            let next_revision = super::connector_backend::next_revision(revision)
                .map_err(super::connector_backend::sql_error)?;
            claim["status"] = serde_json::json!(status);
            claim["updated_at"] = serde_json::json!(updated_at);
            claim["revision"] = serde_json::json!(next_revision);
            return connector
                .put_if("approval_resume_claims", snapshot_id, claim, Some(revision))
                .map_err(super::connector_backend::sql_error);
        }
        let conn = self
            .sqlite_connection()
            .expect("connector path handled before SQLite access")
            .lock();
        let updated = conn.execute(
            "UPDATE approval_resume_claims SET status = ?1, updated_at = ?2 WHERE snapshot_id = ?3 AND status IN ('running', 'uncertain')",
            params![status, updated_at, snapshot_id],
        )?;
        Ok(updated == 1)
    }

    /// Persist execution state and active data handles for an agent hibernating
    /// while waiting for an external async job or event.
    pub fn save_hibernated_state(
        &self,
        snapshot_id: &str,
        status: &str,
        execution_state: &serde_json::Value,
        data_handles: &[String],
        updated_at: f64,
    ) -> Result<(), rusqlite::Error> {
        let payload = serde_json::json!({
            "snapshot_id": snapshot_id,
            "status": status,
            "execution_state": execution_state,
            "data_handles": data_handles,
            "updated_at": updated_at,
        });
        self.save_snapshot(
            snapshot_id,
            &ish_data_plane::canonical_json::to_string(&payload),
            updated_at,
        )
    }

    /// Retrieve persisted hibernated execution state and active data handles.
    pub fn get_hibernated_state(
        &self,
        snapshot_id: &str,
    ) -> Result<Option<serde_json::Value>, rusqlite::Error> {
        match self.get_snapshot(snapshot_id)? {
            Some(raw) => serde_json::from_str(&raw).map(Some).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            }),
            None => Ok(None),
        }
    }
}

pub(super) fn ensure_snapshot_revision(conn: &Connection) -> Result<(), rusqlite::Error> {
    let has_revision = {
        let mut statement = conn.prepare("PRAGMA table_info(snapshots)")?;
        let columns = statement.query_map([], |row| row.get::<_, String>(1))?;
        columns
            .collect::<Result<Vec<_>, _>>()?
            .iter()
            .any(|c| c == "revision")
    };
    if !has_revision {
        conn.execute(
            "ALTER TABLE snapshots ADD COLUMN revision INTEGER NOT NULL DEFAULT 1",
            [],
        )?;
    }
    Ok(())
}

pub(super) fn ensure_approval_resume_claim_revision(
    conn: &Connection,
) -> Result<(), rusqlite::Error> {
    let has_revision = {
        let mut statement = conn.prepare("PRAGMA table_info(approval_resume_claims)")?;
        let columns = statement.query_map([], |row| row.get::<_, String>(1))?;
        columns
            .collect::<Result<Vec<_>, _>>()?
            .iter()
            .any(|column| column == "snapshot_revision")
    };
    if !has_revision {
        conn.execute(
            "ALTER TABLE approval_resume_claims ADD COLUMN snapshot_revision INTEGER NOT NULL DEFAULT 1",
            [],
        )?;
    }
    Ok(())
}
