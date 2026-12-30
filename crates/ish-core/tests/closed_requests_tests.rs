//! Every entry point that takes a request refuses a member the request does not declare, through the C ABI.

use std::ffi::{c_char, c_void, CStr, CString};
use std::sync::mpsc;

use ish_core::ffi::{
    ish_ffi_agent_host_open_completion, ish_ffi_agent_run_callbacks_v2,
    ish_ffi_agent_run_callbacks_v2_cancelable, ish_ffi_agent_run_callbacks_v3,
    ish_ffi_agent_run_callbacks_v3_cancelable, ish_ffi_agent_run_cancelable,
    ish_ffi_agent_run_completion_v2, ish_ffi_agent_run_with_policy,
    ish_ffi_agent_run_with_policy_cancelable, ish_ffi_agent_run_with_policy_decision,
    ish_ffi_agent_run_with_policy_decision_and_tools,
    ish_ffi_agent_run_with_policy_decision_and_tools_cancelable,
    ish_ffi_agent_run_with_policy_decision_cancelable, ish_ffi_agent_run_with_tools,
    ish_ffi_agent_run_with_tools_cancelable, ish_ffi_agent_stream,
    ish_ffi_agent_stream_callbacks_v2, ish_ffi_agent_stream_callbacks_v2_cancelable,
    ish_ffi_agent_stream_callbacks_v3, ish_ffi_agent_stream_callbacks_v3_cancelable,
    ish_ffi_agent_stream_cancelable, ish_ffi_agent_stream_completion_v2,
    ish_ffi_agent_stream_with_policy, ish_ffi_agent_stream_with_policy_cancelable,
    ish_ffi_agent_stream_with_policy_decision, ish_ffi_agent_stream_with_policy_decision_and_tools,
    ish_ffi_agent_stream_with_policy_decision_and_tools_cancelable,
    ish_ffi_agent_stream_with_policy_decision_cancelable, ish_ffi_agent_stream_with_tools,
    ish_ffi_agent_stream_with_tools_cancelable, ish_ffi_async_jobs_open_fleet,
    ish_ffi_async_jobs_open_fleet_completion, ish_ffi_call, ish_ffi_call_with_completion_handlers,
    ish_ffi_call_with_handlers, ish_ffi_cancellation_token_new, ish_ffi_free,
    ish_ffi_host_callback_open, ish_ffi_host_callback_open_completion, ish_ffi_host_stream_wait,
    ish_ffi_http_server_open, ish_ffi_http_server_open_completion,
    ish_ffi_persistence_open_connector, ish_ffi_persistence_open_connector_completion,
    ish_ffi_pump_create, ish_ffi_pump_next, ish_ffi_pump_release, ish_ffi_pump_spawn,
    ish_ffi_sandbox_open_backend, ish_ffi_sandbox_open_backend_completion,
    ish_ffi_spawn_completion, ish_ffi_transactional_side_effect_run,
    ish_ffi_transactional_side_effect_run_completion, ish_ffi_workflow_callback_step_run,
    ish_ffi_workflow_callback_step_run_completion, ish_ffi_workflow_graph_run,
    ish_ffi_workflow_graph_run_cancelable, ish_ffi_workflow_graph_run_completion,
    ish_ffi_workflow_sequence_run, ish_ffi_workflow_sequence_run_completion, IshCancellationToken,
};

const STRAY: &str = "unknown option 'zz_undeclared'";

/// The exported functions that take text which is no request: a question about a value, an error to describe, or
/// what a host answers or says about a call that is already running.
const NOT_A_REQUEST: [&str; 11] = [
    "ish_ffi_union_variant",
    "ish_ffi_wire_depth",
    "ish_ffi_envelope_normalize",
    "ish_ffi_error_details",
    "ish_ffi_host_error",
    "ish_ffi_free",
    "ish_ffi_cancellation_token_fail_id",
    "ish_ffi_cancellation_token_fail",
    "ish_ffi_callback_complete",
    "ish_ffi_callback_fail",
    "ish_ffi_callback_chunk",
];

