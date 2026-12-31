//! The `public_surface` cases: each `probe` calls one part of the public surface; cases.json says what each observes.

use crate::host::InvokeError;
use ish_harness::errors::{Error, IshError};
use ish_harness::types::{
    A2aMessageInput, AgentRequestLayerResponse, AgentStreamAdvanceRequest, ChatMessage,
    ContentPart, EvalCase, EvalRunPrepareRequest, EvalRunReleaseRequest, HostModelRequest,
    ModelGenerateRequest, ModelResponse, StreamEvent, TextPart, ToolCall, WorkflowGraphRunRequest,
};
use ish_harness::{
    A2aRouter, A2aRouterOptions, Agent, Cancellation, Evaluation, Fleet, FleetOptions, Graph,
    GraphOptions, HttpServer, HttpServerOptionsInit, McpServer, McpServerOptions, Model,
    ModelChunks, Persistence, PersistenceOptions, Subagent, Tool, Workflow, WorkflowOptions,
};
use serde_json::{json, Map, Value};
use std::path::Path;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

pub fn run(case: &Value) -> Result<Value, InvokeError> {
    Ok(match case["probe"].as_str().unwrap_or("") {
        "refused_with_a_wait" => refused_with_a_wait()?,
        "fleet_store_warnings" => fleet_store_warnings()?,
        "run_claim" => run_claim()?,
        "pulls" => pulls()?,
        "cancelled_calls" => cancelled_calls()?,
        "model_settings" => model_settings()?,
        "debug_text_pairs" => debug_text_pairs(),
        "handler_errors" => handler_errors(),
        "lone_surrogate" => lone_surrogate(),
        "failing_storage_close" => failing_storage_close()?,
        "duplicate_function_names" => duplicate_function_names()?,
        "storage_without_close" => storage_without_close()?,
        "configuration_calls_nothing" => configuration_calls_nothing()?,
        probe => panic!("no probe {probe}"),
    })
}

fn environment(name: &str) -> String {
    std::env::var(name).unwrap_or_default()
}

fn refusal<T>(result: Result<T, Error>) -> Value {
    match result {
        Ok(_) => Value::Null,
        Err(error) => json!([error.code(), error.message()]),
    }
}

fn duplicate_function_names() -> Result<Value, Error> {
    let listing = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
    let run = Tool::new(
        "run",
        "Run.",
        "prompt: string",
        |_: Map<String, Value>, _: Cancellation| Ok("done"),
    );
    let worker = Subagent::new(
        "worker",
        "Works.",
        |_: Map<String, Value>, _: Cancellation| Ok("done"),
    );
    let server = McpServer::new(McpServerOptions::new())?;
    let mcp = refusal(server.handle(listing.clone(), [&run, &run]));
    let listed = server.handle(listing, [&run])?.unwrap_or_default();
    let router = A2aRouter::new(A2aRouterOptions::new())?;
    let message = A2aMessageInput::new()
        .sender("client")
        .recipient("run")
        .payload(json!({}));
    Ok(json!({
        "reserved_subagent": refusal(Fleet::new([Subagent::new("__ish_cancel", "Works.", |_: Map<String, Value>, _: Cancellation| Ok("done"))], FleetOptions::new())),
        "a2a_router": refusal(router.send(message, [&run, &run])),
        "http_server": refusal(HttpServer::new([&run, &run], HttpServerOptionsInit::new().port(0))),
        "fleet": refusal(Fleet::new([worker.clone(), worker], FleetOptions::new())),
        "mcp_server": mcp,
        "registered_after": listed["result"]["tools"].as_array().map_or(0, Vec::len),
    }))
}

fn storage_without_close() -> Result<Value, Error> {
    let store = Persistence::new(PersistenceOptions::new().storage(|_request| Ok(json!({}))))?;
    store.close()?;
    let mut answer = Map::new();
    if let Err(error) = store.flush() {
        answer.insert("after_close".into(), json!(error.code()));
    }
    store.close()?;
    answer.insert("closed_again".into(), json!(true));
    Ok(Value::Object(answer))
}

