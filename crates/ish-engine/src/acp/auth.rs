//! Sign-in an ACP server offers when its program keeps credentials of its own: the `terminal`
//! auth method, `auth/status` with `auth/status_update`, and `logout`.

pub use ish_data_plane::acp::mapping::TerminalAuth;
use serde_json::Value;

/// The program's sign-in. A server without one offers only the `env_var:` methods.
pub trait SignIn: Send + Sync {
    /// The interactive sign-in, offered to a client that runs terminal sign-ins.
    fn terminal(&self) -> TerminalAuth;
    /// The `auth/status` result: `state` (`authenticated`, `unauthenticated` or
    /// `not_required`) and `accounts` for display. It never holds a credential.
    fn status(&self) -> Value;
    /// Removes what the sign-in stored.
    fn logout(&self) -> Result<(), String>;
    /// Whether a turn has what it needs to call the provider.
    fn signed_in(&self) -> bool {
        self.status()["state"] != "unauthenticated"
    }
}
