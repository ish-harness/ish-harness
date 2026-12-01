package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import com.fasterxml.jackson.databind.node.ArrayNode;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Objects;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CompletionException;
import java.util.concurrent.CompletionStage;
import java.util.function.Function;

/** Runs operation-backed durable workflow steps through the shared Rust workflow engine. */
public final class DurableWorkflow implements AutoCloseable {
  private static final ObjectMapper JSON = new ObjectMapper();
  private final IshClient client;
  private final String workflowId;
  private final String persistenceHandle;
  private final boolean ownsPersistence;
  private final Object positionsLock = new Object();
  private String positionsHandle;
  private final ObjectNode workflowSpec = JSON.createObjectNode();
  private final ArrayNode workflowNodes = workflowSpec.putArray("nodes");
  private final ObjectNode workflowEdges = workflowSpec.putObject("edges");
  private final ObjectNode workflowParallel = workflowSpec.putObject("parallel_edges");
  private final ObjectNode workflowConditional = workflowSpec.putObject("conditional_edges");
  private final ObjectNode workflowReducers = workflowSpec.putObject("reducers");
  private final Map<String, Function<JsonNode, JsonNode>> workflowHandlers = new LinkedHashMap<>();
  private Integer workflowMaxSteps;
  private boolean workflowCompensate;
  private volatile boolean closed;

  @FunctionalInterface
  public interface HostStepExecutor {
    CompletionStage<JsonNode> execute(JsonNode input, WorkflowStepCancellationToken cancellation);
  }

  @FunctionalInterface
  public interface StepHandler { Object run(String name, JsonNode input) throws Exception; }

  public record HostStepOptions(
      Integer position,
      String stepKey,
      boolean requiresApproval,
      int retries,
      double backoffSeconds,
      double backoffFactor) {
    public HostStepOptions() {
      this(null, null, false, 0, 0.5, 2.0);
    }

    public HostStepOptions(
        String stepKey,
        boolean requiresApproval,
        int retries,
        double backoffSeconds,
        double backoffFactor) {
      this(null, stepKey, requiresApproval, retries, backoffSeconds, backoffFactor);
    }
  }

  public DurableWorkflow(IshClient client, String workflowId) {
    this(client, workflowId, (String) null);
  }

  public DurableWorkflow(IshClient client, String workflowId, String databasePath) {
    this.client = Objects.requireNonNull(client, "client");
    if (workflowId == null || workflowId.isBlank())
      throw new IllegalArgumentException("workflowId is required");
    this.workflowId = workflowId;
    Map<String, Object> request = new LinkedHashMap<>();
    if (databasePath == null) request.put("mode", "Memory");
    else {
      request.put("path", databasePath);
      request.put("mode", "DiskSync");
    }
    this.persistenceHandle =
        client.invoke("persistence.create", JSON.valueToTree(request)).path("handle").asText();
    this.ownsPersistence = true;
    if (persistenceHandle.isBlank())
      throw new IshClient.IshException("Rust did not return a workflow persistence handle");
  }

  public DurableWorkflow(IshClient client, String workflowId, PersistenceStore persistence) {
    this.client = Objects.requireNonNull(client, "client");
    if (workflowId == null || workflowId.isBlank()) throw new IllegalArgumentException("workflowId is required");
    this.workflowId = workflowId;
    this.persistenceHandle = Objects.requireNonNull(persistence, "persistence").handle();
    this.ownsPersistence = false;
  }

