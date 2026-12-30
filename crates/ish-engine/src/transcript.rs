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

    // This run's transcript starts at its own prompt: anchoring there keeps a new message whose
    // text equals an older one.
    if !user_prompt.is_empty() {
        if let Some(start) = messages
            .iter()
            .rposition(|message| message.role == "user" && message.text() == user_prompt)
        {
            return messages.into_iter().skip(start).collect();
        }
    }

    // A run without a prompt that was compacted: what is new starts at its summary.
    if let Some(start) = new_compaction_message(&messages, &previous) {
        let prompt = crate::prompt_parts(user_prompt);
        let prompt = (!prompt.is_empty()).then(|| ChatMessage::with_parts("user", prompt));
        return prompt
            .into_iter()
            .chain(messages.into_iter().skip(start))
            .collect();
    }

    let mut delta: Vec<_> = messages
        .into_iter()
        .filter(|message| !previous.contains(message))
        .collect();
    if !user_prompt.is_empty()
        && !delta
            .iter()
            .any(|message| message.role == "user" && message.text() == user_prompt)
    {
        delta.insert(0, ChatMessage::user(user_prompt));
    }
    delta
}

/// Where the message of a compaction made by this run is: one that `prior` does not hold.
pub(crate) fn new_compaction_message(
    messages: &[ChatMessage],
    prior: &[ChatMessage],
) -> Option<usize> {
    messages.iter().rposition(|message| {
        crate::compaction::is_compaction_message(message) && !prior.contains(message)
    })
}

/// Return session messages not already represented by the persisted prefix: the caller-supplied
/// history, then this run's transcript from its own prompt on (a compaction may have removed
/// the turns before it).
pub fn messages_after_persisted_session_prefix(
    history: &[ChatMessage],
    persisted_session_history: &[ChatMessage],
    user_prompt: &str,
    caller_history: &[ChatMessage],
) -> Vec<ChatMessage> {
    crate::runner::turn_loop::messages_after_persisted_session_prefix(
        history,
        persisted_session_history,
        caller_history,
        &crate::prompt_parts(user_prompt),
    )
}

/// The history a run continues from a stored session transcript. A run that was compacted stored
/// its task, the summary and the turns it kept after the older rows; those older rows are what the
/// summary replaces, so the model's history starts at the last summarised task. The stored
/// transcript itself keeps every row.
pub fn stored_model_history(mut stored: Vec<ChatMessage>) -> Vec<ChatMessage> {
    if let Some(summary) = stored
        .iter()
        .rposition(crate::compaction::is_compaction_message)
    {
        let from_summary = stored.split_off(summary);
        // The task is the user message the summary followed; rows of a run without a prompt of
        // its own can stand between the two.
        let task = crate::compaction::last_user_message(&stored).map(|i| stored.swap_remove(i));
        stored = task.into_iter().chain(from_summary).collect();
    }
    // Here, before anyone keeps a copy to tell the run's new messages apart from: both sides of that
    // comparison hold a call the same way. The store's own rows are not rewritten.
    crate::history_shape::object_arguments(&mut stored);
    // A process that ended while it was storing a run's rows leaves the last calls without results.
    crate::history_shape::answer_open_calls(&mut stored);
    stored
}

#[cfg(test)]
mod tests {
    use super::{
        messages_after_persisted_session_prefix, new_run_history_messages, stored_model_history,
    };
    use crate::types::{ChatMessage, ToolCall};

