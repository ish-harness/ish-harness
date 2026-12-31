//! `ask_user`: the tool with which the model asks the user one question and waits for the answer.
//!
//! It changes nothing, so every mode offers it, but only while someone can answer: a run without
//! a client that can show a question never sees it, and neither does a subagent: its question
//! would lack what the user knows of the work. Several questions of one reply are open at
//! the same time and may be answered in any order.

use super::pause::{
    in_subagent, no_answer, Answer, AnswerLimit, Ask, PauseRequest, Pauses, Question, Settled,
};
use async_trait::async_trait;
use ish_data_plane::tool_arguments::own_tool_arguments;
use ish_data_plane::tool_backend::ToolBackend;
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

pub(crate) const ASK_USER: &str = "ask_user";

const DESCRIPTION: &str = "Ask the user one question and wait for the answer. Use it only when \
you cannot go on without a decision or a fact that only the user has; decide small things \
yourself. Give options when the likely answers are known. Never ask for passwords, keys or other \
secrets: the answer is stored with the session.";

/// Whether someone can answer a question right now.
pub(crate) type CanAsk = Arc<dyn Fn() -> bool + Send + Sync>;

pub(crate) struct AskUserTool {
    pauses: Arc<Pauses>,
    can_ask: CanAsk,
    limit: AnswerLimit,
}

impl AskUserTool {
    pub(crate) fn new(pauses: Arc<Pauses>, can_ask: CanAsk, limit: AnswerLimit) -> Self {
        Self {
            pauses,
            can_ask,
            limit,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    question: String,
    #[serde(default)]
    options: Vec<OptionArgument>,
    #[serde(default)]
    multiple: bool,
    #[serde(default = "yes")]
    allow_text: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OptionArgument {
    label: String,
    #[serde(default)]
    description: Option<String>,
}

fn yes() -> bool {
    true
}

fn parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "question": {"type": "string", "description": "The question, complete in itself."},
            "options": {
                "type": "array",
                "description": "Up to 10 answers to choose from; leave out for a free answer.",
                "maxItems": super::pause::MAX_OPTIONS,
                "items": {
                    "type": "object",
                    "properties": {
                        "label": {"type": "string"},
                        "description": {"type": "string"}
                    },
                    "required": ["label"],
                    "additionalProperties": false
                }
            },
            "multiple": {
                "type": "boolean",
                "description": "The user may choose several options (default false)."
            },
            "allow_text": {
                "type": "boolean",
                "description": "The user may also write an answer (default true)."
            }
        },
        "required": ["question"],
        "additionalProperties": false
    })
}

const GO_ON: &str = "Go on without the answer: choose a sensible, safe default and say so.";

/// What the model reads.
fn result_text(
    question: &Question,
    how: Settled,
    limit: Option<Duration>,
) -> Result<String, String> {
    Ok(match how {
        Settled::Answered(Answer::Question { selected, text }) => {
            let mut lines = Vec::new();
            let labels: Vec<String> = question
                .options
                .iter()
                .filter(|option| selected.contains(&option.id))
                .map(|option| format!("- {}", option.label))
                .collect();
            if !labels.is_empty() {
                lines.push(format!("The user chose:\n{}", labels.join("\n")));
            }
            if let Some(text) = text {
                lines.push(format!("The user wrote:\n{text}"));
            }
            lines.join("\n")
        }
        Settled::Answered(_) => return Err("the answer does not belong to a question".into()),
        Settled::Declined => format!("The user chose not to answer. {GO_ON}"),
        Settled::TimedOut => format!("{} {GO_ON}", no_answer(limit)),
        Settled::Cancelled => return Err("The question was cancelled.".into()),
        Settled::Closed => return Err("The question was cancelled: the session closed.".into()),
    })
}

#[async_trait]
impl ToolBackend for AskUserTool {
    fn name(&self) -> &str {
        ASK_USER
    }
    fn description(&self) -> &str {
        DESCRIPTION
    }
    async fn call(&self, arguments: Value) -> Result<String, String> {
        let arguments = own_tool_arguments(ASK_USER, &parameters(), arguments)?;
        let given: Arguments = serde_json::from_value(arguments)
            .map_err(|error| format!("Invalid arguments for '{ASK_USER}': {error}"))?;
        let options = given.options.into_iter();
        let question = Question::new(
            &given.question,
            options.map(|o| (o.label, o.description)).collect(),
            given.multiple,
            given.allow_text,
        )
        .map_err(|error| format!("Invalid arguments for '{ASK_USER}': {error}"))?;
        if in_subagent() {
            return Err(format!(
                "Only the session's own agent asks the user, not a subagent. {GO_ON}"
            ));
        }
        // Checked again: the client may have gone since the tool was offered.
        if !(self.can_ask)() {
            return Ok(format!("Nobody can answer right now. {GO_ON}"));
        }
        let limit = (self.limit)();
        let request = PauseRequest::here(Ask::Question(question.clone())).for_at_most(limit);
        let waiter = self
            .pauses
            .open(request)
            .map_err(|error| error.to_string())?;
        // The last one who could answer left while the question was opened: it ends as cancelled.
        if !(self.can_ask)() {
            drop(waiter);
            return result_text(&question, Settled::Cancelled, limit);
        }
        result_text(&question, waiter.wait(limit).await, limit)
    }
    fn schema_json(&self) -> Option<Value> {
        Some(parameters())
    }
    fn available_to_model(&self) -> bool {
        !in_subagent() && (self.can_ask)()
    }
    fn read_only(&self) -> bool {
        true
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    fn own_tool(&self) -> bool {
        true
    }
}
