//! What a client can do, and the requests ish sends it for a question and a plan.

use crate::events::{
    CoreEvent, Mode, PlanAnswer, PlanDecision, QuestionAnswer, UiError, UiErrorCode,
};
use serde_json::{json, Map, Value};

/// What `initialize` told ish about the client.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ClientCaps {
    /// It reads and writes text files.
    pub fs: bool,
    pub terminal: bool,
    /// It shows a form for `elicitation/create`.
    pub elicitation_form: bool,
    pub boolean_options: bool,
    pub compaction: bool,
    pub notices: bool,
    pub subagents: bool,
    pub plan: bool,
}

impl ClientCaps {
    /// From the `clientCapabilities` of `initialize`.
    pub fn from_acp(capabilities: &Value) -> Self {
        let flag = |pointer: &str| capabilities.pointer(pointer).and_then(Value::as_bool);
        // these are given as an object; null and a missing member mean no
        let has = |pointer: &str| capabilities.pointer(pointer).is_some_and(Value::is_object);
        Self {
            fs: flag("/fs/readTextFile") == Some(true) && flag("/fs/writeTextFile") == Some(true),
            terminal: flag("/terminal") == Some(true),
            elicitation_form: has("/elicitation/form"),
            boolean_options: has("/session/configOptions/boolean"),
            compaction: has("/session/compaction"),
            notices: has("/session/notices"),
            subagents: has("/subagents"),
            plan: has("/plan"),
        }
    }
}

/// `elicitation/create` params for a `question_requested` event.
pub(super) fn question_params(event: &CoreEvent, meta: Value) -> Value {
    let p = &event.payload;
    let options: Vec<&Value> = p["options"].as_array().into_iter().flatten().collect();
    let mut message = event.payload_str("question").unwrap_or("").to_string();
    for option in &options {
        // a form's choice has no place for a description
        if let Some(description) = option["description"].as_str().filter(|d| !d.is_empty()) {
            let label = option["label"].as_str().unwrap_or("");
            message.push_str(&format!("\n- {label}: {description}"));
        }
    }
    let choices: Vec<Value> = options
        .iter()
        .map(|option| json!({"const": option["id"], "title": option["label"]}))
        .collect();
    let mut properties = Map::new();
    if !choices.is_empty() {
        let choice = if p["multiple"] == true {
            json!({"type": "array", "title": "Choice", "items": {"anyOf": choices}})
        } else {
            json!({"type": "string", "title": "Choice", "oneOf": choices})
        };
        properties.insert("choice".into(), choice);
    }
    if p["allow_text"] != false {
        properties.insert("text".into(), json!({"type": "string", "title": "Answer"}));
    }
    let mut schema = json!({"type": "object", "properties": properties});
    if let (1, Some(only)) = (properties_len(&schema), first_property(&schema)) {
        schema["required"] = json!([only]);
    }
    json!({
        "mode": "form",
        "sessionId": event.session_id,
        "toolCallId": p["tool_call_id"],
        "message": message,
        "requestedSchema": schema,
        "_meta": {"ish": {"event": meta}},
    })
}

fn properties_len(schema: &Value) -> usize {
    schema["properties"].as_object().map_or(0, Map::len)
}

fn first_property(schema: &Value) -> Option<String> {
    schema["properties"].as_object()?.keys().next().cloned()
}

/// The answer in a client's `elicitation/create` result.
pub fn question_answer(result: &Value) -> Result<QuestionAnswer, UiError> {
    if result["action"] != "accept" {
        return Ok(QuestionAnswer {
            declined: Some(true),
            ..Default::default()
        });
    }
    let unusable = || {
        UiError::new(
            UiErrorCode::InvalidArgument,
            "the form's answer has no usable values",
        )
    };
    let content = &result["content"];
    let selected = match &content["choice"] {
        Value::Null => None,
        Value::String(id) if id.is_empty() => None,
        Value::String(id) => Some(vec![id.clone()]),
        Value::Array(ids) => Some(
            ids.iter()
                .map(|id| id.as_str().map(str::to_string))
                .collect::<Option<Vec<_>>>()
                .ok_or_else(unusable)?,
        ),
        _ => return Err(unusable()),
    };
    let text = match &content["text"] {
        Value::Null => None,
        Value::String(text) if text.is_empty() => None,
        Value::String(text) => Some(text.clone()),
        _ => return Err(unusable()),
    };
    Ok(QuestionAnswer {
        selected: selected.filter(|ids| !ids.is_empty()),
        text,
        declined: None,
    })
}

