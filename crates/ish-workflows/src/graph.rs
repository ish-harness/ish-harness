//! Declarative workflow graph definitions and Rust-owned validation,
//! predicates, and reducer semantics.

use crate::persistence::SqliteWalLogger;
use crate::{run_durable_step, DurableStepOutcome, StepFn};
use async_trait::async_trait;
use futures::{stream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value};
use std::collections::{BTreeMap, BTreeSet};
use tokio_util::sync::CancellationToken;

pub const DEFAULT_GRAPH_MAX_STEPS: usize = 50;

/// The error of a graph run whose cancellation token was cancelled before its next step.
pub const GRAPH_CANCELLED_ERROR: &str = "workflow graph cancelled";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct WorkflowGraph {
    pub entry: String,
    #[serde(default = "default_max_steps")]
    pub max_steps: usize,
    #[serde(default)]
    pub nodes: Vec<GraphNode>,
    #[serde(default)]
    pub edges: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub conditional_edges: BTreeMap<String, ConditionalEdges>,
    #[serde(default)]
    pub parallel_edges: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub reducers: BTreeMap<String, StateReducer>,
    #[serde(default)]
    pub compensate_on_failure: bool,
}

fn default_max_steps() -> usize {
    DEFAULT_GRAPH_MAX_STEPS
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct GraphNode {
    pub id: String,
    #[serde(default = "default_node_kind")]
    pub kind: GraphNodeKind,
    #[serde(default)]
    pub handler: String,
    #[serde(default)]
    pub output_key: Option<String>,
    #[serde(default)]
    pub items_path: Option<String>,
    #[serde(default)]
    pub max_concurrency: Option<usize>,
    #[serde(default)]
    pub max_visits: Option<usize>,
    #[serde(default)]
    pub requires_approval: bool,
    #[serde(default)]
    pub compensate: Option<String>,
    #[serde(default)]
    pub join: bool,
}

fn default_node_kind() -> GraphNodeKind {
    GraphNodeKind::Step
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum GraphNodeKind {
    Step,
    MapFanOut,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ConditionalEdges {
    pub branches: Vec<ConditionalBranch>,
    pub default: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ConditionalBranch {
    pub when: Condition,
    pub to: String,
}

/// A JSON predicate evaluated in Rust. `op` is one of the comparison
/// operators documented in [`ConditionOp`], or a combinator key (`all`,
/// `any`, `not`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum Condition {
    All {
        all: Vec<Condition>,
    },
    Any {
        any: Vec<Condition>,
    },
    Not {
        not: Box<Condition>,
    },
    Compare {
        op: ConditionOp,
        path: String,
        #[serde(default)]
        value: Option<Value>,
    },
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ConditionOp {
    Eq,
    Ne,
    Gt,
    Gte,
    Lt,
    Lte,
    In,
    NotIn,
    Contains,
    StartsWith,
    Exists,
    IsEmpty,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StateReducer {
    #[default]
    Replace,
    Append,
    MergeObject,
    Sum,
    Min,
    Max,
}

impl WorkflowGraph {
    /// Validate graph references and configuration before any callback runs.
    pub fn validate(&self) -> Result<(), String> {
        if self.entry.trim().is_empty() {
            return Err("workflow graph entry must not be empty".into());
        }
        if self.max_steps == 0 {
            return Err("workflow graph max_steps must be at least 1".into());
        }
        let mut nodes = BTreeMap::new();
        for node in &self.nodes {
            if node.id.trim().is_empty() {
                return Err("workflow graph node id must not be empty".into());
            }
            if nodes.insert(node.id.as_str(), node).is_some() {
                return Err(format!(
                    "workflow graph contains duplicate node '{}'",
                    node.id
                ));
            }
            if node.max_visits == Some(0) {
                return Err(format!(
                    "workflow graph node '{}' max_visits must be at least 1",
                    node.id
                ));
            }
            if node.kind == GraphNodeKind::MapFanOut {
                if node.handler.trim().is_empty()
                    || node.items_path.as_deref().unwrap_or("").trim().is_empty()
                {
                    return Err(format!(
                        "map fan-out node '{}' requires handler and items_path",
                        node.id
                    ));
                }
                if node.max_concurrency == Some(0) {
                    return Err(format!(
                        "map fan-out node '{}' max_concurrency must be at least 1",
                        node.id
                    ));
                }
                if node
                    .max_concurrency
                    .is_some_and(|limit| limit > tokio::sync::Semaphore::MAX_PERMITS)
                {
                    return Err(format!(
                        "map fan-out node '{}' max_concurrency exceeds the runtime permit limit",
                        node.id
                    ));
                }
            } else if node.handler.trim().is_empty() {
                return Err(format!(
                    "workflow graph node '{}' requires handler",
                    node.id
                ));
            }
        }
        if !nodes.contains_key(self.entry.as_str()) {
            return Err(format!(
                "workflow graph entry node '{}' does not exist",
                self.entry
            ));
        }
        let valid_target = |target: &str| target == "END" || nodes.contains_key(target);
        for (source, targets) in &self.edges {
            if !nodes.contains_key(source.as_str()) {
                return Err(format!("workflow edge source '{source}' does not exist"));
            }
            for target in targets {
                if !valid_target(target) {
                    return Err(format!("workflow edge target '{target}' does not exist"));
                }
            }
        }
        for (source, targets) in &self.parallel_edges {
            if !nodes.contains_key(source.as_str()) {
                return Err(format!("parallel edge source '{source}' does not exist"));
            }
            if targets.is_empty() {
                return Err(format!(
                    "parallel edge source '{source}' must have at least one target"
                ));
            }
            let mut unique = BTreeSet::new();
            for target in targets {
                if !valid_target(target) {
                    return Err(format!("parallel edge target '{target}' does not exist"));
                }
                if !unique.insert(target) {
                    return Err(format!(
                        "parallel edge source '{source}' contains duplicate target '{target}'"
                    ));
                }
            }
            let mut join_target: Option<&str> = None;
            for target in targets {
                let next = self
                    .edges
                    .get(target)
                    .filter(|edges| edges.len() == 1)
                    .and_then(|edges| edges.first())
                    .map(String::as_str)
                    .ok_or_else(|| {
                        format!(
                            "parallel branch '{target}' must have exactly one edge to a join node"
                        )
                    })?;
                if !nodes.get(next).is_some_and(|node| node.join) {
                    return Err(format!("parallel branches from '{source}' must converge on a node marked join; found '{next}'"));
                }
                if join_target.is_some_and(|existing| existing != next) {
                    return Err(format!(
                        "parallel branches from '{source}' do not converge on the same join node"
                    ));
                }
                join_target = Some(next);
            }
        }
        for (source, conditional) in &self.conditional_edges {
            if !nodes.contains_key(source.as_str()) {
                return Err(format!("conditional edge source '{source}' does not exist"));
            }
            if conditional.branches.is_empty() {
                return Err(format!(
                    "conditional edges from '{source}' require at least one branch"
                ));
            }
            if !valid_target(&conditional.default) {
                return Err(format!(
                    "conditional edge default target '{}' does not exist",
                    conditional.default
                ));
            }
            for branch in &conditional.branches {
                if !valid_target(&branch.to) {
                    return Err(format!(
                        "conditional edge target '{}' does not exist",
                        branch.to
                    ));
                }
                branch.when.validate()?;
            }
        }
        let mut reachable = BTreeSet::new();
        let mut pending = vec![self.entry.as_str()];
        while let Some(id) = pending.pop() {
            if id == "END" || !reachable.insert(id) {
                continue;
            }
            if let Some(targets) = self.edges.get(id) {
                pending.extend(targets.iter().map(String::as_str));
            }
            if let Some(targets) = self.parallel_edges.get(id) {
                pending.extend(targets.iter().map(String::as_str));
            }
            if let Some(conditional) = self.conditional_edges.get(id) {
                pending.push(conditional.default.as_str());
                pending.extend(conditional.branches.iter().map(|branch| branch.to.as_str()));
            }
        }
        for node in &self.nodes {
            if node.join && !reachable.contains(node.id.as_str()) {
                return Err(format!("workflow join node '{}' is unreachable", node.id));
            }
            if node.join
                && !self.parallel_edges.values().any(|branches| {
                    branches.iter().any(|branch| {
                        self.edges
                            .get(branch)
                            .is_some_and(|targets| targets.as_slice() == [node.id.as_str()])
                    })
                })
            {
                return Err(format!(
                    "workflow join node '{}' has no parallel branches",
                    node.id
                ));
            }
        }
        for id in &reachable {
            if *id == "END"
                || self.parallel_edges.contains_key(*id)
                || self.conditional_edges.contains_key(*id)
            {
                continue;
            }
            let edge_count = self.edges.get(*id).map_or(0, Vec::len);
            if edge_count == 0 {
                return Err(format!("workflow graph node '{id}' has no outgoing edge"));
            }
            if edge_count != 1 {
                return Err(format!("workflow graph node '{id}' requires conditional_edges or parallel_edges for multiple targets"));
            }
        }
        Ok(())
    }

    /// Choose the first matching conditional branch, else its required default.
    pub fn next_conditional(&self, node: &str, state: &Value) -> Option<&str> {
        let config = self.conditional_edges.get(node)?;
        Some(
            config
                .branches
                .iter()
                .find(|branch| branch.when.evaluate(state))
                .map_or(&config.default, |branch| &branch.to),
        )
    }

    /// Execute the graph with Rust-owned routing, reducers, loop bounds, and
    /// durable replay. The host supplies only named step callbacks.
    pub async fn run(
        &self,
        logger: &SqliteWalLogger,
        workflow_id: &str,
        initial_state: Value,
        handlers: &dyn StepHandler,
    ) -> Result<WorkflowRunOutcome, String> {
        self.run_cancelable(logger, workflow_id, initial_state, handlers, None)
            .await
    }

    /// Cancellation-aware form of [`WorkflowGraph::run`]. A cancelled token stops the run before
    /// its next step (node) with [`GRAPH_CANCELLED_ERROR`]; a step already running finishes (or
    /// fails) first, and a run cancelled while a step ran fails with [`GRAPH_CANCELLED_ERROR`]
    /// even when that step failed. A cancelled run is not compensated: compensation calls the
    /// host handlers the caller has just cancelled.
    pub async fn run_cancelable(
        &self,
        logger: &SqliteWalLogger,
        workflow_id: &str,
        initial_state: Value,
        handlers: &dyn StepHandler,
        cancellation: Option<CancellationToken>,
    ) -> Result<WorkflowRunOutcome, String> {
        self.validate()?;
        let node_map: BTreeMap<&str, &GraphNode> = self
            .nodes
            .iter()
            .map(|node| (node.id.as_str(), node))
            .collect();
        let mut state = initial_state;
        if !state.is_object() {
            return Err("workflow graph initial state must be a JSON object".into());
        }
        let mut current = self.entry.clone();
        let mut visits: BTreeMap<String, usize> = BTreeMap::new();
        let mut executed = 0usize;
        let mut completed: Vec<(Option<String>, Value)> = Vec::new();
        while current != "END" {
            if cancellation
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
            {
                return Err(GRAPH_CANCELLED_ERROR.into());
            }
            if executed >= self.max_steps {
                let error = format!("workflow graph max_steps exceeded ({})", self.max_steps);
                let error = self
                    .fail_with_compensation(
                        cancellation.as_ref(),
                        logger,
                        workflow_id,
                        handlers,
                        &completed,
                        error,
                    )
                    .await;
                return Err(error);
            }
            let node = node_map
                .get(current.as_str())
                .copied()
                .ok_or_else(|| format!("workflow graph node '{current}' does not exist"))?;
            let visit = visits.entry(node.id.clone()).or_default();
            *visit += 1;
            if node.max_visits.is_some_and(|max| *visit > max) {
                let error = format!(
                    "workflow graph max_visits exceeded for node '{}' ({})",
                    node.id,
                    node.max_visits.unwrap()
                );
                let error = self
                    .fail_with_compensation(
                        cancellation.as_ref(),
                        logger,
                        workflow_id,
                        handlers,
                        &completed,
                        error,
                    )
                    .await;
                return Err(error);
            }
            let node_cost = match graph_node_cost(node, &state) {
                Ok(cost) => cost,
                Err(error) => {
                    let error = self
                        .fail_with_compensation(
                            cancellation.as_ref(),
                            logger,
                            workflow_id,
                            handlers,
                            &completed,
                            error,
                        )
                        .await;
                    return Err(error);
                }
            };
            let Some(next_executed) = executed.checked_add(node_cost) else {
                let error = format!("workflow graph max_steps exceeded ({})", self.max_steps);
                let error = self
                    .fail_with_compensation(
                        cancellation.as_ref(),
                        logger,
                        workflow_id,
                        handlers,
                        &completed,
                        error,
                    )
                    .await;
                return Err(error);
            };
            if next_executed > self.max_steps {
                let error = format!("workflow graph max_steps exceeded ({})", self.max_steps);
                let error = self
                    .fail_with_compensation(
                        cancellation.as_ref(),
                        logger,
                        workflow_id,
                        handlers,
                        &completed,
                        error,
                    )
                    .await;
                return Err(error);
            }
            executed = next_executed;
            let visit_number = *visit;
            let step_key = format!("{}#v{}", node.id, visit_number);
            match execute_graph_node(
                logger,
                workflow_id,
                node,
                GraphNodeRun {
                    step_key,
                    visit: visit_number,
                    compensate_on_failure: self.compensate_on_failure,
                },
                state.clone(),
                handlers,
            )
            .await
            {
                Ok(outcome) if !outcome.pending.is_empty() => {
                    // A paused fan-out keeps the outputs of its completed items in the state.
                    if let Some(output) = outcome.output {
                        let patch = output_patch(node, output);
                        if patch.is_object() {
                            if let Err(error) = reduce_state(&mut state, &patch, &self.reducers) {
                                let error = self
                                    .fail_with_compensation(
                                        cancellation.as_ref(),
                                        logger,
                                        workflow_id,
                                        handlers,
                                        &completed,
                                        error,
                                    )
                                    .await;
                                return Err(error);
                            }
                        }
                    }
                    let pending = outcome
                        .pending
                        .into_iter()
                        .map(|snapshot_id| (node.id.clone(), snapshot_id))
                        .collect();
                    return Ok(pending_approval(pending, state, executed));
                }
                Ok(outcome) => {
                    let patch = output_patch(node, outcome.output.unwrap_or(Value::Null));
                    if patch.is_object() {
                        if let Err(error) = reduce_state(&mut state, &patch, &self.reducers) {
                            completed.push((node.compensate.clone(), state.clone()));
                            let error = self
                                .fail_with_compensation(
                                    cancellation.as_ref(),
                                    logger,
                                    workflow_id,
                                    handlers,
                                    &completed,
                                    error,
                                )
                                .await;
                            return Err(error);
                        }
                    }
                    completed.push((node.compensate.clone(), state.clone()));
                }
                Err(error) => {
                    if let Some(compensation) = error.compensation {
                        completed.push(compensation);
                    }
                    let error = self
                        .fail_with_compensation(
                            cancellation.as_ref(),
                            logger,
                            workflow_id,
                            handlers,
                            &completed,
                            error.message,
                        )
                        .await;
                    return Err(error);
                }
            }

            if let Some(targets) = self.parallel_edges.get(&current).cloned() {
                let mut futures = Vec::new();
                let base_state = state.clone();
                for target in targets {
                    let Some(branch) = node_map.get(target.as_str()).copied() else {
                        let error = format!("workflow graph node '{target}' does not exist");
                        let error = self
                            .fail_with_compensation(
                                cancellation.as_ref(),
                                logger,
                                workflow_id,
                                handlers,
                                &completed,
                                error,
                            )
                            .await;
                        return Err(error);
                    };
                    let count = {
                        let count = visits.entry(branch.id.clone()).or_default();
                        *count += 1;
                        *count
                    };
                    if branch.max_visits.is_some_and(|max| count > max) {
                        let error = format!(
                            "workflow graph max_visits exceeded for node '{}' ({})",
                            branch.id,
                            branch.max_visits.unwrap()
                        );
                        let error = self
                            .fail_with_compensation(
                                cancellation.as_ref(),
                                logger,
                                workflow_id,
                                handlers,
                                &completed,
                                error,
                            )
                            .await;
                        return Err(error);
                    }
                    let branch_cost = match graph_node_cost(branch, &base_state) {
                        Ok(cost) => cost,
                        Err(error) => {
                            let error = self
                                .fail_with_compensation(
                                    cancellation.as_ref(),
                                    logger,
                                    workflow_id,
                                    handlers,
                                    &completed,
                                    error,
                                )
                                .await;
                            return Err(error);
                        }
                    };
                    let Some(next_executed) = executed.checked_add(branch_cost) else {
                        let error =
                            format!("workflow graph max_steps exceeded ({})", self.max_steps);
                        let error = self
                            .fail_with_compensation(
                                cancellation.as_ref(),
                                logger,
                                workflow_id,
                                handlers,
                                &completed,
                                error,
                            )
                            .await;
                        return Err(error);
                    };
                    if next_executed > self.max_steps {
                        let error =
                            format!("workflow graph max_steps exceeded ({})", self.max_steps);
                        let error = self
                            .fail_with_compensation(
                                cancellation.as_ref(),
                                logger,
                                workflow_id,
                                handlers,
                                &completed,
                                error,
                            )
                            .await;
                        return Err(error);
                    }
                    executed = next_executed;
                    let branch_key = format!("{}#v{}", branch.id, count);
                    let branch_state = base_state.clone();
                    let compensate_on_failure = self.compensate_on_failure;
                    futures.push(async move {
                        let outcome = execute_graph_node(
                            logger,
                            workflow_id,
                            branch,
                            GraphNodeRun {
                                step_key: branch_key,
                                visit: count,
                                compensate_on_failure,
                            },
                            branch_state,
                            handlers,
                        )
                        .await;
                        (branch, outcome)
                    });
                }
                let outputs = futures::future::join_all(futures).await;
                let mut branch_join: Option<String> = None;
                let mut pending: Vec<(String, String)> = Vec::new();
                let mut branch_error: Option<String> = None;
                for (branch, result) in outputs {
                    let outcome = match result {
                        Ok(outcome) => outcome,
                        Err(error) => {
                            if let Some(compensation) = error.compensation {
                                completed.push(compensation);
                            }
                            branch_error.get_or_insert(error.message);
                            continue;
                        }
                    };
                    if !outcome.pending.is_empty() {
                        pending.extend(
                            outcome
                                .pending
                                .into_iter()
                                .map(|snapshot_id| (branch.id.clone(), snapshot_id)),
                        );
                        if let Some(output) = outcome.output {
                            let patch = output_patch(branch, output);
                            if patch.is_object() {
                                if let Err(error) = reduce_state(&mut state, &patch, &self.reducers)
                                {
                                    branch_error.get_or_insert(error);
                                }
                            }
                        }
                        continue;
                    }
                    let patch = output_patch(branch, outcome.output.unwrap_or(Value::Null));
                    if patch.is_object() {
                        if let Err(error) = reduce_state(&mut state, &patch, &self.reducers) {
                            completed.push((branch.compensate.clone(), state.clone()));
                            branch_error.get_or_insert(error);
                            continue;
                        }
                    }
                    completed.push((branch.compensate.clone(), state.clone()));
                    let next = self
                        .edges
                        .get(&branch.id)
                        .and_then(|edges| (edges.len() == 1).then(|| edges[0].clone()))
                        .or_else(|| {
                            branch_error.get_or_insert_with(|| {
                                format!(
                                    "parallel branch '{}' must have exactly one edge to a join node",
                                    branch.id
                                )
                            });
                            None
                        });
                    let Some(next) = next else { continue };
                    if branch_join
                        .as_ref()
                        .is_some_and(|existing| existing != &next)
                    {
                        branch_error.get_or_insert(
                            "parallel branches do not converge on the same join node".into(),
                        );
                        continue;
                    }
                    branch_join = Some(next);
                }
                if let Some(error) = branch_error {
                    let error = self
                        .fail_with_compensation(
                            cancellation.as_ref(),
                            logger,
                            workflow_id,
                            handlers,
                            &completed,
                            error,
                        )
                        .await;
                    return Err(error);
                }
                if !pending.is_empty() {
                    return Ok(pending_approval(pending, state, executed));
                }
                let Some(next) = branch_join else {
                    let error = self
                        .fail_with_compensation(
                            cancellation.as_ref(),
                            logger,
                            workflow_id,
                            handlers,
                            &completed,
                            "parallel group has no branches".into(),
                        )
                        .await;
                    return Err(error);
                };
                current = next;
                if !node_map.get(current.as_str()).is_some_and(|join| join.join) {
                    let error = self
                        .fail_with_compensation(
                            cancellation.as_ref(),
                            logger,
                            workflow_id,
                            handlers,
                            &completed,
                            format!("parallel branches must converge on a node marked join; found '{current}'"),
                        )
                        .await;
                    return Err(error);
                }
                continue;
            }
            if let Some(target) = self.next_conditional(&current, &state) {
                current = target.to_string();
            } else {
                let Some(targets) = self.edges.get(&current) else {
                    let error = self
                        .fail_with_compensation(
                            cancellation.as_ref(),
                            logger,
                            workflow_id,
                            handlers,
                            &completed,
                            format!("workflow graph node '{}' has no outgoing edge", current),
                        )
                        .await;
                    return Err(error);
                };
                if targets.len() != 1 {
                    let error = self
                        .fail_with_compensation(
                            cancellation.as_ref(),
                            logger,
                            workflow_id,
                            handlers,
                            &completed,
                            format!("workflow graph node '{}' requires conditional_edges or parallel_edges for multiple targets", current),
                        )
                        .await;
                    return Err(error);
                }
                current = targets[0].clone();
            }
        }
        Ok(WorkflowRunOutcome::Completed {
            state,
            executed_steps: executed,
        })
    }

    async fn compensate(
        &self,
        logger: &SqliteWalLogger,
        workflow_id: &str,
        handlers: &dyn StepHandler,
        completed: &[(Option<String>, Value)],
    ) -> Vec<String> {
        if !self.compensate_on_failure {
            return Vec::new();
        }
        let mut failures = Vec::new();
        for (compensate, state) in completed.iter().rev() {
            if let Some(compensate) = compensate.as_deref() {
                if let Err(error) = handlers.execute(compensate, state.clone()).await {
                    failures.push(format!("{compensate}: {error}"));
                }
            }
        }
        let _ = (logger, workflow_id);
        failures
    }

    /// The error of a run that failed with `primary_error`, after compensating its completed
    /// steps. A run whose token was cancelled fails with [`GRAPH_CANCELLED_ERROR`] and is not
    /// compensated, also when the failure is a step that saw the cancellation while it ran (a
    /// host step abandoned at the cancel, or one that cancelled the run itself): whether the
    /// step finished before Rust noticed the token is a race, the run's outcome is not.
    async fn fail_with_compensation(
        &self,
        cancellation: Option<&CancellationToken>,
        logger: &SqliteWalLogger,
        workflow_id: &str,
        handlers: &dyn StepHandler,
        completed: &[(Option<String>, Value)],
        primary_error: String,
    ) -> String {
        if cancellation.is_some_and(CancellationToken::is_cancelled) {
            return GRAPH_CANCELLED_ERROR.into();
        }
        let failures = self
            .compensate(logger, workflow_id, handlers, completed)
            .await;
        if failures.is_empty() {
            primary_error
        } else {
            format!(
                "{primary_error}; compensation failures: {}",
                failures.join("; ")
            )
        }
    }
}

fn graph_node_cost(node: &GraphNode, state: &Value) -> Result<usize, String> {
    match node.kind {
        GraphNodeKind::Step => Ok(1),
        GraphNodeKind::MapFanOut => json_path(state, node.items_path.as_deref().unwrap_or(""))
            .and_then(Value::as_array)
            .map(|items| items.len().max(1))
            .ok_or_else(|| {
                format!(
                    "map fan-out node '{}' items_path must resolve to an array",
                    node.id
                )
            }),
    }
}

/// What a node's output adds to the state: under `output_key`, or the output itself.
fn output_patch(node: &GraphNode, output: Value) -> Value {
    match &node.output_key {
        Some(key) => Value::Object(Map::from_iter([(key.clone(), output)])),
        None => output,
    }
}

/// The paused outcome of the steps waiting for approval, each `(node_id, snapshot_id)`, in
/// branch and item order. `pending` is not empty.
fn pending_approval(
    pending: Vec<(String, String)>,
    state: Value,
    executed_steps: usize,
) -> WorkflowRunOutcome {
    let approvals: Vec<Value> = pending
        .iter()
        .map(|(node_id, snapshot_id)| crate::sequence::sequence_step_approval(node_id, snapshot_id))
        .collect();
    let (node_id, snapshot_id) = pending.into_iter().next().unwrap_or_default();
    WorkflowRunOutcome::PendingApproval {
        approval: approvals.first().cloned().unwrap_or_default(),
        approvals,
        snapshot_id,
        node_id,
        state,
        executed_steps,
    }
}

#[async_trait]
pub trait StepHandler: Send + Sync {
    async fn execute(&self, handler: &str, input: Value) -> Result<Value, String>;
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum WorkflowRunOutcome {
    Completed {
        state: Value,
        executed_steps: usize,
    },
    PendingApproval {
        /// The first step waiting for approval; `approvals` lists them all.
        snapshot_id: String,
        node_id: String,
        state: Value,
        executed_steps: usize,
        /// The approval request every SDK can raise as-is: `{"reason", "snapshot_id", "action":
        /// {"name", "arguments"}}` with the node id as the step name (see
        /// [`crate::sequence::sequence_step_approval`]).
        #[serde(default)]
        approval: Value,
        /// The approval request of every step waiting for approval (parallel branches and map
        /// fan-out items), in branch and item order; the first is `approval`.
        #[serde(default)]
        approvals: Vec<Value>,
    },
}

struct NamedGraphStep<'a> {
    name: &'a str,
    handlers: &'a dyn StepHandler,
}
#[async_trait]
impl StepFn for NamedGraphStep<'_> {
    async fn execute(&self, input: Value) -> Result<Value, String> {
        self.handlers.execute(self.name, input).await
    }
}

struct GraphNodeRun {
    step_key: String,
    visit: usize,
    compensate_on_failure: bool,
}

/// A node that ran or paused. `pending` holds the snapshot ids waiting for approval; `output` is
/// then what a fan-out's completed items returned, with null for the others.
struct GraphNodeOutcome {
    output: Option<Value>,
    pending: Vec<String>,
}

struct GraphNodeError {
    message: String,
    compensation: Option<(Option<String>, Value)>,
}

impl From<String> for GraphNodeError {
    fn from(message: String) -> Self {
        Self {
            message,
            compensation: None,
        }
    }
}

async fn execute_graph_node(
    logger: &SqliteWalLogger,
    workflow_id: &str,
    node: &GraphNode,
    run: GraphNodeRun,
    state: Value,
    handlers: &dyn StepHandler,
) -> Result<GraphNodeOutcome, GraphNodeError> {
    let GraphNodeRun {
        step_key,
        visit,
        compensate_on_failure,
    } = run;
    if node.kind == GraphNodeKind::Step {
        let handler = NamedGraphStep {
            name: &node.handler,
            handlers,
        };
        return run_durable_step(
            logger,
            workflow_id,
            &node.id,
            &step_key,
            state,
            node.requires_approval,
            0,
            0.0,
            1.0,
            &handler,
        )
        .await
        .map(|outcome| GraphNodeOutcome {
            pending: pending_snapshot(&outcome).into_iter().collect(),
            output: outcome.output,
        })
        .map_err(GraphNodeError::from);
    }
    let items = json_path(&state, node.items_path.as_deref().unwrap_or(""))
        .and_then(Value::as_array)
        .ok_or_else(|| {
            GraphNodeError::from(format!(
                "map fan-out node '{}' items_path must resolve to an array",
                node.id
            ))
        })?
        .clone();
    let concurrency = node.max_concurrency.unwrap_or(1).max(1);
    let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(concurrency));
    let item_count = items.len();
    let mut pending = stream::iter(items.into_iter().enumerate().map(|(index, item)| {
        let semaphore = semaphore.clone();
        let state = state.clone();
        async move {
            let _permit = semaphore
                .acquire_owned()
                .await
                .map_err(|error| error.to_string())?;
            let mut input = state.clone();
            input
                .as_object_mut()
                .expect("graph state object")
                .insert("item".into(), item);
            input
                .as_object_mut()
                .expect("graph state object")
                .insert("index".into(), Value::from(index));
            let item_key = format!("{}#v{}:item:{}", node.id, visit, index);
            let adapter = NamedGraphStep {
                name: &node.handler,
                handlers,
            };
            let outcome = run_durable_step(
                logger,
                workflow_id,
                &node.id,
                &item_key,
                input,
                node.requires_approval,
                0,
                0.0,
                1.0,
                &adapter,
            )
            .await?;
            Ok::<_, String>((index, outcome))
        }
    }))
    .buffer_unordered(concurrency);
    let mut outputs: Vec<Option<Value>> = vec![None; item_count];
    let mut waiting: Vec<Option<String>> = vec![None; item_count];
    let mut failures = Vec::new();
    while let Some(result) = pending.next().await {
        let (index, outcome) = match result {
            Ok(result) => result,
            Err(error) => {
                failures.push(error);
                continue;
            }
        };
        waiting[index] = pending_snapshot(&outcome);
        outputs[index] = outcome.output;
    }

    let ordered = outputs
        .into_iter()
        .map(|value| value.unwrap_or(Value::Null))
        .collect::<Vec<_>>();
    if !failures.is_empty() {
        let compensation = if compensate_on_failure && node.compensate.is_some() {
            let mut compensation_state = state.clone();
            if let (Some(output_key), Some(object)) = (
                node.output_key.as_deref(),
                compensation_state.as_object_mut(),
            ) {
                object.insert(output_key.to_string(), Value::Array(ordered));
            }
            Some((node.compensate.clone(), compensation_state))
        } else {
            None
        };
        return Err(GraphNodeError {
            message: failures.join("; "),
            compensation,
        });
    }
    Ok(GraphNodeOutcome {
        output: Some(Value::Array(ordered)),
        pending: waiting.into_iter().flatten().collect(),
    })
}

fn pending_snapshot(outcome: &DurableStepOutcome) -> Option<String> {
    (outcome.status == "pending_approval").then(|| outcome.snapshot_id.clone().unwrap_or_default())
}

impl Condition {
    fn validate(&self) -> Result<(), String> {
        match self {
            Self::All { all } | Self::Any { any: all } => {
                if all.is_empty() {
                    return Err("condition combinator must not be empty".into());
                }
                for condition in all {
                    condition.validate()?;
                }
            }
            Self::Not { not } => not.validate()?,
            Self::Compare { op, path, value } => {
                if path.trim().is_empty()
                    && !matches!(op, ConditionOp::Exists | ConditionOp::IsEmpty)
                {
                    return Err("condition path must not be empty".into());
                }
                if !matches!(op, ConditionOp::Exists | ConditionOp::IsEmpty) && value.is_none() {
                    return Err(format!("condition '{op:?}' requires a value"));
                }
            }
        }
        Ok(())
    }

    pub fn evaluate(&self, state: &Value) -> bool {
        match self {
            Self::All { all } => all.iter().all(|condition| condition.evaluate(state)),
            Self::Any { any } => any.iter().any(|condition| condition.evaluate(state)),
            Self::Not { not } => !not.evaluate(state),
            Self::Compare { op, path, value } => {
                let actual = json_path(state, path);
                let expected = value.as_ref();
                match op {
                    ConditionOp::Eq => actual == expected,
                    ConditionOp::Ne => actual != expected,
                    ConditionOp::Gt => compare(actual, expected).is_some_and(|o| o.is_gt()),
                    ConditionOp::Gte => compare(actual, expected).is_some_and(|o| o.is_ge()),
                    ConditionOp::Lt => compare(actual, expected).is_some_and(|o| o.is_lt()),
                    ConditionOp::Lte => compare(actual, expected).is_some_and(|o| o.is_le()),
                    ConditionOp::In => {
                        expected.is_some_and(|container| contains(container, actual))
                    }
                    ConditionOp::NotIn => {
                        expected.is_some_and(|container| !contains(container, actual))
                    }
                    ConditionOp::Contains => {
                        actual.is_some_and(|container| contains(container, expected))
                    }
                    ConditionOp::StartsWith => actual
                        .and_then(Value::as_str)
                        .zip(expected.and_then(Value::as_str))
                        .is_some_and(|(a, b)| a.starts_with(b)),
                    ConditionOp::Exists => actual.is_some(),
                    ConditionOp::IsEmpty => actual.is_none_or(is_empty),
                }
            }
        }
    }
}

fn json_path<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    if path.is_empty() {
        return Some(root);
    }
    path.split('.').try_fold(root, |current, part| {
        if let Ok(index) = part.parse::<usize>() {
            current.get(index)
        } else {
            current.get(part)
        }
    })
}

fn is_empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
        _ => false,
    }
}

