//! What the user said about a project, for every session: whether its settings file is trusted, with which content, and
//! the rules kept for it. `project_key` names the project ([`crate::session::trust`]).

use super::{SessionStore, StoreError};
use ish_data_plane::events::{Rule, TrustDecision};
use rusqlite::{params, OptionalExtension};

/// The most answers kept for one project; an older one is asked again.
pub(crate) const MAX_ANSWERS: i64 = 100;

impl SessionStore {
    /// The rules kept for a project, the oldest first. One that cannot be read is an error: it may be a rule that
    /// rejects.
    pub(crate) fn project_rules(&self, project: &str) -> Result<Vec<Rule>, StoreError> {
        let rows: Vec<String> = self
            .conn
            .lock()
            .prepare_cached(
                "SELECT rule_json FROM ui_project_rules WHERE project_key=?1
                 ORDER BY created_ms, rule_id",
            )?
            .query_map([project], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let rules = rows.iter().map(|row| serde_json::from_str(row));
        Ok(rules.collect::<Result<_, _>>()?)
    }

    /// Keeps `rules` for a project, all or none; those that were not kept already. `None`: more than `most` would be.
    pub(crate) fn add_project_rules(
        &self,
        project: &str,
        rules: &[Rule],
        most: usize,
    ) -> Result<Option<Vec<Rule>>, StoreError> {
        let rows: Vec<(&Rule, String)> = rules
            .iter()
            .map(|rule| Ok((rule, serde_json::to_string(rule)?)))
            .collect::<Result<_, serde_json::Error>>()?;
        let now = Self::now_ms();
        Ok(self.retry_busy(&|| None, |conn| {
            let tx = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            let mut added = Vec::new();
            for (rule, json) in &rows {
                let changed = tx.execute(
                    "INSERT OR IGNORE INTO ui_project_rules(project_key, rule_id, rule_json, created_ms)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![project, rule.rule_id, json, now],
                )?;
                if changed > 0 {
                    added.push((*rule).clone());
                }
            }
            let kept: i64 = tx.query_row(
                "SELECT COUNT(*) FROM ui_project_rules WHERE project_key=?1",
                [project],
                |row| row.get(0),
            )?;
            if usize::try_from(kept).unwrap_or(usize::MAX) > most && !added.is_empty() {
                return Ok(None);
            }
            tx.commit()?;
            Ok(Some(added))
        })?)
    }

    /// Takes a rule of a project out; whether it was there.
    pub(crate) fn remove_project_rule(
        &self,
        project: &str,
        rule_id: &str,
    ) -> Result<bool, StoreError> {
        let changed = self.retry_busy(&|| None, |conn| {
            conn.execute(
                "DELETE FROM ui_project_rules WHERE project_key=?1 AND rule_id=?2",
                [project, rule_id],
            )
        })?;
        Ok(changed > 0)
    }

    /// What the user said about a project with this content. A word this build does not know is no answer.
    pub(crate) fn trust_decision(
        &self,
        project: &str,
        content: &str,
    ) -> Result<Option<TrustDecision>, StoreError> {
        let word: Option<String> = self
            .conn
            .lock()
            .query_row(
                "SELECT decision FROM ui_trusted_folders WHERE project_key=?1 AND content_hash=?2",
                [project, content],
                |row| row.get(0),
            )
            .optional()?;
        Ok(word.as_deref().and_then(TrustDecision::parse))
    }

    /// Records it. An earlier answer about the same content is replaced; those about other content stay.
    pub(crate) fn set_trust_decision(
        &self,
        project: &str,
        content: &str,
        decision: TrustDecision,
    ) -> Result<(), StoreError> {
        let now = Self::now_ms();
        self.retry_busy(&|| None, |conn| {
            let tx = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO ui_trusted_folders(project_key, content_hash, decision, decided_ms)
                 VALUES (?1, ?2, ?3, ?4)",
                params![project, content, decision.as_str(), now],
            )?;
            tx.execute(
                "DELETE FROM ui_trusted_folders WHERE project_key=?1 AND content_hash<>?2
                 AND content_hash NOT IN (
                     SELECT content_hash FROM ui_trusted_folders
                     WHERE project_key=?1 AND content_hash<>?2
                     ORDER BY decided_ms DESC LIMIT ?3)",
                params![project, content, MAX_ANSWERS - 1],
            )?;
            tx.commit()
        })?;
        Ok(())
    }
}
