// FacadeCases.java is TEST-HARNESS GLUE: the facade-method conformance cases (io.github.ishharness.PersistenceStore diagnostics,
// io.github.ishharness.ApprovalResumeSession, io.github.ishharness.DurableWorkflow methods) run through the generated facades. It decides nothing.
package io.github.ishharness.conformance;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import io.github.ishharness.*;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.concurrent.atomic.AtomicInteger;

final class FacadeCases {
  private FacadeCases() {}

  static JsonNode run(IshClient client, String kind) {
    try (var store = new io.github.ishharness.PersistenceStore(client)) {
      return switch (kind) {
        case "persistence_diagnostics" -> diagnostics(store);
        case "approval_resume_session" -> session(client, store);
        default -> workflow(client, store);
      };
    }
  }

  private static ArrayNode column(JsonNode rows, String field) {
    ArrayNode out = J.JSON.createArrayNode();
    rows.forEach(row -> out.add(row.get(field)));
    return out;
  }

  private static JsonNode diagnostics(io.github.ishharness.PersistenceStore store) {
    store.setDiagnosticCapacity(J.req(PersistenceTelemetryRequest.class, "diagnostic_capacity", 2));
    String[] ops = {"write", "flush", "close"};
    for (int i = 0; i < ops.length; i++) {
      store.recordDiagnostic(J.req(PersistenceTelemetryRequest.class, "operation", ops[i], "error_type", "IOError",
          "message", ops[i] + " failed", "timestamp", (double) (i + 1)));
    }
    JsonNode rows = J.node(store.diagnostics()).path("diagnostics");
    store.clearDiagnostics();
    int after = J.node(store.diagnostics()).path("diagnostics").size();
    for (double ms : new double[] {10, 20, 30, 40}) store.recordCommitLatency(J.req(PersistenceTelemetryRequest.class, "elapsed_ms", ms));
    ObjectNode out = J.JSON.createObjectNode();
    out.set("diagnostic_operations", column(rows, "operation"));
    out.set("diagnostic_messages", column(rows, "message"));
    out.set("diagnostic_timestamps", column(rows, "timestamp"));
    out.put("diagnostics_after_clear", after);
    out.set("latency_percentiles", J.node(store.getCommitLatencyPercentiles()));
    out.set("latency_samples", J.node(store.commitLatencySamples()));
    out.set("wal_mode", J.node(store.walMode()));
    return out;
  }

  private static boolean refused(Runnable action, String message) {
    try {
      action.run();
      return false;
    } catch (IshException error) {
      return message == null || String.valueOf(error.getMessage()).contains(message);
    }
  }

  private static JsonNode session(IshClient ops, io.github.ishharness.PersistenceStore store) {
    store.saveSnapshot(J.req(PersistenceSnapshotSaveRequest.class, "snapshot_id", "snap_session", "payload", Map.of(
        "snapshot_id", "snap_session", "trace_id", "tr_session", "status", "pending_approval", "step_index", 0,
        "history_json", "[]", "pending_actions_json", "[{\"id\":\"call_1\",\"name\":\"write\",\"arguments\":{}}]")));
    var begin = J.req(ApprovalResumeSessionBeginRequest.class, "snapshot_id", "snap_session");
    var session = new io.github.ishharness.ApprovalResumeSession(ops, begin, store);
    JsonNode first = J.node(session.state());
    boolean secondClaimRefused = refused(() -> new io.github.ishharness.ApprovalResumeSession(ops, begin, store), null);
    ArrayNode saved = J.JSON.createArrayNode();
    for (int i = 0; i < 2; i++) {
      saved.add(J.node(session.saveProgress(J.req(ApprovalResumeSessionSaveProgressRequest.class,
          "history", first.path("plan").path("history")))).path("revision"));
    }
    JsonNode now = J.node(session.state());
    boolean finished = session.finish(J.req(ApprovalResumeSessionFinishRequest.class, "status", "completed"));
    boolean secondFinishRefused = refused(session::finish, "already finished");
    JsonNode claim = J.node(store.getResumeClaim(J.req(PersistenceSnapshotGetResumeClaimRequest.class, "snapshot_id", "snap_session")));
    session.close();
    boolean closedRefused = refused(session::state, "Invalid approval session handle");
    ObjectNode out = J.JSON.createObjectNode();
    out.set("first_revision", first.path("revision"));
    out.put("claim_token_present", !first.path("claim_token").asText().isEmpty());
    out.set("finished_initially", first.path("finished"));
    out.set("plan_status", first.path("plan").path("status"));
    out.set("plan_action_ids", column(first.path("plan").path("actions"), "id"));
    out.put("second_claim_refused", secondClaimRefused);
    out.set("saved_revisions", saved);
    out.set("state_revision", now.path("revision"));
    out.put("claim_token_stable", now.path("claim_token").equals(first.path("claim_token")));
    out.put("finished", finished);
    out.put("second_finish_refused", secondFinishRefused);
    out.set("claim_status", claim.path("status"));
    out.put("closed_session_refused", closedRefused);
    return out;
  }

