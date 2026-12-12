// Persistence.java is TEST-HARNESS GLUE, not SDK code. Positional adapters over the generated PersistenceStore facade and the
// typed runner.checkpoint.* operations, with the shapes the upstream runner calls. Each member builds the generated request
// record (J.req) and returns the response reshaped to what the runner reads; none of them decides anything.
package io.github.ishharness.conformance;

import com.fasterxml.jackson.databind.JsonNode;
import io.github.ishharness.*;
import java.math.BigInteger;
import java.util.List;

final class PersistenceStore implements AutoCloseable {
  enum SideEffectCapabilityTier { StableIdempotency, StatusLookup, Neither }

  enum SideEffectStatus { PendingIntent, CommittedIntent, Executed, Completed, Failed, ManualReconciliationRequired }

  record SideEffectIntent(String intentId, String stepId, String idempotencyKey, String toolName, String argumentsJson,
      SideEffectCapabilityTier capabilityTier, SideEffectStatus status, double createdAt, double updatedAt, String resultJson, String errorMessage) {}

  record IrreversibleIntentClaim(boolean claimed, String completedResultJson) {}

  record Snapshot(JsonNode payload, long revision) {}

  record SnapshotSaveResult(boolean saved, Long revision) {}

  record RingBufferStats(long head, long durableSequence, long buffered, long capacity) {}

  /** Adapts the runner's connector class to the generated connector interfaces; every method is a one-line forward. */
  private static final class Forward implements IStorageConnector {
    private final StorageConnector target;

    Forward(StorageConnector target) {
      this.target = target;
    }

    public JsonNode get(String collection, String key) { return target.get(collection, key); }
    public void put(String collection, String key, JsonNode record) { target.put(collection, key, record); }
    public boolean putIf(String collection, String key, JsonNode record, BigInteger expected) { return target.putIfUnsigned(collection, key, record, expected); }
    public List<JsonNode> scan(String collection) { return target.query(collection, null, null, false, null); }
    public boolean delete(String collection, String key) { return target.delete(collection, key); }
  }

  final io.github.ishharness.PersistenceStore facade;

  PersistenceStore(IshClient client) {
    facade = J.translate(() -> new io.github.ishharness.PersistenceStore(client.ops()));
  }

  PersistenceStore(IshClient client, String path, String mode, Number capacity, String overflowPolicy) {
    facade = J.translate(() -> new io.github.ishharness.PersistenceStore(client.ops(),
        J.req(PersistenceCreateRequest.class, "path", path, "mode", mode, "capacity", capacity, "overflow_policy", overflowPolicy)));
  }

  private PersistenceStore(io.github.ishharness.PersistenceStore facade) {
    this.facade = facade;
  }

  static PersistenceStore fromConnector(IshClient client, StorageConnector connector, String mode, Number capacity, String overflowPolicy) {
    return new PersistenceStore(J.translate(() -> client.ops().openStorageConnector(
        J.req(PersistenceOpenConnectorRequest.class, "mode", mode, "capacity", capacity, "overflow_policy", overflowPolicy), new Forward(connector))));
  }

  static PersistenceStore fromWorkflowAdapter(IshClient client, IWorkflowStepStore adapter) {
    return new PersistenceStore(J.translate(() -> client.ops().openWorkflowStepStore(adapter)));
  }

  String handle() {
    return facade.handle();
  }

  RingBufferStats ringBufferStats() {
    JsonNode stats = J.translate(() -> J.node(facade.getRingBufferStats()));
    return new RingBufferStats(stats.path("head").asLong(), stats.path("durable_seq").asLong(), stats.path("buffered").asLong(), stats.path("capacity").asLong());
  }

  void startTrace(String traceId) {
    startTrace(traceId, null, null, null);
  }

  void startTrace(String traceId, String agentName, String inputPrompt, Double startTime) {
    J.translate(() -> { facade.startTrace(J.req(PersistenceTraceStartRequest.class, "trace_id", traceId, "agent_name", agentName, "input_prompt", inputPrompt, "start_time", startTime)); return null; });
  }

  void finishTrace(String traceId) {
    finishTrace(traceId, null, null);
  }

  void finishTrace(String traceId, String status, Double endTime) {
    J.translate(() -> { facade.finishTrace(J.req(PersistenceTraceFinishRequest.class, "trace_id", traceId, "status", status, "end_time", endTime)); return null; });
  }

