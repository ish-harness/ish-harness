//! Small JSON Schema 2020-12 subset used by the language-neutral ABI.
//!
//! The ABI schema catalog deliberately uses only the keywords implemented
//! here. Bindings can ask Rust to validate a request without carrying a second
//! validator or adding schema parsing work to normal operation calls.

use regex::Regex;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, OnceLock};

const REGEX_CACHE_MAX_ENTRIES: usize = 16;
const REGEX_CACHE_MAX_PATTERN_BYTES: usize = 4 * 1024;

#[derive(Default)]
struct RegexCache {
    entries: HashMap<String, Result<Arc<Regex>, String>>,
    lru: VecDeque<String>,
}

impl RegexCache {
    fn get(&mut self, pattern: &str) -> Option<Result<Arc<Regex>, String>> {
        let result = self.entries.get(pattern)?.clone();
        self.touch(pattern);
        Some(result)
    }

    fn insert(
        &mut self,
        pattern: String,
        result: Result<Arc<Regex>, String>,
    ) -> Result<Arc<Regex>, String> {
        if let Some(existing) = self.entries.get(&pattern).cloned() {
            self.touch(&pattern);
            // Another thread may have compiled this pattern while we were
            // compiling outside the lock. Both outcomes are deterministic.
            return existing;
        }
        self.lru.retain(|cached| cached != &pattern);
        self.lru.push_back(pattern.clone());
        self.entries.insert(pattern, result.clone());
        while self.entries.len() > REGEX_CACHE_MAX_ENTRIES {
            let Some(oldest) = self.lru.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
        result
    }

    fn touch(&mut self, pattern: &str) {
        self.lru.retain(|cached| cached != pattern);
        self.lru.push_back(pattern.to_string());
    }
}

fn regex_cache() -> &'static parking_lot::Mutex<RegexCache> {
    static CACHE: OnceLock<parking_lot::Mutex<RegexCache>> = OnceLock::new();
    CACHE.get_or_init(|| parking_lot::Mutex::new(RegexCache::default()))
}

/// Compile a schema regex once for repeated validation. Both successful and
/// failed compilations are cached; the fixed-size LRU and input-length bound
/// prevent schemas from growing process memory without limit. Large patterns
/// are compiled normally but bypass the cache, preserving Regex::new's
/// existing acceptance and error behavior.
fn cached_regex(pattern: &str) -> Result<Arc<Regex>, String> {
    if pattern.len() <= REGEX_CACHE_MAX_PATTERN_BYTES {
        if let Some(result) = regex_cache().lock().get(pattern) {
            return result;
        }
    }

    let compiled = Regex::new(pattern)
        .map(Arc::new)
        .map_err(|error| error.to_string());
    if pattern.len() <= REGEX_CACHE_MAX_PATTERN_BYTES {
        return regex_cache().lock().insert(pattern.to_string(), compiled);
    }
    compiled
}

const SUPPORTED_KEYWORDS: &[&str] = &[
    "$schema",
    "title",
    "description",
    "type",
    "enum",
    "const",
    "properties",
    "required",
    "items",
    "maxItems",
    "additionalProperties",
    "minLength",
    "maxLength",
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "pattern",
    "default",
];

/// Validate a JSON value against the schema subset used in the embedded ABI catalog.
/// Returns all discovered validation errors, in deterministic traversal order.
pub fn validate_json(instance: &Value, schema: &Value) -> Vec<String> {
    validate_at(instance, schema, &Ctx::basic(schema))
}

/// Like [`validate_json`] for schemas published in the ABI catalog, which may also use
/// `$defs`, local `$ref`, `oneOf`, `anyOf`, `minItems` and the `contentEncoding: "base64"` annotation
/// (a string carrying standard-alphabet base64 bytes; SDK generators derive byte overloads from it, validation
/// ignores it) and the `x-ish-string-shorthand: <member>` annotation of a value type (a bare string is the value naming
/// only that member, which the operation resolves; a property taking either says so with `anyOf`, and SDK generators
/// derive the string-taking forms from it; validation ignores it) and the `x-ish-name: <Type>` annotation of an operation payload (the name SDK
/// generators give the payload type; validation ignores it) and the `x-ish-type: json` annotation of a member whose SDK type is the
/// untyped JSON value although validation still requires its schema type (the arguments of a tool call are an object to Rust and one
/// type, plain JSON, in every SDK; validation ignores the annotation) and its three siblings: `x-ish-type: <Type>` (an object SDKs
/// type as that published type), `x-ish-type: json_object` (a JSON object
/// in every SDK, for the arguments of a tool call) and `x-ish-type: bytes` (a string of standard base64 that every SDK types as its
/// byte type; it needs `type: string` and `contentEncoding: base64`, and an instance must decode) and the `x-ish-handle: <kind>`
/// annotation (the string member holds a handle of that kind; SDK generators type it as the object), `x-ish-host: true` (a member the
/// host keeps and never sends) and `x-ish-per-run: true` (a member of one run, not of the agent definition) and `x-ish-empty-is-a-value: true` (an
/// empty list is a value that differs from an absent member, so every SDK keeps the two apart) and `x-ish-empty-is-refused: <what leaving it
/// out does>` (Rust refuses the empty value and leaving the member out permits nothing it would not, so SDKs may leave it out) and `x-ish-secret: true` (the member
/// holds or may hold a credential: the debug text of every SDK shows its names and never its values) and `x-ish-secret-extra: true`
/// (on an open object: the members SDKs keep in `extra` are shown the same way) and `x-ish-sent-by-sdk: true` (a
/// fact of the call the SDK writes into the request, `close_function`: no SDK type has the member) and `x-ish-judged-by-reader: true`
/// (the walk of a request leaves the
/// required string to its reader: Rust hands it back and takes it as given, or the reader refuses it in its own words) and `x-ish-free-form:
/// <why>` (the names of this object are not fixed, so the check of names in answers stops there); validation ignores the
/// last ten. Host-supplied schemas (MCP tools,
/// evaluations) keep using [`validate_json`], where those keywords stay unsupported and fail closed.
pub fn validate_catalog_json(instance: &Value, schema: &Value) -> Vec<String> {
    validate_at(instance, schema, &Ctx::catalog(schema))
}

