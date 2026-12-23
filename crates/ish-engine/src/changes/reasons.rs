//! Why a file is not recorded, or did not go back: the word an operation answers with and the text
//! a reader gets. Whoever finds the reason names both; the journal keeps both.

use ish_data_plane::events::{RecordReason as Word, UiError};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::io::{Error, ErrorKind};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Why {
    pub word: Word,
    pub text: Cow<'static, str>,
}

impl Why {
    pub(crate) const fn known(word: Word, text: &'static str) -> Self {
        Self {
            word,
            text: Cow::Borrowed(text),
        }
    }

    pub(crate) fn new(word: Word, text: impl Into<String>) -> Self {
        Self {
            word,
            text: Cow::Owned(text.into()),
        }
    }

    /// The system refused something. What it says of the disk is that, on every system; all else
    /// is `otherwise`.
    pub(crate) fn io(what: &str, error: &Error, otherwise: Word) -> Self {
        Self::new(
            io_word(error).unwrap_or(otherwise),
            format!("{what}: {error}"),
        )
    }

    /// The same reason, for what came of it.
    pub(crate) fn of(&self, what: &str) -> Self {
        Self::new(self.word, format!("{what}: {}", self.text))
    }
}

/// The word for an error whose kind says enough.
pub(crate) fn io_word(error: &Error) -> Option<Word> {
    match error.kind() {
        ErrorKind::StorageFull | ErrorKind::QuotaExceeded => Some(Word::DiskFull),
        ErrorKind::ReadOnlyFilesystem => Some(Word::ReadOnly),
        _ => None,
    }
}

impl std::fmt::Display for Why {
    fn fmt(&self, to: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        to.write_str(&self.text)
    }
}

impl std::ops::Deref for Why {
    type Target = str;

    fn deref(&self) -> &str {
        &self.text
    }
}

/// Why something that was asked of the record was not done.
#[derive(Debug, Clone)]
pub enum Fault {
    /// Not now: the session is closed, or a call of it runs.
    Conflict(&'static str),
    /// The record could not be read or written, or does not hold what was asked for.
    Broken(Why),
    /// The session did not take what was to be written with it.
    Session(UiError),
}

impl Fault {
    /// As the reason something is not recorded.
    pub(crate) fn why(&self) -> Why {
        match self {
            Self::Broken(why) => why.clone(),
            other => Why::new(Word::Interrupted, other.to_string()),
        }
    }
}

impl From<Why> for Fault {
    fn from(why: Why) -> Self {
        Self::Broken(why)
    }
}

impl std::fmt::Display for Fault {
    fn fmt(&self, to: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        to.write_str(self)
    }
}

impl std::ops::Deref for Fault {
    type Target = str;

    fn deref(&self) -> &str {
        match self {
            Self::Conflict(text) => text,
            Self::Broken(why) => why,
            Self::Session(error) => &error.message,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The same failure has the same word on every system, whatever it calls it.
    #[test]
    fn a_full_or_read_only_disk_is_known_by_its_kind() {
        // EROFS and ERROR_WRITE_PROTECT, ENOSPC and ERROR_DISK_FULL
        let codes = if cfg!(windows) { (19, 112) } else { (30, 28) };
        let word = |code| {
            let error = Error::from_raw_os_error(code);
            Why::io("its copy could not be written", &error, Word::Permission).word
        };
        assert_eq!(word(codes.0), Word::ReadOnly);
        assert_eq!(word(codes.1), Word::DiskFull);
        let denied = ErrorKind::PermissionDenied.into();
        let why = Why::io("the folder cannot be read", &denied, Word::Permission);
        assert_eq!(why.word, Word::Permission);
        // the text does not decide
        let odd = Error::other("git ignores more than 5 MiB");
        assert_eq!(Why::io("x", &odd, Word::Permission).word, Word::Permission);
    }
}
