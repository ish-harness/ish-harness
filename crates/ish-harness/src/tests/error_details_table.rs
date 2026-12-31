//! The one table of typed and raw error details (sdks/generator/details_cases.json), read by every SDK. This crate links the core, so the
//! table's rows with no library are not its own.

use crate::errors::{BudgetExceededDetails, BudgetExceededError, Error, IshError};
use crate::{Agent, Cancellation, Tool};
use serde_json::{json, Map, Value as Json};

const CASES: &str = include_str!("../../../../sdks/generator/details_cases.json");

/// The rows of a section this language can write, with its accepted differences in place of the row's values.
fn rows(section: &str) -> Vec<Json> {
    let cases: Json = serde_json::from_str(CASES).unwrap();
    let rows = cases[section].as_array().unwrap().iter();
    rows.filter(|row| {
        row["only"]
            .as_array()
            .map_or(true, |only| only.contains(&json!("rust")))
    })
    .map(|row| {
        let mut row = row.clone();
        if let Some(differs) = row["differs"]["rust"].as_object().cloned() {
            row.as_object_mut().unwrap().extend(differs);
        }
        row
    })
    .collect()
}

/// A value with each number as a float: numbers of the table compare by value.
fn by_value(value: &Json) -> Json {
    match value {
        Json::Number(number) => json!(number.as_f64()),
        Json::Array(items) => items.iter().map(by_value).collect(),
        Json::Object(members) => Json::Object(
            members
                .iter()
                .map(|(name, member)| (name.clone(), by_value(member)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn same(found: &mut Vec<String>, name: String, expected: &Json, actual: &Json) {
    if by_value(expected) != by_value(actual) {
        found.push(format!("{name}: expected {expected}, got {actual}"));
    }
}

fn raw(error: Result<Map<String, Json>, Error>) -> Json {
    match error {
        Err(refused) => json!({"refused": refused.code()}),
        Ok(mut members) => {
            members.retain(|name, _| name != "message" && !name.starts_with("callback_"));
            Json::Object(members)
        }
    }
}

fn typed(details: Option<&BudgetExceededDetails>) -> Json {
    let Some(details) = details else {
        return Json::Null;
    };
    let tokens: i64 = details.total_tokens; // the member's own type is what says it is an integer
    let cost = match details.total_cost_usd {
        value if value.is_nan() => json!({"$": "nan"}),
        value => json!(value),
    };
    let mut members =
        json!({"reason": details.reason, "total_tokens": tokens, "total_cost_usd": cost});
    if !details.kind.is_empty() {
        members["kind"] = json!(details.kind);
    }
    members
}

fn record(members: &Json) -> BudgetExceededDetails {
    BudgetExceededDetails {
        kind: members["kind"].as_str().unwrap_or_default().to_owned(),
        reason: members["reason"].as_str().unwrap_or_default().to_owned(),
        total_tokens: members["total_tokens"].as_i64().unwrap_or_default(),
        total_cost_usd: match members["total_cost_usd"]["$"].as_str() {
            Some(_) => f64::NAN,
            None => members["total_cost_usd"].as_f64().unwrap_or_default(),
        },
    }
}

fn raised_in_a_tool(raised: Error) -> Error {
    let fail =
        move |_: Map<String, Json>, _: Cancellation| -> Result<Json, Error> { Err(raised.clone()) };
    let call = crate::types::ToolCall {
        id: "c".into(),
        name: "echo".into(),
        ..Default::default()
    };
    let model = move |_: crate::types::HostModelRequest, _: crate::ModelChunks| {
        Ok::<_, Error>(crate::types::ModelResponse::new().tool_calls([call.clone()]))
    };
    Agent::new()
        .model_handler(model)
        .tools([Tool::new("echo", "Echo.", "", fail)])
        .tool_errors("raise")
        .run("x")
        .unwrap_err()
}

#[test]
fn the_details_of_an_error_from_rust_follow_the_table() {
    let mut found = Vec::new();
    for row in rows("rust") {
        let name = row["name"].as_str().unwrap();
        let sent = row["sent"].as_str().unwrap();
        let envelope =
            format!(r#"{{"ok":false,"error":"x","code":"budget_exceeded","details":{sent}}}"#);
        match crate::runtime::decode_envelope(Some(envelope)).expect_err("a failure") {
            Error::BudgetExceeded(error) => {
                same(
                    &mut found,
                    format!("raw, {name}"),
                    &row["raw"],
                    &raw(error.raw_details()),
                );
                let details = typed(error.details.as_ref());
                same(
                    &mut found,
                    format!("typed, {name}"),
                    &row["typed"],
                    &details,
                );
            }
            other => same(
                &mut found,
                format!("error, {name}"),
                &row["error"],
                &json!(other.code()),
            ),
        }
    }
    assert!(found.is_empty(), "{}", found.join("\n"));
}

#[test]
fn the_details_of_an_error_the_caller_made_follow_the_table() {
    let mut found = Vec::new();
    for row in rows("caller") {
        let name = row["name"].as_str().unwrap();
        let given = record(&row["record"]);
        let made = BudgetExceededError::new("spent", given.clone());
        let expected = match row["refused"].as_str() {
            Some(code) => json!({"refused": code}),
            None => row["raw"].clone(),
        };
        same(
            &mut found,
            format!("raw, {name}"),
            &expected,
            &raw(made.raw_details()),
        );
        let details = typed(made.details.as_ref());
        same(
            &mut found,
            format!("typed, {name}"),
            &row["typed"],
            &details,
        );
        let arrived = raised_in_a_tool(BudgetExceededError::new("spent", given).into());
        let Error::BudgetExceeded(arrived) = arrived else {
            panic!("the tool's error did not arrive: {arrived:?}");
        };
        let sent = raw(arrived.raw_details());
        same(
            &mut found,
            format!("raised raw, {name}"),
            &row["raised_raw"],
            &sent,
        );
        let details = typed(arrived.details.as_ref());
        same(
            &mut found,
            format!("raised typed, {name}"),
            &row["raised_typed"],
            &details,
        );
    }
    assert!(found.is_empty(), "{}", found.join("\n"));
}

#[test]
fn a_record_a_tool_reports_follows_the_table() {
    for row in rows("report") {
        let details = serde_json::from_str(row["sent"].as_str().unwrap()).unwrap();
        let raised = IshError::new("spent", row["code"].as_str(), details, None);
        let arrived = raised_in_a_tool(raised.into());
        let Error::ApprovalRequired(arrived) = arrived else {
            panic!("the tool's error did not arrive: {arrived:?}");
        };
        // JSON values: an integer and a whole float are not equal
        let sent = arrived.raw_details().unwrap();
        assert_eq!(sent.get("spent"), Some(&row["spent"]), "{}", row["name"]);
    }
}
