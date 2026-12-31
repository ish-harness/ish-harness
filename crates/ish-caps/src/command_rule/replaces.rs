//! Whether a command removes, moves or replaces something that is run later: `mv tools old` and then `mv evil tools`
//! replace a hook's program without naming it.
//!
//! What such a command takes away or writes is looked at with all in it ([`FolderSet::removal_runs_later`]). What it
//! only reads is judged like any other argument, by the caller. Where the arguments are not of the plain form known
//! here, every one of them is looked at.
//!
//! [`FolderSet::removal_runs_later`]: crate::workspace::FolderSet::removal_runs_later

use super::{programs, CommandScope};
use std::path::Path;

/// The command of git: its first word that is neither an option nor an option's value.
fn git_command(arguments: &[String]) -> Option<usize> {
    let mut at = 0;
    while let Some(word) = arguments.get(at) {
        if !word.starts_with('-') {
            return Some(at);
        }
        let takes_a_value = matches!(
            word.as_str(),
            "-C" | "-c"
                | "--git-dir"
                | "--work-tree"
                | "--namespace"
                | "--super-prefix"
                | "--config-env"
                | "--attr-source"
        );
        at += if takes_a_value { 2 } else { 1 };
    }
    None
}

/// A command that removes, moves or replaces files its arguments name: the program, `git mv` and `git rm` as `mv` and `rm` of git, and what follows it.
fn command(words: &[String]) -> Option<(String, bool, &[String])> {
    let name = programs::base_name(&words[0]);
    let (name, of_git, arguments) = if name == "git" {
        let at = 1 + git_command(&words[1..])?;
        (words[at].clone(), true, &words[at + 1..])
    } else {
        (name, false, &words[1..])
    };
    let known = match name.as_str() {
        "mv" | "rm" => true,
        "cp" | "ln" | "rmdir" | "install" => !of_git,
        _ => false,
    };
    known.then_some((name, of_git, arguments))
}

/// The arguments of `cp`, `mv`, `ln` or `install`, read in the form that is known.
#[derive(Default)]
struct Arguments<'a> {
    /// The letters of the options.
    letters: String,
    /// `-t FOLDER`.
    into: Option<&'a str>,
    operands: Vec<&'a str>,
}

impl<'a> Arguments<'a> {
    /// `None`: there is an option that is not known.
    fn read(program: &str, arguments: &'a [String]) -> Option<Self> {
        let (flags, with_value) = match program {
            "cp" => ("afinprRvulsLPHdT", "t"),
            "mv" => ("finvT", "t"),
            "ln" => ("sfnhvTr", "t"),
            _ => ("dDvpT", "mogt"),
        };
        let mut read = Self::default();
        let mut words = arguments.iter();
        while let Some(word) = words.next() {
            if let Some(folder) = word.strip_prefix("--target-directory=") {
                read.into = Some(folder);
                continue;
            }
            let Some(letters) = word.strip_prefix('-').filter(|rest| !rest.is_empty()) else {
                read.operands.push(word);
                continue;
            };
            for (at, letter) in letters.char_indices() {
                if flags.contains(letter) {
                    read.letters.push(letter);
                    continue;
                }
                if !with_value.contains(letter) {
                    return None;
                }
                let attached = &letters[at + letter.len_utf8()..];
                let value = if attached.is_empty() {
                    words.next()?
                } else {
                    attached
                };
                if letter == 't' {
                    read.into = Some(value);
                }
                break;
            }
        }
        Some(read)
    }

    fn has(&self, letter: char) -> bool {
        self.letters.contains(letter)
    }
}

/// Whether the command takes away or writes something that is run later, or a
/// folder that holds it.
pub(super) fn replaces_what_runs(words: &[String], scope: &CommandScope<'_>, cwd: &Path) -> bool {
    let Some((program, of_git, arguments)) = command(words) else {
        return false;
    };
    let full = |name: &str| {
        !name.is_empty() && scope.folders.removal_runs_later(cwd, name, scope.programs)
    };
    if of_git {
        // Names that are no paths: read from a file, a pattern, or from the top of the repository.
        let other = |word: &String| {
            word.starts_with("--pathspec-from-file")
                || word.starts_with(':')
                || word.contains(['*', '?', '['])
        };
        if arguments.iter().any(other) {
            return true;
        }
    }
    if matches!(program.as_str(), "rm" | "rmdir") {
        let mut only_operands = false;
        return arguments.iter().any(|word| {
            if !only_operands && word.starts_with('-') && word != "-" {
                only_operands = word == "--";
                return false;
            }
            full(word)
        });
    }
    let written =
        Arguments::read(&program, arguments).and_then(|read| entries_written(&program, &read, cwd));
    match written {
        Some(entries) => entries.iter().any(|entry| full(entry)),
        None => any_argument(arguments, full),
    }
}

/// The entries the command writes, those `mv` takes away, and those that get a second name, through which what they
/// hold can be written later; `None`: its form is not known.
fn entries_written(program: &str, read: &Arguments<'_>, cwd: &Path) -> Option<Vec<String>> {
    let owned = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
    if program == "install" && read.has('d') {
        return Some(owned(&read.operands));
    }
    let (sources, target) = match (read.into, read.operands.as_slice()) {
        (_, []) => return None,
        (Some(folder), sources) => (sources, folder),
        (None, [only]) if program == "ln" => (std::slice::from_ref(only), "."),
        (None, [_]) => return None,
        (None, [sources @ .., target]) => (sources, *target),
    };
    // `cp -r a/. .` writes what is in `a`, under names that are not told.
    let all_in_it = |name: &&str| {
        matches!(*name, "." | "..") || ["/", "/.", "/.."].iter().any(|end| name.ends_with(end))
    };
    if sources.iter().any(all_in_it) {
        return None;
    }
    // What the full check finds in the target holds for `-n` with a link to a folder, whichever of the two it writes.
    let into = read.into.is_some() || cwd.join(target).is_dir() && !read.has('T');
    let mut entries: Vec<String> = Vec::new();
    if !into || program == "ln" && (read.has('n') || read.has('h')) {
        entries.push(target.to_string());
    }
    if into {
        for source in sources {
            let name = Path::new(source).file_name()?.to_str()?;
            entries.push(Path::new(target).join(name).to_str()?.to_string());
        }
    }
    if matches!(program, "mv" | "ln") || program == "cp" && (read.has('l') || read.has('s')) {
        entries.extend(owned(sources));
    }
    Some(entries)
}

/// Whether `full` holds for an argument or a value attached to an option.
fn any_argument(arguments: &[String], full: impl Fn(&str) -> bool) -> bool {
    arguments.iter().any(|word| {
        if !word.starts_with('-') {
            return full(word);
        }
        if let Some((_, value)) = word.split_once('=') {
            return full(value);
        }
        // `-tFOLDER`, also after other letters.
        !word.starts_with("--") && word.char_indices().skip(2).any(|(at, _)| full(&word[at..]))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_of_git_is_no_option_and_no_value() {
        for (text, wanted) in [
            ("git rm x", true),
            ("git -C dir rm x", true),
            ("git -c a=b --no-pager mv x y", true),
            ("git --git-dir=x rm y", true),
            ("git commit -m rm .", false),
            ("git -C rm status", false),
            ("git log mv", false),
            ("git cp x", false),
            ("git", false),
            ("/bin/mv a b", true),
            ("echo rm", false),
        ] {
            let words: Vec<String> = text.split(' ').map(str::to_string).collect();
            assert_eq!(command(&words).is_some(), wanted, "{text}");
        }
    }
}
