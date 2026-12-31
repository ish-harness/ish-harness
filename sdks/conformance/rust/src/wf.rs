//! Workflow and graph probes through the public `Workflow` and `Graph` classes: the graph spec of a case is built with the
//! class's own builder methods, the run goes through `Workflow::run_graph_with` and the callback step through
//! `Workflow::run_step_with`. The store of a case is the one its `handle` names.

use crate::host::ToolHandler;
use crate::host::{to_json, typed};
use ish_harness::conformance::{attach_workflow, rebind_workflow};
use ish_harness::errors::Error;
use ish_harness::types::{
    ConditionalBranch, StateReducer, WorkflowCallbackStepRunRequest, WorkflowGraphAddNodeRequest,
    WorkflowGraphRunRequest,
};
use ish_harness::{Cancellation, Graph, GraphOptions, Workflow};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;

/// A host step: the handler's name, its arguments and the call's cancellation in, its answer out.
pub type Step = Arc<dyn Fn(&str, &Value, &Cancellation) -> Result<Value, Error> + Send + Sync>;

/// A host step from a plain closure over the handler's name and arguments.
pub fn step<F>(run: F) -> Step
where
    F: Fn(&str, &Value) -> Result<Value, Error> + Send + Sync + 'static,
{
    Arc::new(move |name, args, _cancel| run(name, args))
}

/// How a run reaches its host steps: a closure per handler, or one handler for every name.
pub enum Handlers {
    Steps(Step),
    Fallback(ToolHandler),
}

/// The Workflow over the store of `handle`; the same object for every call (the last holder of an object closes its handle).
fn kept_workflow(handle: &str) -> Workflow {
    static KEPT: std::sync::OnceLock<parking_lot::Mutex<HashMap<String, Workflow>>> =
        std::sync::OnceLock::new();
    KEPT.get_or_init(Default::default)
        .lock()
        .entry(handle.to_string())
        .or_insert_with(|| attach_workflow(handle))
        .clone()
}

fn node_of(graph: &Graph, node: &Value, handlers: &Handlers) -> Result<(), Error> {
    let mut flat = node.as_object().cloned().unwrap_or_default();
    let name = flat
        .remove("id")
        .or_else(|| flat.remove("name"))
        .and_then(|name| name.as_str().map(str::to_string))
        .unwrap_or_default();
    let key = flat
        .get("handler")
        .and_then(Value::as_str)
        .unwrap_or(&name)
        .to_string();
    flat.insert("name".to_string(), json!(name));
    let request: WorkflowGraphAddNodeRequest = typed(Value::Object(flat))?;
    match handlers {
        Handlers::Steps(step) => {
            let step = step.clone();
            graph.add_node_with(
                name,
                move |args, cancel| step(&key, &Value::Object(args), &cancel),
                request,
            )?;
        }
        Handlers::Fallback(_) => {
            // The fallback handler serves every node: the node is added without a function of its own.
            let mut payload = to_json(&request)?;
            payload["name"] = json!(name);
            payload["handle"] = json!(ish_harness::conformance::handle_of_graph(graph)?);
            crate::host::call("workflow.graph.add_node", payload)?;
        }
    }
    Ok(())
}

/// The graph of a spec (entry, nodes, edges, conditional and parallel edges, reducers), built through the class.
pub fn graph_of(spec: &Value, handlers: &Handlers) -> Result<Graph, Error> {
    let mut options = GraphOptions::new();
    if let Some(entry) = spec["entry"].as_str() {
        options = options.entry(entry);
    }
    if let Some(steps) = spec["max_steps"].as_i64() {
        options = options.max_steps(steps);
    }
    if spec["compensate_on_failure"].as_bool() == Some(true) {
        options = options.compensate_on_failure(true);
    }
    let graph = Graph::new(options)?;
    for node in spec["nodes"].as_array().cloned().unwrap_or_default() {
        node_of(&graph, &node, handlers)?;
    }
    for (source, targets) in spec["edges"].as_object().cloned().unwrap_or_default() {
        for target in targets.as_array().cloned().unwrap_or_default() {
            graph.add_edge(source.clone(), target.as_str().unwrap_or_default())?;
        }
    }
    for (source, edge) in spec["conditional_edges"]
        .as_object()
        .cloned()
        .unwrap_or_default()
    {
        let branches: Vec<ConditionalBranch> = typed(edge["branches"].clone())?;
        graph.add_branch(
            source,
            branches,
            edge["default"].as_str().unwrap_or_default(),
        )?;
    }
    for (source, targets) in spec["parallel_edges"]
        .as_object()
        .cloned()
        .unwrap_or_default()
    {
        let targets: Vec<String> = typed(targets)?;
        graph.add_parallel(source, targets)?;
    }
    for (field, reducer) in spec["reducers"].as_object().cloned().unwrap_or_default() {
        let reducer: StateReducer = typed(reducer)?;
        graph.set_reducer(field, reducer)?;
    }
    Ok(graph)
}

