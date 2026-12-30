//! Every serialised Rust type against the schema it is published as, and every named schema type against the Rust that
//! answers it. A type that is new on either side fails here until it is checked or listed with the reason it is not public.

use super::{compare, load, resolve, sources};
use ish_core::ffi::ish_invoke_json;
use ish_data_plane::{approvals, crypto, events, guardrails, interceptors, permissions, types};
use ish_storage::{mailbox, wal};
use serde::de::{DeserializeOwned, Visitor};
use serde::forward_to_deserialize_any;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

// --- what serde knows of a type ----------------------------------------------------------------

/// A deserializer that reads nothing: it reports the members (or variants) the type asks for.
struct Members<'a>(&'a mut Vec<String>);

impl<'de> serde::Deserializer<'de> for Members<'_> {
    type Error = serde::de::value::Error;

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        fields: &'static [&'static str],
        _: V,
    ) -> Result<V::Value, Self::Error> {
        self.0.extend(fields.iter().map(|field| field.to_string()));
        Err(serde::de::Error::custom("read"))
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _: &'static str,
        variants: &'static [&'static str],
        _: V,
    ) -> Result<V::Value, Self::Error> {
        self.0.extend(variants.iter().map(|name| name.to_string()));
        Err(serde::de::Error::custom("read"))
    }

    fn deserialize_any<V: Visitor<'de>>(self, _: V) -> Result<V::Value, Self::Error> {
        Err(serde::de::Error::custom("not a struct or a plain enum"))
    }

    forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes byte_buf option unit unit_struct
        newtype_struct seq tuple tuple_struct map identifier ignored_any
    }
}

fn members_of<T: DeserializeOwned>() -> BTreeSet<String> {
    let mut names = Vec::new();
    let _ = T::deserialize(Members(&mut names));
    if names.is_empty() {
        // a struct with a flattened member reads itself as a map and tells no names
        let name = std::any::type_name::<T>().rsplit("::").next().unwrap();
        return sources::fields_with_flattened(name);
    }
    assert!(
        !names.is_empty(),
        "{} has no members serde can name",
        std::any::type_name::<T>()
    );
    names.into_iter().collect()
}

// --- sample values of a schema -----------------------------------------------------------------

/// A value of `schema`: with every property (`full`), or only the required ones and null wherever it is allowed.
fn sample(schema: &Value, root: &Value, full: bool) -> Value {
    sample_at(schema, root, full, 0)
}

/// As [`sample`]; a definition that contains itself is cut short where it nests deeply.
fn sample_at(schema: &Value, root: &Value, full: bool, depth: usize) -> Value {
    let full = full && depth < 12;
    let sample = |schema: &Value| sample_at(schema, root, full, depth + 1);
    let schema = resolve(schema, root);
    for branches in ["oneOf", "anyOf"] {
        if let Some(branches) = schema.get(branches).and_then(Value::as_array) {
            let null = branches.iter().find(|branch| branch["type"] == "null");
            return match null {
                Some(_) if !full => Value::Null,
                _ => sample(
                    branches
                        .iter()
                        .find(|branch| branch["type"] != "null")
                        .unwrap(),
                ),
            };
        }
    }
    if let Some(constant) = schema.get("const") {
        return constant.clone();
    }
    let kinds: Vec<&str> = match schema.get("type") {
        Some(Value::String(kind)) => vec![kind],
        Some(Value::Array(kinds)) => kinds.iter().filter_map(Value::as_str).collect(),
        _ => vec![],
    };
    if !full && kinds.contains(&"null") {
        return Value::Null;
    }
    if let Some(allowed) = schema.get("enum").and_then(Value::as_array) {
        return allowed
            .iter()
            .find(|value| !value.is_null())
            .unwrap()
            .clone();
    }
    let minimum = schema["minimum"].as_i64().unwrap_or(0);
    match kinds.iter().find(|kind| **kind != "null") {
        Some(&"string") => json!("1".repeat(schema["minLength"].as_u64().unwrap_or(1) as usize)),
        Some(&"integer") => json!(minimum.max(7)),
        Some(&"number") => json!(minimum.max(7) as f64 + 0.5),
        Some(&"boolean") => json!(true),
        Some(&"array") if full => match schema.get("items") {
            Some(items) => {
                let least = schema["minItems"].as_u64().unwrap_or(1).max(1);
                (0..least).map(|_| sample(items)).collect()
            }
            None => json!([1]),
        },
        Some(&"array") => json!([]),
        Some(&"object") => match (schema.get("properties"), schema.get("additionalProperties")) {
            (Some(Value::Object(properties)), _) => {
                let required = schema["required"].as_array().cloned().unwrap_or_default();
                properties
                    .iter()
                    .filter(|(name, _)| full || required.contains(&json!(name)))
                    .map(|(name, sub)| (name.clone(), sample(sub)))
                    .collect::<Map<_, _>>()
                    .into()
            }
            (None, Some(sub @ Value::Object(_))) if full => json!({"k": sample(sub)}),
            _ if full => json!({"k": 1}),
            _ => json!({}),
        },
        _ if full => json!({"any": [1, "two"]}),
        _ => Value::Null,
    }
}

/// [`sample`] of an object, also where null may stand in its place.
fn object_sample(schema: &Value, root: &Value, full: bool) -> Value {
    let mut schema = schema.clone();
    schema["type"] = json!("object");
    sample(&schema, root, full)
}

/// A null the schema allows and `T` cannot read is one Rust never writes: the answer's schema is the wider of the two.
fn keep_only_readable_nulls<T: DeserializeOwned>(
    value: &mut Value,
    schema: &Value,
    root: &Value,
    given: &[(&str, Value)],
) {
    let mut whole = object_sample(schema, root, true);
    for (member, given) in given {
        if whole.get(*member).is_some() {
            whole[*member] = given.clone();
        }
    }
    if serde_json::from_value::<T>(whole.clone()).is_err() {
        return;
    }
    for (member, found) in value.as_object_mut().unwrap() {
        let mut probe = whole.clone();
        probe[member] = Value::Null;
        if found.is_null() && serde_json::from_value::<T>(probe).is_err() {
            *found = whole[member].clone();
        }
    }
}

// --- the checks --------------------------------------------------------------------------------

struct Checks {
    operations: Value,
    values: Value,
    callbacks: Value,
    done: BTreeSet<String>,
    errors: Vec<String>,
}

impl Checks {
    fn new() -> Self {
        Self {
            operations: load("operation-schemas.json"),
            values: load("value-types.json"),
            callbacks: load("host-callbacks.json"),
            done: BTreeSet::new(),
            errors: Vec::new(),
        }
    }

    /// The schema at `place` and the document its `$ref`s resolve in. `place` is `operation request|response path...`, or
    /// `value Name path...` for a value type, `callback name request|response path...` for a host callback; a path step is a property, `[]` (the items), `{}` (a map's values), or
    /// `$Name` (a definition of the document).
    fn schema(&mut self, place: &str) -> Option<(Value, Value)> {
        let found = self.find(place);
        if let Err(error) = &found {
            self.errors.push(error.clone());
        }
        found.ok()
    }

    fn find(&self, place: &str) -> Result<(Value, Value), String> {
        let mut steps = place.split(' ');
        let first = steps.next().unwrap();
        let root = if first == "value" {
            self.values["structs"][steps.next().unwrap()].clone()
        } else if first == "callback" {
            let callback = &self.callbacks["callbacks"][steps.next().unwrap()];
            callback[format!("{}_schema", steps.next().unwrap()).as_str()].clone()
        } else {
            let side = format!("{}_schema", steps.next().unwrap());
            self.operations["operations"][first][side.as_str()].clone()
        };
        if !root.is_object() {
            return Err(format!("no schema at {place}"));
        }
        let mut node = root.clone();
        for step in steps {
            let next = {
                let mut from = resolve(&node, &root);
                // A nullable reference.
                if let Some(branches) = from.get("anyOf").and_then(Value::as_array) {
                    let branch = branches.iter().find(|b| b["type"] != "null");
                    from = resolve(branch.unwrap(), &root);
                }
                match step {
                    "[]" => &from["items"],
                    "{}" => &from["additionalProperties"],
                    _ => match step.strip_prefix('$') {
                        Some(name) => &root["$defs"][name],
                        None => &from["properties"][step],
                    },
                }
                .clone()
            };
            if !next.is_object() {
                return Err(format!("no {step} in the schema at {place}"));
            }
            node = next;
        }
        Ok((node, root))
    }

    fn compare(&mut self, name: &str, value: &Value, place: &str, full: bool) {
        let Some((schema, root)) = self.schema(place) else {
            return;
        };
        let mut found = Vec::new();
        compare(value, &schema, &root, name, full, &mut found);
        self.errors.extend(
            found
                .into_iter()
                .map(|error| format!("{error} (schema: {place})")),
        );
    }

    /// `T` has exactly the schema's members, and a full and a sparse value of the schema pass through it unchanged.
    fn data<T: DeserializeOwned + serde::Serialize>(&mut self, name: &str, places: &[&str]) {
        self.data_with::<T>(name, places, &[], &[]);
    }

    /// As [`Self::data`], for a type with members the published object does not carry: `kept`, each with the reason.
    fn data_except<T: DeserializeOwned + serde::Serialize>(
        &mut self,
        name: &str,
        places: &[&str],
        kept: &[(&str, &str)],
    ) {
        self.data_with::<T>(name, places, kept, &[]);
    }

