//! When the calls of one reply are told as started and ended, and in which order they are recorded. The tools wait
//! for each other or for the test, never for time.

use crate::barrier::ArtifactBarrierConfig;
use crate::types::{ChatMessage, ModelResponse, StreamEvent, ToolCall};
use crate::{AgentResult, CoreRunner, ModelBackend, RunnerConfig, ToolBackend};
use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// Asks for the calls once, then answers.
struct OneReply(Mutex<Vec<ToolCall>>);

#[async_trait]
impl ModelBackend for OneReply {
    async fn generate(&self, _history: &[ChatMessage]) -> Result<ModelResponse, String> {
        let tool_calls = std::mem::take(&mut *self.0.lock());
        Ok(ModelResponse {
            content: tool_calls.is_empty().then(|| "done".to_string()),
            tool_calls,
            prompt_tokens: 10,
            cached_prompt_tokens: 0,
            cache_write_tokens: 0,
            completion_tokens: 5,
            reasoning_tokens: 0,
            total_tokens: 15,
            latency_ms: 0.0,
            provider: None,
            model: None,
            estimated_cost_usd: Some(0.0),
            cost_rate_provenance: None,
        })
    }
}

/// `look` reads and `change` does not, declared as ish's own tools are. The argument `do`: `wait` for the call that
/// says `wake`, `cancel` the run and go on until the call is dropped; anything else is the answer.
#[derive(Clone)]
struct Tool {
    name: &'static str,
    woken: Arc<Notify>,
    cancel: CancellationToken,
    /// What the calls did, in the order they did it.
    did: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl ToolBackend for Tool {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        "a tool"
    }
    fn schema_json(&self) -> Option<Value> {
        Some(
            json!({"type": "object", "properties": {"do": {"type": "string"}}, "required": ["do"]}),
        )
    }
    fn read_only(&self) -> bool {
        self.name == "look"
    }
    fn parallel_safe(&self) -> bool {
        self.read_only()
    }
    fn cancellation_interrupts_in_flight(&self) -> bool {
        true
    }
    async fn call(&self, arguments: Value) -> Result<String, String> {
        let what = arguments["do"].as_str().unwrap().to_string();
        match what.as_str() {
            "wait" => self.woken.notified().await,
            "wake" => {}
            "cancel" => {
                self.cancel.cancel();
                std::future::pending::<()>().await;
            }
            _ => {}
        }
        self.did.lock().push(what.clone());
        if what == "wake" {
            self.woken.notify_one();
        }
        Ok(format!("answer to {what}"))
    }
}

struct Ran {
    result: Result<AgentResult, String>,
    events: Vec<StreamEvent>,
    did: Vec<String>,
}

impl Ran {
    /// `start a`, `end a`, for the calls named after their ids.
    fn told(&self) -> Vec<String> {
        let calls = self.events.iter().filter_map(|event| {
            let what = event.event_type.strip_prefix("tool_")?;
            Some(format!("{what} {}", event.data["id"].as_str()?))
        });
        calls.collect()
    }

    fn history(&self) -> Vec<(String, String)> {
        let history = &self.result.as_ref().unwrap().history;
        let answers = history.iter().filter(|message| message.role == "tool");
        answers
            .map(|m| (m.tool_call_id.clone().unwrap(), m.text()))
            .collect()
    }
}

/// `calls` as `(id, tool, do)` in one reply.
async fn run(calls: &[(&str, &str, &str)], config: RunnerConfig) -> Ran {
    let cancel = CancellationToken::new();
    let look = Tool {
        name: "look",
        woken: Arc::default(),
        cancel: cancel.clone(),
        did: Arc::default(),
    };
    let change = Tool {
        name: "change",
        ..look.clone()
    };
    let did = look.did.clone();
    let calls = calls.iter().map(|(id, name, what)| ToolCall {
        id: id.to_string(),
        name: name.to_string(),
        arguments: json!({ "do": what }),
    });
    let runner = CoreRunner::with_config(
        Arc::new(OneReply(Mutex::new(calls.collect()))),
        vec![Arc::new(look), Arc::new(change)],
        5,
        ArtifactBarrierConfig::default(),
        config,
    );
    let mut events = Vec::new();
    let result = runner
        .run_with_history_streaming_cancellable(
            "trace".into(),
            None,
            "go".into(),
            None,
            &mut |event| events.push(event),
            cancel,
        )
        .await;
    let did = did.lock().clone();
    Ran {
        result,
        events,
        did,
    }
}

