//! The members of an agent run that a caller writes. A member that cannot be read refuses the run: read as
//! absent, it would turn off what the caller asked for, such as a data policy, a secret's mask or a token cap.
//! No message here repeats a value, which may be a secret.

use crate::permissions::{NativeDataPlanePolicy, RegisterAccessRule};
use ish_data_plane::events::UiError;
use serde::de::{Deserialize, Deserializer, Error as _, Visitor};
use serde_json::{Map, Value};

pub use ish_data_plane::protocols::unknown_option;

/// The first member of `map` that is not one of `options`.
pub fn undeclared<'a>(map: &'a Map<String, Value>, options: &[&str]) -> Option<&'a str> {
    map.keys()
        .map(String::as_str)
        .find(|name| !options.contains(name))
}

/// Refuse a request that holds a member which is not one of `options`.
pub(crate) fn only_declared(map: &Map<String, Value>, options: &[&str]) -> Result<(), UiError> {
    match undeclared(map, options) {
        None => Ok(()),
        Some(name) => Err(UiError::invalid_argument(unknown_option(name, options))),
    }
}

/// The names a request type declares: what serde asks a deserializer for when it reads a struct. A type with a
/// flattened member asks for a map and names none, so a request of its members is refused.
pub(crate) fn fields_of<'de, T: Deserialize<'de>>() -> &'static [&'static str] {
    struct Probe<'a>(&'a mut &'static [&'static str]);

    impl<'de> Deserializer<'de> for Probe<'_> {
        type Error = serde::de::value::Error;

        fn deserialize_any<V: Visitor<'de>>(self, _: V) -> Result<V::Value, Self::Error> {
            Err(Self::Error::custom("only the names are asked for"))
        }

        fn deserialize_struct<V: Visitor<'de>>(
            self,
            _: &'static str,
            fields: &'static [&'static str],
            visitor: V,
        ) -> Result<V::Value, Self::Error> {
            *self.0 = fields;
            self.deserialize_any(visitor)
        }

        serde::forward_to_deserialize_any! {
            bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes byte_buf option unit
            unit_struct newtype_struct seq tuple tuple_struct map enum identifier ignored_any
        }
    }

    let mut names: &'static [&'static str] = &[];
    // fails by design, after it has said the names
    let _ = T::deserialize(Probe(&mut names));
    names
}

const TEXTS: [&str; 19] = [
    "name",
    "instructions",
    "session_id",
    "trace_id",
    "user_prompt",
    "speculative_gate",
    "checkpoint_run_id",
    "execution_fingerprint",
    "context_handle",
    "blob_table_handle",
    "object_table_handle",
    "persistence_handle",
    "data_policy_handle",
    "secret_masker_handle",
    "skill_catalog_handle",
    "memory_handle",
    "sandbox_handle",
    "plan_handle",
    "event_bus_handle",
];

const FLAGS: [&str; 10] = [
    "sovereign",
    "resolve_source_data_in_rust",
    "artifact_barrier",
    "compaction",
    "finish_gate",
    "enable_circuit_breaker",
    "skip_rust_deref",
    "sanitize_literal_arguments",
    "pass_by_reference",
    "resume_checkpoint",
];

const COUNTS: [&str; 11] = [
    "max_turns",
    "max_artifact_retries",
    "compaction_ceiling",
    "context_window_tokens",
    "context_max_output_tokens",
    "circuit_breaker_threshold",
    "max_total_tokens",
    "max_unfolded_calls",
    "max_tool_result_chars",
    "max_depth",
    "max_active_skills",
];

/// Any whole number: a negative `structured_output_retries` keeps the default.
const INTEGERS: [&str; 2] = ["worker_id", "structured_output_retries"];

const TOOL_FLAGS: [&str; 6] = [
    "requires_approval",
    "return_direct",
    "exposed_to_model",
    "staged",
    "raw_handles",
    "unfoldable",
];

const TOOL_TEXTS: [&str; 4] = [
    "description",
    "requires_skill",
    "unfold_strategy",
    "skill_catalog_handle",
];

/// How deep `subagents` may nest.
const MAX_SUBAGENT_NESTING: usize = 32;

/// Marks a refusal of a value of another JSON type than the member's ([`of_type`] takes it off).
const WRONG_TYPE: &str = "\u{1}type:";