fn contains(container: &Value, item: Option<&Value>) -> bool {
    let Some(item) = item else {
        return false;
    };
    match container {
        Value::Array(items) => items.contains(item),
        Value::String(s) => item.as_str().is_some_and(|needle| s.contains(needle)),
        Value::Object(object) => item.as_str().is_some_and(|key| object.contains_key(key)),
        _ => false,
    }
}

fn compare(left: Option<&Value>, right: Option<&Value>) -> Option<std::cmp::Ordering> {
    match (left?, right?) {
        (Value::Number(a), Value::Number(b)) => compare_numbers(a, b),
        (Value::String(a), Value::String(b)) => Some(a.cmp(b)),
        _ => None,
    }
}

fn compare_numbers(left: &Number, right: &Number) -> Option<std::cmp::Ordering> {
    use std::cmp::Ordering;

    match (left.as_i64(), left.as_u64(), right.as_i64(), right.as_u64()) {
        (Some(left), _, Some(right), _) => Some(left.cmp(&right)),
        (Some(left), _, None, Some(right)) => Some(if left < 0 {
            Ordering::Less
        } else {
            (left as u64).cmp(&right)
        }),
        (None, Some(left), Some(right), _) => Some(if right < 0 {
            Ordering::Greater
        } else {
            left.cmp(&(right as u64))
        }),
        (None, Some(left), None, Some(right)) => Some(left.cmp(&right)),
        _ => left.as_f64()?.partial_cmp(&right.as_f64()?),
    }
}

