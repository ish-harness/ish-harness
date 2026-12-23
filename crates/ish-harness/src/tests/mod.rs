//! Unit tests of the session that serves a call's host requests (they need the crate's private items).

mod agent_host_close;
mod borrowed_handles;
mod cancel_notice;
mod failure_kept;
mod first_pull;
mod handle_release;
mod notify_returns;
mod pull_fault;
mod request_cancellation;
mod session_request;
mod stream_drop;
mod undecodable_event;
