package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.util.Objects;
import java.math.BigInteger;

/** Typed access to Rust-owned trace, span, session, and workflow persistence. */
public final class PersistenceStore implements AutoCloseable {
  public record Snapshot(JsonNode payload, long revision) {}

  public record SnapshotSaveResult(boolean saved, Long revision) {}

  public record RingBufferStats(long head, long durableSequence, long buffered, long capacity) {}

  public enum SideEffectStatus {
    PendingIntent,
    CommittedIntent,
    Executed,
    Completed,
    Failed,
    ManualReconciliationRequired
  }

  public enum SideEffectCapabilityTier {
    StableIdempotency,
    StatusLookup,
    Neither
  }

  public record SideEffectIntent(
      String intentId,
      String stepId,
      String idempotencyKey,
      String toolName,
      String argumentsJson,
      SideEffectCapabilityTier capabilityTier,
      SideEffectStatus status,
      double createdAt,
      double updatedAt,
      String resultJson,
      String errorMessage) {}

  public record IrreversibleIntentClaim(boolean claimed, String completedResultJson) {}

  private static final ObjectMapper JSON = new ObjectMapper();
  private final IshClient client;
  private final String handle;
  private boolean closed;

  public PersistenceStore(IshClient client) {
    this(client, null, null, null, null);
  }

  public PersistenceStore(
      IshClient client, String path, String mode, Long capacity, String overflowPolicy) {
    this.client = Objects.requireNonNull(client, "client");
    ObjectNode request = JSON.createObjectNode();
    if (path != null) request.put("path", path);
    if (mode != null) request.put("mode", mode);
    if (capacity != null) request.put("capacity", capacity);
    if (overflowPolicy != null) request.put("overflow_policy", overflowPolicy);
    this.handle = client.invoke("persistence.create", request).path("handle").asText();
  }

  private PersistenceStore(IshClient client, String handle) {
    this.client = Objects.requireNonNull(client, "client");
    this.handle = Objects.requireNonNull(handle, "handle");
  }

  public static PersistenceStore fromWorkflowAdapter(IshClient client, WorkflowPersistenceAdapter adapter) {
    return new PersistenceStore(client, client.openWorkflowPersistenceAdapter(adapter));
  }

  public static PersistenceStore fromConnector(IshClient client, StorageConnector connector,
      String mode, long capacity, String overflowPolicy) {
    Objects.requireNonNull(client, "client");
    Objects.requireNonNull(connector, "connector");
    ObjectNode options = JSON.createObjectNode().put("mode", mode == null ? "DiskSync" : mode)
        .put("capacity", capacity).put("overflow_policy", overflowPolicy == null ? "Reject" : overflowPolicy);
    return new PersistenceStore(client, client.openStorageConnector(connector, options.toString()));
  }

  public static PersistenceStore fromConnector(IshClient client, StorageConnector connector) {
    return fromConnector(client, connector, "DiskSync", 1024, "Reject");
  }

  public String handle() {
    return handle;
  }

  public void awaitDurableAck(long sequence, Double timeoutMs) {
    ensureOpen();
    ObjectNode request = base().put("seq", sequence);
    if (timeoutMs != null) request.put("timeout_ms", timeoutMs);
    client.invoke("persistence.await_durable_ack", request);
  }

  public RingBufferStats ringBufferStats() {
    ensureOpen();
    JsonNode result = client.invoke("persistence.ring_buffer_stats", base());
    return new RingBufferStats(
        result.path("head").asLong(),
        result.path("durable_seq").asLong(),
        result.path("buffered").asLong(),
        result.path("capacity").asLong());
  }

  public void startTrace(String traceId, String agentName, String inputPrompt, Double startTime) {
    ensureOpen();
    ObjectNode r =
        base()
            .put("trace_id", traceId)
            .put("agent_name", agentName)
            .put("input_prompt", inputPrompt);
    if (startTime != null) r.put("start_time", startTime);
    client.invoke("persistence.trace.start", r);
  }

  public void startTrace(String traceId, String agentName, String inputPrompt) {
    startTrace(traceId, agentName, inputPrompt, null);
  }