  JsonNode listTraces() {
    return listTraces(null);
  }

  JsonNode listTraces(Integer limit) {
    return J.translate(() -> J.node(facade.listTraces(J.req(PersistenceTraceListRequest.class, "limit", limit))));
  }

  void logSpan(String spanId, String traceId, String name, String entityType, JsonNode output, String parentSpanId, Double durationMs) {
    J.translate(() -> { facade.logSpan(J.req(PersistenceSpanLogRequest.class, "span_id", spanId, "trace_id", traceId, "name", name,
        "entity_type", entityType, "output", output, "parent_span_id", parentSpanId, "duration_ms", durationMs)); return null; });
  }

  JsonNode listSpans(String traceId) {
    return J.translate(() -> J.node(facade.listSpans(J.req(PersistenceSpanListRequest.class, "trace_id", traceId))));
  }

  void saveSessionMessage(String sessionId, String role, String content, JsonNode toolCalls, String toolCallId, String name, Double createdAt) {
    J.translate(() -> { facade.saveSessionMessage(J.req(PersistenceSessionSaveMessageRequest.class, "session_id", sessionId, "role", role,
        "content", content, "tool_calls", toolCalls, "tool_call_id", toolCallId, "name", name, "created_at", createdAt)); return null; });
  }

  JsonNode getSessionMessages(String sessionId) {
    return J.translate(() -> J.node(facade.getSessionMessages(J.req(PersistenceSessionGetMessagesRequest.class, "session_id", sessionId))));
  }

  String saveStep(String workflowId, String stepName, String snapshotId, String stepKey, String status, JsonNode input, JsonNode output, String error, Double durationMs) {
    return J.translate(() -> facade.saveStep(J.req(PersistenceStepSaveRequest.class, "workflow_id", workflowId, "step_name", stepName,
        "snapshot_id", snapshotId, "step_key", stepKey, "status", status, "input", input, "output", output, "error", error, "duration_ms", durationMs)));
  }

  JsonNode getStep(String snapshotId) {
    return J.translate(() -> J.nodeOrNull(facade.getStep(J.req(PersistenceStepGetRequest.class, "snapshot_id", snapshotId))));
  }

  JsonNode listWorkflows() {
    return listWorkflows(null);
  }

  JsonNode listWorkflows(Integer limit) {
    return J.translate(() -> J.node(facade.listWorkflows(J.req(PersistenceWorkflowListRequest.class, "limit", limit))));
  }

  IrreversibleIntentClaim claimIrreversibleIntent(SideEffectIntent intent) {
    var result = J.translate(() -> J.node(facade.claimIrreversibleIntent(J.req(PersistenceIntentClaimIrreversibleRequest.class, "intent", java.util.Map.ofEntries(
        java.util.Map.entry("intent_id", intent.intentId()), java.util.Map.entry("step_id", intent.stepId()), java.util.Map.entry("idempotency_key", intent.idempotencyKey()),
        java.util.Map.entry("tool_name", intent.toolName()), java.util.Map.entry("arguments_json", intent.argumentsJson()),
        java.util.Map.entry("capability_tier", intent.capabilityTier().name()), java.util.Map.entry("status", intent.status().name()),
        java.util.Map.entry("created_at", intent.createdAt()), java.util.Map.entry("updated_at", intent.updatedAt()),
        java.util.Map.entry("result_json", intent.resultJson() == null ? "" : intent.resultJson()), java.util.Map.entry("error_message", intent.errorMessage() == null ? "" : intent.errorMessage()))))));
    JsonNode completed = result.path("completed_result_json");
    return new IrreversibleIntentClaim(result.path("claimed").asBoolean(), completed.isTextual() ? completed.asText() : null);
  }

  long updateIntentStatus(String intentId, SideEffectStatus status, String resultJson, String error) {
    return J.translate(() -> facade.updateIntentStatus(J.req(PersistenceIntentUpdateRequest.class, "intent_id", intentId, "status", status.name(), "result_json", resultJson, "error", error)));
  }

  void saveSnapshot(String snapshotId, JsonNode payload, Double updatedAt) {
    J.translate(() -> { facade.saveSnapshot(J.req(PersistenceSnapshotSaveRequest.class, "snapshot_id", snapshotId, "payload", payload, "updated_at", updatedAt)); return null; });
  }

