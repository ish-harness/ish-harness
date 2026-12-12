package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.util.List;
import java.util.Map;
import java.util.Optional;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CompletionException;
import java.util.concurrent.atomic.AtomicInteger;
import org.junit.jupiter.api.Test;

/** Ports of the evaluation artifact, approval-resume and transactional side-effect tests. */
class PortDEvalApprovalTest {
  private static final ObjectMapper MAPPER = new ObjectMapper();

  private static String memoryPersistence(IshClient ish) {
    return ish.invoke("persistence.create", MAPPER.createObjectNode().put("mode", "Memory")).path("handle").asText();
  }

  @Test
  void evalAssertRequestUsesSharedRustFieldNames() {
    // The old hand-written EvalCase builder has no generated counterpart; the typed eval.assert request carries the same
    // shared Rust field names, so the wire names are asserted on that record (id/input are not members of it).
    var schema = Map.<String, Object>of("type", "object");
    JsonNode value = MAPPER.valueToTree(EvalAssertRequest.builder()
        .expectedTools(List.of("skills.search"))
        .forbiddenTools(List.of("shell"))
        .expectedOutputContains("version 2")
        .expectedRegex("version\\s+2")
        .maxTurns(4L)
        .maxTokens(800L)
        .expectedOutputSchema(schema)
        .expectedToolSequence(List.of("skills.search", "skills.get"))
        .build());
    assertEquals("skills.search", value.path("expected_tools").get(0).asText());
    assertEquals("shell", value.path("forbidden_tools").get(0).asText());
    assertEquals("version 2", value.path("expected_output_contains").asText());
    assertEquals("version\\s+2", value.path("expected_regex").asText());
    assertEquals(4, value.path("max_turns").asInt());
    assertEquals(800, value.path("max_tokens").asInt());
    assertEquals("object", value.path("expected_output_schema").path("type").asText());
    assertEquals("skills.get", value.path("expected_tool_sequence").get(1).asText());
  }

  @Test
  void evaluationArtifactValidationIsOwnedByRustTest() throws Exception {
    try (var ish = IshClient.load()) {
      String handle = memoryPersistence(ish);
      String incomplete = MAPPER.writeValueAsString(MAPPER.createObjectNode().put("version", 2));
      assertThrows(IshException.class, () -> ish.ops().evalDiff(
          EvalDiffRequest.builder().beforeArtifactJson(incomplete).afterArtifactJson(incomplete).build()));
      assertThrows(IshException.class, () -> ish.ops().evalRunSave(
          EvalRunSaveRequest.builder().handle(handle).runId("invalid-artifact").artifactJson(incomplete).build()));

      ish.ops().evalRunClaim(EvalRunClaimRequest.builder().handle(handle).runId("invalid-claimed-artifact").build());
      assertThrows(IshException.class, () -> ish.ops().evalRunSaveClaimed(
          EvalRunSaveClaimedRequest.builder().handle(handle).runId("invalid-claimed-artifact").artifactJson(incomplete).build()));
    }
  }

  @Test
  void approvalResumeBlankSnapshotIdValidationComesFromRustTest() {
    try (var ish = IshClient.load()) {
      String handle = memoryPersistence(ish);
      var request = MAPPER.createObjectNode().put("handle", handle).put("snapshot_id", " \t ").put("approved", true);
      var error = assertThrows(IshException.class, () -> ish.invoke("approval.resume.begin", request));
      assertEquals("snapshot_id must not be empty", error.getMessage());
    }
  }

  @Test
  void approvalResumeUsesSharedRustClaimLifecycleTest() {
    try (var ish = IshClient.load()) {
      String handle = memoryPersistence(ish);
      var snapshot = MAPPER.createObjectNode()
          .put("snapshot_id", "snap_java_resume")
          .put("trace_id", "tr_java_resume")
          .put("status", "pending_approval")
          .put("step_index", 0)
          .put("history_json", "[]")
          .put("pending_actions_json", "[{\"id\":\"call-1\",\"name\":\"write\",\"arguments\":{}}]");
      ish.invoke("persistence.snapshot.save",
          MAPPER.createObjectNode().put("handle", handle).put("snapshot_id", "snap_java_resume").set("payload", snapshot));

      JsonNode begun = ish.invoke("approval.resume.begin",
          MAPPER.createObjectNode().put("handle", handle).put("snapshot_id", "snap_java_resume").put("approved", true));
      String claimToken = begun.path("claim_token").asText();
      assertFalse(claimToken.isBlank());
      assertEquals("approval:snap_java_resume:call-1", begun.path("plan").path("actions").get(0).path("intent_id").asText());

      var progress = MAPPER.createObjectNode().put("handle", handle).put("snapshot_id", "snap_java_resume")
          .put("expected_revision", begun.path("revision").asLong()).put("claim_token", claimToken)
          .put("approved", begun.path("plan").path("approved").asBoolean(true));
      progress.set("history", (ArrayNode) begun.path("plan").path("history").deepCopy());
      JsonNode saved = ish.invoke("approval.resume.save_progress", progress);
      assertEquals(2, saved.path("revision").asLong());
      assertEquals("resumed", saved.path("snapshot").path("status").asText());
      assertEquals(
          ish.invoke("persistence.snapshot.get",
              MAPPER.createObjectNode().put("handle", handle).put("snapshot_id", "snap_java_resume")).path("payload"),
          saved.path("snapshot"));

      ish.invoke("approval.resume.finish",
          MAPPER.createObjectNode().put("handle", handle).put("snapshot_id", "snap_java_resume").put("claim_token", claimToken));
      assertEquals("completed",
          ish.invoke("persistence.snapshot.get_resume_claim",
              MAPPER.createObjectNode().put("handle", handle).put("snapshot_id", "snap_java_resume"))
              .path("claim").path("status").asText());
    }
  }