const APPROVE_ASK: &str = "approve_ask";
const APPROVE_AUTO: &str = "approve_auto";
const REJECT: &str = "reject";

/// The options of a `plan_presented` event.
pub fn plan_options() -> Value {
    json!([
        {"option_id": APPROVE_ASK, "name": "Approve, and ask before changes"},
        {"option_id": APPROVE_AUTO, "name": "Approve, and run without asking"},
        {"option_id": REJECT, "name": "Reject"},
    ])
}

/// `session/request_permission` params for a `plan_presented` event.
pub(super) fn plan_params(event: &CoreEvent, meta: Value) -> Value {
    let p = &event.payload;
    let options: Vec<Value> = p["options"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|option| {
            let kind = if option["option_id"] == REJECT {
                "reject_once"
            } else {
                "allow_once"
            };
            json!({"optionId": option["option_id"], "name": option["name"], "kind": kind})
        })
        .collect();
    json!({
        "sessionId": event.session_id,
        "toolCall": {
            "toolCallId": p["tool_call_id"].as_str().unwrap_or(""),
            "title": "Plan",
            "kind": "switch_mode",
            "status": "pending",
            "content": [{"type": "content", "content": {
                "type": "text", "text": event.payload_str("text").unwrap_or(""),
            }}],
        },
        "options": options,
        "_meta": {"ish": {"event": meta}},
    })
}

/// The `plan_update` that shows a presented plan.
pub(super) fn plan_text_update(session_id: &str, text: &str) -> Value {
    json!({
        "sessionUpdate": "plan_update",
        "plan": {
            "type": "markdown",
            "planId": format!("{session_id}-plan"),
            "content": text,
        },
    })
}

/// The answer a selected plan option stands for.
pub fn plan_answer(option_id: &str) -> Option<PlanAnswer> {
    let (decision, mode) = match option_id {
        APPROVE_ASK => (PlanDecision::Approved, Some(Mode::Ask)),
        APPROVE_AUTO => (PlanDecision::Approved, Some(Mode::Auto)),
        REJECT => (PlanDecision::Rejected, None),
        _ => return None,
    };
    Some(PlanAnswer {
        decision,
        mode,
        text: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capabilities_are_read_as_the_schema_gives_them() {
        assert_eq!(ClientCaps::from_acp(&Value::Null), ClientCaps::default());
        let caps = ClientCaps::from_acp(&json!({
            "fs": {"readTextFile": true, "writeTextFile": false},
            "terminal": true,
            "elicitation": {"form": {}, "url": null},
            "session": {"configOptions": {"boolean": {}}, "compaction": {}, "notices": null},
            "subagents": {},
            "plan": {},
        }));
        assert_eq!(
            caps,
            ClientCaps {
                fs: false,
                terminal: true,
                elicitation_form: true,
                boolean_options: true,
                compaction: true,
                notices: false,
                subagents: true,
                plan: true,
            }
        );
    }

    #[test]
    fn a_forms_answer_is_read_in_each_form() {
        let answer = |result: Value| question_answer(&result).unwrap();
        let accepted = |content: Value| answer(json!({"action": "accept", "content": content}));
        assert_eq!(
            accepted(json!({"choice": "o1", "text": ""})).selected,
            Some(vec!["o1".to_string()])
        );
        assert_eq!(
            accepted(json!({"choice": ["o1", "o2"]}))
                .selected
                .unwrap()
                .len(),
            2
        );
        assert_eq!(accepted(json!({"text": "blue"})).text.unwrap(), "blue");
        for action in ["decline", "cancel", "other"] {
            assert_eq!(answer(json!({"action": action})).declined, Some(true));
        }
        for content in [
            json!({"choice": 3}),
            json!({"choice": [3]}),
            json!({"text": {}}),
        ] {
            assert!(question_answer(&json!({"action": "accept", "content": content})).is_err());
        }
    }

    #[test]
    fn every_plan_option_has_an_answer() {
        for option in plan_options().as_array().unwrap() {
            assert!(plan_answer(option["option_id"].as_str().unwrap()).is_some());
        }
        assert_eq!(plan_answer("approve_ask").unwrap().mode, Some(Mode::Ask));
        assert_eq!(plan_answer("else"), None);
    }
}
