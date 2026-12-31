//! Behaviour of the generated Rust SDK against the in-process core.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_harness::errors::Error;
use ish_harness::types::{
    AgentRunRequest, ChatMessage, ContextSetRequest, EvalAssertRequest, HostModelRequest,
    ModelResponse, ToolCall,
};
use ish_harness::*;
use serde_json::{json, Map, Value as Json};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

#[test]
fn a_static_call_returns_its_answer() {
    let masked = Security::sanitize("mail me at a@b.c").unwrap();
    assert!(!masked.is_empty());
}

/// Rust reads an empty list of expected calls as "none is expected"; a caller that names no expectation gives no list.
#[test]
fn an_empty_list_that_means_something_is_said() {
    let checked = |request: EvalAssertRequest| {
        Evaluation::assert_case_with("done", request.tools_called(["search"]))
            .unwrap()
            .passed
    };
    assert!(checked(EvalAssertRequest::new()));
    assert!(!checked(
        EvalAssertRequest::new().expected_tool_sequence(Vec::<String>::new())
    ));
}

#[test]
fn a_handle_is_made_when_it_is_constructed_and_closing_twice_is_fine() {
    let scratch = Scratchpad::new(ScratchpadOptions::new()).unwrap();
    scratch.set("k", json!(1)).unwrap();
    assert_eq!(scratch.get("k").unwrap().value, json!(1));
    scratch.close().unwrap();
    scratch.close().unwrap();
    let error = scratch.get("k").unwrap_err();
    assert_eq!(error.code(), Some("handle_closed"));
}

/// 2^53 + 1 has no exact double: it goes to Rust in a request and comes back in its answer as the same integer.
#[test]
fn an_integer_above_2_to_the_53_round_trips_exactly() {
    let context = Context::new(ContextOptions::new()).unwrap();
    context.set("n", 9007199254740993_i64).unwrap();
    let value = context.get("n").unwrap().unwrap().value;
    assert_eq!(value.to_string(), "9007199254740993");
    context.close().unwrap();
}

#[test]
fn rust_refuses_a_non_finite_number() {
    let request = AgentRunRequest::new().timeout(f64::NAN);
    let error = Agent::new().run_with("hi", request).unwrap_err();
    assert_eq!(error.code(), Some("invalid_argument"));
}

#[test]
fn a_text_is_sent_as_it_is_whatever_it_looks_like() {
    let context = Context::new(ContextOptions::new()).unwrap();
    for text in [
        "\0ish:NaN\0",
        "\0ish:+Inf\0",
        "\0ish:-Inf\0",
        "\0ish:invalid\0",
        "1e+9001",
        "\"1e+9002\" \\ 1e+9003",
    ] {
        let value = Json::Object([(text.to_string(), json!([text]))].into_iter().collect());
        context.set(text, value.clone()).unwrap();
        assert_eq!(context.get(text).unwrap().unwrap().value, value);
        for number in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            // a value cannot hold one; a typed member beside the text can
            let request = ContextSetRequest::new().timestamp(number);
            let error = context.set_with(text, value.clone(), request).unwrap_err();
            assert_eq!(error.code(), Some("invalid_argument"), "{error}");
        }
    }
    context.close().unwrap();
}

#[tokio::test]
async fn the_async_form_matches_the_blocking_form() {
    let blocking = Security::sanitize("abc").unwrap();
    let asynchronous = Security::sanitize_async("abc").await.unwrap();
    assert_eq!(blocking, asynchronous);
}

fn echo(arguments: Map<String, Json>, _: Cancellation) -> Result<Json, Error> {
    Ok(json!({"echoed": arguments.get("text")}))
}

fn host_model(
    calls: Arc<AtomicUsize>,
) -> impl Fn(HostModelRequest, ModelChunks) -> Result<ModelResponse, Error> + Send + Sync + 'static
{
    move |request, _chunks| {
        let n = calls.fetch_add(1, Ordering::SeqCst);
        let answered = request
            .messages
            .iter()
            .any(|m: &ChatMessage| m.role == "tool");
        if n == 0 && !answered {
            let call: ToolCall = serde_json::from_value(
                json!({"id": "call_1", "name": "echo", "arguments": {"text": "hi"}}),
            )
            .unwrap();
            return Ok(ModelResponse::new().tool_calls([call]));
        }
        Ok(ModelResponse::new().content("done"))
    }
}