/// Apply one object patch to graph state using deterministic per-key reducers.
pub fn reduce_state(
    state: &mut Value,
    patch: &Value,
    reducers: &BTreeMap<String, StateReducer>,
) -> Result<(), String> {
    let patch = patch
        .as_object()
        .ok_or("workflow node patch must be a JSON object")?;
    if !state.is_object() {
        *state = Value::Object(Map::new());
    }
    let target = state.as_object_mut().expect("state normalized to object");
    for (key, value) in patch {
        let reducer = reducers.get(key).copied().unwrap_or_default();
        let old = target.get(key).cloned();
        let merged = match reducer {
            StateReducer::Replace => value.clone(),
            StateReducer::Append => {
                let mut values = match old {
                    Some(Value::Array(items)) => items,
                    None => vec![],
                    Some(_) => {
                        return Err(format!("append reducer requires array state at '{key}'"))
                    }
                };
                match value {
                    Value::Array(items) => values.extend(items.clone()),
                    other => values.push(other.clone()),
                }
                Value::Array(values)
            }
            StateReducer::MergeObject => {
                let mut values = match old {
                    Some(Value::Object(object)) => object,
                    None => Map::new(),
                    Some(_) => {
                        return Err(format!(
                            "merge_object reducer requires object state at '{key}'"
                        ))
                    }
                };
                let additions = value.as_object().ok_or_else(|| {
                    format!("merge_object reducer requires object patch at '{key}'")
                })?;
                values.extend(additions.clone());
                Value::Object(values)
            }
            StateReducer::Sum | StateReducer::Min | StateReducer::Max => {
                let current = old.as_ref().and_then(as_number).unwrap_or(0.0);
                let next = as_number(value)
                    .ok_or_else(|| format!("numeric reducer requires number patch at '{key}'"))?;
                let result = match reducer {
                    StateReducer::Sum => current + next,
                    StateReducer::Min => {
                        if old.is_none() {
                            next
                        } else {
                            current.min(next)
                        }
                    }
                    StateReducer::Max => {
                        if old.is_none() {
                            next
                        } else {
                            current.max(next)
                        }
                    }
                    _ => unreachable!(),
                };
                Value::Number(Number::from_f64(result).ok_or_else(|| {
                    format!("numeric reducer produced non-finite value at '{key}'")
                })?)
            }
        };
        target.insert(key.clone(), merged);
    }
    Ok(())
}

