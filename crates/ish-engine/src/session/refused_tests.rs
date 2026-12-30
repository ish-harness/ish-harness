//! Every way a call does not run gives the same events: its start, who refused it, its end.

use super::tests::{asking, call, host_with, response, text, FixedTool, ScriptModel};
use super::*;
use async_trait::async_trait;
use ish_data_plane::acp::mapping::{update_to_core, Mapper, Outbound};
use ish_data_plane::events::{CoreEvent, RefusedBy};
use serde_json::json;

struct Denies;

#[async_trait]
impl ish_data_plane::permissions::AsyncDataPlaneAccessControl for Denies {
    async fn check_access(&self, _: &str, _: &str, _: &str, _: usize) -> Result<bool, String> {
        Ok(true)
    }
    async fn sanitize_literal_payload(
        &self,
        _: &str,
        tool: &str,
        _: &str,
    ) -> Result<Option<String>, String> {
        match tool {
            "bash" => Err("not this one".into()),
            _ => Ok(None),
        }
    }
}

struct Factory {
    model: Arc<ScriptModel>,
    bash: Arc<FixedTool>,
    denies: bool,
    folder: std::path::PathBuf,
    others: Vec<Arc<dyn ToolBackend>>,
}

/// An application's function that says much, and may fail with it.
struct Wordy {
    name: &'static str,
    fails: bool,
}

#[async_trait]
impl ToolBackend for Wordy {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        "says much"
    }
    async fn call(&self, _: Value) -> Result<String, String> {
        let much = format!("{}: {}", self.name, "word ".repeat(8_000));
        if self.fails {
            Err(much)
        } else {
            Ok(much)
        }
    }
    fn schema_json(&self) -> Option<Value> {
        Some(json!({"type": "object", "properties": {}}))
    }
    fn result_limit(&self) -> ish_data_plane::tool_backend::ResultLimit {
        ish_data_plane::tool_backend::ResultLimit::Run
    }
}

impl SessionFactory for Factory {
    fn settings_file(&self) -> Option<std::path::PathBuf> {
        Some(self.folder.join("settings.json"))
    }
    fn config_options(&self, _: &SessionContext) -> Vec<ConfigOption> {
        Vec::new()
    }
    fn build_turn(&self, _: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
        let mut config = crate::config::RunnerConfig::default();
        if self.denies {
            config.sanitize_literal_arguments = true;
            config.async_data_plane_access_control = Some(Arc::new(Denies));
        }
        Ok(TurnAgent {
            model: self.model.clone(),
            tools: {
                let sandbox = ish_caps::LocalSandbox::new(self.folder.to_str().unwrap());
                let mut tools = sandbox.coding_tools(&Default::default()).tools;
                tools.retain(|tool| tool.name() == "write");
                tools.push(self.bash.clone());
                tools.extend(self.others.clone());
                tools
            },
            config,
            system_prompt: None,
            host: None,
        })
    }
}

/// `events` as an ACP client gets them, read back. An event the protocol has no message for comes
/// with the next one that has.
fn through_acp(events: &[&CoreEvent]) -> Vec<CoreEvent> {
    let mut mapper = Mapper::live();
    let mut read = Vec::new();
    for event in events {
        for message in mapper.map(event) {
            let params = match message {
                Outbound::Update(params) | Outbound::Permission { params, .. } => params,
                _ => panic!("not expected for {event:?}"),
            };
            let update = params.get("update").unwrap_or(&params["toolCall"]);
            if event.kind == "tool_end" {
                assert_eq!(update["sessionUpdate"], "tool_call_update");
                assert_eq!(update["status"], "failed");
            }
            let before = update["_meta"]["ish"]["ext"].as_array();
            for earlier in before.into_iter().flatten() {
                read.push(serde_json::from_value(earlier.clone()).unwrap());
            }
            read.push(update_to_core(&params).unwrap());
        }
    }
    read
}

