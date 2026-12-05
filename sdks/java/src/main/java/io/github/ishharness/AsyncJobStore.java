package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Objects;

/** Durable asynchronous delegation jobs managed by the shared Rust state machine. */
public final class AsyncJobStore implements AutoCloseable {
  private static final ObjectMapper JSON = new ObjectMapper();
  private final IshClient client;
  private final String handle;
  private boolean closed;

  String handle() {
    return handle;
  }

  JsonNode toolAction(String toolName, JsonNode arguments, List<String> subagents) {
    Map<String, Object> payload = new LinkedHashMap<>();
    payload.put("handle", handle);
    payload.put("tool_name", toolName);
    payload.put("arguments", arguments);
    payload.put("subagents", subagents);
    return client.invoke("async_jobs.tool_action", JSON.valueToTree(payload));
  }

  public AsyncJobStore(IshClient client) {
    this(client, null);
  }

  public AsyncJobStore(IshClient client, String databasePath) {
    this.client = Objects.requireNonNull(client, "client");
    Map<String, Object> payload = new LinkedHashMap<>();
    if (databasePath != null) payload.put("db_path", databasePath);
    this.handle =
        client.invoke("async_jobs.create", JSON.valueToTree(payload)).path("handle").asText();
    if (handle.isBlank())
      throw new IshClient.IshException("Rust did not return an async job store handle");
  }

  public JsonNode launch(String subagentName, String prompt) {
    return job("async_jobs.launch", Map.of("subagent_name", subagentName, "prompt", prompt));
  }

  public JsonNode get(String jobId) {
    JsonNode value = invoke("async_jobs.get", Map.of("job_id", jobId)).get("job");
    return value == null || value.isNull() ? null : value.deepCopy();
  }

  public List<JsonNode> list() {
    List<JsonNode> result = new ArrayList<>();
    invoke("async_jobs.list", Map.of()).path("jobs").forEach(item -> result.add(item.deepCopy()));
    return List.copyOf(result);
  }

  public JsonNode update(String jobId, String message) {
    return job("async_jobs.update", Map.of("job_id", jobId, "message", message));
  }

  public JsonNode complete(String jobId, String result) {
    return job("async_jobs.complete", Map.of("job_id", jobId, "result", result));
  }

  public JsonNode fail(String jobId, String error) {
    return job("async_jobs.fail", Map.of("job_id", jobId, "error", error));
  }

  public JsonNode cancel(String jobId) {
    return job("async_jobs.cancel", Map.of("job_id", jobId));
  }

  JsonNode recordCallbackResult(String jobId, String result, String error, boolean cancelled) {
    Map<String, Object> payload = new LinkedHashMap<>();
    payload.put("job_id", jobId);
    payload.put("cancelled", cancelled);
    if (!cancelled) {
      if (error != null) payload.put("error", error);
      else payload.put("result", result);
    }
    return invoke("async_jobs.callback_result", payload);
  }

  public JsonNode reconcile(String jobId, String outcome, String detail) {
    return job(
        "async_jobs.reconcile", Map.of("job_id", jobId, "outcome", outcome, "detail", detail));
  }

  public JsonNode claim(String workerId, double leaseSeconds) {
    JsonNode value =
        invoke("async_jobs.claim", Map.of("worker_id", workerId, "lease_seconds", leaseSeconds))
            .get("job");
    return value == null || value.isNull() ? null : value.deepCopy();
  }

  public JsonNode claim(String workerId) {
    JsonNode value = invoke("async_jobs.claim", Map.of("worker_id", workerId)).get("job");
    return value == null || value.isNull() ? null : value.deepCopy();
  }

  public JsonNode renew(String jobId, String workerId, String claimToken, double leaseSeconds) {
    return job(
        "async_jobs.renew",
        Map.of(
            "job_id",
            jobId,
            "worker_id",
            workerId,
            "claim_token",
            claimToken,
            "lease_seconds",
            leaseSeconds));
  }

  public JsonNode renew(String jobId, String workerId, String claimToken) {
    return job("async_jobs.renew", Map.of("job_id", jobId, "worker_id", workerId, "claim_token", claimToken));
  }

  public void release(String jobId, String workerId, String claimToken) {
    invoke(
        "async_jobs.release",
        Map.of("job_id", jobId, "worker_id", workerId, "claim_token", claimToken));
  }

  public JsonNode completeClaimed(String jobId, String workerId, String claimToken, String result) {
    return job(
        "async_jobs.complete_claimed",
        Map.of(
            "job_id", jobId, "worker_id", workerId, "claim_token", claimToken, "result", result));
  }

  public JsonNode failClaimed(String jobId, String workerId, String claimToken, String error) {
    return job(
        "async_jobs.fail_claimed",
        Map.of("job_id", jobId, "worker_id", workerId, "claim_token", claimToken, "error", error));
  }

  public JsonNode cancelClaimed(String jobId, String workerId, String claimToken) {
    return job(
        "async_jobs.cancel_claimed",
        Map.of("job_id", jobId, "worker_id", workerId, "claim_token", claimToken));
  }

  public JsonNode updateClaimed(String jobId, String workerId, String claimToken, String message) {
    return job(
        "async_jobs.update_claimed",
        Map.of(
            "job_id", jobId, "worker_id", workerId, "claim_token", claimToken, "message", message));
  }

  private JsonNode job(String operation, Map<String, ?> payload) {
    return invoke(operation, payload).path("job").deepCopy();
  }

  private JsonNode invoke(String operation, Map<String, ?> payload) {
    Map<String, Object> request = new LinkedHashMap<>(payload);
    request.put("handle", handle);
    return client.invoke(operation, JSON.valueToTree(request));
  }

  @Override
  public void close() {
    if (closed) return;
    invoke("handle.close", Map.of());
    closed = true;
  }
}