  private static TransactionalSideEffectRunRequest effect(String id, String step, String key, String tool, Object arguments,
      TransactionalSideEffectRunRequestCapabilityTier tier) {
    return TransactionalSideEffectRunRequest.builder().intentId(id).stepId(step).idempotencyKey(key).toolName(tool).arguments(arguments)
        .capabilityTier(tier).build();
  }

  private static java.util.concurrent.CompletionStage<com.fasterxml.jackson.databind.JsonNode> text(String value) {
    return CompletableFuture.completedFuture(MAPPER.getNodeFactory().textNode(value));
  }

  @Test
  void transactionalSideEffectDelegatesHandleValidationToRustTest() {
    try (var ish = IshClient.load()) {
      var support = TransactionalSideEffect.fromHandle(ish.ops(), "");
      var request = effect("intent_missing_store", "step-1", "key_missing_store", "charge", MAPPER.createObjectNode(),
          TransactionalSideEffectRunRequestCapabilityTier.STABLEIDEMPOTENCY);
      var failure = assertThrows(CompletionException.class, () -> support
          .executeAsync(request, (input, token) -> text("unexpected"), null)
          .toCompletableFuture().join());
      assertTrue(failure.getCause() instanceof IshException, failure.toString());
      assertTrue(failure.getCause().getMessage().contains("Invalid persistence handle"));
    }
  }

  @Test
  void transactionalSideEffectUsesSharedCapabilityTierRecoveryTest() {
    try (var ish = IshClient.load()) {
      String handle = memoryPersistence(ish);
      var support = TransactionalSideEffect.fromHandle(ish.ops(), handle);
      var arguments = MAPPER.createObjectNode().put("amount", 5);
      var stable = effect("intent_java_stable", "step-1", "key_java_stable", "charge", arguments,
          TransactionalSideEffectRunRequestCapabilityTier.STABLEIDEMPOTENCY);
      AtomicInteger stableCalls = new AtomicInteger();
      var stableResult = support.executeAsync(stable, (input, token) -> {
        stableCalls.incrementAndGet();
        assertEquals(5, input.path("amount").asInt());
        return text("charged");
      }, null).toCompletableFuture().join();
      assertEquals("charged", stableResult.asText());
      assertEquals("charged", support.executeAsync(stable, (input, token) -> {
        stableCalls.incrementAndGet();
        return text("duplicate");
      }, null).toCompletableFuture().join().asText());
      assertEquals(1, stableCalls.get());

      var status = effect("intent_java_status", "step-2", "key_java_status", "transfer", arguments,
          TransactionalSideEffectRunRequestCapabilityTier.STATUSLOOKUP);
      assertThrows(CompletionException.class, () -> support.executeAsync(status,
          (input, token) -> CompletableFuture.failedFuture(new IllegalStateException("provider timed out")), null)
          .toCompletableFuture().join());
      AtomicInteger statusExecutions = new AtomicInteger();
      var recovered = support.executeAsync(status, (input, token) -> {
        statusExecutions.incrementAndGet();
        return text("duplicate");
      }, (input, token) -> {
        assertEquals("key_java_status", input.path("idempotency_key").asText());
        return text("settled");
      }).toCompletableFuture().join();
      assertEquals("settled", recovered.asText());
      assertEquals(0, statusExecutions.get());

      var miss = effect("intent_java_status_miss", "step-miss", "key_java_status_miss", "transfer",
          arguments, TransactionalSideEffectRunRequestCapabilityTier.STATUSLOOKUP);
      assertThrows(CompletionException.class, () -> support.executeAsync(miss,
          (input, token) -> CompletableFuture.failedFuture(new IllegalStateException("crash after commit")), null)
          .toCompletableFuture().join());
      var retried = support.executeAsync(miss, (input, token) -> text("retried"),
          (input, token) -> CompletableFuture.completedFuture(MAPPER.getNodeFactory().nullNode())).toCompletableFuture().join();
      assertEquals("retried", retried.asText());

      var uncertain = effect("intent_java_status_uncertain", "step-uncertain",
          "key_java_status_uncertain", "transfer", arguments, TransactionalSideEffectRunRequestCapabilityTier.STATUSLOOKUP);
      assertThrows(CompletionException.class, () -> support.executeAsync(uncertain,
          (input, token) -> CompletableFuture.failedFuture(new IllegalStateException("crash after commit")), null)
          .toCompletableFuture().join());
      assertThrows(CompletionException.class, () -> support.executeAsync(uncertain,
          (input, token) -> text("must not execute"),
          (input, token) -> CompletableFuture.failedFuture(new IllegalStateException("lookup unavailable"))).toCompletableFuture().join());
      assertEquals("ManualReconciliationRequired",
          ish.invoke("persistence.intent.get_by_key",
              MAPPER.createObjectNode().put("handle", handle).put("idempotency_key", uncertain.idempotencyKey()))
              .path("intent").path("status").asText());
    }
  }
}