/// Splits a refusal of [`check`], [`data_plane_policy`] or [`known_secrets`] into whether the value is of the wrong
/// type (rather than a value of the right type that is not accepted) and its message.
pub fn of_type(refusal: &str) -> (bool, &str) {
    match refusal.strip_prefix(WRONG_TYPE) {
        Some(message) => (true, message),
        None => (false, refusal),
    }
}

fn wrong_type(message: impl std::fmt::Display) -> String {
    format!("{WRONG_TYPE}{message}")
}

fn present<'a>(object: &'a Value, name: &str) -> Option<&'a Value> {
    object.get(name).filter(|value| !value.is_null())
}

fn expect(
    object: &Value,
    at: &str,
    name: &str,
    kind: &str,
    fits: impl Fn(&Value) -> bool,
) -> Result<(), String> {
    match present(object, name) {
        Some(value) if !fits(value) => {
            let message = format!("{at}{name} must be {kind}");
            // A number where an integer of some range is wanted is of the right type and the wrong value.
            let number =
                kind.ends_with("integer") && (value.as_i64().is_some() || value.as_u64().is_some());
            Err(if number { message } else { wrong_type(message) })
        }
        _ => Ok(()),
    }
}

fn texts(value: &Value, name: &str) -> Result<Vec<String>, String> {
    let items = value
        .as_array()
        .ok_or_else(|| wrong_type(format!("{name} must be an array of strings")))?;
    items
        .iter()
        .enumerate()
        .map(|(n, item)| {
            let text = item.as_str().map(str::to_owned);
            text.ok_or_else(|| wrong_type(format!("{name}[{n}] must be a string")))
        })
        .collect()
}

/// The block lists of `guardrails`. An entry that is empty or blank is refused: every text holds it, so it
/// would block everything, and leaving it out would take a rule away without a word. Entries of another
/// type are left to the reading of the checkers.
fn block_lists(args: &Value) -> Result<(), String> {
    let Some(Value::Object(stages)) = present(args, "guardrails") else {
        return Ok(());
    };
    for (stage, checkers) in stages {
        for (n, checker) in checkers.as_array().into_iter().flatten().enumerate() {
            for name in ["denied_commands", "blocked_keywords"] {
                let entries = checker.get(name).and_then(Value::as_array);
                let blank = entries
                    .into_iter()
                    .flatten()
                    .position(|entry| entry.as_str().is_some_and(|text| text.trim().is_empty()));
                if let Some(at) = blank {
                    return Err(format!(
                        "guardrails.{stage}[{n}].{name}[{at}] must not be empty"
                    ));
                }
            }
        }
    }
    Ok(())
}

/// `known_secrets`; `None` when the member is absent or null. An entry that is not text is refused, not
/// dropped: it would not be masked.
pub fn known_secrets(args: &Value) -> Result<Option<Vec<String>>, String> {
    present(args, "known_secrets")
        .map(|value| texts(value, "known_secrets"))
        .transpose()
}

/// A member of `data_plane_policy`, or of one of its rules, that it does not have.
pub struct UnknownMember<'a> {
    pub name: &'a str,
    /// Where the member is, from the request.
    pub path: String,
    /// The members there are.
    pub options: &'static [&'static str],
}

const POLICY_MEMBERS: &[&str] = &[
    "rules",
    "default_mode",
    "mask_secrets",
    "mask_pii",
    "custom_patterns",
];

const RULE_MEMBERS: &[&str] = &[
    "agent_pattern",
    "source_tool_pattern",
    "target_tool_pattern",
    "mode",
];

/// The first member of `data_plane_policy` or of its rules that is not one of theirs.
pub fn unknown_policy_member(args: &Value) -> Option<UnknownMember<'_>> {
    fn of<'a>(
        value: &'a Value,
        path: &str,
        options: &'static [&'static str],
    ) -> Option<UnknownMember<'a>> {
        let name = value
            .as_object()?
            .keys()
            .find(|name| !options.contains(&name.as_str()))?;
        Some(UnknownMember {
            name,
            path: path.to_string(),
            options,
        })
    }
    let policy = present(args, "data_plane_policy")?;
    of(policy, "data_plane_policy", POLICY_MEMBERS).or_else(|| {
        let rules = policy.get("rules")?.as_array()?;
        rules
            .iter()
            .enumerate()
            .find_map(|(n, rule)| of(rule, &format!("data_plane_policy.rules[{n}]"), RULE_MEMBERS))
    })
}

fn access_mode(value: Option<&Value>, at: &str) -> Result<(), String> {
    match value.and_then(Value::as_str) {
        Some("allow" | "deny") => Ok(()),
        _ => {
            let message = format!("{at} must be 'allow' or 'deny'");
            Err(match value {
                Some(value) if !value.is_string() => wrong_type(message),
                _ => message,
            })
        }
    }
}

