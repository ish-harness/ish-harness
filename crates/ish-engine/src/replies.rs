//! Messy replies become "tell the model and continue" (plan A.2).
//!
//! A reply is classified from facts the model layer reports. The decision says
//! what to record in the history and whether the run goes on. Nudges go into a
//! tool result where a tool call is being answered; only a reply with no tool
//! call gets a following user message, so roles still alternate and no earlier
//! message changes.

use crate::types::{ChatMessage, MessagePart, StopReason, ToolCall};

/// Fixed text written for a fully empty reply (no extra field).
pub const EMPTY_REPLY_TEXT: &str = "(empty reply)";

pub const NUDGE_EMPTY: &str = "[ish] Your last reply was empty. Reply with your final answer, or continue the work with a tool call.";
pub const NUDGE_REASONING_ONLY: &str = "[ish] Your last reply contained reasoning but no answer and no tool call. Reply with your final answer, or continue the work with a tool call.";
pub const NUDGE_CONTINUE: &str = "[ish] Your last reply was cut off at the length limit. Continue where you stopped. No tool call from the cut-off reply was run; send any tool call again in full.";

pub const FINISH_GATE_PROMPT: &str = "[ish] Before you finish: re-read the task and check every stated requirement against the current state of the work. If something is missing or wrong, fix it now; if everything is done, reply with your final answer.";

pub const TURN_CAP_PROMPT: &str = "[ish] This is your last allowed turn. Do not use any more tools. Reply with a summary of the work you did, what is finished and what is not.";

/// Why a reply ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Finish {
    /// Normal end (or unknown).
    Stop,
    /// Cut off at the reply limit.
    Length,
    /// The provider says the model refused (`content_filter`, a refusal item,
    /// Anthropic `refusal`, Gemini `SAFETY`...).
    Refusal,
}

/// What the loop needs to know about one reply.
#[derive(Debug, Clone)]
pub struct ReplyFacts<'a> {
    pub content: Option<&'a str>,
    /// Tool calls the reply carries (malformed ones have a non-object
    /// `arguments`; the loop answers them with an error).
    pub tool_calls: &'a [ToolCall],
    pub has_reasoning: bool,
    /// The reply's reasoning parts, stored back in the assistant message.
    pub reasoning: &'a [MessagePart],
    pub finish: Finish,
    /// Set when the text held a tool-call marker that could not be parsed and
    /// no valid call was found: what was wrong.
    pub text_call_problem: Option<String>,
}

/// The assistant message a reply becomes: its reasoning, then its text when
/// it has any. With neither, the fixed text `(empty reply)` (no empty text
/// block is ever stored).
pub fn assistant_message(reasoning: &[MessagePart], text: &str) -> ChatMessage {
    let mut parts: Vec<MessagePart> = reasoning.to_vec();
    if !text.trim().is_empty() {
        parts.push(MessagePart::text(text));
    }
    if parts.is_empty() {
        parts.push(MessagePart::text(EMPTY_REPLY_TEXT));
    }
    ChatMessage::with_parts("assistant", parts)
}

#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum ReplyDecision {
    /// The model's answer: the run ends with this text and stop reason.
    Final { text: String, stop: StopReason },
    /// Run the reply's tool calls (a malformed one gets an error result).
    RunTools,
    /// Record `assistant`, then `user`, and ask again.
    Nudge {
        assistant: ChatMessage,
        user: ChatMessage,
    },
}

/// Per-run state of the empty-reply rule.
#[derive(Debug, Clone, Default)]
pub struct ReplyState {
    empty_asked: bool,
}

fn is_blank(content: Option<&str>) -> bool {
    content.is_none_or(|c| c.trim().is_empty())
}

