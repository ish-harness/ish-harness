//! A rule as it is stored, listed and offered ([`events::Rule`]).

use super::{Effect, Rule, RuleSource, Subject};
use ish_caps::command_rule::CommandRule;
use ish_data_plane::events::{self, RuleEffect, RuleKind, RuleScope};
use std::path::{Path, PathBuf};

impl From<Effect> for RuleEffect {
    fn from(effect: Effect) -> Self {
        match effect {
            Effect::Allow => Self::Allow,
            Effect::Ask => Self::Ask,
            Effect::Reject => Self::Reject,
        }
    }
}

impl Rule {
    pub fn to_wire(&self, created_at: String) -> events::Rule {
        let mut rule = events::Rule {
            rule_id: self.id(),
            effect: self.effect.into(),
            scope: match self.source {
                RuleSource::User => RuleScope::UserFile,
                RuleSource::Project(_) => RuleScope::ProjectFile,
                RuleSource::Session => RuleScope::Session,
                RuleSource::Folder(_) => RuleScope::Project,
            },
            kind: RuleKind::Tool,
            words: None,
            command: None,
            folder: None,
            tool: None,
            server: None,
            cwd: None,
            unconfined: self.unconfined,
            text: self.describe(),
            created_at,
        };
        let text = |path: &Path| path.to_string_lossy().into_owned();
        match &self.subject {
            Subject::Command(command) => {
                rule.kind = match command.words() {
                    Some(_) => RuleKind::CommandPrefix,
                    None => RuleKind::CommandExact,
                };
                rule.words = command.words().map(<[String]>::to_vec);
                rule.command = command.command().map(str::to_string);
                rule.cwd = command.folder().map(text);
            }
            Subject::Edit { folder, path } => {
                rule.kind = RuleKind::Edit;
                let base = folder.as_deref().or(self.source.folder());
                rule.folder = Some(match base {
                    Some(base) if path == "." => text(base),
                    Some(base) => text(&base.join(path)),
                    None => path.clone(),
                });
            }
            Subject::Tool(name) => rule.tool = Some(name.clone()),
            Subject::AppTool(name) => {
                rule.kind = RuleKind::AppTool;
                rule.tool = Some(name.clone());
            }
            Subject::Server {
                server,
                tool,
                identity,
            } => {
                rule.kind = RuleKind::McpTool;
                rule.server = Some(identity.as_ref().unwrap_or(server).clone());
                rule.tool.clone_from(tool);
            }
        }
        rule
    }

    /// A rule that an answer added, as it was stored. `Err`: this build does not understand it.
    pub fn from_wire(stored: &events::Rule, source: RuleSource) -> Result<Self, String> {
        let lacks = |member: &str| format!("the stored rule '{}' lacks {member}", stored.rule_id);
        let subject = match stored.kind {
            RuleKind::CommandPrefix | RuleKind::CommandExact => {
                let folder = stored.cwd.as_ref().map(PathBuf::from);
                Subject::Command(match (stored.kind, &stored.words, &stored.command) {
                    (RuleKind::CommandPrefix, Some(words), _) => {
                        CommandRule::prefix(words.clone(), folder)?
                    }
                    (RuleKind::CommandExact, _, Some(command)) => {
                        CommandRule::exact(command.clone(), folder)?
                    }
                    _ => return Err(lacks("its command")),
                })
            }
            RuleKind::Edit => Subject::Edit {
                folder: Some(
                    stored
                        .folder
                        .as_ref()
                        .ok_or_else(|| lacks("folder"))?
                        .into(),
                ),
                path: ".".into(),
            },
            RuleKind::Tool => Subject::Tool(stored.tool.clone().ok_or_else(|| lacks("tool"))?),
            RuleKind::AppTool => {
                Subject::AppTool(stored.tool.clone().ok_or_else(|| lacks("tool"))?)
            }
            RuleKind::McpTool => {
                let server = stored.server.clone().ok_or_else(|| lacks("server"))?;
                let (name, _) = server
                    .rsplit_once('#')
                    .ok_or_else(|| lacks("the server's hash"))?;
                Subject::Server {
                    server: name.to_string(),
                    tool: stored.tool.clone(),
                    identity: Some(server),
                }
            }
        };
        Ok(Self {
            effect: match stored.effect {
                RuleEffect::Allow => Effect::Allow,
                RuleEffect::Ask => Effect::Ask,
                RuleEffect::Reject => Effect::Reject,
            },
            subject,
            source,
            unconfined: stored.unconfined,
            stored_id: Some(stored.rule_id.clone()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A rule comes back from the store with its id and the same meaning.
    #[test]
    #[cfg(unix)]
    fn an_answers_rule_survives_the_store() {
        let hash = "a".repeat(32);
        for value in [
            json!({"kind": "command_prefix", "words": ["cargo", "test"], "effect": "allow"}),
            json!({"kind": "command_prefix", "words": ["mytool"], "folder": "/w", "unconfined": true, "effect": "allow"}),
            json!({"kind": "command_exact", "command": "make a", "folder": "/w", "effect": "reject"}),
            json!({"kind": "edit", "path": ".", "folder": "/w/src", "effect": "allow"}),
            json!({"kind": "tool", "tool": "fetch_page", "effect": "reject"}),
            json!({"kind": "app_tool", "tool": "bash", "effect": "allow"}),
            json!({"kind": "server", "server": "do#cs", "tool": "search", "identity": format!("do#cs#{hash}"), "effect": "allow"}),
        ] {
            let rule = Rule::from_json(&value, RuleSource::Session).unwrap();
            let stored = serde_json::to_string(&rule.to_wire("t".into())).unwrap();
            let stored: events::Rule = serde_json::from_str(&stored).unwrap();
            let read = Rule::from_wire(&stored, RuleSource::Session).unwrap();
            assert_eq!(read.id(), rule.id());
            assert_eq!(read.to_json(), value);
            assert_eq!(read.describe(), stored.text);
            // The id it was kept under, whatever this build would give the same rule.
            let older = events::Rule {
                rule_id: "kept-before".into(),
                ..stored
            };
            let read = Rule::from_wire(&older, RuleSource::Session).unwrap();
            assert_eq!(read.id(), "kept-before");
        }
    }

    #[test]
    fn a_stored_rule_that_is_not_understood_is_an_error() {
        let whole = Rule::from_json(
            &json!({"kind": "tool", "tool": "x", "effect": "reject"}),
            RuleSource::Session,
        );
        let whole = whole.unwrap().to_wire("t".into());
        for kind in RuleKind::ALL {
            let bare = events::Rule {
                kind: *kind,
                tool: None,
                ..whole.clone()
            };
            assert!(
                Rule::from_wire(&bare, RuleSource::Session).is_err(),
                "{kind:?}"
            );
        }
    }
}