/// `data_plane_policy`; `None` when the member is absent or null.
pub(crate) fn data_plane_policy(args: &Value) -> Result<Option<NativeDataPlanePolicy>, String> {
    const AT: &str = "data_plane_policy";
    let Some(value) = present(args, AT) else {
        return Ok(None);
    };
    let object = value
        .as_object()
        .ok_or_else(|| wrong_type(format!("{AT} must be an object")))?;
    if let Some(unknown) = unknown_policy_member(args) {
        return Err(unknown_option(unknown.name, unknown.options));
    }
    access_mode(object.get("default_mode"), "data_plane_policy.default_mode")?;
    for flag in ["mask_secrets", "mask_pii"] {
        if object.get(flag).is_some_and(|value| !value.is_boolean()) {
            return Err(wrong_type(format!("{AT}.{flag} must be a boolean")));
        }
    }
    let rules = match object.get("rules") {
        Some(Value::Array(rules)) => rules,
        other => {
            let message = format!("{AT}.rules must be an array of rules");
            return Err(match other {
                Some(other) if !other.is_null() => wrong_type(message),
                _ => message,
            });
        }
    };
    for (n, rule) in rules.iter().enumerate() {
        let at = format!("{AT}.rules[{n}]");
        let members = rule
            .as_object()
            .ok_or_else(|| wrong_type(format!("{at} must be an object")))?;
        for name in ["agent_pattern", "source_tool_pattern"] {
            if !members.get(name).is_some_and(Value::is_string) {
                let message = format!("{at}.{name} must be a string");
                return Err(match members.get(name) {
                    Some(value) if !value.is_null() => wrong_type(message),
                    _ => message,
                });
            }
        }
        expect(
            rule,
            &format!("{at}."),
            "target_tool_pattern",
            "a string",
            Value::is_string,
        )?;
        // "" matches no agent and no tool, and a deny rule with it would deny nothing.
        for name in [
            "agent_pattern",
            "source_tool_pattern",
            "target_tool_pattern",
        ] {
            if members.get(name).and_then(Value::as_str) == Some("") {
                return Err(format!("{at}.{name} must not be empty"));
            }
        }
        access_mode(members.get("mode"), &format!("{at}.mode"))?;
        serde_json::from_value::<RegisterAccessRule>(rule.clone())
            .map_err(|_| format!("{at} is not a rule"))?;
    }
    let policy: NativeDataPlanePolicy = serde_json::from_value(value.clone()).map_err(|_| {
        format!("{AT}.custom_patterns must be an array of [pattern, replacement] string pairs")
    })?;
    for (n, pattern) in policy.custom_patterns.iter().enumerate() {
        if crate::permissions::check_mask_patterns(std::slice::from_ref(pattern)).is_err() {
            return Err(format!(
                "{AT}.custom_patterns[{n}][0] is not a regular expression"
            ));
        }
    }
    Ok(Some(policy))
}

/// The descriptors of a list of tools. A list or an entry of another shape is refused where it is planned.
fn check_tools(args: &Value, list: &str) -> Result<(), String> {
    let entries = present(args, list).and_then(Value::as_array);
    for (n, tool) in entries.into_iter().flatten().enumerate() {
        let at = format!("{list}[{n}].");
        for name in TOOL_FLAGS {
            expect(tool, &at, name, "a boolean", Value::is_boolean)?;
        }
        for name in TOOL_TEXTS {
            expect(tool, &at, name, "a string", Value::is_string)?;
        }
        if let Some(paths) = present(tool, "secret_inputs") {
            texts(paths, &format!("{at}secret_inputs"))?;
        }
        // The object an operation tool works on: the run reads it to find its own catalog, context or sandbox.
        if present(tool, "operation").is_some() {
            if let Some(payload) = present(tool, "base_payload") {
                let at = format!("{at}base_payload.");
                expect(payload, &at, "handle", "a string", Value::is_string)?;
            }
        }
    }
    Ok(())
}

fn check_subagents(args: &Value, at: &str, depth: usize) -> Result<(), String> {
    let entries = present(args, "subagents").and_then(Value::as_array);
    if depth > MAX_SUBAGENT_NESTING {
        return Ok(()); // building the subagents refuses the depth
    }
    for (n, child) in entries.into_iter().flatten().enumerate() {
        let at = format!("{at}subagents[{n}].");
        for name in ["description", "instructions"] {
            expect(child, &at, name, "a string", Value::is_string)?;
        }
        check_subagents(child, &at, depth + 1)?;
    }
    Ok(())
}

