//! The sign-in of a program that keeps credentials of its own, for every adapter of its sessions.

use super::SessionHost;
use serde_json::{json, Value};

pub use ish_data_plane::acp::mapping::TerminalAuth;

/// The program's sign-in, which its [`super::SessionFactory`] gives. `status` and `logout` may
/// take their time (a credential store may ask the person first): call them where blocking is fine.
pub trait SignIn: Send + Sync {
    /// The interactive sign-in, offered to a client that runs terminal sign-ins.
    fn terminal(&self) -> TerminalAuth;
    /// `state` (`authenticated`, `unauthenticated`, `not_required` or `unknown`) and `accounts`
    /// for display, as ACP's `auth/status` answers it. It never holds a credential.
    fn status(&self) -> Value;
    /// Removes what the sign-in stored.
    fn logout(&self) -> Result<(), String>;
    /// Whether a turn has what it needs to call the provider.
    fn signed_in(&self) -> bool {
        self.status()["state"] != "unauthenticated"
    }
}

impl SessionHost {
    /// Who the agent is signed in as ([`SignIn::status`]); `unknown` for a program without a
    /// sign-in of its own. Blocks as [`SignIn`] does.
    pub fn auth_status(&self) -> Value {
        match self.factory().sign_in() {
            Some(sign_in) => sign_in.status(),
            None => json!({"state": "unknown"}),
        }
    }
}
