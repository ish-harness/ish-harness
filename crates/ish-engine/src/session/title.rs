//! The title of a session: derived from its first prompt, given by the user, or written by a
//! model on request.
//!
//! A title is one line of bounded length and never holds what looks like a secret, whoever gave
//! it. The user's title is never replaced by one ish derives or a model writes.

use super::Session;
use ish_data_plane::events::{ContentPart, UiError, UiErrorCode};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::OnceLock;

/// The most characters of a derived title and of a model's.
pub const TITLE_CHARS: usize = 60;
/// The most characters of a title a user gives.
pub const USER_TITLE_CHARS: usize = 200;

const REDACTED: &str = "[redacted]";

/// Who gave a session its title.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TitleSource {
    /// Derived from the first prompt.
    Prompt,
    Model,
    User,
}

fn secret_rules() -> &'static [(Regex, &'static str)] {
    static RULES: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    RULES.get_or_init(|| {
        [
            (r"-----BEGIN [A-Z ]*(?:PRIVATE KEY|CERTIFICATE).*", REDACTED),
            (r"://[^/\s:@]*:[^@\s]+@", "://[redacted]@"),
            (
                r"\b(?:sk|pk|rk)[-_][A-Za-z0-9_-]{16,}|\bgh[a-z]_[A-Za-z0-9]{16,}|\bgithub_pat_\w{16,}|\bglpat-[\w-]{16,}|\bxox[a-z]-[\w-]{10,}|\bA[KS]IA[0-9A-Z]{12,}|\bAIza[\w-]{20,}|\bhf_[A-Za-z0-9]{16,}|\bnpm_[A-Za-z0-9]{16,}|\beyJ[\w-]{8,}\.[\w.-]+",
                REDACTED,
            ),
            (r"(?i)\b(bearer|basic)\s+[\w.+/=-]{12,}", "$1 [redacted]"),
        ]
        .into_iter()
        .map(|(pattern, with)| (Regex::new(pattern).expect("a fixed pattern"), with))
        .collect()
    })
}

/// `text` without what looks like a secret.
fn without_secrets(text: &str) -> String {
    static RUNS: OnceLock<Regex> = OnceLock::new();
    let mut text = text.to_string();
    for (rule, with) in secret_rules() {
        text = rule.replace_all(&text, *with).into_owned();
    }
    static NAMED: OnceLock<[Regex; 3]> = OnceLock::new();
    let named = NAMED.get_or_init(|| {
        [
            // NAME=value and "name": "value", where the name says what the value is
r#"(?i)([\w-]*(?:api[_-]?key|access[_-]?key|private[_-]?key|secret|token|passwd|password|credential)[\w-]*["']?\s*:?=\s*)("[^"]*"?|'[^']*'?|[^\s"',;]+)"#,
            r#"(?i)([\w-]*(?:api[_-]?key|access[_-]?key|private[_-]?key|secret|token|passwd|password|credential)[\w-]*["']?\s*:\s*)("[^"]*"?|'[^']*'?)"#,
            // the same in words, where the value has a digit: "the password is hunter2"
            r"(?i)\b((?:password|passwd|passphrase|token|secret|api[ _-]?key)\s*(?::|\bis\b)\s*)([^\s,;]*\d[^\s,;]*)",
        ]
        .map(|pattern| Regex::new(pattern).expect("a fixed pattern"))
    });
    for rule in named {
        text = rule
            .replace_all(&text, |found: &regex::Captures<'_>| {
                let (name, value) = (&found[1], &found[2]);
                if is_plain_value(name, value) {
                    found[0].to_string()
                } else {
                    format!("{name}{REDACTED}")
                }
            })
            .into_owned();
    }
    // a long run of letters and digits that no word or path is
    RUNS.get_or_init(|| Regex::new(r"[A-Za-z0-9+=]{24,}").expect("a fixed pattern"))
        .replace_all(&text, |found: &regex::Captures<'_>| {
            let digits = found[0].chars().filter(char::is_ascii_digit).count();
            if digits >= 4 {
                REDACTED.to_string()
            } else {
                found[0].to_string()
            }
        })
        .into_owned()
}

/// Whether what follows a name like `token` is a setting (`max_tokens=4096`, `use_token: true`)
/// and no secret.
fn is_plain_value(name: &str, value: &str) -> bool {
    let name = name.to_lowercase();
    let number = value.len() <= 6 && value.chars().all(|c| c.is_ascii_digit());
    (number && !name.contains("passw") && !name.contains("passphrase"))
        || value == REDACTED
        || matches!(value, "true" | "false" | "null" | "None" | "none")
}

/// Marks that no line shows: control characters, and those that turn the direction of the text.
fn is_invisible(c: char) -> bool {
    (c.is_control() && !c.is_whitespace())
        || matches!(c, '\u{200B}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}')
}

/// `text` as one line, without secrets and invisible marks.
fn one_line(text: &str) -> String {
    let visible: String = text.chars().filter(|c| !is_invisible(*c)).collect();
    let line = visible.split_whitespace().collect::<Vec<_>>().join(" ");
    without_secrets(&line)
}

/// Whether a line says something besides what was taken out of it.
fn says_something(line: &str) -> bool {
    line.replace(REDACTED, "")
        .chars()
        .any(char::is_alphanumeric)
}

/// `line` in at most `max` characters, cut after a word where one ends in its second half.
fn shortened(line: &str, max: usize) -> String {
    if line.chars().count() <= max {
        return line.to_string();
    }
    let head: Vec<char> = line.chars().take(max - 1).collect();
    let next = line.chars().nth(max - 1);
    let mut end = head.len();
    if !next.is_none_or(char::is_whitespace) {
        if let Some(space) = head.iter().rposition(|c| c.is_whitespace()) {
            if space >= max / 2 {
                end = space;
            }
        }
    }
    let cut: String = head[..end].iter().collect();
    // nothing that joins or alters a character that was cut off
    let cut = cut.trim_end_matches(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                ',' | ';' | ':' | '-' | '\u{200D}' | '\u{FE0E}' | '\u{FE0F}'
            )
    });
    format!("{cut}…")
}