/// Check the form of every member of a run that is read as a plain value. Guardrails, costs, the structured
/// output schema, lifecycle observers, models and delegation have their own checks and errors.
pub fn check(args: &Value) -> Result<(), String> {
    for name in TEXTS {
        expect(args, "", name, "a string", Value::is_string)?;
    }
    for name in FLAGS {
        expect(args, "", name, "a boolean", Value::is_boolean)?;
    }
    for name in COUNTS {
        expect(args, "", name, "a non-negative integer", |value| {
            value.as_u64().is_some()
        })?;
    }
    for name in INTEGERS {
        expect(args, "", name, "an integer", |value| {
            value.as_i64().is_some() || value.as_u64().is_some()
        })?;
    }
    known_secrets(args)?;
    block_lists(args)?;
    if let Some(handles) = present(args, "mcp_client_handles") {
        texts(handles, "mcp_client_handles")?;
    }
    data_plane_policy(args)?;
    if let Some(paths) = present(args, "expected_artifacts") {
        texts(paths, "expected_artifacts")?;
    }
    for name in ["initial_source_data", "inherited_source_data"] {
        let Some(value) = present(args, name) else {
            continue;
        };
        let registers = value
            .as_object()
            .ok_or_else(|| wrong_type(format!("{name} must be an object of strings")))?;
        if let Some((key, _)) = registers.iter().find(|(_, value)| !value.is_string()) {
            return Err(wrong_type(format!("{name}.{key} must be a string")));
        }
    }
    if let Some(spent) = present(args, "spent") {
        ish_data_plane::approvals::RunSpent::parse(spent)?;
    }
    if let Some(draft) = present(args, "speculative_draft_model") {
        expect(
            draft,
            "speculative_draft_model.",
            "host",
            "a boolean",
            Value::is_boolean,
        )?;
    }
    for list in ["tools", "workflows", "host_subagents"] {
        check_tools(args, list)?;
    }
    expect(args, "", "host_subagents", "an array", Value::is_array)?;
    check_subagents(args, "", 0)
}

#[cfg(test)]
mod tests {
    use super::{check, data_plane_policy, known_secrets};
    use crate::config::RunnerConfig;
    use serde_json::{json, Value};

    fn refused(request: Value) -> String {
        let config = RunnerConfig::from_json(&request.to_string());
        config
            .request_config_error
            .unwrap_or_else(|| panic!("accepted: {request}"))
    }

    #[test]
    fn a_blank_entry_of_a_block_list_is_refused_and_one_of_another_list_is_not() {
        for stage in ["input", "tool_input", "tool_output", "output"] {
            for name in ["denied_commands", "blocked_keywords"] {
                for blank in ["", "  \t\n"] {
                    let checker = json!({ name: ["rm", blank] });
                    let request = json!({"guardrails": {stage: [checker]}});
                    assert_eq!(
                        refused(request),
                        format!("guardrails.{stage}[0].{name}[1] must not be empty")
                    );
                }
            }
        }
        assert!(check(&json!({"known_secrets": [""]})).is_ok());
    }

    #[test]
    fn a_policy_that_cannot_be_read_is_refused_and_named() {
        let rule = json!({"agent_pattern": "*", "source_tool_pattern": "*", "mode": "deny"});
        for (policy, member) in [
            (json!({"default_mode": "deny"}), "data_plane_policy.rules"),
            (json!({"rules": []}), "data_plane_policy.default_mode"),
            (
                json!({"rules": [], "default_mode": "Deny"}),
                "data_plane_policy.default_mode",
            ),
            (json!("deny"), "data_plane_policy"),
            (
                json!({"rules": [], "default_mode": "deny", "mask_secret": true}),
                "mask_secret",
            ),
            (
                json!({"rules": [{"agent_pattern": "*", "mode": "deny"}], "default_mode": "allow"}),
                "data_plane_policy.rules[0].source_tool_pattern",
            ),
            (
                json!({"rules": [rule.clone(), {"agent_pattern": "*", "source_tool_pattern": "*", "mode": "no"}], "default_mode": "allow"}),
                "data_plane_policy.rules[1].mode",
            ),
            (
                json!({"rules": [], "default_mode": "allow", "custom_patterns": [["(", "x"]]}),
                "data_plane_policy.custom_patterns[0][0]",
            ),
        ] {
            let error = refused(json!({"data_plane_policy": policy}));
            assert!(error.contains(member), "{member}: {error}");
        }
        for name in [
            "agent_pattern",
            "source_tool_pattern",
            "target_tool_pattern",
        ] {
            let mut empty = rule.clone();
            empty[name] = json!("");
            let error =
                refused(json!({"data_plane_policy": {"rules": [empty], "default_mode": "allow"}}));
            let named = format!("data_plane_policy.rules[0].{name} must not be empty");
            assert!(error.contains(&named), "{name}: {error}");
        }
        let request = json!({"data_plane_policy": {"rules": [rule], "default_mode": "allow"}});
        assert!(data_plane_policy(&request).unwrap().is_some());
        assert!(data_plane_policy(&json!({"data_plane_policy": null}))
            .unwrap()
            .is_none());
    }

