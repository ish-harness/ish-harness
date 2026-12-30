//! The program's own sign-in over ACP, when it has one: the `terminal`
//! auth method, `auth/status` with `auth/status_update`, and `logout`.

use super::{require_object, rpc, string_param, RpcError, Server};

use ish_data_plane::acp::jsonrpc;
use ish_data_plane::acp::method;
use ish_data_plane::events::{UiError, UiErrorCode};
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::Arc;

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
        let listed = self
            .auth_env_names
            .iter()
            .any(|name| format!("env_var:{name}") == method_id);
        if !listed {
            return Err(RpcError::invalid_params(format!(
                "unknown authentication method '{method_id}'"
            )));
        }
        // The variables are those the model can use: whichever of them holds a key, a turn runs.
        let set = self
            .auth_env_names
            .iter()
            .any(|name| (self.env_lookup)(name).is_some_and(|value| !value.is_empty()))
            || self
                .sign_in
                .as_ref()
                .is_some_and(|sign_in| sign_in.signed_in());
        if set {
            Ok(json!({}))
        } else {
            Err(rpc(UiError::new(
                UiErrorCode::AuthRequired,
                format!(
                    "authentication required: set the environment variable {}",
                    self.auth_env_names.join(" or ")
                ),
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