    /// As [`Self::data_except`], with a value for each member whose schema does not say what its items hold.
    fn data_with<T: DeserializeOwned + serde::Serialize>(
        &mut self,
        name: &str,
        places: &[&str],
        kept: &[(&str, &str)],
        given: &[(&str, Value)],
    ) {
        self.done.insert(name.to_string());
        let members = members_of::<T>();
        for (extra, _) in kept {
            assert!(members.contains(*extra), "{name} has no member {extra}");
        }
        for place in places {
            let Some((schema, root)) = self.schema(place) else {
                continue;
            };
            let schema = resolve(&schema, &root);
            let Some(properties) = schema["properties"].as_object() else {
                self.errors.push(format!("{place} lists no properties"));
                continue;
            };
            let published: BTreeSet<String> = properties.keys().cloned().collect();
            let own: BTreeSet<String> = members
                .iter()
                .filter(|member| !kept.iter().any(|(extra, _)| extra == member))
                .cloned()
                .collect();
            for member in own.difference(&published) {
                self.errors
                    .push(format!("{name}.{member} is not in the schema at {place}"));
            }
            for member in published.difference(&own) {
                self.errors.push(format!(
                    "{place} publishes {member}, which {name} does not have"
                ));
            }
            'values: for full in [true, false] {
                let mut value = object_sample(schema, &root, full);
                for (member, given) in given {
                    if value.get(*member).is_some() {
                        value[*member] = given.clone();
                    }
                }
                if !full {
                    keep_only_readable_nulls::<T>(&mut value, schema, &root, given);
                }
                let read: T = loop {
                    match serde_json::from_value(value.clone()) {
                        Ok(read) => break read,
                        // A member Rust always writes and the schema calls optional.
                        Err(error) => match error
                            .to_string()
                            .strip_prefix("missing field `")
                            .and_then(|rest| rest.split('`').next())
                            // Only a message that calls tools may leave its content out.
                            .or_else(|| {
                                let needed = error.to_string().contains("null content");
                                (needed && value.get("content").is_none()).then_some("content")
                            }) {
                            Some(missing) if schema["properties"][missing].is_object() => {
                                value[missing] = sample(&schema["properties"][missing], &root, true)
                            }
                            _ => {
                                self.errors.push(format!(
                                    "{name} does not read {value} ({place}): {error}"
                                ));
                                continue 'values;
                            }
                        },
                    }
                };
                let written = serde_json::to_value(read).unwrap();
                self.compare(name, &written, place, full);
                if full {
                    for (member, given) in value.as_object().unwrap() {
                        if &written[member] != given {
                            self.errors.push(format!(
                                "{name}.{member} read {given} and wrote {} ({place})",
                                written[member]
                            ));
                        }
                    }
                }
            }
        }
    }

    /// A type an operation answers (or reads) under other names: `named` pairs each member that differs with its published
    /// name, "" where the other side has none. The values are the operation's own, which the response check of the
    /// conformance run validates; here, no member may come or go on one side alone.
    fn mapped<T: DeserializeOwned>(&mut self, name: &str, place: &str, named: &[(&str, &str)]) {
        self.done.insert(name.to_string());
        let Some((schema, root)) = self.schema(place) else {
            return;
        };
        let Some(properties) = resolve(&schema, &root)["properties"].as_object() else {
            self.errors.push(format!("{place} lists no properties"));
            return;
        };
        let mut expected = BTreeSet::new();
        let mut own = members_of::<T>();
        for (member, published) in named {
            if !member.is_empty() && !own.remove(*member) {
                self.errors.push(format!("{name} has no member {member}"));
            }
            if !published.is_empty() {
                expected.insert(published.to_string());
            }
        }
        expected.extend(own);
        let published: BTreeSet<String> = properties.keys().cloned().collect();
        if expected != published {
            self.errors.push(format!(
                "{name} stands for {expected:?}, the schema at {place} lists {published:?}"
            ));
        }
    }

    /// Values Rust writes against one schema: each valid, and together with every property it lists.
    fn written(&mut self, name: &str, place: &str, values: Vec<Value>) {
        self.done.insert(name.to_string());
        let Some((schema, root)) = self.schema(place) else {
            return;
        };
        let schema = resolve(&schema, &root);
        let mut missing: BTreeSet<String> = match schema["properties"].as_object() {
            Some(properties) => properties.keys().cloned().collect(),
            None => BTreeSet::new(),
        };
        for value in values {
            self.compare(name, &value, place, false);
            for member in value.as_object().into_iter().flatten() {
                missing.remove(member.0);
            }
        }
        for member in missing {
            self.errors.push(format!(
                "no {name} writes {member} of the schema at {place}"
            ));
        }
    }

    /// A plain enum: its variants are the schema's values.
    fn variants<T: DeserializeOwned>(&mut self, name: &str, places: &[&str]) {
        self.variants_except::<T>(name, places, &[]);
    }

    fn variants_except<T: DeserializeOwned>(
        &mut self,
        name: &str,
        places: &[&str],
        kept: &[(&str, &str)],
    ) {
        self.done.insert(name.to_string());
        let own: BTreeSet<String> = members_of::<T>()
            .into_iter()
            .filter(|variant| !kept.iter().any(|(extra, _)| extra == variant))
            .collect();
        for place in places {
            let Some((schema, root)) = self.schema(place) else {
                continue;
            };
            let Some(values) = resolve(&schema, &root)["enum"].as_array() else {
                self.errors.push(format!("{name}: {place} lists no values"));
                continue;
            };
            let listed: BTreeSet<String> = values
                .iter()
                .filter_map(|value| value.as_str().map(str::to_string))
                .collect();
            if own != listed {
                self.errors.push(format!(
                    "{name} has {own:?}, the schema at {place} lists {listed:?}"
                ));
            }
        }
    }
}

/// A prompt part of each kind, with every member its kind has. The schema's `type` is an open string (a later version
/// may add kinds), so a sample made from it names no kind Rust has.
fn prompt_parts() -> Value {
    json!([
        {"type": "text", "text": "t"},
        {"type": "image", "data": "eA==", "media_type": "image/png", "uri": "file:///i.png"},
        {"type": "resource_link", "uri": "file:///l", "name": "l", "mime_type": "text/plain", "description": "d"},
        {"type": "resource", "uri": "file:///r", "text": "t", "blob": "eA==", "mime_type": "text/plain"},
    ])
}