    #[test]
    fn secrets_that_are_not_all_text_are_refused_without_being_repeated() {
        for (secrets, member) in [
            (json!(["sk-live-example", 12345]), "known_secrets[1]"),
            (json!("sk-live-example"), "known_secrets"),
            (json!({"key": "sk-live-example"}), "known_secrets"),
        ] {
            let error = refused(json!({"known_secrets": secrets}));
            assert!(error.starts_with(member), "{error}");
            assert!(!error.contains("sk-live-example"), "{error}");
            assert!(!error.contains("12345"), "{error}");
        }
        assert_eq!(known_secrets(&json!({})).unwrap(), None);
    }

    #[test]
    fn a_member_of_another_type_is_refused_not_ignored() {
        for (request, member) in [
            (json!({"max_total_tokens": 100_000.0}), "max_total_tokens"),
            (json!({"max_total_tokens": "100000"}), "max_total_tokens"),
            (json!({"max_total_tokens": -1}), "max_total_tokens"),
            (json!({"sovereign": "true"}), "sovereign"),
            (json!({"session_id": 7}), "session_id"),
            (
                json!({"expected_artifacts": ["a", 1]}),
                "expected_artifacts[1]",
            ),
            (
                json!({"initial_source_data": {"k": 1}}),
                "initial_source_data.k",
            ),
            (json!({"spent": {"turns": "one"}}), "spent"),
            (
                json!({"delegation": {"depth": "one"}}),
                "Invalid delegation",
            ),
            (json!({"max_depth": "3"}), "max_depth"),
            (
                json!({"tools": [{"name": "t", "requires_approval": "true"}]}),
                "tools[0].requires_approval",
            ),
            (
                json!({"tools": [{"name": "t", "secret_inputs": [1]}]}),
                "tools[0].secret_inputs[0]",
            ),
            (
                json!({"subagents": [{"name": "a", "subagents": [{"name": "b", "instructions": 1}]}]}),
                "subagents[0].subagents[0].instructions",
            ),
            (json!({"preset": "nano", "max_turns": "5"}), "max_turns"),
            (json!({"skill_catalog_handle": 5}), "skill_catalog_handle"),
            (json!({"context_handle": true}), "context_handle"),
            (json!({"memory_handle": 5}), "memory_handle"),
            (json!({"sandbox_handle": {}}), "sandbox_handle"),
            (json!({"plan_handle": true}), "plan_handle"),
            (json!({"event_bus_handle": []}), "event_bus_handle"),
            (json!({"mcp_client_handles": "c"}), "mcp_client_handles"),
            (
                json!({"mcp_client_handles": ["c", 1]}),
                "mcp_client_handles[1]",
            ),
            (
                json!({"tools": [{"name": "t", "skill_catalog_handle": 5}]}),
                "tools[0].skill_catalog_handle",
            ),
            (
                json!({"workflows": [{"name": "w", "skill_catalog_handle": true}]}),
                "workflows[0].skill_catalog_handle",
            ),
            (
                json!({"host_subagents": [{"name": "s", "skill_catalog_handle": {}}]}),
                "host_subagents[0].skill_catalog_handle",
            ),
            (
                json!({"tools": [{"name": "t", "operation": "skills.activate", "base_payload": {"handle": 5}}]}),
                "tools[0].base_payload.handle",
            ),
        ] {
            let error = refused(request);
            assert!(error.contains(member), "{member}: {error}");
        }
        assert!(check(&json!({"max_turns": null, "structured_output_retries": -1})).is_ok());
        assert!(RunnerConfig::from_json("{").request_config_error.is_some());
    }
}