/// The second call ends first: it is told and recorded after the first all the same.
#[tokio::test]
async fn calls_that_run_together_are_told_as_ended_in_the_replys_order() {
    let calls = [("a", "look", "wait"), ("b", "look", "wake")];
    let ran = run(&calls, RunnerConfig::default()).await;
    assert_eq!(ran.did, ["wake", "wait"], "b ended before a");
    assert_eq!(ran.told(), ["start a", "start b", "end a", "end b"]);
    let history = ran.history();
    let answers = [("a", "answer to wait"), ("b", "answer to wake")];
    assert_eq!(history, answers.map(|(id, text)| (id.into(), text.into())));
}

/// What the first call gave is not allowed: nothing of it is told, and the call that waited for it never starts.
#[tokio::test]
async fn a_result_that_is_refused_ends_the_run_before_the_next_change() {
    let mut config = RunnerConfig::default();
    config.guardrails.tool_output = vec![crate::interceptors::GuardrailChecker::new(
        vec!["answer to forbidden".into()],
        vec![],
    )];
    let calls = [
        ("a", "look", "forbidden"),
        ("b", "look", "fine"),
        ("c", "change", "late"),
    ];
    let ran = run(&calls, config).await;
    assert!(ran.result.is_err());
    assert_eq!(ran.told(), ["start a", "start b"]);
    assert!(!ran.did.contains(&"late".to_string()), "{:?}", ran.did);
    let events = serde_json::to_string(&ran.events.iter().map(|e| &e.data).collect::<Vec<_>>());
    assert!(!events.unwrap().contains("answer to forbidden"));
}

/// The calls behind a cancelled one were never begun, and each has its result in the history.
#[tokio::test]
async fn a_cancel_leaves_the_calls_behind_it_untold() {
    let calls = [
        ("a", "change", "cancel"),
        ("b", "change", "late"),
        ("c", "change", "late"),
    ];
    let ran = run(&calls, RunnerConfig::default()).await;
    let told = ran.told();
    assert_eq!(told[0], "start a");
    for id in ["b", "c"] {
        assert!(!told.contains(&format!("start {id}")), "{told:?}");
    }
    assert!(ran.did.is_empty(), "{:?}", ran.did);
    let ids: Vec<_> = ran.history().into_iter().collect();
    assert_eq!(ids.len(), 3, "{ids:?}");
    for (id, text) in &ids {
        assert!(
            text.contains("cancelled before it finished"),
            "{id}: {text}"
        );
    }
}

/// Changing calls, and one that is refused, are told the same whether they are run as a batch or one by one, which is what
/// a run with a secret masker does.
#[tokio::test]
async fn a_batch_tells_what_calls_run_one_by_one_tell() {
    let calls = [
        ("a", "change", "one"),
        ("b", "unknown", "two"),
        ("c", "change", "three"),
        ("d", "look", "four"),
    ];
    let one_by_one = RunnerConfig {
        secret_masker: Some(ish_data_plane::masking::SecretMasker::new(vec![
            "sk-not-in-any-text".into(),
        ])),
        ..RunnerConfig::default()
    };
    let batch = run(&calls, RunnerConfig::default()).await;
    let single = run(&calls, one_by_one).await;
    let in_turn = calls.map(|(id, ..)| [format!("start {id}"), format!("end {id}")]);
    assert_eq!(single.told(), in_turn.concat());
    let of = |ran: &Ran| -> Vec<(String, Value)> {
        let events = ran.events.iter();
        let events = events.filter(|event| event.event_type.starts_with("tool_"));
        events
            .map(|event| (event.event_type.clone(), event.data.clone()))
            .collect()
    };
    assert_eq!(of(&batch), of(&single));
    assert_eq!(batch.history(), single.history());
}