  public void startTrace(String traceId, String agentName) {
    startTrace(traceId, agentName, "", null);
  }

  public void startTrace(String traceId) {
    startTrace(traceId, "agent", "", null);
  }

  public void finishTrace(String traceId, String status, Double endTime) {
    ensureOpen();
    ObjectNode r = base().put("trace_id", traceId).put("status", status);
    if (endTime != null) r.put("end_time", endTime);
    client.invoke("persistence.trace.finish", r);
  }

  public void finishTrace(String traceId, String status) {
    finishTrace(traceId, status, null);
  }

  public void finishTrace(String traceId) {
    finishTrace(traceId, "completed", null);
  }

  public JsonNode listTraces() {
    return listTraces(100);
  }

  public JsonNode listTraces(int limit) {
    ensureOpen();
    return client
        .invoke("persistence.trace.list", base().put("limit", limit))
        .path("traces")
        .deepCopy();
  }

  /** Lists traces with an exact unsigned-64-bit limit for connector implementations. */
  public JsonNode listTraces(BigInteger limit) {
    ensureOpen();
    if (limit == null || limit.signum() < 0 || limit.bitLength() > 64) {
      throw new IllegalArgumentException("limit must be an unsigned 64-bit integer");
    }
    ObjectNode request = base();
    request.put("limit", limit);
    return client.invoke("persistence.trace.list", request).path("traces").deepCopy();
  }

  public void logSpan(
      String spanId,
      String traceId,
      String name,
      String entityType,
      JsonNode output,
      String parentSpanId,
      Double durationMs) {
    ensureOpen();
    ObjectNode r =
        base()
            .put("span_id", spanId)
            .put("trace_id", traceId)
            .put("name", name)
            .put("entity_type", entityType);
    if (output != null) r.set("output", output);
    if (parentSpanId != null) r.put("parent_span_id", parentSpanId);
    if (durationMs != null) r.put("duration_ms", durationMs);
    client.invoke("persistence.span.log", r);
  }

  public JsonNode listSpans(String traceId) {
    ensureOpen();
    return client
        .invoke("persistence.span.list", base().put("trace_id", traceId))
        .path("spans")
        .deepCopy();
  }

  public void saveSessionMessage(
      String sessionId,
      String role,
      String content,
      JsonNode toolCalls,
      String toolCallId,
      String name,
      Double createdAt) {
    ensureOpen();
    ObjectNode r = base().put("session_id", sessionId).put("role", role);
    if (content != null) r.put("content", content);
    if (toolCalls != null) r.set("tool_calls", toolCalls);
    if (toolCallId != null) r.put("tool_call_id", toolCallId);
    if (name != null) r.put("name", name);
    if (createdAt != null) r.put("created_at", createdAt);
    client.invoke("persistence.session.save_message", r);
  }

  public JsonNode getSessionMessages(String sessionId) {
    ensureOpen();
    return client
        .invoke("persistence.session.get_messages", base().put("session_id", sessionId))
        .path("messages")
        .deepCopy();
  }

  public String saveStep(
      String workflowId,
      String stepName,
      String snapshotId,
      String stepKey,
      String status,
      JsonNode input,
      JsonNode output,
      String error,
      Double durationMs) {
    ensureOpen();
    ObjectNode r = base().put("workflow_id", workflowId).put("step_name", stepName);
    if (snapshotId != null) r.put("snapshot_id", snapshotId);
    if (stepKey != null) r.put("step_key", stepKey);
    if (status != null) r.put("status", status);
    if (input != null) r.set("input", input);
    if (output != null) r.set("output", output);
    if (error != null) r.put("error", error);
    if (durationMs != null) r.put("duration_ms", durationMs);
    return client.invoke("persistence.step.save", r).path("snapshot_id").asText();
  }

  public JsonNode getStep(String snapshotId) {
    ensureOpen();
    JsonNode value =
        client.invoke("persistence.step.get", base().put("snapshot_id", snapshotId)).get("step");
    return value == null || value.isNull() ? null : value.deepCopy();
  }