/// The name a link or file goes by: the last part of its address.
fn file_name(uri: &str) -> Option<&str> {
    let path = uri.split(['?', '#']).next().unwrap_or(uri);
    let name = path.trim_end_matches('/').rsplit(['/', '\\']).next()?;
    (!name.is_empty() && !uri.starts_with("data:")).then_some(name)
}

/// The title a prompt gives its session; `None` when it says nothing a title could, or is a
/// slash command: the next prompt that is none gives the title. Any text of a command's form
/// counts, since a skill's command is known only by the workspace.
pub fn title_of(parts: &[ContentPart]) -> Option<String> {
    let mut texts = parts.iter().filter_map(|part| match part {
        ContentPart::Text { text } => Some(text.as_str()),
        _ => None,
    });
    let first = texts.next();
    if first.is_some_and(super::commands::is_command) {
        return None;
    }
    let mut in_armor = false;
    let line = first
        .into_iter()
        .chain(texts)
        .flat_map(str::lines)
        .map(str::trim)
        .filter(|line| !line.starts_with("```") && !line.starts_with("~~~"))
        // the lines of a key or certificate are its text, whatever they look like
        .filter(|line| {
            let begins = line.contains("-----BEGIN ");
            let inside = in_armor || begins;
            in_armor = inside && !line.contains("-----END ");
            !inside || begins
        })
        .map(|line| {
            let line = one_line(line);
            line.trim_start_matches(['#', '>', '*', '-'])
                .trim_start()
                .to_string()
        })
        .find(|line| says_something(line));
    if let Some(line) = line {
        return Some(shortened(&line, TITLE_CHARS));
    }
    let named = |what: &str, name: Option<&str>| match name.map(one_line) {
        Some(name) if says_something(&name) => format!("{what}: {name}"),
        _ => what.to_string(),
    };
    let images: Vec<Option<&str>> = parts
        .iter()
        .filter_map(|part| match part {
            ContentPart::Image { uri, .. } => Some(uri.as_deref().and_then(file_name)),
            _ => None,
        })
        .collect();
    let title = match images[..] {
        [] => parts.iter().find_map(|part| match part {
            ContentPart::ResourceLink { name, .. } => Some(named("File", Some(name))),
            ContentPart::Resource { uri, .. } => Some(named("File", file_name(uri))),
            _ => None,
        })?,
        [name] => named("Image", name),
        _ => format!("{} images", images.len()),
    };
    Some(shortened(&title, TITLE_CHARS))
}

/// The title a model wrote, from its reply: the first line that says something, without the
/// quotes and marks models put around a title.
pub(super) fn model_title(reply: &str) -> Option<String> {
    let around = |c: char| c.is_whitespace() || "\"'`*#“”«»„‘’".contains(c);
    let line = reply
        .lines()
        .map(|line| one_line(line.trim_matches(around)))
        .find(|line| says_something(line))?;
    let line = line.trim_end_matches(['.', '。']);
    Some(shortened(line, TITLE_CHARS))
}

impl Session {
    /// The session's title and who gave it.
    pub fn title(&self) -> Option<(String, TitleSource)> {
        let state = self.state.lock();
        let title = state.title.clone()?;
        Some((title, state.title_source.unwrap_or(TitleSource::User)))
    }

    /// Give the session a title of the user's, on one line and without secrets; the title as it
    /// is stored.
    pub fn set_title(&self, title: &str) -> Result<String, UiError> {
        self.refuse_closed()?;
        let title = one_line(title);
        let refuse = |message: String| {
            UiError::new(UiErrorCode::InvalidArgument, message)
                .with_details(json!({"max_characters": USER_TITLE_CHARS}))
        };
        if title.is_empty() {
            return Err(refuse("a title needs at least one character".into()));
        }
        if title.chars().count() > USER_TITLE_CHARS {
            return Err(refuse(format!(
                "a title has at most {USER_TITLE_CHARS} characters"
            )));
        }
        self.put_title(&title, TitleSource::User)?;
        Ok(title)
    }

    /// The title a session without one gets with its first prompt.
    pub(super) fn first_title(&self, parts: &[ContentPart]) -> Option<String> {
        if self.state.lock().title.is_some() {
            return None;
        }
        title_of(parts)
    }

    /// Store a title, unless a better one is there: the user's stays until the user gives
    /// another, and a derived one is only for a session without any. Whether it was stored;
    /// `Err` when the store refused it or the session closed, and the title is as it was.
    pub(super) fn put_title(&self, title: &str, source: TitleSource) -> Result<bool, UiError> {
        let save = self.save.lock();
        let mut state = self.state.lock();
        let stays = match source {
            TitleSource::User => false,
            TitleSource::Model => {
                state.title.is_some()
                    && !matches!(state.title_source, Some(s) if s != TitleSource::User)
            }
            TitleSource::Prompt => state.title.is_some(),
        };
        if stays {
            return Ok(false);
        }
        let before = (state.title.take(), state.title_source.take());
        state.title = Some(title.to_string());
        state.title_source = Some(source);
        let refused = match self.try_write_state(&save, &state) {
            Ok(true) => return Ok(true),
            Ok(false) => self.unstored_error(),
            Err(error) => super::ui_store_error(error),
        };
        (state.title, state.title_source) = before;
        Err(refused)
    }
}

#[cfg(test)]
#[path = "title_tests.rs"]
pub(super) mod tests;
