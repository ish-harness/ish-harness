//! A handle the SDK stopped referring to (its object was dropped) is released to Rust, which keeps it open while the core still
//! uses it (a session, a stream, an eval run) and closes it after; an explicit `close()` closes at once.

use crate::runtime::native_call;
use crate::types::ModelResponse;
use crate::types::{
    EvalCase, EvalRunFinishRequest, EvalRunPrepareRequest, EvalRunReleaseRequest, TerminalStatus,
};
use crate::{Agent, Context, ContextOptions, Evaluation, Persistence, PersistenceOptions};
use serde_json::json;

/// Whether Rust still knows the context handle `id` (a released handle is refused).
fn open(id: &str) -> bool {
    native_call(
        "context.get",
        &json!({"handle": id, "key": "k"}).to_string(),
    )
    .is_ok()
}

/// Whether the context handle `id` gets closed soon: a released handle closes when its last core user ends (a session ends on a Rust thread of its own).
fn closes(id: &str) -> bool {
    for _ in 0..200 {
        if !open(id) {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    false
}

fn agent_over(context: Context) -> Agent {
    Agent::new()
        .context(context)
        .model_handler(|_, _| Ok(ModelResponse::new().content("done")))
}

#[test]
fn a_stream_of_a_dropped_agent_still_runs_with_its_context() {
    let context = Context::new(ContextOptions::new()).unwrap();
    let id = context.handle_id().unwrap();
    let stream = agent_over(context).stream("go").unwrap(); // the agent and the only other reference are gone
    assert!(
        open(&id),
        "the context was closed while its stream can still be read"
    );
    while stream.next().unwrap().is_some() {}
    assert_eq!(stream.result().unwrap().content, "done");
    drop(stream);
    assert!(closes(&id), "the context outlived the stream that used it");
}

#[test]
fn an_event_stream_of_a_session_works_after_its_agent_and_context_are_dropped() {
    let context = Context::new(ContextOptions::new()).unwrap();
    let id = context.handle_id().unwrap();
    let session = agent_over(context).start_session().unwrap();
    let events = session.events().unwrap();
    assert!(
        open(&id),
        "the context was closed while its session is alive"
    );
    drop(events);
    drop(session);
    assert!(closes(&id));
}

/// A loopback model server: every request is answered with a streamed `done` reply. Returns the base URL.
fn model_server() -> String {
    model_server_that(|| {})
}

/// The loopback model server: every request is answered with a streamed `done` reply once `before_reply` returns.
fn model_server_that(before_reply: impl Fn() + Send + 'static) -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut request = Vec::new();
            let mut byte = [0_u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                if stream.read_exact(&mut byte).is_err() {
                    break;
                }
                request.push(byte[0]);
            }
            let length = String::from_utf8_lossy(&request)
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            let mut body = vec![0_u8; length];
            let _ = stream.read_exact(&mut body);
            before_reply();
            let text = json!({"choices": [{"index": 0, "delta": {"role": "assistant", "content": "done"}}]});
            let end = json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}});
            let body = format!("data: {text}\n\ndata: {end}\n\ndata: [DONE]\n\n");
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    format!("http://{address}/v1")
}

#[test]
fn a_session_prompted_after_its_agent_and_context_are_unreachable_still_works() {
    let base_url = model_server();
    let context = Context::new(ContextOptions::new()).unwrap();
    let id = context.handle_id().unwrap();
    // a session turn is served by Rust's own model: the agent is a temporary, so only the session can reach it
    let session = Agent::new()
        .context(context)
        .model_config(json!({"provider": "openai_chat", "name": "fixture", "base_url": base_url, "api_key": "fixture", "retry_attempts": 0}))
        .start_session()
        .unwrap();
    assert!(
        open(&id),
        "the context was closed while its session is alive"
    );
    for _ in 0..2 {
        let stream = session.prompt("go").unwrap();
        while stream.next().unwrap().is_some() {}
        assert_eq!(stream.result().unwrap().content, "done");
        assert!(open(&id));
    }
    drop(session);
    assert!(closes(&id), "the context outlived the session that used it");
}

#[test]
fn an_eval_run_works_after_its_persistence_is_dropped() {
    let persistence = Persistence::new(PersistenceOptions::new()).unwrap();
    let id = persistence.handle_id().unwrap();
    let run = Evaluation::prepare_run_with(
        [EvalCase::new().input("x").id("a")],
        EvalRunPrepareRequest::new()
            .persistence(persistence) // the only reference left is the one the run keeps
            .run_id("run-1"),
    )
    .unwrap();
    // finishing a persisted run as failed releases its claim through the persistence handle
    let finished = run
        .finish_with(EvalRunFinishRequest::new().status(TerminalStatus::FAILED))
        .unwrap();
    assert_eq!(finished.released, Some(true));
    drop(run);
    assert!(
        native_call("persistence.info", &json!({"handle": id}).to_string()).is_err(),
        "the persistence outlived the run that used it"
    );
}

