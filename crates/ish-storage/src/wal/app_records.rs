//! Namespaced application records stored alongside the WAL.
//!
//! These records back optional durable state such as context entries and
//! long-term memory. They deliberately use the same SQLite or host connector
//! selected for the WAL, while keeping their semantics outside trace rows.

use super::{connector_backend, SqliteWalLogger};
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde_json::Value;
use std::collections::BTreeMap;

impl SqliteWalLogger {
    pub fn get_app_record(
        &self,
        collection: &str,
        key: &str,
    ) -> Result<Option<Value>, rusqlite::Error> {
        self.flush_before_tiered_read()?;
        if let Some(connector) = self.storage_connector() {
            return connector
                .get(collection, key)
                .map_err(connector_backend::sql_error);
        }
        let conn = self.sqlite_connection().expect("SQLite backend").lock();
        conn.query_row(
            "SELECT record_json FROM app_records WHERE collection = ?1 AND record_key = ?2",
            params![collection, key],
            |row| {
                let json: String = row.get(0)?;
                serde_json::from_str(&json).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        0,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })
            },
        )
        .optional()
    }

    pub fn put_app_record(
        &self,
        collection: &str,
        key: &str,
        record: &Value,
    ) -> Result<(), rusqlite::Error> {
        if let Some(connector) = self.storage_connector() {
            return connector
                .put(collection, key, record.clone())
                .map_err(connector_backend::sql_error);
        }
        let encoded = serde_json::to_string(record)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        let revision = record.get("revision").and_then(Value::as_u64).unwrap_or(1);
        let conn = self.sqlite_connection().expect("SQLite backend").lock();
        conn.execute(
            "INSERT INTO app_records(collection, record_key, record_json, record_revision) VALUES (?1, ?2, ?3, ?4) ON CONFLICT(collection, record_key) DO UPDATE SET record_json=excluded.record_json, record_revision=excluded.record_revision",
            params![collection, key, encoded, revision],
        )?;
        Ok(())
    }

    /// Atomically create a record (`expected_revision = None`) or advance the
    /// existing record only when its revision matches the expected value.
    pub fn put_app_record_if(
        &self,
        collection: &str,
        key: &str,
        record: &Value,
        expected_revision: Option<u64>,
    ) -> Result<bool, rusqlite::Error> {
        if let Some(connector) = self.storage_connector() {
            return connector
                .put_if(collection, key, record.clone(), expected_revision)
                .map_err(connector_backend::sql_error);
        }
        let encoded = serde_json::to_string(record)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        let revision = record.get("revision").and_then(Value::as_u64).unwrap_or(1);
        let mut conn = self.sqlite_connection().expect("SQLite backend").lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = match expected_revision {
            None => tx.execute(
                "INSERT OR IGNORE INTO app_records(collection, record_key, record_json, record_revision) VALUES (?1, ?2, ?3, ?4)",
                params![collection, key, encoded, revision],
            )?,
            Some(expected) => tx.execute(
                "UPDATE app_records SET record_json = ?4, record_revision = ?5 WHERE collection = ?1 AND record_key = ?2 AND record_revision = ?3",
                params![collection, key, expected, encoded, revision],
            )?,
        };
        tx.commit()?;
        Ok(changed == 1)
    }

    /// Delete a record only while its revision is the expected one; false when it has another one
    /// or is gone. A host connector has no conditional delete, so it is read first.
    pub fn delete_app_record_if(
        &self,
        collection: &str,
        key: &str,
        expected_revision: u64,
    ) -> Result<bool, rusqlite::Error> {
        if let Some(connector) = self.storage_connector() {
            let current = connector
                .get(collection, key)
                .map_err(connector_backend::sql_error)?;
            let revision = current
                .as_ref()
                .map(|record| record.get("revision").and_then(Value::as_u64).unwrap_or(1));
            if revision != Some(expected_revision) {
                return Ok(false);
            }
            return connector
                .delete(collection, key)
                .map_err(connector_backend::sql_error);
        }
        let conn = self.sqlite_connection().expect("SQLite backend").lock();
        Ok(conn.execute(
            "DELETE FROM app_records WHERE collection = ?1 AND record_key = ?2 AND record_revision = ?3",
            params![collection, key, expected_revision],
        )? > 0)
    }

    pub fn query_app_records(
        &self,
        collection: &str,
        filters: &BTreeMap<String, Value>,
    ) -> Result<Vec<Value>, rusqlite::Error> {
        self.flush_before_tiered_read()?;
        if let Some(connector) = self.storage_connector() {
            return connector
                .query(collection, filters, None, false, None)
                .map_err(connector_backend::sql_error);
        }
        let conn = self.sqlite_connection().expect("SQLite backend").lock();
        let mut stmt = conn.prepare(
            "SELECT record_json FROM app_records WHERE collection = ?1 ORDER BY record_key",
        )?;
        let records = stmt.query_map(params![collection], |row| {
            let json: String = row.get(0)?;
            serde_json::from_str::<Value>(&json).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })
        })?;
        let mut result = Vec::new();
        for record in records {
            let record = record?;
            if filters
                .iter()
                .all(|(key, value)| record.get(key) == Some(value))
            {
                result.push(record);
            }
        }
        Ok(result)
    }

    pub fn delete_app_record(&self, collection: &str, key: &str) -> Result<bool, rusqlite::Error> {
        if let Some(connector) = self.storage_connector() {
            return connector
                .delete(collection, key)
                .map_err(connector_backend::sql_error);
        }
        let conn = self.sqlite_connection().expect("SQLite backend").lock();
        Ok(conn.execute(
            "DELETE FROM app_records WHERE collection = ?1 AND record_key = ?2",
            params![collection, key],
        )? > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{InMemoryStorageConnector, OverflowPolicy, WalMode};
    use std::sync::Arc;

    fn check_backend(logger: &SqliteWalLogger) {
        let record = serde_json::json!({"namespace":"user-1","revision":1,"entry":{"key":"theme","value":"dark"}});
        assert!(logger
            .put_app_record_if("memory_entries", "u1:theme", &record, None)
            .unwrap());
        assert!(!logger
            .put_app_record_if("memory_entries", "u1:theme", &record, None)
            .unwrap());
        let mut filters = BTreeMap::new();
        filters.insert("namespace".to_string(), serde_json::json!("user-1"));
        assert_eq!(
            logger
                .query_app_records("memory_entries", &filters)
                .unwrap(),
            vec![record.clone()]
        );
        // A filter names a top-level member, dot and all: never a member of a member.
        let dotted = serde_json::json!({"a.b": 1});
        let nested = serde_json::json!({"a": {"b": 1}});
        assert!(logger
            .put_app_record_if("dots", "dotted", &dotted, None)
            .unwrap());
        assert!(logger
            .put_app_record_if("dots", "nested", &nested, None)
            .unwrap());
        let by_name = BTreeMap::from([("a.b".to_string(), serde_json::json!(1))]);
        assert_eq!(
            logger.query_app_records("dots", &by_name).unwrap(),
            vec![dotted]
        );
        let next = serde_json::json!({"namespace":"user-1","revision":2,"entry":{"key":"theme","value":"light"}});
        assert!(!logger
            .put_app_record_if("memory_entries", "u1:theme", &next, Some(0))
            .unwrap());
        assert!(logger
            .put_app_record_if("memory_entries", "u1:theme", &next, Some(1))
            .unwrap());
        assert_eq!(
            logger.get_app_record("memory_entries", "u1:theme").unwrap(),
            Some(next)
        );
        assert!(logger
            .delete_app_record("memory_entries", "u1:theme")
            .unwrap());
    }

    #[test]
    fn application_records_support_sqlite_and_connector_backends() {
        check_backend(&SqliteWalLogger::in_memory().unwrap());
        check_backend(&SqliteWalLogger::from_connector(
            Arc::new(InMemoryStorageConnector::new()),
            WalMode::Memory,
            32,
            OverflowPolicy::Reject,
        ));
    }
}
