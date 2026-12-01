use crate::types::ToolCall;
use serde_json::{json, Value};

use super::{anthropic_prompt_tokens, gemini_completion_tokens};

pub(super) type ParsedProviderContent = (String, Vec<ToolCall>, u64, u64);

/// Parse the non-streaming Anthropic content and token usage fields.
///
/// Defaults and malformed-field handling intentionally match the historical
/// `ProviderModel` parser so extracting the provider adapter does not change
/// response semantics.
pub(super) fn parse_anthropic_response(value: &Value) -> ParsedProviderContent {
    let blocks = value
        .get("content")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let text = blocks
        .iter()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n");
    let calls = blocks
        .iter()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"))
        .map(|block| ToolCall {
            id: block
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            name: block
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            arguments: block.get("input").cloned().unwrap_or(json!({})),
        })
        .collect();
    let prompt_tokens = value
        .get("usage")
        .and_then(anthropic_prompt_tokens)
        .unwrap_or(0);
    let completion_tokens = value
        .pointer("/usage/output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    (text, calls, prompt_tokens, completion_tokens)
}

/// Parse the non-streaming Gemini candidate and token usage fields.
pub(super) fn parse_gemini_response(value: &Value) -> ParsedProviderContent {
    let parts = value
        .pointer("/candidates/0/content/parts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let text = parts
        .iter()
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n");
    let calls = parts
        .iter()
        .filter_map(|part| part.get("functionCall"))
        .enumerate()
        .map(|(index, function)| ToolCall {
            id: format!("call_{index}"),
            name: function
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            arguments: function.get("args").cloned().unwrap_or(json!({})),
        })
        .collect();
    let prompt_tokens = value
        .pointer("/usageMetadata/promptTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let completion_tokens = value
        .get("usageMetadata")
        .and_then(gemini_completion_tokens)
        .unwrap_or(0);
    (text, calls, prompt_tokens, completion_tokens)
}

#[cfg(test)]
mod tests {
    use super::{parse_anthropic_response, parse_gemini_response};
    use serde_json::json;

    #[test]
    fn anthropic_nonstream_parser_preserves_text_tool_and_usage_semantics() {
        let parsed = parse_anthropic_response(&json!({
            "content": [
                {"type":"text", "text":"hello"},
                {"type":"tool_use", "id":"tool-1", "name":"lookup", "input":{"id":7}},
                {"type":"text", "text":"world"}
            ],
            "usage": {
                "input_tokens": 12,
                "cache_read_input_tokens": 3,
                "cache_creation_input_tokens": 2,
                "output_tokens": 4
            }
        }));
        assert_eq!(parsed.0, "hello\nworld");
        assert_eq!(parsed.1.len(), 1);
        assert_eq!(parsed.1[0].id, "tool-1");
        assert_eq!(parsed.1[0].name, "lookup");
        assert_eq!(parsed.1[0].arguments, json!({"id":7}));
        assert_eq!(parsed.2, 17);
        assert_eq!(parsed.3, 4);
    }

    #[test]
    fn gemini_nonstream_parser_preserves_text_tool_and_usage_semantics() {
        let parsed = parse_gemini_response(&json!({
            "candidates": [{"content": {"parts": [
                {"text":"hello"},
                {"functionCall":{"name":"lookup", "args":{"id":7}}},
                {"text":"world"}
            ]}}],
            "usageMetadata": {
                "promptTokenCount": 12,
                "candidatesTokenCount": 4,
                "thoughtsTokenCount": 2
            }
        }));
        assert_eq!(parsed.0, "hello\nworld");
        assert_eq!(parsed.1.len(), 1);
        assert_eq!(parsed.1[0].id, "call_0");
        assert_eq!(parsed.1[0].name, "lookup");
        assert_eq!(parsed.1[0].arguments, json!({"id":7}));
        assert_eq!(parsed.2, 12);
        assert_eq!(parsed.3, 6);
    }
}
