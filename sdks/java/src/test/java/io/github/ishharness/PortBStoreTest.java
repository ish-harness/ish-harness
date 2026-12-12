package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.ObjectMapper;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.List;
import java.util.Map;
import org.junit.jupiter.api.Test;

/** Ported from the old IshClientTest (persistence, schema/validate, crypto, context documents, pass-by-reference). */
class PortBStoreTest {
  private static final ObjectMapper MAPPER = new ObjectMapper();

  @Test
  void persistenceStoreExposesSharedTraceSpanSessionAndWorkflowRecords() throws Exception {
    try (var ish = IshClient.load();
        var store = new PersistenceStore(ish.ops())) {
      store.awaitDurableAck(PersistenceAwaitDurableAckRequest.builder().seq(0L).timeoutMs(10_000.0).build());
      assertEquals(0L, store.getRingBufferStats().buffered());
      store.startTrace(PersistenceTraceStartRequest.builder().traceId("java-typed-trace").agentName("agent").inputPrompt("prompt").build());
      store.logSpan(PersistenceSpanLogRequest.builder().spanId("java-span").traceId("java-typed-trace").name("tool").entityType("tool").durationMs(1.0).build());
      store.finishTrace(PersistenceTraceFinishRequest.builder().traceId("java-typed-trace").status("completed").build());
      assertEquals(1, store.listTraces(PersistenceTraceListRequest.builder().limit(100L).build()).size());
      assertEquals(1, store.listSpans(PersistenceSpanListRequest.builder().traceId("java-typed-trace").build()).size());
      store.saveSessionMessage(PersistenceSessionSaveMessageRequest.builder().sessionId("java-session").role("user").content("hello").build());
      assertEquals(1, store.getSessionMessages(PersistenceSessionGetMessagesRequest.builder().sessionId("java-session").build()).size());
      String snapshot = store.saveStep(PersistenceStepSaveRequest.builder().workflowId("java-workflow").stepName("step").status("completed").build());
      assertEquals("java-workflow", store.getStep(PersistenceStepGetRequest.builder().snapshotId(snapshot).build()).workflowId());
      assertEquals(1, store.getWorkflowSteps(PersistenceWorkflowStepsRequest.builder().workflowId("java-workflow").build()).steps().size());
      store.saveSnapshot(PersistenceSnapshotSaveRequest.builder().snapshotId("java-snapshot").payload(MAPPER.readTree("{\"status\":\"pending\"}")).updatedAt(1.0).build());
      assertNull(store.getSnapshot(PersistenceSnapshotGetRequest.builder().snapshotId("java-no-such-snapshot").build()).revision(), "a missing snapshot is Rust's all-null record");
      var initial = store.getSnapshot(PersistenceSnapshotGetRequest.builder().snapshotId("java-snapshot").build());
      assertEquals("pending", initial.payload().get("status"));
      assertEquals(true, store.claimResume(PersistenceSnapshotClaimResumeRequest.builder().snapshotId("java-snapshot").expectedRevision(initial.revision()).claimToken("java-owner").build()));
      var update = store.saveSnapshotClaimed(PersistenceSnapshotSaveClaimedRequest.builder().snapshotId("java-snapshot")
          .expectedRevision(initial.revision()).claimToken("java-owner").payload(MAPPER.readTree("{\"status\":\"resumed\"}")).updatedAt(2.0).build());
      assertEquals(true, update.saved());
      assertEquals(initial.revision() + 1, update.revision());
      assertEquals(true, store.finishResume(PersistenceSnapshotFinishResumeRequest.builder().snapshotId("java-snapshot").claimToken("java-owner")
          .status(PersistenceSnapshotFinishResumeRequestStatus.COMPLETED).build()));
      assertEquals("completed", store.getResumeClaim(PersistenceSnapshotGetResumeClaimRequest.builder().snapshotId("java-snapshot").build()).status());
      double now = System.currentTimeMillis() / 1000.0;
      store.saveIntent(PersistenceIntentSaveRequest.builder().intent(PersistenceIntentSaveRequestIntent.builder()
          .intentId("java-intent").stepId("step-1").idempotencyKey("java-key").toolName("write").argumentsJson("{\"value\":1}")
          .capabilityTier(PersistenceIntentSaveRequestIntentCapabilityTier.STABLEIDEMPOTENCY)
          .status(PersistenceIntentSaveRequestIntentStatus.PENDINGINTENT).createdAt(now).updatedAt(now).build()).build());
      assertEquals(PersistenceIntentGetResponseIntentStatus.PENDINGINTENT, store.getIntent(PersistenceIntentGetRequest.builder().intentId("java-intent").build()).status());
      assertEquals("java-intent", store.getIntentByIdempotencyKey(PersistenceIntentGetByKeyRequest.builder().idempotencyKey("java-key").build()).intentId());
      store.updateIntentStatus(PersistenceIntentUpdateRequest.builder().intentId("java-intent")
          .status(PersistenceIntentUpdateRequestStatus.COMPLETED).resultJson("{\"ok\":true}").build());
      assertEquals("{\"ok\":true}", store.getIntent(PersistenceIntentGetRequest.builder().intentId("java-intent").build()).resultJson());
      store.flush();
    }
  }