// The host of a call that is refused before it needs one: nothing here is ever asked.
unsafe extern "C" fn ignored(_: u64, _: *const c_char, _: *const c_char, _: *mut c_void) {}
unsafe extern "C" fn event(_: *const c_char, _: *mut c_void) {}
unsafe extern "C" fn event_done(_: *mut c_void) {}
unsafe extern "C" fn released(_: *const c_char, _: *mut c_void) {}
unsafe extern "C" fn allowing(_: *const c_char, _: *mut c_void) -> i32 {
    0
}
unsafe extern "C" fn answering(
    _: *const c_char,
    _: *const c_char,
    _: *mut *const c_char,
    _: *mut c_void,
) -> i32 {
    1
}
unsafe extern "C" fn answering_one(_: *const c_char, _: *mut *const c_char, _: *mut c_void) -> i32 {
    1
}

/// A token of a call, as the forms that take one require; kept until the process ends.
fn token() -> *const IshCancellationToken {
    ish_ffi_cancellation_token_new()
}

/// The answer of an entry point to `request`.
type Entry = fn(&CString) -> *mut c_char;

/// The entry points whose request is one object, called with no host: the request is refused before one is needed.
fn entries() -> Vec<(&'static str, Entry)> {
    vec![
        ("ish_ffi_workflow_graph_run", |request| unsafe {
            ish_ffi_workflow_graph_run(
                request.as_ptr(),
                Some(answering),
                Some(released),
                std::ptr::null_mut(),
            )
        }),
        ("ish_ffi_workflow_graph_run_cancelable", |request| unsafe {
            ish_ffi_workflow_graph_run_cancelable(
                request.as_ptr(),
                Some(answering),
                Some(released),
                std::ptr::null_mut(),
                token(),
            )
        }),
        ("ish_ffi_workflow_sequence_run", |request| unsafe {
            ish_ffi_workflow_sequence_run(
                request.as_ptr(),
                Some(answering),
                Some(released),
                std::ptr::null_mut(),
                token(),
            )
        }),
        (
            "ish_ffi_workflow_sequence_run_completion",
            |request| unsafe {
                ish_ffi_workflow_sequence_run_completion(
                    request.as_ptr(),
                    Some(ignored),
                    std::ptr::null_mut(),
                    token(),
                    0,
                )
            },
        ),
        ("ish_ffi_workflow_callback_step_run", |request| unsafe {
            ish_ffi_workflow_callback_step_run(
                request.as_ptr(),
                Some(answering),
                Some(released),
                std::ptr::null_mut(),
                token(),
            )
        }),
        ("ish_ffi_transactional_side_effect_run", |request| unsafe {
            ish_ffi_transactional_side_effect_run(
                request.as_ptr(),
                Some(answering),
                Some(released),
                std::ptr::null_mut(),
            )
        }),
        ("ish_ffi_persistence_open_connector", |request| unsafe {
            ish_ffi_persistence_open_connector(
                request.as_ptr(),
                Some(answering_one),
                Some(released),
                Some(event_done),
                std::ptr::null_mut(),
            )
        }),
        ("ish_ffi_agent_run_callbacks_v2", |request| unsafe {
            ish_ffi_agent_run_callbacks_v2(
                request.as_ptr(),
                None,
                Some(answering_one),
                Some(released),
                Some(answering),
                Some(released),
                Some(answering_one),
                Some(released),
                std::ptr::null_mut(),
            )
        }),
        (
            "ish_ffi_agent_run_callbacks_v2_cancelable",
            |request| unsafe {
                ish_ffi_agent_run_callbacks_v2_cancelable(
                    request.as_ptr(),
                    None,
                    Some(answering_one),
                    Some(released),
                    Some(answering),
                    Some(released),
                    Some(answering_one),
                    Some(released),
                    std::ptr::null_mut(),
                    token(),
                )
            },
        ),
        ("ish_ffi_agent_stream_callbacks_v2", |request| unsafe {
            ish_ffi_agent_stream_callbacks_v2(
                request.as_ptr(),
                Some(event),
                None,
                Some(answering_one),
                Some(released),
                Some(answering),
                Some(released),
                Some(answering_one),
                Some(released),
                std::ptr::null_mut(),
            )
        }),
        (
            "ish_ffi_agent_stream_callbacks_v2_cancelable",
            |request| unsafe {
                ish_ffi_agent_stream_callbacks_v2_cancelable(
                    request.as_ptr(),
                    Some(event),
                    None,
                    Some(answering_one),
                    Some(released),
                    Some(answering),
                    Some(released),
                    Some(answering_one),
                    Some(released),
                    std::ptr::null_mut(),
                    token(),
                )
            },
        ),
        ("ish_ffi_agent_run_callbacks_v3", |request| unsafe {
            ish_ffi_agent_run_callbacks_v3(
                request.as_ptr(),
                None,
                Some(answering_one),
                Some(released),
                Some(answering),
                Some(released),
                Some(answering_one),
                Some(released),
                Some(answering_one),
                Some(released),
                std::ptr::null_mut(),
            )
        }),
        ("ish_ffi_agent_stream_callbacks_v3", |request| unsafe {
            ish_ffi_agent_stream_callbacks_v3(
                request.as_ptr(),
                Some(event),
                None,
                Some(answering_one),
                Some(released),
                Some(answering),
                Some(released),
                Some(answering_one),
                Some(released),
                Some(answering_one),
                Some(released),
                std::ptr::null_mut(),
            )
        }),
        (
            "ish_ffi_agent_run_callbacks_v3_cancelable",
            |request| unsafe {
                ish_ffi_agent_run_callbacks_v3_cancelable(
                    request.as_ptr(),
                    None,
                    Some(answering_one),
                    Some(released),
                    Some(answering),
                    Some(released),
                    Some(answering_one),
                    Some(released),
                    Some(answering_one),
                    Some(released),
                    std::ptr::null_mut(),
                    token(),
                )
            },
        ),
        (
            "ish_ffi_agent_stream_callbacks_v3_cancelable",
            |request| unsafe {
                ish_ffi_agent_stream_callbacks_v3_cancelable(
                    request.as_ptr(),
                    Some(event),
                    None,
                    Some(answering_one),
                    Some(released),
                    Some(answering),
                    Some(released),
                    Some(answering_one),
                    Some(released),
                    Some(answering_one),
                    Some(released),
                    std::ptr::null_mut(),
                    token(),
                )
            },
        ),
        ("ish_ffi_agent_stream", |request| unsafe {
            ish_ffi_agent_stream(request.as_ptr(), Some(event), std::ptr::null_mut())
        }),
        ("ish_ffi_agent_stream_cancelable", |request| unsafe {
            ish_ffi_agent_stream_cancelable(
                request.as_ptr(),
                Some(event),
                std::ptr::null_mut(),
                token(),
            )
        }),
        (
            "ish_ffi_agent_stream_with_policy_cancelable",
            |request| unsafe {
                ish_ffi_agent_stream_with_policy_cancelable(
                    request.as_ptr(),
                    Some(event),
                    Some(allowing),
                    std::ptr::null_mut(),
                    token(),
                )
            },
        ),
        ("ish_ffi_agent_run_with_policy", |request| unsafe {
            ish_ffi_agent_run_with_policy(request.as_ptr(), Some(allowing), std::ptr::null_mut())
        }),
        ("ish_ffi_agent_run_cancelable", |request| unsafe {
            ish_ffi_agent_run_cancelable(request.as_ptr(), token())
        }),
        (
            "ish_ffi_agent_run_with_policy_cancelable",
            |request| unsafe {
                ish_ffi_agent_run_with_policy_cancelable(
                    request.as_ptr(),
                    Some(allowing),
                    std::ptr::null_mut(),
                    token(),
                )
            },
        ),
        ("ish_ffi_agent_stream_with_policy", |request| unsafe {
            ish_ffi_agent_stream_with_policy(
                request.as_ptr(),
                Some(event),
                Some(allowing),
                std::ptr::null_mut(),
            )
        }),
        ("ish_ffi_agent_run_with_policy_decision", |request| unsafe {
            ish_ffi_agent_run_with_policy_decision(
                request.as_ptr(),
                Some(answering_one),
                Some(released),
                std::ptr::null_mut(),
            )
        }),
        (
            "ish_ffi_agent_run_with_policy_decision_cancelable",
            |request| unsafe {
                ish_ffi_agent_run_with_policy_decision_cancelable(
                    request.as_ptr(),
                    Some(answering_one),
                    Some(released),
                    std::ptr::null_mut(),
                    token(),
                )
            },
        ),
        (
            "ish_ffi_agent_stream_with_policy_decision",
            |request| unsafe {
                ish_ffi_agent_stream_with_policy_decision(
                    request.as_ptr(),
                    Some(event),
                    Some(answering_one),
                    Some(released),
                    std::ptr::null_mut(),
                )
            },
        ),
        (
            "ish_ffi_agent_stream_with_policy_decision_cancelable",
            |request| unsafe {
                ish_ffi_agent_stream_with_policy_decision_cancelable(
                    request.as_ptr(),
                    Some(event),
                    Some(answering_one),
                    Some(released),
                    std::ptr::null_mut(),
                    token(),
                )
            },
        ),
        (
            "ish_ffi_agent_run_with_policy_decision_and_tools",
            |request| unsafe {
                ish_ffi_agent_run_with_policy_decision_and_tools(
                    request.as_ptr(),
                    Some(answering_one),
                    Some(released),
                    Some(answering),
                    Some(released),
                    std::ptr::null_mut(),
                )
            },
        ),
        (
            "ish_ffi_agent_run_with_policy_decision_and_tools_cancelable",
            |request| unsafe {
                ish_ffi_agent_run_with_policy_decision_and_tools_cancelable(
                    request.as_ptr(),
                    Some(answering_one),
                    Some(released),
                    Some(answering),
                    Some(released),
                    std::ptr::null_mut(),
                    token(),
                )
            },
        ),
        (
            "ish_ffi_agent_stream_with_policy_decision_and_tools",
            |request| unsafe {
                ish_ffi_agent_stream_with_policy_decision_and_tools(
                    request.as_ptr(),
                    Some(event),
                    Some(answering_one),
                    Some(released),
                    Some(answering),
                    Some(released),
                    std::ptr::null_mut(),
                )
            },
        ),
        (
            "ish_ffi_agent_stream_with_policy_decision_and_tools_cancelable",
            |request| unsafe {
                ish_ffi_agent_stream_with_policy_decision_and_tools_cancelable(
                    request.as_ptr(),
                    Some(event),
                    Some(answering_one),
                    Some(released),
                    Some(answering),
                    Some(released),
                    std::ptr::null_mut(),
                    token(),
                )
            },
        ),
        ("ish_ffi_agent_run_with_tools", |request| unsafe {
            ish_ffi_agent_run_with_tools(
                request.as_ptr(),
                Some(answering),
                Some(released),
                std::ptr::null_mut(),
            )
        }),
        (
            "ish_ffi_agent_run_with_tools_cancelable",
            |request| unsafe {
                ish_ffi_agent_run_with_tools_cancelable(
                    request.as_ptr(),
                    Some(answering),
                    Some(released),
                    std::ptr::null_mut(),
                    token(),
                )
            },
        ),
        ("ish_ffi_agent_stream_with_tools", |request| unsafe {
            ish_ffi_agent_stream_with_tools(
                request.as_ptr(),
                Some(event),
                Some(answering),
                Some(released),
                std::ptr::null_mut(),
            )
        }),
        (
            "ish_ffi_agent_stream_with_tools_cancelable",
            |request| unsafe {
                ish_ffi_agent_stream_with_tools_cancelable(
                    request.as_ptr(),
                    Some(event),
                    Some(answering),
                    Some(released),
                    std::ptr::null_mut(),
                    token(),
                )
            },
        ),
        ("ish_ffi_async_jobs_open_fleet", |request| unsafe {
            ish_ffi_async_jobs_open_fleet(
                request.as_ptr(),
                Some(answering),
                Some(released),
                Some(event_done),
                std::ptr::null_mut(),
            )
        }),
        (
            "ish_ffi_async_jobs_open_fleet_completion",
            |request| unsafe {
                ish_ffi_async_jobs_open_fleet_completion(
                    request.as_ptr(),
                    Some(ignored),
                    std::ptr::null_mut(),
                    0,
                )
            },
        ),
        ("ish_ffi_sandbox_open_backend", |request| unsafe {
            ish_ffi_sandbox_open_backend(
                request.as_ptr(),
                Some(answering),
                Some(released),
                Some(event_done),
                std::ptr::null_mut(),
            )
        }),
        (
            "ish_ffi_sandbox_open_backend_completion",
            |request| unsafe {
                ish_ffi_sandbox_open_backend_completion(
                    request.as_ptr(),
                    Some(ignored),
                    std::ptr::null_mut(),
                    0,
                )
            },
        ),
        ("ish_ffi_host_callback_open", |request| unsafe {
            ish_ffi_host_callback_open(
                request.as_ptr(),
                Some(answering),
                Some(released),
                Some(event_done),
                std::ptr::null_mut(),
            )
        }),
        ("ish_ffi_host_callback_open_completion", |request| unsafe {
            ish_ffi_host_callback_open_completion(
                request.as_ptr(),
                Some(ignored),
                std::ptr::null_mut(),
                0,
            )
        }),
        ("ish_ffi_agent_host_open_completion", |request| unsafe {
            ish_ffi_agent_host_open_completion(
                request.as_ptr(),
                Some(ignored),
                std::ptr::null_mut(),
                0,
            )
        }),
        ("ish_ffi_http_server_open", |request| unsafe {
            ish_ffi_http_server_open(
                request.as_ptr(),
                Some(answering),
                Some(released),
                Some(event_done),
                std::ptr::null_mut(),
            )
        }),
        ("ish_ffi_http_server_open_completion", |request| unsafe {
            ish_ffi_http_server_open_completion(
                request.as_ptr(),
                Some(ignored),
                std::ptr::null_mut(),
                0,
            )
        }),
        ("ish_ffi_agent_run_completion_v2", |request| unsafe {
            ish_ffi_agent_run_completion_v2(
                request.as_ptr(),
                Some(ignored),
                std::ptr::null_mut(),
                token(),
                0,
                0,
            )
        }),
        ("ish_ffi_agent_stream_completion_v2", |request| unsafe {
            ish_ffi_agent_stream_completion_v2(
                request.as_ptr(),
                Some(event),
                Some(ignored),
                std::ptr::null_mut(),
                token(),
                0,
                0,
            )
        }),
        ("ish_ffi_workflow_graph_run_completion", |request| unsafe {
            ish_ffi_workflow_graph_run_completion(
                request.as_ptr(),
                Some(ignored),
                std::ptr::null_mut(),
                token(),
                0,
            )
        }),
        (
            "ish_ffi_workflow_callback_step_run_completion",
            |request| unsafe {
                ish_ffi_workflow_callback_step_run_completion(
                    request.as_ptr(),
                    Some(ignored),
                    std::ptr::null_mut(),
                    token(),
                    0,
                )
            },
        ),
        (
            "ish_ffi_transactional_side_effect_run_completion",
            |request| unsafe {
                ish_ffi_transactional_side_effect_run_completion(
                    request.as_ptr(),
                    Some(ignored),
                    std::ptr::null_mut(),
                    token(),
                    0,
                )
            },
        ),
        (
            "ish_ffi_persistence_open_connector_completion",
            |request| unsafe {
                ish_ffi_persistence_open_connector_completion(
                    request.as_ptr(),
                    Some(ignored),
                    std::ptr::null_mut(),
                    0,
                )
            },
        ),
        ("ish_ffi_host_stream_wait", |request| unsafe {
            ish_ffi_host_stream_wait(
                request.as_ptr(),
                Some(ignored),
                std::ptr::null_mut(),
                token(),
            )
        }),
    ]
}

