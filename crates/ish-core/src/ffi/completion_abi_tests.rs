//! The completion mode through the exported C ABI.

use super::c_api::*;
use super::completion::*;
use super::{ish_ffi_free, IshCancellationToken, IshCompletionCallback};
use serde_json::{json, Value};
use std::ffi::{CStr, CString};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::raw::{c_char, c_void};
use std::sync::{mpsc, Arc, Barrier, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// Completer threads started by [`complete_from_thread`]. A test joins them with
/// [`join_completers`] so an assertion that fails on one of them fails the test instead of being
/// swallowed with the detached thread.
static COMPLETERS: Mutex<Vec<JoinHandle<()>>> = Mutex::new(Vec::new());

fn join_completers() {
    let threads: Vec<_> = std::mem::take(&mut *COMPLETERS.lock().unwrap());
    for thread in threads {
        thread.join().expect("a completer thread panicked");
    }
}

/// Completes every request from a fresh thread through the exported C functions.
unsafe extern "C" fn complete_from_thread(
    id: u64,
    name: *const c_char,
    _args: *const c_char,
    user_data: *mut c_void,
) {
    let name = CStr::from_ptr(name).to_string_lossy().into_owned();
    let delay = user_data as usize as u64;
    if id == 0 {
        return;
    }
    let thread = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(delay));
        let status = unsafe {
            if name.ends_with("fails") {
                ish_ffi_callback_fail(id, c"tool exploded".as_ptr())
            } else {
                ish_ffi_callback_complete(id, c"{\"echoed\":true}".as_ptr())
            }
        };
        assert_eq!(status, COMPLETION_OK);
    });
    COMPLETERS.lock().unwrap().push(thread);
}

fn envelope(response: *mut c_char) -> Value {
    let text = unsafe { CStr::from_ptr(response).to_string_lossy().into_owned() };
    unsafe { ish_ffi_free(response) };
    serde_json::from_str(&text).unwrap()
}

fn call(request: &Value, notify: IshCompletionCallback, delay: usize) -> Value {
    let request = CString::new(request.to_string()).unwrap();
    let out = envelope(unsafe {
        ish_ffi_call_with_completion_handlers(
            request.as_ptr(),
            Some(notify),
            delay as *mut c_void,
            std::ptr::null(),
        )
    });
    join_completers();
    out
}

fn mcp_request(tool: &str) -> Value {
    let created: Value =
        serde_json::from_str(&crate::ffi::ish_invoke_json("mcp.server.create", "{}")).unwrap();
    let handle = created["data"]["handle"].as_str().unwrap().to_owned();
    for name in ["echo", "fails"] {
        let out = crate::ffi::ish_invoke_json(
            "mcp.server.register",
            &json!({"handle": handle, "kind": "tool", "descriptor": {"name": name}, "has_handler": true})
                .to_string(),
        );
        assert!(out.contains("\"ok\":true"), "{out}");
    }
    json!({"operation": "mcp.server.handle", "payload": {
        "request": {"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":tool,"arguments":{}}},
        "handle": handle,
    }})
}

#[test]
fn a_completion_call_resolves_handlers_completed_from_other_threads() {
    let out = call(&mcp_request("echo"), complete_from_thread, 10);
    assert_eq!(out["ok"], true, "{out}");
    assert!(out["data"].to_string().contains("echoed"), "{out}");
    let failed = call(&mcp_request("fails"), complete_from_thread, 0);
    assert_eq!(failed["ok"], true, "{failed}");
    assert!(
        failed["data"].to_string().contains("tool exploded"),
        "{failed}"
    );
    let missing = unsafe {
        ish_ffi_call_with_completion_handlers(
            std::ptr::null(),
            None,
            std::ptr::null_mut(),
            std::ptr::null(),
        )
    };
    assert_eq!(envelope(missing)["ok"], false);
}

#[test]
fn completing_unknown_ids_and_bad_strings_is_a_status_code() {
    unsafe {
        assert_eq!(
            ish_ffi_callback_complete(u64::MAX, c"1".as_ptr()),
            COMPLETION_UNKNOWN_ID
        );
        assert_eq!(
            ish_ffi_callback_fail(u64::MAX, c"x".as_ptr()),
            COMPLETION_UNKNOWN_ID
        );
        assert_eq!(ish_ffi_callback_cancel(u64::MAX), COMPLETION_UNKNOWN_ID);
        assert_eq!(
            ish_ffi_callback_complete(1, std::ptr::null()),
            COMPLETION_INVALID_ARGUMENT
        );
        let bad = [0xffu8, 0];
        assert_eq!(
            ish_ffi_callback_complete(1, bad.as_ptr() as *const c_char),
            COMPLETION_INVALID_ARGUMENT
        );
    }
}