fn as_number(value: &Value) -> Option<f64> {
    value.as_f64()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TestHandlers(AtomicUsize);

    #[async_trait]
    impl StepHandler for TestHandlers {
        async fn execute(&self, handler: &str, input: Value) -> Result<Value, String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            match handler {
                "increment" => {
                    let score = input.get("score").and_then(Value::as_f64).unwrap_or(0.0);
                    Ok(json!({"score": score + 0.5}))
                }
                "items" => {
                    let delay = input["item"].as_u64().unwrap_or_default();
                    tokio::time::sleep(std::time::Duration::from_millis(4 - delay.min(3))).await;
                    Ok(json!({"seen": input["item"].clone()}))
                }
                "branch_a" => {
                    tokio::time::sleep(std::time::Duration::from_millis(15)).await;
                    Ok(json!({"ordered":["a"],"sum":1}))
                }
                "branch_b" => Ok(json!({"ordered":["b"],"sum":2})),
                _ => Ok(json!({})),
            }
        }
    }

    #[test]
    fn validates_targets_entry_and_visit_bounds() {
        let mut graph: WorkflowGraph = serde_json::from_value(json!({
            "entry":"start",
            "nodes":[{"id":"start","handler":"start"}],
            "edges":{"start":["END"]}
        }))
        .unwrap();
        assert_eq!(graph.max_steps, DEFAULT_GRAPH_MAX_STEPS);
        assert!(graph.validate().is_ok());
        graph.edges.insert("start".into(), vec!["missing".into()]);
        assert!(graph.validate().unwrap_err().contains("target 'missing'"));
        graph.edges.insert("start".into(), vec!["END".into()]);
        graph.nodes[0].max_visits = Some(0);
        assert!(graph.validate().unwrap_err().contains("max_visits"));
    }

    #[test]
    fn rejects_map_concurrency_above_tokio_semaphore_limit() {
        let graph: WorkflowGraph = serde_json::from_value(json!({
            "entry":"map",
            "nodes":[{"id":"map","kind":"map_fan_out","handler":"items","items_path":"items","output_key":"out","max_concurrency":18446744073709551615u64}],
            "edges":{"map":["END"]}
        }))
        .unwrap();
        assert!(graph
            .validate()
            .unwrap_err()
            .contains("max_concurrency exceeds the runtime permit limit"));
    }

    #[test]
    fn condition_compares_wide_integer_json_values_exactly() {
        let condition: Condition = serde_json::from_value(json!({
            "op":"gt","path":"value","value":9007199254740992u64
        }))
        .unwrap();
        assert!(condition.evaluate(&json!({"value":9007199254740993u64})));
        assert!(!condition.evaluate(&json!({"value":9007199254740991u64})));
    }

    #[test]
    fn evaluates_ordered_json_path_predicates_and_combinators() {
        let state = json!({"review":{"score":0.9},"items":[{"status":"ready"}],"labels":["a","b"]});
        let condition: Condition = serde_json::from_value(json!({
            "all":[
                {"op":"gte","path":"review.score","value":0.8},
                {"op":"eq","path":"items.0.status","value":"ready"},
                {"not":{"op":"is_empty","path":"labels"}}
            ]
        }))
        .unwrap();
        assert!(condition.evaluate(&state));
        assert!(condition.validate().is_ok());
    }

    #[test]
    fn reducers_merge_deterministically_and_reject_invalid_shapes() {
        let reducers = BTreeMap::from([
            ("items".into(), StateReducer::Append),
            ("meta".into(), StateReducer::MergeObject),
            ("count".into(), StateReducer::Sum),
        ]);
        let mut state = json!({"items":["first"],"meta":{"a":1},"count":2});
        reduce_state(
            &mut state,
            &json!({"items":["second"],"meta":{"b":2},"count":3}),
            &reducers,
        )
        .unwrap();
        assert_eq!(
            state,
            json!({"items":["first","second"],"meta":{"a":1,"b":2},"count":5.0})
        );
        reduce_state(&mut state, &json!({"items":1}), &reducers).unwrap();
        assert_eq!(state["items"], json!(["first", "second", 1]));
    }

    #[tokio::test]
    async fn graph_executes_loop_map_fanout_and_ordered_parallel_reduction() {
        let logger = SqliteWalLogger::in_memory().unwrap();
        let handlers = TestHandlers(AtomicUsize::new(0));
        let graph: WorkflowGraph = serde_json::from_value(json!({
            "entry":"start",
            "max_steps":20,
            "nodes":[
                {"id":"start","handler":"start"},
                {"id":"map","kind":"map_fan_out","handler":"items","items_path":"items","output_key":"mapped","max_concurrency":2},
                {"id":"fork","handler":"start"},
                {"id":"a","handler":"branch_a"},
                {"id":"b","handler":"branch_b"},
                {"id":"join","handler":"start","join":true},
                {"id":"draft","handler":"increment","max_visits":2},
                {"id":"verify","handler":"verify"}
            ],
            "edges":{"start":["map"],"map":["fork"],"fork":["draft"],"a":["join"],"b":["join"],"join":["draft"],"draft":["verify"],"verify":["END"]},
            "parallel_edges":{"fork":["a","b"]},
            "conditional_edges":{"verify":{"branches":[{"when":{"op":"lt","path":"score","value":1.0},"to":"draft"}],"default":"END"}},
            "reducers":{"ordered":"append","sum":"sum"}
        })).unwrap();
        // The verify node needs to preserve the score field so the loop can
        // evaluate the condition after the draft node updates it.
        graph.validate().unwrap();
        let mut initial = json!({"items":[0,1,2],"score":0.0});
        // Start/Join test handlers return empty patches; map node outputs are
        // stored under `mapped`, and branches reduce in declaration order.
        let result = graph
            .run(&logger, "graph-run", initial.take(), &handlers)
            .await
            .unwrap();
        let WorkflowRunOutcome::Completed { state, .. } = result else {
            panic!("expected completion")
        };
        assert_eq!(state["mapped"], json!([{"seen":0},{"seen":1},{"seen":2}]));
        assert_eq!(state["ordered"], json!(["a", "b"]));
        assert_eq!(state["sum"], json!(3.0));
        assert_eq!(state["score"], json!(1.0));
        assert_eq!(handlers.0.load(Ordering::SeqCst), 12);
        // Re-running the same graph against the WAL must replay every completed
        // node and fan-out item without invoking the host callback again.
        let replay = graph
            .run(
                &logger,
                "graph-run",
                json!({"items":[0,1,2],"score":0.0}),
                &handlers,
            )
            .await
            .unwrap();
        let WorkflowRunOutcome::Completed {
            state: replay_state,
            ..
        } = replay
        else {
            panic!("expected replay completion")
        };
        assert_eq!(replay_state, state);
        assert_eq!(handlers.0.load(Ordering::SeqCst), 12);
    }

    #[tokio::test]
    async fn map_failure_drains_items_and_compensates_partial_results_before_prior_steps() {
        struct MapCompensationHandlers {
            calls: std::sync::Mutex<Vec<String>>,
            partial_state: std::sync::Mutex<Option<Value>>,
        }

        #[async_trait]
        impl StepHandler for MapCompensationHandlers {
            async fn execute(&self, handler: &str, input: Value) -> Result<Value, String> {
                self.calls.lock().unwrap().push(handler.to_string());
                match handler {
                    "map_item" => {
                        let item = input["item"].as_u64().unwrap();
                        if item == 1 {
                            Err("item one failed".into())
                        } else {
                            Ok(json!({"completed": item}))
                        }
                    }
                    "undo_map" => {
                        *self.partial_state.lock().unwrap() = Some(input);
                        Ok(json!({}))
                    }
                    _ => Ok(json!({})),
                }
            }
        }

        let logger = SqliteWalLogger::in_memory().unwrap();
        let handlers = MapCompensationHandlers {
            calls: std::sync::Mutex::new(Vec::new()),
            partial_state: std::sync::Mutex::new(None),
        };
        let graph: WorkflowGraph = serde_json::from_value(json!({
            "entry":"prepare",
            "compensate_on_failure":true,
            "nodes":[
                {"id":"prepare","handler":"prepare","compensate":"undo_prepare"},
                {"id":"map","kind":"map_fan_out","handler":"map_item","items_path":"items","output_key":"mapped","max_concurrency":1,"compensate":"undo_map"}
            ],
            "edges":{"prepare":["map"],"map":["END"]}
        }))
        .unwrap();

        let error = graph
            .run(
                &logger,
                "map-compensation",
                json!({"items":[0,1,2]}),
                &handlers,
            )
            .await
            .unwrap_err();

        assert!(error.contains("item one failed"));
        assert_eq!(
            handlers.partial_state.lock().unwrap().as_ref().unwrap()["mapped"],
            json!([{"completed":0}, null, {"completed":2}])
        );
        {
            let calls = handlers.calls.lock().unwrap();
            assert_eq!(calls.iter().filter(|call| *call == "map_item").count(), 3);
            let undo_map = calls.iter().position(|call| call == "undo_map").unwrap();
            let undo_prepare = calls
                .iter()
                .position(|call| call == "undo_prepare")
                .unwrap();
            assert!(
                undo_map < undo_prepare,
                "map compensation must precede prior steps"
            );
        }

        let error = graph
            .run(
                &logger,
                "map-compensation-all-fail",
                json!({"items":[1,1]}),
                &handlers,
            )
            .await
            .unwrap_err();
        assert!(error.contains("item one failed"));
        assert_eq!(
            handlers.partial_state.lock().unwrap().as_ref().unwrap()["mapped"],
            json!([null, null])
        );
    }

    #[tokio::test]
    async fn parallel_map_compensation_waits_for_all_sibling_branches() {
        struct ParallelMapHandlers {
            sibling_finished: std::sync::atomic::AtomicBool,
            compensation_saw_sibling_finished: std::sync::atomic::AtomicBool,
        }

        #[async_trait]
        impl StepHandler for ParallelMapHandlers {
            async fn execute(&self, handler: &str, input: Value) -> Result<Value, String> {
                match handler {
                    "map_item" => {
                        if input["item"] == 1 {
                            Err("map item failed".into())
                        } else {
                            Ok(json!({"item": input["item"]}))
                        }
                    }
                    "sibling" => {
                        tokio::task::yield_now().await;
                        self.sibling_finished
                            .store(true, std::sync::atomic::Ordering::SeqCst);
                        Ok(json!({"sibling": "done"}))
                    }
                    "undo_map" => {
                        self.compensation_saw_sibling_finished.store(
                            self.sibling_finished
                                .load(std::sync::atomic::Ordering::SeqCst),
                            std::sync::atomic::Ordering::SeqCst,
                        );
                        Ok(json!({}))
                    }
                    _ => Ok(json!({})),
                }
            }
        }

        let logger = SqliteWalLogger::in_memory().unwrap();
        let handlers = ParallelMapHandlers {
            sibling_finished: std::sync::atomic::AtomicBool::new(false),
            compensation_saw_sibling_finished: std::sync::atomic::AtomicBool::new(false),
        };
        let graph: WorkflowGraph = serde_json::from_value(json!({
            "entry":"start",
            "compensate_on_failure":true,
            "nodes":[
                {"id":"start","handler":"start"},
                {"id":"map","kind":"map_fan_out","handler":"map_item","items_path":"items","output_key":"mapped","max_concurrency":2,"compensate":"undo_map"},
                {"id":"sibling","handler":"sibling"},
                {"id":"join","handler":"join","join":true}
            ],
            "edges":{"map":["join"],"sibling":["join"],"join":["END"]},
            "parallel_edges":{"start":["map","sibling"]}
        }))
        .unwrap();

        let error = graph
            .run(
                &logger,
                "parallel-map-compensation",
                json!({"items":[0,1,2]}),
                &handlers,
            )
            .await
            .unwrap_err();

        assert!(
            error.contains("map item failed"),
            "unexpected error: {error}"
        );
        assert!(handlers
            .compensation_saw_sibling_finished
            .load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn parallel_branch_failure_runs_completed_node_compensation() {
        struct CompensationHandlers(std::sync::Mutex<Vec<String>>);

        #[async_trait]
        impl StepHandler for CompensationHandlers {
            async fn execute(&self, handler: &str, _input: Value) -> Result<Value, String> {
                self.0.lock().unwrap().push(handler.to_string());
                if handler == "fail" {
                    Err("parallel branch failed".into())
                } else {
                    Ok(json!({}))
                }
            }
        }

        let logger = SqliteWalLogger::in_memory().unwrap();
        let handlers = CompensationHandlers(std::sync::Mutex::new(Vec::new()));
        let graph: WorkflowGraph = serde_json::from_value(json!({
            "entry":"prepare",
            "compensate_on_failure":true,
            "nodes":[
                {"id":"prepare","handler":"prepare","compensate":"undo_prepare"},
                {"id":"fork","handler":"fork"},
                {"id":"bad","handler":"fail"},
                {"id":"good","handler":"good","compensate":"undo_good"},
                {"id":"join","handler":"join","join":true}
            ],
            "edges":{"prepare":["fork"],"bad":["join"],"good":["join"],"join":["END"]},
            "parallel_edges":{"fork":["bad","good"]}
        }))
        .unwrap();

        let error = graph
            .run(&logger, "parallel-compensation", json!({}), &handlers)
            .await
            .unwrap_err();

        assert_eq!(error, "parallel branch failed");
        let calls = handlers.0.lock().unwrap();
        assert!(calls.contains(&"undo_prepare".to_string()));
        assert!(calls.contains(&"undo_good".to_string()));
        assert_eq!(
            calls.iter().filter(|name| *name == "undo_prepare").count(),
            1
        );
        assert_eq!(calls.iter().filter(|name| *name == "undo_good").count(), 1);
        let undo_good = calls.iter().position(|name| name == "undo_good").unwrap();
        let undo_prepare = calls
            .iter()
            .position(|name| name == "undo_prepare")
            .unwrap();
        assert!(
            undo_good < undo_prepare,
            "saga compensation runs in reverse order"
        );
    }

    #[tokio::test]
    async fn parallel_map_branch_counts_all_items_before_dispatch() {
        let logger = SqliteWalLogger::in_memory().unwrap();
        let handlers = TestHandlers(AtomicUsize::new(0));
        let graph: WorkflowGraph = serde_json::from_value(json!({
            "entry":"fork",
            "max_steps":3,
            "nodes":[
                {"id":"fork","handler":"start"},
                {"id":"items","kind":"map_fan_out","handler":"items","items_path":"items"},
                {"id":"other","handler":"start"},
                {"id":"join","handler":"start","join":true}
            ],
            "edges":{"items":["join"],"other":["join"],"join":["END"]},
            "parallel_edges":{"fork":["items","other"]}
        }))
        .unwrap();

        let error = graph
            .run(
                &logger,
                "parallel-map-step-bound",
                json!({"items":[1,2,3]}),
                &handlers,
            )
            .await
            .unwrap_err();

        assert_eq!(error, "workflow graph max_steps exceeded (3)");
        assert_eq!(
            handlers.0.load(Ordering::SeqCst),
            1,
            "only the fork node runs before the full parallel branch cost is rejected"
        );
    }

    #[tokio::test]
    async fn reachable_node_without_route_is_rejected_before_callbacks() {
        let logger = SqliteWalLogger::in_memory().unwrap();
        let handlers = TestHandlers(AtomicUsize::new(0));
        let graph: WorkflowGraph = serde_json::from_value(json!({
            "entry":"prepare",
            "compensate_on_failure":true,
            "nodes":[
                {"id":"prepare","handler":"prepare","compensate":"undo_prepare"},
                {"id":"finish","handler":"finish"}
            ],
            "edges":{"prepare":["finish"]}
        }))
        .unwrap();

        assert_eq!(
            graph.validate().unwrap_err(),
            "workflow graph node 'finish' has no outgoing edge"
        );
        assert!(graph
            .run(&logger, "missing-route", json!({}), &handlers)
            .await
            .is_err());
        assert_eq!(
            handlers.0.load(Ordering::SeqCst),
            0,
            "invalid routing must be rejected before side effects run"
        );
    }

    #[tokio::test]
    async fn compensation_failure_is_reported_with_primary_error() {
        struct FailingCompensation;

        #[async_trait]
        impl StepHandler for FailingCompensation {
            async fn execute(&self, handler: &str, _input: Value) -> Result<Value, String> {
                match handler {
                    "forward" => Err("forward failed".into()),
                    "undo" => Err("undo failed".into()),
                    _ => Ok(json!({})),
                }
            }
        }

        let logger = SqliteWalLogger::in_memory().unwrap();
        let graph: WorkflowGraph = serde_json::from_value(json!({
            "entry":"prepare",
            "compensate_on_failure":true,
            "nodes":[
                {"id":"prepare","handler":"prepare","compensate":"undo"},
                {"id":"forward","handler":"forward"}
            ],
            "edges":{"prepare":["forward"],"forward":["END"]}
        }))
        .unwrap();

        let error = graph
            .run(
                &logger,
                "compensation-error",
                json!({}),
                &FailingCompensation,
            )
            .await
            .unwrap_err();

        assert_eq!(
            error,
            "forward failed; compensation failures: undo: undo failed"
        );
    }

    #[tokio::test]
    async fn approval_resume_replays_prior_graph_nodes_without_callbacks() {
        let logger = SqliteWalLogger::in_memory().unwrap();
        let handlers = TestHandlers(AtomicUsize::new(0));
        let graph: WorkflowGraph = serde_json::from_value(json!({
            "entry":"prepare",
            "nodes":[
                {"id":"prepare","handler":"start"},
                {"id":"deploy","handler":"deploy","requires_approval":true}
            ],
            "edges":{"prepare":["deploy"],"deploy":["END"]}
        }))
        .unwrap();
        let pending = graph
            .run(&logger, "approved-graph", json!({}), &handlers)
            .await
            .unwrap();
        let WorkflowRunOutcome::PendingApproval {
            snapshot_id,
            node_id,
            approval,
            ..
        } = pending
        else {
            panic!("expected approval pause")
        };
        assert_eq!(node_id, "deploy");
        assert_eq!(handlers.0.load(Ordering::SeqCst), 1);
        assert_eq!(
            approval,
            json!({
                "reason": "Workflow step 'deploy' requires manual approval.",
                "snapshot_id": snapshot_id,
                "action": {"name": "deploy", "arguments": {}},
            })
        );
        crate::approve_durable_step(&logger, &snapshot_id).unwrap();
        let resumed = graph
            .run(&logger, "approved-graph", json!({}), &handlers)
            .await
            .unwrap();
        assert!(matches!(resumed, WorkflowRunOutcome::Completed { .. }));
        assert_eq!(
            handlers.0.load(Ordering::SeqCst),
            2,
            "prepare replays; only deploy invokes callback after approval"
        );
    }

    #[tokio::test]
    async fn bounded_loop_fails_deterministically_at_max_steps() {
        let logger = SqliteWalLogger::in_memory().unwrap();
        let handlers = TestHandlers(AtomicUsize::new(0));
        let graph: WorkflowGraph = serde_json::from_value(json!({
            "entry":"loop",
            "max_steps":2,
            "nodes":[{"id":"loop","handler":"increment"}],
            "edges":{"loop":["loop"]}
        }))
        .unwrap();
        let error = graph
            .run(&logger, "bounded-graph", json!({"score":0.0}), &handlers)
            .await
            .unwrap_err();
        assert_eq!(error, "workflow graph max_steps exceeded (2)");
        assert_eq!(handlers.0.load(Ordering::SeqCst), 2);
    }

    /// Cancels its token when the named handler runs, so the run must stop before the next node.
    struct CancelAfter {
        calls: AtomicUsize,
        token: CancellationToken,
    }

    #[async_trait]
    impl StepHandler for CancelAfter {
        async fn execute(&self, handler: &str, input: Value) -> Result<Value, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if handler == "first" {
                self.token.cancel();
            }
            Ok(input)
        }
    }

    #[tokio::test]
    async fn cancelled_token_stops_the_graph_before_the_next_step() {
        let logger = SqliteWalLogger::in_memory().unwrap();
        let token = CancellationToken::new();
        let handlers = CancelAfter {
            calls: AtomicUsize::new(0),
            token: token.clone(),
        };
        let graph: WorkflowGraph = serde_json::from_value(json!({
            "entry":"first",
            "nodes":[{"id":"first","handler":"first"},{"id":"second","handler":"second"}],
            "edges":{"first":["second"],"second":["END"]}
        }))
        .unwrap();
        let error = graph
            .run_cancelable(&logger, "cancel-graph", json!({}), &handlers, Some(token))
            .await
            .unwrap_err();
        assert_eq!(error, GRAPH_CANCELLED_ERROR);
        assert_eq!(
            handlers.calls.load(Ordering::SeqCst),
            1,
            "second never runs"
        );

        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let error = graph
            .run_cancelable(
                &logger,
                "cancel-first",
                json!({}),
                &handlers,
                Some(cancelled),
            )
            .await
            .unwrap_err();
        assert_eq!(error, GRAPH_CANCELLED_ERROR);
        assert_eq!(
            handlers.calls.load(Ordering::SeqCst),
            1,
            "a cancelled run starts no step"
        );
    }

    /// Cancels its token inside "second" and then fails it, as a host step does when Rust
    /// abandons it at the cancel before its completion arrives.
    struct CancelThenFail {
        calls: std::sync::Mutex<Vec<String>>,
        token: CancellationToken,
    }

    #[async_trait]
    impl StepHandler for CancelThenFail {
        async fn execute(&self, handler: &str, input: Value) -> Result<Value, String> {
            self.calls.lock().unwrap().push(handler.to_string());
            if handler == "second" {
                self.token.cancel();
                return Err("operation cancelled".into());
            }
            Ok(input)
        }
    }

    #[tokio::test]
    async fn a_step_that_fails_after_the_cancel_fails_the_run_as_cancelled() {
        let logger = SqliteWalLogger::in_memory().unwrap();
        let token = CancellationToken::new();
        let handlers = CancelThenFail {
            calls: std::sync::Mutex::new(Vec::new()),
            token: token.clone(),
        };
        let graph: WorkflowGraph = serde_json::from_value(json!({
            "entry":"first",
            "nodes":[{"id":"first","handler":"first","compensate":"undo_first"},{"id":"second","handler":"second"}],
            "edges":{"first":["second"],"second":["END"]}
        }))
        .unwrap();
        let error = graph
            .run_cancelable(&logger, "cancel-fail", json!({}), &handlers, Some(token))
            .await
            .unwrap_err();
        assert_eq!(error, GRAPH_CANCELLED_ERROR);
        assert_eq!(
            *handlers.calls.lock().unwrap(),
            vec!["first".to_string(), "second".to_string()],
            "a cancelled run is not compensated"
        );
    }
}