/// The two forms of a call under a wrapper, `{"operation", "payload"}`.
fn wrapped() -> Vec<(&'static str, Entry)> {
    vec![
        ("ish_ffi_call_with_handlers", |request| unsafe {
            ish_ffi_call_with_handlers(request.as_ptr(), None, None, std::ptr::null_mut(), token())
        }),
        ("ish_ffi_call_with_completion_handlers", |request| unsafe {
            ish_ffi_call_with_completion_handlers(
                request.as_ptr(),
                Some(ignored),
                std::ptr::null_mut(),
                token(),
            )
        }),
    ]
}

fn text(raw: *mut c_char) -> String {
    assert!(!raw.is_null(), "an answer");
    let text = unsafe { CStr::from_ptr(raw) }
        .to_string_lossy()
        .into_owned();
    unsafe { ish_ffi_free(raw) };
    text
}

fn c(value: &str) -> CString {
    CString::new(value).unwrap()
}

unsafe extern "C" fn done(
    _: u64,
    name: *const c_char,
    args: *const c_char,
    user_data: *mut c_void,
) {
    if unsafe { CStr::from_ptr(name) }.to_bytes() == b"__ish_done" {
        let sender = unsafe { &*user_data.cast::<mpsc::Sender<String>>() };
        let _ = sender.send(
            unsafe { CStr::from_ptr(args) }
                .to_string_lossy()
                .into_owned(),
        );
    }
}