fn run_checks() -> Checks {
    let mut checks = Checks::new();
    let c = &mut checks;

    // ish-data-plane: messages, usage, results and events.
    let history = "agent.run response history [] ";
    let usage = "agent.run response model_usages []";
    c.data::<types::ToolCall>(
        "ish-data-plane::ToolCall",
        &["agent.run response history [] tool_calls []"],
    );
    c.data::<types::ChatMessage>("ish-data-plane::ChatMessage", &[history.trim_end()]);
    c.data::<types::ModelUsage>("ish-data-plane::ModelUsage", &[usage]);
    c.data::<types::CostRateProvenance>(
        "ish-data-plane::CostRateProvenance",
        &[
            "agent.run response model_usages [] cost_rate_provenance",
            "agent.run request $ModelConfig cost_rate_provenance",
        ],
    );
    c.data::<types::Warning>(
        "ish-data-plane::Warning",
        &["agent.run response warnings []"],
    );
    c.variants::<types::StopReason>(
        "ish-data-plane::StopReason",
        &["agent.run response stop_reason"],
    );
    c.data::<types::VerificationReport>(
        "ish-data-plane::VerificationReport",
        &["agent.run response verification"],
    );
    // A host's answer is read member by member, each one optional.
    c.mapped::<types::ModelResponse>("ish-data-plane::ModelResponse", "value ModelResponse", &[]);
    c.data::<types::StreamEvent>(
        "ish-data-plane::StreamEvent",
        &["agent.stream.advance response event"],
    );
    c.data::<approvals::RunSpent>(
        "ish-data-plane::RunSpent",
        &[
            "agent.resume.plan response spent",
            "agent.run request spent",
        ],
    );
    c.data::<events::CoreEvent>(
        "ish-data-plane::CoreEvent",
        &["session.events.advance response event"],
    );
    c.data::<events::ConfigOption>(
        "ish-data-plane::ConfigOption",
        &[
            "session.config response options []",
            "session.set_config response option",
        ],
    );
    c.data::<events::McpServerSpec>(
        "ish-data-plane::McpServerSpec",
        &[
            "session.start request options mcp_servers []",
            "session.load request mcp_servers []",
        ],
    );
    c.data::<events::NameValue>(
        "ish-data-plane::NameValue",
        &[
            "session.start request options mcp_servers [] env []",
            "session.start request options mcp_servers [] headers []",
        ],
    );
    c.data_except::<events::SessionOptions>(
        "ish-data-plane::SessionOptions",
        &["session.start request options"],
        &[("agent", "the operation's own agent member")],
    );
    c.variants::<events::Mode>(
        "ish-data-plane::Mode",
        &["session.start request options mode"],
    );

    // ish-data-plane: policies, tracing, crypto and tables.
    c.data::<crypto::CryptoBackendInfo>(
        "ish-data-plane::CryptoBackendInfo",
        &["crypto.info response"],
    );
    c.data::<guardrails::RegisterAccessRule>(
        "ish-data-plane::RegisterAccessRule",
        &["data_policy.create request rules []"],
    );
    c.data_with::<guardrails::NativeDataPlanePolicy>(
        "ish-data-plane::NativeDataPlanePolicy",
        &["data_policy.create request"],
        &[],
        &[("custom_patterns", json!([["id", "[0-9]+"]]))],
    );
    c.data::<guardrails::PolicyCallbackDecision>(
        "ish-data-plane::PolicyCallbackDecision",
        &["data_policy.normalize_callback_result response"],
    );
    c.data::<interceptors::GuardrailChecker>(
        "ish-data-plane::GuardrailChecker",
        &["agent.run request guardrails input []"],
    );
    c.data::<permissions::PermissionDecision>(
        "ish-data-plane::PermissionDecision",
        &["permissions.check response"],
    );
    c.variants::<interceptors::LifecycleEvent>(
        "ish-data-plane::LifecycleEvent",
        &[
            "value LifecycleRequest event",
            "agent.run request $LifecycleObserver events []",
        ],
    );
    c.variants::<interceptors::LifecycleEntity>(
        "ish-data-plane::LifecycleEntity",
        &[
            "value LifecycleRequest $LifecycleContext entity_type",
            "agent.run request $LifecycleObserver entity_types []",
        ],
    );
    c.data::<interceptors::LifecycleContext>(
        "ish-data-plane::LifecycleContext",
        &["value LifecycleRequest $LifecycleContext"],
    );
    let parent = interceptors::TraceParent {
        version: "00".into(),
        trace_id: "a".repeat(32),
        parent_id: "b".repeat(16),
        trace_flags: "01".into(),
    };
    c.written(
        "ish-data-plane::TraceParent",
        "trace.context.child response traceparent",
        vec![json!(parent)],
    );
    let context = |tracestate| interceptors::TraceContext {
        traceparent: parent.clone(),
        tracestate,
    };
    c.written(
        "ish-data-plane::TraceContext",
        "trace.context.child response",
        vec![json!(context(Some("k=v".into()))), json!(context(None))],
    );
    c.written(
        "ish-data-plane::CycleRecord",
        "cycle_detector.history response cycles []",
        vec![json!(interceptors::CycleRecord {
            tool_name: "read".into(),
            count: 3,
            payload: json!({"path": "a"}),
            timestamp: 1.5,
        })],
    );
    c.written(
        "ish-data-plane::MetricsSnapshot",
        "metrics.snapshot response",
        vec![json!(interceptors::MetricsSnapshot {
            calls: [("agent".to_string(), 2)].into(),
            errors: 1,
            total_duration_ms: 2.5,
        })],
    );
    c.mapped::<ish_data_plane::protocols::ExpectedToolCall>(
        "ish-data-plane::ExpectedToolCall",
        "eval.assert request expected_tool_calls []",
        // The id of a recorded call is accepted and ignored.
        &[("", "id")],
    );
    c.mapped::<ish_data_plane::blob_table::BlobMetadata>(
        "ish-data-plane::BlobMetadata",
        "data.blob.metadata response metadata",
        // The operation adds where the blob is stored.
        &[("", "path")],
    );
    let action =
        json!({"id": "c", "name": "n", "arguments": {}, "intent_id": "i", "idempotency_key": "k"});
    c.data_with::<approvals::AgentResumePlan>(
        "ish-data-plane::AgentResumePlan",
        &["agent.resume.plan response"],
        &[],
        &[("actions", json!([action]))],
    );

    // ish-caps.
    c.variants::<ish_caps::jobs::JobState>(
        "ish-caps::JobState",
        &[
            "agent.run response background_jobs [] state",
            "session.jobs response jobs [] state",
        ],
    );
    c.variants::<ish_caps::jobs::Tracking>(
        "ish-caps::Tracking",
        &[
            "agent.run response background_jobs [] tracking",
            "session.jobs response jobs [] tracking",
        ],
    );
    let profile = json!(ish_caps::os_sandbox::SandboxProfile::default());
    c.data_with::<ish_caps::os_sandbox::SandboxPlan>(
        "ish-caps::SandboxPlan",
        &["sandbox.assess response"],
        &[],
        &[("profile", profile), ("isolation_level", json!("kernel"))],
    );
    c.data::<ish_caps::os_sandbox::ProcessExecution>(
        "ish-caps::ProcessExecution",
        &["sandbox.process.execute response"],
    );
    // The operation writes the two streams as text; the struct holds their bytes.
    c.mapped::<ish_caps::os_sandbox::SandboxExecutionResult>(
        "ish-caps::SandboxExecutionResult",
        "sandbox.wasm.execute response",
        &[],
    );
    c.mapped::<ish_caps::wasm::WasmExecutionAbiRequest>(
        "ish-caps::WasmExecutionAbiRequest",
        "sandbox.wasm.execute request",
        &[],
    );
    c.mapped::<ish_caps::jobs::JobInfo>(
        "ish-caps::JobInfo",
        "agent.run response background_jobs []",
        // Kept for the supervisor's own bookkeeping.
        &[("owner", ""), ("procs", "")],
    );

    // ish-context.
    c.data::<ish_context::store::ContextEntry>(
        "ish-context::ContextEntry",
        &["context.get response entry"],
    );
    c.data::<ish_context::store::ContextSlice>(
        "ish-context::ContextSlice",
        &["context.read_bytes response slice"],
    );
    c.data::<ish_context::store::ContextLineSlice>(
        "ish-context::ContextLineSlice",
        &["context.read_lines response slice"],
    );
    c.data::<ish_context::store::GrepMatch>(
        "ish-context::GrepMatch",
        &["context.grep response matches []"],
    );
    c.data::<ish_context::memory::MemoryEntry>(
        "ish-context::MemoryEntry",
        &["memory.search response results []"],
    );
    c.written(
        "ish-context::SkillActivation",
        "skills.activate response",
        vec![json!(ish_context::skills::SkillActivation {
            name: "n".into(),
            description: "d".into(),
            content: "c".into(),
            active_skills: vec!["n".into()],
            evicted: vec!["m".into()],
        })],
    );

    // ish-storage.
    c.variants::<wal::WalMode>(
        "ish-storage::WalMode",
        &[
            "persistence.create request mode",
            "persistence.create response wal_mode",
        ],
    );
    c.variants::<wal::OverflowPolicy>(
        "ish-storage::OverflowPolicy",
        &["persistence.create request overflow_policy"],
    );
    c.mapped::<wal::SideEffectIntent>(
        "ish-storage::SideEffectIntent",
        "persistence.intent.get response intent",
        &[("arguments_json", "arguments"), ("result_json", "result")],
    );
    c.mapped::<wal::WorkflowStepClaimRecord>(
        "ish-storage::WorkflowStepClaimRecord",
        "persistence.workflow.steps response execution_claims []",
        &[("input_json", "input"), ("output_json", "output")],
    );
    let intent = "persistence.intent.claim_irreversible request intent ";
    c.variants::<wal::CapabilityTier>(
        "ish-storage::CapabilityTier",
        &[&format!("{intent}capability_tier")],
    );
    c.variants::<wal::SideEffectStatus>(
        "ish-storage::SideEffectStatus",
        &[&format!("{intent}status")],
    );
    c.data::<ish_storage::wal::EvaluationRunSummary>(
        "ish-storage::EvaluationRunSummary",
        &["eval.run.list response runs []"],
    );
    c.data::<mailbox::ChannelEvent>(
        "ish-storage::ChannelEvent",
        &["events.history response events []"],
    );
    c.variants::<mailbox::TopicGrammar>(
        "ish-storage::TopicGrammar",
        &["events.create response grammar"],
    );
    c.variants::<mailbox::MessageClass>(
        "ish-storage::MessageClass",
        &[
            "events.mailbox.send request message_class",
            "events.durable_mailbox.claim response claim message class",
        ],
    );
    c.variants::<mailbox::EventOverflowPolicy>(
        "ish-storage::EventOverflowPolicy",
        &[
            "events.mailbox.create request overflow_policy",
            "events.mailbox.stats response overflow_policy",
        ],
    );
    c.data::<mailbox::FlowControlQuota>(
        "ish-storage::FlowControlQuota",
        &["events.mailbox.create response quota"],
    );
    c.data::<mailbox::DeliveryGapEvent>(
        "ish-storage::DeliveryGapEvent",
        &["events.mailbox.delivery_gaps response delivery_gaps []"],
    );
    c.data::<mailbox::QueuedMessage>(
        "ish-storage::QueuedMessage",
        &["events.durable_mailbox.claim response claim message"],
    );
    c.data::<mailbox::ClaimedMailboxMessage>(
        "ish-storage::ClaimedMailboxMessage",
        &["events.durable_mailbox.claim response claim"],
    );

    // ish-models.
    c.data::<ish_models::call::ModelWarning>(
        "ish-models::ModelWarning",
        &["model.decide response warnings []"],
    );
    let answer =
        json!({"name": "n", "answer": true, "confidence": 0.5, "probabilities": {"yes": 0.5}});
    c.data_with::<ish_models::decisions::DecisionAnswer>(
        "ish-models::DecisionAnswer",
        &["model.decide response answers []"],
        &[],
        &[("probabilities", answer["probabilities"].clone())],
    );
    c.data_with::<ish_models::decisions::DecisionResponse>(
        "ish-models::DecisionResponse",
        &["model.decide response"],
        &[],
        &[("answers", json!([answer]))],
    );
    let message = json!({"role": "user", "content": [{"type": "text", "text": "hi"}]});
    let tool = json!({"type": "function", "function": {"name": "read"}});
    c.data_with::<ish_models::host::HostModelRequest>(
        "ish-models::HostModelRequest",
        &["value HostModelRequest"],
        &[],
        &[("messages", json!([message])), ("tools", json!([tool]))],
    );

    // Every kind of question, with every member the schema lists between them.
    let questions = [
        json!({"type": "predicate", "name": "n", "instructions": "i"}),
        json!({"type": "choice", "name": "n", "instructions": "i", "choices": ["a", "b"]}),
        json!({"type": "score", "name": "n", "instructions": "i", "levels": ["a", "b"]}),
    ]
    .map(|question| {
        json!(serde_json::from_value::<ish_models::decisions::DecisionQuestion>(question).unwrap())
    });
    c.written(
        "ish-models::DecisionQuestion",
        "model.decide request questions []",
        questions.into(),
    );

    // ish-engine. The settings structs are only written, as parts of the resolved configuration.
    let options =
        json!({"model": "openai_chat:m", "preset": "coding", "sandbox": {"root_dir": "."}});
    let answer = ish_invoke_json(
        "agent.configuration",
        &json!({"agent": options}).to_string(),
    );
    let answer: Value = serde_json::from_str(&answer).unwrap();
    assert_eq!(answer["ok"], true, "{answer}");
    let resolved = &answer["data"];
    let place = "agent.configuration response";
    c.compare("agent.configuration", resolved, place, false);
    for (name, member) in [
        ("ModelSettings", ""),
        ("ImageSettings", " image_limits"),
        ("AttemptSettings", " retries"),
        ("TimeoutSettings", " timeouts"),
    ] {
        let model = &resolved["models"][0];
        let value = if member.is_empty() {
            model
        } else {
            &model[member.trim()]
        };
        let place = format!("{place} models []{member}");
        c.written(&format!("ish-models::{name}"), &place, vec![value.clone()]);
    }
    c.mapped::<ish_engine::subagents::HostSubagentInvocation>(
        "ish-engine::HostSubagentInvocation",
        "callback host_subagent request",
        &[],
    );
    c.data::<ish_engine::config::GuardrailStages>(
        "ish-engine::GuardrailStages",
        &["agent.run request guardrails"],
    );
    c.data::<ish_engine::subagents::SubagentTaskRequest>(
        "ish-engine::SubagentTaskRequest",
        &["subagent.task.normalize response"],
    );
    c.data::<ish_engine::subagents::DelegationState>(
        "ish-engine::DelegationState",
        &["agent.run request delegation"],
    );
    let counts = ish_engine::async_delegation::UsageCounts {
        prompt_tokens: 1,
        completion_tokens: 2,
        reasoning_tokens: 3,
        total_tokens: 4,
        cost_usd: 0.5,
        cost_estimate_complete: false,
    };
    c.written(
        "ish-engine::UsageCounts",
        "async_fleet.get response job usage total",
        vec![json!(counts)],
    );
    c.written(
        "ish-engine::JobUsage",
        "async_fleet.get response job usage",
        vec![json!(ish_engine::async_delegation::JobUsage {
            total: counts,
            in_launching_run: counts,
        })],
    );
    let inspection = |warning| ish_engine::approval_resume::ApprovalResumeInspection {
        snapshot: json!({"snapshot_id": "s"}),
        revision: 1,
        drift: [("k".to_string(), ("a".to_string(), "b".to_string()))].into(),
        warning,
        blocked: false,
    };
    c.written(
        "ish-engine::ApprovalResumeInspection",
        "approval.resume.inspect response",
        vec![json!(inspection(Some("w".into()))), json!(inspection(None))],
    );

    // ish-workflows.
    graph_checks(c);
    use ish_workflows::{DurableStepOutcome, DurableStepPreparation, WorkflowStepDecision};
    c.data::<DurableStepOutcome>(
        "ish-workflows::DurableStepOutcome",
        &["workflow.callback_step.finish response"],
    );
    c.written(
        "ish-workflows::DurableStepPreparation",
        "workflow.callback_step.prepare response",
        vec![
            json!(DurableStepPreparation::Replay {
                output: Some(json!(1)),
                snapshot_id: Some("s".into())
            }),
            json!(DurableStepPreparation::Replay {
                output: None,
                snapshot_id: None
            }),
            json!(DurableStepPreparation::PendingApproval {
                snapshot_id: "s".into()
            }),
            json!(DurableStepPreparation::Execute { input: json!({}) }),
        ],
    );
    c.written(
        "ish-workflows::WorkflowStepDecision",
        "workflow.step_decision response",
        vec![
            json!(WorkflowStepDecision::Replay {
                output: Some(json!(1))
            }),
            json!(WorkflowStepDecision::PendingApproval),
            json!(WorkflowStepDecision::Unresolved {
                status: "failed".into()
            }),
            json!(WorkflowStepDecision::Execute),
        ],
    );
    session_checks(c);
    checks
}