impl ReplyState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn decide(&mut self, reply: &ReplyFacts<'_>) -> ReplyDecision {
        if reply.finish == Finish::Refusal {
            return ReplyDecision::Final {
                text: reply.content.unwrap_or_default().to_string(),
                stop: StopReason::Refusal,
            };
        }
        if reply.finish == Finish::Length {
            // Never run tool calls from a truncated reply: keep its text only.
            self.empty_asked = false;
            return ReplyDecision::Nudge {
                assistant: assistant_message(reply.reasoning, reply.content.unwrap_or_default()),
                user: ChatMessage::user(NUDGE_CONTINUE),
            };
        }
        if !reply.tool_calls.is_empty() {
            self.empty_asked = false;
            return ReplyDecision::RunTools;
        }
        if let Some(problem) = &reply.text_call_problem {
            self.empty_asked = false;
            return ReplyDecision::Nudge {
                assistant: assistant_message(reply.reasoning, reply.content.unwrap_or_default()),
                user: ChatMessage::user(problem.clone()),
            };
        }
        if is_blank(reply.content) {
            if self.empty_asked {
                return ReplyDecision::Final {
                    text: String::new(),
                    stop: StopReason::EmptyFinal,
                };
            }
            self.empty_asked = true;
            let nudge = if reply.has_reasoning {
                NUDGE_REASONING_ONLY
            } else {
                NUDGE_EMPTY
            };
            return ReplyDecision::Nudge {
                assistant: assistant_message(reply.reasoning, ""),
                user: ChatMessage::user(nudge),
            };
        }
        self.empty_asked = false;
        ReplyDecision::Final {
            text: reply.content.unwrap_or_default().to_string(),
            stop: StopReason::EndTurn,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn facts<'a>(content: Option<&'a str>, calls: &'a [ToolCall]) -> ReplyFacts<'a> {
        ReplyFacts {
            content,
            tool_calls: calls,
            has_reasoning: false,
            reasoning: &[],
            finish: Finish::Stop,
            text_call_problem: None,
        }
    }

    #[test]
    fn empty_then_answer_runs_one_extra_call() {
        let mut s = ReplyState::new();
        let d = s.decide(&facts(None, &[]));
        let ReplyDecision::Nudge { assistant, user } = d else {
            panic!("{d:?}")
        };
        assert_eq!(
            Some(assistant.text()).filter(|t| !t.is_empty()).as_deref(),
            Some(EMPTY_REPLY_TEXT)
        );
        assert_eq!(user.role, "user");
        assert_eq!(
            s.decide(&facts(Some("answer"), &[])),
            ReplyDecision::Final {
                text: "answer".into(),
                stop: StopReason::EndTurn
            }
        );
    }

    #[test]
    fn empty_twice_ends_empty_final_with_an_empty_answer() {
        let mut s = ReplyState::new();
        assert!(matches!(
            s.decide(&facts(Some("  "), &[])),
            ReplyDecision::Nudge { .. }
        ));
        assert_eq!(
            s.decide(&facts(None, &[])),
            ReplyDecision::Final {
                text: String::new(),
                stop: StopReason::EmptyFinal
            }
        );
    }

    #[test]
    fn an_answer_in_between_resets_the_empty_rule() {
        let mut s = ReplyState::new();
        s.decide(&facts(None, &[]));
        s.decide(&facts(Some("ok"), &[]));
        assert!(matches!(
            s.decide(&facts(None, &[])),
            ReplyDecision::Nudge { .. }
        ));
    }

    #[test]
    fn reasoning_only_has_no_empty_text_block() {
        let mut s = ReplyState::new();
        let reasoning = [MessagePart::Reasoning {
            text: Some("thinking".into()),
            signature: Some("sig".into()),
            encrypted: None,
            provider_data: None,
        }];
        let mut f = facts(Some(""), &[]);
        f.has_reasoning = true;
        f.reasoning = &reasoning;
        let ReplyDecision::Nudge { assistant, user } = s.decide(&f) else {
            panic!()
        };
        // The reasoning is kept; no empty text block is added.
        assert_eq!(assistant.content, reasoning.to_vec());
        assert!(user.text().contains("reasoning"));
    }

    #[test]
    fn truncated_reply_runs_no_tool_calls_and_asks_to_continue() {
        let calls = vec![ToolCall {
            id: "1".into(),
            name: "bash".into(),
            arguments: json!({"command":"rm -rf /"}),
        }];
        let mut s = ReplyState::new();
        let mut f = facts(Some("partial"), &calls);
        f.finish = Finish::Length;
        let ReplyDecision::Nudge { assistant, user } = s.decide(&f) else {
            panic!()
        };
        assert_eq!(
            Some(assistant.text()).filter(|t| !t.is_empty()).as_deref(),
            Some("partial")
        );
        assert!(assistant.tool_calls.is_none());
        assert_eq!(
            Some(user.text()).filter(|t| !t.is_empty()).as_deref(),
            Some(NUDGE_CONTINUE)
        );
    }

    #[test]
    fn unparseable_text_call_gets_a_resend_nudge_not_a_final_answer() {
        let mut s = ReplyState::new();
        let mut f = facts(Some("<tool_call>{broken"), &[]);
        f.text_call_problem = Some("the <tool_call> block is not closed.".into());
        let ReplyDecision::Nudge { user, .. } = s.decide(&f) else {
            panic!()
        };
        assert!(user.text().contains("not closed"));
    }

    #[test]
    fn tool_calls_run_and_refusal_ends_the_run() {
        let calls = vec![ToolCall {
            id: "1".into(),
            name: "read".into(),
            arguments: json!("{bad"),
        }];
        let mut s = ReplyState::new();
        assert_eq!(s.decide(&facts(None, &calls)), ReplyDecision::RunTools);
        let mut f = facts(Some("I cannot help"), &[]);
        f.finish = Finish::Refusal;
        assert_eq!(
            s.decide(&f),
            ReplyDecision::Final {
                text: "I cannot help".into(),
                stop: StopReason::Refusal
            }
        );
    }
}
