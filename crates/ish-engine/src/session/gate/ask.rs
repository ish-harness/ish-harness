//! The rules' part in a gated call, and the question to the user with the change it is about and the answers that
//! keep a rule.

use super::decide::{decide, Answer, Decision, Policy, Reason, Refused, Scope, Situation};
use super::hooks::{GatedCall, Refusal};
use super::in_subagent;
use crate::session::delegate::{Delegation, HeldText};
use crate::session::in_force::InForce;
use crate::session::pause::{no_answer, Ask, PauseError, PauseRequest, Settled};
use crate::session::rules::{
    restricts_by_name, Call, Effect, Place, Rule, RuleSource, Target, ToolOwner,
};
use crate::session::store::SessionStore;
use crate::session::{pause, turn, Session, NOT_INTERACTIVE};
use ish_caps::change_preview::{ChangeKind, ChangePreview};
use ish_caps::command_rule::Match;
use ish_caps::os_sandbox::LocalSandbox;
use ish_data_plane::events::{
    self, kind, payload, rfc3339, tool_locations, DiffOmitted, Mode, PermissionAsk, PermissionDiff,
    PermissionOption, RefusedBy, RuleChange, RuleEffect, RulesChanged, ToolKind, UiError,
    UnconfinedAsk, Warning,
};
use serde_json::{json, Value};
use std::path::PathBuf;

/// The most rules kept for one session.
const MAX_SESSION_RULES: usize = 500;
const KEEP_TRIES: usize = 5;
const CANCELLED: &str = "The permission request was cancelled.";

/// A `write` or an `edit` that is asked about: the change as it is on the disk now.
struct Change {
    preview: ChangePreview,
    sandbox: LocalSandbox,
    path: String,
    /// The client that holds the file and the path it knows it by, when the change is of its text.
    held: Option<(Delegation, String)>,
}

impl Change {
    /// Whether what the change was made of is still there.
    async fn is_current(&self) -> bool {
        match &self.held {
            None => self.preview.is_current(&self.sandbox, &self.path),
            Some((client, path)) => match client.held_text(path).await {
                HeldText::Text(text) => {
                    self.preview.is_current_of(&self.sandbox, &self.path, &text)
                }
                // Only a change of a file that is nowhere holds without the client's text.
                HeldText::Failed => {
                    self.preview.kind == ChangeKind::Create
                        && self.preview.is_current(&self.sandbox, &self.path)
                }
                // Nothing says it changed: a user who allowed what was shown is not asked again without it.
                HeldText::NoAnswer => {
                    self.preview.kind != ChangeKind::Create
                        || self.preview.is_current(&self.sandbox, &self.path)
                }
            },
        }
    }
}

impl Session {
    /// The rules that hold now, in the order they are listed: the session's, those kept for the projects of its
    /// folders, and those of the settings files. `Err`: one that may restrict cannot be read.
    fn rules_now(&self, read: &InForce) -> Result<Vec<Rule>, String> {
        let mut rules = Vec::new();
        for kept in &self.state.lock().rules {
            match Rule::from_wire(kept, RuleSource::Session) {
                Ok(rule) => rules.push(rule),
                // It allowed something: without it that is asked about.
                Err(_) if kept.effect == RuleEffect::Allow => {}
                Err(why) => return Err(why),
            }
        }
        let store = self.folder_store();
        for folder in read.folders.iter().flat_map(|folders| folders.iter()) {
            rules.extend(store.rules(folder)?);
        }
        rules.extend(read.file_rules(&store));
        Ok(rules)
    }

    fn holds_secret(&self, value: &Value) -> bool {
        let mut masked = value.clone();
        // (As text a value has escapes, in which a known secret is not found.)
        turn::mask_value(&mut masked, &self.hider());
        masked != *value || self.redactor.finds(&value.to_string())
    }

    fn call_of(&self, call: &GatedCall<'_>) -> Call {
        let secret = self.holds_secret(call.arguments);
        Call::new(call.tool, call.declared, call.owner.clone(), secret)
            .taken_for(call.rule.read_only)
    }