    fn tool_message() -> ChatMessage {
        ChatMessage {
            role: "assistant".into(),
            content: Vec::new(),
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

    /// What a compaction leaves in place of the turns it removed.
    fn summary() -> ChatMessage {
        ChatMessage {
            name: Some("ish_compaction".into()),
            ..ChatMessage::user("[Summary of earlier work]\nwork")
        }
    }

    #[test]
    fn every_open_call_of_a_stored_transcript_is_answered() {
        // The write of the first call's result failed; a later run called a tool and ended.
        let later = ChatMessage {
            tool_calls: Some(vec![crate::types::ToolCall {
                id: "call-2".into(),
                name: "lookup".into(),
                arguments: serde_json::json!({}),
            }]),
            ..ChatMessage::assistant("")
        };
        let tail = [
            ChatMessage::user("second"),
            later,
            ChatMessage::tool("found", "call-2", Some("lookup".into())),
            ChatMessage::assistant("two"),
        ];
        let mut stored = vec![ChatMessage::user("first"), tool_message()];
        stored.extend(tail.clone());
        let model = stored_model_history(stored);
        crate::history_shape::check_tool_pairing(&model).unwrap();
        assert_eq!(model[2].tool_call_id.as_deref(), Some("call-1"));
        assert_eq!(model[3..], tail);
    }

    #[test]
    fn a_user_message_that_quotes_a_summary_hides_nothing() {
        let stored = vec![
            ChatMessage::user("first"),
            ChatMessage::assistant("one"),
            ChatMessage::user(summary().text()),
            ChatMessage::assistant("two"),
        ];
        assert_eq!(stored_model_history(stored.clone()), stored);
    }

    #[test]
    fn a_compacted_run_without_a_prompt_continues_from_its_task_and_kept_turns() {
        let task = ChatMessage::user("the task");
        let call = tool_message();
        let result = ChatMessage::tool("ok", "call-1", Some("lookup".into()));
        let persisted = vec![
            task.clone(),
            ChatMessage::assistant("older"),
            call.clone(),
            result.clone(),
        ];
        // The run went on from the stored rows, removed the older turn and kept the call.
        let history = vec![
            task.clone(),
            summary(),
            call,
            result,
            ChatMessage::assistant("done"),
        ];
        for new in [
            messages_after_persisted_session_prefix(&history, &persisted, "", &[]),
            new_run_history_messages(&history, &persisted, ""),
        ] {
            assert_eq!(new, history[1..]);
            let stored = [persisted.clone(), new].concat();
            assert_eq!(stored_model_history(stored), history);
        }
    }

    #[test]
    fn a_run_without_a_prompt_stores_only_what_it_added() {
        // An empty user message is not the prompt of a run that has none.
        let persisted = vec![ChatMessage::user(""), ChatMessage::assistant("one")];
        let empty = ChatMessage::with_parts("user", Vec::new());
        let caller = vec![empty];
        let answer = ChatMessage::assistant("two");
        let history = [&persisted[..], &caller[..], std::slice::from_ref(&answer)].concat();
        assert_eq!(
            messages_after_persisted_session_prefix(&history, &persisted, "", &caller),
            [caller[0].clone(), answer]
        );
    }

    #[test]
    fn a_stored_transcript_continues_from_its_last_summarised_task() {
        let summary = summary();
        let stored = vec![
            ChatMessage::user("first"),
            ChatMessage::assistant("one"),
            ChatMessage::user("second"),
            summary.clone(),
            tool_message(),
        ];
        let model = stored_model_history(stored.clone());
        assert_eq!(model[..3], stored[2..]);
        // The last call's result was not stored: it is answered.
        assert_eq!(model[3].tool_call_id.as_deref(), Some("call-1"));
        assert_eq!(model.len(), 4);
        let plain = vec![ChatMessage::user("a"), ChatMessage::assistant("b")];
        assert_eq!(stored_model_history(plain.clone()), plain);
    }

    #[test]
    fn a_new_message_equal_to_a_stored_one_is_kept_after_a_compaction() {
        let previous = vec![
            ChatMessage::user("old"),
            tool_message(),
            ChatMessage::tool("ok", "call-1", Some("lookup".into())),
            ChatMessage::assistant("Done."),
        ];
        let history = vec![
            ChatMessage::user("current"),
            ChatMessage::user("[Summary of earlier work]\nx"),
            tool_message(),
            ChatMessage::tool("ok", "call-1", Some("lookup".into())),
            ChatMessage::assistant("Done."),
        ];
        assert_eq!(
            new_run_history_messages(&history, &previous, "current"),
            history
        );
        assert_eq!(
            messages_after_persisted_session_prefix(&history, &previous, "current", &[]),
            history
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
