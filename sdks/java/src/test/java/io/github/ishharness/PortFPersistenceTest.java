package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.nio.file.Path;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CompletionException;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

/** Ported from OpsCoveragePersistenceTest: approval inspect/reconcile and workflow claim reconciliation. */
class PortFPersistenceTest {
  private static final ObjectMapper JSON = new ObjectMapper();

  private static void saveApprovalSnapshot(IshClient ish, String handle, String id) {
    ObjectNode snapshot = JSON.createObjectNode()
        .put("snapshot_id", id)
        .put("trace_id", "tr_" + id)
        .put("status", "pending_approval")
        .put("step_index", 0)
        .put("history_json", "[]")
        .put("pending_actions_json", "[{\"id\":\"call-1\",\"name\":\"write\",\"arguments\":{}}]");
    ish.invoke("persistence.snapshot.save",
        JSON.createObjectNode().put("handle", handle).put("snapshot_id", id).set("payload", snapshot));
  }

  private static boolean reconcileResume(IshClient ish, String handle, String snapshot, String resolution,
      boolean processStopped, boolean safeToRetry) {
    return ish.invoke("persistence.snapshot.reconcile_resume", JSON.createObjectNode()
        .put("handle", handle).put("snapshot_id", snapshot).put("resolution", resolution)
        .put("process_stopped", processStopped).put("safe_to_retry", safeToRetry)).path("reconciled").asBoolean();
  }

  @Test
  void approvalInspectAndReconcileResumeFollowRustClaimState(@TempDir Path dir) {
    try (IshClient ish = IshClient.load()) {
      String handle = ish.ops().persistenceCreate(
          PersistenceCreateRequest.builder().path(dir.resolve("p.sqlite").toString()).build()).handle();
      IshException missing = assertThrows(IshException.class, () -> ish.invoke("approval.resume.inspect",
          JSON.createObjectNode().put("handle", handle).put("snapshot_id", "snap_absent")));
      assertTrue(missing.getMessage().contains("not found"), missing.getMessage());

      saveApprovalSnapshot(ish, handle, "snap_inspect");
      JsonNode inspected = ish.invoke("approval.resume.inspect",
          JSON.createObjectNode().put("handle", handle).put("snapshot_id", "snap_inspect"));
      assertFalse(inspected.isNull());
      assertTrue(inspected.toString().contains("snap_inspect"), inspected.toString());

      // Nothing has claimed the snapshot yet, so there is no interrupted claim to reconcile.
      assertFalse(reconcileResume(ish, handle, "snap_inspect", "retry", true, true));

      JsonNode begun = ish.invoke("approval.resume.begin",
          JSON.createObjectNode().put("handle", handle).put("snapshot_id", "snap_inspect"));
      // The process is not confirmed stopped, or a retry is not safe: Rust refuses.
      assertFalse(reconcileResume(ish, handle, "snap_inspect", "retry", false, true));
      assertFalse(reconcileResume(ish, handle, "snap_inspect", "retry", true, false));
      // An unknown resolution is refused by Rust (invalid_argument), never a silent no-op.
      assertEquals("invalid_argument", assertThrows(IshException.class,
          () -> reconcileResume(ish, handle, "snap_inspect", "bogus", true, true)).code());
      // A running claim whose process has stopped may be authorized for retry.
      assertTrue(reconcileResume(ish, handle, "snap_inspect", "retry", true, true));
      assertEquals("snap_inspect", begun.path("plan").path("snapshot_id").asText());
      ish.ops().handleClose(HandleCloseRequest.builder().handle(handle).build());
    }
  }

  private static JsonNode reconcileClaim(IshClient ish, String handle, String resolution, Object output,
      boolean processStopped, boolean safeToRetry) {
    ObjectNode request = JSON.createObjectNode().put("handle", handle).put("workflow_id", "ops-reconcile")
        .put("step_name", "work").put("step_key", "reconcile-key").put("resolution", resolution)
        .put("process_stopped", processStopped).put("safe_to_retry", safeToRetry);
    if (output != null) request.set("output", JSON.valueToTree(output));
    return ish.invoke("workflow.reconcile_claim", request);
  }

  private static String firstClaimStatus(IshClient ish, String handle) {
    return ish.invoke("persistence.workflow.steps",
        JSON.createObjectNode().put("handle", handle).put("workflow_id", "ops-reconcile"))
        .path("execution_claims").get(0).path("status").asText();
  }

  @Test
  void workflowReconcileClaimResolvesUncertainHostStep(@TempDir Path dir) throws Exception {
    WorkflowStepCancellationToken cancellation = new WorkflowStepCancellationToken();
    CountDownLatch started = new CountDownLatch(1);
    try (IshClient ish = IshClient.load()) {
      String handle = ish.ops().persistenceCreate(
          PersistenceCreateRequest.builder().path(dir.resolve("w.sqlite").toString()).build()).handle();
      CompletableFuture<JsonNode> pending = new CompletableFuture<>();
      var running = ish.runWorkflowStepAsync(
          WorkflowCallbackStepRunRequest.builder().handle(handle).workflowId("ops-reconcile").stepName("work")
              .stepKey("reconcile-key").input(java.util.Map.of("value", 1)).retries(0L).build(),
          (input, token) -> {
            started.countDown();
            return pending;
          },
          cancellation);
      assertTrue(started.await(5, TimeUnit.SECONDS));
      cancellation.cancel();
      assertThrows(CompletionException.class, () -> running.toCompletableFuture().join());
      assertEquals("uncertain", firstClaimStatus(ish, handle));

      IshException unconfirmed = assertThrows(IshException.class,
          () -> reconcileClaim(ish, handle, "retry", null, false, true));
      assertTrue(unconfirmed.getMessage().contains("original process has stopped"), unconfirmed.getMessage());
      IshException unsafe = assertThrows(IshException.class,
          () -> reconcileClaim(ish, handle, "retry", null, true, false));
      assertTrue(unsafe.getMessage().contains("safe_to_retry"), unsafe.getMessage());

      reconcileClaim(ish, handle, "completed", java.util.Map.of("value", 2), true, false);
      assertNotEquals("uncertain", firstClaimStatus(ish, handle));
      ish.ops().handleClose(HandleCloseRequest.builder().handle(handle).build());
    }
  }
}
