//! What a user configures for sessions outside the program: the settings files, and what they say together.
//!
//! * [`file`]: the settings file, for the user (`<ish's data folder>/settings.json`) and for a project
//!   (`<folder>/.ish/settings.json`).
//! * [`resolve`]: one set of values from the client, the projects and the user. What an untrusted project file says
//!   can only make a session stricter.

pub mod file;
pub mod resolve;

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
