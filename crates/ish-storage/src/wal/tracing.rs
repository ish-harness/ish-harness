use super::{
    DurabilityError, LogOperation, SessionMessageRow, SpanRow, SpanWithParentRow, SqliteWalLogger,
    TraceRow, WalMode, MAX_LIST_LIMIT,
};
use ish_data_plane::types::MessagePart;
use rusqlite::{params, Connection};

/// The stored form of a message's parts: their JSON array.
pub(super) fn parts_json(parts: &[MessagePart]) -> Result<String, rusqlite::Error> {
    serde_json::to_string(parts)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(error.into()))
}

/// Migrate a session-message table written by 0.2.0, which kept only the text of a message in `content`:
/// each row's text becomes one text part in `content_json` (no part when it had none), and the rows are
/// numbered in the order they load in. The table is rebuilt with one column more than 0.2.0's, whose insert
/// names no columns: a 0.2.0 process still using the store gets an error instead of writing its values into
/// the wrong columns.
pub(super) fn ensure_session_message_parts(conn: &Connection) -> Result<(), rusqlite::Error> {
    let old: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('session_messages') WHERE name = 'content')",
        [],
        |row| row.get(0),
    )?;
    if old {
        conn.execute_batch("ALTER TABLE session_messages RENAME TO session_messages_0_2_0")?;
        conn.execute_batch(super::INIT_SCHEMA)?;
        conn.execute_batch(
            "INSERT INTO session_messages (session_id, role, content_json, tool_calls_json, tool_call_id, name, created_at)
                 SELECT session_id, role,
                        CASE WHEN content IS NULL THEN '[]' ELSE json_array(json_object('type', 'text', 'text', content)) END,
                        tool_calls_json, tool_call_id, name, created_at
                 FROM session_messages_0_2_0 ORDER BY created_at, rowid;
             DROP TABLE session_messages_0_2_0;",
        )?;
        // Up to here the rows are those of 0.2.0; what is added later is this release's. The
        // session store imports the former only.
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS ish_messages_0_2_0(last INTEGER NOT NULL);
             DELETE FROM ish_messages_0_2_0;
             INSERT INTO ish_messages_0_2_0 SELECT COALESCE(MAX(message_id), 0) FROM session_messages;",
        )?;
    }
    Ok(())
}

fn normalize_trace_statuses(mut traces: Vec<TraceRow>) -> Vec<TraceRow> {
    for trace in &mut traces {
        trace.2 = if trace.2.is_empty() {
            "completed".to_string()
        } else {
            trace.2.to_ascii_lowercase()
        };
    }
    traces
}

impl SqliteWalLogger {
    pub fn start_trace(
        &self,
        trace_id: &str,
        agent_name: &str,
        input_prompt: &str,
        start_time: f64,
    ) -> Result<(), rusqlite::Error> {
        let op = LogOperation::StartTrace {
            trace_id: trace_id.to_string(),
            agent_name: agent_name.to_string(),
            // what has the form of a secret is in no store, whoever writes
            input_prompt: ish_data_plane::redact::Redactor::default().mask(input_prompt),
            start_time,
        };
        self.push_op(op).map(|_| ()).map_err(|e| match e {
            DurabilityError::Sqlite(err) => err,
            other => rusqlite::Error::ToSqlConversionFailure(Box::new(other)),
        })
    }