/// What the session operations take and answer.
fn session_checks(c: &mut Checks) {
    c.data::<events::AskedFile>(
        "ish-data-plane::AskedFile",
        &[
            "session.set_trust response asks files []",
            "session.info response trust [] asks files []",
            "session.trust response folders [] asks files []",
        ],
    );
    c.data::<events::AskedHook>(
        "ish-data-plane::AskedHook",
        &[
            "session.set_trust response asks hooks []",
            "session.info response trust [] asks hooks []",
            "session.trust response folders [] asks hooks []",
        ],
    );
    c.data::<events::AskedMcpServer>(
        "ish-data-plane::AskedMcpServer",
        &[
            "session.set_trust response asks mcp_servers []",
            "session.info response trust [] asks mcp_servers []",
            "session.trust response folders [] asks mcp_servers []",
        ],
    );
    c.data::<events::AskedSandbox>(
        "ish-data-plane::AskedSandbox",
        &[
            "session.set_trust response asks sandbox",
            "session.info response trust [] asks sandbox",
            "session.trust response folders [] asks sandbox",
        ],
    );
    c.data::<events::ChangedFile>(
        "ish-data-plane::ChangedFile",
        &["session.changes response files []"],
    );
    c.mapped::<events::ChangesRequest>(
        "ish-data-plane::ChangesRequest",
        "session.changes request",
        &[("", "handle")],
    );
    c.data::<events::ChangesSince>(
        "ish-data-plane::ChangesSince",
        &["session.changes response since"],
    );
    c.data::<events::Checkpoint>(
        "ish-data-plane::Checkpoint",
        &["session.checkpoints response checkpoints []"],
    );
    c.data::<events::CheckpointFilesCleared>(
        "ish-data-plane::CheckpointFilesCleared",
        &["session.clear_checkpoint_files response"],
    );
    c.data::<events::CheckpointPreview>(
        "ish-data-plane::CheckpointPreview",
        &["session.preview_checkpoint response"],
    );
    c.data_with::<events::CheckpointRestored>(
        "ish-data-plane::CheckpointRestored",
        &["session.restore_checkpoint response"],
        &[],
        &[(
            "conversation",
            json!({"turns": 1, "from_sequence": 1, "hidden": [[1, 1]], "prompt": prompt_parts()}),
        )],
    );
    c.data::<events::Checkpoints>(
        "ish-data-plane::Checkpoints",
        &["session.checkpoints response"],
    );
    c.data::<events::Compacted>("ish-data-plane::Compacted", &["session.compact response"]);
    c.mapped::<events::EnqueueRequest>(
        "ish-data-plane::EnqueueRequest",
        "session.enqueue request",
        &[("", "handle")],
    );
    c.data::<events::Enqueued>("ish-data-plane::Enqueued", &["session.enqueue response"]);
    c.data::<events::FolderTrust>(
        "ish-data-plane::FolderTrust",
        &[
            "session.set_trust response",
            "session.info response trust []",
            "session.trust response folders []",
        ],
    );
    c.data::<events::FoldersView>(
        "ish-data-plane::FoldersView",
        &[
            "session.add_folder response",
            "session.remove_folder response",
        ],
    );
    c.data::<events::HistoryPage>("ish-data-plane::HistoryPage", &["session.history response"]);
    c.mapped::<events::HistoryRequest>(
        "ish-data-plane::HistoryRequest",
        "session.history request",
        &[("", "handle")],
    );
    c.data::<events::IncompleteRestore>(
        "ish-data-plane::IncompleteRestore",
        &["session.checkpoints response checkpoints [] restore_incomplete"],
    );
    c.data::<events::JobOutput>(
        "ish-data-plane::JobOutput",
        &["session.job_output response"],
    );
    c.mapped::<events::JobOutputRequest>(
        "ish-data-plane::JobOutputRequest",
        "session.job_output request",
        &[("", "handle"), ("", "job_id")],
    );
    c.data::<events::LeftPath>(
        "ish-data-plane::LeftPath",
        &[
            "session.changes response not_recorded []",
            "session.restore_checkpoint response files left []",
            "session.restore_checkpoint response files failed []",
        ],
    );
    c.mapped::<events::ListRequest>(
        "ish-data-plane::ListRequest",
        "session.list request",
        &[("", "agent"), ("", "agent_host")],
    );
    c.data::<events::ListedSession>(
        "ish-data-plane::ListedSession",
        &["session.list response sessions []"],
    );
    c.data::<events::OptionsInForce>(
        "ish-data-plane::OptionsInForce",
        &["session.info response options"],
    );
    c.data::<events::PathReason>(
        "ish-data-plane::PathReason",
        &[
            "session.changes response not_recorded []",
            "session.restore_checkpoint response files left []",
            "session.restore_checkpoint response files failed []",
        ],
    );
    c.data::<events::PendingRequests>(
        "ish-data-plane::PendingRequests",
        &["session.info response pending"],
    );
    c.data::<events::PermissionDiff>(
        "ish-data-plane::PermissionDiff",
        &["session.info response pending permissions [] diff"],
    );
    c.data::<events::PermissionOption>(
        "ish-data-plane::PermissionOption",
        &["session.info response pending permissions [] options []"],
    );
    c.data::<events::PermissionRequested>(
        "ish-data-plane::PermissionRequested",
        &["session.info response pending permissions []"],
    );
    c.mapped::<events::PlanAnswer>(
        "ish-data-plane::PlanAnswer",
        "session.answer_plan request",
        &[("", "handle"), ("", "request_id")],
    );
    c.data::<events::PlanOption>(
        "ish-data-plane::PlanOption",
        &["session.info response pending plan options []"],
    );
    c.data::<events::PlanPresented>(
        "ish-data-plane::PlanPresented",
        &["session.info response pending plan"],
    );
    c.mapped::<events::PreviewRequest>(
        "ish-data-plane::PreviewRequest",
        "session.preview_checkpoint request",
        &[("", "checkpoint_id"), ("", "handle")],
    );
    c.data::<events::PreviewedConversation>(
        "ish-data-plane::PreviewedConversation",
        &["session.preview_checkpoint response conversation"],
    );
    c.data::<events::PreviewedFile>(
        "ish-data-plane::PreviewedFile",
        &["session.preview_checkpoint response files []"],
    );
    c.mapped::<events::QuestionAnswer>(
        "ish-data-plane::QuestionAnswer",
        "session.answer_question request",
        &[("", "handle"), ("", "request_id")],
    );
    c.data::<events::QuestionOption>(
        "ish-data-plane::QuestionOption",
        &["session.info response pending questions [] options []"],
    );
    c.data::<events::QuestionRequested>(
        "ish-data-plane::QuestionRequested",
        &["session.info response pending questions []"],
    );
    c.data::<events::QueueResumed>(
        "ish-data-plane::QueueResumed",
        &["session.resume_queue response"],
    );
    let waiting = json!({"message_id": "m", "position": 1, "delivery": "queue", "parts": prompt_parts(), "created_at": "c"});
    // what a session tells as a `PromptPart`, a kind at a time
    c.written(
        "ish-data-plane::ContentPart",
        "session.queue response messages [] parts []",
        serde_json::from_value::<Vec<events::ContentPart>>(prompt_parts())
            .unwrap()
            .iter()
            .map(|part| serde_json::to_value(part).unwrap())
            .collect(),
    );
    c.data_with::<events::QueueView>(
        "ish-data-plane::QueueView",
        &["session.queue response"],
        &[],
        &[("messages", json!([waiting]))],
    );
    c.mapped::<events::QueuedChange>(
        "ish-data-plane::QueuedChange",
        "session.update_queued request",
        &[("", "handle"), ("", "message_id")],
    );
    c.data_with::<events::QueuedMessage>(
        "ish-data-plane::QueuedMessage",
        &[
            "session.update_queued response",
            "session.queue response messages []",
        ],
        &[],
        &[("parts", prompt_parts())],
    );
    c.mapped::<events::RestoreRequest>(
        "ish-data-plane::RestoreRequest",
        "session.restore_checkpoint request",
        &[("", "checkpoint_id"), ("", "handle")],
    );
    c.data_with::<events::RestoredConversation>(
        "ish-data-plane::RestoredConversation",
        &["session.restore_checkpoint response conversation"],
        &[],
        &[("prompt", prompt_parts())],
    );
    c.data::<events::RestoredCounts>(
        "ish-data-plane::RestoredCounts",
        &["session.restore_checkpoint response files counts"],
    );
    c.data::<events::RestoredFiles>(
        "ish-data-plane::RestoredFiles",
        &["session.restore_checkpoint response files"],
    );
    c.data::<events::Rule>(
        "ish-data-plane::Rule",
        &[
            "session.rules response rules []",
            "session.info response pending permissions [] options [] rules []",
        ],
    );
    c.data::<events::SandboxState>(
        "ish-data-plane::SandboxState",
        &["session.info response sandbox"],
    );
    c.data::<events::SearchMatch>(
        "ish-data-plane::SearchMatch",
        &["session.search response results [] matches []"],
    );
    c.data::<events::SearchPage>("ish-data-plane::SearchPage", &["session.search response"]);
    c.mapped::<events::SearchRequest>(
        "ish-data-plane::SearchRequest",
        "session.search request",
        &[("", "agent"), ("", "agent_host")],
    );
    c.data::<events::SearchResult>(
        "ish-data-plane::SearchResult",
        &["session.search response results []"],
    );
    c.data::<events::SessionChanges>(
        "ish-data-plane::SessionChanges",
        &["session.changes response"],
    );
    c.data::<events::SessionDeleted>(
        "ish-data-plane::SessionDeleted",
        &["session.delete response"],
    );
    c.data::<events::SessionInfo>("ish-data-plane::SessionInfo", &["session.info response"]);
    c.data::<events::SessionPage>("ish-data-plane::SessionPage", &["session.list response"]);
    c.data::<events::SessionPlan>(
        "ish-data-plane::SessionPlan",
        &["session.info response plan"],
    );
    c.data::<events::SessionUsage>(
        "ish-data-plane::SessionUsage",
        &["session.info response usage"],
    );
    c.mapped::<events::SetTrust>(
        "ish-data-plane::SetTrust",
        "session.set_trust request",
        &[("", "handle")],
    );
    c.mapped::<events::SettingsChange>(
        "ish-data-plane::SettingsChange",
        "session.load request",
        &[
            ("", "agent"),
            ("", "agent_host"),
            ("", "cwd"),
            ("", "mcp_servers"),
            ("", "session_id"),
        ],
    );
    c.data::<events::Snippet>(
        "ish-data-plane::Snippet",
        &["session.search response results [] matches [] snippet"],
    );
    c.data::<events::TrustAsks>(
        "ish-data-plane::TrustAsks",
        &[
            "session.set_trust response asks",
            "session.info response trust [] asks",
            "session.trust response folders [] asks",
        ],
    );
    c.data::<events::UnconfinedAsk>(
        "ish-data-plane::UnconfinedAsk",
        &["session.info response pending permissions [] unconfined"],
    );
    c.data::<events::WorkspaceFolder>(
        "ish-data-plane::WorkspaceFolder",
        &[
            "session.info response folders []",
            "session.add_folder response folders []",
            "session.remove_folder response folders []",
        ],
    );
    c.variants::<events::PlanOptionId>(
        "ish-data-plane::PlanOptionId",
        &["session.info response pending plan options [] option_id"],
    );
    c.variants::<events::HookEvent>(
        "ish-data-plane::HookEvent",
        &[
            "session.set_trust response asks hooks [] event",
            "session.info response trust [] asks hooks [] event",
            "session.trust response folders [] asks hooks [] event",
        ],
    );
    c.variants::<events::Delivery>(
        "ish-data-plane::Delivery",
        &[
            "session.enqueue request delivery",
            "session.update_queued request delivery",
            "session.update_queued response delivery",
        ],
    );
    c.variants::<events::HoldReason>(
        "ish-data-plane::HoldReason",
        &["session.queue response reason"],
    );
    c.variants::<events::EnqueueState>(
        "ish-data-plane::EnqueueState",
        &["session.enqueue response state"],
    );
    c.variants::<events::QuestionOutcome>(
        "ish-data-plane::QuestionOutcome",
        &["session.answer_question response outcome"],
    );
    c.variants::<events::PlanDecision>(
        "ish-data-plane::PlanDecision",
        &["session.answer_plan request decision"],
    );
    c.variants::<events::PlanOutcome>(
        "ish-data-plane::PlanOutcome",
        &["session.answer_plan response outcome"],
    );
    c.variants::<events::PlanState>(
        "ish-data-plane::PlanState",
        &["session.info response plan state"],
    );
    c.variants::<events::PlanReason>(
        "ish-data-plane::PlanReason",
        &["session.info response plan reason"],
    );
    c.variants::<events::RuleEffect>(
        "ish-data-plane::RuleEffect",
        &[
            "session.rules response rules [] effect",
            "session.info response pending permissions [] options [] rules [] effect",
        ],
    );
    c.variants::<events::RuleScope>(
        "ish-data-plane::RuleScope",
        &[
            "session.rules response rules [] scope",
            "session.info response pending permissions [] options [] rules [] scope",
        ],
    );
    c.variants::<events::RuleKind>(
        "ish-data-plane::RuleKind",
        &[
            "session.rules response rules [] kind",
            "session.info response pending permissions [] options [] rules [] kind",
        ],
    );
    c.variants::<events::TrustState>(
        "ish-data-plane::TrustState",
        &[
            "session.set_trust response state",
            "session.info response trust [] state",
            "session.trust response folders [] state",
        ],
    );
    c.variants::<events::TrustDecision>(
        "ish-data-plane::TrustDecision",
        &["session.set_trust request decision"],
    );
    c.variants::<events::McpTransportKind>(
        "ish-data-plane::McpTransportKind",
        &[
            "session.load request mcp_servers [] transport",
            "session.start request options mcp_servers [] transport",
            "session.set_trust response asks mcp_servers [] transport",
        ],
    );
    c.variants::<events::FolderPresence>(
        "ish-data-plane::FolderPresence",
        &[
            "session.info response folders [] state",
            "session.add_folder response folders [] state",
            "session.remove_folder response folders [] state",
        ],
    );
    c.variants::<events::ForkedFiles>(
        "ish-data-plane::ForkedFiles",
        &["session.fork response files"],
    );
    c.variants::<events::SandboxMode>(
        "ish-data-plane::SandboxMode",
        &[
            "session.load request sandbox",
            "session.info response sandbox mode",
            "session.start request options sandbox",
        ],
    );
    c.variants::<events::FilesConfinement>(
        "ish-data-plane::FilesConfinement",
        &["session.info response sandbox files"],
    );
    c.variants::<events::NetworkConfinement>(
        "ish-data-plane::NetworkConfinement",
        &["session.info response sandbox network"],
    );
    c.variants::<events::ConfinementBackend>(
        "ish-data-plane::ConfinementBackend",
        &["session.info response sandbox backend"],
    );
    c.variants::<events::SandboxReason>(
        "ish-data-plane::SandboxReason",
        &["session.info response sandbox reason"],
    );
    c.variants::<events::SandboxLimit>(
        "ish-data-plane::SandboxLimit",
        &["session.info response sandbox limits []"],
    );
    c.variants::<events::CheckpointSource>(
        "ish-data-plane::CheckpointSource",
        &["session.checkpoints response checkpoints [] source"],
    );
    c.variants::<events::RecordedFiles>(
        "ish-data-plane::RecordedFiles",
        &[
            "session.checkpoints response files",
            "session.checkpoints response checkpoints [] files",
        ],
    );
    c.variants::<events::RestoreScope>(
        "ish-data-plane::RestoreScope",
        &[
            "session.preview_checkpoint request restore",
            "session.restore_checkpoint request restore",
            "session.preview_checkpoint response restore",
        ],
    );
    c.variants::<events::RecordReason>(
        "ish-data-plane::RecordReason",
        &[
            "session.checkpoints response reason",
            "session.changes response not_recorded [] reason",
            "session.checkpoints response checkpoints [] reason",
        ],
    );
    c.variants::<events::LeftReason>(
        "ish-data-plane::LeftReason",
        &["session.restore_checkpoint response files left [] reason"],
    );
    c.variants::<events::RestoreAction>(
        "ish-data-plane::RestoreAction",
        &["session.preview_checkpoint response files [] action"],
    );
    c.variants::<events::RestoreReadiness>(
        "ish-data-plane::RestoreReadiness",
        &["session.preview_checkpoint response files [] state"],
    );
    c.variants::<events::ChangeStatus>(
        "ish-data-plane::ChangeStatus",
        &["session.changes response files [] status"],
    );
    c.variants::<events::Attribution>(
        "ish-data-plane::Attribution",
        &["session.changes response files [] attribution"],
    );
    c.variants::<events::DiffOmitted>(
        "ish-data-plane::DiffOmitted",
        &[
            "session.changes response files [] diff_omitted",
            "session.info response pending permissions [] diff_omitted",
        ],
    );
    c.variants::<events::TitleSource>(
        "ish-data-plane::TitleSource",
        &["session.info response title_source"],
    );
    c.variants::<events::CommandRules>(
        "ish-data-plane::CommandRules",
        &["session.info response command_rules"],
    );
    c.variants::<events::MatchKind>(
        "ish-data-plane::MatchKind",
        &["session.search response results [] matches [] kind"],
    );
    c.variants::<events::CompactStatus>(
        "ish-data-plane::CompactStatus",
        &["session.compact response status"],
    );
    c.variants::<events::JobState>(
        "ish-data-plane::JobState",
        &[
            "session.job_output response state",
            "session.jobs response jobs [] state",
            "agent.run response background_jobs [] state",
        ],
    );
}

