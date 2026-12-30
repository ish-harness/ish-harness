//! The session operations that take a session's handle, or the agent of its store, and are carried
//! out by the core as they are (`engine::session::call`).

use super::sessions::{self, host_of, opened, session_handle, string_field, ui_error};
use super::{agent_host, invalid_argument};
use crate::engine::session::{call, call_host, LoadOptions};
use serde_json::{Map, Value};

pub(super) fn dispatch(op: &str, args: &Value) -> Option<Result<Value, String>> {
    Some(match op {
        "session.enqueue" => on_session(op, args),
        "session.queue" => on_session(op, args),
        "session.update_queued" => on_session(op, args),
        "session.remove_queued" => on_session(op, args),
        "session.resume_queue" => on_session(op, args),
        "session.answer_question" => on_session(op, args),
        "session.answer_plan" => on_session(op, args),
        "session.rules" => on_session(op, args),
        "session.remove_rule" => on_session(op, args),
        "session.trust" => on_session(op, args),
        "session.set_trust" => on_session(op, args),
        "session.add_folder" => on_session(op, args),
        "session.remove_folder" => on_session(op, args),
        "session.checkpoints" => on_session(op, args),
        "session.preview_checkpoint" => on_session(op, args),
        "session.restore_checkpoint" => on_session(op, args),
        "session.clear_checkpoint_files" => on_session(op, args),
        "session.changes" => on_session(op, args),
        "session.set_title" => on_session(op, args),
        "session.info" => on_session(op, args),
        "session.history" => on_session(op, args),
        "session.compact" => on_session(op, args),
        "session.job_output" => on_session(op, args),
        "session.fork" => fork(args),
        "session.search" => on_host(op, args),
        "session.list" => on_host(op, args),
        "session.delete" => delete(args),
        _ => return None,
    })
}

/// The members of a request but for those that say whose it is.
fn members(args: &Value, of: &[&str]) -> Map<String, Value> {
    let mut members = args.as_object().cloned().unwrap_or_default();
    members.retain(|name, _| !of.contains(&name.as_str()));
    members
}

fn on_session(op: &str, args: &Value) -> Result<Value, String> {
    let (_, entry) = session_handle(args)?;
    let (op, members) = (op.to_string(), members(args, &["handle"]));
    super::run_on_shared_ffi_runtime_no_enter(async move {
        let id = entry.session.id();
        call(entry.host.host(), &op, id, members).await
    })?
    .map_err(ui_error)
}

const AGENT: [&str; 2] = ["agent", "agent_host"];

fn host_named(args: &Value) -> Result<std::sync::Arc<sessions::HostEntry>, String> {
    let agent = args
        .get("agent")
        .ok_or_else(|| invalid_argument("agent is required (the agent definition)"))?;
    let functions = agent_host::named(args)?;
    host_of(agent, functions.as_deref(), false)
}

fn on_host(op: &str, args: &Value) -> Result<Value, String> {
    let host = host_named(args)?;
    let (op, members) = (op.to_string(), members(args, &AGENT));
    super::run_on_shared_ffi_runtime_no_enter(
        async move { call_host(host.host(), &op, members).await },
    )?
    .map_err(ui_error)
}

fn delete(args: &Value) -> Result<Value, String> {
    let id = string_field(args, "session_id")?.to_string();
    let host = host_named(args)?;
    super::run_on_shared_ffi_runtime_no_enter(async move {
        call(host.host(), "session.delete", &id, Map::new()).await
    })?
    .map_err(ui_error)
}

/// The copy is opened for the caller, with the functions and the MCP servers of its source.
fn fork(args: &Value) -> Result<Value, String> {
    let (_, entry) = session_handle(args)?;
    let members = members(args, &["handle"]);
    // From the source itself: the handle its functions were opened with is closed once a session has them.
    let host = match entry.session.served_by() {
        Some(factory) => entry.host.host().with_factory(factory),
        None => entry.host.without_functions()?,
    };
    sessions::open_owned(async move {
        let source = &entry.session;
        let forked = call(&host, "session.fork", source.id(), members).await;
        let mut forked = forked.map_err(ui_error)?;
        let id = forked["session_id"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let options = LoadOptions::from(Some(source.mcp_server_specs()));
        let loaded = host.load_session_held(&id, options).await;
        let loaded = loaded.map_err(ui_error)?;
        let hold = loaded.hold.unwrap_or_else(|| loaded.session.hold());
        let handle = opened(
            entry.host.clone(),
            loaded.session,
            hold,
            loaded.last_sequence,
        );
        for name in ["handle", "last_sequence"] {
            forked[name] = handle[name].clone();
        }
        Ok(forked)
    })
}
