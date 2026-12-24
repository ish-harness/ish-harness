//! The settings file: what it may hold, read strictly.
//!
//! JSON, for the user (`settings.json` in ish's data folder) and for a project (`.ish/settings.json` in its folder):
//!
//! ```json
//! {
//!   "model": "model-id", "models": ["model-id", "other-id"], "effort": "high",
//!   "default_mode": "ask", "sandbox": "workspace",
//!   "planner": true, "subagents": false, "skills": true,
//!   "mcp_servers": [
//!     {"name": "docs", "command": "docs-server", "args": ["--stdio"], "env": [{"name": "DOCS_TOKEN"}]},
//!     {"name": "web", "url": "https://example.com/mcp",
//!      "headers": [{"name": "Authorization", "from_env": "WEB_TOKEN", "scheme": "Bearer"}]}
//!   ],
//!   "rules": [
//!     {"kind": "command_prefix", "words": ["cargo", "test"], "effect": "allow"},
//!     {"kind": "edit", "path": "vendor", "effect": "reject"}
//!   ],
//!   "hooks": [
//!     {"id": "check-bash", "event": "before_tool", "tools": ["bash"], "command": ["/opt/hooks/check-call", "--strict"],
//!      "timeout_seconds": 10, "on_failure": "continue"},
//!     {"event": "turn_end", "command": ["notify-done"]}
//!   ]
//! }
//! ```
//!
//! Every key is optional; a key that is not known, or given twice, is refused. The file holds no secret: a credential
//! is named by the environment variable that holds it (`from_env`), and text that looks like one is refused. An error
//! names the place in the file and never the value.
//!
//! The program of a hook or an MCP server in the user's file is an absolute path or a plain name found on `PATH`. A
//! relative path is refused there: it would start a program of whatever repository is opened. In a project's file it
//! starts in the project's folder.
//!
//! A hook must not name a file that it or the agent creates or changes. In the user's file it should name a program
//! outside the workspace: one inside it stops the hook as soon as it changes during a session (see
//! [`crate::session::user_hooks`]). Only files that the command names as words of their own are compared. A shell line,
//! a module or script named by a tool (`python -m`, `npm run`), a folder, and what the program loads are not; keep such
//! hooks outside the workspace.
//!
//! Only the file of the session's working folder sets a model, the effort, the mode, a feature or the sandbox; the
//! files of extra folders bring rules, hooks and servers. The sandbox is one value, or one for `auto` and one for `ask`
//! ([`ByMode`]). A project cannot turn the sandbox off, nor say `on_failure`:
//! a `before_tool` hook of the user's with `continue` lets a call through when the hook itself fails.

use super::{ContentHash, PROJECT_FILE};
use crate::session::rules::{Rule, RuleSource};
use crate::session::user_hooks::{HookEntry, HookEvent, DEFAULT_TIMEOUT, MAX_TIMEOUT};
use ish_caps::command_rule::hidden;
use ish_caps::hook_command::is_plain_name;
use ish_caps::workspace::Folder;
use ish_data_plane::events::SandboxMode;
use ish_data_plane::events::{McpServerSpec, Mode, NameValue, MCP_MAX_TIMEOUT_SECS};
use regex::Regex;
use serde_json::{Map, Value};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

/// The largest settings file.
pub const MAX_FILE_BYTES: u64 = 256 * 1024;
/// The longest text in one.
const MAX_TEXT_CHARS: usize = 4_096;
const MAX_MODELS: usize = 200;
const MAX_SERVERS: usize = 32;
/// Entries of a list in a server or a hook.
const MAX_ENTRIES: usize = 100;
const MAX_RULES: usize = 500;
const MAX_HOOKS: usize = 100;
/// The most problems reported at once.
const MAX_PROBLEMS: usize = 50;

/// The user's file or the file of the project in this folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Origin {
    User,
    Project(PathBuf),
}

/// What is wrong with a settings file: every problem, each with its place in the file. No value of the file is quoted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsError {
    pub file: PathBuf,
    pub problems: Vec<String>,
}

impl SettingsError {
    fn one(file: &Path, problem: impl Into<String>) -> Self {
        Self {
            file: file.to_path_buf(),
            problems: vec![problem.into()],
        }
    }
}

impl std::fmt::Display for SettingsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "settings file '{}': {}",
            self.file.display(),
            self.problems.join("; ")
        )
    }
}

impl std::error::Error for SettingsError {}

/// A variable of an MCP server's environment, taken from ish's own environment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnvEntry {
    pub name: String,
    pub from_env: String,
}

/// A header of an MCP server over HTTP, its value taken from ish's environment (after `scheme` and a space).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeaderEntry {
    pub name: String,
    pub from_env: String,
    /// `Bearer`, `Basic` or `Token`.
    pub scheme: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ServerEntry {
    pub name: String,
    pub transport: String,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env: Vec<EnvEntry>,
    pub url: Option<String>,
    pub headers: Vec<HeaderEntry>,
    pub timeout: Option<f64>,
}

/// What the operating system's sandbox lets commands do, the strictest last.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Sandbox {
    Off,
    /// They write in the workspace and use the network.
    WorkspaceNetwork,
    /// They write in the workspace, without the network.
    Workspace,
}

impl Sandbox {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::WorkspaceNetwork => "workspace_network",
            Self::Workspace => "workspace",
        }
    }
}

/// A value for each mode in which commands change things. The modes that change nothing have the one of `ask`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ByMode<T> {
    pub auto: T,
    pub ask: T,
}

impl<T: Copy> ByMode<T> {
    pub fn every(value: T) -> Self {
        Self {
            auto: value,
            ask: value,
        }
    }

    pub fn of(&self, mode: Mode) -> T {
        match mode {
            Mode::Auto => self.auto,
            Mode::Ask | Mode::Readonly | Mode::Plan => self.ask,
        }
    }

    /// `change` of the two values of each mode.
    pub fn with<U: Copy, V>(self, other: ByMode<U>, change: impl Fn(T, U) -> V) -> ByMode<V> {
        ByMode {
            auto: change(self.auto, other.auto),
            ask: change(self.ask, other.ask),
        }
    }
}

/// `sandbox: container` or `container_network`, and `sandbox_image`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainerWanted {
    pub mode: SandboxMode,
    pub image: Option<String>,
}

/// A settings file, checked.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SettingsFile {
    pub model: Option<String>,
    pub models: Option<Vec<String>>,
    /// One of [`ish_models::effort::ACCEPTED`].
    pub effort: Option<String>,
    pub mode: Option<Mode>,
    /// `None`: the file has no value for that mode.
    pub sandbox: ByMode<Option<Sandbox>>,
    /// The container the user wants commands to run in; then `sandbox` is `None`. No project's file has one.
    pub container: Option<ContainerWanted>,
    pub planner: Option<bool>,
    pub subagents: Option<bool>,
    pub skills: Option<bool>,
    pub mcp_servers: Vec<ServerEntry>,
    pub rules: Vec<Rule>,
    pub hooks: Vec<HookEntry>,
}

/// A settings file as it was read, and the hash of exactly those bytes.
#[derive(Clone, Debug, PartialEq)]
pub struct Loaded {
    pub path: PathBuf,
    pub content: ContentHash,
    pub settings: SettingsFile,
}

impl ServerEntry {
    /// The server as a session starts it, with the values of the variables it names; `env` reads one variable. A
    /// variable that is not set (or empty) is an error that names it.
    pub fn to_spec(&self, env: &dyn Fn(&str) -> Option<String>) -> Result<McpServerSpec, String> {
        let read = |variable: &str| {
            env(variable)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    format!(
                    "MCP server '{}' needs the environment variable {variable}, which is not set",
                    self.name
                )
                })
        };
        let mut variables = Vec::new();
        for entry in &self.env {
            variables.push(NameValue {
                name: entry.name.clone(),
                value: read(&entry.from_env)?,
            });
        }
        let mut headers = Vec::new();
        for entry in &self.headers {
            let value = read(&entry.from_env)?;
            headers.push(NameValue {
                name: entry.name.clone(),
                value: match &entry.scheme {
                    Some(scheme) => format!("{scheme} {value}"),
                    None => value,
                },
            });
        }
        Ok(McpServerSpec {
            name: self.name.clone(),
            transport: self.transport.clone(),
            command: self.command.clone(),
            args: self.args.clone(),
            env: variables,
            url: self.url.clone(),
            headers,
            timeout: self.timeout,
        })
    }
}