  Snapshot getSnapshot(String snapshotId) {
    JsonNode value = J.translate(() -> J.node(facade.getSnapshot(J.req(PersistenceSnapshotGetRequest.class, "snapshot_id", snapshotId))));
    return value == null || value.path("payload").isMissingNode() || value.path("payload").isNull() || !value.has("revision") ? null : new Snapshot(value.path("payload"), value.path("revision").asLong());
  }

  SnapshotSaveResult saveSnapshotClaimed(String snapshotId, long expectedRevision, String claimToken, JsonNode payload, Double updatedAt) {
    JsonNode value = J.translate(() -> J.node(facade.saveSnapshotClaimed(J.req(PersistenceSnapshotSaveClaimedRequest.class, "snapshot_id", snapshotId,
        "expected_revision", expectedRevision, "claim_token", claimToken, "payload", payload, "updated_at", updatedAt))));
    return new SnapshotSaveResult(value.path("saved").asBoolean(), value.hasNonNull("revision") ? value.path("revision").asLong() : null);
  }

  boolean claimResume(String snapshotId, long expectedRevision, String claimToken) {
    return J.translate(() -> facade.claimResume(J.req(PersistenceSnapshotClaimResumeRequest.class, "snapshot_id", snapshotId, "expected_revision", expectedRevision, "claim_token", claimToken)));
  }

  boolean finishResume(String snapshotId, String claimToken, String status) {
    return J.translate(() -> facade.finishResume(J.req(PersistenceSnapshotFinishResumeRequest.class, "snapshot_id", snapshotId, "claim_token", claimToken, "status", status)));
  }

  void setDiagnosticCapacity(int capacity) {
    J.translate(() -> { facade.setDiagnosticCapacity(J.req(PersistenceTelemetryRequest.class, "diagnostic_capacity", capacity)); return null; });
  }

  JsonNode diagnostics() {
    return J.translate(() -> J.node(facade.diagnostics())).path("diagnostics");
  }

  void clearDiagnostics() {
    J.translate(() -> { facade.clearDiagnostics(); return null; });
  }

  void recordDiagnostic(String operation, String errorType, String message, Double timestamp) {
    J.translate(() -> { facade.recordDiagnostic(J.req(PersistenceTelemetryRequest.class, "operation", operation, "error_type", errorType, "message", message, "timestamp", timestamp)); return null; });
  }

  void recordCommitLatency(double elapsedMs) {
    J.translate(() -> { facade.recordCommitLatency(J.req(PersistenceTelemetryRequest.class, "elapsed_ms", elapsedMs)); return null; });
  }

  JsonNode getCommitLatencyPercentiles() {
    return J.translate(() -> J.node(facade.getCommitLatencyPercentiles()));
  }

  void flush() {
    J.translate(() -> { facade.flush(); return null; });
  }

  @Override
  public void close() {
    facade.close();
  }
}

/** The typed runner.checkpoint.* operations on a persistence handle. */
final class RunnerCheckpointStore implements AutoCloseable {
  private final IshClient client;
  private final PersistenceStore persistence;
  private final io.github.ishharness.PersistenceStore store;

  RunnerCheckpointStore(IshClient client, PersistenceStore persistence) {
    this.client = client;
    this.persistence = persistence;
    store = persistence.facade;
  }

  PersistenceStore persistence() {
    return persistence;
  }

  JsonNode get(String runId) {
    JsonNode checkpoint = J.translate(() -> J.node(client.ops().runnerCheckpointGet(J.req(RunnerCheckpointGetRequest.class, "handle", store.handle(), "run_id", runId)))).path("checkpoint");
    return checkpoint.isMissingNode() || checkpoint.isNull() ? null : checkpoint;
  }

  JsonNode reconcile(String runId, long expectedRevision, long sequence, JsonNode state) {
    return J.translate(() -> J.node(client.ops().runnerCheckpointReconcile(J.req(RunnerCheckpointReconcileRequest.class, "handle", store.handle(),
        "run_id", runId, "expected_revision", expectedRevision, "sequence", sequence, "state", state)))).path("checkpoint");
  }

  void flush() {
    J.translate(() -> { store.flush(); return null; });
  }

  @Override
  public void close() {
    persistence.close();
  }
}