fn failing_storage_close() -> Result<Value, Error> {
    let closes = Arc::new(Mutex::new(0));
    let counted = closes.clone();
    let store = Persistence::new(
        PersistenceOptions::new()
            .storage(|_request| Ok(json!({})))
            .storage_close(move || {
                *counted.lock().unwrap_or_else(|held| held.into_inner()) += 1;
                Err(Error::new("disk close failed", None, Map::new(), None))
            }),
    )?;
    let mut answer = Map::new();
    if let Err(error) = store.close() {
        answer.insert("code".into(), json!(error.code()));
        answer.insert("message".into(), json!(error.message()));
    }
    if let Err(error) = store.flush() {
        answer.insert("after_close".into(), json!(error.code()));
    }
    store.close()?;
    answer.insert("closed_again".into(), json!(true));
    let calls = *closes.lock().unwrap_or_else(|held| held.into_inner());
    answer.insert("close_calls".into(), json!(calls));
    Ok(Value::Object(answer))
}

fn debug_text_pairs() -> Value {
    let mut answer = AgentRequestLayerResponse::default();
    answer.request = json!([{"name": "conformance-name", "value": "conformance-value"}]);
    let text = format!("{answer:?}");
    json!({"placeholder": text.contains("<redacted>"), "name": text.contains("conformance-name"), "value": text.contains("conformance-value")})
}

/// The error of a run whose model function fails with `error`.
fn raising(error: impl Fn() -> Error + Send + Sync + 'static) -> Error {
    Agent::new()
        .model_handler(move |_request: HostModelRequest, _chunks: ModelChunks| {
            Err::<ModelResponse, Error>(error())
        })
        .run("x")
        .err()
        .expect("the run fails")
}

fn handler_errors() -> Value {
    let base = |message: &'static str, code: &'static str, details: Value| {
        raising(move || {
            let details = details.as_object().cloned().unwrap_or_default();
            IshError::new(message, Some(code), details, None).into()
        })
    };
    let mistyped = base(
        "host refused",
        "interrupted",
        json!({"stop_reason": 7, "extra": "x"}),
    );
    // an error without a message is named by its class; a Rust error's message can always be read
    let unnamed = base("", "job_not_found", json!({"job_id": "job-7"}));
    // the run of the error whose message cannot be read, which Rust has no form for
    base("", "job_not_found", json!({"job_id": "job-7"}));
    let held = crate::host::raw_details(&mistyped.clone().into());
    let kept: Vec<&str> = ["extra", "stop_reason"]
        .into_iter()
        .filter(|name| held.contains_key(*name))
        .collect();
    json!({
        "mistyped": {"code": mistyped.code(), "details": kept},
        "unreadable": "no_such_form",
        "no_message": {"named": unnamed.message().contains("IshError") || unnamed.message().contains("JobNotFoundError")},
    })
}

