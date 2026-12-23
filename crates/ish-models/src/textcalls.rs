//! Parse tool calls that a model wrote as plain text instead of emitting
//! structured tool calls.
//!
//! Supported layouts: `<tool_call>{json}</tool_call>`, the XML form
//! `<function=NAME><parameter=KEY>VALUE</parameter></function>`, DeepSeek's
//! `tool▁call▁begin` markers and Mistral's `[TOOL_CALLS]` forms. Anything inside
//! a Markdown code block or inline code span is never parsed.

use crate::types::ToolCall;
use serde_json::{Map, Value};

const TOOL_CALL_OPEN: &str = "<tool_call>";
const TOOL_CALL_CLOSE: &str = "</tool_call>";
const FUNCTION_OPEN: &str = "<function=";
const FUNCTION_CLOSE: &str = "</function>";
const PARAMETER_OPEN: &str = "<parameter=";
const PARAMETER_CLOSE: &str = "</parameter>";
const DS_CALLS_BEGIN: &str = "<\u{ff5c}tool\u{2581}calls\u{2581}begin\u{ff5c}>";
const DS_CALLS_END: &str = "<\u{ff5c}tool\u{2581}calls\u{2581}end\u{ff5c}>";
const DS_CALL_BEGIN: &str = "<\u{ff5c}tool\u{2581}call\u{2581}begin\u{ff5c}>";
const DS_CALL_END: &str = "<\u{ff5c}tool\u{2581}call\u{2581}end\u{ff5c}>";
const DS_SEP: &str = "<\u{ff5c}tool\u{2581}sep\u{ff5c}>";
const MISTRAL_OPEN: &str = "[TOOL_CALLS]";
const MISTRAL_ARGS: &str = "[ARGS]";

const F_HERMES: &str = "hermes";
const F_QWEN: &str = "qwen3-coder";
const F_DEEPSEEK: &str = "deepseek";
const F_MISTRAL: &str = "mistral";