/// Schema-validity check for the extended catalog dialect (see [`validate_catalog_json`]).
pub fn validate_catalog_schema(schema: &Value) -> Vec<String> {
    let mut errors = Vec::new();
    validate_schema_at(schema, &Ctx::catalog(schema), "$", &mut errors);
    errors
}

/// Root document (for `$ref` lookup) and dialect of one validation run.
struct Ctx<'a> {
    root: &'a Value,
    extended: bool,
}

/// The most `$ref` followed one inside another, so that a definition that names itself in the same place
/// ends. It takes every value the request parser does: that is at most 127 levels deep, and a chain of `not`
/// conditions, which follows the most, takes two definitions a level (the condition, then its `not` form).
/// It is also the most followed in all for each value of the instance: a definition that branches into
/// itself twice would double the work at every step.
const MAX_REFERENCE_DEPTH: usize = 256;

/// How many values `instance` holds, itself included.
fn values_in(instance: &Value) -> usize {
    let mut left = vec![instance];
    let mut count = 0;
    while let Some(value) = left.pop() {
        count += 1;
        match value {
            Value::Array(items) => left.extend(items),
            Value::Object(members) => left.extend(members.values()),
            _ => {}
        }
    }
    count
}

impl<'a> Ctx<'a> {
    fn basic(root: &'a Value) -> Self {
        Self {
            root,
            extended: false,
        }
    }

    fn catalog(root: &'a Value) -> Self {
        Self {
            root,
            extended: true,
        }
    }

    fn resolve(&self, reference: &str) -> Option<&'a Value> {
        let name = reference.strip_prefix("#/$defs/")?;
        self.root.get("$defs")?.get(name)
    }
}

const EXTENDED_KEYWORDS: &[&str] = &[
    "$defs",
    "$ref",
    "oneOf",
    "anyOf",
    "not",
    "minItems",
    "contentEncoding",
    "x-ish-string-shorthand",
    "x-ish-name",
    "x-ish-type",
    "x-ish-handle",
    "x-ish-host",
    "x-ish-per-run",
    "x-ish-empty-is-a-value",
    "x-ish-empty-is-refused",
    "x-ish-secret",
    "x-ish-secret-extra",
    "x-ish-sent-by-sdk",
    "x-ish-judged-by-reader",
    "x-ish-free-form",
];

/// Validate schema structure and supported keywords without checking an
/// instance. This lets callers reject unsupported contracts before invoking
/// host callbacks that may have side effects.
pub fn validate_schema(schema: &Value) -> Vec<String> {
    let mut errors = Vec::new();
    validate_schema_at(schema, &Ctx::basic(schema), "$", &mut errors);
    errors
}

/// Validate the shape and embedded schema subset of an ABI operation catalog.
/// This catches stale coverage metadata and malformed/missing request or
/// response contracts before the catalog is shipped to language bindings.
pub fn validate_operation_catalog(catalog: &Value) -> Vec<String> {
    let mut errors = Vec::new();
    let Some(operations) = catalog.get("operations").and_then(Value::as_object) else {
        return vec!["$.operations: expected an object".to_string()];
    };
    if operations.is_empty() {
        errors.push("$.operations: must contain at least one operation".to_string());
    }
    match catalog
        .get("covered_operation_count")
        .and_then(Value::as_u64)
    {
        Some(count) if count as usize == operations.len() => {}
        Some(count) => errors.push(format!(
            "$.covered_operation_count: declares {count}, but catalog contains {} operations",
            operations.len()
        )),
        None => errors.push("$.covered_operation_count: expected a non-negative integer".into()),
    }

    for (operation, entry) in operations {
        let path = format!("$.operations.{operation}");
        if operation.trim().is_empty() {
            errors.push("$.operations: operation names must not be empty".to_string());
        }
        let Some(entry) = entry.as_object() else {
            errors.push(format!("{path}: expected an object"));
            continue;
        };
        for contract in ["request_schema", "response_schema"] {
            match entry.get(contract) {
                Some(schema) => {
                    errors.extend(
                        validate_catalog_schema(schema)
                            .into_iter()
                            .map(|error| format!("{path}.{contract} {error}")),
                    );
                }
                None => errors.push(format!("{path}.{contract}: required contract is missing")),
            }
        }
    }
    errors
}