/// Sends the requests of the probe's four runs; a Rust String holds no surrogate, so no result has a form. The first run's
/// prompt goes to Rust as its escaped text, which is all the others hand it.
fn lone_surrogate() -> Value {
    let refused = crate::leftovers::call_text("agent.request.layer", r#""\ud800""#);
    assert_eq!(refused["ok"], false, "Rust took a lone surrogate");
    let _ = Agent::new()
        .model_handler(|_request: HostModelRequest, _chunks: ModelChunks| {
            Ok::<_, Error>(ModelResponse::new().content("ok"))
        })
        .run("x");
    let call_the_tool = |request: HostModelRequest, _chunks: ModelChunks| {
        let done = request
            .messages
            .last()
            .is_some_and(|message| message.role == "tool");
        let answer = if done {
            ModelResponse::new().content("done")
        } else {
            ModelResponse::new().tool_calls([ToolCall::new()
                .id("call_1")
                .name("look")
                .arguments(Map::from_iter([("a".to_string(), json!("1"))]))])
        };
        Ok::<_, Error>(answer)
    };
    let look = Tool::new(
        "look",
        "Looks.",
        "a: string",
        |_arguments, _cancellation| Ok::<_, Error>("ok"),
    );
    let _ = Agent::new()
        .model_handler(call_the_tool)
        .tools([look])
        .run("x");
    raising(|| IshError::new("failed", None, Default::default(), None).into());
    json!({"request": "no_such_form", "model_answer": "no_such_form", "tool_result": "no_such_form",
        "handler_message": "no_such_form"})
}

fn code_of(result: Result<(), Error>) -> Option<String> {
    result
        .err()
        .and_then(|error| error.code().map(str::to_string))
}

fn model_settings() -> Result<Value, Error> {
    let system = |text: &str| {
        let part = TextPart::new().r#type("text").text(text);
        [ChatMessage::new()
            .role("system")
            .content([ContentPart::from(part)])]
    };
    let name = "openai_chat:gpt-4.1";
    let tool = json!({"name": "lookup", "description": "Look up a word", "parameters": {"type": "object"}});
    let model = Model::new(name)
        .messages(system("from the constructor"))
        .tools([tool]);
    model.generate("first")?;
    let request = ModelGenerateRequest::new().messages(system("from the call"));
    model.generate_with("second", request)?;
    // the provider answers after 20 seconds: only the constructor's timeout ends the call sooner
    let started = std::time::Instant::now();
    let failed = code_of(
        Model::new(name)
            .timeout(0.5)
            .generate("ish-hang-until-cancelled")
            .map(drop),
    );
    let timeout = if started.elapsed() < Duration::from_secs(15) {
        json!(failed)
    } else {
        json!("late")
    };
    let config = json!({"provider": "openai_chat", "name": "gpt-4.1"});
    let refused = code_of(
        Model::new(name)
            .model_config(config)
            .generate("third")
            .map(drop),
    );
    Ok(json!({"timeout": timeout, "model_config": refused}))
}

fn cancelled_calls() -> Result<Value, Error> {
    let stop_model = Cancellation::new();
    let timer = {
        let stop_model = stop_model.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            stop_model.cancel();
        })
    };
    let request = ModelGenerateRequest::new().cancellation(stop_model);
    let model = code_of(
        Model::new("openai_chat:gpt-4.1")
            .generate_with("ish-hang-until-cancelled", request)
            .map(drop),
    );
    timer.join().ok();

    let stop_run = Cancellation::new();
    let graph = Graph::new(GraphOptions::new().entry("stop"))?;
    let stop = stop_run.clone();
    graph.add_node(
        "stop",
        move |_state: Map<String, Value>, _: Cancellation| {
            stop.cancel();
            Ok::<Value, Error>(json!({}))
        },
    )?;
    graph.add_node("after", |_state: Map<String, Value>, _: Cancellation| {
        Ok::<Value, Error>(json!({}))
    })?;
    graph.add_edge("stop", "after")?;
    graph.add_edge("after", "END")?;
    let runner = Workflow::new("cancelled-calls", WorkflowOptions::new())?;
    let request = WorkflowGraphRunRequest::new().cancellation(stop_run);
    let workflow = code_of(runner.run_graph_with(&graph, json!({}), request).map(drop));
    runner.close()?;
    graph.close()?;
    Ok(json!({"model": model, "workflow": workflow}))
}

fn refused_with_a_wait() -> Result<Value, Error> {
    let base_url = format!("{}/refusing", environment("ISH_CONFORMANCE_MOCK_URL"));
    let answer = Agent::new()
        .model_config(json!({"provider": "openai_chat", "name": "gpt-4.1", "base_url": base_url, "api_key": "conformance-test-key", "retry_attempts": 1}))
        .run("x");
    match answer {
        Ok(_) => Ok(json!({"code": null})),
        Err(Error::ModelFailure(error)) => Ok(
            json!({"code": error.code(), "retry_after_seconds": error.details.as_ref().map(|d| d.retry_after_seconds)}),
        ),
        Err(error) => Err(error),
    }
}

fn fleet_store_warnings() -> Result<Value, Error> {
    let folder = environment("ISH_CONFORMANCE_STORAGE_DIR");
    let codes = |name: &str| -> Result<Vec<String>, Error> {
        let path = Path::new(&folder).join(name);
        let options = FleetOptions::new().db_path(path.to_string_lossy());
        let fleet = Fleet::new(Vec::<Subagent>::new(), options)?;
        let codes = fleet.warnings()?.into_iter().map(|warning| warning.code);
        let codes = codes.collect();
        fleet.close()?;
        Ok(codes)
    };
    Ok(json!({"private": codes("private.db")?, "linked": codes("fleet.db")?}))
}

