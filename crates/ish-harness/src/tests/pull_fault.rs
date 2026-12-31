//! An error from a pull in the loop over a stream (the pull operation itself fails, not the run) is surfaced once and ends the
//! loop, the close's failure as its cause. A stream released by its id is refused at the loop's turn, as in every SDK.

use crate::errors::Error;
use crate::runtime::{native_call, Pulls};
use crate::types::ModelResponse;
use crate::{Agent, AgentStream, ModelChunks};
use serde_json::json;

fn agent() -> Agent {
    Agent::new().model_handler(
        |_request: crate::types::HostModelRequest,
         _chunks: ModelChunks|
         -> Result<ModelResponse, Error> { Ok(ModelResponse::new().content("done")) },
    )
}

/// Releases Rust's side of the stream, behind the SDK's back.
fn release(stream: &AgentStream) {
    let id = stream.native_handle().unwrap();
    native_call("handle.close", &json!({"handle": id}).to_string()).unwrap();
}

/// The turn of a released stream is Rust's `stream_closed`: nothing is pulled and nothing closed, so there is no cause.
fn assert_refused_once(failures: &[Error], stream: &AgentStream) {
    assert_eq!(failures.len(), 1, "the loop surfaced {failures:?}");
    assert_eq!(failures[0].code(), Some("stream_closed"));
    assert!(std::error::Error::source(&failures[0]).is_none());
    let error = stream
        .result()
        .expect_err("the result of a released stream");
    assert_eq!(error.code(), Some("stream_closed"), "{error}");
    // closing it says so once, and then nothing
    let refused = stream.close().expect_err("the close of a released stream");
    assert_eq!(refused.code(), Some("stream_closed"), "{refused}");
    stream.close().unwrap();
}

