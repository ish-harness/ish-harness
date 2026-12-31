//! The session's meter: which tokens count as context, and which calls count as known cost.

use crate::models::{AttemptUsage, ModelError};
use crate::session::meter::{Cost, Meter, SessionMeter};
use crate::session::tests::{ScriptModel, TestFactory};
use crate::session::{SessionHost, SessionHostConfig, SessionOptions, SessionState, SessionStore};
use crate::turn_loop::usage_test_support::{call, dollar_rates, response, Bulk, Script};
use crate::types::{ChatMessage, CostRateProvenance, MessagePart, ModelResponse};
use crate::{Agent, CoreRunner, CoreRunnerError, RunnerConfig, ToolBackend};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;

type Turns = Vec<Result<ModelResponse, ModelError>>;

fn answer(prompt: u64, completion: u64) -> Result<ModelResponse, ModelError> {
    Ok(response(Some("answer"), Vec::new(), prompt, completion, 0))
}

fn asks(tool: &str, prompt: u64, completion: u64) -> Result<ModelResponse, ModelError> {
    let calls = vec![call("c1", tool, json!({}))];
    Ok(response(None, calls, prompt, completion, 0))
}

/// One turn of the session `meter` belongs to.
async fn turn(
    meter: &Arc<SessionMeter>,
    turns: Turns,
    tools: Vec<Arc<dyn ToolBackend>>,
    config: RunnerConfig,
) -> Result<crate::types::AgentResult, CoreRunnerError> {
    turn_of(meter, Arc::new(Script::new(turns)), tools, None, config).await
}

async fn turn_of(
    meter: &Arc<SessionMeter>,
    script: Arc<Script>,
    tools: Vec<Arc<dyn ToolBackend>>,
    history: Option<Vec<ChatMessage>>,
    config: RunnerConfig,
) -> Result<crate::types::AgentResult, CoreRunnerError> {
    let config = RunnerConfig {
        meter: Some(meter.clone()),
        ..config
    };
    let runner = CoreRunner::with_config(script, tools, 20, Default::default(), config);
    let run = runner.run_with_history_events_typed(
        "metered".into(),
        Some("sys".into()),
        "go".into(),
        history,
        None,
        None,
        None,
        None,
        None,
    );
    Box::pin(meter.measure(None, run)).await
}

fn new_session() -> Arc<SessionMeter> {
    SessionMeter::new(Meter::default())
}

fn dispatch(script: &Arc<Script>, config: &RunnerConfig) -> Arc<dyn ToolBackend> {
    let model: Arc<dyn crate::ModelBackend> = script.clone();
    let definitions = json!([{"name": "worker"}]);
    crate::subagents::build_dispatch_tool(
        &definitions,
        &model,
        &[],
        config,
        0,
        Vec::new(),
        3,
        false,
        0,
    )
    .unwrap()
    .unwrap()
}

#[tokio::test]
async fn the_context_is_the_last_replys_prompt_with_its_cached_part_and_its_completion() {
    let meter = new_session();
    let mut last = response(Some("answer"), Vec::new(), 300, 30, 5);
    last.cached_prompt_tokens = 250;
    let config = RunnerConfig {
        cached_prompt_cost_per_million_tokens: Some(0.0),
        ..dollar_rates()
    };
    let bulk = Arc::new(Bulk {
        name: "bulk",
        size: 10,
    });
    turn(
        &meter,
        vec![asks("bulk", 100, 10), Ok(last)],
        vec![bulk],
        config,
    )
    .await
    .unwrap();
    assert_eq!(meter.read().used, Some(330));
}

#[tokio::test]
async fn a_reply_without_reported_usage_leaves_context_and_cost_unknown() {
    let meter = new_session();
    turn(&meter, vec![answer(100, 10)], vec![], dollar_rates())
        .await
        .unwrap();
    assert_eq!(meter.read().used, Some(110));
    turn(&meter, vec![answer(0, 0)], vec![], dollar_rates())
        .await
        .unwrap();
    assert_eq!(meter.read().used, None);
    assert_eq!(meter.read().cost_usd(), None);
    assert_eq!(meter.read().cost.known_usd, 120.0);
}