  public DurableWorkflow entry(String stepId) { workflowSpec.put("entry", stepId); return this; }
  public DurableWorkflow addStep(String id, String handler) { return addStep(id, handler, null); }
  public DurableWorkflow addNode(String id, String handler) { return addStep(id, handler); }
  public DurableWorkflow addStep(String id, String handler, JsonNode options) {
    ObjectNode node = workflowNodes.addObject().put("id", id).put("kind", "step").put("handler", handler);
    if (options != null && options.isObject()) options.fields().forEachRemaining(p -> node.set(p.getKey(), p.getValue().deepCopy()));
    return this;
  }
  public DurableWorkflow addNode(String id, String handler, JsonNode options) { return addStep(id, handler, options); }
  public DurableWorkflow addStep(String id, Function<JsonNode, JsonNode> handler) {
    workflowHandlers.put(id, handler); return addStep(id, id);
  }
  public DurableWorkflow addStep(String id, Function<JsonNode, JsonNode> handler, JsonNode options) {
    workflowHandlers.put(id, handler); return addStep(id, id, options);
  }
  public DurableWorkflow addJoinStep(String id, String handler) { return addStep(id, handler, JSON.valueToTree(Map.of("join", true))); }
  public DurableWorkflow addJoinStep(String id, Function<JsonNode, JsonNode> handler) {
    workflowHandlers.put(id, handler); return addJoinStep(id, id);
  }
  public DurableWorkflow addJoinStep(String id, Function<JsonNode, JsonNode> handler, JsonNode options) {
    workflowHandlers.put(id, handler);
    ObjectNode merged = options != null && options.isObject() ? ((ObjectNode) options.deepCopy()) : JSON.createObjectNode();
    merged.put("join", true);
    return addStep(id, id, merged);
  }
  public DurableWorkflow addJoinNode(String id, String handler) { return addJoinStep(id, handler); }
  public DurableWorkflow addMapStep(String id, String handler, String itemsPath, String outputKey, int maxConcurrency) {
    return addMapStep(id, handler, itemsPath, outputKey, maxConcurrency, null);
  }
  public DurableWorkflow addMapStep(String id, String handler, String itemsPath, String outputKey, int maxConcurrency, JsonNode options) {
    ObjectNode node = JSON.createObjectNode().put("id", id).put("kind", "map_fan_out").put("handler", handler)
        .put("items_path", itemsPath).put("output_key", outputKey).put("max_concurrency", maxConcurrency);
    if (options != null && options.isObject()) options.fields().forEachRemaining(p -> node.set(p.getKey(), p.getValue().deepCopy()));
    workflowNodes.add(node);
    return this;
  }
  public DurableWorkflow addMapStep(String id, Function<JsonNode, JsonNode> handler, String itemsPath, String outputKey, int maxConcurrency) {
    return addMapStep(id, handler, itemsPath, outputKey, maxConcurrency, null);
  }
  public DurableWorkflow addMapStep(String id, Function<JsonNode, JsonNode> handler, String itemsPath, String outputKey, int maxConcurrency, JsonNode options) {
    workflowHandlers.put(id, handler);
    ObjectNode node = JSON.createObjectNode().put("id", id).put("kind", "map_fan_out").put("handler", id)
        .put("items_path", itemsPath).put("output_key", outputKey).put("max_concurrency", maxConcurrency);
    if (options != null && options.isObject()) options.fields().forEachRemaining(p -> node.set(p.getKey(), p.getValue().deepCopy()));
    workflowNodes.add(node);
    return this;
  }
  public DurableWorkflow addMapNode(String id, String handler, String itemsPath, String outputKey, int maxConcurrency) { return addMapStep(id, handler, itemsPath, outputKey, maxConcurrency); }
  public DurableWorkflow addEdge(String from, String to) { addTarget(workflowEdges, from, to); return this; }
  public DurableWorkflow addParallel(String from, String... targets) {
    ArrayNode nodes = workflowParallel.putArray(from); for (String target : targets) nodes.add(target); return this;
  }
  public DurableWorkflow addParallelEdges(String from, String... targets) { return addParallel(from, targets); }
  public DurableWorkflow addConditional(String from, JsonNode branches, String defaultTo) {
    ObjectNode config = workflowConditional.putObject(from); config.set("branches", branches.deepCopy()); config.put("default", defaultTo); return this;
  }
  public DurableWorkflow addConditionalEdges(String from, JsonNode branches, String defaultTo) { return addConditional(from, branches, defaultTo); }
  public DurableWorkflow setReducer(String field, String reducer) { workflowReducers.put(field, reducer); return this; }
  public DurableWorkflow maxSteps(int max) { workflowMaxSteps = max; return this; }
  public DurableWorkflow compensateOnFailure(boolean enabled) { workflowCompensate = enabled; return this; }
  private ObjectNode workflowRequest() {
    workflowSpec.put("compensate_on_failure", workflowCompensate);
    if (workflowMaxSteps != null) workflowSpec.put("max_steps", workflowMaxSteps);
    return workflowSpec.deepCopy();
  }
  public JsonNode validate() { ensureOpen(); return client.invoke("workflow.graph.validate", JSON.valueToTree(Map.of("graph", workflowRequest()))); }
  public JsonNode run(JsonNode initialState, StepHandler handler) {
    ensureOpen();
    ObjectNode spec = workflowRequest();
    return client.runWorkflowGraph(spec.toString(), workflowId, initialState.toString(), persistenceHandle, (name, input) -> {
      Function<JsonNode, JsonNode> registered = workflowHandlers.get(name);
      if (registered != null) return JSON.writeValueAsString(registered.apply(input));
      if (handler == null) throw new IllegalStateException("No callback registered for workflow step '" + name + "'");
      try { return JSON.writeValueAsString(handler.run(name, input)); }
      catch (Exception error) { throw new RuntimeException(error); }
    });
  }
  public JsonNode run(JsonNode initialState) { return run(initialState, null); }
  private static void addTarget(ObjectNode map, String from, String to) {
    JsonNode current = map.get(from);
    ArrayNode targets = current instanceof ArrayNode array ? array : map.putArray(from);
    targets.add(to);
  }

