//! The word for each text that says why a file is not recorded, or did not go back.

use super::{objects, paths, scan};
use ish_data_plane::events::RecordReason as Word;

/// The first that a text holds decides: a cause comes before what it kept from happening.
const WORDS: &[(&str, Word)] = &[
    (objects::DISK_FULL, Word::DiskFull),
    (objects::HOLDS_SECRET, Word::Secret),
    (paths::CREDENTIALS, Word::Secret),
    (scan::TOO_SLOW, Word::TooSlow),
    ("did not answer within", Word::TooSlow),
    ("took too long", Word::TooSlow),
    ("no time to read", Word::TooSlow),
    ("kept changing", Word::TooSlow),
    ("before the session was forked", Word::Forked),
    ("were cleared", Word::Cleared),
    ("its copy is no longer kept", Word::Cleared),
    ("its copy is damaged", Word::Cleared),
    ("git no longer holds", Word::Cleared),
    ("larger than", Word::TooLarge),
    (" MiB", Word::TooLarge),
    ("more than", Word::TooManyFiles),
    ("cannot use the repository", Word::NestedRepository),
    ("cache folder", Word::Ignored),
    ("git ignores", Word::Ignored),
    ("git's own files", Word::Ignored),
    ("ish's own files", Word::Ignored),
    ("Read-only file system", Word::ReadOnly),
    ("read-only", Word::ReadOnly),
    ("outside the session's folders", Word::FolderMissing),
    ("was not watched", Word::FolderMissing),
    ("is not there", Word::FolderMissing),
    ("not valid text", Word::SpecialFile),
    ("neither a file", Word::SpecialFile),
    ("a folder", Word::SpecialFile),
    ("is a link now", Word::SpecialFile),
    ("cannot be", Word::Permission),
    ("could not be written", Word::Permission),
    ("could not be read", Word::Permission),
    ("git", Word::GitFailed),
];

pub(crate) fn word(why: &str) -> Word {
    WORDS
        .iter()
        .find(|(part, _)| why.contains(part))
        .map_or(Word::Interrupted, |(_, word)| *word)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_text_has_its_word() {
        for (why, expected) in [
            (
                "what is there now could not be kept: the disk is full or nearly full",
                Word::DiskFull,
            ),
            (
                "what it was is not kept: larger than 32 MiB",
                Word::TooLarge,
            ),
            (
                "it is not in a git repository and holds more than 20000 files",
                Word::TooManyFiles,
            ),
            (
                "it is not in a git repository and holds more than 256 MiB",
                Word::TooLarge,
            ),
            (
                "more than 64 repositories in the workspace",
                Word::TooManyFiles,
            ),
            ("git ls-files did not answer within 10 s", Word::TooSlow),
            ("git ls-files failed: fatal", Word::GitFailed),
            ("could not run git: not found", Word::GitFailed),
            (
                "git cannot use the repository in it",
                Word::NestedRepository,
            ),
            (
                "commands are not watched in the files git ignores",
                Word::Ignored,
            ),
            ("a dependency or cache folder", Word::Ignored),
            ("the folder cannot be read: denied", Word::Permission),
            ("it cannot be looked at: denied", Word::Permission),
            (
                "its copy could not be written: Read-only file system",
                Word::ReadOnly,
            ),
            ("the folder is not there", Word::FolderMissing),
            ("it lies outside the session's folders", Word::FolderMissing),
            ("neither a file, a folder nor a link", Word::SpecialFile),
            ("the copies of this checkpoint were cleared", Word::Cleared),
            (
                "the checkpoint is from before the session was forked",
                Word::Forked,
            ),
            (
                "the process ended while a background job ran",
                Word::Interrupted,
            ),
            ("the workspace was not listed before", Word::Interrupted),
        ] {
            assert_eq!(word(why), expected, "{why}");
        }
    }
}