#[test]
fn the_agent_tool_trampoline_maps_completions_to_tool_status() {
    let host = CompletionHost {
        notify: complete_from_thread,
        user_data: 5,
        token: None,
        timeout: None,
        closed: tokio_util::sync::CancellationToken::new(),
        inflight: Default::default(),
        answers_failures: false,
    };
    for (tool, status, text) in [
        ("echo", 0, "{\"echoed\":true}"),
        ("fails", 1, "tool exploded"),
    ] {
        let mut result = std::ptr::null();
        let name = CString::new(tool).unwrap();
        let status_out = unsafe {
            tool_trampoline(
                name.as_ptr(),
                c"{}".as_ptr(),
                &mut result,
                &host as *const CompletionHost as *mut c_void,
            )
        };
        assert_eq!(status_out, status);
        assert_eq!(unsafe { CStr::from_ptr(result) }.to_str().unwrap(), text);
        unsafe { tool_trampoline_release(result, std::ptr::null_mut()) };
        join_completers();
    }
}

#[test]
fn a_stream_handler_failure_reported_on_the_token_is_a_stream_handler_failed_error() {
    unsafe extern "C" fn fail_on_event(event: *const c_char, user_data: *mut c_void) {
        assert!(!event.is_null());
        ish_ffi_cancellation_token_fail(
            user_data as *const IshCancellationToken,
            c"on_event raised".as_ptr(),
        );
        // The first report wins.
        ish_ffi_cancellation_token_fail(
            user_data as *const IshCancellationToken,
            c"second".as_ptr(),
        );
    }
    unsafe extern "C" fn no_tools(_: u64, _: *const c_char, _: *const c_char, _: *mut c_void) {}
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut request = Vec::new();
        let mut buffer = [0u8; 4096];
        while !request.windows(4).any(|w| w == b"\r\n\r\n") {
            let read = stream.read(&mut buffer).unwrap_or(0);
            if read == 0 {
                break;
            }
            request.extend_from_slice(&buffer[..read]);
        }
        let chunk = json!({"choices": [{"index": 0, "delta": {"content": "hi"}}]});
        let body = format!("data: {chunk}\n\ndata: [DONE]\n\n");
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
    });
    let token = ish_ffi_cancellation_token_new();
    let payload = CString::new(
        json!({
            "name": "stream_failure",
            "instructions": "s",
            "user_prompt": "p",
            "model_config": {"provider": "openai_chat", "name": "fixture",
                      "base_url": format!("http://{address}/v1"), "api_key": "fixture"},
        })
        .to_string(),
    )
    .unwrap();
    let out = envelope(unsafe {
        ish_ffi_agent_stream_completion_v2(
            payload.as_ptr(),
            Some(fail_on_event),
            Some(no_tools),
            token as *mut c_void,
            token,
            0,
            0,
        )
    });
    unsafe { ish_ffi_cancellation_token_free(token) };
    let _ = server.join();
    assert_eq!(out["ok"], false, "{out}");
    assert_eq!(out["code"], "stream_handler_failed", "{out}");
    assert_eq!(
        out["error"], "StreamHandlerFailed: on_event raised",
        "{out}"
    );
}

#[test]
fn host_served_events_come_one_at_a_time_and_a_failed_one_is_stream_handler_failed() {
    /// Completes the first `__ish_event` request and fails the second; counts the events.
    unsafe extern "C" fn serve_events(
        id: u64,
        name: *const c_char,
        args: *const c_char,
        user_data: *mut c_void,
    ) {
        let name = CStr::from_ptr(name).to_string_lossy().into_owned();
        if id == 0 || name != EVENT_HANDLER {
            return;
        }
        let event: Value = serde_json::from_str(&CStr::from_ptr(args).to_string_lossy()).unwrap();
        assert!(event["event_type"].is_string(), "{event}");
        let seen = &*(user_data as *const std::sync::atomic::AtomicUsize);
        let count = seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let thread = std::thread::spawn(move || {
            let status = unsafe {
                if count == 0 {
                    ish_ffi_callback_complete(id, c"null".as_ptr())
                } else {
                    ish_ffi_callback_fail(
                        id,
                        c"{\"type\":\"ValueError\",\"message\":\"consumer broke\"}".as_ptr(),
                    )
                }
            };
            assert_eq!(status, COMPLETION_OK);
        });
        COMPLETERS.lock().unwrap().push(thread);
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut request = Vec::new();
        let mut buffer = [0u8; 4096];
        while !request.windows(4).any(|w| w == b"\r\n\r\n") {
            let read = stream.read(&mut buffer).unwrap_or(0);
            if read == 0 {
                break;
            }
            request.extend_from_slice(&buffer[..read]);
        }
        let chunk = json!({"choices": [{"index": 0, "delta": {"content": "hi"}}]});
        let body = format!("data: {chunk}\n\ndata: {chunk}\n\ndata: [DONE]\n\n");
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
    });
    let payload = CString::new(
        json!({
            "name": "host_events",
            "instructions": "s",
            "user_prompt": "p",
            "model_config": {"provider": "openai_chat", "name": "fixture",
                      "base_url": format!("http://{address}/v1"), "api_key": "fixture"},
        })
        .to_string(),
    )
    .unwrap();
    let seen = std::sync::atomic::AtomicUsize::new(0);
    // No token: the run makes its own to report the failing handler on.
    let out = envelope(unsafe {
        ish_ffi_agent_run_completion_v2(
            payload.as_ptr(),
            Some(serve_events),
            &seen as *const _ as *mut c_void,
            std::ptr::null(),
            0,
            HANDLER_EVENT,
        )
    });
    let _ = server.join();
    join_completers();
    assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 2, "{out}");
    assert_eq!(out["ok"], false, "{out}");
    assert_eq!(out["code"], "stream_handler_failed", "{out}");
    assert_eq!(out["error"], "StreamHandlerFailed: consumer broke", "{out}");
    assert!(out["details"]["callback_id"].as_u64().is_some(), "{out}");
}