  private static io.github.ishharness.DurableWorkflow approvalGraph(IshClient ops, io.github.ishharness.PersistenceStore store, String workflowId, String node, Object output, AtomicInteger calls) {
    return new io.github.ishharness.DurableWorkflow(ops, workflowId, store)
        .addStep(node, input -> { calls.incrementAndGet(); return output; }, io.github.ishharness.WorkflowStepOptions.builder().requiresApproval(true).build())
        .entry(node).addEdge(node, "END");
  }

  private static JsonNode workflow(IshClient ops, io.github.ishharness.PersistenceStore store) {
    var wf = new io.github.ishharness.DurableWorkflow(ops, "wf-methods", store);
    var amount = Map.of("amount", 7);
    String stepKey = wf.stepKey(J.req(WorkflowStepKeyRequest.class, "step_name", "charge", "position", 0, "input", amount));
    JsonNode retry = J.node(wf.retryPolicy(J.req(WorkflowRetryPolicyRequest.class, "retries", 2, "backoff_seconds", 0.5,
        "backoff_factor", 2.0, "failed_attempt", 1)));
    JsonNode decision = J.node(wf.decideStep(J.req(WorkflowStepDecisionRequest.class, "status", "completed", "input", Map.of("a", 1),
        "stored_input", Map.of("a", 1), "stored_output", Map.of("ok", true))));
    JsonNode runStep = J.node(wf.runStep(J.req(WorkflowRunStepRequest.class, "operation", "crypto.sha256", "step_name", "hash",
        "input", Map.of("text", "hello"))));
    var charge = J.req(WorkflowCallbackStepRunRequest.class, "step_name", "charge", "step_key", "charge-1", "input", amount);
    boolean hostFailed;
    try {
      wf.runHostStep(charge, input -> { throw new IllegalStateException("boom"); });
      hostFailed = false;
    } catch (RuntimeException error) {
      hostFailed = true;
    }
    JsonNode reconcile = J.node(wf.reconcileClaim(J.req(WorkflowReconcileClaimRequest.class, "step_name", "charge", "step_key", "charge-1",
        "resolution", "completed", "output", Map.of("receipt", "r-1"), "process_stopped", true, "safe_to_retry", false)));
    JsonNode claimStatus = null;
    for (JsonNode claim : J.node(wf.executionClaims())) if (claim.path("step_key").asText().equals("charge-1")) claimStatus = claim.path("status");
    var replayCalls = new AtomicInteger();
    JsonNode replay = J.node(wf.runHostStep(charge, input -> { replayCalls.incrementAndGet(); return Map.of("x", 1); }));
    List<String> statuses = new ArrayList<>();
    for (JsonNode step : J.node(wf.steps())) statuses.add(step.path("step_name").asText() + ":" + step.path("status").asText());
    statuses.sort(null);
    var deployCalls = new AtomicInteger();
    var deploy = approvalGraph(ops, store, "wf-approve", "deploy", Map.of("deployed", true), deployCalls);
    JsonNode paused = J.node(deploy.run(Map.of()));
    deploy.approve(J.req(WorkflowApproveRequest.class, "snapshot_id", paused.path("snapshot_id").asText()));
    JsonNode approved = J.node(deploy.run(Map.of()));
    var publish = approvalGraph(ops, store, "wf-reject", "publish", Map.of("published", true), new AtomicInteger());
    JsonNode pending = J.node(publish.run(Map.of()));
    publish.reject(J.req(WorkflowRejectRequest.class, "snapshot_id", pending.path("snapshot_id").asText(), "feedback", "not now"));
    JsonNode rejected = J.node(publish.run(Map.of()));
    var gate = approvalGraph(ops, store, "wf-raise", "gate", Map.of(), new AtomicInteger()).raiseOnPendingApproval(true);
    boolean raised;
    try {
      gate.run(Map.of());
      raised = false;
    } catch (ApprovalRequiredException error) {
      raised = true;
    }
    ObjectNode retryOut = J.JSON.createObjectNode();
    retryOut.set("max_attempts", retry.path("max_attempts"));
    retryOut.set("delay_after_failure", retry.path("delay_after_failure"));
    ObjectNode out = J.JSON.createObjectNode();
    out.put("workflow_id", wf.workflowId());
    out.put("step_key", stepKey);
    out.set("retry_policy", retryOut);
    out.set("decision", decision.path("decision"));
    out.set("decision_output", decision.path("output"));
    out.set("run_step_status", runStep.path("status"));
    out.set("run_step_output", runStep.path("output"));
    out.put("host_step_failed", hostFailed);
    out.set("reconcile_resolved", reconcile.path("resolved"));
    out.set("reconcile_resolution", reconcile.path("resolution"));
    out.set("claim_status", claimStatus);
    out.set("replay_output", replay.path("output"));
    out.put("replay_callback_calls", replayCalls.get());
    out.set("step_statuses", J.node(statuses));
    out.set("pending_status", paused.path("status"));
    out.set("pending_node", paused.path("node_id"));
    out.set("approved_status", approved.path("status"));
    out.set("approved_state", approved.path("state"));
    out.put("approved_callback_calls", deployCalls.get());
    out.set("rejected_rerun_status", rejected.path("status"));
    out.put("raised_approval_required", raised);
    return out;
  }
}