  public JsonNode getWorkflowSteps(String workflowId) {
    ensureOpen();
    return client
        .invoke("persistence.workflow.steps", base().put("workflow_id", workflowId))
        .path("steps")
        .deepCopy();
  }

  public JsonNode listWorkflows(int limit) {
    ensureOpen();
    return client
        .invoke("persistence.workflow.list", base().put("limit", limit))
        .path("workflows")
        .deepCopy();
  }

  public JsonNode listWorkflows() {
    return listWorkflows(100);
  }

  public long saveIntent(SideEffectIntent intent) {
    ensureOpen();
    Objects.requireNonNull(intent, "intent");
    ObjectNode value =
        JSON.createObjectNode()
            .put("intent_id", intent.intentId())
            .put("step_id", intent.stepId())
            .put("idempotency_key", intent.idempotencyKey())
            .put("tool_name", intent.toolName())
            .put("arguments_json", intent.argumentsJson())
            .put("capability_tier", intent.capabilityTier().name())
            .put("status", intent.status().name())
            .put("created_at", intent.createdAt())
            .put("updated_at", intent.updatedAt());
    if (intent.resultJson() != null) value.put("result_json", intent.resultJson());
    if (intent.errorMessage() != null) value.put("error_message", intent.errorMessage());
    ObjectNode request = base();
    request.set("intent", value);
    return client.invoke("persistence.intent.save", request).path("sequence").asLong();
  }

  public IrreversibleIntentClaim claimIrreversibleIntent(SideEffectIntent intent) {
    ensureOpen();
    Objects.requireNonNull(intent, "intent");
    ObjectNode value =
        JSON.createObjectNode()
            .put("intent_id", intent.intentId())
            .put("step_id", intent.stepId())
            .put("idempotency_key", intent.idempotencyKey())
            .put("tool_name", intent.toolName())
            .put("arguments_json", intent.argumentsJson())
            .put("capability_tier", intent.capabilityTier().name())
            .put("status", intent.status().name())
            .put("created_at", intent.createdAt())
            .put("updated_at", intent.updatedAt());
    if (intent.resultJson() != null) value.put("result_json", intent.resultJson());
    if (intent.errorMessage() != null) value.put("error_message", intent.errorMessage());
    ObjectNode request = base();
    request.set("intent", value);
    JsonNode result = client.invoke("persistence.intent.claim_irreversible", request);
    JsonNode completed = result.get("completed_result_json");
    return new IrreversibleIntentClaim(
        result.path("claimed").asBoolean(),
        completed == null || completed.isNull() ? null : completed.asText());
  }

  public JsonNode getIntent(String intentId) {
    ensureOpen();
    JsonNode value =
        client.invoke("persistence.intent.get", base().put("intent_id", intentId)).get("intent");
    return value == null || value.isNull() ? null : value.deepCopy();
  }

  public JsonNode getIntentByIdempotencyKey(String key) {
    ensureOpen();
    JsonNode value =
        client
            .invoke("persistence.intent.get_by_key", base().put("idempotency_key", key))
            .get("intent");
    return value == null || value.isNull() ? null : value.deepCopy();
  }

  public long updateIntentStatus(
      String intentId, SideEffectStatus status, String resultJson, String error) {
    ensureOpen();
    ObjectNode request = base().put("intent_id", intentId).put("status", status.name());
    if (resultJson != null) request.put("result_json", resultJson);
    if (error != null) request.put("error", error);
    return client.invoke("persistence.intent.update", request).path("sequence").asLong();
  }

  public void saveSnapshot(String snapshotId, JsonNode payload, Double updatedAt) {
    ensureOpen();
    ObjectNode r = base().put("snapshot_id", snapshotId);
    r.set("payload", Objects.requireNonNull(payload, "payload"));
    if (updatedAt != null) r.put("updated_at", updatedAt);
    client.invoke("persistence.snapshot.save", r);
  }

  public Snapshot getSnapshot(String snapshotId) {
    ensureOpen();
    JsonNode result =
        client.invoke("persistence.snapshot.get", base().put("snapshot_id", snapshotId));
    JsonNode payload = result.get("payload"), revision = result.get("revision");
    return payload == null || payload.isNull() || revision == null || revision.isNull()
        ? null
        : new Snapshot(payload.deepCopy(), revision.asLong());
  }

