package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CompletionException;
import java.util.concurrent.atomic.AtomicInteger;
import org.junit.jupiter.api.Test;

/** Typed errors (one per type of crates/ish-core/schemas/error-codes.json, chosen by the envelope's code) and host-callback cause
 * identity: getCause() is exactly the exception the failed host callback threw, found by details.callback_id. */
class TypedErrorsTest {
  private static final ObjectMapper MAPPER = new ObjectMapper();
  private static final Path CATALOGUE = Path.of("../../crates/ish-core/schemas/error-codes.json");

  private static JsonNode objectSchema() {
    return MAPPER.createObjectNode().put("type", "object");
  }

  private static String memoryPersistence(IshClient ish) {
    return ish.invoke("persistence.create", MAPPER.createObjectNode().put("mode", "Memory")).path("handle").asText();
  }

  @Test
  void everyCatalogueCodeBuildsItsTypedException() throws Exception {
    JsonNode codes = MAPPER.readTree(Files.readString(CATALOGUE)).path("codes");
    assertTrue(codes.size() > 0);
    for (var entry : (Iterable<Map.Entry<String, JsonNode>>) codes::fields) {
      String code = entry.getKey();
      var details = MAPPER.createObjectNode().put("callback_id", 7).put("callback_kind", "tool").put("callback_name", "t");
      var cause = new IllegalStateException("host");
      IshException error = IshException.fromEnvelope("failed", "{}", code, details, cause);
      assertEquals(entry.getValue().path("type").asText() + "Exception", error.getClass().getSimpleName(), code);
      assertEquals(code, error.code());
      assertSame(cause, error.getCause());
      assertEquals(7L, error.callbackId());
      assertEquals("tool", error.callbackKind());
      assertEquals("t", error.callbackName());
    }
    IshException unknown = IshException.fromEnvelope("failed", "{}", "not_a_catalogued_code", null, null);
    assertEquals(IshException.class, unknown.getClass());
    assertNull(unknown.callbackId());
    assertEquals(IshException.class, IshException.fromEnvelope("failed", "{}", null, null, null).getClass());
  }

  @Test
  void typedDetailAccessorsReadTheEnvelopeDetails() {
    var details = MAPPER.createObjectNode().put("kind", "token").put("reason", "too many").put("total_tokens", 12).put("total_cost_usd", 0.25);
    var budget = assertInstanceOf(BudgetExceededException.class, IshException.fromEnvelope("over", "{}", "budget_exceeded", details, null));
    assertEquals("token", budget.kind());
    assertEquals("too many", budget.reason());
    assertEquals(12L, budget.totalTokens());
    assertEquals(0.25, budget.totalCostUsd());
    var chain = MAPPER.createArrayNode().add("a").add("b");
    var depth = MAPPER.createObjectNode().put("depth", 3).put("max_depth", 2).set("chain", chain);
    var exceeded = assertInstanceOf(RecursionDepthExceededException.class, IshException.fromEnvelope("deep", "{}", "subagent_depth_exceeded", depth, null));
    assertEquals(3L, exceeded.depth());
    assertEquals(chain, exceeded.chain());
    assertNull(assertInstanceOf(BudgetExceededException.class, IshException.fromEnvelope("x", "{}", "budget_exceeded", null, null)).totalTokens());
  }

  @Test
  void anAgentRunPausedForApprovalThrowsApprovalRequiredWithAllSixFields() {
    var hostCalls = new AtomicInteger();
    try (var ish = IshClient.load()) {
      var request = new IshClient.AgentRequest("fixture", "Use the tool.", "Charge the card")
          .agentName("java-approval").maxTurns(2)
          .initialSourceData(MAPPER.createObjectNode().put("card", "4242"))
          .addTool(IshClient.AgentTool.of("charge", "Charge a card", objectSchema(), arguments -> {
            hostCalls.incrementAndGet();
            return "charged";
          }).options(new IshClient.AgentToolOptions().requiresApproval(true)));
      var error = assertThrows(ApprovalRequiredException.class,
          () -> MockModelSupport.run(ish, request, turn -> MockModelSupport.toolCall("charge", Map.of("amount", 5))));
      assertEquals("approval_required", error.code());
      assertTrue(error.reason().contains("charge"), error.reason());
      assertFalse(error.snapshotId() == null || error.snapshotId().isEmpty(), "snapshot id");
      assertEquals("charge", error.action().path("name").asText(), error.action().toString());
      assertNotNull(error.history(), "history");
      assertTrue(error.history().size() > 0, error.history().toString());
      assertNotNull(error.sourceData());
      assertNotNull(error.inheritedSourceData());
      assertEquals(error.details().path("source_data"), error.sourceData());
      assertEquals(error.details().path("inherited_source_data"), error.inheritedSourceData());
      assertNull(error.getCause(), "no host callback failed");
      assertEquals(0, hostCalls.get());
    }
  }