  @Test
  void persistenceStoreAppliesRustDefaultsForOmittedTraceAndListArguments() {
    try (var ish = IshClient.load();
        var store = new PersistenceStore(ish.ops())) {
      store.startTrace(PersistenceTraceStartRequest.builder().traceId("java-default-trace").build());
      store.finishTrace(PersistenceTraceFinishRequest.builder().traceId("java-default-trace").build());
      var trace = store.listTraces().get(0);
      assertEquals("agent", trace.agentName());
      assertEquals("", trace.inputPrompt());
      assertEquals("completed", trace.status());
      assertTrue(store.listWorkflows().isEmpty());
    }
  }

  @Test
  void persistenceStoreResolvesModeDefaultsAndPathErrorsInRust() {
    try (var ish = IshClient.load();
        var first = new PersistenceStore(ish.ops(), PersistenceCreateRequest.builder().path(":memory:").build());
        var second = new PersistenceStore(ish.ops(), PersistenceCreateRequest.builder().path(":memory:").build())) {
      first.startTrace(PersistenceTraceStartRequest.builder().traceId("memory-sentinel-trace").agentName("agent").inputPrompt("prompt").startTime(1.0).build());
      assertEquals(1, first.listTraces(PersistenceTraceListRequest.builder().limit(100L).build()).size());
      assertEquals(0, second.listTraces(PersistenceTraceListRequest.builder().limit(100L).build()).size());
      var error = assertThrows(IshException.class,
          () -> new PersistenceStore(ish.ops(), PersistenceCreateRequest.builder().mode(PersistenceCreateRequestMode.DISKSYNC).build()));
      assertTrue(error.getMessage().contains("requires path"), error.getMessage());
    }
  }

  @Test
  void runnerCheckpointReadsAndReconcilesThroughSharedRustOperations() throws Exception {
    Path database = Files.createTempFile("ish-checkpoints-", ".db");
    try (var ish = IshClient.load();
        var persistence = new PersistenceStore(ish.ops(), PersistenceCreateRequest.builder().path(database.toString()).build())) {
      var missing = ish.ops().runnerCheckpointGet(RunnerCheckpointGetRequest.builder().handle(persistence.handle()).runId("not-created").build());
      assertNull(missing.checkpoint());
      persistence.flush();
      assertThrows(IshException.class, () -> ish.ops().runnerCheckpointReconcile(RunnerCheckpointReconcileRequest.builder()
          .handle(persistence.handle()).runId("not-created").expectedRevision(1L).sequence(0L)
          .state(Map.of("checkpoint_version", 1)).build()));
    } finally {
      Files.deleteIfExists(database);
    }
  }

  @Test
  void clientSchemaAndValidationUseSharedRustAbi() {
    try (var ish = IshClient.load()) {
      assertEquals("crypto.sha256", ish.schema("crypto.sha256").path("operation").asText());
      assertTrue(ish.validate("crypto.sha256", MAPPER.valueToTree(Map.of("text", "hello"))).path("valid").asBoolean());
      var invalid = ish.validate("crypto.sha256", MAPPER.valueToTree(Map.of("text", 1)));
      assertTrue(invalid.path("schema_available").asBoolean());
      assertFalse(invalid.path("valid").asBoolean());
      assertTrue(invalid.path("errors").size() > 0);
    }
  }