fn run_claim() -> Result<Value, Error> {
    let persistence = Persistence::new(PersistenceOptions::new())?;
    let prepare = || {
        Evaluation::prepare_run_with(
            [EvalCase::new().input("x").id("a")],
            EvalRunPrepareRequest::new()
                .persistence(persistence.clone())
                .run_id("run-1"),
        )
    };
    let release = || {
        Evaluation::release_run_claim_with(
            "run-1",
            EvalRunReleaseRequest::new().persistence(persistence.clone()),
        )
    };
    let abandoned = prepare()?;
    let claimed = match prepare() {
        Ok(run) => {
            run.close()?;
            false
        }
        Err(_) => true,
    };
    let (released, again) = (release()?, release()?);
    prepare()?.close()?;
    abandoned.close()?;
    persistence.close()?;
    Ok(json!({
        "claimed": claimed, "released": released.released, "run_id": released.run_id,
        "released_again": again.released, "prepared_again": true,
    }))
}

fn configuration_calls_nothing() -> Result<Value, Error> {
    let called = Arc::new(Mutex::new(Vec::<String>::new()));
    let (by_the_model, by_the_tool) = (called.clone(), called.clone());
    let look_up = Tool::new(
        "lookup_order",
        "Look up an order by its number.",
        "order: string",
        move |arguments: Map<String, Value>, _: Cancellation| -> Result<String, Error> {
            let order = arguments["order"].as_str().unwrap_or_default();
            let call = format!("lookup_order {order}");
            by_the_tool.lock().unwrap().push(call);
            Ok("shipped".to_string())
        },
    );
    let agent = Agent::new().tools([look_up]).model_handler(
        move |request: HostModelRequest, _: ModelChunks| -> Result<ModelResponse, Error> {
            by_the_model.lock().unwrap().push("model".to_string());
            if request.messages.last().is_some_and(|m| m.role == "tool") {
                return Ok(ModelResponse::new().content("done"));
            }
            let call = ToolCall::new().id("call_1").name("lookup_order");
            let arguments = Map::from_iter([("order".to_string(), json!("A1"))]);
            Ok(ModelResponse::new().tool_calls([call.arguments(arguments)]))
        },
    );
    let configuration = agent.configuration()?;
    let before_the_run = called.lock().unwrap().clone();
    agent.run("Find order A1.")?;
    let called = called.lock().unwrap().clone();
    Ok(json!({
        "tools": configuration.tools, "models": configuration.models, "called": before_the_run, "called_by_a_run": called,
    }))
}

fn pulls() -> Result<Value, Error> {
    let (open, gate) = mpsc::channel::<()>();
    let gate = Mutex::new(gate);
    let agent = Agent::new().model_handler(
        move |_: HostModelRequest, chunks: ModelChunks| -> Result<ModelResponse, Error> {
            chunks.send("a")?;
            let _ = gate.lock().unwrap().recv_timeout(Duration::from_secs(30));
            for text in ["b", "c", "d"] {
                chunks.send(text)?;
            }
            Ok(ModelResponse::new().content("abcd"))
        },
    );
    let runtime = tokio::runtime::Runtime::new().expect("a runtime");
    runtime.block_on(async {
        let stream = agent.stream("x")?;
        let token = |event: StreamEvent| event.event_type == "token";
        while !stream.next_async().await?.is_some_and(token) {}
        let stop = Cancellation::new();
        let waits = AgentStreamAdvanceRequest::new().cancellation(stop.clone());
        let (waited, _) = tokio::join!(stream.next_with_async(waits), async { stop.cancel() });
        let cancelled = match waited {
            Ok(event) => json!(event.map(|event| event.data)),
            Err(error) => json!(error.code()),
        };
        let (first, second, _) = tokio::join!(stream.next_async(), stream.next_async(), async {
            let _ = open.send(());
        });
        let events = [first?, second?, stream.next_async().await?];
        while stream.next_async().await?.is_some() {}
        let content = stream.result()?.content;
        stream.close()?;
        let texts: Vec<Value> = events
            .into_iter()
            .flatten()
            .map(|event| event.data)
            .collect();
        Ok(json!({"cancelled": cancelled, "texts": texts, "content": content}))
    })
}