#[test]
fn closing_a_context_a_session_uses_takes_effect_at_once() {
    let base_url = model_server();
    let context = Context::new(ContextOptions::new()).unwrap();
    let id = context.handle_id().unwrap();
    let session = Agent::new()
        .context(context.clone())
        .model_config(json!({"provider": "openai_chat", "name": "fixture", "base_url": base_url, "api_key": "fixture", "retry_attempts": 0}))
        .start_session()
        .unwrap();
    assert!(open(&id));
    context.close().unwrap();
    assert!(!open(&id), "an explicit close waited for the session");
    assert!(context.handle_id().is_err());
    drop(session);
}

#[test]
fn a_sessions_prompt_stream_and_event_stream_are_read_to_the_end_after_the_session_is_dropped() {
    let base_url = model_server();
    let session = Agent::new()
        .model_config(json!({"provider": "openai_chat", "name": "fixture", "base_url": base_url, "api_key": "fixture", "retry_attempts": 0}))
        .start_session()
        .unwrap();
    let events = session.events().unwrap();
    let stream = session.prompt("go").unwrap();
    let id = session.handle_id().unwrap();
    drop(session); // the last SDK reference: its handle is released now; only the two streams keep the session open
    assert!(
        session_open(&id),
        "the session closed while its streams can still be read"
    );
    while stream.next().unwrap().is_some() {}
    assert_eq!(stream.result().unwrap().content, "done");
    drop(stream);
    let mut kinds = Vec::new();
    while let Some(event) = events.next().unwrap() {
        let kind = serde_json::to_value(&event.kind).unwrap();
        kinds.push(kind.clone());
        if kind == json!("turn_end") {
            break;
        }
    }
    assert_eq!(kinds.last(), Some(&json!("turn_end")), "{kinds:?}");
    assert!(!kinds.contains(&json!("session_closed")), "{kinds:?}");
    drop(events);
    // Only a handle the SDK released closes when its last core user ends: this proves the drop above released it.
    let mut closed = false;
    for _ in 0..200 {
        if !session_open(&id) {
            closed = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    assert!(closed, "the session outlived the streams that used it");
}

/// A session released by its handle (its last SDK reference was dropped) stays alive until its running turn's prompt stream is
/// read to the end, closed or released. The model holds its reply, so the turn is still running when the session is dropped:
/// Rust still has the session then, the stream is read to its end once the reply is let go, and the session closes when the
/// stream is closed.
#[test]
fn a_session_dropped_while_its_turn_runs_stays_open_until_its_prompt_stream_is_read_to_the_end() {
    use std::sync::{mpsc, Mutex};
    use std::time::{Duration, Instant};
    let (asked, arrived) = mpsc::channel::<()>();
    let (release, released) = mpsc::channel::<()>();
    let (asked, released) = (Mutex::new(asked), Mutex::new(released));
    let base_url = model_server_that(move || {
        let _ = asked.lock().unwrap().send(());
        let _ = released
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(60));
    });
    let session = Agent::new()
        .model_config(json!({"provider": "openai_chat", "name": "fixture", "base_url": base_url, "api_key": "fixture", "retry_attempts": 0}))
        .start_session()
        .unwrap();
    let id = session.handle_id().unwrap();
    let stream = session.prompt("go").unwrap();
    arrived
        .recv_timeout(Duration::from_secs(20))
        .expect("the turn never reached the model");
    drop(session); // the last SDK reference: its handle is released now; only the running turn keeps the session open
    assert!(
        session_open(&id),
        "the session closed under its running turn"
    );
    release.send(()).unwrap();
    while stream.next().unwrap().is_some() {}
    assert_eq!(stream.result().unwrap().content, "done");
    stream.close().unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    while session_open(&id) {
        assert!(
            Instant::now() < deadline,
            "the session stayed open after its turn's stream was read and closed"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Whether Rust still knows the session handle `id` (a closed session is refused).
fn session_open(id: &str) -> bool {
    native_call("session.config", &json!({"handle": id}).to_string()).is_ok()
}

#[test]
fn a_released_run_claim_lets_the_run_id_be_prepared_again() {
    let persistence = Persistence::new(PersistenceOptions::new()).unwrap();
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
        .unwrap()
    };
    let _abandoned = prepare().unwrap();
    assert!(prepare().is_err(), "a claimed run was prepared twice");
    let released = release();
    assert!(released.released);
    assert_eq!(released.run_id, "run-1");
    assert!(!release().released, "nothing is claimed any more");
    prepare().unwrap();
}