    pub fn finish_trace(
        &self,
        trace_id: &str,
        end_time: f64,
        status: &str,
    ) -> Result<(), rusqlite::Error> {
        let op = LogOperation::FinishTrace {
            trace_id: trace_id.to_string(),
            end_time,
            status: status.to_string(),
        };
        self.push_op(op).map(|_| ()).map_err(|e| match e {
            DurabilityError::Sqlite(err) => err,
            other => rusqlite::Error::ToSqlConversionFailure(Box::new(other)),
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn save_session_message(
        &self,
        session_id: &str,
        role: &str,
        content: &[MessagePart],
        tool_calls_json: Option<&str>,
        tool_call_id: Option<&str>,
        name: Option<&str>,
        created_at: f64,
    ) -> Result<(), rusqlite::Error> {
        let op = LogOperation::SaveSessionMessage {
            session_id: session_id.to_string(),
            role: role.to_string(),
            content: content.to_vec(),
            tool_calls_json: tool_calls_json.map(|s| s.to_string()),
            tool_call_id: tool_call_id.map(|s| s.to_string()),
            name: name.map(|s| s.to_string()),
            created_at,
        };
        self.push_op(op).map(|_| ()).map_err(|e| match e {
            DurabilityError::Sqlite(err) => err,
            other => rusqlite::Error::ToSqlConversionFailure(Box::new(other)),
        })
    }

    pub fn get_session_messages(
        &self,
        session_id: &str,
    ) -> Result<Vec<SessionMessageRow>, rusqlite::Error> {
        if self.wal_mode == WalMode::Tiered {
            self.flush().map_err(|error| match error {
                DurabilityError::Sqlite(error) => error,
                other => rusqlite::Error::ToSqlConversionFailure(Box::new(other)),
            })?;
        }
        if let Some(connector) = self.storage_connector() {
            super::connector_backend::materialize_session_checkpoint_messages(
                connector.as_ref(),
                session_id,
            )
            .map_err(super::connector_backend::sql_error)?;
            return super::connector_backend::session_messages(connector.as_ref(), session_id)
                .map_err(super::connector_backend::sql_error);
        }
        let conn = self
            .sqlite_connection()
            .expect("connector path handled before SQLite access")
            .lock();
        let mut stmt = conn.prepare(
            "SELECT role, content_json, tool_calls_json, tool_call_id, name FROM session_messages WHERE session_id = ?1 ORDER BY message_id",
        )?;
        let rows = stmt.query_map(params![session_id], |r| {
            let parts: String = r.get(1)?;
            let parts = serde_json::from_str(&parts).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    1,
                    rusqlite::types::Type::Text,
                    error.into(),
                )
            })?;
            Ok((r.get(0)?, parts, r.get(2)?, r.get(3)?, r.get(4)?))
        })?;
        rows.collect()
    }