#[test]
fn an_agent_run_serves_host_tools_and_a_host_model() {
    let calls = Arc::new(AtomicUsize::new(0));
    let tool = Tool::new("echo", "Echo.", "text: string", echo);
    let agent = Agent::new()
        .tools([&tool])
        .model_handler(host_model(calls.clone()));
    let result = agent.run("go").unwrap();
    assert_eq!(result.content, "done");
    assert!(calls.load(Ordering::SeqCst) >= 2);
}

#[test]
fn a_failing_host_tool_reports_its_own_message() {
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = seen.clone();
    let results = seen.clone();
    let fail = Tool::new(
        "echo",
        "Echo.",
        "text: string",
        |_: Map<String, Json>, _: Cancellation| -> Result<Json, Error> {
            Err(Error::new(
                "the tool failed",
                None,
                serde_json::Map::new(),
                None,
            ))
        },
    );
    let agent = Agent::new()
        .tools([&fail])
        .model_handler(move |request, _| {
            for message in request.messages.iter().filter(|m| m.role == "tool") {
                let text: String = message
                    .content
                    .iter()
                    .flatten()
                    .filter_map(|part| match part {
                        ish_harness::types::ContentPart::TextPart(text) => Some(text.text.clone()),
                        _ => None,
                    })
                    .collect();
                sink.lock().unwrap().push(text);
            }
            if seen.lock().unwrap().is_empty() {
                let call: ToolCall = serde_json::from_value(
                    json!({"id": "c", "name": "echo", "arguments": {"text": "hi"}}),
                )
                .unwrap();
                return Ok(ModelResponse::new().tool_calls([call]));
            }
            Ok(ModelResponse::new().content("done"))
        });
    agent.run("go").unwrap();
    let results = results.lock().unwrap();
    assert!(
        results.iter().any(|text| text.contains("the tool failed")),
        "the model was not told the tool's message: {results:?}"
    );
}

#[test]
fn an_agent_stream_iterates_events_and_returns_the_result() {
    let agent = Agent::new().model_handler(|_, _| Ok(ModelResponse::new().content("streamed")));
    let stream = agent.stream("go").unwrap();
    let mut events = 0;
    while let Some(_event) = stream.next().unwrap() {
        events += 1;
    }
    assert!(events > 0);
    assert_eq!(stream.result().unwrap().content, "streamed");
}

#[test]
fn an_error_is_its_class_with_typed_details() {
    let error = Error::new(
        "over budget",
        Some("budget_exceeded"),
        serde_json::Map::new(),
        None,
    );
    assert!(matches!(error, Error::BudgetExceeded(_)));
    assert_eq!(error.code(), Some("budget_exceeded"));
    assert_eq!(error.message(), "over budget");
}

#[test]
fn a_code_outside_the_catalogue_is_kept_with_its_message() {
    let error = Error::new("other", Some("no_such_code"), serde_json::Map::new(), None);
    assert_eq!(error.code(), Some("no_such_code"));
    assert_eq!(error.message(), "other");
    assert!(matches!(error, Error::Ish(_)));
}

#[test]
fn cancellation_notifies_waiters() {
    let cancel = Cancellation::new();
    let trigger = cancel.clone();
    let handle = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(50));
        trigger.cancel();
    });
    assert!(cancel.wait(Some(10.0)).unwrap());
    handle.join().unwrap();
}

#[test]
fn a_cancelled_poll_ends_with_rusts_stream_cancelled() {
    let bus = EventBus::new(EventBusOptions::new()).unwrap();
    let subscription = bus.subscribe("*").unwrap();
    let cancel = Cancellation::new();
    let trigger = cancel.clone();
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(100));
        trigger.cancel();
    });
    let error = bus
        .poll_with(
            subscription,
            ish_harness::types::EventsPollRequest::new()
                .wait_ms(10_000)
                .cancellation(&cancel),
        )
        .unwrap_err();
    canceller.join().unwrap();
    assert_eq!(error.code(), Some("stream_cancelled"));
}