fn validate_schema_at(schema: &Value, ctx: &Ctx, path: &str, errors: &mut Vec<String>) {
    match schema {
        Value::Bool(_) => return,
        Value::Object(_) => {}
        _ => {
            errors.push(format!("{path}: invalid schema node"));
            return;
        }
    }

    let object = schema.as_object().expect("schema object checked above");
    if let Some(keyword) = object.keys().find(|keyword| {
        !SUPPORTED_KEYWORDS.contains(&keyword.as_str())
            && !(ctx.extended && EXTENDED_KEYWORDS.contains(&keyword.as_str()))
    }) {
        errors.push(format!("{path}: unsupported schema keyword '{keyword}'"));
        return;
    }

    if let Some(reference) = object.get("$ref") {
        match reference.as_str() {
            Some(reference) if ctx.resolve(reference).is_some() => {}
            _ => errors.push(format!(
                "{path}: '$ref' must name an existing '#/$defs/<name>' definition"
            )),
        }
    }
    if let Some(defs) = object.get("$defs") {
        match defs.as_object() {
            Some(defs) => {
                for (name, definition) in defs {
                    validate_schema_at(definition, ctx, &format!("{path}.$defs.{name}"), errors);
                }
            }
            None => errors.push(format!("{path}: '$defs' must be an object")),
        }
    }
    if let Some(excluded) = object.get("not") {
        validate_schema_at(excluded, ctx, &format!("{path}.not"), errors);
    }
    for keyword in ["oneOf", "anyOf"] {
        if let Some(branches) = object.get(keyword) {
            match branches.as_array().filter(|branches| !branches.is_empty()) {
                Some(branches) => {
                    for (index, branch) in branches.iter().enumerate() {
                        validate_schema_at(
                            branch,
                            ctx,
                            &format!("{path}.{keyword}[{index}]"),
                            errors,
                        );
                    }
                }
                None => errors.push(format!("{path}: '{keyword}' must be a non-empty array")),
            }
        }
    }
    if object
        .get("minItems")
        .is_some_and(|value| value.as_u64().is_none())
    {
        errors.push(format!("{path}: 'minItems' must be a non-negative integer"));
    }

    if object
        .get("contentEncoding")
        .is_some_and(|value| value.as_str() != Some("base64"))
    {
        errors.push(format!("{path}: 'contentEncoding' must be \"base64\""));
    }

    // The annotation kinds (see the contract of `x-ish-*` in the module docs of the catalog).
    let allows_type = |wanted: &str| match object.get("type") {
        Some(Value::String(kind)) => kind == wanted,
        Some(Value::Array(kinds)) => kinds.iter().any(|kind| kind.as_str() == Some(wanted)),
        _ => false,
    };
    match object.get("x-ish-type").map(Value::as_str) {
        None | Some(Some("json")) => {}
        Some(Some("json_object")) => {
            if !allows_type("object") {
                errors.push(format!(
                    "{path}: 'x-ish-type: json_object' needs type object"
                ));
            }
        }
        // The name of a published type: the generators check that it exists.
        Some(Some(name)) if name.starts_with(|c: char| c.is_ascii_uppercase()) => {
            if !allows_type("object") {
                errors.push(format!(
                    "{path}: 'x-ish-type: {name}' needs type object"
                ));
            }
        }
        Some(Some("bytes")) => {
            if !allows_type("string")
                || object.get("contentEncoding").and_then(Value::as_str) != Some("base64")
            {
                errors.push(format!(
                    "{path}: 'x-ish-type: bytes' needs type string and contentEncoding base64"
                ));
            }
        }
        Some(_) => errors.push(format!(
            "{path}: 'x-ish-type' must be \"json\", \"json_object\", \"bytes\" or the name of a type"
        )),
    }
    if object
        .get("x-ish-handle")
        .is_some_and(|kind| !kind.as_str().is_some_and(|kind| !kind.is_empty()))
    {
        errors.push(format!("{path}: 'x-ish-handle' must be a handle kind name"));
    }
    for flag in [
        "x-ish-host",
        "x-ish-per-run",
        "x-ish-empty-is-a-value",
        "x-ish-secret",
        "x-ish-secret-extra",
        "x-ish-sent-by-sdk",
    ] {
        if object
            .get(flag)
            .is_some_and(|value| *value != Value::Bool(true))
        {
            errors.push(format!("{path}: '{flag}' must be true"));
        }
    }

    if object
        .get("x-ish-empty-is-refused")
        .is_some_and(|why| !why.as_str().is_some_and(|why| !why.is_empty()))
    {
        errors.push(format!(
            "{path}: 'x-ish-empty-is-refused' must say what leaving the member out does"
        ));
    }

    for keyword in ["$schema", "title", "description"] {
        if object.get(keyword).is_some_and(|value| !value.is_string()) {
            errors.push(format!("{path}: '{keyword}' must be a string"));
        }
    }

    if let Some(value) = object.get("type") {
        let valid_type = |value: &Value| {
            value.as_str().is_some_and(|name| {
                matches!(
                    name,
                    "null" | "boolean" | "object" | "array" | "string" | "number" | "integer"
                )
            })
        };
        let valid = match value {
            Value::String(_) => valid_type(value),
            Value::Array(types) => !types.is_empty() && types.iter().all(valid_type),
            _ => false,
        };
        if !valid {
            errors.push(format!(
                "{path}: 'type' must be a supported JSON type or non-empty array of types"
            ));
        }
    }

    if let Some(value) = object.get("enum") {
        if !value.as_array().is_some_and(|values| !values.is_empty()) {
            errors.push(format!("{path}: 'enum' must be a non-empty array"));
        }
    }

    if let Some(value) = object.get("required") {
        if !value
            .as_array()
            .is_some_and(|values| values.iter().all(Value::is_string))
        {
            errors.push(format!("{path}: 'required' must be an array of strings"));
        }
    }

    if let Some(value) = object.get("properties") {
        if let Some(properties) = value.as_object() {
            for (name, property_schema) in properties {
                validate_schema_at(
                    property_schema,
                    ctx,
                    &format!("{path}.properties.{name}"),
                    errors,
                );
            }
        } else {
            errors.push(format!("{path}: 'properties' must be an object"));
        }
    }

    if let Some(value) = object.get("items") {
        validate_schema_at(value, ctx, &format!("{path}.items"), errors);
    }

    if let Some(value) = object.get("additionalProperties") {
        match value {
            Value::Bool(_) => {}
            _ => validate_schema_at(value, ctx, &format!("{path}.additionalProperties"), errors),
        }
    }

    for keyword in ["minLength", "maxLength", "maxItems"] {
        if object
            .get(keyword)
            .is_some_and(|value| value.as_u64().is_none())
        {
            errors.push(format!(
                "{path}: '{keyword}' must be a non-negative integer"
            ));
        }
    }
    if let (Some(minimum), Some(maximum)) = (
        object.get("minLength").and_then(Value::as_u64),
        object.get("maxLength").and_then(Value::as_u64),
    ) {
        if minimum > maximum {
            errors.push(format!("{path}: 'minLength' cannot exceed 'maxLength'"));
        }
    }

    for keyword in ["minimum", "maximum", "exclusiveMinimum", "exclusiveMaximum"] {
        if object
            .get(keyword)
            .is_some_and(|value| value.as_f64().is_none())
        {
            errors.push(format!("{path}: '{keyword}' must be a number"));
        }
    }

    if let Some(pattern) = object.get("pattern") {
        match pattern.as_str() {
            Some(pattern) if cached_regex(pattern).is_ok() => {}
            Some(_) => errors.push(format!(
                "{path}: 'pattern' is not a valid regular expression"
            )),
            None => errors.push(format!("{path}: 'pattern' must be a string")),
        }
    }
}

