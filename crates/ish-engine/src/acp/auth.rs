//! Sign-in an ACP server offers when its program keeps credentials of its own: the `terminal`
//! auth method, `auth/status` with `auth/status_update`, and `logout`.

use super::{require_object, rpc, string_param, RpcError, Server};

use ish_data_plane::acp::jsonrpc;
pub use ish_data_plane::acp::mapping::TerminalAuth;
use ish_data_plane::acp::method;
use ish_data_plane::events::{UiError, UiErrorCode};
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::Arc;

/// The program's sign-in. A server without one offers only the `env_var:` methods.
///
/// `status` and `logout` run on the blocking pool: a credential store may take its time.
pub trait SignIn: Send + Sync {
    /// The interactive sign-in, offered to a client that runs terminal sign-ins.
    fn terminal(&self) -> TerminalAuth;
    /// The `auth/status` result: `state` (`authenticated`, `unauthenticated`, `not_required` or
    /// `unknown`) and `accounts` for display. It never holds a credential.
    fn status(&self) -> Value;
    /// Removes what the sign-in stored.
    fn logout(&self) -> Result<(), String>;
    /// Whether a turn has what it needs to call the provider.
    fn signed_in(&self) -> bool {
        self.status()["state"] != "unauthenticated"
    }
}

impl Server {
    /// Answers `authenticate`, `auth/status` or `logout` of a program with a sign-in of its own.
    pub(super) fn account_request(self: &Arc<Self>, id: Value, name: String, params: Value) {
        let server = self.clone();
        tokio::task::spawn_blocking(move || {
            let result = match name.as_str() {
                method::AUTH_STATUS => return server.auth_status(&id, &params),
                method::LOGOUT => server.logout(&params),
                _ => server.authenticate(&params),
            };
            server.answer(&id, result);
            server.report_auth_now();
        });
    }

    pub(super) fn authenticate(&self, params: &Value) -> Result<Value, RpcError> {
        require_object(params)?;
        let method_id = string_param(params, "methodId")?;
        if let Some(sign_in) = &self.sign_in {
            // the protocol sends no `authenticate` for it; a client that does learns whether it worked
            if sign_in.terminal().id == method_id {
                return if sign_in.signed_in() {
                    Ok(json!({}))
                } else {
                    Err(rpc(UiError::new(
                        UiErrorCode::AuthRequired,
                        "authentication required: the sign-in stored no key",
                    )
                    .with_details(json!({"variables": self.auth_env_names}))))
                };
            }
        }
        if self.auth_env_names.is_empty() {
            return Ok(json!({}));
        }
        let Some(name) = self
            .auth_env_names
            .iter()
            .find(|name| format!("env_var:{name}") == method_id)
        else {
            return Err(RpcError::invalid_params(format!(
                "unknown authentication method '{method_id}'"
            )));
        };
        let set = (self.env_lookup)(name).is_some_and(|value| !value.is_empty())
            || self
                .sign_in
                .as_ref()
                .is_some_and(|sign_in| sign_in.signed_in());
        if set {
            Ok(json!({}))
        } else {
            Err(rpc(UiError::new(
                UiErrorCode::AuthRequired,
                format!("authentication required: set the environment variable {name}"),
            )
            .with_details(json!({"variables": self.auth_env_names}))))
        }
    }

    fn auth_status(&self, id: &Value, params: &Value) {
        if let Err(error) = require_object(params) {
            return self.link.respond_error(id, &error);
        }
        if let Some(sign_in) = &self.sign_in {
            // held over the answer: the client gets the answer and the updates in this order
            let mut reported = self.auth_reported.lock();
            let now = sign_in.status();
            self.link.respond(id, now.clone());
            *reported = Some(now);
        }
    }

    fn logout(&self, params: &Value) -> Result<Value, RpcError> {
        require_object(params)?;
        if let Some(sign_in) = &self.sign_in {
            sign_in
                .logout()
                .map_err(|message| RpcError::new(jsonrpc::INTERNAL_ERROR, message))?;
        }
        Ok(json!({}))
    }

    /// Looks at the sign-in's status, without holding up the caller, and sends
    /// `auth/status_update` when it is no longer what the client knows (someone signed in or out
    /// in a terminal meanwhile, say). The first look, at `initialize`, sends nothing.
    pub(super) fn report_auth(self: &Arc<Self>) {
        if self.sign_in.is_some() && self.initialized.load(Ordering::SeqCst) {
            let server = self.clone();
            tokio::task::spawn_blocking(move || server.report_auth_now());
        }
    }

    fn report_auth_now(&self) {
        let Some(sign_in) = &self.sign_in else {
            return;
        };
        let mut reported = self.auth_reported.lock();
        let now = sign_in.status();
        if reported.as_ref().is_some_and(|known| *known != now) {
            self.link.notify(method::AUTH_STATUS_UPDATE, now.clone());
        }
        *reported = Some(now);
    }
}
