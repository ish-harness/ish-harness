//! The `_ish/...` requests and `session/set_title`: each is one session operation. Its members are
//! those of the HTTP body, plus `sessionId`.

use super::{require_object, session_rpc, string_param};
use crate::session::{self, call_host, SessionHost};
use ish_data_plane::acp::jsonrpc::RpcError;
use ish_data_plane::acp::method;
use serde_json::Value;

/// The operation behind an extension request.
pub(super) fn operation(name: &str) -> Option<&'static str> {
    Some(match name {
        method::ISH_QUEUE_ADD => "session.enqueue",
        method::ISH_QUEUE_LIST => "session.queue",
        method::ISH_QUEUE_UPDATE => "session.update_queued",
        method::ISH_QUEUE_REMOVE => "session.remove_queued",
        method::ISH_QUEUE_RESUME => "session.resume_queue",
        method::ISH_PLAN_ANSWER => "session.answer_plan",
        method::ISH_RULES_LIST => "session.rules",
        method::ISH_RULES_REMOVE => "session.remove_rule",
        method::ISH_TRUST_GET => "session.trust",
        method::ISH_TRUST_SET => "session.set_trust",
        method::ISH_FOLDERS_ADD => "session.add_folder",
        method::ISH_FOLDERS_REMOVE => "session.remove_folder",
        method::ISH_CHECKPOINTS_LIST => "session.checkpoints",
        method::ISH_CHECKPOINTS_PREVIEW => "session.preview_checkpoint",
        method::ISH_CHECKPOINTS_RESTORE => "session.restore_checkpoint",
        method::ISH_CHECKPOINTS_CLEAR_FILES => "session.clear_checkpoint_files",
        method::ISH_CHANGES => "session.changes",
        method::ISH_INFO => "session.info",
        method::ISH_HISTORY => "session.history",
        method::ISH_SEARCH => "session.search",
        method::ISH_FORK => "session.fork",
        method::ISH_COMPACT => "session.compact",
        method::ISH_JOBS_LIST => "session.jobs",
        method::ISH_JOBS_END => "session.end_job",
        method::ISH_JOBS_OUTPUT => "session.job_output",
        method::SESSION_SET_TITLE => "session.set_title",
        _ => return None,
    })
}

/// The extension requests that work, for `initialize`.
pub(super) fn served() -> Vec<&'static str> {
    let requests = method::ISH_REQUESTS.iter().copied();
    requests
        .filter(|name| operation(name).is_some_and(session::built))
        .collect()
}

pub(super) async fn call(host: &SessionHost, name: &str, params: Value) -> Result<Value, RpcError> {
    require_object(&params)?;
    let operation = operation(name).unwrap_or_default();
    let mut members = params.as_object().cloned().unwrap_or_default();
    // ACP's own member for any request
    members.remove("_meta");
    if name == method::ISH_SEARCH {
        let found = call_host(host, operation, members).await;
        return found.map_err(|error| RpcError::from_ui(&error));
    }
    let id = string_param(&params, "sessionId")?;
    members.remove("sessionId");
    let answer = session::call(host, operation, id, members).await;
    answer.map_err(|error| session_rpc(&params, error))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_listed_method_has_its_operation() {
        let listed = method::ISH_REQUESTS;
        let mut operations: Vec<_> = listed.iter().map(|name| operation(name)).collect();
        assert!(operations.iter().all(Option::is_some), "{operations:?}");
        operations.sort();
        operations.dedup();
        assert_eq!(operations.len(), listed.len());
        assert_eq!(operation("_ish/session/else"), None);
    }
}