#[test]
fn a_loop_over_a_released_stream_is_rusts_refusal_and_nothing_else() {
    let name = "a_loop_over_a_released_stream_is_rusts_refusal_and_nothing_else";
    let written = warnings_of(name, || {
        let stream = agent().stream("x").unwrap();
        release(&stream);
        // At most five items: a loop that keeps pulling after the error would never end.
        let failures: Vec<Error> = stream.clone().take(5).filter_map(Result::err).collect();
        assert_refused_once(&failures, &stream);
    });
    if let Some(written) = written {
        assert_eq!(written.matches(UNHEARD).count(), 0, "{written}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_async_loop_over_a_released_stream_is_rusts_refusal() {
    let stream = agent().stream_async("x").await.unwrap();
    release(&stream);
    let items: Vec<_> =
        futures::StreamExt::collect(futures::StreamExt::take(stream.clone(), 5)).await;
    let failures: Vec<Error> = items.into_iter().filter_map(Result::err).collect();
    tokio::task::spawn_blocking(move || assert_refused_once(&failures, &stream))
        .await
        .unwrap();
}

/// A pull that fails (an operation Rust does not have) and a close that fails too.
fn assert_carries_the_closes_failure(error: Error) {
    assert_eq!(error.code(), Some("invalid_argument"), "{error}");
    let cause = std::error::Error::source(&error).expect("the close's failure as the cause");
    assert!(cause.to_string().contains("no.such.close"), "{cause}");
}

#[test]
fn a_failed_loop_pull_carries_the_closes_failure() {
    let stream = agent().stream("x").unwrap();
    let id = stream.native_handle().unwrap();
    let pulled = Pulls::new("no.such.operation")
        .loop_next::<u64>(&id, || native_call("no.such.close", "{}").map(drop));
    assert_carries_the_closes_failure(pulled.unwrap_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_async_loop_pull_carries_the_closes_failure() {
    let stream = agent().stream_async("x").await.unwrap();
    let id = stream.native_handle().unwrap();
    let pulled = Pulls::new("no.such.operation")
        .loop_next_async::<u64>(Ok(id), || native_call("no.such.close", "{}").map(drop))
        .await;
    assert_carries_the_closes_failure(pulled.unwrap_err());
}

/// An event the loop cannot decode (a stream of numbers has no such event) closes the stream before its error is handed on.
#[test]
fn a_loop_closes_the_stream_before_it_hands_on_an_event_it_cannot_decode() {
    let stream = agent().stream("x").unwrap();
    let id = stream.native_handle().unwrap();
    let pulls = Pulls::new("agent.stream.advance");
    let closes = std::cell::Cell::new(0);
    let pulled = pulls.loop_next::<u64>(&id, || {
        closes.set(closes.get() + 1);
        stream.close()
    });
    assert!(pulled.is_err());
    assert_eq!(closes.get(), 1);
    assert!(pulls.next::<crate::types::StreamEvent>(&id, None).is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_async_loop_closes_the_stream_before_it_hands_on_an_event_it_cannot_decode() {
    let stream = agent().stream_async("x").await.unwrap();
    let id = stream.native_handle().unwrap();
    let pulls = Pulls::new("agent.stream.advance");
    let closes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (counted, held) = (closes.clone(), stream.clone());
    let pulled = pulls
        .loop_next_async::<u64>(Ok(id.clone()), move || {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            held.close()
        })
        .await;
    assert!(pulled.is_err());
    assert_eq!(closes.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(pulls
        .next_async::<crate::types::StreamEvent>(id, None)
        .await
        .is_err());
}

/// What `part` of the test `name` wrote to stderr, run in a process of its own: where the core's warnings go. None
/// in that process, once the part has run.
pub(super) fn warnings_of(name: &str, part: impl FnOnce()) -> Option<String> {
    if std::env::var_os("ISH_TEST_WARNING_CHILD").is_some() {
        part();
        return None;
    }
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([name, "--nocapture"])
        .env("ISH_TEST_WARNING_CHILD", "1")
        .output()
        .unwrap();
    let written = String::from_utf8_lossy(&child.stderr).into_owned();
    assert!(child.status.success(), "{written}");
    Some(written)
}

pub(super) const UNHEARD: &str = "ish: warning: an error nobody was waiting for";

/// A notice has no caller: an unreadable one is told to the warnings and fails no call.
#[test]
fn an_unreadable_cancel_notice_is_a_warning() {
    let written = warnings_of("an_unreadable_cancel_notice_is_a_warning", || {
        let session = crate::runtime::Session::new(Default::default(), None, Vec::new());
        crate::runtime::read_cancel_request(&session, "not json");
        assert!(session.failure(u64::MAX).is_none());
    });
    if let Some(written) = written {
        assert_eq!(written.matches(UNHEARD).count(), 1, "{written}");
    }
}

/// The loop's event cannot be decoded and the close of its stream fails too: the caller gets `decode_failed`, the
/// stream is closed once and the close's failure is a warning.
#[test]
fn a_failed_close_after_an_event_that_cannot_be_decoded_is_a_warning() {
    let name = "a_failed_close_after_an_event_that_cannot_be_decoded_is_a_warning";
    let written = warnings_of(name, || {
        let stream = agent().stream("x").unwrap();
        let id = stream.native_handle().unwrap();
        let closes = std::cell::Cell::new(0);
        let pulled = Pulls::new("agent.stream.advance").loop_next::<u64>(&id, || {
            closes.set(closes.get() + 1);
            stream.close()?;
            crate::runtime::native_call("no.such.operation", "{}").map(drop)
        });
        assert_eq!(pulled.unwrap_err().code(), Some("decode_failed"));
        assert_eq!(closes.get(), 1);
    });
    if let Some(written) = written {
        assert_eq!(written.matches(UNHEARD).count(), 1, "{written}");
    }
}

/// A failure answer that cannot be read is the catalogue's `envelope_malformed`, never a panic.
#[test]
fn a_failure_that_cannot_be_read_is_an_error() {
    let answer = r#"{"ok":false,"error":"refused","cause":5}"#.to_string();
    let refused = crate::runtime::decode_envelope(Some(answer)).expect_err("unreadable");
    assert_eq!(refused.code(), Some("envelope_malformed"));
}

/// A function that supplies no host model sends no `host_model`, as in every SDK.
#[test]
fn a_member_without_a_host_model_leaves_the_fact_out() {
    let fact = |model| crate::agent::function("hook", &Some(()), model).expect("given");
    assert_eq!(fact(false), json!({"member": "hook"}));
    assert_eq!(fact(true), json!({"member": "hook", "host_model": true}));
}
