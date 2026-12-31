//! The shape every history must have before it is sent to a model, stored or returned.
//!
//! Each provider pairs an assistant message's tool calls with their results, and rejects a request
//! that breaks the pairing:
//! - OpenAI Chat Completions: every `tool_calls[i].id` must be answered by a `tool` message with that
//!   `tool_call_id` before the next non-tool message, and a `tool` message must answer a call of the
//!   assistant message right before its block.
//! - OpenAI Responses: every `function_call` item needs a `function_call_output` with its `call_id`,
//!   and an output needs its call.
//! - Anthropic Messages: every `tool_use` block must be answered by a `tool_result` block in the very
//!   next (user) message, and a `tool_result` must name a `tool_use` of the message before it.
//! - Gemini: the `functionResponse` parts that follow a model turn's `functionCall` parts are paired
//!   with them by position and name, so their number and order must match the calls.
//!
//! One rule satisfies all four, and it is the rule the engine keeps: the calls of an assistant
//! message are followed directly by one tool message per call, in the order of the calls, and a tool
//! message appears nowhere else.

use crate::types::ChatMessage;

/// The result a call gets when the run stopped (it was cancelled, or ended early) before the call
/// finished.
pub(crate) const UNFINISHED_CALL_RESULT: &str =
    "The call was cancelled before it finished: it may not \
     have run, or may have run in part or in full. Check its effects before you rely on them.";

/// [`UNFINISHED_CALL_RESULT`] for a call that ended as `status` says (`cancelled`, `failed` or
/// `interrupted`): the client and the model read the same words.
pub(crate) fn unfinished_call_result(status: &str) -> String {
    let how = match status {
        "failed" => "failed".to_string(),
        other => format!("was {other}"),
    };
    UNFINISHED_CALL_RESULT.replacen("was cancelled", &how, 1)
}

/// Whether a run with `system_prompt` puts it before a history that starts with `first`.
pub(crate) fn lacks_system(first: Option<&ChatMessage>, system_prompt: Option<&str>) -> bool {
    system_prompt.is_some_and(|prompt| !prompt.is_empty())
        && first.is_none_or(|message| message.role != "system")
}

fn calls_of(message: &ChatMessage) -> &[crate::types::ToolCall] {
    if message.role == "assistant" {
        message.tool_calls.as_deref().unwrap_or_default()
    } else {
        &[]
    }
}

/// Check that every tool call of `history` has exactly one result, right after its assistant
/// message and in the order of the calls, and that every tool message answers such a call. The
/// error names the first message that breaks the rule.
pub(crate) fn check_tool_pairing(history: &[ChatMessage]) -> Result<(), String> {
    let mut index = 0;
    while index < history.len() {
        let message = &history[index];
        if message.role == "tool" {
            return Err(format!(
                "message {index} is a tool result (tool_call_id {:?}) that does not follow the \
                 assistant message whose call it answers",
                message.tool_call_id.as_deref().unwrap_or("")
            ));
        }
        let calls = calls_of(message);
        let assistant_index = index;
        index += 1;
        let mut seen = std::collections::HashSet::new();
        for call in calls {
            if call.id.is_empty() {
                return Err(format!(
                    "message {assistant_index} has a tool call ('{}') with an empty id",
                    call.name
                ));
            }
            if !seen.insert(call.id.as_str()) {
                return Err(format!(
                    "message {assistant_index} has two tool calls with the id '{}'",
                    call.id
                ));
            }
        }
        for call in calls {
            match history.get(index) {
                Some(result)
                    if result.role == "tool"
                        && result.tool_call_id.as_deref() == Some(call.id.as_str()) =>
                {
                    index += 1;
                }
                Some(other) if other.role == "tool" => {
                    return Err(format!(
                        "message {index} answers tool call {:?}, but the next call to answer is \
                         '{}' (id '{}') of message {assistant_index}: each call needs exactly one \
                         result, in the order of the calls",
                        other.tool_call_id.as_deref().unwrap_or(""),
                        call.name,
                        call.id
                    ));
                }
                _ => {
                    return Err(format!(
                        "tool call '{}' (id '{}') of message {assistant_index} has no result: each \
                         call needs a tool message right after its assistant message",
                        call.name, call.id
                    ));
                }
            }
        }
    }
    Ok(())
}

pub(crate) use ish_data_plane::types::object_arguments;

/// Give every call of the history a result: the results a reply has keep their text and move into
/// the order of its calls, and a call with none gets [`UNFINISHED_CALL_RESULT`]. Other messages
/// stay after them. Every exit of a run passes through here, and every stored history that is
/// loaded, so a returned, stored or sent history never holds a call without its result.
pub(crate) fn answer_open_calls(history: &mut Vec<ChatMessage>) {
    let replies: Vec<usize> = (0..history.len())
        .filter(|&index| !calls_of(&history[index]).is_empty())
        .collect();
    // From the last reply on, so what is added never moves a reply still to be looked at.
    for reply in replies.into_iter().rev() {
        let next = (reply + 1..history.len())
            .find(|&index| !calls_of(&history[index]).is_empty())
            .unwrap_or(history.len());
        let later = history.split_off(next);
        answer_calls_of(history, reply);
        history.extend(later);
    }
}