/// What is left to do of one [`validate_at`].
enum Step<'a> {
    /// Hold `instance` against `schema`, `depth` definitions in.
    Check {
        instance: &'a Value,
        schema: &'a Value,
        path: String,
        depth: usize,
    },
    /// Try the schema of `not`.
    Not {
        instance: &'a Value,
        excluded: &'a Value,
        path: String,
        depth: usize,
    },
    /// Say what is wrong, after what stands before it on the list.
    Say(String),
    /// Say what came of it.
    Negated { path: String },
    /// Try the branches of `oneOf` or `anyOf` from `next` on; `matching` of those before matched.
    Branches {
        instance: &'a Value,
        branches: &'a [Value],
        keyword: &'static str,
        next: usize,
        matching: usize,
        path: String,
        depth: usize,
    },
    /// The keywords of a node about the value itself, then its members and items.
    Own {
        instance: &'a Value,
        schema: &'a Value,
        path: String,
        depth: usize,
    },
    /// The bounds, which are said after what the members and items are.
    Bounds {
        instance: &'a Value,
        schema: &'a Value,
        path: String,
    },
}

/// What `instance` does not satisfy of `schema`. What is left to do is a list on the heap, so no depth of
/// definitions or of the value takes stack: a host may call on a thread with very little of it.
fn validate_at<'a>(instance: &'a Value, schema: &'a Value, ctx: &Ctx<'a>) -> Vec<String> {
    let mut left = match ctx.extended {
        true => values_in(instance).saturating_mul(MAX_REFERENCE_DEPTH),
        false => 0,
    };
    let mut errors = Vec::new();
    // The errors set aside while a branch of `not`, `oneOf` or `anyOf` is tried into `errors`.
    let mut outer: Vec<Vec<String>> = Vec::new();
    let mut work = vec![Step::Check {
        instance,
        schema,
        path: "$".to_string(),
        depth: 0,
    }];
    while let Some(step) = work.pop() {
        match step {
            Step::Check {
                instance,
                schema,
                path,
                depth,
            } => {
                let object = match schema {
                    Value::Bool(true) => continue,
                    Value::Bool(false) => {
                        errors.push(format!("{path}: value is not allowed"));
                        continue;
                    }
                    Value::Object(object) => object,
                    _ => {
                        errors.push(format!("{path}: invalid schema node"));
                        continue;
                    }
                };
                if let Some(keyword) = object.keys().find(|keyword| {
                    !SUPPORTED_KEYWORDS.contains(&keyword.as_str())
                        && !(ctx.extended && EXTENDED_KEYWORDS.contains(&keyword.as_str()))
                }) {
                    errors.push(format!("{path}: unsupported schema keyword '{keyword}'"));
                    continue;
                }
                // The list is worked from its end: what is said first is put on it last.
                work.push(Step::Own {
                    instance,
                    schema,
                    path: path.clone(),
                    depth,
                });
                for keyword in ["anyOf", "oneOf"] {
                    if let Some(branches) = schema.get(keyword).and_then(Value::as_array) {
                        work.push(Step::Branches {
                            instance,
                            branches,
                            keyword,
                            next: 0,
                            matching: 0,
                            path: path.clone(),
                            depth,
                        });
                    }
                }
                if let Some(excluded) = schema.get("not") {
                    work.push(Step::Not {
                        instance,
                        excluded,
                        path: path.clone(),
                        depth,
                    });
                }
                if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
                    // A refusal is said alone: in a branch of `not` or `anyOf` it would be dropped.
                    match ctx.resolve(reference) {
                        Some(_) if depth >= MAX_REFERENCE_DEPTH => {
                            return vec![format!(
                                "{path}: '$ref' goes more than {MAX_REFERENCE_DEPTH} definitions deep at '{reference}'"
                            )];
                        }
                        Some(_) if left == 0 => {
                            return vec![format!(
                                "{path}: more than {MAX_REFERENCE_DEPTH} definitions for each value are followed at '{reference}'"
                            )];
                        }
                        Some(target) => {
                            left -= 1;
                            work.push(Step::Check {
                                instance,
                                schema: target,
                                path,
                                depth: depth + 1,
                            });
                        }
                        None => errors.push(format!("{path}: unresolved reference '{reference}'")),
                    }
                }
            }
            Step::Not {
                instance,
                excluded,
                path,
                depth,
            } => {
                outer.push(std::mem::take(&mut errors));
                work.push(Step::Negated { path: path.clone() });
                work.push(Step::Check {
                    instance,
                    schema: excluded,
                    path,
                    depth,
                });
            }
            Step::Say(error) => errors.push(error),
            Step::Negated { path } => {
                let excluded = std::mem::replace(&mut errors, outer.pop().unwrap_or_default());
                if excluded.is_empty() {
                    errors.push(format!("{path}: value matches the schema of 'not'"));
                }
            }
            Step::Branches {
                instance,
                branches,
                keyword,
                next,
                mut matching,
                path,
                depth,
            } => {
                if next > 0 {
                    let branch = std::mem::replace(&mut errors, outer.pop().unwrap_or_default());
                    matching += usize::from(branch.is_empty());
                }
                if let Some(branch) = branches.get(next) {
                    outer.push(std::mem::take(&mut errors));
                    work.push(Step::Branches {
                        instance,
                        branches,
                        keyword,
                        next: next + 1,
                        matching,
                        path: path.clone(),
                        depth,
                    });
                    work.push(Step::Check {
                        instance,
                        schema: branch,
                        path,
                        depth,
                    });
                } else if matching == 0 || (keyword == "oneOf" && matching > 1) {
                    errors.push(format!(
                        "{path}: value matches {matching} {keyword} branches, expected {}",
                        if keyword == "oneOf" {
                            "exactly one"
                        } else {
                            "at least one"
                        }
                    ));
                }
            }
            Step::Own {
                instance,
                schema,
                path,
                depth,
            } => {
                if !check_own(instance, schema, &path, &mut errors) {
                    continue;
                }
                work.push(Step::Bounds {
                    instance,
                    schema,
                    path: path.clone(),
                });
                let inside = members_and_items(instance, schema, path, depth);
                work.extend(inside.into_iter().rev());
            }
            Step::Bounds {
                instance,
                schema,
                path,
            } => check_bounds(ctx, instance, schema, &path, &mut errors),
        }
    }
    errors
}

