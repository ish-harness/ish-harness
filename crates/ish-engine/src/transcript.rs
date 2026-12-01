use crate::types::ChatMessage;

/// Return this run's newly produced non-system transcript using the Python
/// wrapper's historical prefix-first, then value-difference semantics.
pub fn new_run_history_messages(
    history: &[ChatMessage],
    previous_history: &[ChatMessage],
    user_prompt: &str,
) -> Vec<ChatMessage> {
    let messages: Vec<_> = history
        .iter()
        .filter(|message| message.role != "system")
        .cloned()
        .collect();
    let previous: Vec<_> = previous_history
        .iter()
        .filter(|message| message.role != "system")
        .cloned()
        .collect();

    if previous.is_empty() || messages.starts_with(&previous) {
        return messages.into_iter().skip(previous.len()).collect();
    }

    let mut delta: Vec<_> = messages
        .into_iter()
        .filter(|message| !previous.contains(message))
        .collect();
    if !user_prompt.is_empty()
        && !delta.iter().any(|message| {
            message.role == "user" && message.content.as_deref() == Some(user_prompt)
        })
    {
        delta.insert(0, ChatMessage::user(user_prompt));
    }
    delta
}

/// Return session messages not already represented by the persisted prefix.
/// On compaction, retain caller-supplied history and any new transcript values,
/// then restore the current user turn if it was removed by compaction.
pub fn messages_after_persisted_session_prefix(
    history: &[ChatMessage],
    persisted_session_history: &[ChatMessage],
    user_prompt: &str,
    caller_history: &[ChatMessage],
) -> Vec<ChatMessage> {
    let messages: Vec<_> = history
        .iter()
        .filter(|message| message.role != "system")
        .cloned()
        .collect();
    let persisted_prefix: Vec<_> = persisted_session_history
        .iter()
        .filter(|message| message.role != "system")
        .cloned()
        .collect();
    if persisted_prefix.is_empty() || messages.starts_with(&persisted_prefix) {
        return messages.into_iter().skip(persisted_prefix.len()).collect();
    }

    let caller_messages: Vec<_> = caller_history
        .iter()
        .filter(|message| message.role != "system")
        .cloned()
        .collect();
    let mut new_messages: Vec<_> = messages
        .into_iter()
        .filter(|message| !persisted_prefix.contains(message))
        .collect();
    if !user_prompt.is_empty()
        && !new_messages.iter().any(|message| {
            message.role == "user" && message.content.as_deref() == Some(user_prompt)
        })
    {
        new_messages.insert(0, ChatMessage::user(user_prompt));
    }
    caller_messages.into_iter().chain(new_messages).collect()
}

#[cfg(test)]
mod tests {
    use super::{messages_after_persisted_session_prefix, new_run_history_messages};
    use crate::types::{ChatMessage, ToolCall};

    fn tool_message() -> ChatMessage {
        ChatMessage {
            role: "assistant".into(),
            content: None,
            name: None,
            tool_calls: Some(vec![ToolCall {
                id: "call-1".into(),
                name: "lookup".into(),
                arguments: serde_json::json!({"key": "value"}),
            }]),
            tool_call_id: None,
        }
    }

    #[test]
    fn run_history_filters_system_and_keeps_tool_calls_on_exact_prefix() {
        let previous = vec![ChatMessage::system("sys"), ChatMessage::user("repeat")];
        let history = vec![
            ChatMessage::system("new sys"),
            ChatMessage::user("repeat"),
            tool_message(),
            ChatMessage::tool("result", "call-1", Some("lookup".into())),
        ];
        assert_eq!(
            new_run_history_messages(&history, &previous, "repeat"),
            history[2..].to_vec()
        );
    }

    #[test]
    fn run_history_compaction_uses_difference_and_restores_missing_prompt() {
        let previous = vec![ChatMessage::user("old"), ChatMessage::assistant("same")];
        let history = vec![
            ChatMessage::system("sys"),
            ChatMessage::assistant("same"),
            tool_message(),
        ];
        assert_eq!(
            new_run_history_messages(&history, &previous, "current"),
            vec![ChatMessage::user("current"), history[2].clone(),]
        );
    }

    #[test]
    fn run_history_repeated_prompt_is_restored_only_when_absent_from_delta() {
        let previous = vec![ChatMessage::user("repeat")];
        let history = vec![ChatMessage::user("repeat"), ChatMessage::assistant("done")];
        assert_eq!(
            new_run_history_messages(&history, &previous, "repeat"),
            vec![ChatMessage::assistant("done")]
        );
    }

    #[test]
    fn session_prefix_filters_system_and_returns_only_new_suffix() {
        let persisted = vec![
            ChatMessage::system("stored system"),
            ChatMessage::user("old"),
        ];
        let history = vec![
            ChatMessage::system("run system"),
            ChatMessage::user("old"),
            ChatMessage::user("current"),
            tool_message(),
        ];
        assert_eq!(
            messages_after_persisted_session_prefix(&history, &persisted, "current", &[]),
            history[2..].to_vec()
        );
    }

    #[test]
    fn session_compaction_keeps_caller_history_and_restores_prompt() {
        let persisted = vec![ChatMessage::user("old"), ChatMessage::assistant("shared")];
        let caller = vec![
            ChatMessage::system("caller system"),
            ChatMessage::user("manual"),
        ];
        let history = vec![ChatMessage::assistant("shared"), tool_message()];
        assert_eq!(
            messages_after_persisted_session_prefix(&history, &persisted, "current", &caller),
            vec![
                ChatMessage::user("manual"),
                ChatMessage::user("current"),
                history[1].clone(),
            ]
        );
    }

    #[test]
    fn session_compaction_does_not_duplicate_a_repeated_current_prompt() {
        let persisted = vec![ChatMessage::user("repeat"), ChatMessage::assistant("old")];
        let history = vec![ChatMessage::user("repeat"), ChatMessage::assistant("new")];
        assert_eq!(
            messages_after_persisted_session_prefix(&history, &persisted, "repeat", &[]),
            vec![ChatMessage::user("repeat"), ChatMessage::assistant("new")]
        );
    }
}