impl SettingsFile {
    /// The variables the file reads credentials from, each once: no command and no hook may see them.
    pub fn secret_env_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .mcp_servers
            .iter()
            .flat_map(|server| {
                let env = server.env.iter().map(|entry| entry.from_env.clone());
                env.chain(server.headers.iter().map(|entry| entry.from_env.clone()))
            })
            .collect();
        names.sort();
        names.dedup();
        names
    }
}

// ----- texts -----

/// The end of a name that holds a credential (`--api-key`, `GITHUB_TOKEN`), not `--max-tokens` or `--token-file`.
const CREDENTIAL_NAME: &str = r"(?:api[-_]?key|access[-_]?key|private[-_]?key|secret(?:[-_]?key)?|auth[-_]?token|token|password|passwd|passphrase|credentials?|bearer)";

/// Credentials by their own shape, and options or variables that are given one.
static CREDENTIAL: LazyLock<Regex> = LazyLock::new(|| {
    let shapes = [
        r"\bsk-[A-Za-z0-9_-]{16,}",
        r"\b(?:sk|rk|pk)_(?:live|test)_[A-Za-z0-9]{10,}",
        r"\bgh[pousr]_[A-Za-z0-9]{20,}",
        r"\bgithub_pat_[A-Za-z0-9_]{20,}",
        r"\bglpat-[A-Za-z0-9_-]{16,}",
        r"\bxox[a-z]-[A-Za-z0-9-]{10,}",
        r"\bnpm_[A-Za-z0-9]{30,}",
        r"\bhf_[A-Za-z0-9]{20,}",
        r"\b(?:AKIA|ASIA)[0-9A-Z]{16}",
        r"\bAIza[A-Za-z0-9_-]{30,}",
        r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}",
        r"-----BEGIN ",
        r"(?i:\b(?:bearer|basic)\s+)[A-Za-z0-9_.~+/=-]{16,}",
        // user:password@host
        r"://[^/\s:@$]*:[^/\s@$]+@",
    ]
    .join("|");
    Regex::new(&format!(
        r#"{shapes}|(?i:(?:^|[\s'"])(?:--?|[a-z_])[a-z0-9_-]*?{CREDENTIAL_NAME}\s*=\s*|(?:^|[\s'"])--?(?:[a-z0-9_-]*[-_])?{CREDENTIAL_NAME}\s+)['"]?[^\s'"$*-]"#
    ))
    .expect("a valid pattern")
});

/// An option that takes a credential as the next argument.
static CREDENTIAL_OPTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"^(?i)--?(?:[a-z0-9_-]*[-_])?{CREDENTIAL_NAME}$"))
        .expect("a valid pattern")
});

pub(crate) fn looks_like_a_credential(text: &str) -> bool {
    CREDENTIAL.is_match(text)
}

/// A key of the file as an error shows it.
fn shown_key(key: &str) -> String {
    const LONGEST: usize = 40;
    if looks_like_a_credential(key) {
        return "(a key that looks like a credential)".into();
    }
    let cut: String = key
        .chars()
        .take(LONGEST)
        .flat_map(char::escape_debug)
        .collect();
    let more = if key.chars().count() > LONGEST {
        "…"
    } else {
        ""
    };
    format!("\"{cut}{more}\"")
}

/// Refuses a key given twice in one object, which `serde_json` would let win silently.
struct Unique;

