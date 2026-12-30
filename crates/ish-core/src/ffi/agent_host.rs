//! The host functions of an agent (its tools, workflows, host subagents and handlers) for as long as
//! a session, an ACP server or a session HTTP server uses them (`ish_ffi_agent_host_open_completion`).
//!
//! The host opens them once per call that starts, loads or serves sessions, names the handle in that
//! call and closes it. Each session and server keeps its own share; when the last one is gone the
//! host hears `__ish_agent_host_closed` and is never called again. Each turn asks the host through a
//! completion host of its own ([`TurnHost`]), closed when the turn ends, so nothing of an earlier turn
//! can reach the host during a later one.

use super::completion::{self, CompletionHost, CompletionRun, Inflight};
use super::host_wire_shape::{refusal, unknown_option};
use super::{invalid_argument, IshCompletionCallback, RunCancellation, UniversalHandleRegistry};
use dashmap::DashMap;
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};
use tokio_util::sync::CancellationToken;

/// Prefix of the handle of an agent's functions.
pub(super) const HANDLE_PREFIX: &str = "agent_host_";
/// The request member that names the handle in the operations that start, load or serve sessions.
pub(super) const REQUEST_MEMBER: &str = "agent_host";

/// The functions of one agent, kept by the handle and by every session and server that uses them.
pub(super) struct AgentHost {
    handle: String,
    notify: IshCompletionCallback,
    user_data: usize,
    timeout: Option<std::time::Duration>,
    /// The callback kinds the agent has (`completion::HANDLER_*`), `HANDLER_ASYNC_MODEL` folded away.
    handlers: u32,
}

impl Drop for AgentHost {
    fn drop(&mut self) {
        // From the notifier thread: the last share may go with a call the host's only thread waits in
        // (Node), or with a task of the runtime, and neither waits for the host.
        super::notifier::send(
            self.notify,
            self.user_data,
            completion::AGENT_HOST_CLOSED_NOTICE,
        );
    }
}

fn agent_hosts() -> &'static DashMap<String, Arc<AgentHost>> {
    static HOSTS: OnceLock<DashMap<String, Arc<AgentHost>>> = OnceLock::new();
    HOSTS.get_or_init(DashMap::new)
}

/// Keep the functions a host serves through `notify` and answer their handle.
pub(super) fn open(
    options: &Value,
    notify: IshCompletionCallback,
    user_data: usize,
    callback_timeout_ms: u32,
) -> Result<Value, String> {
    let options = options
        .as_object()
        .ok_or_else(|| invalid_argument("options_json must be an object"))?;
    if let Some(unknown) = options.keys().find(|key| *key != "handlers") {
        return Err(refusal(unknown_option(unknown, "", None)));
    }
    let handlers = match options.get("handlers") {
        None | Some(Value::Null) => 0,
        Some(value) => value
            .as_u64()
            .and_then(|bits| u32::try_from(bits).ok())
            .ok_or_else(|| invalid_argument("handlers must be a non-negative integer"))?,
    };
    let handlers = completion::handler_kinds(handlers)?;
    let handle = super::next_handle("agent_host");
    agent_hosts().insert(
        handle.clone(),
        Arc::new(AgentHost {
            handle: handle.clone(),
            notify,
            user_data,
            timeout: (callback_timeout_ms > 0)
                .then(|| std::time::Duration::from_millis(u64::from(callback_timeout_ms))),
            handlers,
        }),
    );
    Ok(json!({ "handle": handle }))
}

/// Give up the handle's share. A session or server that uses the functions keeps them.
pub(super) fn close_handle(handle: &str) -> bool {
    // Dropped after `remove` returned: the host's notice runs outside the map's shard lock.
    agent_hosts().remove(handle).is_some()
}

/// The handle of the functions an operation on an agent's sessions, or on its configuration, was given. It is released
/// when the operation ends, however it ends: the caller opened it for this call alone. What the operation made keeps the
/// functions for as long as it calls them.
pub(super) struct Given<'a> {
    reg: &'a UniversalHandleRegistry,
    handle: Option<String>,
}

impl<'a> Given<'a> {
    pub(super) fn of(reg: &'a UniversalHandleRegistry, op: &str, args: &Value) -> Self {
        let handle = args.get(REQUEST_MEMBER).and_then(Value::as_str);
        Self::held(reg, op, handle)
    }

    /// [`Self::of`] for a request that ends before it is read: the handle is found in its text. A quote inside a
    /// string is escaped, so only a member of the request (or of an object in it) reads like this; the SDKs write
    /// theirs last.
    pub(super) fn unread(reg: &'a UniversalHandleRegistry, op: &str, payload: &str) -> Self {
        let member = format!("\"{REQUEST_MEMBER}\"");
        let handle = payload.rmatch_indices(&member).find_map(|(at, _)| {
            let rest = payload[at + member.len()..]
                .trim_start()
                .strip_prefix(':')?;
            rest.trim_start().strip_prefix('"')?.split('"').next()
        });
        Self::held(reg, op, handle)
    }

    /// The operations that take the functions are those whose request has the member.
    fn held(reg: &'a UniversalHandleRegistry, op: &str, handle: Option<&str>) -> Self {
        let handle = handle.filter(|handle| handle.starts_with(HANDLE_PREFIX) && takes(op));
        Self {
            reg,
            handle: handle.map(str::to_string),
        }
    }
}