#[tokio::test]
async fn the_window_is_the_resolved_one_and_follows_a_model_change() {
    let meter = new_session();
    for (window, expected) in [
        (Some(32_768), Some(32_768)),
        (Some(64_000), Some(64_000)),
        (None, None),
    ] {
        let config = RunnerConfig {
            context_window_tokens: window,
            ..dollar_rates()
        };
        turn(&meter, vec![answer(100, 10)], vec![], config)
            .await
            .unwrap();
        assert_eq!(meter.read().window, expected);
        assert_eq!(meter.read().used, Some(110));
    }
}

#[tokio::test]
async fn after_a_compaction_the_context_is_an_estimate_until_the_next_reply() {
    // The first request overflows, the history is compacted and the request asked again.
    let history = || {
        let said = |role: &str, text: String| ChatMessage {
            role: role.into(),
            content: vec![MessagePart::text(text)],
            name: None,
            tool_calls: None,
            tool_call_id: None,
        };
        Some(vec![
            said("user", "earlier ".repeat(3_000)),
            said("assistant", "x".repeat(9_000)),
        ])
    };
    let config = || RunnerConfig {
        context_window_tokens: Some(32_768),
        context_max_output_tokens: Some(1_024),
        ..dollar_rates()
    };
    let overflow = || {
        Err(ModelError::ContextOverflow(
            "maximum context length is 32768 tokens".into(),
        ))
    };

    let meter = new_session();
    let script = Arc::new(Script::new(vec![overflow(), answer(300, 20)]));
    turn_of(&meter, script.clone(), vec![], history(), config())
        .await
        .unwrap();
    let summaries = script.summary_calls() as f64;
    assert!(summaries > 0.0, "a summary was made");
    assert_eq!(meter.read().used, Some(320));
    assert!(!meter.read().estimated);
    // The summary calls (1,000 + 100 tokens each) are paid for but are no context.
    assert_eq!(meter.read().cost_usd(), Some(340.0 + 1_200.0 * summaries));

    // Seen between the compaction and the next reply, which never comes.
    let meter = SessionMeter::new(Meter {
        used: Some(30_000),
        ..Meter::default()
    });
    let down = Err(ModelError::Other("down".into()));
    let script = Arc::new(Script::new(vec![overflow(), down]));
    let config = RunnerConfig {
        meter: Some(meter.clone()),
        ..config()
    };
    let runner = CoreRunner::with_config(script, vec![], 20, Default::default(), config);
    let run = runner.run_with_history_events_typed(
        "compacted".into(),
        Some("sys".into()),
        "go".into(),
        history(),
        None,
        None,
        None,
        None,
        None,
    );
    Box::pin(meter.measure(None, run)).await.unwrap_err();
    let context = meter.read();
    assert!(context.estimated);
    assert!((1..30_000).contains(&context.used.unwrap()), "{context:?}");
}

#[tokio::test]
async fn a_subagent_adds_to_the_cost_and_not_to_the_context() {
    let meter = new_session();
    let script = Arc::new(Script::new(vec![
        Ok(response(
            None,
            vec![call(
                "p1",
                "task",
                json!({"subagent_name": "worker", "prompt": "work"}),
            )],
            100,
            10,
            0,
        )),
        answer(5_000, 500),
        // The parent's own next call fails: the last reply seen is the worker's.
        Err(ModelError::Other("down".into())),
    ]));
    let config = RunnerConfig {
        meter: Some(meter.clone()),
        ..dollar_rates()
    };
    let task = dispatch(&script, &config);
    let runner = CoreRunner::with_config(script, vec![task], 20, Default::default(), config);
    Box::pin(meter.measure(None, runner.run("p".into(), None, "go".into())))
        .await
        .unwrap_err();
    assert_eq!(meter.read().used, Some(110));
    assert_eq!(meter.read().cost_usd(), Some(120.0 + 6_000.0));
}

#[tokio::test]
async fn a_turn_that_fails_leaves_the_context_of_its_last_reply_and_its_cost() {
    let meter = new_session();
    turn(&meter, vec![answer(100, 10)], vec![], dollar_rates())
        .await
        .unwrap();
    let bulk: Arc<dyn ToolBackend> = Arc::new(Bulk {
        name: "bulk",
        size: 10,
    });
    let failing = vec![asks("bulk", 700, 70), Err(ModelError::Other("down".into()))];
    turn(&meter, failing, vec![bulk], dollar_rates())
        .await
        .unwrap_err();
    assert_eq!(meter.read().used, Some(770));
    assert_eq!(meter.read().cost_usd(), Some(120.0 + 840.0));
}

