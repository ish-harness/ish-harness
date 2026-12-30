//! Where a warning of ish goes: to the program's tracing subscriber, or, where it has set none, to stderr as
//! one line `ish: warning: ...`. ish installs no subscriber, so a program can always set its own. Every warning
//! is raised with [`ish_warn!`]; a test below refuses one that goes round it.

use crate::data_plane::redact::Redactor;
use std::io::Write;

/// The longest line, in characters: a warning can quote what a host or a server said.
const MAX_CHARS: usize = 2000;

/// `tracing::warn!` for a message given as `format!` takes it: masked, bounded and never lost.
macro_rules! ish_warn {
    ($($text:tt)+) => {{
        let line = $crate::warnings::line(&format!($($text)+));
        if $crate::warnings::unwatched() {
            $crate::warnings::write(&mut std::io::stderr(), &line);
        } else {
            tracing::warn!("{line}");
        }
    }};
}
pub(crate) use ish_warn;

/// Whether an event raised here reaches no subscriber. `dispatcher::has_been_set` does not tell: it is true for
/// good once any task has carried the empty subscriber with it, as the core's own tasks do.
pub(crate) fn unwatched() -> bool {
    tracing::dispatcher::get_default(|dispatch| dispatch.is::<tracing::subscriber::NoSubscriber>())
}

/// `text` as it may leave the core: the secrets of this process and what has the form of one are hidden, it
/// is one line, and it is no longer than [`MAX_CHARS`].
pub(crate) fn line(text: &str) -> String {
    let known = Redactor::default();
    for masker in crate::ffi::global_registry().maskers.iter() {
        known.follow(masker.value());
    }
    for other in crate::caps::jobs::live_redactors() {
        known.join(&other);
    }
    (known.mask(text).chars().take(MAX_CHARS))
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// A stderr that is closed or full loses the warning and nothing else.
pub(crate) fn write(to: &mut impl Write, line: &str) {
    let _ = to.write_all(format!("ish: warning: {line}\n").as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Closed;

    impl Write for Closed {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
    }

    #[test]
    fn a_warning_is_one_line_and_a_closed_stderr_loses_only_it() {
        let mut out = Vec::new();
        write(&mut out, &line("first\nsecond"));
        assert_eq!(out, b"ish: warning: first second\n");
        assert_eq!(line(&"é".repeat(MAX_CHARS + 1)).chars().count(), MAX_CHARS);
        write(&mut Closed, "lost");
    }

    #[test]
    fn a_thread_with_a_subscriber_is_watched() {
        let _log = tracing::subscriber::set_default(crate::ffi::log_capture::Warnings::default());
        assert!(!unwatched());
    }

    #[test]
    fn no_library_raises_a_warning_that_goes_round_this_module() {
        fn read(folder: &std::path::Path, found: &mut Vec<String>) {
            for entry in std::fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    read(&path, found);
                } else if path.extension().is_some_and(|kind| kind == "rs")
                    && !path.ends_with("ish-core/src/warnings.rs")
                {
                    for line in std::fs::read_to_string(&path).unwrap().lines() {
                        let raised = ["warn", "error", "event"]
                            .iter()
                            .any(|level| line.contains(&format!("tracing::{level}!")));
                        let imported = line.trim_start().starts_with("use tracing::")
                            && !line.contains("use tracing::instrument");
                        if raised || imported {
                            found.push(format!("{}: {}", path.display(), line.trim()));
                        }
                    }
                }
            }
        }
        let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap();
        let mut found = Vec::new();
        for member in std::fs::read_dir(crates).unwrap() {
            let sources = member.unwrap().path().join("src");
            if sources.is_dir() {
                read(&sources, &mut found);
            }
        }
        assert!(found.is_empty(), "{found:#?}");
    }
}
