//! What the user said about a project, for every session: whether its settings file is trusted, with which content, and
//! the rules kept for it. `project_key` names the project ([`crate::session::trust`]).

use super::{SessionStore, StoreError};
use ish_data_plane::events::{Rule, TrustDecision};
use rusqlite::{params, Connection, OptionalExtension};

/// The most answers kept for one project; an older one is asked again.
pub(crate) const MAX_ANSWERS: i64 = 100;

/// A change of what is kept for a project. The session it is made in stores it in one transaction with the event that
/// says so.
pub(crate) enum FolderWrite {
    /// An earlier answer about the same content is replaced; those about other content stay.
    Trust {
        project: String,
        content: String,
        decision: TrustDecision,
    },
    /// Every answer about the project is taken back.
    ForgetTrust {
        project: String,
    },
    /// Rules that are not kept yet, with their rows; at most `most` in all.
    AddRules {
        project: String,
        rows: Vec<(String, String)>,
        most: usize,
    },
    RemoveRule {
        project: String,
        rule_id: String,
    },
}

impl FolderWrite {
    /// `Ok(false)`: what is kept is not what the change was made for (a rule is there, or gone, or there is no room);
    /// the transaction is not to be committed.
    pub(super) fn put(&self, conn: &Connection) -> rusqlite::Result<bool> {
        let now = SessionStore::now_ms();
        match self {
            Self::Trust {
                project,
                content,
                decision,
            } => {
                let stored = conn.execute(
                    "INSERT OR REPLACE INTO ui_trusted_folders(project_key, content_hash, decision, decided_ms)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![project, content, decision.as_str(), now],
                )?;
                conn.execute(
                    "DELETE FROM ui_trusted_folders WHERE project_key=?1 AND content_hash<>?2
                     AND content_hash NOT IN (
                         SELECT content_hash FROM ui_trusted_folders
                         WHERE project_key=?1 AND content_hash<>?2
                         ORDER BY decided_ms DESC LIMIT ?3)",
                    params![project, content, MAX_ANSWERS - 1],
                )?;
                Ok(stored > 0)
            }
            Self::ForgetTrust { project } => {
                conn.execute(
                    "DELETE FROM ui_trusted_folders WHERE project_key=?1",
                    [project],
                )?;
                Ok(true)
            }
            Self::AddRules {
                project,
                rows,
                most,
            } => {
                for (id, json) in rows {
                    let new = conn.execute(
                        "INSERT OR IGNORE INTO ui_project_rules(project_key, rule_id, rule_json, created_ms)
                         VALUES (?1, ?2, ?3, ?4)",
                        params![project, id, json, now],
                    )?;
                    if new == 0 {
                        return Ok(false);
                    }
                }
                let kept: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM ui_project_rules WHERE project_key=?1",
                    [project],
                    |row| row.get(0),
                )?;
                Ok(usize::try_from(kept).is_ok_and(|kept| kept <= *most))
            }
            Self::RemoveRule { project, rule_id } => {
                let gone = conn.execute(
                    "DELETE FROM ui_project_rules WHERE project_key=?1 AND rule_id=?2",
                    [project, rule_id],
                )?;
                Ok(gone > 0)
            }
        }
    }
}

impl SessionStore {
    /// The rules kept for a project, the oldest first. One that cannot be read is an error: it may be a rule that
    /// rejects.
    pub(crate) fn project_rules(&self, project: &str) -> Result<Vec<Rule>, StoreError> {
        let rows: Vec<String> = self
            .connection()
            .prepare_cached(
                "SELECT rule_json FROM ui_project_rules WHERE project_key=?1
                 ORDER BY created_ms, rule_id",
            )?
            .query_map([project], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let rules = rows.iter().map(|row| serde_json::from_str(row));
        Ok(rules.collect::<Result<_, _>>()?)
    }

    /// What the user said about a project with this content. A word this build does not know is no answer.
    pub(crate) fn trust_decision(
        &self,
        project: &str,
        content: &str,
    ) -> Result<Option<TrustDecision>, StoreError> {
        let word: Option<String> = self
            .connection()
            .query_row(
                "SELECT decision FROM ui_trusted_folders WHERE project_key=?1 AND content_hash=?2",
                [project, content],
                |row| row.get(0),
            )
            .optional()?;
        Ok(word.as_deref().and_then(TrustDecision::parse))
    }

    /// Writes it on its own: an answer given outside a session has no event.
    pub(crate) fn write_folder(&self, write: &FolderWrite) -> Result<bool, StoreError> {
        Ok(self.retry_busy(&|| None, |conn| {
            let tx = super::immediate(conn)?;
            let done = write.put(&tx)?;
            if done {
                tx.commit()?;
            }
            Ok(done)
        })?)
    }
}