/// The type, the allowed values and the required members. `false`: the type is wrong, and nothing more is said.
fn check_own(instance: &Value, schema: &Value, path: &str, errors: &mut Vec<String>) -> bool {
    if let Some(expected) = schema.get("type") {
        let matches = match expected {
            Value::String(name) => matches_type(instance, name),
            Value::Array(names) => names.iter().any(|name| {
                name.as_str()
                    .map(|name| matches_type(instance, name))
                    .unwrap_or(false)
            }),
            _ => false,
        };
        if !matches {
            errors.push(format!(
                "{path}: expected {}, got {}",
                type_name(expected),
                value_type_name(instance)
            ));
            return false;
        }
    }

    if let Some(values) = schema.get("enum").and_then(Value::as_array) {
        if !values.contains(instance) {
            errors.push(format!("{path}: value is not in the allowed enum"));
        }
    }
    if let Some(expected) = schema.get("const") {
        if instance != expected {
            errors.push(format!(
                "{path}: value does not match the required constant"
            ));
        }
    }

    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        if let Some(object) = instance.as_object() {
            for key in required.iter().filter_map(Value::as_str) {
                if !object.contains_key(key) {
                    errors.push(format!("{path}.{key}: required property is missing"));
                }
            }
        }
    }
    true
}

/// The steps for the members and items of `instance` that a schema holds for, in the order they are reported:
/// the declared members, then the other ones, then the items.
fn members_and_items<'a>(
    instance: &'a Value,
    schema: &'a Value,
    path: String,
    depth: usize,
) -> Vec<Step<'a>> {
    let check = |instance, schema, path| Step::Check {
        instance,
        schema,
        path,
        depth,
    };
    let mut inside = Vec::new();
    let properties = schema.get("properties").and_then(Value::as_object);
    if let Some(object) = instance.as_object() {
        for (key, property_schema) in properties.into_iter().flatten() {
            if let Some(value) = object.get(key) {
                inside.push(check(value, property_schema, format!("{path}.{key}")));
            }
        }
        if let Some(additional) = schema.get("additionalProperties") {
            for (key, value) in object {
                if properties.is_some_and(|properties| properties.contains_key(key)) {
                    continue;
                }
                match additional {
                    Value::Bool(false) => {
                        inside.push(Step::Say(format!(
                            "{path}.{key}: additional property is not allowed"
                        )));
                    }
                    Value::Bool(true) => {}
                    extra_schema => {
                        inside.push(check(value, extra_schema, format!("{path}.{key}")))
                    }
                }
            }
        }
    }
    if let (Some(items_schema), Some(items)) = (schema.get("items"), instance.as_array()) {
        for (index, value) in items.iter().enumerate() {
            inside.push(check(value, items_schema, format!("{path}[{index}]")));
        }
    }
    inside
}