    pub fn list_traces(&self, limit: usize) -> Result<Vec<TraceRow>, rusqlite::Error> {
        let limit = limit.min(super::MAX_LIST_LIMIT);
        self.flush_before_tiered_read()?;
        if let Some(connector) = self.storage_connector() {
            let traces = super::connector_backend::list_traces(connector.as_ref(), limit)
                .map_err(super::connector_backend::sql_error)?;
            return Ok(normalize_trace_statuses(traces));
        }
        let conn = self
            .sqlite_connection()
            .expect("connector path handled before SQLite access")
            .lock();
        let mut stmt = conn.prepare(
            "SELECT trace_id, agent_name, COALESCE(status, 'completed'), input_prompt, start_time, end_time FROM traces ORDER BY rowid ASC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<f64>>(4)?,
                r.get::<_, Option<f64>>(5)?,
            ))
        })?;
        let traces = rows.collect::<Result<Vec<TraceRow>, rusqlite::Error>>()?;
        Ok(normalize_trace_statuses(traces))
    }

    pub fn log_span(
        &self,
        span_id: &str,
        trace_id: &str,
        name: &str,
        entity_type: &str,
        output_json: Option<&str>,
        duration_ms: f64,
    ) -> Result<(), rusqlite::Error> {
        self.log_span_with_parent(
            span_id,
            trace_id,
            name,
            entity_type,
            None,
            output_json,
            duration_ms,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn log_span_with_parent(
        &self,
        span_id: &str,
        trace_id: &str,
        name: &str,
        entity_type: &str,
        parent_id: Option<&str>,
        output_json: Option<&str>,
        duration_ms: f64,
    ) -> Result<(), rusqlite::Error> {
        let op = LogOperation::LogSpan {
            span_id: span_id.to_string(),
            trace_id: trace_id.to_string(),
            name: name.to_string(),
            entity_type: entity_type.to_string(),
            parent_id: parent_id.map(str::to_string),
            output_json: output_json.map(|s| s.to_string()),
            duration_ms,
        };
        self.push_op(op).map(|_| ()).map_err(|e| match e {
            DurabilityError::Sqlite(err) => err,
            other => rusqlite::Error::ToSqlConversionFailure(Box::new(other)),
        })
    }

    pub fn list_spans(&self, trace_id: &str) -> Result<Vec<SpanRow>, rusqlite::Error> {
        self.flush_before_tiered_read()?;
        if let Some(connector) = self.storage_connector() {
            return super::connector_backend::list_spans(connector.as_ref(), trace_id)
                .map_err(super::connector_backend::sql_error);
        }
        let conn = self
            .sqlite_connection()
            .expect("connector path handled before SQLite access")
            .lock();
        let mut stmt = conn.prepare(
            "SELECT span_id, trace_id, name, entity_type, output_json, COALESCE(duration_ms, 0.0) FROM spans WHERE trace_id = ?1 ORDER BY rowid ASC",
        )?;
        let rows = stmt.query_map(params![trace_id], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })?;
        rows.collect()
    }

    pub fn list_spans_with_parents(
        &self,
        trace_id: &str,
    ) -> Result<Vec<SpanWithParentRow>, rusqlite::Error> {
        self.flush_before_tiered_read()?;
        if let Some(connector) = self.storage_connector() {
            return super::connector_backend::list_spans_with_parents(connector.as_ref(), trace_id)
                .map_err(super::connector_backend::sql_error);
        }
        let conn = self
            .sqlite_connection()
            .expect("connector path handled before SQLite access")
            .lock();
        let mut stmt = conn.prepare(
            "SELECT span_id, trace_id, parent_id, name, entity_type, output_json, COALESCE(duration_ms, 0.0) FROM spans WHERE trace_id = ?1 ORDER BY rowid ASC",
        )?;
        let rows = stmt.query_map(params![trace_id], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
            ))
        })?;
        rows.collect()
    }

    /// Return spans grouped by the same capped, ordered trace listing used by
    /// `list_traces`. Only the spans of those traces are read: SQLite in one query, a connector in one
    /// query for each trace.
    pub fn list_spans_by_trace(
        &self,
    ) -> Result<Vec<(String, Vec<SpanWithParentRow>)>, rusqlite::Error> {
        let trace_ids = self
            .list_traces(MAX_LIST_LIMIT)?
            .into_iter()
            .map(|trace| trace.0)
            .collect::<Vec<_>>();
        if let Some(connector) = self.storage_connector() {
            return super::connector_backend::list_spans_for_traces(connector.as_ref(), &trace_ids)
                .map_err(super::connector_backend::sql_error);
        }

        let mut grouped = trace_ids
            .into_iter()
            .map(|trace_id| (trace_id, Vec::new()))
            .collect::<Vec<_>>();
        if grouped.is_empty() {
            return Ok(grouped);
        }
        let indices = grouped
            .iter()
            .enumerate()
            .map(|(index, (trace_id, _))| (trace_id.clone(), index))
            .collect::<std::collections::HashMap<_, _>>();
        let conn = self
            .sqlite_connection()
            .expect("connector path handled before SQLite access")
            .lock();
        let mut stmt = conn.prepare(
            "SELECT span_id, trace_id, parent_id, name, entity_type, output_json, COALESCE(duration_ms, 0.0)
             FROM spans
             WHERE trace_id IN (SELECT trace_id FROM traces ORDER BY rowid ASC LIMIT ?1)
             ORDER BY (SELECT rowid FROM traces WHERE trace_id = spans.trace_id), spans.rowid ASC",
        )?;
        let rows = stmt.query_map([MAX_LIST_LIMIT as i64], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, f64>(6)?,
            ))
        })?;
        for row in rows {
            let span = row?;
            if let Some(&index) = indices.get(&span.1) {
                grouped[index].1.push(span);
            }
        }
        Ok(grouped)
    }
}