  public JsonNode runStep(String stepName, String operation, JsonNode input) {
    return runStep(stepName, operation, input, null, null, null, false, 0, 0.5, 2.0);
  }

  public JsonNode runStep(
      String stepName,
      String operation,
      JsonNode input,
      Integer position,
      String stepKey,
      JsonNode basePayload,
      boolean requiresApproval,
      int retries,
      double backoffSeconds,
      double backoffFactor) {
    ensureOpen();
    if (position == null && stepKey == null) position = nextStepPosition(stepName);
    ObjectNode request =
        JSON.createObjectNode()
            .put("handle", persistenceHandle)
            .put("workflow_id", workflowId)
            .put("step_name", stepName)
            .put("operation", operation)
            .put("requires_approval", requiresApproval)
            .put("retries", retries)
            .put("backoff_seconds", backoffSeconds)
            .put("backoff_factor", backoffFactor);
    request.set("input", input == null ? JSON.getNodeFactory().nullNode() : input.deepCopy());
    if (position != null) request.put("position", position);
    if (stepKey != null) request.put("step_key", stepKey);
    if (basePayload != null) request.set("base_payload", basePayload.deepCopy());
    return client.invoke("workflow.run_step", request);
  }

  /** Run an async host callback under Rust-owned replay, approval, retry, and persistence rules. */
  public CompletionStage<JsonNode> runHostStep(
      String stepName,
      JsonNode input,
      Function<JsonNode, ? extends CompletionStage<JsonNode>> execute,
      HostStepOptions options) {
    Objects.requireNonNull(execute, "execute");
    return runHostStep(
        stepName,
        input,
        (value, cancellation) -> execute.apply(value),
        options,
        new WorkflowStepCancellationToken());
  }