/// The limits on an array, a string and a number.
fn check_bounds(ctx: &Ctx, instance: &Value, schema: &Value, path: &str, errors: &mut Vec<String>) {
    if let (Some(minimum), Some(items)) = (
        schema.get("minItems").and_then(Value::as_u64),
        instance.as_array(),
    ) {
        if items.len() < minimum as usize {
            errors.push(format!("{path}: array has fewer than {minimum} items"));
        }
    }

    if let (Some(maximum), Some(items)) = (
        schema.get("maxItems").and_then(Value::as_u64),
        instance.as_array(),
    ) {
        if items.len() > maximum as usize {
            errors.push(format!("{path}: array has more than {maximum} items"));
        }
    }

    if let Some(text) = instance.as_str() {
        // `x-ish-type: bytes` is standard-alphabet base64 on the wire.
        if ctx.extended
            && schema.get("x-ish-type").and_then(Value::as_str) == Some("bytes")
            && base64::Engine::decode(&base64::engine::general_purpose::STANDARD, text).is_err()
        {
            errors.push(format!("{path}: bytes must be standard base64 text"));
        }
        if let Some(minimum) = schema.get("minLength").and_then(Value::as_u64) {
            if text.chars().count() < minimum as usize {
                errors.push(format!(
                    "{path}: string is shorter than {minimum} characters"
                ));
            }
        }
        if let Some(maximum) = schema.get("maxLength").and_then(Value::as_u64) {
            if text.chars().count() > maximum as usize {
                errors.push(format!(
                    "{path}: string is longer than {maximum} characters"
                ));
            }
        }
        if let Some(pattern) = schema.get("pattern").and_then(Value::as_str) {
            match cached_regex(pattern) {
                Ok(regex) if !regex.is_match(text) => {
                    errors.push(format!(
                        "{path}: string does not match the required pattern"
                    ));
                }
                Err(error) => errors.push(format!("{path}: invalid schema pattern: {error}")),
                _ => {}
            }
        }
    }

    if instance.as_f64().is_some() {
        check_numeric_bound(instance, schema, "minimum", path, errors, |value, bound| {
            value < bound
        });
        check_numeric_bound(instance, schema, "maximum", path, errors, |value, bound| {
            value > bound
        });
        check_numeric_bound(
            instance,
            schema,
            "exclusiveMinimum",
            path,
            errors,
            |value, bound| value <= bound,
        );
        check_numeric_bound(
            instance,
            schema,
            "exclusiveMaximum",
            path,
            errors,
            |value, bound| value >= bound,
        );
    }
}

fn check_numeric_bound(
    instance: &Value,
    schema: &Value,
    keyword: &str,
    path: &str,
    errors: &mut Vec<String>,
    violates: impl FnOnce(f64, f64) -> bool,
) {
    let Some(bound) = schema.get(keyword).and_then(Value::as_f64) else {
        return;
    };
    let Some(value) = instance.as_f64() else {
        return;
    };
    if violates(value, bound) {
        errors.push(format!("{path}: value violates {keyword} {bound}"));
    }
}

fn matches_type(value: &Value, expected: &str) -> bool {
    match expected {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => {
            value.as_i64().is_some()
                || value.as_u64().is_some()
                || value.as_f64().is_some_and(|number| number.fract() == 0.0)
        }
        _ => false,
    }
}

fn type_name(value: &Value) -> String {
    match value {
        Value::String(name) => format!("'{name}'"),
        Value::Array(names) => names
            .iter()
            .filter_map(Value::as_str)
            .map(|name| format!("'{name}'"))
            .collect::<Vec<_>>()
            .join(" or "),
        _ => "a valid JSON type".to_string(),
    }
}

fn value_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(number) if number.is_i64() || number.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// The encoded C ABI version (major << 16 | minor) of this workspace. ish-core's
/// `ish_ffi_abi_version` returns the same value (a test there keeps them equal); the standalone
/// `ish-server` binary, which does not link ish-core, reports it.
pub const C_ABI_VERSION: u32 = 0x0006_0000;

#[cfg(test)]
mod catalog_tests {
    use super::{
        validate_catalog_json, validate_catalog_schema, validate_json, validate_operation_catalog,
        validate_schema, RegexCache,
    };
    use regex::Regex;
    use serde_json::Value;
    use std::sync::Arc;

    fn catalog() -> Value {
        serde_json::from_str(include_str!("../schemas/operation-schemas.json"))
            .expect("checked-in operation schema catalog is valid JSON")
    }

    #[test]
    fn the_faults_of_one_object_are_said_declared_members_first() {
        let schema = serde_json::json!({
            "type":"object",
            "required":["z"],
            "properties":{"c":{"type":"string"}},
            "additionalProperties":false
        });
        let errors = super::validate_json(&serde_json::json!({"a":1,"c":1,"d":1}), &schema);
        assert_eq!(
            errors.join("; "),
            "$.z: required property is missing; $.c: expected 'string', got integer; \
             $.a: additional property is not allowed; $.d: additional property is not allowed"
        );
        let typed = serde_json::json!({
            "type":"object",
            "properties":{"c":{"type":"string"}},
            "additionalProperties":{"type":"boolean"}
        });
        let errors = super::validate_json(&serde_json::json!({"a":1,"c":1,"d":1}), &typed);
        assert_eq!(
            errors.join("; "),
            "$.c: expected 'string', got integer; $.a: expected 'boolean', got integer; \
             $.d: expected 'boolean', got integer"
        );
    }