/// Notify callback that reports each request id on the channel `user_data` points at and leaves the
/// request pending.
unsafe extern "C" fn report_id(
    id: u64,
    _: *const c_char,
    _: *const c_char,
    user_data: *mut c_void,
) {
    let sender = &*(user_data as *const Mutex<mpsc::Sender<u64>>);
    let _ = sender.lock().unwrap().send(id);
}

type PendingRequest = (
    u64,
    JoinHandle<Result<String, String>>,
    Box<Mutex<mpsc::Sender<u64>>>,
);

/// Starts one pending request on its own thread and returns its id and the thread that yields the
/// request's outcome (the box keeps the callback's user data alive).
fn pending_request() -> PendingRequest {
    let (sender, receiver) = mpsc::channel();
    let sender = Box::new(Mutex::new(sender));
    let user_data = &*sender as *const Mutex<mpsc::Sender<u64>> as usize;
    let thread = std::thread::spawn(move || {
        let host = CompletionHost {
            notify: report_id,
            user_data,
            token: None,
            timeout: Some(Duration::from_secs(20)),
            closed: tokio_util::sync::CancellationToken::new(),
            inflight: Default::default(),
            answers_failures: false,
        };
        host.request_text("work", &json!({}))
    });
    let id = receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("the request reached the host");
    (id, thread, sender)
}

#[test]
fn cancelling_a_live_id_fails_the_request_as_cancelled() {
    let (id, request, _sender) = pending_request();
    assert_eq!(ish_ffi_callback_cancel(id), COMPLETION_OK);
    assert_eq!(request.join().unwrap(), Err(CANCELLED.to_string()));
    // The id is retired: later completions report it, they do not resurrect the request.
    unsafe {
        assert_eq!(
            ish_ffi_callback_complete(id, c"1".as_ptr()),
            COMPLETION_ALREADY_COMPLETED
        );
    }
    assert_eq!(ish_ffi_callback_cancel(id), COMPLETION_ALREADY_COMPLETED);
}

#[test]
fn a_concurrent_cancel_and_complete_have_exactly_one_winner() {
    for round in 0..50 {
        let (id, request, _sender) = pending_request();
        let barrier = Arc::new(Barrier::new(2));
        let completer = {
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                unsafe { ish_ffi_callback_complete(id, c"\"done\"".as_ptr()) }
            })
        };
        let canceller = std::thread::spawn(move || {
            barrier.wait();
            ish_ffi_callback_cancel(id)
        });
        let complete_status = completer.join().unwrap();
        let cancel_status = canceller.join().unwrap();
        let outcome = request.join().unwrap();
        let mut statuses = [complete_status, cancel_status];
        statuses.sort_unstable();
        let mut expected = [COMPLETION_OK, COMPLETION_ALREADY_COMPLETED];
        expected.sort_unstable();
        assert_eq!(statuses, expected, "round {round}: exactly one side wins");
        // The request observes whichever side won, never a mix.
        if complete_status == COMPLETION_OK {
            assert_eq!(outcome, Ok("\"done\"".to_string()), "round {round}");
        } else {
            assert_eq!(outcome, Err(CANCELLED.to_string()), "round {round}");
        }
    }
}

#[test]
fn two_concurrent_completions_of_one_id_have_exactly_one_winner() {
    for round in 0..50 {
        let (id, request, _sender) = pending_request();
        let barrier = Arc::new(Barrier::new(2));
        let threads: Vec<_> = ["\"first\"", "\"second\""]
            .into_iter()
            .map(|text| {
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    let c_text = CString::new(text).unwrap();
                    barrier.wait();
                    (text.to_string(), unsafe {
                        ish_ffi_callback_complete(id, c_text.as_ptr())
                    })
                })
            })
            .collect();
        let results: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        let winners: Vec<_> = results
            .iter()
            .filter(|(_, status)| *status == COMPLETION_OK)
            .collect();
        assert_eq!(winners.len(), 1, "round {round}: {results:?}");
        assert!(results
            .iter()
            .any(|(_, status)| *status == COMPLETION_ALREADY_COMPLETED));
        assert_eq!(request.join().unwrap(), Ok(winners[0].0.clone()));
    }
}