  @Test
  void typedCryptoOperationsUseSharedRust() {
    try (var ish = IshClient.load()) {
      assertEquals("2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824",
          ish.ops().cryptoSha256(CryptoSha256Request.builder().text("hello").build()).sha256());
      assertNotNull(ish.ops().cryptoInfo().backend());
      assertFalse(ish.ops().cryptoInfo().backend().isEmpty());
    }
  }

  @Test
  void contextStoreProvidesProgressiveDocumentRetrieval() {
    try (var ish = IshClient.load(); var context = new ContextStore(ish.ops())) {
      context.set(ContextSetRequest.builder().key("document").value("# Findings\nThe amber relay failed after deployment.\n").build());
      assertTrue(context.inspectDocument(ContextDocumentInspectRequest.builder().key("document").build()).contains("Findings"));
      assertTrue(context.searchDocument(ContextDocumentSearchRequest.builder().key("document").query("amber relay failure").build()).contains("amber relay"));
      assertTrue(context.compareDocument(ContextDocumentCompareRequest.builder().key("document")
          .queries(List.of(ContextDocumentCompareRequestQueriesItem.builder().label("relay").query("amber relay failed").build())).build()).contains("relay"));
      assertTrue(context.readDocument(ContextDocumentReadRequest.builder().key("document").startLine(2L).endLine(2L).full(false).build()).contains("amber relay"));
      assertTrue(context.documentStats(ContextDocumentStatsRequest.builder().key("document").build()).sourceCharacters() > 0);
    }
  }

  @Test
  void contextExposesTheSameSingleRustBlackboardToolAndByteDefaults() {
    try (var ish = IshClient.load(); var context = new ContextStore(ish.ops())) {
      context.set(ContextSetRequest.builder().key("progressive-doc").value("# Summary\nThe cobalt pump failed.").build());
      assertTrue(context.readLines(ContextReadLinesRequest.builder().key("progressive-doc").build()).content().contains("Summary"));
      context.set(ContextSetRequest.builder().key("byte-defaults").value("Hello 🌍 World!").build());
      assertEquals("Hello 🌍 World!", context.readBytes(ContextReadBytesRequest.builder().key("byte-defaults").build()).content());
      var tools = ish.ops().contextAgentTools(ContextAgentToolsRequest.builder().handle(context.handle())
          .agentName("reviewer").blackboardOnly(true).defaultKey("progressive-doc").build()).tools();
      assertEquals(1, tools.size());
      assertEquals("blackboard", tools.get(0).get("name"));
      assertEquals("context.blackboard.action", tools.get(0).get("operation"));
      assertEquals("progressive-doc", ((Map<?, ?>) tools.get(0).get("base_payload")).get("default_key"));
      assertTrue(String.valueOf(tools.get(0).get("description")).contains("Progressively"));
    }
  }

  @Test
  void passByReferenceRequiresCallerOwnedContext() {
    try (var ish = IshClient.load(); var context = new ContextStore(ish.ops())) {
      var request = new IshClient.AgentRequest("explicit-context-test", "system", "prompt").passByReference(true);
      var implicit = MockModelSupport.run(ish, request, turn -> MockModelSupport.finalAnswer("done"));
      assertTrue(implicit.toolNames(0).isEmpty());
      assertTrue(request.toJson().path("context_handle").isMissingNode());

      context.set(ContextSetRequest.builder().key("caller-owned").value("retained").build());
      var explicit = new IshClient.AgentRequest("explicit-context-test", "system", "prompt").context(context).passByReference(true);
      var explicitRun = MockModelSupport.run(ish, explicit, turn -> MockModelSupport.finalAnswer("done"));
      assertTrue(explicitRun.toolNames(0).contains("blackboard"));
      assertEquals(context.handle(), explicit.toJson().path("context_handle").asText());
      assertEquals("retained", context.get(ContextGetRequest.builder().key("caller-owned").build()).value());

      var disabled = new IshClient.AgentRequest("plain-request", "system", "prompt").passByReference(false);
      assertTrue(MockModelSupport.run(ish, disabled, turn -> MockModelSupport.finalAnswer("done")).toolNames(0).isEmpty());
    }
  }
}