    #[test]
    fn a_definition_that_names_itself_is_an_error_and_a_tree_is_not() {
        let loops = serde_json::json!({"$defs":{"a":{"$ref":"#/$defs/a"}},"$ref":"#/$defs/a"});
        let errors = super::validate_catalog_json(&serde_json::json!(1), &loops);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].contains("more than 256 definitions"),
            "{errors:?}"
        );
        // Twice into itself: bounded in all, and no `not` around it lets the value through.
        let twice = serde_json::json!({
            "$defs":{"a":{"anyOf":[{"$ref":"#/$defs/a"},{"$ref":"#/$defs/a"}]}},
            "$ref":"#/$defs/a"
        });
        let negated = serde_json::json!({"$defs":twice["$defs"],"not":{"$ref":"#/$defs/a"}});
        for schema in [twice, negated] {
            let errors = super::validate_catalog_json(&serde_json::json!(1), &schema);
            assert_eq!(errors.len(), 1, "{errors:?}");
            assert!(errors[0].contains("definitions"), "{errors:?}");
        }
        let tree = serde_json::json!({
            "$defs":{"node":{"type":"object","properties":{"next":{"$ref":"#/$defs/node"}}}},
            "$ref":"#/$defs/node"
        });
        let mut value = serde_json::json!({});
        for _ in 0..100 {
            value = serde_json::json!({"next": value});
        }
        assert!(super::validate_catalog_json(&value, &tree).is_empty());
        // Branching without going deep is bounded in all.
        let mut defs = serde_json::Map::new();
        for step in 0..30 {
            let next = serde_json::json!({"$ref": format!("#/$defs/d{}", step + 1)});
            defs.insert(
                format!("d{step}"),
                serde_json::json!({"anyOf":[next, next]}),
            );
        }
        defs.insert("d30".into(), serde_json::json!({}));
        let wide = serde_json::json!({"$defs":defs,"$ref":"#/$defs/d0"});
        let errors = super::validate_catalog_json(&serde_json::json!(1), &wide);
        assert!(errors[0].contains("for each value"), "{errors:?}");
        // The deepest condition the request parser takes, checked on a thread of the usual size.
        let condition = serde_json::json!({"$defs":{
            "condition":{"oneOf":[{"$ref":"#/$defs/not"},{"$ref":"#/$defs/leaf"}]},
            "not":{"type":"object","required":["not"],"properties":{"not":{"$ref":"#/$defs/condition"}},"additionalProperties":false},
            "leaf":{"type":"object","additionalProperties":false}
        },"$ref":"#/$defs/condition"});
        let mut value = serde_json::json!({});
        for _ in 0..126 {
            value = serde_json::json!({ "not": value });
        }
        assert!(serde_json::from_str::<serde_json::Value>(&value.to_string()).is_ok());
        assert_eq!(
            super::validate_catalog_json(&value, &condition),
            Vec::<String>::new()
        );
    }

    #[test]
    fn checked_in_catalog_metadata_and_all_contracts_are_consistent() {
        let errors = validate_operation_catalog(&catalog());
        assert!(errors.is_empty(), "catalog validation errors: {errors:#?}");
    }

    #[test]
    fn catalog_validation_catches_count_and_schema_drift() {
        let mut catalog = catalog();
        catalog["covered_operation_count"] = serde_json::json!(999);
        catalog["operations"]["abi.validate"]
            .as_object_mut()
            .unwrap()
            .remove("response_schema");
        catalog["operations"]["agent.run"]["request_schema"]["properties"]["prompt"]
            ["unsupportedKeyword"] = serde_json::json!(true);

        let errors = validate_operation_catalog(&catalog);
        assert!(errors
            .iter()
            .any(|error| error.contains("covered_operation_count")));
        assert!(errors
            .iter()
            .any(|error| error.contains("response_schema: required contract is missing")));
        assert!(errors
            .iter()
            .any(|error| error.contains("unsupported schema keyword 'unsupportedKeyword'")));
    }

    #[test]
    fn the_bytes_kind_is_base64_text_and_the_annotations_are_checked() {
        let bytes = serde_json::json!({"type": "string", "contentEncoding": "base64", "x-ish-type": "bytes"});
        assert!(validate_catalog_schema(&bytes).is_empty());
        assert!(validate_catalog_json(&serde_json::json!("AAEC/w=="), &bytes).is_empty());
        let invalid = validate_catalog_json(&serde_json::json!("not base64!"), &bytes);
        assert!(
            invalid
                .iter()
                .any(|error| error.contains("standard base64")),
            "{invalid:?}"
        );
        // The kind needs its pieces.
        for broken in [
            serde_json::json!({"type": "string", "x-ish-type": "bytes"}),
            serde_json::json!({"type": "array", "contentEncoding": "base64", "x-ish-type": "bytes"}),
            serde_json::json!({"type": "string", "x-ish-type": "binary"}),
            serde_json::json!({"type": "string", "x-ish-type": "json_object"}),
            serde_json::json!({"type": "string", "x-ish-type": "AgentRunResponse"}),
            serde_json::json!({"type": "string", "x-ish-handle": ""}),
            serde_json::json!({"type": "null", "x-ish-host": false}),
            serde_json::json!({"type": "boolean", "x-ish-per-run": 1}),
            serde_json::json!({"type": "string", "x-ish-secret": "yes"}),
        ] {
            assert!(!validate_catalog_schema(&broken).is_empty(), "{broken}");
        }
        for fine in [
            serde_json::json!({"type": ["string", "null"], "contentEncoding": "base64", "x-ish-type": "bytes"}),
            serde_json::json!({"type": "object", "x-ish-type": "json_object"}),
            serde_json::json!({"type": "object", "x-ish-type": "AgentRunResponse"}),
            serde_json::json!({"type": "string", "x-ish-handle": "context"}),
            serde_json::json!({"type": "null", "x-ish-host": true}),
            serde_json::json!({"type": "string", "x-ish-per-run": true}),
            serde_json::json!({"type": "string", "x-ish-secret": true}),
        ] {
            assert!(validate_catalog_schema(&fine).is_empty(), "{fine}");
        }
        // Plain validation keeps rejecting the annotations (they are catalog-only).
        assert!(!validate_schema(
            &serde_json::json!({"type": "string", "x-ish-handle": "context"})
        )
        .is_empty());
    }

    #[test]
    fn content_encoding_is_a_catalog_only_base64_annotation() {
        let schema = serde_json::json!({"type": "string", "contentEncoding": "base64"});
        assert!(validate_catalog_schema(&schema).is_empty());
        assert!(validate_catalog_json(&serde_json::json!("AAEC"), &schema).is_empty());
        // Host-supplied schemas keep failing closed on the annotation.
        assert!(validate_schema(&schema)
            .iter()
            .any(|error| error.contains("unsupported schema keyword 'contentEncoding'")));
        let bad = serde_json::json!({"type": "string", "contentEncoding": "base32"});
        assert!(validate_catalog_schema(&bad)
            .iter()
            .any(|error| error.contains("'contentEncoding' must be \"base64\"")));
    }

    #[test]
    fn agent_run_schema_enforces_tool_flags_and_approval_argument_objects() {
        let schema = catalog()["operations"]["agent.run"]["request_schema"].clone();
        let invalid_flag = serde_json::json!({
            "tools": [{"name":"lookup", "operation":"memory.search", "read_only":"true"}]
        });
        assert!(!validate_catalog_json(&invalid_flag, &schema).is_empty());

        let invalid_approval = serde_json::json!({
            "approved_actions": [{"name":"write_file", "arguments": []}]
        });
        assert!(!validate_catalog_json(&invalid_approval, &schema).is_empty());

        let valid = serde_json::json!({
            "tools": [{"name":"lookup", "description":"Search memory", "parameters":"query: string, limit: integer?", "operation":"memory.search", "read_only":true, "mutates":false, "parallel_safe":true},
                {"name":"full", "description":"d", "parameters":"", "schema":{"type":"object","properties":{}}}],
            "approved_actions": [{"name":"write_file", "arguments":{"path":"x"}}]
        });
        assert!(validate_catalog_json(&valid, &schema).is_empty());
        // The old object form of the parameters is not the wire form any more.
        let object_form = serde_json::json!({"tools": [{"name":"lookup", "description":"d", "parameters":{"type":"object"}}]});
        assert!(!validate_catalog_json(&object_form, &schema).is_empty());
        // Host functions are never sent.
        let sent = serde_json::json!({"on_event": "function", "model_handler": {"x": 1}});
        assert!(validate_catalog_json(&sent, &schema).len() == 2);
    }

    #[test]
    fn repeated_pattern_validation_reuses_the_compiled_regex() {
        let pattern = r"^ish-regex-cache-regression-[a-f0-9]+$";
        let schema = serde_json::json!({"type": "array", "items": {
            "type": "string", "pattern": pattern
        }});
        let instance = serde_json::json!([
            "ish-regex-cache-regression-a1",
            "ish-regex-cache-regression-2f"
        ]);

        assert!(validate_schema(&schema).is_empty());
        assert!(validate_json(&instance, &schema).is_empty());

        let first = super::cached_regex(pattern).expect("pattern compiles");
        let second = super::cached_regex(pattern).expect("cached pattern compiles");
        assert!(Arc::ptr_eq(&first, &second));
    }

    #[test]
    fn invalid_patterns_keep_validation_errors_and_are_cacheable() {
        let pattern = "[";
        let expected = Regex::new(pattern).unwrap_err().to_string();
        let schema = serde_json::json!({"type": "string", "pattern": pattern});

        assert_eq!(
            validate_schema(&schema),
            vec!["$: 'pattern' is not a valid regular expression"]
        );
        assert_eq!(
            validate_json(&serde_json::json!("value"), &schema),
            vec![format!("$: invalid schema pattern: {expected}")]
        );
        assert_eq!(
            super::cached_regex(pattern).unwrap_err(),
            super::cached_regex(pattern).unwrap_err()
        );
    }

    #[test]
    fn regex_cache_evicts_old_entries_at_its_bound() {
        let mut cache = RegexCache::default();
        for index in 0..=super::REGEX_CACHE_MAX_ENTRIES {
            let pattern = format!("cache-pattern-{index}");
            let regex = Regex::new(&pattern).expect("literal pattern compiles");
            let _ = cache.insert(pattern, Ok(Arc::new(regex)));
        }

        assert_eq!(cache.entries.len(), super::REGEX_CACHE_MAX_ENTRIES);
        assert!(cache.get("cache-pattern-0").is_none());
        assert!(cache
            .get(&format!("cache-pattern-{}", super::REGEX_CACHE_MAX_ENTRIES))
            .is_some());
    }

    #[test]
    fn not_refuses_what_its_schema_accepts() {
        let never = serde_json::json!({"not": {}});
        assert!(validate_catalog_schema(&never).is_empty());
        for value in [
            serde_json::json!(null),
            serde_json::json!({}),
            serde_json::json!({"a": 1}),
        ] {
            assert_eq!(validate_catalog_json(&value, &never).len(), 1, "{value}");
        }
        let no_text = serde_json::json!({"not": {"type": "string"}});
        assert!(validate_catalog_json(&serde_json::json!(1), &no_text).is_empty());
        assert_eq!(
            validate_catalog_json(&serde_json::json!("a"), &no_text).len(),
            1
        );
        assert_eq!(
            validate_catalog_schema(&serde_json::json!({"not": 3})).len(),
            1
        );
    }
}