    /// `Err`: the rules cannot be read, so nothing runs by them.
    fn decision(&self, call: &GatedCall<'_>, policy: &Policy) -> Result<Decision, String> {
        let read = self.in_force().map_err(|error| error.message)?;
        let rules = self.rules_now(&read)?;
        let interactive = call.can_ask && self.state.lock().options.interactive;
        let mode = self.mode();
        let judged = self.call_of(call);
        let Ok(folders) = &read.folders else {
            return Ok(without_folders(&judged, mode, interactive, policy, &rules));
        };
        let programs = read.effective.as_ref().map_or(&[][..], |e| &e.programs);
        let now = Situation {
            mode,
            interactive,
            policy,
            rules: &rules,
            place: Place {
                folders,
                shell: &read.shell,
                programs,
                path: &read.path,
            },
        };
        Ok(decide(&judged, &now))
    }

    /// What a rule rejects, and ish's own files, are refused before anybody is asked.
    pub(super) fn refused_by_rule(&self, call: &GatedCall<'_>) -> Result<(), Refusal> {
        match self.decision(call, &Policy::Pass).map_err(unreadable)? {
            Decision::Refuse {
                by: by @ (Refused::Rule(_) | Refused::Excluded),
                message,
            } => Err(refusal(call, by, message)),
            _ => Ok(()),
        }
    }