#[tokio::test]
async fn every_refused_call_is_logged_the_same_way_live_after_a_load_and_over_acp() {
    let words = [
        (RefusedBy::User, "ask"),
        (RefusedBy::Rule, "auto"),
        (RefusedBy::Hook, "auto"),
        (RefusedBy::Policy, "auto"),
        (RefusedBy::Mode, "readonly"),
        (RefusedBy::Mode, "plan"),
        (RefusedBy::Excluded, "auto"),
        (RefusedBy::NotInteractive, "ask"),
        (RefusedBy::UnknownTool, "auto"),
        (RefusedBy::InvalidArguments, "auto"),
    ];
    for (by, mode) in words {
        let what = format!("{} in {mode}", by.as_str());
        let asked = match by {
            RefusedBy::UnknownTool => call("c1", "nothing", json!({})),
            RefusedBy::InvalidArguments => call("c1", "bash", json!("{not json")),
            // ish's own settings, in the folder the session works in
            RefusedBy::Excluded => call(
                "c1",
                "write",
                json!({"path": "settings.json", "content": "{}"}),
            ),
            _ => call("c1", "bash", json!({"command": "a"})),
        };
        let folder = tempfile::tempdir().unwrap();
        let settings = match by {
            RefusedBy::Rule => json!({"rules": [
                {"kind": "app_tool", "tool": "bash", "effect": "reject"}]}),
            RefusedBy::Hook => {
                // a hook starts no shell of its own: the system's one, on either system
                let command = match cfg!(windows) {
                    true => ["cmd", "/D", "/C", "echo not here 1>&2 & exit 2"].to_vec(),
                    false => ["sh", "-c", "echo not here >&2; exit 2"].to_vec(),
                };
                json!({"hooks": [{"event": "before_tool", "command": command}]})
            }
            _ => json!({}),
        };
        let file = folder.path().join("settings.json");
        std::fs::write(&file, settings.to_string()).unwrap();
        let bash = FixedTool::new("bash", false, "ran");
        let (host, _) = host_with(Arc::new(Factory {
            model: ScriptModel::new(vec![
                response(None, vec![asked]),
                response(Some("ok"), vec![]),
            ]),
            bash: bash.clone(),
            denies: by == RefusedBy::Policy,
            folder: folder.path().into(),
            others: Vec::new(),
        }));
        let mut options = SessionOptions {
            mode: Some(mode.into()),
            ..SessionOptions::default()
        };
        if by != RefusedBy::NotInteractive {
            options.settings = asking();
        }
        options.cwd = Some(folder.path().to_string_lossy().into_owned());
        options.settings.settings_files = Some(true);
        let session = host.start_session(options).await.unwrap();
        let mut turn = session.prompt(text("go")).await.unwrap();
        let mut live = Vec::new();
        while let Some(event) = turn.next().await {
            if event.kind == "permission_requested" {
                let id = event.payload_str("request_id").unwrap();
                session.answer_permission(id, "reject_once").unwrap();
            }
            live.push(event);
        }
        assert_eq!(bash.calls.load(Ordering::SeqCst), 0, "{what}");
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            settings.to_string()
        );

        let of_call = |event: &&CoreEvent| {
            event.kind.starts_with("tool_") || event.kind.starts_with("permission_")
        };
        let seen: Vec<&CoreEvent> = live.iter().filter(of_call).collect();
        let kinds: Vec<&str> = seen.iter().map(|event| event.kind.as_str()).collect();
        let expected: &[&str] = match by {
            RefusedBy::User => &[
                "tool_start",
                "permission_requested",
                "permission_resolved",
                "tool_end",
            ],
            RefusedBy::UnknownTool | RefusedBy::InvalidArguments => &["tool_start", "tool_end"],
            _ => &["tool_start", "permission_resolved", "tool_end"],
        };
        assert_eq!(kinds, expected, "{what}");
        let end = &seen.last().unwrap().payload;
        assert_eq!(end["status"], "failed", "{what}");
        assert_eq!(end["refused"], by.as_str(), "{what}");
        if by != RefusedBy::User && kinds.len() == 3 {
            let resolved = &seen[1].payload;
            assert_eq!(resolved["outcome"], by.as_str(), "{what}");
            assert_eq!(resolved["tool_call_id"], "c1", "{what}");
            assert!(resolved.get("request_id").is_none(), "{what}");
            assert_eq!(resolved.get("rule_id").is_some(), by == RefusedBy::Rule);
            assert_eq!(resolved.get("hook_id").is_some(), by == RefusedBy::Hook);
        }
        let last = &live.last().unwrap().payload;
        if by == RefusedBy::Policy {
            // the application's own handler ends the turn, as it ends a run
            assert_eq!(last["error"]["code"], "data_plane_policy_violation");
        } else {
            assert_eq!(last["stop_reason"], "end_turn", "{what}");
            assert_eq!(last["result"]["tool_calls_count"], 1, "{what}");
        }
        // the conversation says the refusal too, also when it ended the turn
        let history = session.history();
        let read = history.iter().find(|m| m["tool_call_id"] == "c1").unwrap();
        assert_eq!(read["content"][0]["text"], end["result"], "{what}");

        let back = through_acp(&seen);
        assert_eq!(back.len(), seen.len(), "{what}: {back:?}");
        for (back, event) in back.iter().zip(&seen) {
            assert_eq!(back.kind, event.kind, "{what}");
            assert_eq!(back.payload, event.payload, "{what}");
        }

        let id = session.id().to_string();
        session.close().await;
        host.load_session(&id, None).await.unwrap();
        let stored = host.stored_events(&id, 0).unwrap();
        let stored: Vec<&CoreEvent> = stored.iter().filter(of_call).collect();
        assert_eq!(stored, seen, "{what}");
    }
}