fn takes(op: &str) -> bool {
    super::abi_operation_schemas()["operations"][op]["request_schema"]["properties"]
        .get(REQUEST_MEMBER)
        .is_some()
}

impl Drop for Given<'_> {
    fn drop(&mut self) {
        if let Some(handle) = &self.handle {
            // nothing to say where it cannot be: the operation's own answer stands
            let _ = super::handles::release_handle(self.reg, handle);
        }
    }
}

/// The functions a request names, if it names any.
pub(super) fn named(args: &Value) -> Result<Option<Arc<AgentHost>>, String> {
    match args.get(REQUEST_MEMBER) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(handle)) => agent_hosts()
            .get(handle)
            .map(|host| Some(host.clone()))
            .ok_or_else(|| {
                invalid_argument(format!(
                    "Invalid agent host handle '{handle}' (closed or never opened)"
                ))
            }),
        Some(_) => Err(invalid_argument("agent_host must be a string")),
    }
}

impl AgentHost {
    /// The handle the functions were opened with (closed or not): what a blocking call reaches them by.
    pub(super) fn handle(&self) -> &str {
        &self.handle
    }

    /// Whether the agent has the callback kind `bit` (`completion::HANDLER_*`).
    pub(super) fn has(&self, bit: u32) -> bool {
        self.handlers & bit != 0
    }

    /// The way one turn asks the host, until it is closed or dropped. `cancel` is the turn's own token.
    pub(super) fn turn(self: &Arc<Self>, cancel: CancellationToken) -> TurnHost {
        let cancellation = RunCancellation {
            token: cancel.clone(),
            failure: Arc::default(),
        };
        TurnHost {
            run: Some(Box::new(CompletionRun {
                host: CompletionHost {
                    notify: self.notify,
                    user_data: self.user_data,
                    token: Some(cancel),
                    timeout: self.timeout,
                    closed: CancellationToken::new(),
                    inflight: Inflight::default(),
                    // A turn's failure is an event of the session's log, never an error of the call
                    // that prompted: no answer names the failed request.
                    answers_failures: true,
                },
                on_event: None,
                event_user_data: 0,
                events: self
                    .has(completion::HANDLER_EVENT)
                    .then(|| cancellation.clone()),
            })),
            cancellation,
            agent: self.clone(),
        }
    }
}

/// The host as one turn asks it. The callbacks built on it hold a share of it, so the pointers they
/// carry stay valid while any of them is left.
pub(super) struct TurnHost {
    /// Taken when dropped only.
    run: Option<Box<CompletionRun>>,
    cancellation: RunCancellation,
    agent: Arc<AgentHost>,
}

impl TurnHost {
    fn run(&self) -> &CompletionRun {
        self.run.as_deref().expect("held until dropped")
    }

    /// What the policy, lifecycle and model trampolines take as their `user_data`.
    pub(super) fn run_ptr(&self) -> usize {
        std::ptr::from_ref(self.run()) as usize
    }

    /// What the tool trampoline takes as its `user_data`.
    pub(super) fn tool_ptr(&self) -> usize {
        std::ptr::from_ref(&self.run().host) as usize
    }

    pub(super) fn agent(&self) -> &AgentHost {
        &self.agent
    }

    /// Hand one event of the turn to the host's event function and wait for it. A failing function
    /// cancels the turn; [`Self::failure`] then names why.
    pub(super) fn event(&self, event: &Value) {
        let run = self.run();
        if run.events.is_some() {
            super::off_the_worker(|| run.deliver_event(event));
        }
    }

    /// Why a host function ended the turn, if one did.
    pub(super) fn failure(&self) -> Option<String> {
        self.cancellation.failure.lock().clone()
    }

    /// End every request of the turn the host still has and make no other.
    pub(super) fn close(&self) {
        super::off_the_worker(|| self.run().host.close());
    }
}

impl Drop for TurnHost {
    fn drop(&mut self) {
        self.close();
        if let Some(run) = self.run.take() {
            // A thread that outlived the turn (an abandoned call) may still read it for a moment.
            completion::retire(run);
        }
    }
}

#[cfg(test)]
mod given_tests {
    use super::*;

    unsafe extern "C" fn ignores(
        _: u64,
        _: *const std::ffi::c_char,
        _: *const std::ffi::c_char,
        _: *mut std::ffi::c_void,
    ) {
    }

    #[test]
    fn a_request_that_ends_before_it_is_read_releases_the_functions() {
        let opened = || {
            let answer = open(&json!({}), ignores, 0, 0).unwrap();
            answer["handle"].as_str().unwrap().to_string()
        };
        // (not a number Rust reads, as a client's encoder may write it)
        let handle = opened();
        let request = format!(r#"{{"cwd": NaN, "agent_host": "{handle}"}}"#);
        let answer = crate::ffi::ish_invoke_json("session.start", &request);
        assert!(answer.contains(r#""ok":false"#), "{answer}");
        assert!(!agent_hosts().contains_key(&handle));
        // an operation that takes no functions leaves a handle it is only told of
        let handle = opened();
        let request = format!(r#"{{"x": NaN, "agent_host": "{handle}"}}"#);
        crate::ffi::ish_invoke_json("abi.validate", &request);
        assert!(close_handle(&handle));
    }
}