#[test]
fn a_completion_made_synchronously_inside_notify_resolves_the_request() {
    unsafe extern "C" fn complete_inline(
        id: u64,
        _: *const c_char,
        _: *const c_char,
        user_data: *mut c_void,
    ) {
        let status = ish_ffi_callback_complete(id, c"\"inline\"".as_ptr());
        let sink = &*(user_data as *const std::sync::atomic::AtomicI32);
        sink.store(status, std::sync::atomic::Ordering::SeqCst);
    }
    let status = std::sync::atomic::AtomicI32::new(-1);
    let host = CompletionHost {
        notify: complete_inline,
        user_data: &status as *const _ as usize,
        token: None,
        timeout: Some(Duration::from_secs(10)),
        closed: tokio_util::sync::CancellationToken::new(),
        inflight: Default::default(),
        answers_failures: false,
    };
    assert_eq!(
        host.request_text("work", &json!({})),
        Ok("\"inline\"".to_string())
    );
    assert_eq!(
        status.load(std::sync::atomic::Ordering::SeqCst),
        COMPLETION_OK
    );
}

#[cfg(unix)]
#[test]
fn a_catalog_operation_runs_under_the_call_token_and_cancelling_kills_its_process() {
    unsafe extern "C" fn no_handlers(id: u64, _: *const c_char, _: *const c_char, _: *mut c_void) {
        if id != 0 {
            ish_ffi_callback_fail(id, c"no handlers".as_ptr());
        }
    }
    let root = std::env::temp_dir().join(format!("ish-cancel-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let created = call(
        &json!({"operation": "sandbox.create", "payload": {"root_dir": root}}),
        no_handlers,
        0,
    );
    assert_eq!(created["ok"], true, "{created}");
    let handle = created["data"]["handle"].as_str().unwrap().to_string();
    let quick = call(
        &json!({"operation": "sandbox.process.execute",
                "payload": {"handle": handle, "command": "printf ok", "timeout_ms": 5000}}),
        no_handlers,
        0,
    );
    assert_eq!(quick["ok"], true, "{quick}");
    assert_eq!(quick["data"]["stdout"], "ok", "{quick}");

    // The command writes a line every tenth of a second until it is ended; the call is cancelled once it runs.
    let beat = root.join("beat");
    let written = {
        let beat = beat.clone();
        move || std::fs::metadata(&beat).map_or(0, |file| file.len())
    };
    let limit = Duration::from_secs(60);
    let token = ish_ffi_cancellation_token_new() as usize;
    let canceller = std::thread::spawn({
        let written = written.clone();
        move || {
            let deadline = std::time::Instant::now() + limit;
            while written() == 0 && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            unsafe { ish_ffi_cancellation_token_cancel(token as *const IshCancellationToken) };
        }
    });
    let request = CString::new(
        json!({"operation": "sandbox.process.execute",
               "payload": {"handle": handle, "command": "while :; do echo x >> beat; sleep 0.1; done",
                           "timeout_ms": 120000}})
        .to_string(),
    )
    .unwrap();
    let out = envelope(unsafe {
        ish_ffi_call_with_completion_handlers(
            request.as_ptr(),
            Some(no_handlers),
            std::ptr::null_mut(),
            token as *const IshCancellationToken,
        )
    });
    canceller.join().unwrap();
    unsafe { ish_ffi_cancellation_token_free(token as *mut IshCancellationToken) };
    assert_eq!(out["ok"], false, "{out}");
    assert_eq!(out["error"], "operation cancelled", "{out}");
    assert!(written() > 0, "the command never ran");
    // Ended: the file stops growing.
    let deadline = std::time::Instant::now() + limit;
    loop {
        let before = written();
        std::thread::sleep(Duration::from_secs(2));
        if written() == before {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the cancelled command kept running"
        );
    }
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_sequence_step_may_write_non_finite_numbers_and_can_require_an_object_output() {
    unsafe extern "C" fn answer(
        id: u64,
        _: *const c_char,
        _: *const c_char,
        user_data: *mut c_void,
    ) {
        if id != 0 {
            let text = &*(user_data as *const CString);
            ish_ffi_callback_complete(id, text.as_ptr());
        }
    }
    let store: Value = serde_json::from_str(&super::ish_invoke_json(
        "persistence.create",
        r#"{"mode":"memory"}"#,
    ))
    .unwrap();
    let handle = store["data"]["handle"].as_str().unwrap().to_string();
    let run = |result: &str, require: bool| {
        let result = CString::new(result).unwrap();
        let request = CString::new(
            json!({"handle": handle, "workflow_id": "wf", "initial_state": {"x": 0},
                   "steps": [{"handler_id": "0", "durable": false}], "require_object_output": require})
            .to_string(),
        )
        .unwrap();
        envelope(unsafe {
            ish_ffi_workflow_sequence_run_completion(
                request.as_ptr(),
                Some(answer),
                &result as *const CString as *mut c_void,
                std::ptr::null(),
                0,
            )
        })
    };
    let out = run(
        r#"{"n": NaN, "i": [Infinity, -Infinity], "s": "NaN"}"#,
        true,
    );
    assert_eq!(out["ok"], true, "{out}");
    assert_eq!(
        out["data"]["output"],
        json!({"n": null, "i": [null, null], "s": "NaN"})
    );
    assert_eq!(run("[1]", false)["data"]["output"], json!([1]));
    let refused = run("null", true);
    assert_eq!(refused["ok"], false, "{refused}");
    assert_eq!(refused["code"], "invalid_type", "{refused}");
    assert_eq!(
        refused["details"]["message"],
        "workflow output must be an object, got null"
    );
}

/// A model server for one run: it takes every request and answers none, tells the test when the
/// first one arrived, and counts them until [`UnansweredModel::requests`] ends it.
struct UnansweredModel {
    address: std::net::SocketAddr,
    arrived: mpsc::Receiver<()>,
    server: JoinHandle<usize>,
}

impl UnansweredModel {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (arrived_tx, arrived) = mpsc::channel();
        let server = std::thread::spawn(move || {
            // Held open, unanswered, until the count is taken.
            let mut requests = Vec::new();
            loop {
                let (mut stream, _) = listener.accept().unwrap();
                let mut method = [0u8; 4];
                if stream.read_exact(&mut method).is_err() || &method == b"STOP" {
                    return requests.len();
                }
                requests.push(stream);
                let _ = arrived_tx.send(());
            }
        });
        Self {
            address,
            arrived,
            server,
        }
    }

    /// The `agent.run` request of a run that asks this server.
    fn run_request(&self, name: &str) -> CString {
        CString::new(
            json!({"operation": "agent.run", "payload": {
                "name": name,
                "model_config": {
                    "provider": "openai_chat",
                    "name": "fixture-model",
                    "base_url": format!("http://{}/v1", self.address),
                    "api_key": "fixture",
                    "retry_attempts": 0
                },
                "user_prompt": "hello"
            }})
            .to_string(),
        )
        .unwrap()
    }

    fn wait_for_the_first_request(&self) {
        self.arrived
            .recv_timeout(Duration::from_secs(20))
            .expect("the run's model request never arrived");
    }

    /// Ends the server; how many model requests it received.
    fn requests(self) -> usize {
        std::net::TcpStream::connect(self.address)
            .unwrap()
            .write_all(b"STOP")
            .unwrap();
        self.server.join().unwrap()
    }
}

/// A plain `agent.run` (no `stream_handle`) called under a token stops when the token is cancelled,
/// while its model request is still unanswered: it ends as a cancelled run and asks the model no
/// more.
#[test]
fn cancelling_a_plain_agent_run_call_ends_the_run_as_cancelled() {
    unsafe extern "C" fn no_handlers(id: u64, _: *const c_char, _: *const c_char, _: *mut c_void) {
        if id != 0 {
            ish_ffi_callback_fail(id, c"no handlers".as_ptr());
        }
    }
    let model = UnansweredModel::start();
    let token = ish_ffi_cancellation_token_new() as usize;
    let request = model.run_request("cancelled-plain-run");
    let (done_tx, done_rx) = mpsc::channel();
    let caller = std::thread::spawn(move || {
        let out = envelope(unsafe {
            ish_ffi_call_with_completion_handlers(
                request.as_ptr(),
                Some(no_handlers),
                std::ptr::null_mut(),
                token as *const IshCancellationToken,
            )
        });
        let _ = done_tx.send(out);
    });
    model.wait_for_the_first_request();
    unsafe { ish_ffi_cancellation_token_cancel(token as *const IshCancellationToken) };
    let out = done_rx
        .recv_timeout(Duration::from_secs(20))
        .expect("cancelling the call's token did not end the plain agent.run");
    caller.join().unwrap();
    unsafe { ish_ffi_cancellation_token_free(token as *mut IshCancellationToken) };
    assert_eq!(out["ok"], true, "{out}");
    assert_eq!(out["data"]["stop_reason"], "cancelled", "{out}");
    assert_eq!(model.requests(), 1);
}

/// The same through `ish_ffi_spawn_completion` (entry `ish_ffi_call`): the spawned plain
/// `agent.run` follows the token of the call.
#[test]
fn cancelling_a_spawned_plain_agent_run_call_ends_the_run_as_cancelled() {
    unsafe extern "C" fn done(
        _id: u64,
        name: *const c_char,
        args: *const c_char,
        user_data: *mut c_void,
    ) {
        if CStr::from_ptr(name).to_bytes() == b"__ish_done" {
            let sender = &*(user_data as *const Mutex<mpsc::Sender<String>>);
            let response = CStr::from_ptr(args).to_string_lossy().into_owned();
            let _ = sender.lock().unwrap().send(response);
        }
    }
    let model = UnansweredModel::start();
    let request = model.run_request("cancelled-spawned-plain-run");
    let (done_tx, done_rx) = mpsc::channel();
    // Leaked: the notify returns into Rust after the test may have read the response.
    let user: &'static Mutex<mpsc::Sender<String>> = Box::leak(Box::new(Mutex::new(done_tx)));
    let token = ish_ffi_cancellation_token_create();
    let status = unsafe {
        ish_ffi_spawn_completion(
            c"ish_ffi_call".as_ptr(),
            request.as_ptr(),
            None,
            Some(done),
            user as *const _ as *mut c_void,
            token,
            0,
            0,
        )
    };
    assert_eq!(status, 0);
    model.wait_for_the_first_request();
    assert_eq!(ish_ffi_cancellation_token_cancel_id(token), 0);
    let response = done_rx
        .recv_timeout(Duration::from_secs(20))
        .expect("cancelling the call's token did not end the spawned plain agent.run");
    assert_eq!(ish_ffi_cancellation_token_release(token), 0);
    let out: Value = serde_json::from_str(&response).unwrap();
    assert_eq!(out["ok"], true, "{out}");
    assert_eq!(out["data"]["stop_reason"], "cancelled", "{out}");
    assert_eq!(model.requests(), 1);
}

/// `handle.close` runs with no call token, so a cancelled caller (an agent closing a handle as an
/// operation tool in a cancelled run) never stops a close half-way.
#[test]
fn a_close_under_a_cancelled_token_runs_without_the_token() {
    unsafe extern "C" fn no_handlers(id: u64, _: *const c_char, _: *const c_char, _: *mut c_void) {
        if id != 0 {
            ish_ffi_callback_fail(id, c"no handlers".as_ptr());
        }
    }
    let created: Value =
        serde_json::from_str(&crate::ffi::ish_invoke_json("context.create", "{}")).unwrap();
    let context = created["data"]["handle"].as_str().unwrap().to_owned();
    let saw_token = Arc::new(Mutex::new(None));
    let seen = saw_token.clone();
    crate::ffi::test_pause::set("handle.close.dispatch", &context, move || {
        *seen.lock().unwrap() = Some(crate::ffi::call_cancellation().is_some());
    });
    let token = ish_ffi_cancellation_token_new();
    unsafe { ish_ffi_cancellation_token_cancel(token) };
    let request = CString::new(
        json!({"operation": "handle.close", "payload": {"handle": context}}).to_string(),
    )
    .unwrap();
    let out = envelope(unsafe {
        ish_ffi_call_with_completion_handlers(
            request.as_ptr(),
            Some(no_handlers),
            std::ptr::null_mut(),
            token,
        )
    });
    unsafe { ish_ffi_cancellation_token_free(token) };
    crate::ffi::test_pause::clear(&context);
    assert_eq!(out["ok"], true, "{out}");
    assert_eq!(out["data"]["closed"], true, "{out}");
    assert_eq!(*saw_token.lock().unwrap(), Some(false));
}

/// A token that was freed, or never issued, is not "no token": the call would run with no way to cancel it.
#[test]
fn a_freed_or_unknown_cancellation_token_is_refused() {
    unsafe extern "C" fn no_handlers(_: u64, _: *const c_char, _: *const c_char, _: *mut c_void) {}
    let notify: IshCompletionCallback = no_handlers;
    let freed = ish_ffi_cancellation_token_new();
    unsafe { ish_ffi_cancellation_token_free(freed) };
    let unknown = u32::MAX as usize as *mut IshCancellationToken;
    let request = c"{}".as_ptr();
    let user = std::ptr::null_mut();
    for token in [freed, unknown] {
        let token = token.cast_const();
        let answers = unsafe {
            [
                (
                    "graph run",
                    ish_ffi_workflow_graph_run_cancelable(request, None, None, user, token),
                ),
                (
                    "sequence run",
                    ish_ffi_workflow_sequence_run(request, None, None, user, token),
                ),
                (
                    "step run",
                    ish_ffi_workflow_callback_step_run(request, None, None, user, token),
                ),
                (
                    "graph run completion",
                    ish_ffi_workflow_graph_run_completion(request, Some(notify), user, token, 0),
                ),
                (
                    "sequence run completion",
                    ish_ffi_workflow_sequence_run_completion(request, Some(notify), user, token, 0),
                ),
                (
                    "step run completion",
                    ish_ffi_workflow_callback_step_run_completion(
                        request,
                        Some(notify),
                        user,
                        token,
                        0,
                    ),
                ),
                (
                    "side effect completion",
                    ish_ffi_transactional_side_effect_run_completion(
                        request,
                        Some(notify),
                        user,
                        token,
                        0,
                    ),
                ),
                (
                    "call with handlers",
                    ish_ffi_call_with_handlers(request, None, None, user, token),
                ),
                (
                    "call with completion handlers",
                    ish_ffi_call_with_completion_handlers(request, Some(notify), user, token),
                ),
                (
                    "agent run",
                    ish_ffi_agent_run_completion_v2(request, Some(notify), user, token, 0, 0),
                ),
                (
                    "agent stream",
                    ish_ffi_agent_stream_completion_v2(
                        request,
                        None,
                        Some(notify),
                        user,
                        token,
                        0,
                        0,
                    ),
                ),
                (
                    "stream wait",
                    ish_ffi_host_stream_wait(request, None, user, token),
                ),
            ]
        };
        for (entry, answer) in answers {
            let out = envelope(answer);
            assert_eq!(out["code"], "invalid_argument", "{entry}: {out}");
            assert_eq!(
                out["error"], "the cancellation token is unknown or freed",
                "{entry}: {out}"
            );
        }
    }
}

/// An option of the wrong type is refused: it does not quietly take its default.
#[test]
fn an_option_of_the_wrong_type_is_invalid_type() {
    unsafe extern "C" fn no_handlers(_: u64, _: *const c_char, _: *const c_char, _: *mut c_void) {}
    let store: Value = serde_json::from_str(&super::ish_invoke_json(
        "persistence.create",
        r#"{"mode":"memory"}"#,
    ))
    .unwrap();
    let handle = store["data"]["handle"].as_str().unwrap().to_string();
    let refused = |out: Value, name: &str| {
        assert_eq!(out["code"], "invalid_type", "{name}: {out}");
        let message = out["details"]["message"].as_str().unwrap();
        assert!(message.starts_with(&format!("{name} must be ")), "{out}");
    };
    let with = |mut request: Value, name: &str, value: Value| {
        request[name] = value;
        CString::new(request.to_string()).unwrap()
    };
    let sequence = json!({"handle": handle, "workflow_id": "typed", "initial_state": {},
                          "steps": [{"handler_id": "0", "durable": false}]});
    for name in ["require_object_output", "raise_on_pending_approval"] {
        let request = with(sequence.clone(), name, json!("true"));
        let out = envelope(unsafe {
            ish_ffi_workflow_sequence_run_completion(
                request.as_ptr(),
                Some(no_handlers),
                std::ptr::null_mut(),
                std::ptr::null(),
                1,
            )
        });
        refused(out, name);
    }
    let step = json!({"handle": handle, "workflow_id": "typed", "step_name": "s", "step_key": "k"});
    for (name, value) in [
        ("retries", json!("3")),
        ("retries", json!(-1)),
        ("backoff_seconds", json!("1")),
        ("backoff_factor", json!(true)),
        ("requires_approval", json!(1)),
    ] {
        let request = with(step.clone(), name, value);
        let out = envelope(unsafe {
            ish_ffi_workflow_callback_step_run_completion(
                request.as_ptr(),
                Some(no_handlers),
                std::ptr::null_mut(),
                std::ptr::null(),
                1,
            )
        });
        refused(out, name);
    }
    let remote = json!({"url": "http://127.0.0.1:1", "prompt": "p"});
    for (name, value) in [("api_key", json!(7)), ("timeout", json!("5"))] {
        let request = with(remote.clone(), name, value);
        let out = super::ish_invoke_json("remote_agent.run", request.to_str().unwrap());
        refused(serde_json::from_str(&out).unwrap(), name);
    }
}

/// The token of a plain host-handler call also reaches the engine a data policy keeps, which is not one of the call's own
/// handlers: a cancelled call does not ask it, and cancelling while it has not answered ends the call.
#[test]
fn a_cancelled_call_with_handlers_does_not_wait_for_a_kept_policy_engine() {
    unsafe extern "C" fn never_answers(
        id: u64,
        name: *const c_char,
        _: *const c_char,
        user_data: *mut c_void,
    ) {
        let name = CStr::from_ptr(name).to_string_lossy();
        if id != 0 && name == "policy_engine" {
            let token = user_data as usize as *const IshCancellationToken;
            ish_ffi_cancellation_token_cancel(token);
        }
    }
    unsafe extern "C" fn asked(
        _: *const c_char,
        _: *const c_char,
        result: *mut *const c_char,
        _: *mut c_void,
    ) -> i32 {
        *result = c"true".as_ptr();
        0
    }
    unsafe extern "C" fn release(_: *const c_char, _: *mut c_void) {}
    unsafe extern "C" fn close(_: *mut c_void) {}
    let policy = || {
        let created: Value =
            serde_json::from_str(&super::ish_invoke_json("data_policy.create", "{}")).unwrap();
        created["data"]["handle"].as_str().unwrap().to_string()
    };
    let check = |policy: &str, token: *const IshCancellationToken| {
        let request = CString::new(
            json!({"operation": "data_policy.engine.check",
                   "payload": {"handle": policy, "source_tool": "read", "target_tool": "send",
                               "registered_handlers": []}})
            .to_string(),
        )
        .unwrap();
        envelope(unsafe {
            ish_ffi_call_with_handlers(
                request.as_ptr(),
                Some(asked),
                Some(release),
                std::ptr::null_mut(),
                token,
            )
        })
    };
    let kept = |policy: &str| {
        CString::new(json!({"owner": policy, "handler": "policy_engine"}).to_string()).unwrap()
    };

    let blocking = policy();
    let options = kept(&blocking);
    let opened = envelope(unsafe {
        ish_ffi_host_callback_open(
            options.as_ptr(),
            Some(asked),
            Some(release),
            Some(close),
            std::ptr::null_mut(),
        )
    });
    assert_eq!(opened["ok"], true, "{opened}");
    let token = ish_ffi_cancellation_token_new();
    let live = check(&blocking, token);
    assert_eq!(live["ok"], true, "{live}");
    unsafe { ish_ffi_cancellation_token_cancel(token) };
    let out = check(&blocking, token);
    assert_eq!(out["error"], "operation cancelled", "{out}");
    unsafe { ish_ffi_cancellation_token_free(token) };

    let pending = policy();
    let options = kept(&pending);
    let token = ish_ffi_cancellation_token_new();
    let opened = envelope(unsafe {
        // The deadline only ends a call the token did not.
        ish_ffi_host_callback_open_completion(
            options.as_ptr(),
            Some(never_answers),
            token.cast(),
            30_000,
        )
    });
    assert_eq!(opened["ok"], true, "{opened}");
    let out = check(&pending, token);
    assert_eq!(out["error"], "operation cancelled", "{out}");
    unsafe { ish_ffi_cancellation_token_free(token) };
}

/// A refused spawn ends the stream its payload names: its consumer does not wait for a run that never comes.
#[test]
fn a_refused_spawn_ends_the_stream_its_payload_names() {
    unsafe extern "C" fn never(_: u64, _: *const c_char, _: *const c_char, _: *mut c_void) {
        panic!("a refused spawn never calls notify");
    }
    let spawn = |entry: &CStr, notify: Option<IshCompletionCallback>, token: u64| {
        let opened: Value =
            serde_json::from_str(&super::ish_invoke_json("agent.stream.open", "{}")).unwrap();
        let stream = opened["data"]["stream"].as_str().unwrap().to_string();
        let payload = CString::new(json!({"stream_handle": stream}).to_string()).unwrap();
        let status = unsafe {
            ish_ffi_spawn_completion(
                entry.as_ptr(),
                payload.as_ptr(),
                None,
                notify,
                std::ptr::null_mut(),
                token,
                0,
                0,
            )
        };
        // On a thread of its own: a stream that was not ended never answers.
        let (next_tx, next_rx) = mpsc::channel();
        let advance = super::stream::behind(stream.as_str()).to_string();
        std::thread::spawn(move || {
            let _ = next_tx.send(super::ish_invoke_json("agent.stream.advance", &advance));
        });
        let next: Value = serde_json::from_str(
            &next_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("the stream of the refused call was not ended"),
        )
        .unwrap();
        let result: Value = serde_json::from_str(&super::ish_invoke_json(
            "agent.stream.result",
            &json!({"stream": stream}).to_string(),
        ))
        .unwrap();
        super::ish_invoke_json("handle.close", &json!({"handle": stream}).to_string());
        (status, next, result)
    };
    let entry = c"ish_ffi_agent_stream_completion_v2";
    let cases = [
        (spawn(c"unknown", Some(never), 0), 1, "unknown entry"),
        (spawn(entry, Some(never), u64::MAX), 2, "cancellation token"),
        (spawn(entry, None, 0), 3, "NULL argument"),
        (spawn(c"\xff", Some(never), 0), 3, "NULL argument"),
    ];
    for ((status, next, result), expected, why) in cases {
        assert_eq!(status, expected);
        assert!(next["data"]["event"].is_null(), "{next}");
        assert_eq!(result["code"], "invalid_argument", "{result}");
        assert!(result["error"].as_str().unwrap().contains(why), "{result}");
    }
}

/// The handle a spawned call makes for its token is released when the call panics, too.
#[test]
fn a_spawned_call_that_panics_releases_its_token_handle() {
    unsafe extern "C" fn done(
        _: u64,
        name: *const c_char,
        _: *const c_char,
        user_data: *mut c_void,
    ) {
        if CStr::from_ptr(name).to_bytes() == b"__ish_done" {
            let sender = &*(user_data as *const Mutex<mpsc::Sender<()>>);
            let _ = sender.lock().unwrap().send(());
        }
    }
    let payload = c"{\"operation\": \"a_spawned_call_that_panics\", \"payload\": {}}";
    let key = payload.to_str().unwrap();
    super::test_pause::set("spawned_call.token_handle", key, || {
        panic!("the spawned call panics")
    });
    let (done_tx, done_rx) = mpsc::channel();
    // Leaked: the notify returns into Rust after the test may have read the response.
    let user: &'static Mutex<mpsc::Sender<()>> = Box::leak(Box::new(Mutex::new(done_tx)));
    let id = ish_ffi_cancellation_token_create();
    let token = token_by_id(id).unwrap();
    let status = unsafe {
        ish_ffi_spawn_completion(
            c"ish_ffi_call".as_ptr(),
            payload.as_ptr(),
            None,
            Some(done),
            user as *const _ as *mut c_void,
            id,
            0,
            0,
        )
    };
    assert_eq!(status, 0);
    done_rx
        .recv_timeout(Duration::from_secs(20))
        .expect("the spawned call never ended");
    // What is left: the token's own id and this test. The call drops its token just after the notice.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while Arc::strong_count(&token) > 2 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    super::test_pause::clear(key);
    assert_eq!(
        Arc::strong_count(&token),
        2,
        "a handle of the token is still held"
    );
    assert_eq!(ish_ffi_cancellation_token_release(id), 0);
}
