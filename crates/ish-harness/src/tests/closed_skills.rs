//! A closed `Skills` held by a tool is Rust's `handle_closed` when the tool is written, as in every SDK.

use crate::errors::Error;
use crate::types::ModelResponse;
use crate::{Agent, Cancellation, ModelChunks, Skills, Tool};
use serde_json::{json, Map, Value};

#[test]
fn a_closed_skill_catalog_of_a_tool_is_handle_closed() {
    let catalog = Skills::new().unwrap();
    catalog.close().unwrap();
    let tool = Tool::new(
        "shut",
        "d",
        "city: string",
        |_arguments: Map<String, Value>, _cancel: Cancellation| Ok::<_, Error>(json!("x")),
    );
    let agent = Agent::new()
        .tools([tool.requires_skill("deploy").skills(catalog)])
        .model_handler(
            |_request: crate::types::HostModelRequest,
             _chunks: ModelChunks|
             -> Result<ModelResponse, Error> {
                Ok(ModelResponse::new().content("done"))
            },
        );
    let error = agent
        .run("x")
        .expect_err("the run of a tool with a closed catalog");
    assert_eq!(error.code(), Some("handle_closed"), "{error}");
}

#[test]
fn the_agents_closed_handle_is_reported_before_the_runs() {
    let context = crate::Context::new(crate::ContextOptions::new()).unwrap();
    let catalog = Skills::new().unwrap();
    context.close().unwrap();
    catalog.close().unwrap();
    let agent = Agent::new().context(context);
    let request = crate::types::AgentRunRequest::new().skills(catalog);
    let error = agent
        .run_with("x", request)
        .expect_err("the run of an agent and a request with closed objects");
    assert_eq!(error.code(), Some("handle_closed"), "{error}");
    assert!(error.message().contains("Context is closed"), "{error}");
}