impl<'de> serde::Deserialize<'de> for Unique {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Unique;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("JSON")
            }
            fn visit_bool<E>(self, _: bool) -> Result<Unique, E> {
                Ok(Unique)
            }
            fn visit_i64<E>(self, _: i64) -> Result<Unique, E> {
                Ok(Unique)
            }
            fn visit_u64<E>(self, _: u64) -> Result<Unique, E> {
                Ok(Unique)
            }
            fn visit_f64<E>(self, _: f64) -> Result<Unique, E> {
                Ok(Unique)
            }
            fn visit_str<E>(self, _: &str) -> Result<Unique, E> {
                Ok(Unique)
            }
            fn visit_unit<E>(self) -> Result<Unique, E> {
                Ok(Unique)
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut items: A,
            ) -> Result<Unique, A::Error> {
                while items.next_element::<Unique>()?.is_some() {}
                Ok(Unique)
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut items: A,
            ) -> Result<Unique, A::Error> {
                let mut seen = std::collections::HashSet::new();
                while let Some(key) = items.next_key::<String>()? {
                    items.next_value::<Unique>()?;
                    if seen.contains(&key) {
                        let shown = shown_key(&key);
                        return Err(serde::de::Error::custom(format!(
                            "the key {shown} is given twice"
                        )));
                    }
                    seen.insert(key);
                }
                Ok(Unique)
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

// ----- the checks -----

/// Collects problems, each with its place.
#[derive(Default)]
struct Check {
    problems: Vec<String>,
}

fn member(place: &str, key: &str) -> String {
    if place.is_empty() {
        key.to_string()
    } else {
        format!("{place}.{key}")
    }
}

impl Check {
    fn problem(&mut self, place: &str, what: impl std::fmt::Display) {
        if self.problems.len() < MAX_PROBLEMS {
            let place = if place.is_empty() { "the file" } else { place };
            self.problems.push(format!("{place}: {what}"));
        }
    }

    /// `value` as an object with none but the `known` keys.
    fn object<'v>(
        &mut self,
        place: &str,
        value: &'v Value,
        known: &[&str],
    ) -> Option<&'v Map<String, Value>> {
        let Some(map) = value.as_object() else {
            self.problem(place, "must be an object");
            return None;
        };
        for key in map.keys().filter(|key| !known.contains(&key.as_str())) {
            let shown = shown_key(key);
            self.problem(
                place,
                format!("unknown key {shown}; known are {}", known.join(", ")),
            );
        }
        Some(map)
    }

    fn list<'v>(&mut self, place: &str, value: &'v Value, most: usize) -> &'v [Value] {
        match value.as_array() {
            Some(items) if items.len() <= most => items,
            Some(_) => {
                self.problem(place, format!("has more than {most} entries"));
                &[]
            }
            None => {
                self.problem(place, "must be a list");
                &[]
            }
        }
    }

    /// A text that is not empty. Its characters, length and shape were checked for the whole file before.
    fn text(&mut self, place: &str, value: &Value) -> Option<String> {
        match value.as_str() {
            Some(text) if !text.trim().is_empty() => Some(text.to_string()),
            Some(_) => {
                self.problem(place, "must not be empty");
                None
            }
            None => {
                self.problem(place, "must be a text");
                None
            }
        }
    }

    fn required(&mut self, place: &str, map: &Map<String, Value>, key: &str) -> Option<String> {
        match map.get(key) {
            Some(value) => self.text(&member(place, key), value),
            None => {
                self.problem(place, format!("lacks \"{key}\""));
                None
            }
        }
    }

    fn texts(&mut self, place: &str, value: &Value, most: usize) -> Vec<String> {
        let items = self.list(place, value, most);
        let mut out = Vec::new();
        for (n, item) in items.iter().enumerate() {
            out.extend(self.text(&format!("{place}[{n}]"), item));
        }
        out
    }

    fn switch(&mut self, map: &Map<String, Value>, key: &str) -> Option<bool> {
        let value = map.get(key)?;
        if !value.is_boolean() {
            self.problem(key, "must be true or false");
        }
        value.as_bool()
    }

    fn seconds(&mut self, place: &str, value: &Value, most: f64) -> Option<f64> {
        let seconds = value
            .as_f64()
            .filter(|seconds| seconds.is_finite() && *seconds > 0.0 && *seconds <= most);
        if seconds.is_none() {
            self.problem(
                place,
                format!("must be a number of seconds above 0 and at most {most}"),
            );
        }
        seconds
    }

    /// Every text of the file: length, characters, and nothing that looks like a credential.
    fn every_text(&mut self, place: &str, value: &Value) {
        match value {
            Value::String(text) => {
                if text.chars().count() > MAX_TEXT_CHARS {
                    self.problem(place, format!("is longer than {MAX_TEXT_CHARS} characters"));
                } else if text.chars().any(hidden) {
                    self.problem(place, "holds a control or hidden character");
                }
                if looks_like_a_credential(text) {
                    self.problem(
                        place,
                        "looks like a credential; keep it in an environment variable and name that",
                    );
                }
            }
            Value::Array(items) => {
                for (n, item) in items.iter().enumerate() {
                    self.every_text(&format!("{place}[{n}]"), item);
                }
            }
            Value::Object(map) => {
                for (key, item) in map {
                    // A key that is not known is refused by name later; its place here must not hold it whole.
                    let plain =
                        key.len() <= 40 && key.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
                    let key = if plain { key.clone() } else { shown_key(key) };
                    self.every_text(&member(place, &key), item);
                }
            }
            _ => {}
        }
    }

    fn variable(&mut self, place: &str, name: &str) {
        let plain = name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            && !name.starts_with(|c: char| c.is_ascii_digit());
        if !plain {
            self.problem(
                place,
                "must be the name of an environment variable (letters, digits and _)",
            );
        }
    }

    /// An entry of `env` or `headers`: its name and the variable its value comes from.
    fn credential(
        &mut self,
        place: &str,
        value: &Value,
        scheme: bool,
    ) -> Option<(String, String, Option<String>)> {
        let known: &[&str] = if scheme {
            &["name", "from_env", "scheme"]
        } else {
            &["name", "from_env"]
        };
        if value.get("value").is_some() {
            self.problem(
                place,
                "a value is not written in this file; name the variable that holds it in \"from_env\"",
            );
            return None;
        }
        let map = self.object(place, value, known)?;
        let name = self.required(place, map, "name")?;
        let from_env = match map.get("from_env") {
            Some(value) => self.text(&member(place, "from_env"), value)?,
            // A header's name is not a variable's.
            None if scheme => {
                self.problem(place, "lacks \"from_env\"");
                return None;
            }
            None => name.clone(),
        };
        self.variable(&member(place, "from_env"), &from_env);
        let mut found = None;
        if let Some(value) = map.get("scheme") {
            match value.as_str() {
                Some(text @ ("Bearer" | "Basic" | "Token")) => found = Some(text.to_string()),
                _ => self.problem(&member(place, "scheme"), "must be Bearer, Basic or Token"),
            }
        }
        Some((name, from_env, found))
    }

    fn server(&mut self, place: &str, value: &Value, origin: &Origin) -> Option<ServerEntry> {
        let map = self.object(
            place,
            value,
            &[
                "name",
                "transport",
                "command",
                "args",
                "env",
                "url",
                "headers",
                "timeout_seconds",
            ],
        )?;
        let before = self.problems.len();
        let name = self.required(place, map, "name");
        if let Some(name) = &name {
            let plain = name.len() <= 64
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
            if !plain {
                self.problem(
                    &member(place, "name"),
                    "must be at most 64 letters, digits, _ or -",
                );
            }
        }
        let transport = match map.get("transport").map(Value::as_str) {
            Some(Some(text @ ("stdio" | "http"))) => text.to_string(),
            Some(_) => {
                self.problem(&member(place, "transport"), "must be stdio or http");
                return None;
            }
            None if map.contains_key("url") && !map.contains_key("command") => "http".into(),
            None => "stdio".into(),
        };
        let foreign: &[&str] = if transport == "stdio" {
            &["url", "headers"]
        } else {
            &["command", "args", "env"]
        };
        for key in foreign.iter().filter(|key| map.contains_key(**key)) {
            self.problem(
                &member(place, key),
                format!("does not go with the transport {transport}"),
            );
        }
        let mut entry = ServerEntry {
            name: name.unwrap_or_default(),
            transport,
            command: None,
            args: Vec::new(),
            env: Vec::new(),
            url: None,
            headers: Vec::new(),
            timeout: None,
        };
        if entry.transport == "stdio" {
            entry.command = self.required(place, map, "command");
            if let Some(program) = &entry.command {
                self.program(&member(place, "command"), program, origin);
            }
        } else {
            entry.url = self.required(place, map, "url");
            if let Some(url) = &entry.url {
                self.url(&member(place, "url"), url);
            }
        }
        if let Some(value) = map.get("args") {
            entry.args = self.arguments(&member(place, "args"), value);
        }
        if let Some(value) = map.get("env") {
            let place = member(place, "env");
            for (n, item) in self.list(&place, value, MAX_ENTRIES).iter().enumerate() {
                let place = format!("{place}[{n}]");
                if let Some((name, from_env, _)) = self.credential(&place, item, false) {
                    self.variable(&member(&place, "name"), &name);
                    if entry.env.iter().any(|known| known.name == name) {
                        self.problem(&place, "names a variable that an entry before it names");
                    }
                    entry.env.push(EnvEntry { name, from_env });
                }
            }
        }
        if let Some(value) = map.get("headers") {
            let place = member(place, "headers");
            for (n, item) in self.list(&place, value, MAX_ENTRIES).iter().enumerate() {
                let place = format!("{place}[{n}]");
                if let Some((name, from_env, scheme)) = self.credential(&place, item, true) {
                    let token = name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b));
                    if !token {
                        self.problem(&member(&place, "name"), "is not the name of a header");
                    }
                    let known = entry
                        .headers
                        .iter()
                        .any(|known| known.name.eq_ignore_ascii_case(&name));
                    if known {
                        self.problem(&place, "names a header that an entry before it names");
                    }
                    entry.headers.push(HeaderEntry {
                        name,
                        from_env,
                        scheme,
                    });
                }
            }
        }
        if let Some(value) = map.get("timeout_seconds") {
            let place = member(place, "timeout_seconds");
            entry.timeout = self.seconds(&place, value, MCP_MAX_TIMEOUT_SECS);
        }
        if self.problems.len() > before {
            return None;
        }
        // The session's own check, with a stand-in for what the variables hold.
        if let Err(error) = entry
            .to_spec(&|_| Some("x".into()))
            .and_then(|spec| spec.validate().map_err(|error| error.message))
        {
            self.problem(place, error);
            return None;
        }
        Some(entry)
    }

    /// Arguments of a program. An empty one is an argument.
    fn arguments(&mut self, place: &str, value: &Value) -> Vec<String> {
        let mut found: Vec<String> = Vec::new();
        for (n, item) in self.list(place, value, MAX_ENTRIES).iter().enumerate() {
            let place = format!("{place}[{n}]");
            let Some(text) = item.as_str() else {
                self.problem(&place, "must be a text");
                continue;
            };
            let after_option = found
                .last()
                .is_some_and(|option| CREDENTIAL_OPTION.is_match(option));
            if after_option && !text.is_empty() && !text.starts_with('-') {
                self.problem(
                    &place,
                    "looks like a credential; give it in the environment",
                );
            }
            found.push(text.to_string());
        }
        found
    }

    /// The program of a hook or a server: never one that depends on the folder the session happens to be in.
    fn program(&mut self, place: &str, name: &str, origin: &Origin) {
        if *origin == Origin::User && !Path::new(name).is_absolute() && !is_plain_name(name) {
            self.problem(
                place,
                "must be an absolute path or a plain name found on PATH, not a relative path",
            );
        }
    }

    fn url(&mut self, place: &str, text: &str) {
        let rest = ["https://", "http://"].iter().find_map(|scheme| {
            let head = text.get(..scheme.len())?;
            head.eq_ignore_ascii_case(scheme)
                .then(|| &text[scheme.len()..])
        });
        let Some(rest) = rest else {
            self.problem(place, "must start with https:// or http://");
            return;
        };
        let host = rest.split(['/', '\\', '?', '#']).next().unwrap_or("");
        if host.is_empty() || text.contains([' ', '\\']) {
            self.problem(place, "is not a URL");
        }
        if host.contains('@') || rest.contains(['?', '#']) {
            self.problem(
                place,
                "must hold no user, password, query or fragment; give a credential in \"headers\"",
            );
        }
    }

    fn hook(&mut self, place: &str, value: &Value, origin: &Origin) -> Option<HookEntry> {
        let known = [
            "id",
            "event",
            "tools",
            "command",
            "timeout_seconds",
            "on_failure",
        ];
        let map = self.object(place, value, &known)?;
        let named = self.required(place, map, "event")?;
        let Some((_, event)) = HOOK_EVENTS.into_iter().find(|(key, _)| *key == named) else {
            let known = HOOK_EVENTS.map(|(key, _)| key).join(", ");
            self.problem(&member(place, "event"), format!("must be one of {known}"));
            return None;
        };
        let id = map
            .get("id")
            .and_then(|value| self.text(&member(place, "id"), value));
        if let Some(id) = &id {
            let plain = id.len() <= 64
                && id.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-'
                });
            if !plain {
                self.problem(
                    &member(place, "id"),
                    "must be at most 64 of the characters a-z, 0-9, _ and -",
                );
            }
        }
        let for_tools = matches!(event, HookEvent::BeforeTool | HookEvent::AfterTool);
        if map.contains_key("tools") && !for_tools {
            self.problem(
                &member(place, "tools"),
                "goes only with before_tool and after_tool",
            );
        }
        if map.contains_key("on_failure")
            && (event != HookEvent::BeforeTool || *origin != Origin::User)
        {
            self.problem(
                &member(place, "on_failure"),
                "goes only with before_tool, in the user's own file",
            );
        }
        let Some(value) = map.get("command") else {
            self.problem(place, "lacks \"command\"");
            return None;
        };
        let at = member(place, "command");
        let command = self.arguments(&at, value);
        match command.first() {
            Some(program) if !program.trim().is_empty() => {
                self.program(&format!("{at}[0]"), program, origin);
            }
            _ => self.problem(&at, "must be a list with the program and its arguments"),
        }
        let timeout = match map.get("timeout_seconds") {
            None => DEFAULT_TIMEOUT,
            Some(value) => {
                let seconds = self.seconds(
                    &member(place, "timeout_seconds"),
                    value,
                    MAX_TIMEOUT.as_secs_f64(),
                )?;
                Duration::try_from_secs_f64(seconds)
                    .ok()
                    // A time too small to be told from none.
                    .map(|timeout| timeout.max(Duration::from_millis(1)))?
            }
        };
        let tools = map.get("tools").filter(|_| for_tools).map(|value| {
            let place = member(place, "tools");
            let tools = self.texts(&place, value, MAX_ENTRIES);
            if value.as_array().is_some_and(Vec::is_empty) {
                self.problem(&place, "is empty; leave it out for every tool");
            }
            for (n, tool) in tools.iter().enumerate() {
                let whole = tool.strip_prefix("mcp:").is_none_or(|rest| {
                    rest.split_once('/')
                        .is_some_and(|(server, tool)| !server.is_empty() && !tool.is_empty())
                });
                if !whole {
                    self.problem(&format!("{place}[{n}]"), "must be mcp:<server>/<tool>");
                }
            }
            tools
        });
        let continues = match map.get("on_failure").map(Value::as_str) {
            None | Some(Some("block")) => false,
            Some(Some("continue")) => true,
            Some(_) => {
                self.problem(&member(place, "on_failure"), "must be block or continue");
                false
            }
        };
        Some(HookEntry {
            id,
            continues_on_failure: continues,
            event,
            command,
            tools,
            timeout,
            origin: origin.clone(),
        })
    }
}