  @Test
  void anAgentRunOverItsTokenBudgetThrowsBudgetExceeded() {
    try (var ish = IshClient.load()) {
      var request = new IshClient.AgentRequest("fixture", "Answer.", "Hello").agentName("java-budget").maxTokens(1).onBudgetExceeded("raise");
      var error = assertThrows(BudgetExceededException.class, () -> MockModelSupport.run(ish, request, turn -> MockModelSupport.finalAnswer("done")));
      assertEquals("budget_exceeded", error.code());
      assertNotNull(error.reason());
      assertNotNull(error.totalTokens());
      assertNull(error.getCause());
      assertNull(error.callbackId());
    }
  }

  @Test
  void aRecoveredToolFailureIsNotTheCause() {
    try (var ish = IshClient.load()) {
      var request = new IshClient.AgentRequest("fixture", "Answer.", "Hello").agentName("java-recovered").maxTokens(3).onBudgetExceeded("raise")
          .addTool(IshClient.AgentTool.of("flaky", "Fails", objectSchema(), arguments -> {
            throw new IllegalStateException("tool exploded");
          }));
      // The tool failure is shown to the model; the run then fails on its budget, which no callback caused.
      var error = assertThrows(BudgetExceededException.class, () -> MockModelSupport.run(ish, request,
          turn -> turn == 0 ? MockModelSupport.toolCall("flaky", Map.of()) : MockModelSupport.finalAnswer("done")));
      assertNull(error.getCause());
      assertNull(error.callbackId());
    }
  }

  @Test
  void theDefaultTraceIdIsRustGenerated() {
    try (var ish = IshClient.load()) {
      var request = new IshClient.AgentRequest("fixture", "Answer.", "Hello").agentName("java-trace");
      var run = MockModelSupport.run(ish, request, turn -> MockModelSupport.finalAnswer("done"));
      assertTrue(run.result().path("trace_id").asText().matches("^tr_[0-9a-f]{32}$"), run.result().path("trace_id").toString());
    }
  }

  @Test
  void aFailingWorkflowStepIsExactlyTheCause() {
    try (var ish = IshClient.load(); var store = new PersistenceStore(ish.ops())) {
      var thrown = new IllegalStateException("card declined");
      var request = WorkflowCallbackStepRunRequest.builder().handle(store.handle()).workflowId("java-identity").stepName("charge")
          .stepKey("charge-1").input(Map.of("v", 1)).retries(0L).build();
      var error = assertThrows(IshException.class, () -> ish.ops().workflowCallbackStepRunHandler(request, input -> {
        throw thrown;
      }));
      assertSame(thrown, error.getCause(), error.responseJson());
      assertEquals("host_callback_failed", error.code());
      assertInstanceOf(HostCallbackFailedException.class, error);
      assertEquals("step", error.callbackKind());
      assertEquals("charge", error.callbackName());
      assertTrue(error.callbackId() != null && error.callbackId() > 0);
    }
  }

  @Test
  void aFailingTransactionalSideEffectIsExactlyTheCause() {
    try (var ish = IshClient.load()) {
      var support = TransactionalSideEffect.fromHandle(ish.ops(), memoryPersistence(ish));
      var thrown = new IllegalStateException("provider refused");
      var request = TransactionalSideEffectRunRequest.builder().intentId("intent-identity").stepId("step").idempotencyKey("key-identity").toolName("charge")
          .arguments(MAPPER.createObjectNode().put("amount", 1)).capabilityTier(TransactionalSideEffectRunRequestCapabilityTier.STABLEIDEMPOTENCY).build();
      var failure = assertThrows(CompletionException.class,
          () -> support.executeAsync(request, (input, token) -> CompletableFuture.failedFuture(thrown), null).toCompletableFuture().join());
      var error = assertInstanceOf(IshException.class, failure.getCause());
      assertSame(thrown, error.getCause(), error.responseJson());
      assertEquals("charge", error.callbackName());
    }
  }

  @Test
  void aFailingA2AEndpointIsExactlyTheCause() {
    try (var ish = IshClient.load(); var router = new A2ARouter(ish.ops())) {
      var thrown = new IllegalStateException("endpoint failed");
      router.registerEndpoint("broken", args -> {
        throw thrown;
      });
      Map<String, Object> message = IshJson.MAPPER.convertValue(router.createMessage(A2aMessageCreateRequest.builder().sender("client")
          .recipient("broken").action("delegate").payload(Map.of()).build()).message(), Map.class);
      var error = assertThrows(IshException.class, () -> router.send(message));
      assertTrue(error.getMessage().contains("endpoint failed"), error.getMessage());
      assertSame(thrown, error.getCause(), error.responseJson());
    }
  }

  @Test
  void noCallbackIdMeansNoCause() {
    try (var ish = IshClient.load()) {
      var error = assertThrows(IshException.class, () -> ish.invoke("persistence.workflow.steps", MAPPER.createObjectNode().put("handle", "missing")));
      assertNull(error.callbackId());
      assertNull(error.getCause());
    }
  }
}