/// A refusal ends the turn after two calls ended: the conversation has for each what its
/// `tool_end` says, which is the text within the run's limit.
#[tokio::test]
async fn a_turn_a_refusal_ends_stores_what_the_calls_before_it_answered() {
    let calls = vec![
        call("c1", "tells", json!({})),
        call("c2", "breaks", json!({})),
        call("c3", "bash", json!({"command": "ls"})),
    ];
    let others = [("tells", false), ("breaks", true)];
    let others = others.map(|(name, fails)| Arc::new(Wordy { name, fails }) as _);
    let folder = tempfile::tempdir().unwrap();
    let (host, _) = host_with(Arc::new(Factory {
        model: ScriptModel::new(vec![response(None, calls)]),
        bash: FixedTool::new("bash", false, "ran"),
        denies: true,
        folder: folder.path().into(),
        others: others.to_vec(),
    }));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let mut turn = session.prompt(text("go")).await.unwrap();
    let mut live = Vec::new();
    while let Some(event) = turn.next().await {
        live.push(event);
    }
    assert_eq!(live.last().unwrap().payload["stop_reason"], "error");
    let history = session.history();
    for (id, status) in [("c1", "completed"), ("c2", "failed"), ("c3", "failed")] {
        let of_call = |kind: &str| {
            let of = |e: &&CoreEvent| e.kind == kind && e.payload["id"] == id;
            live.iter().filter(of).collect::<Vec<_>>()
        };
        assert_eq!(of_call("tool_start").len(), 1, "{id}");
        let ends = of_call("tool_end");
        assert_eq!(ends.len(), 1, "{id}");
        let end = &ends[0].payload;
        assert_eq!(end["status"], status, "{id}");
        assert_eq!(end["refused"].is_null(), id != "c3", "{id}");
        let shown = end["result"].as_str().unwrap();
        if id != "c3" {
            assert!(shown.contains("word word"), "{id}: {shown}");
            assert!((1_000..13_000).contains(&shown.len()), "{}", shown.len());
        }
        let answers: Vec<_> = history.iter().filter(|m| m["tool_call_id"] == id).collect();
        assert_eq!(answers.len(), 1, "{id}");
        assert_eq!(answers[0]["content"][0]["text"], shown, "{id}");
    }
}
