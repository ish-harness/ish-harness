//! Schema-directed wire normalization. Host bindings supply a type name and JSON
//! and materialize the resulting native values. The catalogue is shared by all
//! bindings and checked against the SDK description by the generator.

use serde_json::{json, Map, Number, Value};
use std::sync::OnceLock;

mod go_fields {
    include!("host_go_fields.rs");
}

pub(super) fn catalogue() -> &'static Value {
    static TYPES: OnceLock<Value> = OnceLock::new();
    TYPES.get_or_init(|| {
        serde_json::from_str(include_str!("../../schemas/wire-types.json"))
            .expect("wire-types.json is valid JSON")
    })
}

/// Why a value did not take its wire shape: what was expected and where. It names types, declared members and list
/// places, never a value or a map's key.
#[derive(Debug)]
pub(super) struct Fault {
    path: String,
    why: String,
    /// The name of a member the type does not have: the fault is then the refusal of [`unknown_option`].
    unknown: Option<String>,
}

/// What a value of the declared type `reference` is called.
fn wanted(reference: &Value) -> String {
    match reference["k"].as_str().unwrap_or_default() {
        "string" | "bytes" | "class" => "a string".to_owned(),
        "integer" => "an integer".to_owned(),
        "number" => "a number".to_owned(),
        "boolean" => "a boolean".to_owned(),
        "list" => match reference["of"]["k"].as_str() {
            Some("string") => "an array of strings".to_owned(),
            _ => "an array".to_owned(),
        },
        _ => "an object".to_owned(),
    }
}

/// The failure envelope of a member (or a call's option) that what takes it does not declare: `invalid_argument`,
/// with the name and, where it is nested, its `path` in the request. `options` are the names that are declared, listed
/// where the caller has a public list of them.
pub(super) fn unknown_option(name: &str, path: &str, options: Option<&[&str]>) -> Value {
    let mut message = format!("unknown option '{name}'");
    if let Some(options) = options {
        let mut options = options.to_vec();
        options.sort_unstable();
        message.push_str(&format!("; options are [{}]", options.join(", ")));
    }
    let mut details = json!({"name": name});
    // `request` is the wrapper of the operation, not a place a caller wrote.
    let path = path.trim_start_matches('.');
    let path = match path.strip_prefix("request") {
        Some("") => "",
        Some(rest) if rest.starts_with('.') => &rest[1..],
        _ => path,
    };
    if !path.is_empty() {
        details["path"] = json!(path);
    }
    json!({"ok": false, "error": message, "code": "invalid_argument", "details": details})
}

/// A failure envelope as the error an operation returns.
pub(super) fn refusal(envelope: Value) -> String {
    super::coded_error_with_details(
        envelope["code"].as_str().unwrap_or_default(),
        envelope["error"].as_str().unwrap_or_default(),
        envelope["details"].clone(),
    )
}

impl Fault {
    /// The same fault, seen from one level further out.
    pub(super) fn inside(mut self, segment: &str) -> Fault {
        self.path.insert_str(0, segment);
        self
    }
}

impl Fault {
    /// A value that is not what `reference` declares.
    fn wrong(reference: &Value, direction: Direction) -> Fault {
        let kind = reference["k"].as_str().unwrap_or_default();
        Fault::from(match direction {
            Direction::Encode => format!("must be {}", wanted(reference)),
            Direction::Decode if kind == "struct" => "expected an object".to_owned(),
            Direction::Decode => format!("expected {kind}"),
        })
    }

    /// The message of a caller's value that is refused: the member it is at (`whole` for the request itself), and
    /// what it must be.
    pub(super) fn message(&self, whole: &str) -> String {
        let at = self.path.trim_start_matches('.');
        format!("{} {}", if at.is_empty() { whole } else { at }, self.why)
    }

    /// Where the fault is, from `root`, and why.
    pub(super) fn cause(&self, root: &str) -> String {
        format!("{root}{}: {}", self.path, self.why)
    }