  /**
   * Run with a caller-owned cooperative cancellation token. Cancellation marks the claim uncertain.
   */
  public CompletionStage<JsonNode> runHostStep(
      String stepName,
      JsonNode input,
      HostStepExecutor execute,
      HostStepOptions options,
      WorkflowStepCancellationToken cancellation) {
    ensureOpen();
    Objects.requireNonNull(execute, "execute");
    Objects.requireNonNull(cancellation, "cancellation");
    if (stepName == null || stepName.isBlank())
      throw new IllegalArgumentException("stepName is required");
    if (cancellation.isCancelled())
      return CompletableFuture.failedFuture(
          new java.util.concurrent.CancellationException("Durable workflow step was cancelled"));
    JsonNode value = input == null ? JSON.getNodeFactory().nullNode() : input.deepCopy();
    String stepKey = options == null ? null : options.stepKey();
    if (stepKey == null) {
      Integer position = options == null ? null : options.position();
      if (position == null) position = nextStepPosition(stepName);
      stepKey = stepKey(stepName, position, value);
    }
    String durableStepKey = stepKey;
    return CompletableFuture.supplyAsync(() -> {
      try (IshClient.CancellationToken nativeToken = client.newCancellationToken()) {
        AutoCloseable subscription = cancellation.onCancel(nativeToken::cancel);
        try {
          ObjectNode request = JSON.createObjectNode()
              .put("handle", persistenceHandle)
              .put("workflow_id", workflowId)
              .put("step_name", stepName)
              .put("step_key", durableStepKey);
          if (options != null) {
            request.put("requires_approval", options.requiresApproval());
            request.put("retries", options.retries());
            request.put("backoff_seconds", options.backoffSeconds());
            request.put("backoff_factor", options.backoffFactor());
          }
          request.set("input", value.deepCopy());
          return client.runWorkflowCallbackStep(JSON.writeValueAsString(request), stepName,
              callbackInput -> {
                try {
                  cancellation.throwIfCancelled();
                  CompletionStage<JsonNode> stage = execute.execute(callbackInput.deepCopy(), cancellation);
                  if (stage == null) return JSON.getNodeFactory().nullNode();
                  CompletableFuture<JsonNode> pending = stage.toCompletableFuture();
                  AutoCloseable abort = cancellation.onCancel(() -> pending.cancel(true));
                  try {
                    return pending.get();
                  } finally {
                    try { abort.close(); } catch (Exception ignored) {}
                  }
                } catch (Throwable error) {
                  throw new CompletionException(unwrap(error));
                }
              }, nativeToken);
        } catch (Throwable error) {
          throw new CompletionException(unwrap(error));
        } finally {
          try { subscription.close(); } catch (Exception ignored) {}
        }
      }
    }).thenApply(outcome -> {
      String status = outcome.path("status").asText();
      if ("pending_approval".equals(status))
        throw new CompletionException(new WorkflowStepApprovalRequiredException(
            stepName, outcome.path("snapshot_id").asText()));
      if (!"completed".equals(status))
        throw new CompletionException(new IshClient.IshException(
            "Unknown durable step state '" + status + "'"));
      JsonNode output = outcome.get("output");
      return output == null ? JSON.getNodeFactory().nullNode() : output.deepCopy();
    });
  }

  public CompletionStage<JsonNode> runHostStep(
      String stepName,
      JsonNode input,
      Function<JsonNode, ? extends CompletionStage<JsonNode>> execute) {
    return runHostStep(stepName, input, execute, null);
  }

  public CompletionStage<JsonNode> runHostStep(
      String stepName, JsonNode input, HostStepExecutor execute, HostStepOptions options) {
    return runHostStep(stepName, input, execute, options, new WorkflowStepCancellationToken());
  }

  public JsonNode runHostStepSync(
      String stepName,
      JsonNode input,
      Function<JsonNode, JsonNode> execute,
      HostStepOptions options) {
    return runHostStep(
            stepName,
            input,
            value -> CompletableFuture.completedFuture(execute.apply(value)),
            options)
        .toCompletableFuture()
        .join();
  }

  private static Throwable unwrap(Throwable error) {
    return error instanceof CompletionException && error.getCause() != null
        ? error.getCause()
        : error;
  }

  public String stepKey(String stepName, int position, JsonNode input) {
    ensureOpen();
    ObjectNode request =
        JSON.createObjectNode().put("step_name", stepName).put("position", position);
    request.set("input", input == null ? JSON.getNodeFactory().nullNode() : input.deepCopy());
    return client.invoke("workflow.step_key", request).path("step_key").asText();
  }