/// [`answer_open_calls`] for the reply at `assistant_index`, the last one of `history` with calls.
fn answer_calls_of(history: &mut Vec<ChatMessage>, assistant_index: usize) {
    let calls = calls_of(&history[assistant_index]).to_vec();
    let tail = history.split_off(assistant_index + 1);
    let mut results: Vec<Option<ChatMessage>> = vec![None; calls.len()];
    let mut rest = Vec::new();
    for message in tail {
        let slot = (message.role == "tool")
            .then(|| {
                calls
                    .iter()
                    .position(|call| message.tool_call_id.as_deref() == Some(call.id.as_str()))
            })
            .flatten();
        match slot {
            Some(slot) if results[slot].is_none() => results[slot] = Some(message),
            _ => rest.push(message),
        }
    }
    for (call, result) in calls.iter().zip(results) {
        history.push(result.unwrap_or_else(|| {
            ChatMessage::tool(
                UNFINISHED_CALL_RESULT,
                call.id.clone(),
                Some(call.name.clone()),
            )
        }));
    }
    history.extend(rest);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ToolCall;

    fn assistant(ids: &[&str]) -> ChatMessage {
        ChatMessage {
            role: "assistant".into(),
            content: Vec::new(),
            name: None,
            tool_calls: Some(
                ids.iter()
                    .map(|id| ToolCall {
                        id: (*id).into(),
                        name: "bash".into(),
                        arguments: serde_json::json!({}),
                    })
                    .collect(),
            ),
            tool_call_id: None,
        }
    }

    fn result(id: &str) -> ChatMessage {
        ChatMessage::tool(format!("out {id}"), id, Some("bash".into()))
    }

    #[test]
    fn well_formed_histories_pass() {
        let history = vec![
            ChatMessage::system("s"),
            ChatMessage::user("u"),
            assistant(&["a", "b"]),
            result("a"),
            result("b"),
            ChatMessage::assistant("done"),
            ChatMessage::user("again"),
        ];
        check_tool_pairing(&history).unwrap();
        check_tool_pairing(&[]).unwrap();
    }

    #[test]
    fn every_break_of_the_pairing_is_refused() {
        let missing = vec![ChatMessage::user("u"), assistant(&["a"])];
        assert!(check_tool_pairing(&missing)
            .unwrap_err()
            .contains("has no result"));
        let missing_then_user = vec![assistant(&["a"]), ChatMessage::user("next")];
        assert!(check_tool_pairing(&missing_then_user).is_err());
        let one_of_two = vec![assistant(&["a", "b"]), result("a"), ChatMessage::user("x")];
        assert!(check_tool_pairing(&one_of_two).is_err());
        let out_of_order = vec![assistant(&["a", "b"]), result("b"), result("a")];
        assert!(check_tool_pairing(&out_of_order)
            .unwrap_err()
            .contains("in the order of the calls"));
        let orphan = vec![ChatMessage::user("u"), result("a")];
        assert!(check_tool_pairing(&orphan).is_err());
        let twice = vec![assistant(&["a"]), result("a"), result("a")];
        assert!(check_tool_pairing(&twice).is_err());
        let duplicate_ids = vec![assistant(&["a", "a"]), result("a"), result("a")];
        assert!(check_tool_pairing(&duplicate_ids)
            .unwrap_err()
            .contains("two tool calls"));
    }

    #[test]
    fn open_calls_get_a_result_in_call_order() {
        let mut history = vec![
            ChatMessage::user("u"),
            assistant(&["a", "b", "c"]),
            result("c"),
            result("a"),
        ];
        answer_open_calls(&mut history);
        check_tool_pairing(&history).unwrap();
        assert_eq!(history[2].text(), "out a");
        assert_eq!(history[3].text(), UNFINISHED_CALL_RESULT);
        assert_eq!(history[3].tool_call_id.as_deref(), Some("b"));
        assert_eq!(history[4].text(), "out c");

        let mut answered = vec![assistant(&["a"]), result("a"), ChatMessage::assistant("x")];
        let before = answered.clone();
        answer_open_calls(&mut answered);
        assert_eq!(answered, before);
    }

    #[test]
    fn an_unfinished_call_says_how_it_ended() {
        let rest = " before it finished: it may not have run, or may have run in part or in full. \
                    Check its effects before you rely on them.";
        for (status, how) in [
            ("cancelled", "was cancelled"),
            ("failed", "failed"),
            ("interrupted", "was interrupted"),
        ] {
            assert_eq!(
                unfinished_call_result(status),
                format!("The call {how}{rest}")
            );
        }
        assert_eq!(unfinished_call_result("cancelled"), UNFINISHED_CALL_RESULT);
    }
}