    /// Lets the call through, or asks the user for it when a rule, its tool or the session's mode requires it.
    pub(super) async fn ask_for(&self, call: &GatedCall<'_>) -> Result<(), Refusal> {
        let leaves = self.call_of(call).unconfined;
        if leaves && !self.state.lock().unconfined_allowed {
            return Err(Refusal::new(RefusedBy::Policy, NOT_OUTSIDE));
        }
        let policy = if call.rule.always_ask {
            Policy::Ask
        } else {
            Policy::Pass
        };
        loop {
            let answers = match self.decision(call, &policy).map_err(unreadable)? {
                Decision::Run { .. } => break,
                Decision::Refuse { by, message } => return Err(refusal(call, by, message)),
                Decision::Ask { answers, .. } => answers,
            };
            // A cancel withdraws the requests that are open, not one that would be opened after it.
            let cancel = self.turn_cancel().unwrap_or_default();
            let change = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(Refusal::new(RefusedBy::User, CANCELLED)),
                change = self.change_of(call) => change,
            };
            self.put(call, answers, change.as_ref()).await?;
            // Another program wrote the file while the user looked at the change: this is another change.
            let still = match &change {
                Some(change) => tokio::select! {
                    biased;
                    () = cancel.cancelled() => return Err(Refusal::new(RefusedBy::User, CANCELLED)),
                    still = change.is_current() => still,
                },
                None => true,
            };
            if still {
                break;
            }
        }
        // A rule or the user let it out: this one call.
        if leaves {
            self.let_command_out(call.id, call.declared);
        }
        Ok(())
    }

    /// The change a `write` or an `edit` of ish's would make.
    async fn change_of(&self, call: &GatedCall<'_>) -> Option<Change> {
        let judged = self.call_of(call);
        let Target::Change(path) = &judged.target else {
            return None;
        };
        let read = self.in_force().ok()?;
        let located = read.folders.as_ref().ok()?.locate(path).ok()?;
        let folder = located.folder.path().to_string_lossy().into_owned();
        let path = located.path.to_string_lossy().into_owned();
        let (tool, mut arguments) = (judged.tool.clone(), call.declared.clone());
        arguments["path"] = json!(path);
        // The change is of the text the tool will work on.
        let held = match call.client.and_then(|(client, tool)| {
            let held = client.held_path(tool, call.arguments)?;
            Some((client.clone(), held))
        }) {
            None => None,
            Some((client, at)) => {
                let text = match client.held_text(&at).await {
                    HeldText::Text(text) => Some(text),
                    HeldText::Failed => None,
                    HeldText::NoAnswer => return None,
                };
                Some(((client, at), text))
            }
        };
        let made = tokio::task::spawn_blocking(move || {
            let sandbox = LocalSandbox::new(&folder);
            // One that does not apply is the tool's to refuse, once it may run.
            let (preview, held) = match held {
                None => (sandbox.preview_change(&tool, &arguments), None),
                Some((held, Some(text))) => (
                    sandbox.preview_change_of(&tool, &arguments, Some(&text)),
                    Some(held),
                ),
                // The client has no text to give: the change can be shown of a file that is not on disk either.
                Some((held, None)) => {
                    let of_disk = sandbox.preview_change(&tool, &arguments);
                    let new = |made: &ChangePreview| made.kind == ChangeKind::Create;
                    (of_disk.map(|made| made.filter(new)), Some(held))
                }
            };
            Some(Change {
                preview: preview.ok()??,
                sandbox,
                path,
                held,
            })
        });
        made.await.ok()?
    }

    /// Puts the call to the user and keeps the rules of the answer. `Err`: it does not run.
    async fn put(
        &self,
        call: &GatedCall<'_>,
        answers: Vec<Answer>,
        change: Option<&Change>,
    ) -> Result<(), Refusal> {
        let GatedCall {
            id,
            tool,
            arguments: given,
            ..
        } = *call;
        // What the request may show: it is sent to clients and stored in the log.
        let shown = crate::subagents::CURRENT_CALL
            .try_with(|scope| scope.shown(given))
            .unwrap_or_else(|_| given.clone());
        let arguments = &shown;
        let tool_call_id = {
            let mut calls = self.in_flight.lock();
            let call = match calls.iter().position(|c| c.id == id) {
                Some(at) => calls.get_mut(at),
                None if in_subagent() => None,
                None => calls.iter_mut().find(|c| !c.gated && c.name == tool),
            };
            match call {
                Some(call) => {
                    call.gated = true;
                    call.id.clone()
                }
                // a subagent's call: its events carry the call's own id
                None => id.to_string(),
            }
        };
        let (kind_text, locations) = {
            let calls = self.in_flight.lock();
            let open = calls.iter().find(|c| c.id == tool_call_id);
            open.map(|c| (c.kind.as_str().to_string(), c.locations.clone()))
                .unwrap_or_else(|| {
                    let kind = ToolKind::of_tool(tool).as_str().to_string();
                    (kind, tool_locations(arguments))
                })
        };
        let offers = self.offers(answers);
        let (diff, diff_omitted) = change.map_or((None, None), diff_of);
        let hidden = self.holds_secret(&json!([given, diff]));
        // by name too: an open request is listed as it is here
        let mut shown = arguments.clone();
        turn::mask_value(&mut shown, &self.hider());
        let limit = self.answer_limit();
        let ask = Ask::Permission(Box::new(PermissionAsk {
            tool: tool.to_string(),
            kind: kind_text,
            title: turn::tool_title(tool, &shown, self.turn_cwd().as_deref()),
            arguments: shown,
            locations,
            options: offers.iter().map(|(option, _)| option.clone()).collect(),
            diff,
            diff_omitted,
            masked: hidden,
            // Whatever else it is asked about, the user is told that it runs outside.
            unconfined: self.call_of(call).unconfined.then(|| UnconfinedAsk {
                reason: arguments["reason"].as_str().unwrap_or("").to_string(),
            }),
        }));
        let refused = |message: String| Refusal::new(RefusedBy::User, message);
        let waiter = self.pauses.open(
            PauseRequest {
                tool_call_id: Some(tool_call_id),
                ..PauseRequest::here(ask)
            }
            .for_at_most(limit),
        );
        let how = match waiter {
            Ok(waiter) => waiter.wait(limit).await,
            Err(PauseError::Closed) => Settled::Closed,
            Err(error) => return Err(refused(format!("Permission denied: {error}."))),
        };
        let option = match how {
            Settled::Answered(pause::Answer::Permission { option_id }) => option_id,
            Settled::TimedOut => return Err(refused(no_answer(limit))),
            _ => return Err(refused(CANCELLED.into())),
        };
        if let Some((option, folder)) = offers.into_iter().find(|(o, _)| o.option_id == option) {
            self.keep(option.rules, folder);
        }
        match option.as_str() {
            PermissionOption::ALLOW_ONCE
            | PermissionOption::ALLOW_SESSION
            | PermissionOption::ALLOW_PROJECT => Ok(()),
            _ => Err(refused(format!(
                "Permission denied: the user rejected this '{tool}' call."
            ))),
        }
    }

    /// The answers as options; with each that keeps a rule for a project, the folder of the project.
    fn offers(&self, answers: Vec<Answer>) -> Vec<(PermissionOption, Option<PathBuf>)> {
        let store = self.folder_store();
        let for_projects = self.state.lock().trust_allowed;
        let now = rfc3339(SessionStore::now_ms());
        let offers = answers.into_iter().filter_map(|answer| {
            let (id, word) = match (answer.scope, answer.allow) {
                (Scope::Once, true) => (PermissionOption::ALLOW_ONCE, "allow_once"),
                (Scope::Once, false) => (PermissionOption::REJECT_ONCE, "reject_once"),
                (Scope::Session, true) => (PermissionOption::ALLOW_SESSION, "allow_always"),
                (Scope::Session, false) => (PermissionOption::REJECT_SESSION, "reject_always"),
                (Scope::Project, true) if for_projects => {
                    (PermissionOption::ALLOW_PROJECT, "allow_always")
                }
                // Where the client may not answer for a project; and no answer rejects for one.
                (Scope::Project, _) => return None,
            };
            let mut folder = None;
            let mut rules = Vec::new();
            for rule in &answer.rules {
                rules.push(match &rule.source {
                    RuleSource::Folder(path) => {
                        folder = Some(path.clone());
                        // One that cannot be kept is not offered.
                        let opened = ish_caps::workspace::Folder::open(path).ok()?;
                        store.as_kept(&opened, rule).ok()?
                    }
                    _ => rule.to_wire(now.clone()),
                });
            }
            let option = PermissionOption {
                option_id: id.into(),
                name: answer.name,
                kind: word.into(),
                rules,
            };
            Some((option, folder))
        });
        offers.collect()
    }

    /// Keeps the rules of an answer. The call it was about is answered whether or not they can be kept.
    fn keep(&self, rules: Vec<events::Rule>, folder: Option<PathBuf>) {
        if rules.is_empty() {
            return;
        }
        let added = |rule: &events::Rule| {
            let change = RulesChanged {
                change: RuleChange::Added,
                rule: rule.clone(),
            };
            (kind::RULES_CHANGED.to_string(), payload(&change))
        };
        let kept = match folder {
            None => self
                .commit::<_, UiError>(|state, events| {
                    for rule in rules {
                        if state
                            .rules
                            .iter()
                            .any(|known| known.rule_id == rule.rule_id)
                        {
                            continue;
                        }
                        if state.rules.len() >= MAX_SESSION_RULES {
                            return Err(UiError::invalid_request(format!(
                                "a session keeps at most {MAX_SESSION_RULES} rules"
                            )));
                        }
                        events.push(added(&rule));
                        state.rules.push(rule);
                    }
                    Ok(())
                })
                .map(drop)
                .map_err(|error| error.message),
            Some(path) => ish_caps::workspace::Folder::open(&path).and_then(|folder| {
                // Again when another session kept or removed one meanwhile.
                for _ in 0..KEEP_TRIES {
                    let (new, write) = self.folder_store().adding(&folder, &rules)?;
                    let events = new.iter().map(added).collect();
                    let done = new.is_empty() || {
                        let done = self.commit_folder(&write, events);
                        done.map_err(|error| error.message)?
                    };
                    if done {
                        return Ok(());
                    }
                }
                Err("the project's rules keep changing".into())
            }),
        };
        if let Err(why) = kept {
            let warning = Warning::new("rule_not_kept", format!("The rule was not kept: {why}"));
            self.emit(kind::WARNING, payload(&warning));
        }
    }
}