/// Tool calls found in a reply.
#[derive(Debug, Clone, PartialEq)]
pub struct TextToolCalls {
    pub calls: Vec<ToolCall>,
    /// the reply text with every parsed tool-call span removed, trimmed
    pub remaining_text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextCallError {
    /// an opening marker with no matching end marker
    Unclosed { format: &'static str },
    /// a payload that is not valid for its format
    Unparseable {
        format: &'static str,
        detail: String,
    },
}

impl TextCallError {
    /// One plain-English sentence telling the model what was wrong and to
    /// resend the call in the structured tool-call form.
    pub fn nudge(&self) -> String {
        match self {
            TextCallError::Unclosed { format } => format!(
                "Your reply contained a {format}-style tool call that was never closed, so it was not run; please resend the call using the structured tool-call form."
            ),
            TextCallError::Unparseable { format, detail } => format!(
                "Your reply contained a {format}-style tool call that could not be read ({detail}), so it was not run; please resend the call using the structured tool-call form."
            ),
        }
    }
}

type Item = Result<(String, Value), TextCallError>;

fn unparseable(format: &'static str, detail: impl Into<String>) -> TextCallError {
    TextCallError::Unparseable {
        format,
        detail: detail.into(),
    }
}

/// Find tool calls written as text. See the module docs for the formats.
///
/// `Ok(None)`: no markers outside code. `Ok(Some)`: at least one valid call
/// (invalid siblings are dropped). `Err`: markers present but no valid call.
pub fn parse_text_tool_calls(
    text: &str,
    tools: &[Value],
) -> Result<Option<TextToolCalls>, TextCallError> {
    let mut spans: Vec<(usize, usize, Vec<Item>)> = Vec::new();
    let mut i = 0;
    while i < text.len() {
        if i == 0 || text.as_bytes()[i - 1] == b'\n' {
            if let Some(end) = skip_fence(text, i) {
                i = end;
                continue;
            }
        }
        let rest = &text[i..];
        if rest.starts_with('`') {
            i = skip_inline_code(text, i);
            continue;
        }
        if let Some((end, items)) = try_marker(text, i, tools) {
            spans.push((i, end, items));
            i = end;
            continue;
        }
        i += rest.chars().next().map_or(1, char::len_utf8);
    }

    let mut calls = Vec::new();
    let mut first_err: Option<TextCallError> = None;
    let mut remaining = String::new();
    let mut cursor = 0;
    for (start, end, items) in spans {
        let mut span_had_call = false;
        for item in items {
            match item {
                Ok((name, arguments)) => {
                    span_had_call = true;
                    calls.push(ToolCall {
                        // unique within the run, like every generated id (`proto::generated_call_id`)
                        id: crate::proto::generated_call_id(),
                        name,
                        arguments,
                    });
                }
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            }
        }
        if span_had_call {
            remaining.push_str(&text[cursor..start]);
            cursor = end;
        }
    }
    remaining.push_str(&text[cursor..]);

    if !calls.is_empty() {
        return Ok(Some(TextToolCalls {
            calls,
            remaining_text: remaining.trim().to_string(),
        }));
    }
    match first_err {
        Some(e) => Err(e),
        None => Ok(None),
    }
}

// ---------------------------------------------------------------- markdown

/// If a fenced code block opens at `i` (a line start), return the index just
/// past its closing fence line (or the text length when unclosed).
fn skip_fence(text: &str, i: usize) -> Option<usize> {
    let (ch, len, line_end) = fence_open(&text[i..])?;
    let mut pos = i + line_end;
    while pos < text.len() {
        pos += 1; // step over the '\n' ending the previous line
        if pos >= text.len() {
            break;
        }
        let line_end = text[pos..].find('\n').map_or(text.len(), |n| pos + n);
        let line = &text[pos..line_end];
        let indent = line.len() - line.trim_start_matches(' ').len();
        let body = &line[indent..];
        if indent <= 3 {
            let run = body.chars().take_while(|&c| c == ch).count();
            if run >= len && body[run..].trim().is_empty() {
                return Some(line_end);
            }
        }
        pos = line_end;
    }
    Some(text.len())
}

/// Returns (fence char, fence length, byte offset of the end of the opening line).
fn fence_open(s: &str) -> Option<(char, usize, usize)> {
    let indent = s.len() - s.trim_start_matches(' ').len();
    if indent > 3 {
        return None;
    }
    let body = &s[indent..];
    let ch = body.chars().next()?;
    if ch != '`' && ch != '~' {
        return None;
    }
    let run = body.chars().take_while(|&c| c == ch).count();
    if run < 3 {
        return None;
    }
    let line_end = s.find('\n').unwrap_or(s.len());
    let info = &s[indent + run..line_end];
    if ch == '`' && info.contains('`') {
        return None;
    }
    Some((ch, run, line_end))
}

/// `i` is at a backtick. Skip a whole inline code span if it is closed by a
/// backtick run of the same length (within the paragraph), else the run alone.
fn skip_inline_code(text: &str, i: usize) -> usize {
    let bytes = text.as_bytes();
    let n = bytes[i..].iter().take_while(|&&b| b == b'`').count();
    let mut p = i + n;
    while p < bytes.len() {
        if bytes[p] == b'`' {
            let m = bytes[p..].iter().take_while(|&&b| b == b'`').count();
            if m == n {
                return p + m;
            }
            p += m;
        } else if bytes[p] == b'\n' && blank_line_follows(&bytes[p + 1..]) {
            break;
        } else {
            p += 1;
        }
    }
    i + n
}

fn blank_line_follows(rest: &[u8]) -> bool {
    for &b in rest {
        match b {
            b'\n' => return true,
            b' ' | b'\t' | b'\r' => {}
            _ => return false,
        }
    }
    false
}

// ----------------------------------------------------------------- markers

/// If a tool-call marker starts at `i`, return (end of consumed span, items).
/// On an error with no usable end the span end is just past the opening marker
/// so scanning continues inside the remainder.
fn try_marker(text: &str, i: usize, tools: &[Value]) -> Option<(usize, Vec<Item>)> {
    let rest = &text[i..];
    if rest.starts_with(TOOL_CALL_OPEN) {
        Some(hermes_block(text, i, tools))
    } else if rest.starts_with(FUNCTION_OPEN) {
        let (item, end) = parse_function(text, i, tools);
        let end = if item.is_err() {
            i + FUNCTION_OPEN.len()
        } else {
            end
        };
        Some((end, vec![item]))
    } else if rest.starts_with(DS_CALLS_BEGIN) {
        Some(deepseek_wrapper(text, i))
    } else if rest.starts_with(DS_CALL_BEGIN) {
        let (end, item) = deepseek_call(text, i);
        Some((end, vec![item]))
    } else if rest.starts_with(MISTRAL_OPEN) {
        Some(mistral(text, i))
    } else {
        None
    }
}

// ------------------------------------------------------ shared JSON helpers

fn normalize_args(v: Value) -> Result<Value, String> {
    match v {
        Value::Object(_) => Ok(v),
        Value::Null => Ok(Value::Object(Map::new())),
        Value::String(s) => {
            if s.trim().is_empty() {
                return Ok(Value::Object(Map::new()));
            }
            match serde_json::from_str::<Value>(&s) {
                Ok(o @ Value::Object(_)) => Ok(o),
                Ok(_) => Err("arguments string is not a JSON object".into()),
                Err(e) => Err(format!("arguments string is not valid JSON: {e}")),
            }
        }
        _ => Err("arguments must be a JSON object".into()),
    }
}

fn normalize_call(v: &Value, format: &'static str) -> Item {
    let obj = v
        .as_object()
        .ok_or_else(|| unparseable(format, "call is not a JSON object"))?;
    let obj = match (
        obj.get("name"),
        obj.get("function").and_then(Value::as_object),
    ) {
        (None, Some(inner)) => inner,
        _ => obj,
    };
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .ok_or_else(|| unparseable(format, "missing tool name"))?;
    let args = obj
        .get("arguments")
        .or_else(|| obj.get("parameters"))
        .cloned()
        .unwrap_or(Value::Null);
    let args = normalize_args(args).map_err(|d| unparseable(format, d))?;
    Ok((name.to_string(), args))
}

fn items_from_json(v: &Value, format: &'static str) -> Vec<Item> {
    match v {
        Value::Array(a) if a.is_empty() => vec![Err(unparseable(format, "empty call list"))],
        Value::Array(a) => a.iter().map(|e| normalize_call(e, format)).collect(),
        other => vec![normalize_call(other, format)],
    }
}

/// Parse the first JSON value in `s` (which must start at it); returns the
/// value and the number of bytes consumed.
fn first_json(s: &str) -> Result<(Value, usize), serde_json::Error> {
    let mut it = serde_json::Deserializer::from_str(s).into_iter::<Value>();
    match it.next() {
        Some(Ok(v)) => Ok((v, it.byte_offset())),
        Some(Err(e)) => Err(e),
        None => Err(serde_json::from_str::<Value>("").unwrap_err()),
    }
}

fn json_error(format: &'static str, e: serde_json::Error) -> TextCallError {
    if e.is_eof() {
        TextCallError::Unclosed { format }
    } else {
        unparseable(format, format!("invalid JSON: {e}"))
    }
}

// ------------------------------------------------- <tool_call> (JSON / XML)

fn hermes_block(text: &str, i: usize, tools: &[Value]) -> (usize, Vec<Item>) {
    let body_start = i + TOOL_CALL_OPEN.len();
    let looks_xml = text[body_start..].trim_start().starts_with(FUNCTION_OPEN);
    let Some(rel) = text[body_start..].find(TOOL_CALL_CLOSE) else {
        let format = if looks_xml { F_QWEN } else { F_HERMES };
        return (body_start, vec![Err(TextCallError::Unclosed { format })]);
    };
    let inner = &text[body_start..body_start + rel];
    let end = body_start + rel + TOOL_CALL_CLOSE.len();
    let inner_trim = inner.trim();
    if inner_trim.starts_with(FUNCTION_OPEN) {
        return (end, parse_functions(inner_trim, tools));
    }
    let items = match serde_json::from_str::<Value>(inner_trim) {
        Ok(v) => items_from_json(&v, F_HERMES),
        Err(e) => vec![Err(unparseable(F_HERMES, format!("invalid JSON: {e}")))],
    };
    (end, items)
}

fn parse_functions(s: &str, tools: &[Value]) -> Vec<Item> {
    let mut items = Vec::new();
    let mut pos = 0;
    loop {
        let t = s[pos..].trim_start();
        pos = s.len() - t.len();
        if t.is_empty() {
            break;
        }
        if !t.starts_with(FUNCTION_OPEN) {
            items.push(Err(unparseable(
                F_QWEN,
                "unexpected text between functions",
            )));
            break;
        }
        let (item, end) = parse_function(s, pos, tools);
        let failed = item.is_err();
        items.push(item);
        if failed {
            break;
        }
        pos = end;
    }
    items
}

/// Parse `<function=NAME>…</function>` starting at `pos` of `s`.
fn parse_function(s: &str, pos: usize, tools: &[Value]) -> (Item, usize) {
    let name_start = pos + FUNCTION_OPEN.len();
    let Some(gt) = s[name_start..].find('>') else {
        return (
            Err(unparseable(F_QWEN, "function tag has no closing '>'")),
            s.len(),
        );
    };
    let name = s[name_start..name_start + gt].trim();
    let mut p = name_start + gt + 1;
    if name.is_empty() {
        return (Err(unparseable(F_QWEN, "function has no name")), p);
    }
    let mut args = Map::new();
    loop {
        let t = s[p..].trim_start();
        p = s.len() - t.len();
        if t.starts_with(FUNCTION_CLOSE) {
            p += FUNCTION_CLOSE.len();
            break;
        } else if t.starts_with(PARAMETER_OPEN) {
            let ks = p + PARAMETER_OPEN.len();
            let Some(kgt) = s[ks..].find('>') else {
                return (
                    Err(unparseable(F_QWEN, "parameter tag has no closing '>'")),
                    s.len(),
                );
            };
            let key = s[ks..ks + kgt].trim();
            let vs = ks + kgt + 1;
            let Some(vrel) = s[vs..].find(PARAMETER_CLOSE) else {
                return (Err(TextCallError::Unclosed { format: F_QWEN }), s.len());
            };
            if key.is_empty() {
                return (Err(unparseable(F_QWEN, "parameter has no name")), vs);
            }
            let raw = &s[vs..vs + vrel];
            let raw = raw
                .strip_prefix("\r\n")
                .or_else(|| raw.strip_prefix('\n'))
                .unwrap_or(raw);
            let raw = raw
                .strip_suffix("\r\n")
                .or_else(|| raw.strip_suffix('\n'))
                .unwrap_or(raw);
            args.insert(key.to_string(), typed_value(tools, name, key, raw));
            p = vs + vrel + PARAMETER_CLOSE.len();
        } else if t.is_empty() {
            return (Err(TextCallError::Unclosed { format: F_QWEN }), s.len());
        } else {
            return (
                Err(unparseable(F_QWEN, "unexpected text inside function")),
                p,
            );
        }
    }
    (Ok((name.to_string(), Value::Object(args))), p)
}

fn param_type(tools: &[Value], fname: &str, key: &str) -> Option<String> {
    for t in tools {
        let f = t.get("function").unwrap_or(t);
        if f.get("name").and_then(Value::as_str) != Some(fname) {
            continue;
        }
        let ty = f
            .get("parameters")?
            .get("properties")?
            .get(key)?
            .get("type")?;
        return match ty {
            Value::String(s) => Some(s.clone()),
            Value::Array(a) => a
                .iter()
                .filter_map(Value::as_str)
                .find(|s| *s != "null")
                .map(str::to_string),
            _ => None,
        };
    }
    None
}

fn typed_value(tools: &[Value], fname: &str, key: &str, raw: &str) -> Value {
    let as_string = || Value::String(raw.to_string());
    let t = raw.trim();
    match param_type(tools, fname, key).as_deref() {
        Some("string") => as_string(),
        Some("integer") => t
            .parse::<i64>()
            .map(Value::from)
            .or_else(|_| t.parse::<u64>().map(Value::from))
            .unwrap_or_else(|_| as_string()),
        Some("number") => t
            .parse::<i64>()
            .map(Value::from)
            .or_else(|_| t.parse::<u64>().map(Value::from))
            .ok()
            .or_else(|| {
                t.parse::<f64>()
                    .ok()
                    .and_then(serde_json::Number::from_f64)
                    .map(Value::Number)
            })
            .unwrap_or_else(as_string),
        Some("boolean") => match t {
            "true" => Value::Bool(true),
            "false" => Value::Bool(false),
            _ => as_string(),
        },
        Some("object") => match serde_json::from_str::<Value>(t) {
            Ok(v @ Value::Object(_)) => v,
            _ => as_string(),
        },
        Some("array") => match serde_json::from_str::<Value>(t) {
            Ok(v @ Value::Array(_)) => v,
            _ => as_string(),
        },
        _ => {
            if t.starts_with('{') || t.starts_with('[') || matches!(t, "true" | "false" | "null") {
                serde_json::from_str(t).unwrap_or_else(|_| as_string())
            } else {
                as_string()
            }
        }
    }
}

// ---------------------------------------------------------------- DeepSeek

fn deepseek_wrapper(text: &str, i: usize) -> (usize, Vec<Item>) {
    let mut p = i + DS_CALLS_BEGIN.len();
    let mut items = Vec::new();
    loop {
        let t = text[p..].trim_start();
        p = text.len() - t.len();
        if !t.starts_with(DS_CALL_BEGIN) {
            break;
        }
        let (end, item) = deepseek_call(text, p);
        let failed = item.is_err();
        items.push(item);
        p = end;
        if failed {
            break;
        }
    }
    if text[p..].starts_with(DS_CALLS_END) {
        p += DS_CALLS_END.len();
    } else if items.is_empty() {
        return (
            i + DS_CALLS_BEGIN.len(),
            vec![Err(TextCallError::Unclosed { format: F_DEEPSEEK })],
        );
    }
    (p, items)
}

fn deepseek_call(text: &str, i: usize) -> (usize, Item) {
    let body_start = i + DS_CALL_BEGIN.len();
    let Some(rel) = text[body_start..].find(DS_CALL_END) else {
        return (
            body_start,
            Err(TextCallError::Unclosed { format: F_DEEPSEEK }),
        );
    };
    let inner = &text[body_start..body_start + rel];
    (body_start + rel + DS_CALL_END.len(), deepseek_inner(inner))
}

fn deepseek_inner(inner: &str) -> Item {
    let Some((a, b)) = inner.split_once(DS_SEP) else {
        return Err(unparseable(F_DEEPSEEK, "missing tool separator"));
    };
    let a = a.trim();
    let (name, args) = if a == "function" {
        match b.trim_start().split_once('\n') {
            Some((n, r)) => (n.trim(), r),
            None => (b.trim(), ""),
        }
    } else {
        (a, b)
    };
    if name.is_empty() {
        return Err(unparseable(F_DEEPSEEK, "missing tool name"));
    }
    let mut args = args.trim();
    if args.starts_with("```") {
        args = args.find('\n').map_or("", |n| &args[n + 1..]).trim_end();
        args = args.strip_suffix("```").unwrap_or(args);
        args = args.trim();
    }
    let value = if args.is_empty() {
        Value::Null
    } else {
        serde_json::from_str::<Value>(args)
            .map_err(|e| unparseable(F_DEEPSEEK, format!("invalid JSON arguments: {e}")))?
    };
    let value = normalize_args(value).map_err(|d| unparseable(F_DEEPSEEK, d))?;
    Ok((name.to_string(), value))
}

// ----------------------------------------------------------------- Mistral

fn mistral(text: &str, i: usize) -> (usize, Vec<Item>) {
    let after = i + MISTRAL_OPEN.len();
    let t = text[after..].trim_start();
    let p = text.len() - t.len();
    let fail = |e: TextCallError| (after, vec![Err(e)]);
    if t.starts_with('[') {
        return match first_json(t) {
            Ok((v, n)) => (p + n, items_from_json(&v, F_MISTRAL)),
            Err(e) => fail(json_error(F_MISTRAL, e)),
        };
    }
    let bad = || {
        unparseable(
            F_MISTRAL,
            "expected a JSON array or name[ARGS]{...} after the marker",
        )
    };
    let Some(apos) = t.find(MISTRAL_ARGS) else {
        return fail(bad());
    };
    let name = t[..apos].trim();
    if name.is_empty() || name.contains(char::is_whitespace) {
        return fail(bad());
    }
    let a = &t[apos + MISTRAL_ARGS.len()..];
    let a_trim = a.trim_start();
    let consumed_ws = a.len() - a_trim.len();
    match first_json(a_trim) {
        Ok((v, n)) => match normalize_args(v) {
            Ok(args) => (
                p + apos + MISTRAL_ARGS.len() + consumed_ws + n,
                vec![Ok((name.to_string(), args))],
            ),
            Err(d) => fail(unparseable(F_MISTRAL, d)),
        },
        Err(e) => fail(json_error(F_MISTRAL, e)),
    }
}

// ------------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const HERMES: &str =
        r#"<tool_call>{"name":"get_weather","arguments":{"city":"Paris"}}</tool_call>"#;

    fn parse_ok(text: &str) -> TextToolCalls {
        parse_text_tool_calls(text, &[])
            .unwrap()
            .expect("expected calls")
    }

    fn schema() -> Vec<Value> {
        vec![
            json!({"type":"function","function":{"name":"run","description":"d","parameters":{
            "type":"object","properties":{
                "count":{"type":"integer"},"ratio":{"type":"number"},"flag":{"type":"boolean"},
                "opts":{"type":"object"},"items":{"type":"array"},"label":{"type":"string"}}}}}),
        ]
    }

    #[test]
    fn hermes_json_object_arguments() {
        let r = parse_ok(HERMES);
        assert_eq!(r.calls.len(), 1);
        assert!(is_generated_id(&r.calls[0].id), "{}", r.calls[0].id);
        assert_eq!(r.calls[0].name, "get_weather");
        assert_eq!(r.calls[0].arguments, json!({"city":"Paris"}));
        assert_eq!(r.remaining_text, "");
    }

    #[test]
    fn hermes_two_calls_in_one_reply_get_ids_that_never_repeat() {
        let t =
            format!("{HERMES}\n<tool_call>\n  {{\"name\":\"b\",\"arguments\":{{}}}}\n</tool_call>");
        let r = parse_ok(&t);
        assert_eq!(r.calls.len(), 2);
        assert_eq!(r.calls[1].name, "b");
        // the same reply parsed again (a later turn) gets new ids too
        let again = parse_ok(&t);
        let mut ids: Vec<&str> = r
            .calls
            .iter()
            .chain(&again.calls)
            .map(|c| c.id.as_str())
            .collect();
        assert!(ids.iter().all(|id| is_generated_id(id)), "{ids:?}");
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), 4);
    }

    fn is_generated_id(id: &str) -> bool {
        id.strip_prefix("call_").is_some_and(|rest| {
            rest.len() == 24 && rest.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
    }

    #[test]
    fn hermes_arguments_as_json_string_and_parameters_key() {
        let t = r#"<tool_call>{"name":"x","arguments":"{\"a\":1}"}</tool_call>
<tool_call>{"name":"y","parameters":{"b":2}}</tool_call>"#;
        let r = parse_ok(t);
        assert_eq!(r.calls[0].arguments, json!({"a":1}));
        assert_eq!(r.calls[1].arguments, json!({"b":2}));
    }

    #[test]
    fn remaining_text_keeps_prose_before_and_after() {
        let t = format!("Let me check.\n{HERMES}\nDone.");
        let r = parse_ok(&t);
        assert!(r.remaining_text.starts_with("Let me check."));
        assert!(r.remaining_text.ends_with("Done."));
        assert!(!r.remaining_text.contains("tool_call"));
    }

    #[test]
    fn qwen_coder_xml_without_schema_keeps_strings_and_parses_json_like() {
        let t = "<tool_call>\n<function=run>\n<parameter=path>\n/tmp/a b.txt\n</parameter>\n<parameter=n>\n5\n</parameter>\n<parameter=obj>\n{\"k\": 1}\n</parameter>\n<parameter=on>\ntrue\n</parameter>\n</function>\n</tool_call>";
        let r = parse_ok(t);
        assert_eq!(r.calls[0].name, "run");
        assert_eq!(
            r.calls[0].arguments,
            json!({"path":"/tmp/a b.txt","n":"5","obj":{"k":1},"on":true})
        );
    }

    #[test]
    fn qwen_coder_xml_with_schema_types_values() {
        let t = "<tool_call>\n<function=run>\n<parameter=count>\n42\n</parameter>\n<parameter=ratio>\n1.5\n</parameter>\n<parameter=flag>\nfalse\n</parameter>\n<parameter=opts>\n{\"a\":[1]}\n</parameter>\n<parameter=items>\n[1,2]\n</parameter>\n<parameter=label>\n123\n</parameter>\n<parameter=other>\n7\n</parameter>\n</function>\n</tool_call>";
        let r = parse_text_tool_calls(t, &schema()).unwrap().unwrap();
        assert_eq!(
            r.calls[0].arguments,
            json!({"count":42,"ratio":1.5,"flag":false,"opts":{"a":[1]},"items":[1,2],"label":"123","other":"7"})
        );
    }

    #[test]
    fn qwen_coder_strips_only_one_newline_each_side() {
        let t = "<function=w><parameter=body>\n\n  indented\n\n</parameter></function>";
        let r = parse_ok(t);
        assert_eq!(r.calls[0].arguments, json!({"body":"\n  indented\n"}));
    }

    #[test]
    fn qwen_coder_bare_function_without_wrapper() {
        let r = parse_ok(
            "ok <function=ping><parameter=host>\nexample.org\n</parameter></function> bye",
        );
        assert_eq!(r.calls[0].name, "ping");
        assert_eq!(r.calls[0].arguments, json!({"host":"example.org"}));
        assert_eq!(r.remaining_text, "ok  bye");
    }

    #[test]
    fn qwen_coder_function_with_no_parameters() {
        let r = parse_ok("<tool_call><function=now></function></tool_call>");
        assert_eq!(r.calls[0].arguments, json!({}));
    }

    #[test]
    fn deepseek_v3_with_json_fence_and_wrapper() {
        let t = "Sure.<｜tool▁calls▁begin｜><｜tool▁call▁begin｜>function<｜tool▁sep｜>get_weather\n```json\n{\"city\": \"Paris\"}\n```<｜tool▁call▁end｜><｜tool▁call▁begin｜>function<｜tool▁sep｜>other\n```json\n{}\n```<｜tool▁call▁end｜><｜tool▁calls▁end｜>";
        let r = parse_ok(t);
        assert_eq!(r.calls.len(), 2);
        assert_eq!(r.calls[0].name, "get_weather");
        assert_eq!(r.calls[0].arguments, json!({"city":"Paris"}));
        assert_eq!(r.calls[1].name, "other");
        assert_eq!(r.remaining_text, "Sure.");
    }

    #[test]
    fn deepseek_v31_format_and_missing_wrapper() {
        let t =
            "<｜tool▁call▁begin｜>get_weather<｜tool▁sep｜>{\"city\":\"Paris\"}<｜tool▁call▁end｜>";
        let r = parse_ok(t);
        assert_eq!(r.calls[0].name, "get_weather");
        assert_eq!(r.calls[0].arguments, json!({"city":"Paris"}));
        let w = format!("<｜tool▁calls▁begin｜>{t}<｜tool▁calls▁end｜>");
        assert_eq!(parse_ok(&w).calls.len(), 1);
    }

    #[test]
    fn deepseek_unclosed_call_is_unclosed_error() {
        let t = "<｜tool▁call▁begin｜>f<｜tool▁sep｜>{}";
        assert_eq!(
            parse_text_tool_calls(t, &[]).unwrap_err(),
            TextCallError::Unclosed { format: "deepseek" }
        );
    }

    #[test]
    fn mistral_json_array_with_trailing_text() {
        let t = r#"[TOOL_CALLS][{"name":"a","arguments":{"x":1}}, {"name":"b","arguments":{}}] and some more"#;
        let r = parse_ok(t);
        assert_eq!(r.calls.len(), 2);
        assert_eq!(r.calls[0].arguments, json!({"x":1}));
        assert_eq!(r.calls[1].name, "b");
        assert_eq!(r.remaining_text, "and some more");
    }

    #[test]
    fn mistral_name_args_form_repeatable() {
        let t = r#"[TOOL_CALLS]first[ARGS]{"p":"q"}[TOOL_CALLS]second[ARGS]{"n":2}"#;
        let r = parse_ok(t);
        assert_eq!(r.calls.len(), 2);
        assert_eq!(r.calls[0].name, "first");
        assert_eq!(r.calls[0].arguments, json!({"p":"q"}));
        assert_eq!(r.calls[1].name, "second");
        assert_eq!(r.calls[1].arguments, json!({"n":2}));
        assert_eq!(r.remaining_text, "");
    }

    #[test]
    fn mistral_unclosed_array_is_unclosed_error() {
        let e = parse_text_tool_calls(r#"[TOOL_CALLS][{"name":"a""#, &[]).unwrap_err();
        assert_eq!(e, TextCallError::Unclosed { format: "mistral" });
    }

    #[test]
    fn code_fences_inline_code_and_unclosed_fence_are_never_parsed() {
        let cases = [
            format!("```\n{HERMES}\n```"),
            format!("```json\n{HERMES}\n```"),
            format!("~~~\n{HERMES}\n~~~"),
            format!("intro\n```\n{HERMES}\nno closing fence"),
            format!("use `{HERMES}` like so"),
            format!("use ``a `{HERMES}` b`` like so"),
            "```\n<function=x><parameter=a>\n1\n</parameter></function>\n```".to_string(),
            "~~~\n[TOOL_CALLS][{\"name\":\"a\",\"arguments\":{}}]\n~~~".to_string(),
            "`<｜tool▁call▁begin｜>f<｜tool▁sep｜>{}<｜tool▁call▁end｜>`".to_string(),
            "```\n<tool_call>{\"name\":\"a\"\n```".to_string(),
            "`<tool_call>` is the marker".to_string(),
        ];
        for c in cases {
            assert!(
                parse_text_tool_calls(&c, &[]).unwrap().is_none(),
                "case: {c}"
            );
        }
    }

    #[test]
    fn call_after_a_closed_code_block_is_still_parsed() {
        let t = format!("```\ncode\n```\n{HERMES}");
        let r = parse_ok(&t);
        assert_eq!(r.calls.len(), 1);
        assert!(r.remaining_text.contains("code"));
    }

    #[test]
    fn markers_in_prose_are_parsed() {
        let t = format!("I will call it: {HERMES} thanks");
        assert_eq!(parse_ok(&t).calls.len(), 1);
    }

    #[test]
    fn unclosed_tool_call_is_error_with_nonempty_nudge() {
        let e = parse_text_tool_calls(r#"<tool_call>{"name":"a""#, &[]).unwrap_err();
        assert!(matches!(e, TextCallError::Unclosed { .. }));
        assert!(!e.nudge().is_empty());
    }

    #[test]
    fn broken_payload_is_unparseable_error() {
        let e = parse_text_tool_calls("<tool_call>{broken</tool_call>", &[]).unwrap_err();
        assert!(matches!(e, TextCallError::Unparseable { .. }));
        assert!(e.nudge().contains("resend"));
    }

    #[test]
    fn missing_name_and_nameless_function_are_unparseable() {
        let e =
            parse_text_tool_calls(r#"<tool_call>{"arguments":{}}</tool_call>"#, &[]).unwrap_err();
        assert!(matches!(e, TextCallError::Unparseable { .. }));
        let e = parse_text_tool_calls("<function=></function>", &[]).unwrap_err();
        assert!(matches!(e, TextCallError::Unparseable { .. }));
    }

    #[test]
    fn one_valid_and_one_broken_returns_the_valid_call() {
        let t = format!("<tool_call>{{broken</tool_call>\n{HERMES}");
        let r = parse_ok(&t);
        assert_eq!(r.calls.len(), 1);
        assert_eq!(r.calls[0].name, "get_weather");
        let t = format!("{HERMES}\n<tool_call>{{\"name\":\"zz\"");
        assert_eq!(parse_ok(&t).calls.len(), 1);
    }

    #[test]
    fn unknown_tool_names_are_still_returned() {
        let r = parse_text_tool_calls(HERMES, &schema()).unwrap().unwrap();
        assert_eq!(r.calls[0].name, "get_weather");
    }

    #[test]
    fn empty_and_plain_text_have_no_calls() {
        assert!(parse_text_tool_calls("", &[]).unwrap().is_none());
        assert!(parse_text_tool_calls("Just a normal answer.", &[])
            .unwrap()
            .is_none());
        assert!(parse_text_tool_calls("a [list] of <tags> and `code`", &[])
            .unwrap()
            .is_none());
    }

    #[test]
    fn multibyte_text_around_markers_is_safe() {
        let t = format!("héllo 日本語 🎉 {HERMES} 終わり ✓");
        let r = parse_ok(&t);
        assert_eq!(r.calls.len(), 1);
        assert!(r.remaining_text.starts_with("héllo 日本語 🎉"));
        assert!(r.remaining_text.ends_with("終わり ✓"));
        let t = "日本`語`<tool_call>{\"name\":\"a\",\"arguments\":{\"q\":\"日本\"}}</tool_call>終";
        let r = parse_ok(t);
        assert_eq!(r.calls[0].arguments, json!({"q":"日本"}));
        assert_eq!(r.remaining_text, "日本`語`終");
        assert!(parse_text_tool_calls("日本 `<tool_call>` 語 ``", &[])
            .unwrap()
            .is_none());
        assert!(parse_text_tool_calls("é<tool_call>日", &[]).is_err());
        assert!(parse_text_tool_calls("[TOOL_CALLS]日本", &[]).is_err());
    }

    #[test]
    fn nudges_mention_resending_and_no_vendor_names() {
        let a = TextCallError::Unclosed { format: "hermes" }.nudge();
        let b = TextCallError::Unparseable {
            format: "mistral",
            detail: "x".into(),
        }
        .nudge();
        for n in [a, b] {
            assert!(n.contains("resend") && n.contains("structured"));
        }
    }
}