#[test]
fn a_member_rust_sent_as_null_is_written_back_as_null_and_an_absent_one_stays_absent() {
    use ish_harness::types::DataObjectGetResponse;
    let response: DataObjectGetResponse =
        serde_json::from_value(json!({"text": null, "data": "YWJj"})).unwrap();
    assert_eq!(response.text, None);
    assert_eq!(
        serde_json::to_value(&response).unwrap(),
        json!({"text": null, "data": "YWJj"})
    );
    let absent: DataObjectGetResponse = serde_json::from_value(json!({"data": "YWJj"})).unwrap();
    assert_eq!(
        serde_json::to_value(&absent).unwrap(),
        json!({"data": "YWJj"})
    );
    let mut set = response.clone();
    set.text = Some("hi".into());
    assert_eq!(
        serde_json::to_value(&set).unwrap(),
        json!({"text": "hi", "data": "YWJj"})
    );
}

#[test]
fn a_filled_member_is_never_shown_by_debug_or_serialisation() {
    let status: ish_harness::types::ControlPlaneStatus = serde_json::from_value(json!({
        "handle": "control_plane_secret",
        "host": "127.0.0.1",
        "port": 1,
        "address": "127.0.0.1:1",
        "url": "http://127.0.0.1:1",
        "running": true,
        "uptime_seconds": 0.5
    }))
    .unwrap();
    assert!(!format!("{status:?}").contains("control_plane_secret"));
    assert!(!serde_json::to_string(&status)
        .unwrap()
        .contains("control_plane_secret"));
}

#[test]
fn a_member_the_class_carries_reaches_the_call_when_the_request_does_not_set_it() {
    // the url is the class's: the call must reach the remote (and fail there), not refuse the request for lacking a url
    let remote = RemoteAgent::new().url("http://127.0.0.1:1/");
    let error = remote.run("hello").expect_err("nothing listens there");
    assert!(
        !error.message().contains("requires url"),
        "the class's url was not sent: {}",
        error.message()
    );
}

#[test]
fn an_extra_key_is_sent_as_given_and_reaches_rusts_request() {
    use ish_harness::types::PlanStepUpdate;
    let plan = Plan::new().unwrap();
    // `extra` is sent as a member of the value: Rust writes its keys beside the known ones and refuses a collision
    let step = |key: &str| {
        let mut step = PlanStepUpdate::new().id("s1").title("t");
        step.extra.insert(key.into(), json!("x"));
        step
    };
    plan.update_steps([step("caller_member")]).unwrap();
    let error = plan
        .update_steps([step("title")])
        .expect_err("a key of extra that is a known member is refused");
    assert_eq!(error.code(), Some("invalid_argument"));
}

#[test]
fn members_no_type_member_knows_are_written_back_where_they_were_and_are_not_extra() {
    use ish_harness::types::PlanStepUpdate;
    let step: PlanStepUpdate =
        serde_json::from_value(json!({"id": "s1", "key": "k", "extra": {"value": 1}})).unwrap();
    assert_eq!(step.extra.get("key"), None);
    assert_eq!(step.extra.get("value"), Some(&json!(1)));
    let sent = serde_json::to_value(&step).unwrap();
    assert_eq!(sent["key"], json!("k"));
    assert_eq!(sent["extra"], json!({"value": 1}));
}

#[test]
fn a_null_extra_read_from_json_is_no_extra() {
    use ish_harness::types::PlanStepUpdate;
    let step: PlanStepUpdate =
        serde_json::from_value(json!({"id": "s1", "title": "t", "extra": null})).unwrap();
    assert!(step.extra.is_empty());
    Plan::new().unwrap().update_steps([step]).unwrap();
}

#[test]
fn the_host_members_of_a_request_are_unset_until_given() {
    let request = AgentRunRequest::new();
    assert!(request.tools.is_none());
    assert!(request.subagents.is_none());
    assert!(request.workflows.is_none());
    assert!(request.persistence_hooks.is_none());
    let tool = Tool::new("echo", "Echo.", "text: string", echo);
    assert_eq!(
        AgentRunRequest::new().tools([&tool]).tools.map(|t| t.len()),
        Some(1)
    );
}

#[test]
fn an_async_tool_and_an_async_subagent_are_async() {
    assert!(AsyncTool.is_async());
    assert!(AsyncSubagent.is_async());
}

#[test]
fn the_ish_error_takes_the_message_code_details_and_cause_like_the_error() {
    let error = ish_harness::errors::IshError::new("plain", None, serde_json::Map::new(), None);
    assert_eq!(error.message(), "plain");
    assert_eq!(error.code(), None);
    assert!(error.raw_details().unwrap().is_empty());
}