#[tokio::test]
async fn only_a_price_somebody_gave_is_a_known_cost() {
    let rates = |prompt, completion| RunnerConfig {
        prompt_cost_per_million_tokens: prompt,
        completion_cost_per_million_tokens: completion,
        ..RunnerConfig::default()
    };
    let provenance = Some(CostRateProvenance {
        source: "test-rate-card".into(),
        revision: "v1".into(),
        expires_at_unix: 4_000_000_000.0,
    });
    for (config, provider_price, expected) in [
        // The defaults of the configuration are a guess, two zeros mean "not set".
        (RunnerConfig::default(), None, None),
        (rates(0.0, 0.0), None, None),
        (rates(1_000_000.0, 0.0), None, Some(100.0)),
        (
            RunnerConfig {
                cost_rate_provenance: provenance,
                ..RunnerConfig::default()
            },
            None,
            Some((100.0 * 5.0 + 10.0 * 15.0) / 1_000_000.0),
        ),
        (RunnerConfig::default(), Some(0.25), Some(0.25)),
    ] {
        let meter = new_session();
        let mut reply = response(Some("answer"), Vec::new(), 100, 10, 0);
        reply.estimated_cost_usd = provider_price;
        let result = turn(&meter, vec![Ok(reply)], vec![], config).await.unwrap();
        assert_eq!(meter.read().cost_usd(), expected);
        // What the run itself reports is as before.
        assert!(result.cost_estimate_complete);
    }
}

#[tokio::test]
async fn one_call_without_a_price_makes_the_sessions_cost_unknown_and_keeps_the_known_part() {
    let meter = new_session();
    turn(&meter, vec![answer(100, 10)], vec![], dollar_rates())
        .await
        .unwrap();
    // Cache tokens the rates have no price for.
    let mut unpriced = response(Some("answer"), Vec::new(), 100, 10, 0);
    unpriced.cached_prompt_tokens = 50;
    turn(&meter, vec![Ok(unpriced)], vec![], dollar_rates())
        .await
        .unwrap();
    turn(&meter, vec![answer(100, 10)], vec![], dollar_rates())
        .await
        .unwrap();
    let read = meter.read();
    assert_eq!(read.cost_usd(), None);
    assert_eq!(read.cost.known_usd, 240.0);
}

#[tokio::test]
async fn a_failed_billed_attempt_counts_at_a_known_price_only() {
    for (config, expected) in [
        (dollar_rates(), Some(48.0 + 120.0)),
        (RunnerConfig::default(), None),
    ] {
        let meter = new_session();
        let script = Script::new(vec![answer(100, 10).map(|mut reply| {
            if expected.is_none() {
                // The reply has a price of its own, so only the attempt's is a guess.
                reply.estimated_cost_usd = Some(1.0);
            }
            reply
        })]);
        script
            .retried_before_next
            .lock()
            .unwrap()
            .push(AttemptUsage {
                prompt_tokens: 40,
                completion_tokens: 4,
                reason: "overloaded".into(),
                ..AttemptUsage::default()
            });
        turn_of(&meter, Arc::new(script), vec![], None, config)
            .await
            .unwrap();
        assert_eq!(meter.read().cost_usd(), expected);
        assert_eq!(meter.read().used, Some(110));
    }
}

/// The job's tool: waits until it is let through.
struct Gate {
    reached: Arc<Notify>,
    open: Arc<Notify>,
}

#[async_trait::async_trait]
impl ToolBackend for Gate {
    fn name(&self) -> &str {
        "gate"
    }
    fn description(&self) -> &str {
        "waits"
    }
    fn schema_json(&self) -> Option<Value> {
        Some(json!({"type": "object", "properties": {}}))
    }
    async fn call(&self, _arguments: Value) -> Result<String, String> {
        self.reached.notify_one();
        self.open.notified().await;
        Ok("through".into())
    }
}