/// The answer of a call spawned by `ish_ffi_spawn_completion`, and of one spawned on a pump.
fn spawned(entry: &str, request: &str) -> [String; 2] {
    let (entry, request) = (c(entry), c(request));
    let (sender, receiver) = mpsc::channel::<String>();
    // Kept until the process ends: the thread of a call may still hold it.
    let sender = Box::into_raw(Box::new(sender));
    let status = unsafe {
        ish_ffi_spawn_completion(
            entry.as_ptr(),
            request.as_ptr(),
            None,
            Some(done),
            sender.cast(),
            0,
            0,
            0,
        )
    };
    assert_eq!(status, 0);
    let direct = receiver
        .recv_timeout(std::time::Duration::from_secs(60))
        .expect("the call ends");
    let pump = ish_ffi_pump_create();
    let status = unsafe { ish_ffi_pump_spawn(pump, entry.as_ptr(), request.as_ptr(), 0, 0, 0, 0) };
    assert_eq!(status, 0);
    let pumped = text(ish_ffi_pump_next(pump, 0));
    assert_eq!(ish_ffi_pump_release(pump), 0);
    [direct, pumped]
}

#[test]
fn every_exported_function_that_takes_text_is_covered() {
    let spawners = [
        "ish_ffi_call",
        "ish_ffi_spawn_completion",
        "ish_ffi_pump_spawn",
    ];
    let covered: std::collections::BTreeSet<&str> = entries()
        .iter()
        .chain(wrapped().iter())
        .map(|(name, _)| *name)
        .chain(spawners)
        .chain(NOT_A_REQUEST)
        .collect();
    // The C header is generated from these two files, so a new entry point shows up here.
    let mut exported = std::collections::BTreeSet::new();
    for source in [
        include_str!("../src/ffi/c_api.rs"),
        include_str!("../src/ffi/pump.rs"),
    ] {
        for function in source.split("extern \"C\" fn ").skip(1) {
            let Some((name, rest)) = function.split_once('(') else {
                continue;
            };
            let parameters = rest
                .split_once('{')
                .map_or(rest, |(parameters, _)| parameters);
            if name.starts_with("ish_ffi_") && parameters.contains("c_char") {
                // The answer's type is after the parameters and is text for most.
                let parameters = parameters
                    .split_once("->")
                    .map_or(parameters, |(before, _)| before);
                if parameters.contains("c_char") {
                    exported.insert(name);
                }
            }
        }
    }
    assert_eq!(exported, covered);
}