fn diff_of(change: &Change) -> (Option<PermissionDiff>, Option<DiffOmitted>) {
    let preview = &change.preview;
    match (&preview.texts, preview.binary) {
        (_, true) => (None, Some(DiffOmitted::Binary)),
        (None, false) => (None, Some(DiffOmitted::TooLarge)),
        (Some((old, new)), false) => (
            Some(PermissionDiff {
                path: preview.path.to_string_lossy().into_owned(),
                old_text: old.clone(),
                new_text: new.clone(),
            }),
            None,
        ),
    }
}

fn refusal(call: &GatedCall<'_>, by: Refused, message: String) -> Refusal {
    // Why somebody would have to be asked, where it is not the mode or the tool.
    let message = match &by {
        Refused::NobodyToAsk(_) if !call.can_ask => format!(
            "Permission denied: '{}' has to be asked about, and the turn that started this work has ended.",
            call.tool
        ),
        Refused::NobodyToAsk(Reason::Mode | Reason::Policy) => NOT_INTERACTIVE.to_string(),
        _ => message,
    };
    let rule_id = match &by {
        Refused::Rule(id) => Some(id.clone()),
        _ => None,
    };
    Refusal {
        rule_id,
        ..Refusal::new(by.word(), message)
    }
}

fn unreadable(why: String) -> Refusal {
    Refusal::new(
        RefusedBy::Policy,
        format!("Refused: the permission rules cannot be read: {why}"),
    )
}

