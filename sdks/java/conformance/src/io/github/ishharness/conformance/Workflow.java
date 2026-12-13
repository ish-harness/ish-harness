// Workflow.java is TEST-HARNESS GLUE, not SDK code. DurableWorkflow gives the runner the one object it was written against
// over three generated pieces: the typed graph entry point (workflowGraphRunHandlers), the callback-step entry point
// (workflowCallbackStepRunHandler) and the typed workflow.approve / workflow.reject / persistence.workflow_steps operations.
// Rust runs the graph and the durable step, claims, retries and approvals; this class only builds the typed requests and
// hands the host step functions to the generated entry points.
package io.github.ishharness.conformance;

import com.fasterxml.jackson.databind.JsonNode;
import io.github.ishharness.*;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.function.Function;

/** The host side of a custom workflow store: the generated connector interface, under the name the runner uses. */
interface WorkflowPersistenceAdapter extends WorkflowStepStore {}

final class DurableWorkflow implements AutoCloseable {
  @FunctionalInterface
  interface StepHandler {
    JsonNode handle(String name, JsonNode input) throws Exception;
  }

  record HostStepOptions(Integer position, String stepKey, Boolean requiresApproval, Integer retries, Double backoffSeconds, Double backoffFactor) {
    HostStepOptions(String stepKey, Boolean requiresApproval, Integer retries, Double backoffSeconds, Double backoffFactor) {
      this(null, stepKey, requiresApproval, retries, backoffSeconds, backoffFactor);
    }
  }

  private final IshClient client;
  private final String id;
  private final String handle;
  private final io.github.ishharness.PersistenceStore owned;
  private final WorkflowGraphBuilder graph = new WorkflowGraphBuilder();

  /** A workflow on its own persistence (Rust picks the mode for an omitted path). */
  DurableWorkflow(IshClient client, String workflowId) {
    this.client = client;
    id = workflowId;
    owned = J.translate(() -> new io.github.ishharness.PersistenceStore(client));
    handle = owned.handle();
  }

  DurableWorkflow(IshClient client, String workflowId, PersistenceStore store) {
    this.client = client;
    id = workflowId;
    owned = null;
    handle = store.handle();
  }

  DurableWorkflow entry(String node) { graph.entry(node); return this; }

  DurableWorkflow maxSteps(long value) { graph.maxSteps(value); return this; }

  DurableWorkflow addEdge(String from, String to) { graph.addEdge(from, to); return this; }

  DurableWorkflow addParallelEdges(String from, String... to) { graph.addParallelEdge(from, to); return this; }

  DurableWorkflow setReducer(String field, String reducer) {
    graph.setReducer(field, J.JSON.convertValue(reducer, StateReducer.class));
    return this;
  }

  DurableWorkflow addNode(String node, String handler) {
    return addNode(node, handler, null);
  }

  DurableWorkflow addNode(String node, String handler, JsonNode options) {
    Map<String, Object> wire = new LinkedHashMap<>();
    if (options != null) options.fields().forEachRemaining(entry -> wire.put(entry.getKey(), entry.getValue()));
    wire.put("id", node);
    wire.put("handler", handler);
    graph.addNode(J.JSON.convertValue(wire, GraphNode.class));
    return this;
  }

  DurableWorkflow addJoinNode(String node, String handler) {
    return addNode(node, handler, J.node(Map.of("join", true)));
  }

  DurableWorkflow addMapNode(String node, String handler, String itemsPath, String outputKey, Integer maxConcurrency) {
    graph.addNode(GraphNode.builder().id(node).kind(io.github.ishharness.GraphNodeKind.MAP_FAN_OUT).handler(handler)
        .itemsPath(itemsPath).outputKey(outputKey).maxConcurrency(maxConcurrency == null ? null : maxConcurrency.longValue()).build());
    return this;
  }

  DurableWorkflow addConditionalEdges(String from, JsonNode branches, String defaultTo) {
    graph.setConditionalEdge(from, J.req(ConditionalEdges.class, "branches", branches, "default", defaultTo));
    return this;
  }

  JsonNode run(JsonNode initialState, StepHandler step) {
    return J.translate(() -> J.node(client.workflowGraphRunHandlers(
        J.req(WorkflowGraphRunRequest.class, "handle", handle, "workflow_id", id, "graph", graph.build(), "initial_state", initialState),
        null, (name, input) -> step.handle(name, input))));
  }

  JsonNode runHostStep(String stepName, JsonNode input, Function<JsonNode, JsonNode> execute, HostStepOptions options) {
    WorkflowCallbackStepRunRequest request = J.req(WorkflowCallbackStepRunRequest.class, "handle", handle, "workflow_id", id, "step_name", stepName, "input", input,
        "step_key", options.stepKey(), "position", options.position(), "requires_approval", options.requiresApproval(),
        "retries", options.retries(), "backoff_seconds", options.backoffSeconds(), "backoff_factor", options.backoffFactor());
    JsonNode result = J.translate(() -> J.node(client.workflowCallbackStepRunHandler(request, execute::apply)));
    // The runner reads the step's own output once Rust reports the step completed, and Rust's whole answer (snapshot id) otherwise.
    return result.path("status").asText().equals("completed") ? result.path("output") : result;
  }

  void approve(String snapshotId) {
    J.translate(() -> client.workflowApprove(J.req(WorkflowApproveRequest.class, "handle", handle, "snapshot_id", snapshotId)));
  }

  void reject(String snapshotId, String feedback) {
    J.translate(() -> client.workflowReject(J.req(WorkflowRejectRequest.class, "handle", handle, "snapshot_id", snapshotId, "feedback", feedback)));
  }

  List<JsonNode> steps() {
    List<JsonNode> steps = new ArrayList<>();
    J.translate(() -> J.node(client.persistenceWorkflowSteps(J.req(PersistenceWorkflowStepsRequest.class, "handle", handle, "workflow_id", id)))).path("steps").forEach(steps::add);
    return steps;
  }

  @Override
  public void close() {
    if (owned != null) owned.close();
  }
}