  public SnapshotSaveResult saveSnapshotClaimed(
      String snapshotId,
      long expectedRevision,
      String claimToken,
      JsonNode payload,
      Double updatedAt) {
    ensureOpen();
    ObjectNode r =
        base()
            .put("snapshot_id", snapshotId)
            .put("expected_revision", expectedRevision)
            .put("claim_token", claimToken);
    r.set("payload", Objects.requireNonNull(payload, "payload"));
    if (updatedAt != null) r.put("updated_at", updatedAt);
    JsonNode result = client.invoke("persistence.snapshot.save_claimed", r);
    JsonNode revision = result.get("revision");
    return new SnapshotSaveResult(
        result.path("saved").asBoolean(),
        revision == null || revision.isNull() ? null : revision.asLong());
  }

  public boolean claimResume(String snapshotId, long expectedRevision, String claimToken) {
    ensureOpen();
    return client
        .invoke(
            "persistence.snapshot.claim_resume",
            base()
                .put("snapshot_id", snapshotId)
                .put("expected_revision", expectedRevision)
                .put("claim_token", claimToken))
        .path("claimed")
        .asBoolean();
  }

  public boolean finishResume(String snapshotId, String claimToken, String status) {
    ensureOpen();
    return client
        .invoke(
            "persistence.snapshot.finish_resume",
            base()
                .put("snapshot_id", snapshotId)
                .put("claim_token", claimToken)
                .put("status", status))
        .path("finished")
        .asBoolean();
  }

  public JsonNode getResumeClaim(String snapshotId) {
    ensureOpen();
    JsonNode value =
        client
            .invoke("persistence.snapshot.get_resume_claim", base().put("snapshot_id", snapshotId))
            .get("claim");
    return value == null || value.isNull() ? null : value.deepCopy();
  }

  public boolean reconcileResume(
      String snapshotId, String resolution, boolean processStopped, boolean safeToRetry) {
    ensureOpen();
    return client
        .invoke(
            "persistence.snapshot.reconcile_resume",
            base()
                .put("snapshot_id", snapshotId)
                .put("resolution", resolution)
                .put("process_stopped", processStopped)
                .put("safe_to_retry", safeToRetry))
        .path("reconciled")
        .asBoolean();
  }

  public void setDiagnosticCapacity(long capacity) {
    ensureOpen();
    client.invoke("persistence.telemetry", base().put("action", "configure").put("diagnostic_capacity", capacity));
  }
  public JsonNode diagnostics() {
    ensureOpen();
    return client.invoke("persistence.telemetry", base().put("action", "diagnostics")).get("diagnostics");
  }
  public void clearDiagnostics() {
    ensureOpen();
    client.invoke("persistence.telemetry", base().put("action", "clear_diagnostics"));
  }
  public void recordDiagnostic(String operation, String errorType, String message, Double timestamp) {
    ensureOpen();
    ObjectNode request = base().put("action", "record_diagnostic").put("operation", operation).put("error_type", errorType).put("message", message);
    if (timestamp != null) request.put("timestamp", timestamp);
    client.invoke("persistence.telemetry", request);
  }
  public void recordCommitLatency(double elapsedMs) {
    ensureOpen();
    client.invoke("persistence.telemetry", base().put("action", "record_latency").put("elapsed_ms", elapsedMs));
  }
  public JsonNode getCommitLatencyPercentiles() {
    ensureOpen();
    return client.invoke("persistence.telemetry", base().put("action", "latency_percentiles"));
  }

  public void flush() {
    ensureOpen();
    client.invoke("persistence.flush", base());
  }

  @Override
  public void close() {
    if (closed) return;
    client.invoke("handle.close", base());
    closed = true;
  }

  private ObjectNode base() {
    return JSON.createObjectNode().put("handle", handle);
  }

  private void ensureOpen() {
    if (closed) throw new IllegalStateException("PersistenceStore is closed");
  }
}
