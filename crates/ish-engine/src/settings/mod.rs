//! What a user configures for sessions outside the program: settings files, permission rules, trusted folders and
//! hooks.
//!
//! * [`file`]: the settings file, for the user (`<ish's data folder>/settings.json`) and for a project
//!   (`<folder>/.ish/settings.json`).
//! * [`rules`]: permission rules, and [`decide`]: what happens to a call.
//! * [`project`]: what a project's folder brings, and the hash trust is bound to.
//! * [`trust`]: which folders the user trusts, bound to the content of the folder's settings file and of the programs in
//!   the folder that it starts, and the rules the user keeps for a folder. Never stored in the folder.
//! * [`hooks`]: commands run at points of a session.
//! * [`resolve`]: one set of values from the client, the projects and the user. What an untrusted project file says
//!   can only make a session stricter.

pub mod decide;
pub mod file;
pub mod hooks;
pub mod project;
pub mod resolve;
pub mod rules;
pub mod trust;

/// The settings file of a project, from its folder.
pub const PROJECT_FILE: &str = ".ish/settings.json";

/// The SHA-256 of a settings file's bytes, in hex: what trust is bound to.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct ContentHash(pub(crate) String);

impl ContentHash {
    pub fn of(bytes: &[u8]) -> Self {
        Self(crate::crypto::hash_sha256(bytes))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}
