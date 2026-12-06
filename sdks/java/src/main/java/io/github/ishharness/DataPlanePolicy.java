package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Objects;
import java.util.concurrent.CompletionStage;
import java.util.function.Function;

/** Rust-owned register access and data sanitization policy. */
public final class DataPlanePolicy implements AutoCloseable {
  private static final ObjectMapper JSON = new ObjectMapper();

  public record Rule(
      String agent_pattern, String source_tool_pattern, String target_tool_pattern, String mode) {
    public Rule(String agentPattern, String sourcePattern, String mode) {
      this(agentPattern, sourcePattern, null, mode);
    }
  }

  private final IshClient client;
  private final String handle;
  private final Function<JsonNode, ?> policyEngine;
  private final Function<JsonNode, ? extends CompletionStage<?>> asyncPolicyEngine;
  private boolean closed;

  public DataPlanePolicy(
      IshClient client,
      List<Rule> rules,
      String defaultMode,
      boolean maskSecrets,
      boolean maskPii,
      List<List<String>> customPatterns) {
    this(client, rules, defaultMode, maskSecrets, maskPii, customPatterns, null);
  }

  public DataPlanePolicy(
      IshClient client,
      List<Rule> rules,
      String defaultMode,
      boolean maskSecrets,
      boolean maskPii,
      List<List<String>> customPatterns,
      Function<JsonNode, ?> policyEngine) {
    this(client, rules, defaultMode, maskSecrets, maskPii, customPatterns, policyEngine, null);
  }

  private DataPlanePolicy(
      IshClient client,
      List<Rule> rules,
      String defaultMode,
      boolean maskSecrets,
      boolean maskPii,
      List<List<String>> customPatterns,
      Function<JsonNode, ?> policyEngine,
      Function<JsonNode, ? extends CompletionStage<?>> asyncPolicyEngine) {
    this.client = Objects.requireNonNull(client, "client");
    this.policyEngine = policyEngine;
    this.asyncPolicyEngine = asyncPolicyEngine;
    Map<String, Object> payload = new LinkedHashMap<>();
    payload.put("rules", rules);
    if (defaultMode != null) payload.put("default_mode", defaultMode);
    payload.put("mask_secrets", maskSecrets);
    payload.put("mask_pii", maskPii);
    payload.put("custom_patterns", customPatterns);
    this.handle = invoke("data_policy.create", payload).path("handle").asText();
  }

  public DataPlanePolicy(IshClient client) {
    this(client, List.of(), null, false, false, List.of(), null);
  }

  public DataPlanePolicy(IshClient client, Function<JsonNode, ?> policyEngine) {
    this(client, List.of(), null, false, false, List.of(), policyEngine);
  }

  /** Returns the Rust-owned policy handle for attachment to an AgentRequest. */
  public String handle() {
    return handle;
  }

  /** Create a policy whose host callback may complete asynchronously. */
  public static DataPlanePolicy withAsyncPolicy(
      IshClient client, Function<JsonNode, ? extends CompletionStage<?>> policyEngine) {
    return withAsyncPolicy(client, List.of(), null, false, false, List.of(), policyEngine);
  }

  /** Create an asynchronous callback policy with the same native rule and sanitization options. */
  public static DataPlanePolicy withAsyncPolicy(
      IshClient client,
      List<Rule> rules,
      String defaultMode,
      boolean maskSecrets,
      boolean maskPii,
      List<List<String>> customPatterns,
      Function<JsonNode, ? extends CompletionStage<?>> policyEngine) {
    return new DataPlanePolicy(
        client,
        rules,
        defaultMode,
        maskSecrets,
        maskPii,
        customPatterns,
        null,
        Objects.requireNonNull(policyEngine, "policyEngine"));
  }

  private Object invokePolicyEngine(JsonNode request) {
    if (policyEngine != null) return policyEngine.apply(request);
    if (asyncPolicyEngine != null)
      return asyncPolicyEngine.apply(request).toCompletableFuture().join();
    throw new DataPlanePolicyError("No custom policy engine is configured");
  }

  public boolean check(String agentName, String sourceTool, String targetTool) {
    return invoke(
            "data_policy.check",
            Map.of(
                "handle",
                handle,
                "agent_name",
                agentName,
                "source_tool",
                sourceTool,
                "target_tool",
                targetTool))
        .path("allowed")
        .asBoolean();
  }

  /** Returns the raw host decision for Rust to normalize during an agent run. */
  public JsonNode evaluateHostCallback(JsonNode request) {
    return evaluateHostCallback(request, null);
  }

  /**
   * Returns the raw host decision and cooperatively cancels asynchronous evaluation with the agent
   * run.
   */
  JsonNode evaluateHostCallback(JsonNode request, IshClient.CancellationToken cancellationToken) {
    if (policyEngine == null && asyncPolicyEngine == null)
      throw new DataPlanePolicyError("No custom policy engine is configured");
    try {
      if (cancellationToken != null && cancellationToken.isCancelled())
        throw new DataPlanePolicyError("StreamCancelled: execution cancelled");
      Object result =
          asyncPolicyEngine != null && cancellationToken != null
              ? awaitPolicy(asyncPolicyEngine.apply(request), cancellationToken)
              : invokePolicyEngine(request);
      if (cancellationToken != null && cancellationToken.isCancelled())
        throw new DataPlanePolicyError("StreamCancelled: execution cancelled");
      return JSON.valueToTree(result);
    } catch (RuntimeException error) {
      if (cancellationToken != null && cancellationToken.isCancelled())
        throw new DataPlanePolicyError("StreamCancelled: execution cancelled", error);
      throw new DataPlanePolicyError("Custom policy callback failed", error);
    }
  }

  private static Object awaitPolicy(
      CompletionStage<?> stage, IshClient.CancellationToken cancellationToken) {
    var future = stage.toCompletableFuture();
    while (true) {
      if (cancellationToken.isCancelled()) {
        future.cancel(true);
        throw new DataPlanePolicyError("StreamCancelled: execution cancelled");
      }
      try {
        return future.get(20, java.util.concurrent.TimeUnit.MILLISECONDS);
      } catch (java.util.concurrent.TimeoutException ignored) {
      } catch (InterruptedException error) {
        Thread.currentThread().interrupt();
        throw new DataPlanePolicyError("Asynchronous policy evaluation was interrupted", error);
      } catch (java.util.concurrent.ExecutionException error) {
        Throwable cause = error.getCause();
        if (cause instanceof RuntimeException runtime) throw runtime;
        throw new DataPlanePolicyError("Asynchronous policy evaluation failed", cause);
      }
    }
  }

  public String sanitize(String payload) {
    return invoke("data_policy.sanitize", Map.of("handle", handle, "payload", payload))
        .path("sanitized")
        .asText();
  }

  @Override
  public void close() {
    if (closed) return;
    invoke("handle.close", Map.of("handle", handle));
    closed = true;
  }

  private JsonNode invoke(String operation, Object payload) {
    return client.invoke(operation, JSON.valueToTree(payload));
  }


}