#[tokio::test]
async fn a_background_job_that_outlives_its_turn_still_adds_its_cost() {
    let meter = new_session();
    let fleet = Arc::new(crate::async_delegation::AsyncDelegationFleet::new(None).unwrap());
    let (reached, open) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let worker = Agent::builder(Arc::new(Script::new(vec![
        asks("gate", 200, 20),
        answer(300, 30),
    ])))
    .config(dollar_rates())
    .name("worker")
    .tool(Arc::new(Gate {
        reached: reached.clone(),
        open: open.clone(),
    }))
    .build()
    .unwrap();
    fleet.register_subagent(Arc::new(worker)).unwrap();
    let launch = call(
        "p1",
        "launch_subagent",
        json!({"subagent_name": "worker", "prompt": "work"}),
    );
    let turns = vec![
        Ok(response(None, vec![launch], 100, 10, 0)),
        answer(100, 10),
    ];
    turn(&meter, turns, fleet.tools(), dollar_rates())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), reached.notified())
        .await
        .expect("the job's first call was made");
    assert_eq!(meter.read().cost_usd(), Some(240.0 + 240.0));
    // A process that ended now would not learn what the job goes on to cost.
    assert_eq!(meter.to_store().cost_usd(), None);
    assert_eq!(meter.to_store().cost.known_usd, 480.0);
    open.notify_one();
    let all = 240.0 + 240.0 + 360.0;
    tokio::time::timeout(Duration::from_secs(10), async {
        while meter.read().cost_usd() != Some(all) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the job's second call reaches the session");
    assert_eq!(meter.read().used, Some(110), "a job has its own context");
    fleet.close().await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while meter.to_store().cost_usd() != Some(all) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("nothing adds to it any more");
}

/// Once its session is closed, a job the session's turn launched asks the model nothing more and starts no
/// tool, a read-only one included: its run ends at its next step.
#[tokio::test]
async fn a_job_whose_session_closed_ends_before_its_next_step() {
    let (reached, open) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let gate: Arc<dyn ToolBackend> = Arc::new(Gate {
        reached: reached.clone(),
        open: open.clone(),
    });
    let script = Arc::new(Script::new(vec![asks("gate", 200, 20), answer(300, 30)]));
    let fleet = Arc::new(crate::async_delegation::AsyncDelegationFleet::new(None).unwrap());
    let worker = Agent::builder(script.clone())
        .name("worker")
        .tool(gate.clone())
        .build()
        .unwrap();
    fleet.register_subagent(Arc::new(worker)).unwrap();
    let launch = call(
        "p1",
        "launch_subagent",
        json!({"subagent_name": "worker", "prompt": "work"}),
    );
    let model = ScriptModel::new(vec![
        response(None, vec![launch], 100, 10, 0),
        response(Some("launched"), Vec::new(), 100, 10, 0),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let host = SessionHost::new(SessionHostConfig {
        store: Arc::new(SessionStore::open(&dir.path().join("sessions.db")).unwrap()),
        factory: TestFactory::new(model, fleet.tools()),
        jobs: Arc::new(crate::session::NoJobs),
    });
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    // the policy a job of the session's turn takes along
    let detached = crate::session::plan::access(&session).detached().unwrap();
    let prompt = session.prompt(crate::session::tests::text("go")).await;
    prompt.unwrap().finish().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), reached.notified())
        .await
        .expect("the job's first call was made");
    assert_eq!(detached.ended(), None);
    session.close().await;
    let refused = detached.admit(&gate, &json!({})).await.err().unwrap();
    assert!(refused.contains("session"), "{refused}");
    assert_eq!(detached.refusal(&gate), Some(refused.clone()));
    open.notify_one();
    let job = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let job = fleet.jobs.list().unwrap()[0].clone();
            if job["status"] != "running" {
                return job;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the job ends");
    assert_eq!(job["status"], "failed");
    assert_eq!(job["error"].as_str(), Some(refused.as_str()));
    assert_eq!(
        script.turns.lock().unwrap().len(),
        1,
        "no model request after the close"
    );
    fleet.close().await;
}

#[tokio::test]
async fn a_turn_another_run_delegated_counts_there_as_well_as_in_its_session() {
    let meter = new_session();
    let job = crate::usage_scopes::JobUsageScope::launch();
    let script = Arc::new(Script::new(vec![answer(1_000_000, 0)]));
    let config = RunnerConfig {
        meter: Some(meter.clone()),
        ..dollar_rates()
    };
    let runner = CoreRunner::with_config(
        script,
        Vec::new(),
        config.max_turns,
        Default::default(),
        config,
    );
    let run = runner.run("p".into(), None, "go".into());
    Box::pin(meter.measure(Some(job.id()), run)).await.unwrap();
    let cost = meter.read().cost_usd().unwrap();
    assert!(cost > 0.0);
    assert_eq!(job.usage().total.cost_usd, cost);
}

#[tokio::test]
async fn a_restart_goes_on_from_what_was_stored() {
    let meter = new_session();
    let config = || RunnerConfig {
        context_window_tokens: Some(32_768),
        ..dollar_rates()
    };
    turn(&meter, vec![answer(100, 10)], vec![], config())
        .await
        .unwrap();

    let runner = CoreRunner::with_config(
        Arc::new(Script::new(vec![answer(700, 70)])),
        vec![],
        20,
        Default::default(),
        RunnerConfig {
            meter: Some(meter.clone()),
            ..config()
        },
    );
    Box::pin(meter.measure(None, runner.run("p".into(), None, "go".into())))
        .await
        .unwrap();
    assert_eq!(meter.read().used, Some(770));
    let mut state = SessionState::default();
    state.set_meter(meter.read());
    let stored = serde_json::to_string(&state).unwrap();

    let state: SessionState = serde_json::from_str(&stored).unwrap();
    let meter = SessionMeter::new(state.meter());
    let read = meter.read();
    assert_eq!((read.used, read.window), (Some(770), Some(32_768)));
    assert_eq!(read.cost_usd(), Some(120.0 + 840.0));
    turn(&meter, vec![answer(200, 20)], vec![], config())
        .await
        .unwrap();
    assert_eq!(meter.read().cost_usd(), Some(120.0 + 840.0 + 240.0));

    // An incomplete cost stays incomplete, and a session stored without a meter starts empty.
    let incomplete = Meter {
        cost: Cost {
            known_usd: 1.0,
            complete: false,
        },
        ..Meter::default()
    };
    assert_eq!(SessionMeter::new(incomplete).read(), incomplete);
    let empty = SessionState::default().meter();
    assert_eq!(empty, Meter::default());
}

/// A stored session without a meter had turns nobody counted, unless it had none.
#[test]
fn the_cost_of_a_session_stored_without_a_meter_is_known_only_without_turns() {
    use crate::session::{SessionOwner, SessionStore};
    use ish_data_plane::events::CoreEvent;
    let store = SessionStore::open_in_memory().unwrap();
    let owner = SessionOwner {
        host: "h".into(),
        pid: 1,
        start_token: None,
    };
    for id in ["new", "used"] {
        store.create_session(id, &SessionState::default()).unwrap();
        store.claim(id, &owner, |_| false).unwrap();
        let kind = if id == "used" {
            "turn_start"
        } else {
            "warning"
        };
        let event = CoreEvent {
            event_id: CoreEvent::event_id_for(id, 1),
            session_id: id.into(),
            sequence: 1,
            kind: kind.into(),
            payload: json!({}),
            time_ms: 1,
            parent_tool_call_id: None,
            child_sequence: None,
        };
        store.append_event(&event, "h").unwrap();
    }
    let cost = |id: &str| store.load_state(id).unwrap().unwrap().meter().cost_usd();
    assert_eq!(cost("used"), Some(0.0), "stored with a meter");
    store.execute_batch("UPDATE ui_sessions SET state_json=json_remove(state_json, '$.cost')");
    assert_eq!(cost("used"), None);
    assert_eq!(cost("new"), Some(0.0));
    let copied = store.fork("used", "copy", crate::session::fork::ForkPoint::Whole);
    assert_eq!(copied.unwrap(), crate::session::fork::Copied::Made);
    assert_eq!(cost("copy"), Some(0.0), "a copy has cost nothing yet");
}

#[test]
fn a_rate_that_was_not_given_is_no_price() {
    let known = |config: serde_json::Value| {
        let read = RunnerConfig::from_json(&config.to_string());
        crate::session::meter::rates_known(&read)
    };
    let (prompt, completion) = (
        "prompt_cost_per_million_tokens",
        "completion_cost_per_million_tokens",
    );
    assert!(!known(json!({})));
    assert!(!known(json!({prompt: 3.0})) && !known(json!({completion: 60.0})));
    assert!(!known(json!({prompt: 3.0, completion: null})));
    assert!(known(json!({prompt: 3.0, completion: 60.0})));
    // Given, though the same as what is assumed without them.
    assert!(known(json!({prompt: 5.0, completion: 15.0})));
    assert!(!known(json!({prompt: 0.0, completion: 0.0})));
}