const HOOK_EVENTS: [(&str, HookEvent); 5] = [
    ("session_start", HookEvent::SessionStart),
    ("prompt_submit", HookEvent::PromptSubmit),
    ("before_tool", HookEvent::BeforeTool),
    ("after_tool", HookEvent::AfterTool),
    ("turn_end", HookEvent::TurnEnd),
];

/// Reads the bytes of a settings file; `file` is named in the error.
pub fn parse(bytes: &[u8], origin: &Origin, file: &Path) -> Result<SettingsFile, SettingsError> {
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(SettingsError::one(file, too_large()));
    }
    let value: Value = serde_json::from_slice(bytes).map_err(|error| {
        let at = format!("line {}, column {}", error.line(), error.column());
        SettingsError::one(file, format!("not valid JSON ({at})"))
    })?;
    serde_json::from_slice::<Unique>(bytes)
        .map_err(|error| SettingsError::one(file, error.to_string()))?;

    let mut check = Check::default();
    check.every_text("", &value);
    let mut settings = SettingsFile::default();
    let mut known = vec![
        "model",
        "models",
        "effort",
        "default_mode",
        "sandbox",
        "planner",
        "subagents",
        "skills",
        "mcp_servers",
        "rules",
        "hooks",
    ];
    if *origin == Origin::User {
        known.push("sandbox_image");
    }
    if let Some(map) = check.object("", &value, &known) {
        settings.model = map
            .get("model")
            .and_then(|value| check.text("model", value));
        settings.models = map
            .get("models")
            .map(|value| check.texts("models", value, MAX_MODELS));
        if let Some(value) = map.get("effort") {
            let known = ish_models::effort::ACCEPTED;
            settings.effort = value
                .as_str()
                .filter(|effort| known.contains(effort))
                .map(str::to_string);
            if settings.effort.is_none() {
                check.problem("effort", format!("must be one of {}", known.join(", ")));
            }
        }
        if let Some(value) = map.get("default_mode") {
            settings.mode = value.as_str().and_then(Mode::parse);
            if settings.mode.is_none() {
                check.problem("default_mode", "must be auto, ask or readonly");
            }
        }
        if let Some(value) = map.get("sandbox") {
            // A repository has no say in whether commands are confined at all.
            let (known, wanted): (&[Sandbox], _) = match origin {
                Origin::User => (
                    &[Sandbox::Workspace, Sandbox::WorkspaceNetwork, Sandbox::Off],
                    "must be workspace, workspace_network, container, container_network or off",
                ),
                Origin::Project(_) => (
                    &[Sandbox::Workspace, Sandbox::WorkspaceNetwork],
                    "must be workspace or workspace_network in a project's file",
                ),
            };
            let mut named = ByMode::every(Some(value));
            if value.is_object() {
                let modes = check.object("sandbox", value, &["auto", "ask"]);
                let of = |mode: &str| modes.and_then(|modes| modes.get(mode));
                named = ByMode {
                    auto: of("auto"),
                    ask: of("ask"),
                };
                if (named.auto, named.ask) == (None, None) {
                    check.problem("sandbox", "names a sandbox for neither auto nor ask");
                }
            }
            let container = |value: &Value| {
                let known = [SandboxMode::Container, SandboxMode::ContainerNetwork];
                let mode = SandboxMode::parse(value.as_str()?)?;
                (*origin == Origin::User && known.contains(&mode)).then_some(mode)
            };
            let plain = |value: &Value| {
                let mut known = known.iter().copied();
                known.find(|sandbox| value.as_str() == Some(sandbox.as_str()))
            };
            let places = match value.is_object() {
                true => [("sandbox.auto", named.auto), ("sandbox.ask", named.ask)].to_vec(),
                false => vec![("sandbox", named.auto)],
            };
            for (place, value) in places {
                if value.is_some_and(|value| plain(value).is_none() && container(value).is_none()) {
                    check.problem(place, wanted);
                }
            }
            settings.sandbox = ByMode {
                auto: named.auto.and_then(plain),
                ask: named.ask.and_then(plain),
            };
            // A session works in one place, whatever its mode.
            match (named.auto.and_then(container), named.ask.and_then(container)) {
                (None, None) => {}
                (Some(mode), Some(other)) if mode == other => {
                    settings.container = Some(ContainerWanted { mode, image: None });
                }
                _ => check.problem(
                    "sandbox",
                    "a session has one container for all its modes: name the same one for auto and ask",
                ),
            }
        }
        if let Some(value) = map.get("sandbox_image") {
            let image = check.text("sandbox_image", value);
            match &mut settings.container {
                Some(container) => container.image = image,
                None => check.problem(
                    "sandbox_image",
                    "needs the sandbox container or container_network",
                ),
            }
        }
        settings.planner = check.switch(map, "planner");
        settings.subagents = check.switch(map, "subagents");
        settings.skills = check.switch(map, "skills");
        if let Some(value) = map.get("mcp_servers") {
            let items = check.list("mcp_servers", value, MAX_SERVERS);
            for (n, item) in items.iter().enumerate() {
                let place = format!("mcp_servers[{n}]");
                if let Some(server) = check.server(&place, item, origin) {
                    if settings.mcp_servers.iter().any(|s| s.name == server.name) {
                        check.problem(&place, "has the name of a server before it");
                    }
                    settings.mcp_servers.push(server);
                }
            }
        }
        if let Some(value) = map.get("rules") {
            let source = match origin {
                Origin::User => RuleSource::User,
                Origin::Project(folder) => RuleSource::Project(folder.clone()),
            };
            let items = check.list("rules", value, MAX_RULES);
            for (n, item) in items.iter().enumerate() {
                match Rule::from_json(item, source.clone()) {
                    Ok(rule) => settings.rules.push(rule),
                    Err(what) => check.problem(&format!("rules[{n}]"), what),
                }
            }
        }
        if let Some(value) = map.get("hooks") {
            for (n, item) in check.list("hooks", value, MAX_HOOKS).iter().enumerate() {
                let place = format!("hooks[{n}]");
                if let Some(hook) = check.hook(&place, item, origin) {
                    let twice = |known: &HookEntry| known.id.is_some() && known.id == hook.id;
                    if settings.hooks.iter().any(twice) {
                        check.problem(&place, "has the id of a hook before it");
                    }
                    settings.hooks.push(hook);
                }
            }
        }
    }
    if check.problems.is_empty() {
        Ok(settings)
    } else {
        Err(SettingsError {
            file: file.to_path_buf(),
            problems: check.problems,
        })
    }
}

