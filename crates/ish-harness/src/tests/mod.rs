//! Unit tests of the session that serves a call's host requests (they need the crate's private items).

/// The sessions of these tests that name no store go to a folder of this program.
#[path = "../../../ish-testkit/own_home.rs"]
mod own_home;

mod agent_host_close;
mod borrowed_handles;
mod cancel_notice;
mod failure_kept;
mod first_pull;
mod handle_release;
mod notify_returns;
mod pull_fault;
mod request_cancellation;
mod retained_request;
mod session_request;
mod stream_drop;
mod undecodable_event;