fn graph_checks(c: &mut Checks) {
    use ish_workflows::{
        Condition, ConditionOp, ConditionalBranch, ConditionalEdges, GraphNode, GraphNodeKind,
        StateReducer, WorkflowGraph,
    };
    let graph = "workflow.graph.build response ";
    c.data::<GraphNode>("ish-workflows::GraphNode", &[&format!("{graph}$GraphNode")]);
    c.data::<ConditionalBranch>(
        "ish-workflows::ConditionalBranch",
        &[&format!("{graph}$ConditionalBranch")],
    );
    c.data::<ConditionalEdges>(
        "ish-workflows::ConditionalEdges",
        &[
            &format!("{graph}$ConditionalEdges"),
            "workflow.graph.add_conditional request $ConditionalEdges",
        ],
    );
    c.data::<WorkflowGraph>("ish-workflows::WorkflowGraph", &[&format!("{graph}graph")]);
    c.variants::<GraphNodeKind>(
        "ish-workflows::GraphNodeKind",
        &[
            &format!("{graph}$GraphNode kind"),
            "workflow.graph.add_node request kind",
        ],
    );
    c.variants::<StateReducer>(
        "ish-workflows::StateReducer",
        &[
            &format!("{graph}$StateReducer"),
            "workflow.graph.set_reducer request reducer",
        ],
    );
    // The two operator lists of the schema (with and without a literal) are the operators Rust has.
    let mut listed = BTreeSet::new();
    for definition in ["ConditionCompare", "ConditionUnary"] {
        let (schema, _) = c.schema(&format!("{graph}${definition} op")).unwrap();
        for name in schema["enum"].as_array().unwrap() {
            assert!(listed.insert(name.as_str().unwrap().to_string()));
        }
    }
    assert_eq!(members_of::<ConditionOp>(), listed);
    c.done.insert("ish-workflows::ConditionOp".into());
    // Rust only reads a condition: every form of the schema.
    let compared = json!({"op": "eq", "path": "a.b", "value": 1});
    let unary = json!({"op": "exists", "path": "a"});
    for value in [
        json!({"all": [compared, unary]}),
        json!({"any": [compared]}),
        json!({"not": unary}),
        compared.clone(),
        unary.clone(),
    ] {
        c.compare("Condition", &value, &format!("{graph}$Condition"), false);
        let read = serde_json::from_value::<Condition>(value.clone());
        assert!(read.is_ok(), "{value}: {read:?}");
    }
    c.done.insert("ish-workflows::Condition".into());
}

