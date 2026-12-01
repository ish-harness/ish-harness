//! Deterministic test tools.
use serde_json::Value;

pub fn echo_tool_schema() -> Value {
    serde_json::json!({
        "type": "function",
        "function": {
            "name": "echo",
            "description": "Echo back input",
            "parameters": {
                "type": "object",
                "properties": {
                    "text": { "type": "string" }
                },
                "required": ["text"]
            }
        }
    })
}