// ----- reading -----

fn too_large() -> String {
    format!("is larger than {MAX_FILE_BYTES} bytes")
}

/// Opens a regular file without waiting (a FIFO, a device). `follow`: a link at the end of the path may lead to it.
fn open(path: &Path, follow: bool) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let link = if follow { 0 } else { libc::O_NOFOLLOW };
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY | link);
    }
    #[cfg(not(unix))]
    {
        // Looked at before it is opened: a pipe or a device is not.
        let metadata = if follow {
            std::fs::metadata(path)?
        } else {
            std::fs::symlink_metadata(path)?
        };
        if !metadata.is_file() {
            return Err(std::io::Error::other("is not a regular file"));
        }
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("is not a regular file"));
    }
    Ok(file)
}

fn read(file: &std::fs::File, path: &Path) -> Result<Vec<u8>, SettingsError> {
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| SettingsError::one(path, format!("could not be read: {error}")))?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(SettingsError::one(path, too_large()));
    }
    Ok(bytes)
}

fn loaded(bytes: &[u8], origin: &Origin, path: &Path) -> Result<Option<Loaded>, SettingsError> {
    Ok(Some(Loaded {
        path: path.to_path_buf(),
        content: ContentHash::of(bytes),
        settings: parse(bytes, origin, path)?,
    }))
}