#[test]
fn every_request_entry_point_refuses_a_member_it_does_not_declare() {
    let failures: Vec<String> = entries()
        .into_iter()
        .filter_map(|(name, entry)| {
            let answer = text(entry(&c(r#"{"zz_undeclared":1}"#)));
            (!answer.contains(STRAY)).then(|| format!("{name}: {answer}"))
        })
        .collect();
    assert_eq!(failures, Vec::<String>::new());
    let answer = text(unsafe {
        ish_ffi_call(
            c("crypto.sha256").as_ptr(),
            c(r#"{"text":"a","zz_undeclared":1}"#).as_ptr(),
        )
    });
    assert!(answer.contains(STRAY), "ish_ffi_call: {answer}");
}

#[test]
fn the_wrapper_of_a_call_is_closed() {
    for (name, entry) in wrapped() {
        for request in [
            r#"{"operation":"a2a.message.send","payload":{},"zz_undeclared":1}"#,
            r#"{"operation":"crypto.sha256","payload":{"text":"a"},"zz_undeclared":1}"#,
            r#"{"operation":"scratchpad.create","payload":{},"zz_undeclared":1}"#,
        ] {
            let answer = text(entry(&c(request)));
            assert!(answer.contains(STRAY), "{name} {request}: {answer}");
        }
    }
    // A call spawned by a name that is no entry point of its own is a call under the same wrapper.
    for request in [
        r#"{"operation":"crypto.sha256","payload":{"text":"a"},"zz_undeclared":1}"#,
        r#"{"operation":"crypto.sha256","payload":{"text":"a"},"callback_timeout_ms":1}"#,
    ] {
        for answer in spawned("ish_ffi_call", request) {
            assert!(answer.contains("unknown option '"), "{request}: {answer}");
        }
    }
}

#[test]
fn the_wrapper_of_a_call_is_typed() {
    const WRONG: &str = r#"{"operation":5,"payload":{}}"#;
    let typed = |name: &str, answer: &str, member: &str| {
        assert!(
            answer.contains("invalid_type") && answer.contains(member),
            "{name}: {answer}"
        );
    };
    for (name, entry) in wrapped() {
        typed(name, &text(entry(&c(WRONG))), "operation");
    }
    for answer in spawned("ish_ffi_call", WRONG) {
        typed("a spawned call", &answer, "operation");
    }
    // The deadline is checked for an operation that takes no handlers too.
    let completion = wrapped()[1].1;
    let request = |timeout: &str| {
        c(&format!(
            r#"{{"operation":"crypto.sha256","payload":{{"text":"a"}},"callback_timeout_ms":{timeout}}}"#
        ))
    };
    typed(
        "the deadline",
        &text(completion(&request(r#""bad""#))),
        "callback_timeout_ms",
    );
    let answer = text(completion(&request("-1")));
    assert!(
        answer.contains("callback_timeout_ms must be a non-negative integer"),
        "{answer}"
    );
}

#[test]
fn every_wrapper_takes_an_object_as_its_payload_and_nothing_else() {
    for operation in ["crypto.sha256", "scratchpad.create", "a2a.message.send"] {
        for (payload, code, said) in [
            (
                r#","payload":5"#,
                "invalid_type",
                "payload must be an object",
            ),
            (
                r#","payload":[]"#,
                "invalid_type",
                "payload must be an object",
            ),
            (
                r#","payload":null"#,
                "invalid_type",
                "payload must be an object",
            ),
        ] {
            let request = format!(r#"{{"operation":"{operation}"{payload}}}"#);
            let mut answers: Vec<String> = wrapped()
                .into_iter()
                .map(|(_, entry)| text(entry(&c(&request))))
                .collect();
            answers.extend(spawned("ish_ffi_call", &request));
            for answer in answers {
                assert!(
                    answer.contains(code) && answer.contains(said),
                    "{request}: {answer}"
                );
            }
        }
    }
}

/// A wrapper with handlers takes a payload, as its type says; a spawned call without one takes an empty one.
#[test]
fn a_wrapper_without_a_payload() {
    let request = r#"{"operation":"a2a.limits"}"#;
    for (name, entry) in wrapped() {
        let answer = text(entry(&c(request)));
        let said = format!("{name} requires payload");
        assert!(
            answer.contains("invalid_argument") && answer.contains(&said),
            "{answer}"
        );
    }
    for answer in spawned("ish_ffi_call", request) {
        // The answer of `a2a.limits`, inside the notification.
        assert!(answer.contains("default_capacity"), "{answer}");
    }
}

#[test]
fn a_stream_wait_refuses_a_negative_number_and_a_command_with_company() {
    let wait = entries()
        .into_iter()
        .find(|(name, _)| *name == "ish_ffi_host_stream_wait")
        .unwrap()
        .1;
    for (request, said) in [
        (
            r#"{"stream":"s","ticket":-1}"#,
            "ticket must be a non-negative integer",
        ),
        (
            r#"{"stream":"s","ticket":1,"cell":-1,"operation":"agent.stream.advance"}"#,
            "cell must be a non-negative integer",
        ),
        (
            r#"{"command":{"action":"close","id":1},"stream":"s"}"#,
            "command goes alone: stream",
        ),
        (
            r#"{"command":{"action":"close","id":1},"ticket":1}"#,
            "command goes alone: ticket",
        ),
        (
            r#"{"command":{"action":"close","id":1},"operation":"x"}"#,
            "command goes alone: operation",
        ),
        (r#"{"ticket":1}"#, "requires stream"),
        (r#"{"stream":"s"}"#, "requires ticket"),
    ] {
        let answer = text(wait(&c(request)));
        assert!(
            answer.contains("invalid_argument") && answer.contains(said),
            "{request}: {answer}"
        );
    }
}

#[test]
fn a_spawned_entry_point_refuses_a_member_it_does_not_declare() {
    for (name, _) in entries().into_iter().chain(wrapped()) {
        // The entry points a spawned call may name: those with a completion form.
        if !(name.ends_with("_completion_v2")
            || name.ends_with("_run_completion")
            || name == "ish_ffi_call_with_completion_handlers"
            || name == "ish_ffi_host_stream_wait")
        {
            continue;
        }
        let request = if name == "ish_ffi_call_with_completion_handlers" {
            r#"{"operation":"a2a.message.send","payload":{},"zz_undeclared":1}"#
        } else {
            r#"{"zz_undeclared":1}"#
        };
        for answer in spawned(name, request) {
            assert!(answer.contains(STRAY), "{name}: {answer}");
        }
    }
}