const NOT_OUTSIDE: &str =
    "Refused: commands do not run outside the sandbox in this session. Run it without \
     `unconfined`.";

/// The decision where no path can be judged (the session works in no folder of its own, such as the root of the file
/// system): no rule allows anything. One that asks about or rejects a server or a tool by its name counts as it does
/// everywhere; where one asks about or rejects commands or files, each call that is not read-only is asked about.
fn without_folders(
    call: &Call,
    mode: Mode,
    interactive: bool,
    policy: &Policy,
    rules: &[Rule],
) -> Decision {
    let own_change = call.owner == ToolOwner::Ish && !call.read_only();
    let named = |effect: Effect| {
        let about = |rule: &&Rule| restricts_by_name(rule, call) == Some(Match::Yes);
        rules.iter().filter(move |r| r.effect == effect).find(about)
    };
    if let Some(rule) = named(Effect::Reject) {
        return Decision::Refuse {
            by: Refused::Rule(rule.id()),
            message: format!("Refused by a rule: {}.", rule.describe()),
        };
    }
    let restricted = rules
        .iter()
        .any(|rule| rule.effect != Effect::Allow && restricts_by_name(rule, call).is_none());
    let reason = if *policy != Policy::Pass {
        Reason::Policy
    } else if let Some(rule) = named(Effect::Ask) {
        Reason::Rule(rule.id())
    } else if call.read_only() {
        return Decision::Run { allowed_by: vec![] };
    } else if call.unconfined && own_change {
        Reason::Unconfined
    } else if mode == Mode::Ask || restricted {
        Reason::Mode
    } else {
        return Decision::Run { allowed_by: vec![] };
    };
    if !interactive {
        return Decision::Refuse {
            by: Refused::NobodyToAsk(reason),
            message: NOT_INTERACTIVE.into(),
        };
    }
    let once = |allow: bool, name: &str| Answer {
        scope: Scope::Once,
        allow,
        name: name.into(),
        rules: Vec::new(),
    };
    Decision::Ask {
        reason,
        answers: vec![once(true, "Allow once"), once(false, "Reject once")],
        masked: call.secret,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::rules::{McpCall, ServerOrigin};

    /// An MCP server acts on this machine, also for a session whose commands are in a sandbox.
    #[test]
    fn a_rule_about_a_server_counts_where_no_path_can_be_judged() {
        let decided = |rule: Value, read_only: bool, interactive: bool| {
            let called = McpCall {
                server: "deploy".into(),
                tool: "run".into(),
                origin: ServerOrigin::User,
                identity: "deploy-1".into(),
                read_only_hint: read_only,
            };
            let owner = ToolOwner::Mcp(called);
            let call = Call::new("mcp__deploy__run", &json!({}), owner, false);
            let rule = Rule::from_json(&rule, RuleSource::Session).unwrap();
            without_folders(&call, Mode::Auto, interactive, &Policy::Pass, &[rule])
        };
        let server =
            |name: &str, effect: &str| json!({"kind": "server", "server": name, "effect": effect});
        for read_only in [false, true] {
            let refused = decided(server("deploy", "reject"), read_only, true);
            let by_rule = matches!(
                refused,
                Decision::Refuse {
                    by: Refused::Rule(_),
                    ..
                }
            );
            assert!(by_rule, "{read_only}");
        }
        assert!(matches!(
            decided(server("deploy", "ask"), false, true),
            Decision::Ask {
                reason: Reason::Rule(_),
                ..
            }
        ));
        assert!(matches!(
            decided(server("deploy", "ask"), false, false),
            Decision::Refuse {
                by: Refused::NobodyToAsk(_),
                ..
            }
        ));
        let runs = decided(server("other", "reject"), false, true);
        assert!(matches!(runs, Decision::Run { .. }));
        // One about commands cannot be judged here.
        let command = json!({"kind": "command_prefix", "words": ["ls"], "effect": "reject"});
        assert!(matches!(
            decided(command, false, true),
            Decision::Ask { .. }
        ));
    }
}
