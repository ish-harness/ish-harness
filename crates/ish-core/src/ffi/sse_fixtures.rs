//! Streamed replies for the loopback model servers the tests use: an agent run or `model.generate` asks the provider for
//! a stream, so a fixture answers with server-sent events, each reply a complete HTTP response.

use serde_json::json;

fn http(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    )
}

/// A Chat Completions reply with `content` and its token counts.
pub(crate) fn chat_reply(content: &str, prompt_tokens: u64, completion_tokens: u64) -> String {
    let text =
        json!({"choices": [{"index": 0, "delta": {"role": "assistant", "content": content}}]});
    let done = json!({
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": prompt_tokens, "completion_tokens": completion_tokens,
                  "total_tokens": prompt_tokens + completion_tokens}
    });
    http(&format!("data: {text}\n\ndata: {done}\n\ndata: [DONE]\n\n"))
}

/// A Chat Completions reply that calls the tool `name` with `arguments`.
pub(crate) fn chat_tool_call_reply(name: &str, arguments: &serde_json::Value) -> String {
    let call = json!({"choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": [
        {"index": 0, "id": "call_1", "type": "function",
         "function": {"name": name, "arguments": arguments.to_string()}}]}}]});
    let done = json!({
        "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
        "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}
    });
    http(&format!("data: {call}\n\ndata: {done}\n\ndata: [DONE]\n\n"))
}

/// An Anthropic Messages reply with `text` and its token counts.
pub(crate) fn anthropic_reply(text: &str, input_tokens: u64, output_tokens: u64) -> String {
    let events = [
        (
            "message_start",
            json!({"type": "message_start", "message": {"id": "msg_test", "role": "assistant",
                   "usage": {"input_tokens": input_tokens, "output_tokens": 0}}}),
        ),
        (
            "content_block_start",
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        ),
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
        ),
        (
            "content_block_stop",
            json!({"type": "content_block_stop", "index": 0}),
        ),
        (
            "message_delta",
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"},
                   "usage": {"output_tokens": output_tokens}}),
        ),
        ("message_stop", json!({"type": "message_stop"})),
    ];
    let body: String = events
        .iter()
        .map(|(name, data)| format!("event: {name}\ndata: {data}\n\n"))
        .collect();
    http(&body)
}