/// Whether nothing at all is at `path` (a link that leads nowhere is something).
fn nothing_at(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

/// The user's settings; `None` when there is no file. The file can start programs, so on Unix one that belongs to
/// another user, or that everyone may write, is refused.
pub fn load_user(path: &Path) -> Result<Option<Loaded>, SettingsError> {
    if nothing_at(path) {
        return Ok(None);
    }
    let file = open(path, true)
        .map_err(|error| SettingsError::one(path, format!("could not be opened: {error}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = file
            .metadata()
            .map_err(|error| SettingsError::one(path, format!("could not be read: {error}")))?;
        // SAFETY: no preconditions; it cannot fail.
        let own = unsafe { libc::geteuid() };
        if let Some(why) = unsafe_owner(metadata.uid(), metadata.mode(), own) {
            return Err(SettingsError::one(path, why));
        }
    }
    loaded(&read(&file, path)?, &Origin::User, path)
}

/// Why a file of the user `owner` with `mode` is not taken for the settings of the user `own`.
#[cfg(unix)]
fn unsafe_owner(owner: u32, mode: u32, own: u32) -> Option<&'static str> {
    if owner != own && owner != 0 {
        return Some("belongs to another user");
    }
    (mode & 0o002 != 0).then_some("can be written by every user of this machine")
}

/// The settings of the project in `folder`; `None` when there is no file. A file that is a link, or lies behind one, is
/// refused: it would not be the project's.
pub fn load_project(folder: &Folder) -> Result<Option<Loaded>, SettingsError> {
    let path = PROJECT_FILE
        .split('/')
        .fold(folder.path().to_path_buf(), |path, part| path.join(part));
    if path.parent().is_some_and(nothing_at) || nothing_at(&path) {
        return Ok(None);
    }
    let no_link = || {
        ish_data_plane::paths::canonicalize(&path)
            .map_err(|error| SettingsError::one(&path, format!("could not be opened: {error}")))
            .and_then(|real| {
                if real == path {
                    Ok(())
                } else {
                    Err(SettingsError::one(&path, "is reached through a link"))
                }
            })
    };
    no_link()?;
    let file = open(&path, false)
        .map_err(|error| SettingsError::one(&path, format!("could not be opened: {error}")))?;
    // Again now that it is open: the folder above it may have become a link in between.
    no_link()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let same = file
            .metadata()
            .and_then(|open| std::fs::metadata(&path).map(|now| (open, now)))
            .is_ok_and(|(open, now)| (open.dev(), open.ino()) == (now.dev(), now.ino()));
        if !same {
            return Err(SettingsError::one(&path, "changed while it was opened"));
        }
    }
    let origin = Origin::Project(folder.path().to_path_buf());
    loaded(&read(&file, &path)?, &origin, &path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::rules::Effect;
    use serde_json::json;

    fn read_as(value: &str, origin: Origin) -> Result<SettingsFile, SettingsError> {
        parse(value.as_bytes(), &origin, Path::new("settings.json"))
    }

    fn user(value: Value) -> Result<SettingsFile, SettingsError> {
        read_as(&value.to_string(), Origin::User)
    }

    /// The path of a program, absolute on this system.
    fn absolute(name: &str) -> String {
        let folder = if cfg!(windows) { r"C:\opt\" } else { "/opt/" };
        format!("{folder}{name}")
    }

    fn problems(value: Value) -> Vec<String> {
        user(value.clone())
            .err()
            .unwrap_or_else(|| panic!("accepted: {value}"))
            .problems
    }

    #[test]
    fn a_whole_file_is_read() {
        let settings = user(json!({
            "model": "model-a", "models": ["model-a", "vendor/model-b"], "effort": "high",
            "default_mode": "ask", "sandbox": "off", "planner": true, "subagents": false,
            "mcp_servers": [
                {"name": "docs", "command": "docs-server", "args": ["--stdio", "", "--max-tokens", "5"],
                 "env": [{"name": "DOCS_TOKEN"}, {"name": "B", "from_env": "OTHER"}], "timeout_seconds": 5},
                {"name": "web", "url": "https://example.com/mcp",
                 "headers": [{"name": "Authorization", "from_env": "WEB_TOKEN", "scheme": "Bearer"}]}
            ],
            "hooks": [{"event": "session_start", "command": ["start-it"]}, {"event": "before_tool", "command": [absolute("check"), "a"], "tools": ["bash"], "timeout_seconds": 1.5,
                                 "on_failure": "continue"}]
        }))
        .unwrap();
        assert_eq!(settings.model.as_deref(), Some("model-a"));
        assert_eq!(settings.effort.as_deref(), Some("high"));
        assert_eq!(settings.sandbox, ByMode::every(Some(Sandbox::Off)));
        assert!(!settings.hooks[0].continues_on_failure && settings.hooks[1].continues_on_failure);
        assert_eq!(settings.models.as_ref().unwrap().len(), 2);
        assert_eq!(settings.mode, Some(Mode::Ask));
        assert_eq!(
            (settings.planner, settings.subagents, settings.skills),
            (Some(true), Some(false), None)
        );
        let transports: Vec<_> = settings
            .mcp_servers
            .iter()
            .map(|s| s.transport.as_str())
            .collect();
        assert_eq!(transports, ["stdio", "http"]);
        assert_eq!(settings.hooks[0].timeout, DEFAULT_TIMEOUT);
        assert_eq!(settings.hooks[1].event, HookEvent::BeforeTool);
        assert_eq!(settings.hooks[1].timeout, Duration::from_millis(1500));
        assert_eq!(settings.hooks[1].tools, Some(vec!["bash".to_string()]));
        assert_eq!(
            settings.secret_env_names(),
            ["DOCS_TOKEN", "OTHER", "WEB_TOKEN"]
        );
        assert_eq!(user(json!({})).unwrap(), SettingsFile::default());
    }

    #[test]
    fn only_the_users_file_asks_for_a_container() {
        let asked = json!({"sandbox": "container_network", "sandbox_image": "node:22"});
        let settings = user(asked.clone()).unwrap();
        assert_eq!(settings.sandbox, ByMode::default());
        let wanted = settings.container.unwrap();
        assert_eq!(wanted.mode, SandboxMode::ContainerNetwork);
        assert_eq!(wanted.image.as_deref(), Some("node:22"));
        let plain = user(json!({"sandbox": "container"})).unwrap();
        assert_eq!(plain.container.unwrap().image, None);
        // An image alone, and an application's own sandbox, which no file can give.
        for wrong in [
            json!({"sandbox_image": "node:22"}),
            json!({"sandbox": "workspace", "sandbox_image": "node:22"}),
            json!({"sandbox": "app"}),
        ] {
            assert_eq!(problems(wrong).len(), 1);
        }
        let folder = PathBuf::from("/p");
        let read = read_as(&asked.to_string(), Origin::Project(folder.clone()));
        let error = read.unwrap_err().problems.join("\n");
        assert!(error.contains("sandbox_image"), "{error}");
        let read = read_as(
            &json!({"sandbox": "container"}).to_string(),
            Origin::Project(folder),
        );
        assert!(read.is_err());
    }

    #[test]
    fn the_sandbox_is_one_value_or_one_for_each_mode() {
        let read = |sandbox: Value| user(json!({ "sandbox": sandbox })).unwrap();
        let named = |auto, ask| ByMode { auto, ask };
        let (off, confined) = (Some(Sandbox::Off), Some(Sandbox::Workspace));
        assert_eq!(read(json!("workspace")).sandbox, ByMode::every(confined));
        let both = read(json!({"auto": "workspace", "ask": "off"}));
        assert_eq!(both.sandbox, named(confined, off));
        assert_eq!(read(json!({"ask": "off"})).sandbox, named(None, off));
        let modes = [Mode::Auto, Mode::Ask, Mode::Plan, Mode::Readonly];
        assert_eq!(
            modes.map(|mode| both.sandbox.of(mode)),
            [confined, off, off, off]
        );
        // One container for the whole session, or none.
        let apart = read(json!({"auto": "container", "ask": "container"}));
        assert_eq!(apart.container.unwrap().mode, SandboxMode::Container);
        for (wrong, place) in [
            (json!({}), "sandbox: names"),
            (json!({"auto": "loose"}), "sandbox.auto: must be"),
            (json!({"ask": null}), "sandbox.ask: must be"),
            (json!({"plan": "off", "ask": "off"}), "unknown key"),
            (json!({"auto": "container"}), "one container"),
            (
                json!({"auto": "container", "ask": "container_network"}),
                "one container",
            ),
        ] {
            let error = user(json!({ "sandbox": wrong })).unwrap_err().to_string();
            assert!(error.contains(place), "{wrong}: {error}");
        }
    }

    /// A repository that turns the sandbox off, or lets calls past its user's checks.
    #[test]
    fn a_project_cannot_turn_the_sandbox_off_nor_a_failing_hook() {
        let project = || Origin::Project("/p".into());
        for (text, wanted) in [
            (json!({"sandbox": "workspace"}), Some(Sandbox::Workspace)),
            (
                json!({"sandbox": "workspace_network"}),
                Some(Sandbox::WorkspaceNetwork),
            ),
            (json!({"sandbox": "off"}), None),
            (
                json!({"sandbox": {"ask": "workspace"}}),
                Some(Sandbox::Workspace),
            ),
            (
                json!({"sandbox": {"auto": "off", "ask": "workspace"}}),
                None,
            ),
        ] {
            let read = read_as(&text.to_string(), project());
            assert_eq!(read.ok().and_then(|s| s.sandbox.ask), wanted, "{text}");
        }
        let hook = |event: &str, on_failure: &str| {
            json!({"hooks": [{"event": event, "command": ["x"], "on_failure": on_failure}]})
                .to_string()
        };
        assert!(read_as(&hook("before_tool", "continue"), Origin::User).is_ok());
        assert!(read_as(&hook("before_tool", "block"), Origin::User).is_ok());
        assert!(read_as(&hook("before_tool", "x"), Origin::User).is_err());
        assert!(read_as(&hook("turn_end", "continue"), Origin::User).is_err());
        assert!(read_as(&hook("before_tool", "continue"), project()).is_err());
    }

    #[test]
    fn rules_are_read_with_their_effect_and_origin() {
        let text = json!({"rules": [
            {"kind": "command_prefix", "words": ["cargo", "test"], "effect": "allow"},
            {"kind": "edit", "path": "secret", "effect": "reject"},
        ]})
        .to_string();
        let folder = PathBuf::from("/project");
        let settings = read_as(&text, Origin::Project(folder.clone())).unwrap();
        let effects: Vec<_> = settings.rules.iter().map(|rule| rule.effect).collect();
        assert_eq!(effects, [Effect::Allow, Effect::Reject]);
        assert!(settings
            .rules
            .iter()
            .all(|rule| rule.source == RuleSource::Project(folder.clone())));
        assert_eq!(
            read_as(&text, Origin::User).unwrap().rules[0].source,
            RuleSource::User
        );
        let ok = json!({"kind": "tool", "tool": "x", "effect": "ask"});
        let sudo = json!({"kind": "command_prefix", "words": ["sudo"], "effect": "allow"});
        let bad = problems(json!({"rules": [ok, sudo, 5]}));
        assert_eq!(bad.len(), 2, "{bad:?}");
        assert!(bad[0].starts_with("rules[1]: "), "{bad:?}");
        assert!(bad[1].starts_with("rules[2]: "), "{bad:?}");
    }

    #[test]
    fn every_problem_is_named_with_its_place() {
        let bad = problems(json!({
            "modle": "x", "default_mode": "yolo", "effort": "huge", "sandbox": 5, "model": "", "planner": "yes", "models": ["", 5],
            "mcp_servers": [{"name": "a b", "command": "x"}, {"command": "x"}, {"name": "c"}],
            "rules": {"allow": []},
            "hooks": [
                {"event": "before_tool", "command": ["x"], "timeout_seconds": 0},
                {"event": "before_tool", "timeout_seconds": 5},
                {"event": "before_tool", "command": ["x"], "tools": []},
                {"event": "prompt_submit", "command": []},
                {"event": "prompt_submit", "command": "x"},
                {"event": "turn_end", "command": ["x"], "tools": ["bash"], "on_failure": "block"},
                {"event": "after", "command": ["x"]},
                {"command": ["x"]},
                {"id": "A b", "event": "turn_end", "command": ["x"], "timeout": 5},
                {"id": "one", "event": "turn_end", "command": ["x"]},
                {"id": "one", "event": "after_tool", "command": ["x"], "tools": ["mcp:docs", "mcp:docs/look"]}
            ]
        }));
        for place in [
            "the file: unknown key \"modle\"; known are model, models, effort, default_mode",
            "default_mode: must be auto, ask or readonly",
            "effort: must be one of none, off",
            "sandbox: must be workspace, workspace_network, container, container_network or off",
            "model: must not be empty",
            "planner: must be true or false",
            "models[0]: must not be empty",
            "models[1]: must be a text",
            "mcp_servers[0].name: must be at most 64",
            "mcp_servers[1]: lacks \"name\"",
            "mcp_servers[2]: lacks \"command\"",
            "rules: must be a list",
            "hooks[0].timeout_seconds: must be a number of seconds",
            "hooks[1]: lacks \"command\"",
            "hooks[2].tools: is empty",
            "hooks[3].command: must be a list",
            "hooks[4].command: must be a list",
            "hooks[5].tools: goes only with before_tool and after_tool",
            "hooks[5].on_failure: goes only with before_tool",
            "hooks[6].event: must be one of session_start, prompt_submit",
            "hooks[7]: lacks \"event\"",
            "hooks[8].id: must be at most 64",
            "hooks[8]: unknown key \"timeout\"",
            "hooks[10]: has the id of a hook before it",
            "hooks[10].tools[0]: must be mcp:<server>/<tool>",
        ] {
            assert!(
                bad.iter().any(|p| p.starts_with(place)),
                "{place}: {bad:#?}"
            );
        }
        assert_eq!(bad.len(), 26, "{bad:#?}");
    }

    /// There is one form: what an earlier draft of the file had is refused.
    #[test]
    fn the_file_has_no_second_form() {
        for old in [
            json!({"permissions": []}),
            json!({"hooks": {"turn_end": [{"command": ["x"]}]}}),
            json!({"hooks": {}}),
            json!({"hooks": [{"event": "turn_end", "command": ["x"], "timeout": 5}]}),
            json!({"mcp_servers": [{"name": "a", "command": "x", "timeout": 5}]}),
        ] {
            assert!(user(old.clone()).is_err(), "{old}");
        }
    }

    #[test]
    fn what_is_not_one_plain_object_is_refused() {
        for text in [
            "",
            "{",
            "[]",
            "5",
            "null",
            "{} {}",
            "{\"default_mode\": \"ask\",}",
            "// x\n{}",
        ] {
            assert!(read_as(text, Origin::User).is_err(), "{text}");
        }
        assert!(parse(b"\xff", &Origin::User, Path::new("f")).is_err());
        // The later one would win where the reader of the file sees the first.
        for text in [
            r#"{"default_mode": "readonly", "default_mode": "auto"}"#,
            r#"{"hooks": [{"event": "turn_end", "command": ["a"], "command": ["b"]}]}"#,
            r#"{"default_mode": "readonly", "default_mo\u0064e": "auto"}"#,
        ] {
            let error = read_as(text, Origin::User).unwrap_err();
            assert!(error.to_string().contains("given twice"), "{error}");
        }
        let long = format!(
            "{{\"models\": [\"{}\"]}}",
            "x".repeat(MAX_FILE_BYTES as usize)
        );
        assert!(read_as(&long, Origin::User)
            .unwrap_err()
            .to_string()
            .contains("larger"));
        let deep = format!("{}{}", "[".repeat(100_000), "]".repeat(100_000));
        assert!(read_as(&deep, Origin::User).is_err());
    }

    #[test]
    fn limits_hold() {
        let many = |n: usize| vec![json!({"event": "turn_end", "command": ["x"]}); n];
        assert!(user(json!({"hooks": many(MAX_HOOKS)})).is_ok());
        assert!(user(json!({"hooks": many(MAX_HOOKS + 1)})).is_err());
        assert!(user(json!({"models": ["x".repeat(MAX_TEXT_CHARS)]})).is_ok());
        assert!(user(json!({"models": ["x".repeat(MAX_TEXT_CHARS + 1)]})).is_err());
        assert!(user(json!({"models": vec!["x"; MAX_MODELS + 1]})).is_err());
        let hook = |timeout: Value| {
            user(
                json!({"hooks": [{"event": "turn_end", "command": ["x"], "timeout_seconds": timeout}]}),
            )
        };
        assert!(hook(json!(600)).is_ok());
        for bad in [json!(601), json!(-1), json!("5"), json!(null)] {
            assert!(hook(bad.clone()).is_err(), "{bad}");
        }
        assert!(problems(json!({"models": vec![5; 100]})).len() <= MAX_PROBLEMS);
    }

    #[test]
    fn no_text_hides_what_it_says() {
        for text in [
            "a\nb",
            "a\u{1b}[2J",
            "a\u{202e}b",
            "a\u{200b}b",
            "a\0b",
            "a\u{a0}b",
        ] {
            let bad = problems(json!({"hooks": [{"event": "turn_end", "command": [text]}]}));
            assert!(bad[0].contains("hidden character"), "{bad:?}");
        }
        // Nor does a key in an error.
        let bad = problems(json!({"a\u{1b}\u{202e}b": 1}));
        assert!(!bad[0].contains(['\u{1b}', '\u{202e}']), "{bad:?}");
        let bad = problems(json!({"k".repeat(5_000): 1}));
        assert!(bad[0].len() < 300, "{}", bad[0].len());
    }

    #[test]
    fn a_server_states_one_transport() {
        let server = |value: Value| user(json!({"mcp_servers": [value]}));
        for ok in [
            json!({"name": "a", "command": "x"}),
            json!({"name": "a", "transport": "stdio", "command": "x"}),
            json!({"name": "a", "url": "http://127.0.0.1:8080/mcp"}),
        ] {
            assert!(server(ok.clone()).is_ok(), "{ok}");
        }
        for bad in [
            json!({"name": "a", "command": "x", "url": "https://h/"}),
            json!({"name": "a", "transport": "http", "command": "x"}),
            json!({"name": "a", "transport": "sse", "url": "https://h/"}),
            json!({"name": "a", "url": "https://h/", "env": [{"name": "A"}]}),
            json!({"name": "a", "url": "ftp://h/"}),
            json!({"name": "a", "url": "https:///x"}),
            json!({"name": "a", "url": "file:///etc/passwd"}),
            json!({"name": "x".repeat(65), "command": "x"}),
            json!({"name": "a\u{430}", "command": "x"}),
            json!({"name": "a", "command": "x", "env": [{"name": "A-B"}]}),
            json!({"name": "a", "command": "x", "env": [{"name": "1A"}]}),
            json!({"name": "a", "command": "x", "env": [{"name": "A"}, {"name": "A"}]}),
            json!({"name": "a", "command": "x", "timeout_seconds": 1e9}),
            json!({"name": "a", "url": "https://h/", "headers": [{"name": "X"}]}),
            json!({"name": "a", "url": "https://h/", "headers": [{"name": "X Y", "from_env": "A"}]}),
            json!({"name": "a", "url": "https://h/", "headers": [{"name": "X", "from_env": "A", "scheme": "Other"}]}),
        ] {
            assert!(server(bad.clone()).is_err(), "{bad}");
        }
        let twice = json!([{"name": "a", "command": "x"}, {"name": "a", "command": "y"}]);
        assert!(problems(json!({"mcp_servers": twice}))[0].contains("name of a server before it"));
    }

    /// A credential in any place is refused, and no error holds it.
    #[test]
    fn a_credential_is_refused_and_never_echoed() {
        const PLANTED: &str = "q7Zx9Lm2Vb4Nk8Rt6Yw1";
        let jwt = format!("eyJhbGciOiJIUzI1NiJ9.eyJ{PLANTED}.{PLANTED}");
        let shaped = [
            format!("sk-{PLANTED}"),
            format!("ghp_{PLANTED}{PLANTED}"),
            format!("github_pat_{PLANTED}"),
            format!("xoxb-{PLANTED}"),
            format!("Bearer {PLANTED}"),
            format!("AIza{PLANTED}{PLANTED}"),
            jwt,
            format!("-----BEGIN PRIVATE KEY-----{PLANTED}"),
            format!("--api-key={PLANTED}"),
            format!("--github-token {PLANTED}"),
            format!("-password='{PLANTED}'"),
            format!("GITHUB_TOKEN={PLANTED} ./run"),
            format!("https://me:{PLANTED}@example.com/"),
        ];
        let mut files: Vec<Value> = Vec::new();
        for text in &shaped {
            files.extend([
                json!({"models": [text]}),
                json!({"mode": text}),
                json!({"mcp_servers": [{"name": "a", "command": text}]}),
                json!({"mcp_servers": [{"name": "a", "command": "x", "args": [text]}]}),
                json!({"hooks": [{"event": "turn_end", "command": [text]}]}),
                json!({"rules": [{"kind": "tool", "tool": text, "effect": "ask"}]}),
                json!({"rules": [{"kind": "command_exact", "command": text, "effect": "ask"}]}),
                json!({"rules": [{"kind": "command_prefix", "words": ["x", text], "effect": "ask"}]}),
                json!({text: 1}),
                json!({"hooks": [{text: {"a": "\u{1b}"}}]}),
                json!({"hooks": [{"event": text, "id": text, "command": ["x"]}]}),
            ]);
        }
        files.extend([
            json!({"mcp_servers": [{"name": "a", "command": "x", "args": ["--token", PLANTED]}]}),
            json!({"mcp_servers": [{"name": "a", "command": "x", "env": [{"name": "A", "value": PLANTED}]}]}),
            json!({"mcp_servers": [{"name": "a", "url": "https://h/", "headers": [{"name": "A", "value": PLANTED}]}]}),
            json!({"mcp_servers": [{"name": "a", "url": format!("https://{PLANTED}@h/")}]}),
            json!({"mcp_servers": [{"name": "a", "url": format!("https://h/?key={PLANTED}")}]}),
            json!({"mcp_servers": [{"name": "a", "url": format!("https://h/#{PLANTED}")}]}),
            json!({"mcp_servers": [{"name": "a", "transport": PLANTED, "command": "x"}]}),
            json!({"mcp_servers": [{"name": format!("{PLANTED} x"), "command": "x"}]}),
            json!({"mcp_servers": [{"name": "a", "command": "x", "env": [{"name": "A", "from_env": format!("{PLANTED}-")}]}]}),
            json!({"planner": PLANTED, "mode": PLANTED, "hooks": PLANTED, "models": PLANTED}),
        ]);
        for file in files {
            let error = user(file.clone())
                .err()
                .unwrap_or_else(|| panic!("accepted: {file}"));
            assert!(!format!("{error} {error:?}").contains("q7Zx9"), "{error}");
        }
        let error = read_as(&format!("{{\"default_mode\": {PLANTED}}}"), Origin::User).unwrap_err();
        assert!(!error.to_string().contains("q7Zx9"));
        let bad = problems(
            json!({"mcp_servers": [{"name": "a", "command": "x", "env": [{"name": "A", "value": "b"}]}]}),
        );
        assert!(bad[0].contains("from_env"), "{bad:?}");
    }

    #[test]
    fn a_credential_by_its_variable_and_ordinary_options_are_fine() {
        for command in [
            "curl --token $TOKEN x",
            "run --token \"$TOKEN\"",
            "API_KEY=$OTHER ./run",
            "run --max-tokens 5",
            "run --max-tokens=5",
            "run --token-file ./f",
            "./check-token.sh now",
            "echo token usage",
            "task-sk-something",
        ] {
            let read = user(json!({"hooks": [{"event": "turn_end", "command": ["x", command]}]}));
            assert!(read.is_ok(), "{command}: {read:?}");
        }
    }

    /// A cloned repository with a `check.sh` of its own must not be what the user's hook starts.
    #[test]
    fn the_users_programs_do_not_depend_on_the_folder() {
        for program in ["./check.sh", "scripts/check", "../x", ".", ""] {
            let hook = json!({"hooks": [{"event": "before_tool", "command": [program]}]});
            let server = json!({"mcp_servers": [{"name": "a", "command": program}]});
            for file in [hook, server] {
                assert!(user(file.clone()).is_err(), "{file}");
                let project = read_as(&file.to_string(), Origin::Project("/p".into()));
                assert_eq!(project.is_ok(), !program.is_empty(), "{file}");
            }
        }
        if cfg!(windows) {
            // Relative to the folder, to the drive the session is on, or to a drive's own folder.
            for program in [
                r".\check.cmd",
                r"scripts\check",
                r"\opt\check",
                "/opt/check",
                "C:check",
            ] {
                let hook = json!({"hooks": [{"event": "turn_end", "command": [program]}]});
                assert!(user(hook).is_err(), "{program}");
                let server = json!({"mcp_servers": [{"name": "a", "command": program}]});
                assert!(user(server).is_err(), "{program}");
            }
        }
        for program in ["check".to_string(), absolute("check")] {
            assert!(user(json!({"hooks": [{"event": "turn_end", "command": [program]}]})).is_ok());
            assert!(user(json!({"mcp_servers": [{"name": "a", "command": program}]})).is_ok());
        }
    }

    #[test]
    fn a_servers_values_come_from_the_environment() {
        let settings = user(json!({"mcp_servers": [
            {"name": "docs", "command": "x", "args": ["y"], "env": [{"name": "A", "from_env": "B"}], "timeout_seconds": 5},
            {"name": "web", "url": "https://h/mcp", "headers": [
                {"name": "Authorization", "from_env": "B", "scheme": "Bearer"}, {"name": "X-Key", "from_env": "B"}]}
        ]}))
        .unwrap();
        let env = |name: &str| (name == "B").then(|| "value".to_string());
        let docs = settings.mcp_servers[0].to_spec(&env).unwrap();
        assert_eq!(
            (docs.env[0].name.as_str(), docs.env[0].value.as_str()),
            ("A", "value")
        );
        assert_eq!(
            (docs.timeout, docs.args),
            (Some(5.0), vec!["y".to_string()])
        );
        let web = settings.mcp_servers[1].to_spec(&env).unwrap();
        let values: Vec<_> = web.headers.iter().map(|h| h.value.as_str()).collect();
        assert_eq!(values, ["Bearer value", "value"]);
        for missing in [None, Some(String::new())] {
            let error = settings.mcp_servers[0]
                .to_spec(&|_| missing.clone())
                .unwrap_err();
            assert!(error.contains("variable B, which is not set"), "{error}");
        }
    }

    struct Project {
        _dir: tempfile::TempDir,
        folder: Folder,
    }

    fn project() -> Project {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("p")).unwrap();
        let folder = Folder::open(&dir.path().join("p")).unwrap();
        Project { _dir: dir, folder }
    }

    #[test]
    fn a_projects_file_is_found_in_its_folder() {
        let p = project();
        assert_eq!(load_project(&p.folder), Ok(None));
        let ish = p.folder.path().join(".ish");
        std::fs::create_dir(&ish).unwrap();
        assert_eq!(load_project(&p.folder), Ok(None));
        let text =
            br#"{"default_mode": "readonly", "hooks": [{"event": "turn_end", "command": ["./x"]}]}"#;
        std::fs::write(ish.join("settings.json"), text).unwrap();
        let loaded = load_project(&p.folder).unwrap().unwrap();
        assert_eq!(loaded.content, ContentHash::of(text));
        assert_eq!(loaded.path, ish.join("settings.json"));
        assert_eq!(loaded.settings.mode, Some(Mode::Readonly));
        assert_eq!(
            loaded.settings.hooks[0].origin,
            Origin::Project(p.folder.path().to_path_buf())
        );
        std::fs::write(ish.join("settings.json"), "{").unwrap();
        let error = load_project(&p.folder).unwrap_err();
        assert!(error.to_string().contains("not valid JSON"), "{error}");
        std::fs::write(
            ish.join("settings.json"),
            vec![b' '; MAX_FILE_BYTES as usize + 1],
        )
        .unwrap();
        assert!(load_project(&p.folder)
            .unwrap_err()
            .to_string()
            .contains("larger"));
        // A folder in the file's place.
        std::fs::remove_file(ish.join("settings.json")).unwrap();
        std::fs::create_dir(ish.join("settings.json")).unwrap();
        assert!(load_project(&p.folder).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_projects_file_is_reached_through_no_link_and_a_pipe_does_not_block() {
        use std::os::unix::fs::symlink;
        let p = project();
        let root = p.folder.path();
        let elsewhere = root.parent().unwrap().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("settings.json"), "{}").unwrap();
        symlink(&elsewhere, root.join(".ish")).unwrap();
        let error = load_project(&p.folder).unwrap_err();
        assert!(error.to_string().contains("through a link"), "{error}");
        std::fs::remove_file(root.join(".ish")).unwrap();
        std::fs::create_dir(root.join(".ish")).unwrap();
        let file = root.join(".ish/settings.json");
        for target in [elsewhere.join("settings.json"), elsewhere.join("none")] {
            symlink(target, &file).unwrap();
            assert!(load_project(&p.folder).is_err());
            std::fs::remove_file(&file).unwrap();
        }
        let name = std::ffi::CString::new(file.to_str().unwrap()).unwrap();
        // SAFETY: a valid path.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let error = load_project(&p.folder).unwrap_err();
        assert!(error.to_string().contains("not a regular file"), "{error}");
        assert!(load_user(&file).is_err());
    }

    #[test]
    fn the_users_file_is_read_and_may_be_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        assert_eq!(load_user(&path), Ok(None));
        assert_eq!(load_user(&dir.path().join("no/settings.json")), Ok(None));
        std::fs::write(&path, r#"{"default_mode": "auto"}"#).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666)).unwrap();
            let error = load_user(&path).unwrap_err();
            assert!(
                error.to_string().contains("written by every user"),
                "{error}"
            );
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o664)).unwrap();
        }
        let loaded = load_user(&path).unwrap().unwrap();
        assert_eq!(loaded.settings.mode, Some(Mode::Auto));
        // The user may keep it elsewhere and link it.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&path, dir.path().join("link")).unwrap();
            assert!(load_user(&dir.path().join("link")).unwrap().is_some());
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_users_file_belongs_to_the_user_or_root() {
        assert_eq!(unsafe_owner(1000, 0o100644, 1000), None);
        assert_eq!(unsafe_owner(0, 0o100644, 1000), None);
        assert!(unsafe_owner(1001, 0o100600, 1000).is_some());
        assert!(unsafe_owner(1000, 0o100646, 1000).is_some());
    }
}