    /// The failure envelope of the fault under `code`; its cause says where, from `root`, and why.
    pub(super) fn envelope(&self, code: &str, root: &str) -> Value {
        if let Some(name) = &self.unknown {
            return unknown_option(name, &self.path, None);
        }
        let mut failure = super::host_failure::host_code_envelope(code, json!({}));
        failure["cause"] = json!(self.cause(root));
        failure
    }
}

impl Fault {
    /// Whether the fault is a member the type does not have.
    pub(super) fn is_unknown(&self) -> bool {
        self.unknown.is_some()
    }

    fn unknown(name: &str) -> Fault {
        Fault {
            unknown: Some(name.to_owned()),
            ..Fault::from("unknown member")
        }
    }
}

impl From<&str> for Fault {
    fn from(why: &str) -> Fault {
        Fault {
            path: String::new(),
            why: why.to_owned(),
            unknown: None,
        }
    }
}

impl From<String> for Fault {
    fn from(why: String) -> Fault {
        Fault::from(why.as_str())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Direction {
    /// What a caller gives: unset members are left out, and a member the type does not have and a value of another type
    /// are refused, at any depth, so that no operation drops one or reads a default in its place.
    Encode,
    Decode,
}

/// `value` without the members its type does not have, at any depth: for what is reported rather than asked for, where
/// an extra member is ignored. A union's object is read as the variant it says it is. What is not of the type stays
/// for the walk to judge.
pub(super) fn without_unknown(reference: &Value, value: Value) -> Value {
    let of = |item: Value| without_unknown(&reference["of"], item);
    match (reference["k"].as_str(), value) {
        (Some("list"), Value::Array(items)) => Value::Array(items.into_iter().map(of).collect()),
        (Some("map"), Value::Object(items)) => {
            Value::Object(items.into_iter().map(|(k, v)| (k, of(v))).collect())
        }
        (Some("type"), value @ Value::Object(_)) => {
            let Some(name) = reference["name"].as_str() else {
                return value;
            };
            let fields = fields_for(name, &value, Direction::Decode)
                .or_else(|_| fields_for(name, &value, Direction::Encode));
            let (Ok(fields), Value::Object(members)) = (fields, &value) else {
                return value;
            };
            let open = is_open(&catalogue()[name]);
            let known = members
                .iter()
                .filter_map(|(key, item)| match fields.get(key) {
                    Some(field) => {
                        Some((key.clone(), without_unknown(&field["type"], item.clone())))
                    }
                    None => open.then(|| (key.clone(), item.clone())),
                });
            Value::Object(known.collect())
        }
        (_, value) => value,
    }
}

pub(super) fn walk_ref(
    reference: &Value,
    value: Value,
    direction: Direction,
) -> Result<Value, Fault> {
    let kind = reference["k"].as_str().ok_or("missing type kind")?;
    let valid = match kind {
        "json" | "cancellation" => true,
        // A caller gives an object of a class as its handle's text.
        "class" => direction != Direction::Encode || value.is_string(),
        "json_object" => value.is_object(),
        "string" | "bytes" => value.is_string(),
        "integer" => value
            .as_number()
            .is_some_and(|n| !n.to_string().contains(['.', 'e', 'E'])),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "list" => {
            if let Value::Array(items) = value {
                return items
                    .into_iter()
                    .enumerate()
                    .map(|(at, item)| {
                        walk_ref(&reference["of"], item, direction)
                            .map_err(|fault| fault.inside(&format!("[{at}]")))
                    })
                    .collect::<Result<Vec<_>, _>>()
                    .map(Value::Array);
            }
            false
        }
        "map" => {
            if let Value::Object(items) = value {
                return items
                    .into_iter()
                    .map(|(key, item)| {
                        walk_ref(&reference["of"], item, direction)
                            .map(|item| (key, item))
                            .map_err(|fault| fault.inside("{}"))
                    })
                    .collect::<Result<Map<_, _>, _>>()
                    .map(Value::Object);
            }
            false
        }
        // A record only the host declares: its members are walked; another one is refused on the way in and dropped
        // on the way out.
        "struct" => {
            if let Value::Object(members) = value {
                if let (Direction::Encode, Some(key)) = (
                    direction,
                    members
                        .keys()
                        .find(|key| reference["fields"].get(key).is_none()),
                ) {
                    return Err(Fault::unknown(key));
                }
                return members
                    .into_iter()
                    .filter_map(|(key, item)| {
                        let field = reference["fields"].get(&key)?;
                        Some(if item.is_null() {
                            Ok((key, item))
                        } else {
                            walk_ref(&field["type"], item, direction)
                                .map_err(|fault| fault.inside(&format!(".{key}")))
                                .map(|item| (key, item))
                        })
                    })
                    .collect::<Result<Map<_, _>, _>>()
                    .map(Value::Object);
            }
            false
        }
        "type" => {
            return walk_named(
                reference["name"].as_str().ok_or("missing type name")?,
                value,
                direction,
            )
        }
        _ => return Err("unknown type kind".into()),
    };
    if !valid {
        // A caller's whole number may be written as a float (`5.0`), as arithmetic in several languages gives it.
        if direction == Direction::Encode && kind == "integer" {
            if let Some(number) = value
                .as_f64()
                .filter(|number| number.fract() == 0.0 && number.abs() <= 9_007_199_254_740_992.0)
            {
                return Ok(Value::from(number as i64));
            }
        }
        return Err(Fault::wrong(reference, direction));
    }
    if direction == Direction::Encode && kind == "number" {
        if let Some(number) = value.as_f64().and_then(Number::from_f64) {
            return Ok(Value::Number(number));
        }
    }
    Ok(value)
}

/// Where, below the members of `value` itself, a member that cannot be empty (`filled` in the catalogue) is left out
/// or is "": the path from `value`. The request's own required members are answered by `required_members`.
pub(super) fn forgotten(reference: &Value, value: &Value, nested: bool) -> Option<String> {
    let inside = |segment: String, of: &Value, item: &Value| {
        forgotten(of, item, true).map(|path| format!("{segment}{path}"))
    };
    match reference["k"].as_str()? {
        "list" => value
            .as_array()?
            .iter()
            .enumerate()
            .find_map(|(at, item)| inside(format!("[{at}]"), &reference["of"], item)),
        "map" => value
            .as_object()?
            .values()
            .find_map(|item| inside("{}".to_owned(), &reference["of"], item)),
        "type" => {
            let mut name = reference["name"].as_str()?;
            let members = value.as_object()?;
            let shape = catalogue().get(name)?;
            // A union's members are those of the variant the object is; what is no variant is refused by its reader.
            if shape["kind"] == "union" {
                name = super::c_api::union_variant(name, value).ok()?;
            }
            let fields = catalogue().get(name)?["fields"].as_object()?;
            fields.iter().find_map(|(key, field)| {
                let item = members.get(key).filter(|item| !item.is_null());
                if nested && field["filled"] == true && item.is_none_or(|item| item == "") {
                    return Some(format!(".{key}"));
                }
                inside(format!(".{key}"), &field["type"], item?)
            })
        }
        _ => None,
    }
}

/// The members of an object of a named type, borrowed from the catalogue: a union on encode has one map per variant.
struct Fields(Vec<&'static Map<String, Value>>);

impl Fields {
    /// A member two variants declare is read as the later one declares it.
    fn get(&self, key: &str) -> Option<&'static Value> {
        self.0.iter().rev().find_map(|fields| fields.get(key))
    }
}

fn fields_for(name: &str, value: &Value, direction: Direction) -> Result<Fields, Fault> {
    let shape = catalogue().get(name).ok_or("unknown wire type")?;
    match shape["kind"].as_str() {
        Some("struct") => Ok(Fields(vec![shape["fields"]
            .as_object()
            .ok_or("missing fields")?])),
        Some("union") if direction == Direction::Decode => {
            // The classifier's own text can quote the value.
            let variant = super::c_api::union_variant(name, value).map_err(|_| Fault {
                unknown: None,
                path: String::new(),
                why: format!("no variant of {name} matches"),
            })?;
            if !shape["variants"]
                .as_array()
                .is_some_and(|v| v.iter().any(|known| known == variant))
            {
                return Err("unexpected union variant".into());
            }
            fields_for(variant, value, direction)
        }
        Some("union") => {
            let mut fields = Vec::new();
            for variant in shape["variants"].as_array().ok_or("missing variants")? {
                fields.extend(
                    fields_for(variant.as_str().ok_or("invalid variant")?, value, direction)?.0,
                );
            }
            Ok(Fields(fields))
        }
        Some("enum") => Ok(Fields(Vec::new())),
        _ => Err("unknown wire kind".into()),
    }
}

/// Whether an object of this shape may hold members it does not declare (a union: when one of its variants may).
fn is_open(shape: &Value) -> bool {
    shape["open"] == true
        || shape["variants"].as_array().is_some_and(|variants| {
            variants
                .iter()
                .filter_map(Value::as_str)
                .any(|variant| catalogue()[variant]["open"] == true)
        })
}

fn walk_named(name: &str, value: Value, direction: Direction) -> Result<Value, Fault> {
    let shape = catalogue().get(name).ok_or("unknown wire type")?;
    if shape["kind"] == "enum" {
        return if !value.is_string() {
            Err(Fault::wrong(&json!({"k": "string"}), direction))
        } else {
            Ok(value)
        };
    }
    if !value.is_object() {
        return Err(Fault::wrong(&json!({"k": "struct"}), direction));
    }
    let fields = fields_for(name, &value, direction)?;
    let open = is_open(shape);
    let Value::Object(members) = value else {
        return Err("expected an object".into());
    };
    let mut out = Map::new();
    for (key, item) in members {
        match fields.get(&key) {
            Some(field) => {
                if direction == Direction::Encode {
                    if item.is_null() {
                        if field["sent"] == true {
                            out.insert(key, Value::Null);
                        }
                        continue;
                    }
                    if field["unset"] == true && item.as_str() == Some("") {
                        continue;
                    }
                } else if item.is_null() {
                    out.insert(key, Value::Null);
                    continue;
                }
                let item = walk_ref(&field["type"], item, direction)
                    .map_err(|fault| fault.inside(&format!(".{key}")))?;
                out.insert(key, item);
            }
            None if open => {
                out.insert(key, item);
            }
            None if direction == Direction::Encode => return Err(Fault::unknown(&key)),
            None => {}
        }
    }
    Ok(Value::Object(out))
}

/// The answer of `HostWireShape` for its input text. A value that does not take its shape is `encode_failed` for what a
/// host is writing (`go_fields`, `go_members`) and `decode_failed` for what it reads; `cause` says where and why. What a
/// host sends is not shaped here but by the entry point it is for (`request_walk`).
pub(super) fn answer(raw: &str) -> Value {
    let input = match super::parse_wrapped_request(raw, super::WRAPPER_DEPTH) {
        Ok(input) => input,
        Err(error) => return super::error_envelope(error),
    };
    let code = match input["direction"].as_str() {
        Some("go_fields" | "go_members") => "encode_failed",
        _ => "decode_failed",
    };
    // The walk starts at the named type, when it is one of the catalogue's.
    let root = input["type"]
        .as_str()
        .filter(|name| catalogue().get(name).is_some())
        .unwrap_or("value")
        .to_owned();
    match normalize(input) {
        Ok(data) => json!({"ok": true, "data": data}),
        Err(fault) => fault.envelope(code, &root),
    }
}

/// Normalize a response according to the named Rust wire type.
fn normalize(mut input: Value) -> Result<Value, Fault> {
    if input["direction"] == "go_fields" {
        return Ok(go_fields::select(input)?);
    }
    if input["direction"] == "go_members" {
        return Ok(go_fields::members(
            take(&mut input, "members").ok_or("missing members")?,
        )?);
    }
    if input["direction"] == "partition" {
        let Some(Value::Object(mut value)) = take(&mut input, "value") else {
            return Err("expected an object".into());
        };
        let known = input["known"].as_array().ok_or("missing known fields")?;
        value.retain(|key, _| !known.contains(&json!(key)));
        return Ok(Value::Object(value));
    }
    if input["direction"] != "decode" {
        return Err("missing wire direction".into());
    }
    let value = take(&mut input, "value").ok_or("missing wire value")?;
    let reference = match input["type"].as_str() {
        Some(name) => json!({"k": "type", "name": name}),
        None => host_ref(&input["ref"])?,
    };
    walk_ref(&reference, value, Direction::Decode)
}

/// Move a member out of an object.
fn take(object: &mut Value, key: &str) -> Option<Value> {
    object.as_object_mut()?.remove(key)
}

// The TypeScript binding uses the compact references published in its type declarations.
pub(super) fn host_ref(reference: &Value) -> Result<Value, Fault> {
    if reference == 0 {
        return Ok(json!({"k": "json"}));
    }
    if let Some(kind) = reference.as_str() {
        let kind = match kind {
            "s" => "string",
            "i" => "integer",
            "n" => "number",
            "b" => "boolean",
            "y" => "bytes",
            "e" => "string",
            _ => return Err("unknown scalar reference".into()),
        };
        return Ok(json!({"k": kind}));
    }
    let parts = reference.as_array().ok_or("invalid wire reference")?;
    let kind = parts
        .first()
        .and_then(Value::as_str)
        .ok_or("missing reference kind")?;
    let of = parts.get(1).ok_or("missing reference target")?;
    match kind {
        "s" | "u" => Ok(json!({"k": "type", "name": of})),
        "l" | "m" => {
            Ok(json!({"k": if kind == "l" { "list" } else { "map" }, "of": host_ref(of)?}))
        }
        _ => Err("unknown reference kind".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::normalize;
    use serde_json::json;

    #[test]
    fn response_validates_nested_fields_and_keeps_open_members() {
        let input = json!({"direction":"decode", "type":"TextPart",
            "value":{"type":"text", "text":7}});
        assert!(normalize(input).is_err());
        let input = json!({"direction":"decode", "type":"AgentRunResponse",
            "value":{"content":"hello", "future":{"x":null}}});
        let result = normalize(input).unwrap();
        assert_eq!(result["content"], "hello");
        assert_eq!(result["future"], json!({"x":null}));
    }

    #[test]
    fn partition_rejects_null_and_preserves_unknown_nulls() {
        assert!(normalize(json!({"direction":"partition", "value":null, "known":[]})).is_err());
        let result =
            normalize(json!({"direction":"partition", "value":{"a":1,"b":null}, "known":["a"]}))
                .unwrap();
        assert_eq!(result, json!({"b":null}));
    }

    #[test]
    fn a_member_a_closed_type_does_not_have_is_refused() {
        let walk = |name: &str, value, direction| {
            super::walk_ref(&json!({"k": "type", "name": name}), value, direction)
        };
        for (name, value) in [
            ("A2aCreateRequest", json!({"max_mesages": 5})),
            ("A2aCreateRequest", json!({"max_mesages": null})),
            (
                "SessionLoadRequest",
                json!({"mcp_servers": [{"max_mesages": 1}]}),
            ),
        ] {
            let fault = walk(name, value, super::Direction::Encode).unwrap_err();
            let refused = fault.envelope("encode_failed", name);
            assert_eq!(refused["code"], "invalid_argument", "{refused}");
            assert_eq!(refused["error"], "unknown option 'max_mesages'");
            let path = (name == "SessionLoadRequest").then_some("mcp_servers[0]");
            assert_eq!(
                refused["details"],
                match path {
                    Some(path) => json!({"name": "max_mesages", "path": path}),
                    None => json!({"name": "max_mesages"}),
                }
            );
        }
        let value = json!({"max_mesages": 5});
        let read = walk("A2aCreateRequest", value, super::Direction::Decode).unwrap();
        assert_eq!(read, json!({}));
    }

    #[test]
    fn a_walk_moves_the_value_and_copies_none_of_it() {
        for direction in [super::Direction::Encode, super::Direction::Decode] {
            let value = json!({"content":"x".repeat(64), "future":{"deep":["y".repeat(64)]}});
            let text = |v: &serde_json::Value| v.as_str().unwrap().as_ptr();
            let before = [text(&value["content"]), text(&value["future"]["deep"][0])];
            let reference = json!({"k": "type", "name": "AgentRunResponse"});
            let out = super::walk_ref(&reference, value, direction).unwrap();
            let after = [text(&out["content"]), text(&out["future"]["deep"][0])];
            assert_eq!(before, after);
        }
        let input = json!({"direction":"partition", "known":[], "value":{"a":"z".repeat(64)}});
        let before = input["value"]["a"].as_str().unwrap().as_ptr();
        let out = normalize(input).unwrap();
        assert_eq!(before, out["a"].as_str().unwrap().as_ptr());
    }

    #[test]
    fn field_maps_are_borrowed_from_the_catalogue() {
        for name in ["TextPart", "ContentPart"] {
            let fields = super::fields_for(name, &json!({}), super::Direction::Encode).unwrap();
            let read = fields.get("text").unwrap();
            let shared = super::catalogue().as_object().unwrap().values();
            assert!(
                shared
                    .filter_map(|shape| shape["fields"].get("text"))
                    .any(|field| std::ptr::eq(field, read)),
                "{name}"
            );
        }
    }

    #[test]
    fn a_failure_names_its_direction_and_where_it_failed_but_no_value() {
        let answer = |input: serde_json::Value| super::answer(&input.to_string());
        for (input, code, cause) in [
            (
                json!({"direction":"decode", "type":"TextPart", "value":{"type":"text", "text":7}}),
                "decode_failed",
                "TextPart.text: expected string",
            ),
            (
                json!({"direction":"decode", "ref":["l", ["m", "i"]], "value":[{}, {"SECRET":"SECRET"}]}),
                "decode_failed",
                "value[1]{}: expected integer",
            ),
            (
                json!({"direction":"decode", "type":"ContentPart", "value":{"type":"SECRET"}}),
                "decode_failed",
                "ContentPart: no variant of ContentPart matches",
            ),
            (
                json!({"direction":"decode", "type":"SECRET", "value":{}}),
                "decode_failed",
                "value: unknown wire type",
            ),
            (
                json!({"direction":"go_fields"}),
                "encode_failed",
                "value: missing type graph",
            ),
            (
                json!({"direction":"go_members"}),
                "encode_failed",
                "value: missing members",
            ),
        ] {
            let failure = answer(input);
            assert_eq!(failure["ok"], false);
            assert_eq!(failure["code"], code, "{failure}");
            assert_eq!(failure["cause"], cause, "{failure}");
            assert!(!failure.to_string().contains("SECRET"), "{failure}");
        }
        let nested = json!({"direction":"decode", "type":"AgentRunResponse",
            "value":{"tool_calls_count":"SECRET"}});
        let failure = answer(nested);
        assert!(
            failure["cause"]
                .as_str()
                .unwrap()
                .starts_with("AgentRunResponse.tool_calls_count: "),
            "{failure}"
        );
    }

    #[test]
    fn union_selects_the_rust_variant() {
        let input = json!({"direction":"decode", "type":"ContentPart",
            "value":{"type":"text", "text":7}});
        assert!(normalize(input).is_err());
        let input = json!({"direction":"decode", "type":"ContentPart",
            "value":{"type":"text", "text":"hello"}});
        assert!(normalize(input).is_ok());
    }
}
