//! The title of a session: derived from its first prompt, or given by the user.
//!
//! A title is one line of bounded length and never holds what looks like a secret, whoever gave
//! it. The user's title is never replaced by one ish derives.

use super::store::{SessionState, SessionStore, StoreError};
use super::{ui_store_error, Session, SessionHost};
use ish_data_plane::events::{
    kind, limits, payload, ContentPart, CoreEvent, SessionInfoChanged, TitleSource, UiError,
};
use ish_data_plane::redact::Redactor;
use regex::Regex;
use serde_json::{json, Value};
use std::sync::OnceLock;

/// The most characters of a derived title.
pub(super) const DERIVED_CHARS: usize = 80;

const REDACTED: &str = "[redacted]";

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
pub(super) fn one_line(text: &str) -> String {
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
pub(super) fn shortened(line: &str, max: usize) -> String {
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
pub(super) fn title_of(parts: &[ContentPart]) -> Option<String> {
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
        return Some(shortened(&line, DERIVED_CHARS));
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
    Some(shortened(&title, DERIVED_CHARS))
}

impl SessionState {
    /// Give the session a title, in the write that stores the event which says so (left in
    /// `events`).
    pub(super) fn set_title(
        &mut self,
        title: String,
        source: TitleSource,
        events: &mut Vec<(String, Value)>,
    ) {
        let changed = SessionInfoChanged {
            title: title.clone(),
            title_source: source,
        };
        events.push((kind::SESSION_INFO_CHANGED.to_string(), payload(&changed)));
        self.title = Some(title);
        self.title_source = Some(source);
    }

    /// The title a session without one gets from a prompt, in the write that starts its turn.
    pub(super) fn title_from(&mut self, prompt: &[ContentPart], events: &mut Vec<(String, Value)>) {
        if self.title.is_some() {
            return;
        }
        if let Some(title) = title_of(prompt) {
            self.set_title(title, TitleSource::Auto, events);
        }
    }
}

/// A title of the user's as it is stored: on one line and without secrets, also those `redactor`
/// knows.
fn given_title(title: &str, redactor: &Redactor) -> Result<String, UiError> {
    let title = redactor.mask(&one_line(title));
    let most = limits::TITLE_CHARS;
    let refuse = |message: String| {
        Err(UiError::invalid_argument(message).with_details(json!({ "max_characters": most })))
    };
    if title.is_empty() {
        return refuse("a title needs at least one character".into());
    }
    if title.chars().count() > most {
        return refuse(format!("a title has at most {most} characters"));
    }
    Ok(title)
}

impl Session {
    fn rename(&self, title: &str) -> Result<String, UiError> {
        self.refuse_closed()?;
        // An agent that cannot be made now, without a key say, has no secrets to tell: the host's are known.
        let _ = self.known_masker();
        let title = given_title(title, self.redactor())?;
        self.commit::<_, UiError>(|state, events| {
            state.set_title(title.clone(), TitleSource::User, events);
            Ok(())
        })?;
        Ok(title)
    }
}

impl SessionHost {
    /// Name the session `id`, which need not be open; `conflict` when another host has it open.
    /// The answer is the title as it was stored. Of a session that is not open only the secrets the host
    /// knows are masked in it: those of the session's own agent are known once it is loaded.
    pub async fn set_title(&self, id: &str, title: &str) -> Result<String, UiError> {
        // A session being opened, closed or deleted is waited for.
        let _guard = self.inner.lock_session(id).await;
        self.summary(id)?;
        if let Ok(session) = self.session(id) {
            return session.rename(title);
        }
        let title = given_title(title, &Redactor::new(self.factory().secrets()))?;
        let mark = self.inner.claim_open(id)?;
        let renamed = self.store().rename(id, &title, &self.inner.owner.host);
        drop(mark);
        self.inner.give_back(id, &tokio::runtime::Handle::current());
        if !renamed.map_err(ui_store_error)? {
            return Err(UiError::session_not_found(id));
        }
        Ok(title)
    }
}

impl SessionStore {
    /// Name a stored session that `host` has claimed: the title and the event that says so, in one
    /// write. Whether there is such a session.
    fn rename(&self, id: &str, title: &str, host: &str) -> Result<bool, StoreError> {
        let Some(mut state) = self.load_state(id)? else {
            return Ok(false);
        };
        let mut events = Vec::new();
        state.set_title(title.to_string(), TitleSource::User, &mut events);
        let last = self.last_sequence(id)?;
        let events: Vec<CoreEvent> = events
            .into_iter()
            .zip(last + 1..)
            .map(|((kind, payload), sequence)| CoreEvent {
                event_id: CoreEvent::event_id_for(id, sequence),
                session_id: id.to_string(),
                sequence,
                kind,
                payload,
                time_ms: Self::now_ms(),
                parent_tool_call_id: None,
                child_sequence: None,
            })
            .collect();
        #[cfg(test)]
        events.iter().for_each(crate::event_schemas::session);
        self.commit_unless(
            id,
            host,
            &|| None,
            Some(&state),
            None,
            &events,
            &str::to_string,
        )?;
        Ok(true)
    }
}

#[cfg(test)]
#[path = "title_tests.rs"]
pub(super) mod tests;