  public JsonNode decideStep(
      String status,
      JsonNode storedInput,
      JsonNode storedOutput,
      JsonNode input,
      boolean requiresApproval) {
    ensureOpen();
    ObjectNode request = JSON.createObjectNode().put("requires_approval", requiresApproval);
    if (status != null) request.put("status", status);
    if (storedInput != null) request.set("stored_input", storedInput.deepCopy());
    if (storedOutput != null) request.set("stored_output", storedOutput.deepCopy());
    request.set("input", input == null ? JSON.getNodeFactory().nullNode() : input.deepCopy());
    return client.invoke("workflow.step_decision", request);
  }

  public JsonNode retryPolicy(
      int retries, double backoffSeconds, double backoffFactor, Integer failedAttempt) {
    ensureOpen();
    ObjectNode request =
        JSON.createObjectNode()
            .put("retries", retries)
            .put("backoff_seconds", backoffSeconds)
            .put("backoff_factor", backoffFactor);
    if (failedAttempt != null) request.put("failed_attempt", failedAttempt);
    return client.invoke("workflow.retry_policy", request);
  }

  public void approve(String snapshotId) {
    ensureOpen();
    client.invoke(
        "workflow.approve",
        JSON.valueToTree(Map.of("handle", persistenceHandle, "snapshot_id", snapshotId)));
  }

  public void reject(String snapshotId, String feedback) {
    ensureOpen();
    ObjectNode request =
        JSON.createObjectNode().put("handle", persistenceHandle).put("snapshot_id", snapshotId);
    if (feedback != null) request.put("feedback", feedback);
    client.invoke("workflow.reject", request);
  }

  public void reject(String snapshotId) {
    reject(snapshotId, null);
  }

  public JsonNode reconcileClaim(
      String workflowId,
      String stepName,
      String stepKey,
      String resolution,
      JsonNode output,
      boolean processStopped,
      boolean safeToRetry) {
    ensureOpen();
    ObjectNode request =
        JSON.createObjectNode()
            .put("handle", persistenceHandle)
            .put("workflow_id", workflowId)
            .put("step_name", stepName)
            .put("step_key", stepKey)
            .put("resolution", resolution)
            .put("process_stopped", processStopped)
            .put("safe_to_retry", safeToRetry);
    if (output != null) request.set("output", output.deepCopy());
    return client.invoke("workflow.reconcile_claim", request);
  }

  public List<JsonNode> steps() {
    ensureOpen();
    List<JsonNode> result = new ArrayList<>();
    client
        .invoke(
            "persistence.workflow.steps",
            JSON.valueToTree(Map.of("handle", persistenceHandle, "workflow_id", workflowId)))
        .path("steps")
        .forEach(item -> result.add(item.deepCopy()));
    return List.copyOf(result);
  }

  public List<JsonNode> executionClaims() {
    ensureOpen();
    List<JsonNode> result = new ArrayList<>();
    client
        .invoke(
            "persistence.workflow.steps",
            JSON.valueToTree(Map.of("handle", persistenceHandle, "workflow_id", workflowId)))
        .path("execution_claims")
        .forEach(item -> result.add(item.deepCopy()));
    return List.copyOf(result);
  }

  private void ensureOpen() {
    if (closed) throw new IllegalStateException("DurableWorkflow is closed");
  }

  @Override
  public void close() {
    if (closed) return;
    if (ownsPersistence) client.invoke("handle.close", JSON.valueToTree(Map.of("handle", persistenceHandle)));
    synchronized (positionsLock) {
      if (closed) return;
      if (positionsHandle != null)
        client.invoke("handle.close", JSON.createObjectNode().put("handle", positionsHandle));
      closed = true;
    }
  }

  private int nextStepPosition(String stepName) {
    synchronized (positionsLock) {
      ensureOpen();
      if (positionsHandle == null)
        positionsHandle = client.invoke("workflow.positions.create", JSON.createObjectNode())
            .required("handle").asText();
      return client.invoke("workflow.positions.next",
          JSON.createObjectNode().put("handle", positionsHandle).put("step_name", stepName))
          .required("position").intValue();
    }
  }
}