/// The class call of a run: the workflow, the graph, the initial state and the request.
fn prepared(
    handle: &str,
    request: &Value,
    handlers: Handlers,
    cancel: Option<&Cancellation>,
) -> Result<(Workflow, Graph, Value, WorkflowGraphRunRequest), Error> {
    let graph = graph_of(&request["graph"], &handlers)?;
    let initial_state = request.get("initial_state").cloned().unwrap_or(Value::Null);
    let mut rest = request.as_object().cloned().unwrap_or_default();
    for member in ["graph", "initial_state", "handle"] {
        rest.remove(member);
    }
    rest.insert("initial_state".to_string(), initial_state.clone());
    let mut run: WorkflowGraphRunRequest = typed(Value::Object(rest))?;
    if let Handlers::Fallback(handler) = handlers {
        run = match handler {
            ToolHandler::Async(function) => run.fallback_async(move |args, cancel| {
                function(String::new(), Value::Object(args), Some(&cancel))
            }),
            blocking => run.fallback(crate::host::function_of(&blocking, "fallback")),
        };
    }
    run.cancellation = cancel.cloned();
    let workflow = rebind_workflow(
        &kept_workflow(handle),
        request["workflow_id"].as_str().unwrap_or_default(),
    );
    Ok((workflow, graph, initial_state, run))
}

/// `Workflow::run_graph_with` of `request` over the store `handle`; the response as JSON.
pub fn run_graph(
    handle: &str,
    request: &Value,
    handlers: Handlers,
    cancel: Option<&Cancellation>,
) -> Result<Value, Error> {
    let (workflow, graph, initial_state, run) = prepared(handle, request, handlers, cancel)?;
    let ran = workflow.run_graph_with(graph.clone(), initial_state, run);
    // The graph the runner built is closed when the call ends, whatever its outcome.
    let _ = graph.close();
    to_json(ran?)
}

/// The asynchronous form of [`run_graph`].
pub async fn run_graph_async(
    handle: &str,
    request: &Value,
    handlers: Handlers,
    cancel: Option<&Cancellation>,
) -> Result<Value, Error> {
    let (workflow, graph, initial_state, run) = prepared(handle, request, handlers, cancel)?;
    // Closed when the call ends, also when its future is dropped before it finished (a cancelled host task).
    let closing = ClosedOnDrop(graph.clone());
    let ran = workflow
        .run_graph_with_async(graph, initial_state, run)
        .await;
    drop(closing);
    to_json(ran?)
}

/// The graph a runner built, closed when this is dropped.
struct ClosedOnDrop(Graph);

impl Drop for ClosedOnDrop {
    fn drop(&mut self) {
        let _ = self.0.close();
    }
}

/// `Workflow::run_step_with` of `request` (step_name, step_key and the request members) over the store `handle`.
pub fn run_step(handle: &str, request: &Value, step: &Step) -> Result<Value, Error> {
    let mut rest = request.as_object().cloned().unwrap_or_default();
    let name = rest
        .remove("step_name")
        .and_then(|name| name.as_str().map(str::to_string))
        .unwrap_or_default();
    let key = rest
        .remove("step_key")
        .and_then(|key| key.as_str().map(str::to_string))
        .unwrap_or_default();
    rest.remove("handle");
    rest.insert("step_name".to_string(), json!(name));
    rest.insert("step_key".to_string(), json!(key));
    let run: WorkflowCallbackStepRunRequest = typed(Value::Object(rest))?;
    let (step, called) = (step.clone(), name.clone());
    let workflow = rebind_workflow(
        &kept_workflow(handle),
        request["workflow_id"].as_str().unwrap_or_default(),
    );
    to_json(workflow.run_step_with(
        name,
        key,
        move |args, cancel| step(&called, &Value::Object(args), &cancel),
        run,
    )?)
}