/// The serialised types that no schema publishes as such, each with why. Everything else is checked above.
const NOT_PUBLISHED: &[(&str, &str)] = &[
    // Read only, never written: whether a record a host reported has what its type requires.
    (
        "ish-core::PausedCall",
        "the members an approval pause's `action` must have; the record itself is handed on",
    ),
    (
        "ish-core::PausedStep",
        "the members an entry of a pause's `approvals` must have; the entry itself is handed on",
    ),
    // Files and rows Rust writes for itself.
    ("ish-caps::PersistedCall", "a job file of the supervisor"),
    ("ish-engine::JobRecord", "a row of the session store"),
    ("ish-engine::SessionState", "a row of the session store"),
    ("ish-engine::ClientSet", "part of SessionState"),
    (
        "ish-engine::RunnerCheckpointStateV1",
        "the state of a stored checkpoint",
    ),
    ("ish-storage::RunnerCheckpointRecord", "a row of the store"),
    (
        "ish-storage::RunnerCheckpointStatus",
        "part of RunnerCheckpointRecord",
    ),
    (
        "ish-storage::RunnerSessionMessage",
        "a row of the store; persistence.session.get_messages writes its own object",
    ),
    // Rust alone calls these; no operation takes or answers them.
    (
        "ish-caps::SandboxExecutionRequest",
        "the Rust request of the process sandbox",
    ),
    (
        "ish-caps::WasmExecutionRequest",
        "WasmExecutionAbiRequest is the published request",
    ),
    (
        "ish-caps::ProcessLimits",
        "sandbox.process.execute lists its members beside its own",
    ),
    (
        "ish-caps::SandboxCapabilities",
        "what a backend of the process sandbox can do",
    ),
    ("ish-context::ContextArchive", "part of ContextCompaction"),
    (
        "ish-context::ContextCompaction",
        "the Rust answer of a context compaction",
    ),
    (
        "ish-context::SectionHeader",
        "the Rust answer of a section listing",
    ),
    (
        "ish-data-plane::CanonicalToolId",
        "a name inside the data policy",
    ),
    (
        "ish-data-plane::ArgumentPath",
        "a name inside the data policy",
    ),
    (
        "ish-data-plane::Principal",
        "a name inside the secret masker",
    ),
    (
        "ish-data-plane::SecretRef",
        "a name inside the secret masker",
    ),
    (
        "ish-data-plane::SecretMetadata",
        "kept inside the secret masker",
    ),
    (
        "ish-data-plane::SecretValue",
        "kept inside the secret masker",
    ),
    (
        "ish-data-plane::SecurityPolicyError",
        "a Rust error; its details are checked by code",
    ),
    (
        "ish-engine::SessionSummary",
        "an entry of ACP session/list and GET /sessions",
    ),
    (
        "ish-storage::SideEffectPreparation",
        "persistence.side_effect.prepare writes its own object",
    ),
    (
        "ish-workflows::WorkflowRunOutcome",
        "the C entry point of a graph run writes its own object",
    ),
    ("ish-workflows::WorkflowSequenceStep", "a step inside Rust"),
    (
        "ish-workflows::WorkflowSequenceOutcome",
        "the C entry point of a sequence writes its own object",
    ),
    // Published as a free object.
    (
        "ish-caps::SandboxProfile",
        "the `profile` object of sandbox.assess",
    ),
    ("ish-caps::SandboxNetworkPolicy", "part of SandboxProfile"),
    ("ish-caps::SandboxLimits", "part of SandboxProfile"),
    ("ish-caps::SandboxIsolationLevel", "part of SandboxProfile"),
    (
        "ish-data-plane::ResumeAction",
        "an entry of `actions` of agent.resume.plan",
    ),
    // The body of a served address, not of an operation.
    (
        "ish-data-plane::ToolKind",
        "the kind of a tool call's event and of its ACP update",
    ),
    (
        "ish-data-plane::UiError",
        "the error of a session; details.rs checks its details",
    ),
    ("ish-data-plane::UiErrorCode", "details.rs checks each code"),
    ("ish-server::AuditEntry", "the Control Plane's HTTP API"),
    (
        "ish-server::BlackboardEntry",
        "the Control Plane's HTTP API",
    ),
    (
        "ish-server::SkillRegistryEntry",
        "the Control Plane's HTTP API",
    ),
    ("ish-server::UserRole", "the Control Plane's HTTP API"),
    // Of a session, and in no schema.
    (
        "ish-data-plane::CallConfinement",
        "part of the data of a session's tool_start event",
    ),
    (
        "ish-data-plane::CheckpointCreated",
        "the data of a session's event",
    ),
    (
        "ish-data-plane::CheckpointsChanged",
        "the data of a session's event",
    ),
    (
        "ish-data-plane::CompactionEnded",
        "the data of a session's event",
    ),
    (
        "ish-data-plane::CompactionStarted",
        "the data of a session's event",
    ),
    (
        "ish-data-plane::FileChange",
        "the data of a session's event",
    ),
    (
        "ish-data-plane::FilesChanged",
        "the data of a session's event",
    ),
    (
        "ish-data-plane::FoldersChanged",
        "the data of a session's event",
    ),
    (
        "ish-data-plane::Forked",
        "session.fork answers it with the handle of the opened copy",
    ),
    ("ish-data-plane::HookRun", "the data of a session's event"),
    (
        "ish-data-plane::ModeChanged",
        "the data of a session's event",
    ),
    (
        "ish-data-plane::PermissionAsk",
        "the data of a session's event",
    ),
    (
        "ish-data-plane::PermissionResolved",
        "the data of a session's event",
    ),
    (
        "ish-data-plane::PlanResolved",
        "the data of a session's event",
    ),
    (
        "ish-data-plane::QuestionResolved",
        "the data of a session's event",
    ),
    (
        "ish-data-plane::QueueChanged",
        "the data of a session's event",
    ),
    (
        "ish-data-plane::RulesChanged",
        "the data of a session's event",
    ),
    (
        "ish-data-plane::SessionForked",
        "the data of a session's event",
    ),
    (
        "ish-data-plane::SessionInfoChanged",
        "the data of a session's event",
    ),
    (
        "ish-data-plane::SessionMeter",
        "the data of a session's event",
    ),
    (
        "ish-data-plane::SessionSettings",
        "the options in force; session.info answers them as OptionsInForce",
    ),
    (
        "ish-data-plane::ToolConfinement",
        "the data of a session's event",
    ),
    (
        "ish-data-plane::ToolOutput",
        "the output in a session's tool_update event",
    ),
    (
        "ish-data-plane::ToolStartExtras",
        "the data of a session's event",
    ),
    ("ish-data-plane::TurnStart", "the data of a session's event"),
    (
        "ish-data-plane::TurnSource",
        "a word in the data of a session's event",
    ),
    (
        "ish-data-plane::QueueChange",
        "a word in the data of a session's event",
    ),
    (
        "ish-data-plane::DeliveredAs",
        "a word in the data of a session's event",
    ),
    (
        "ish-data-plane::QueueReason",
        "a word in the data of a session's event",
    ),
    (
        "ish-data-plane::ModeReason",
        "a word in the data of a session's event",
    ),
    (
        "ish-data-plane::PermissionOutcome",
        "a word in the data of a session's event",
    ),
    (
        "ish-data-plane::RefusedBy",
        "a word in the data of a session's event",
    ),
    (
        "ish-data-plane::RuleChange",
        "a word in the data of a session's event",
    ),
    (
        "ish-data-plane::HookSource",
        "a word in the data of a session's event",
    ),
    (
        "ish-data-plane::HookState",
        "a word in the data of a session's event",
    ),
    (
        "ish-data-plane::HookOutcome",
        "a word in the data of a session's event",
    ),
    (
        "ish-data-plane::CompactionTrigger",
        "a word in the data of a session's event",
    ),
    (
        "ish-data-plane::ItemKind",
        "the `kind` in the details of item_not_found",
    ),
    (
        "ish-caps::ConfinementStatus",
        "what a confinement found; a session tells it as SandboxState",
    ),
    (
        "ish-caps::FolderIdentity",
        "how a session's folder is known again; stored",
    ),
    (
        "ish-caps::Limit",
        "what a confinement found; a session tells it as SandboxState",
    ),
    (
        "ish-engine::Action",
        "part of a session's stored record of changes",
    ),
    (
        "ish-engine::Answer",
        "a waiting request inside Rust and in the store",
    ),
    ("ish-engine::Arguments", "part of a session's stored state"),
    (
        "ish-engine::Ask",
        "a waiting request inside Rust and in the store",
    ),
    (
        "ish-engine::Certainty",
        "part of a session's stored record of changes",
    ),
    (
        "ish-engine::ChangeDetail",
        "part of a session's stored record of changes",
    ),
    (
        "ish-engine::ChangedFile",
        "part of a session's stored record of changes",
    ),
    (
        "ish-engine::CheckpointFiles",
        "part of a session's stored state",
    ),
    (
        "ish-engine::CheckpointKind",
        "part of a session's stored record of changes",
    ),
    (
        "ish-engine::CommandDetail",
        "part of a session's stored record of changes",
    ),
    (
        "ish-engine::ContentHash",
        "a settings file as Rust reads it; session.trust answers FolderTrust",
    ),
    (
        "ish-engine::ContentId",
        "part of a session's stored record of changes",
    ),
    ("ish-engine::ContextUse", "part of a session's stored state"),
    ("ish-engine::Cost", "part of a session's stored state"),
    (
        "ish-engine::Decision",
        "part of a session's stored record of changes",
    ),
    (
        "ish-engine::Effect",
        "a permission rule inside Rust; a session tells it as Rule",
    ),
    ("ish-engine::Entry", "an entry of a stored count"),
    (
        "ish-engine::FileStatus",
        "part of a session's stored record of changes",
    ),
    (
        "ish-engine::FilesMark",
        "part of a session's stored record of changes",
    ),
    ("ish-engine::ForkedFrom", "part of a session's stored state"),
    ("ish-engine::GivenAnswer", "a stored answer"),
    ("ish-engine::GivenChoice", "a stored answer"),
    ("ish-engine::GivenDecision", "a stored answer"),
    (
        "ish-engine::HookOrigin",
        "a hook inside Rust; a session tells it as HookRun",
    ),
    (
        "ish-engine::HookPhase",
        "a hook inside Rust; a session tells it as HookRun",
    ),
    (
        "ish-engine::HookReport",
        "a hook inside Rust; a session tells it as HookRun",
    ),
    (
        "ish-engine::HookResult",
        "a hook inside Rust; a session tells it as HookRun",
    ),
    (
        "ish-engine::HookStatus",
        "a hook inside Rust; a session tells it as HookRun",
    ),
    (
        "ish-engine::Notice",
        "part of a session's stored record of changes",
    ),
    (
        "ish-engine::NoticeCode",
        "part of a session's stored record of changes",
    ),
    (
        "ish-engine::OptionArgument",
        "part of a session's stored state",
    ),
    (
        "ish-engine::Outcome",
        "part of a session's stored record of changes",
    ),
    (
        "ish-engine::PauseRequest",
        "a waiting request inside Rust and in the store",
    ),
    (
        "ish-engine::Plan",
        "part of a session's stored record of changes",
    ),
    (
        "ish-engine::PlanAsk",
        "a waiting request inside Rust and in the store",
    ),
    (
        "ish-engine::PlanDecision",
        "a waiting request inside Rust and in the store",
    ),
    (
        "ish-engine::PlannedFile",
        "part of a session's stored record of changes",
    ),
    ("ish-engine::PromptMark", "part of a session's stored state"),
    (
        "ish-engine::Question",
        "a waiting request inside Rust and in the store",
    ),
    (
        "ish-engine::QuestionOption",
        "a waiting request inside Rust and in the store",
    ),
    (
        "ish-engine::QueuedMessage",
        "part of a session's stored state",
    ),
    (
        "ish-engine::Report",
        "part of a session's stored record of changes",
    ),
    (
        "ish-engine::RestoreMark",
        "part of a session's stored record of changes",
    ),
    (
        "ish-engine::RestoredFile",
        "part of a session's stored record of changes",
    ),
    (
        "ish-engine::Sandbox",
        "a settings file as Rust reads it; session.trust answers FolderTrust",
    ),
    (
        "ish-engine::Scope",
        "a permission rule inside Rust; a session tells it as Rule",
    ),
    (
        "ish-engine::Seen",
        "part of a session's stored record of changes",
    ),
    (
        "ish-engine::SessionChanges",
        "part of a session's stored record of changes",
    ),
    (
        "ish-engine::Settled",
        "a waiting request inside Rust and in the store",
    ),
    (
        "ish-engine::Source",
        "part of a session's stored record of changes",
    ),
    (
        "ish-engine::StartMode",
        "a waiting request inside Rust and in the store",
    ),
    (
        "ish-engine::State",
        "part of a session's stored record of changes",
    ),
    // Checked by another test.
    (
        "ish-core::AgentDefinition",
        "agent_definition.rs: the_structs_and_the_published_schema_name_the_same_members",
    ),
    (
        "ish-core::AgentRunRequest",
        "agent_definition.rs: the_structs_and_the_published_schema_name_the_same_members",
    ),
    (
        "ish-core::AguiEvent",
        "private to ish-core; the definitions test below calls agui.event.validate",
    ),
    (
        "ish-core::ObserverSpec",
        "private to ish-core; the definitions test below runs with one",
    ),
    ("ish-core::ObserverKind", "part of ObserverSpec"),
    (
        "ish-data-plane::AgentResult",
        "agent_result_matches_the_agent_run_response_schema",
    ),
    (
        "ish-data-plane::MessagePart",
        "chat_message_and_parts_match_their_schema",
    ),
    ("ish-data-plane::ReceivedMessage", "how ChatMessage is read"),
    (
        "ish-data-plane::JobInfo",
        "a job of a session's event; session.jobs answers it",
    ),
    (
        "ish-engine::DelegationRefusal",
        "details.rs: subagent.guard.check",
    ),
    (
        "ish-engine::PlanStep",
        "plan.steps renames two members: the definitions test below",
    ),
    (
        "ish-engine::Why",
        "part of a session's stored record of changes",
    ),
    (
        "ish-models::BilledTokens",
        "details.rs: the_bill_of_a_failed_decision",
    ),
    (
        "ish-models::ReasoningPart",
        "the wire's copy of MessagePart::Reasoning",
    ),
];

/// Fails for a serialised type that is neither checked nor listed in [`NOT_PUBLISHED`], so a new one cannot go unseen.
#[test]
fn every_serialised_rust_type_matches_its_schema_or_is_listed_as_internal() {
    let checks = run_checks();
    let mut found = checks.errors;
    let internal: BTreeMap<&str, &str> = NOT_PUBLISHED.iter().copied().collect();
    assert_eq!(
        internal.len(),
        NOT_PUBLISHED.len(),
        "a type is listed twice"
    );
    let types = sources::serialised_types();
    for name in &types {
        match (checks.done.contains(name), internal.get(name.as_str())) {
            (false, None) => found.push(format!("check {name} against its schema")),
            (true, Some(_)) => found.push(format!("{name} is checked, so it is not internal")),
            _ => {}
        }
    }
    for name in checks
        .done
        .iter()
        .map(String::as_str)
        .chain(internal.keys().copied())
    {
        if !types.contains(name) {
            found.push(format!("no serialised type {name} any more"));
        }
    }
    assert!(
        found.is_empty(),
        "{} mismatches:\n{}",
        found.len(),
        found.join("\n")
    );
}

/// How each named type of the schemas is held to Rust: a definition of an operation's `$defs`, or a value type.
enum Held {
    /// A struct or enum of `run_checks`, or a value one of the tests of this suite writes.
    Checked,
    /// Rust reads the object member by member: every property is a name some source reads.
    Read,
    /// The host's options of an operation: every property is one of the operation's request.
    OptionsOf(&'static str),
}

const DEFINITIONS: &[(&str, Held)] = &[
    ("Condition", Held::Checked),
    ("ConditionAll", Held::Checked),
    ("ConditionAny", Held::Checked),
    ("ConditionNot", Held::Checked),
    ("ConditionCompare", Held::Checked),
    ("ConditionUnary", Held::Checked),
    ("ConditionalBranch", Held::Checked),
    ("ConditionalEdges", Held::Checked),
    ("GraphNode", Held::Checked),
    ("StateReducer", Held::Checked),
    ("WorkflowGraph", Held::Checked),
    ("ContentPart", Held::Checked),
    ("PromptPart", Held::Checked),
    ("TextPart", Held::Checked),
    ("ImagePart", Held::Checked),
    ("ReasoningPart", Held::Checked),
    ("HostModelRequest", Held::Checked),
    ("ModelResponse", Held::Checked),
    ("LifecycleContext", Held::Checked),
    ("LifecycleRequest", Held::Read),
    ("LifecycleObserver", Held::Read),
    ("ModelConfig", Held::Read),
    ("SandboxCommand", Held::Read),
    ("SandboxCommandResult", Held::Read),
    ("SandboxDownload", Held::Read),
    ("SandboxSession", Held::Read),
    ("SandboxUpload", Held::Read),
    ("ToolDescriptor", Held::Read),
    ("OperationToolDescriptor", Held::Read),
    ("annotation", Held::Read),
    ("session_http_server_options", Held::Read),
    ("Skill", Held::Read),
    ("DurableStepOptions", Held::OptionsOf("workflow.run_step")),
    ("HostDurableStepOptions", Held::Read),
    ("PersistentStateOptions", Held::OptionsOf("context.create")),
];

fn property_names(schema: &Value, names: &mut BTreeSet<String>) {
    if let Some(properties) = schema["properties"].as_object() {
        names.extend(properties.keys().cloned());
    }
    for branch in schema["anyOf"].as_array().into_iter().flatten() {
        property_names(branch, names);
    }
}

/// Fails for a named schema type nobody lists above, and for a member of one that no Rust source reads.
#[test]
fn every_named_schema_type_is_held_to_rust() {
    let operations = load("operation-schemas.json");
    let values = load("value-types.json");
    let mut named: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for entry in operations["operations"].as_object().unwrap().values() {
        for side in ["request_schema", "response_schema"] {
            for (name, definition) in entry[side]["$defs"].as_object().into_iter().flatten() {
                named
                    .entry(name.clone())
                    .or_default()
                    .push(definition.clone());
            }
        }
    }
    for (name, definition) in values["structs"].as_object().unwrap() {
        named
            .entry(name.clone())
            .or_default()
            .push(definition.clone());
        for (name, definition) in definition["$defs"].as_object().into_iter().flatten() {
            named
                .entry(name.clone())
                .or_default()
                .push(definition.clone());
        }
    }
    let listed: BTreeMap<&str, &Held> = DEFINITIONS
        .iter()
        .map(|(name, held)| (*name, held))
        .collect();
    let mut found = Vec::new();
    for name in listed.keys().filter(|name| !named.contains_key(**name)) {
        found.push(format!("no schema defines {name} any more"));
    }
    let sources: Vec<String> = sources::runtime_sources()
        .into_iter()
        .map(|(_, _, text)| text)
        .collect();
    let reads = |member: &str| {
        let literal = format!("\"{member}\"");
        let field = format!("{member}:");
        sources
            .iter()
            .any(|text| text.contains(&literal) || text.contains(&field))
    };
    for (name, definitions) in &named {
        let mut members = BTreeSet::new();
        for definition in definitions {
            property_names(definition, &mut members);
        }
        match listed.get(name.as_str()) {
            None => found.push(format!("say in DEFINITIONS how {name} is held to Rust")),
            // One operation's copy is checked, so the copies are the same.
            Some(Held::Checked) => {
                if definitions.iter().any(|other| other != &definitions[0]) {
                    found.push(format!("the operations define {name} differently"));
                }
            }
            Some(Held::Read) => {
                for member in members.iter().filter(|member| !reads(member)) {
                    found.push(format!("no Rust source reads {name}.{member}"));
                }
            }
            Some(Held::OptionsOf(operation)) => {
                let request = &operations["operations"][*operation]["request_schema"];
                for member in &members {
                    if !request["properties"][member].is_object() {
                        found.push(format!("{operation} takes no {name}.{member}"));
                    }
                }
            }
        }
    }
    assert!(found.is_empty(), "{}", found.join("\n"));
}

/// The private structs of ish-core and the renamed plan step, through the operations that answer them.
#[test]
fn the_types_only_an_operation_shows_match_their_schema() {
    let checks = Checks::new();
    let mut found = Vec::new();
    let mut answers = |operation: &str, payload: Value| {
        let answer: Value =
            serde_json::from_str(&ish_invoke_json(operation, &payload.to_string())).unwrap();
        assert_eq!(answer["ok"], true, "{operation} {payload}: {answer}");
        let root = &checks.operations["operations"][operation]["response_schema"];
        compare(&answer["data"], root, root, operation, false, &mut found);
        answer["data"].clone()
    };
    answers(
        "agui.event.validate",
        json!({"event_type": "status", "data": {"a": 1}, "timestamp": 1.5}),
    );
    let plan = answers("plan.create", json!({}))["handle"].clone();
    let steps = json!([{"id": "1", "title": "look", "status": "pending", "notes": "n"}]);
    answers("plan.update", json!({"handle": plan, "steps": steps}));
    let written = answers("plan.steps", json!({"handle": plan}));
    assert_eq!(written["steps"], steps);
    let metrics = answers("metrics.create", json!({}))["handle"].clone();
    let observer = answers("metrics.observer", json!({"handle": metrics}));
    assert!(observer["observer"]["kind"].is_string(), "{observer}");
    assert!(found.is_empty(), "{}", found.join("\n"));
}
