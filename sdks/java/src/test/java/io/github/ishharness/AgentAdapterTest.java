package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.atomic.AtomicReference;
import org.junit.jupiter.api.Test;

/** The generated agent-run adapter (IshClient.AgentRequest and friends): the tool table, host-subagent dispatch, delegation
 * propagation, result encoding, the callback errors, run/stream in their synchronous and asynchronous forms, Agent and
 * ModelCascade. Rust plans and schedules; these tests observe what Rust did through a scripted host model. */
class AgentAdapterTest {
  private static final ObjectMapper MAPPER = new ObjectMapper();

  private static JsonNode objectSchema() {
    return MAPPER.createObjectNode().put("type", "object");
  }

  private record Result(String out, int status) {}

  private interface Tool {
    Result handle(String[] args);
  }

  // The completion-mode tool handler ("*"): (name, arguments JSON) in, result text out. A failure propagates to the kernel,
  // which reports it to Rust as the failure report (status -1 here).
  private static Tool tool(IshClient.AgentRequest request) {
    Callbacks.Handler handler = request.handlers(null, null, true).get("*");
    return args -> {
      try {
        return new Result(handler.handle(args[0], args[1], new Cancellation()), 0);
      } catch (Exception failure) {
        return new Result(IshJson.failureReport(failure), -1);
      }
    };
  }

  // ----------------------------------------------------------------------------------------------- tool table

  @Test
  void toolTableFillsRegisteredToolsInRegistrationOrderAndDeclaresHostSubagents() {
    var request = new IshClient.AgentRequest("m", "system", "prompt")
        .addTool(IshClient.AgentTool.of("second", "s", objectSchema(), arguments -> "b"))
        .addTool(IshClient.AgentTool.of("first", "f", objectSchema(), arguments -> "a"))
        .addSubagents(List.of(new IshClient.AgentSubagent("reviewer", "Reviews").description("Reviews text").returnDirect(true)
            .requiresApproval(true).hostExecute((arguments, token) -> "x")));
    JsonNode payload = request.toJson();
    assertEquals(List.of("second", "first"), List.of(payload.path("registered_tools").get(0).asText(), payload.path("registered_tools").get(1).asText()));
    JsonNode declared = payload.path("host_subagents").get(0);
    assertEquals("reviewer", declared.path("name").asText());
    assertEquals("Reviews text", declared.path("description").asText());
    assertTrue(declared.path("return_direct").asBoolean());
    assertTrue(declared.path("requires_approval").asBoolean());
    assertFalse(declared.has("instructions"), "host subagent instructions stay on the host");
    assertFalse(payload.has("subagents"), "a host subagent is not sent as a portable child");
  }

  @Test
  void portableSubagentsAreSentAndHostSubagentsAreNot() {
    var request = new IshClient.AgentRequest("m", "system", "prompt").addSubagents(List.of(
        new IshClient.AgentSubagent("portable", "Runs in Rust"),
        new IshClient.AgentSubagent("hosted", "Runs in Java").hostExecute((arguments, token) -> "x")));
    JsonNode payload = request.toJson();
    assertEquals(1, payload.path("subagents").size());
    assertEquals("portable", payload.path("subagents").get(0).path("name").asText());
    assertEquals(1, payload.path("host_subagents").size());
  }

  @Test
  void duplicateToolNamesAreRejectedByRustWhenTheRunIsPlanned() {
    var request = new IshClient.AgentRequest("m", "s", "p").addTool(IshClient.AgentTool.of("dup", "d", objectSchema(), arguments -> "a"));
    // Registration is plain glue; Rust rejects the duplicate when the request is planned.
    request.addTool(IshClient.AgentTool.of("dup", "d", objectSchema(), arguments -> "b"));
    try (IshClient ish = IshClient.load()) {
      request.modelProvider(model -> MockModelSupport.finalAnswer("never"));
      IshException error = assertThrows(IshException.class, () -> ish.run(request));
      assertTrue(error.getMessage().contains("Duplicate tool name: dup"), error.getMessage());
    }
  }

  @Test
  void unregisteredToolAndUnregisteredHostSubagentFailWithTheDocumentedMessages() throws Exception {
    var request = new IshClient.AgentRequest("m", "s", "p").addTool(IshClient.AgentTool.of("known", "d", objectSchema(), arguments -> "a"))
        .addSubagents(List.of(new IshClient.AgentSubagent("reviewer", "r").hostExecute((arguments, token) -> "x")));
    Result missingTool = tool(request).handle(new String[] {"ghost", "{}"});
    assertEquals(-1, missingTool.status());
    assertEquals("no callback registered for tool 'ghost'", IshJson.parse(missingTool.out()).path("message").asText());
    Result missingChild = tool(request).handle(new String[] {IshClient.HOST_SUBAGENT, "{\"subagent_name\":\"nobody\"}"});
    assertEquals(-1, missingChild.status());
    assertEquals("host subagent 'nobody' is not registered", IshJson.parse(missingChild.out()).path("message").asText());
  }

  @Test
  void toolResultsAreEncodedAsTextAndFailuresAreReportedAsToolErrors() throws Exception {
    var request = new IshClient.AgentRequest("m", "s", "p")
        .addTool(IshClient.AgentTool.of("text", "d", objectSchema(), arguments -> "plain"))
        .addTool(IshClient.AgentTool.of("json", "d", objectSchema(), arguments -> Map.of("a", 1)))
        .addTool(IshClient.AgentTool.of("nothing", "d", objectSchema(), arguments -> null))
        .addTool(IshClient.AgentTool.of("boom", "d", objectSchema(), arguments -> {
          throw new IllegalStateException("kaboom");
        }))
        .addTool(IshClient.AgentTool.ofAsync("async-failure", "d", objectSchema(), arguments -> CompletableFuture.failedFuture(new IllegalArgumentException("async kaboom"))));
    Tool tools = tool(request);
    assertEquals("plain", tools.handle(new String[] {"text", "{}"}).out());
    assertEquals("{\"a\":1}", tools.handle(new String[] {"json", "{}"}).out());
    assertEquals("null", tools.handle(new String[] {"nothing", "{}"}).out());
    Result failed = tools.handle(new String[] {"boom", "{}"});
    assertEquals(-1, failed.status());
    assertEquals("{\"type\":\"IllegalStateException\",\"message\":\"kaboom\"}", failed.out());
    Result asyncFailed = tools.handle(new String[] {"async-failure", "{}"});
    assertEquals(-1, asyncFailed.status());
    assertEquals("{\"type\":\"IllegalArgumentException\",\"message\":\"async kaboom\"}", asyncFailed.out(), "a CompletionException is unwrapped to its cause");
  }

  @Test
  void aFailingHostToolDoesNotFailTheRunAndTheModelSeesTheMessage() {
    try (IshClient ish = IshClient.load()) {
      var request = new IshClient.AgentRequest("m", "system", "prompt").maxTurns(3)
          .addTool(IshClient.AgentTool.of("flaky", "d", objectSchema(), arguments -> {
            throw new IllegalStateException("flaky tool exploded");
          }));
      var run = MockModelSupport.run(ish, request, turn -> turn == 0 ? MockModelSupport.toolCall("flaky", Map.of()) : MockModelSupport.finalAnswer("recovered"));
      assertEquals("recovered", run.result().path("content").asText());
      assertTrue(run.request(1).toString().contains("flaky tool exploded"), run.request(1).toString());
    }
  }

  @Test
  void toolHandlerReceivesTheArgumentsTheModelSent() {
    try (IshClient ish = IshClient.load()) {
      var seen = new AtomicReference<JsonNode>();
      var request = new IshClient.AgentRequest("m", "system", "prompt").maxTurns(3).addTool(IshClient.AgentTool.of("echo", "d", objectSchema(), arguments -> {
        seen.set(arguments.deepCopy());
        return Map.of("echoed", arguments.path("text").asText());
      }));
      var run = MockModelSupport.run(ish, request, turn -> turn == 0 ? MockModelSupport.toolCall("echo", Map.of("text", "hi")) : MockModelSupport.finalAnswer("done"));
      assertEquals("hi", seen.get().path("text").asText());
      assertTrue(run.request(1).toString().contains("echoed"), "the JSON-encoded result reaches the model");
    }
  }

  // ---------------------------------------------------------------------------------------- host subagents

  @Test
  void hostSubagentReceivesRustsInvocationAndItsAnswerReachesTheModel() {
    try (IshClient ish = IshClient.load()) {
      var seen = new AtomicReference<JsonNode>();
      var request = new IshClient.AgentRequest("m", "system", "prompt").maxTurns(3)
          .addSubagents(List.of(new IshClient.AgentSubagent("reviewer", "Reviews").hostExecute((arguments, token) -> {
            seen.set(arguments.deepCopy());
            return Map.of("verdict", "approved");
          })));
      var run = MockModelSupport.run(ish, request, turn -> turn == 0
          ? MockModelSupport.toolCall("task", Map.of("subagent_name", "reviewer", "prompt", "look at this"))
          : MockModelSupport.finalAnswer("final"));
      assertEquals("final", run.result().path("content").asText());
      assertEquals("reviewer", seen.get().path("subagent_name").asText());
      assertEquals("look at this", seen.get().path("prompt").asText());
      assertTrue(run.request(1).toString().contains("approved"), "a non-string result is JSON encoded");
    }
  }

  @Test
  void delegationIsForwardedToNestedRequestsOnlyInsideTheHostSubagent() {
    try (IshClient ish = IshClient.load()) {
      var inside = new AtomicReference<JsonNode>();
      var given = new AtomicReference<JsonNode>();
      var explicit = new AtomicReference<JsonNode>();
      var request = new IshClient.AgentRequest("m", "system", "prompt").maxTurns(3)
          .addSubagents(List.of(new IshClient.AgentSubagent("reviewer", "Reviews").hostExecute((arguments, token) -> {
            given.set(arguments.path("delegation").deepCopy());
            inside.set(new IshClient.AgentRequest("nested prompt").toJson().path("delegation").deepCopy());
            explicit.set(new IshClient.AgentRequest("nested prompt").delegation(MAPPER.createObjectNode().put("depth", 99)).toJson().path("delegation").deepCopy());
            return "ok";
          })));
      MockModelSupport.run(ish, request, turn -> turn == 0
          ? MockModelSupport.toolCall("task", Map.of("subagent_name", "reviewer", "prompt", "go"))
          : MockModelSupport.finalAnswer("final"));
      assertTrue(given.get().isObject() && given.get().has("depth") && given.get().has("max_depth") && given.get().has("chain"), given.get().toString());
      assertEquals(given.get(), inside.get(), "the nested request carries the delegation Rust handed over");
      assertEquals(99, explicit.get().path("depth").asInt(), "an explicit delegation wins");
      assertFalse(new IshClient.AgentRequest("after").toJson().has("delegation"), "the ambient delegation is restored");
    }
  }

  // ------------------------------------------------------------------------------------------- lifecycle hooks

  @Test
  void lifecycleHookFailuresArePropagatedUnchangedAndRustAppliesThePolicy() throws Exception {
    var request = new IshClient.AgentRequest("m", "s", "p").lifecycle(event -> {
      throw new IllegalStateException("hook failed on " + event.path("event").asText());
    });
    Callbacks.Handler lifecycle = request.handlers(null, null, true).get("__ish_lifecycle");
    // The host never decides by event name: every hook error is propagated unchanged and Rust applies its own failure policy.
    assertEquals("hook failed on model_chunk", assertThrows(IllegalStateException.class,
        () -> lifecycle.handle("__ish_lifecycle", "{\"event\":\"model_chunk\"}", new Cancellation())).getMessage());
    assertEquals("hook failed on model_error", assertThrows(IllegalStateException.class,
        () -> lifecycle.handle("__ish_lifecycle", "{\"event\":\"model_error\"}", new Cancellation())).getMessage());
    IllegalStateException fatal = assertThrows(IllegalStateException.class, () -> lifecycle.handle("__ish_lifecycle", "{\"event\":\"before_model\"}", new Cancellation()));
    assertEquals("hook failed on before_model", fatal.getMessage());
  }

  @Test
  void lifecycleHooksSeeRustsEventsAndNullMeansNoChange() {
    try (IshClient ish = IshClient.load()) {
      List<String> events = new CopyOnWriteArrayList<>();
      var request = new IshClient.AgentRequest("m", "system", "prompt").lifecycle(event -> {
        events.add(event.path("event").asText());
        return null;
      });
      var run = MockModelSupport.run(ish, request, turn -> MockModelSupport.finalAnswer("done"));
      assertEquals("done", run.result().path("content").asText());
      assertTrue(events.contains("before_model"), events.toString());
    }
  }

  // -------------------------------------------------------------------------------------- run, stream, async

  @Test
  void runAsyncAndStreamAsyncReturnTheRustResult() throws Exception {
    try (IshClient ish = IshClient.load()) {
      var request = new IshClient.AgentRequest("m", "system", "prompt");
      request.modelProvider(model -> MockModelSupport.finalAnswer("async answer"));
      JsonNode ran = ish.runAsync(request).toCompletableFuture().get();
      assertEquals("async answer", ran.path("content").asText());
      List<String> events = new CopyOnWriteArrayList<>();
      JsonNode streamed = ish.streamAsync(request, event -> events.add(event.path("type").asText())).toCompletableFuture().get();
      assertEquals("async answer", streamed.path("content").asText());
      assertFalse(events.isEmpty(), "stream events reach the handler");
    }
  }

  @Test
  void streamEventsAreDeliveredInOrderAndAHandlerFailureFailsTheStream() {
    try (IshClient ish = IshClient.load()) {
      var request = new IshClient.AgentRequest("m", "system", "prompt");
      request.modelProvider(model -> MockModelSupport.finalAnswer("streamed"));
      List<String> types = new ArrayList<>();
      JsonNode result = ish.stream(request, event -> types.add(event.path("type").asText()));
      assertEquals("streamed", result.path("content").asText());
      assertFalse(types.isEmpty());
      IshException error = assertThrows(IshException.class, () -> ish.stream(request, event -> {
        throw new IllegalStateException("handler failed");
      }));
      assertTrue(IshJson.message(error).contains("handler failed") || error.getCause() != null, error.toString());
    }
  }

  @Test
  void cancellationTokensCancelOnceAndRefuseUseAfterClose() {
    try (IshClient ish = IshClient.load()) {
      IshClient.CancellationToken token = ish.newCancellationToken();
      assertFalse(token.isCancelled());
      token.cancel();
      assertTrue(token.isCancelled());
      token.close();
      assertThrows(IllegalStateException.class, token::cancel);
    }
  }

  @Test
  void aCancelledTokenStopsTheRunInRust() {
    try (IshClient ish = IshClient.load(); IshClient.CancellationToken token = ish.newCancellationToken()) {
      var request = new IshClient.AgentRequest("m", "system", "prompt").maxTurns(5)
          .addTool(IshClient.AgentTool.of("stop", "d", objectSchema(), (arguments, cancellation) -> {
            cancellation.cancel();
            return "stopped";
          }));
      request.modelProvider(model -> MockModelSupport.toolCall("stop", Map.of()));
      IshException error = assertThrows(IshException.class, () -> ish.run(request, token));
      assertTrue(token.isCancelled());
      assertTrue(IshJson.message(error).toLowerCase().contains("cancel"), error.getMessage());
      CompletableFuture<JsonNode> later = ish.runAsync(new IshClient.AgentRequest("m", "s", "p"), ish.newCancellationToken()).toCompletableFuture();
      assertNotNull(later);
    }
  }

  @Test
  void agentRunsWithItsRequestAndAReplacementPrompt() throws Exception {
    try (IshClient ish = IshClient.load()) {
      List<String> prompts = new CopyOnWriteArrayList<>();
      var request = new IshClient.AgentRequest("m", "system", "first prompt");
      request.modelProvider(model -> {
        for (JsonNode message : model.path("messages")) if ("user".equals(message.path("role").asText())) prompts.add(message.path("content").asText());
        return MockModelSupport.finalAnswer("ok");
      });
      try (Agent agent = new Agent(ish, request)) {
        assertEquals("ok", agent.run().path("content").asText());
        assertEquals("ok", agent.run("second prompt").path("content").asText());
        assertEquals("ok", agent.runAsync().toCompletableFuture().get().path("content").asText());
        List<String> events = new ArrayList<>();
        assertEquals("ok", agent.stream("third prompt", event -> events.add(event.path("type").asText())).path("content").asText());
        assertFalse(events.isEmpty());
      }
      assertTrue(prompts.contains("first prompt") && prompts.contains("second prompt"), prompts.toString());
      assertTrue(prompts.contains("third prompt"), prompts.toString());
    }
  }

  // ----------------------------------------------------------------------------------------- policy callbacks

  private static IshClient.AgentRequest sanitizingRequest(List<String> toolInputs) throws Exception {
    JsonNode parameters = MAPPER.readTree("{\"type\":\"object\",\"properties\":{\"text\":{\"type\":\"string\"}},\"required\":[\"text\"]}");
    return new IshClient.AgentRequest("m", "Use hash_data.", "Hash vault data.").maxTurns(3).sanitizeLiteralArguments(true)
        .inheritedSourceData(MAPPER.createObjectNode().put("vault", "unredacted"))
        .addTool(IshClient.AgentTool.of("hash_data", "Hash", parameters, arguments -> {
          toolInputs.add(arguments.path("text").asText());
          return "hashed";
        }));
  }

  @Test
  void policyAuthorizerAndAsyncEvaluatorAnswerRustsPolicyCallbackForRunAndStream() throws Exception {
    try (IshClient ish = IshClient.load()) {
      List<String> inputs = new CopyOnWriteArrayList<>();
      List<String> actions = new CopyOnWriteArrayList<>();
      var request = sanitizingRequest(inputs);
      MockModelSupport.Run run = MockModelSupport.run(ish, request, turn -> turn == 0
          ? MockModelSupport.toolCall("hash_data", Map.of("text", "private literal")) : MockModelSupport.finalAnswer("done"));
      assertEquals("done", run.result().path("content").asText());
      inputs.clear();

      var again = sanitizingRequest(inputs);
      again.modelProvider(model -> model.path("messages").size() > 3 || inputs.size() > 0 ? MockModelSupport.finalAnswer("done") : MockModelSupport.toolCall("hash_data", Map.of("text", "private literal")));
      JsonNode result = ish.runWithPolicy(again, (IshClient.PolicyEvaluator) request2 -> {
        actions.add(request2.path("action").asText());
        return true;
      });
      assertEquals("done", result.path("content").asText());
      assertTrue(actions.contains("sanitize") || !actions.isEmpty(), "Rust asked the host policy: " + actions);

      List<String> streamedInputs = new CopyOnWriteArrayList<>();
      var streamed = sanitizingRequest(streamedInputs);
      streamed.modelProvider(model -> streamedInputs.isEmpty() ? MockModelSupport.toolCall("hash_data", Map.of("text", "private literal")) : MockModelSupport.finalAnswer("done"));
      List<String> events = new CopyOnWriteArrayList<>();
      JsonNode answer = ish.streamWithPolicyAsync(streamed, event -> events.add(event.path("type").asText()),
          (IshClient.PolicyEvaluator) policyRequest -> CompletableFuture.completedFuture(policyRequest.path("action").asText().equals("sanitize")
              ? Map.of("allowed", true, "sanitized_payload", "[POLICY]") : Map.of("allowed", true))).toCompletableFuture().get();
      assertEquals("done", answer.path("content").asText());
      assertEquals(List.of("[POLICY]"), streamedInputs, "the async policy's sanitized payload reached the tool");
      assertFalse(events.isEmpty());
    }
  }

  @Test
  void policyCallbackFailureFailsTheRunClosed() throws Exception {
    try (IshClient ish = IshClient.load()) {
      List<String> inputs = new CopyOnWriteArrayList<>();
      var request = sanitizingRequest(inputs);
      request.modelProvider(model -> MockModelSupport.toolCall("hash_data", Map.of("text", "private literal")));
      assertThrows(IshException.class, () -> ish.runWithPolicy(request, (IshClient.PolicyEvaluator) policyRequest -> {
        throw new IllegalStateException("policy unavailable");
      }));
      assertTrue(inputs.isEmpty(), "the tool never ran");
    }
  }

  // ----------------------------------------------------------------------------- policy engine, model cascade

  @Test
  void policyEngineWithoutAnEngineAnswersNothingAndReportsAFailureWhenAsked() {
    try (IshClient ish = IshClient.load(); DataPlanePolicyEngine rulesOnly = new DataPlanePolicyEngine(ish)) {
      assertFalse(rulesOnly.handle().isBlank());
      DataPlanePolicyError error = assertThrows(DataPlanePolicyError.class, () -> rulesOnly.evaluateHostCallback(MAPPER.createObjectNode()));
      assertEquals("No custom policy engine is configured", error.getMessage());
      assertEquals("plain text", rulesOnly.sanitize("plain text"));
    }
  }

  @Test
  void policyEngineWrapsEngineFailuresAndSupportsCancellation() {
    try (IshClient ish = IshClient.load()) {
      try (DataPlanePolicyEngine failing = new DataPlanePolicyEngine(ish, request -> {
        throw new IllegalStateException("engine broke");
      })) {
        IllegalStateException error = assertThrows(IllegalStateException.class, () -> failing.evaluateHostCallback(MAPPER.createObjectNode()));
        assertEquals("engine broke", error.getMessage());
      }
      try (DataPlanePolicyEngine pending = new DataPlanePolicyEngine(ish, request -> new CompletableFuture<Object>())) {
        IshClient.CancellationToken token = ish.newCancellationToken();
        CompletableFuture.runAsync(() -> {
          try {
            Thread.sleep(100);
          } catch (InterruptedException ignored) {
            Thread.currentThread().interrupt();
          }
          token.cancel();
        });
        // Cancelling the token cancels the pending future; the host exception is propagated unchanged.
        assertThrows(java.util.concurrent.CancellationException.class, () -> pending.evaluateHostCallback(MAPPER.createObjectNode(), token));
      }
      try (DataPlanePolicyEngine allowing = new DataPlanePolicyEngine(ish, request -> Map.of("allowed", true))) {
        assertTrue(allowing.evaluateHostCallback(MAPPER.createObjectNode()).path("allowed").asBoolean());
        assertEquals(allowing.handle(), allowing.policy().handle());
      }
    }
  }

  @Test
  void modelCascadeIsNormalisedByRustAndAttachedToTheRequest() {
    try (IshClient ish = IshClient.load()) {
      JsonNode provider = MAPPER.createObjectNode().put("provider", "openai_chat").put("model", "gpt-4o-mini");
      ModelCascade cascade = new ModelCascade(ish, List.of(provider));
      JsonNode expected = ish.invoke(OpNames.MODEL_CASCADE_NORMALIZE, MAPPER.valueToTree(Map.of("providers", List.of(provider)))).path("providers");
      assertEquals(expected, cascade.toJson().path("providers"));
      JsonNode payload = new IshClient.AgentRequest("m", "s", "p").modelCascade(cascade).toJson();
      assertEquals(expected, payload.path("model").path("providers"));
      assertEquals(expected, new ModelCascade(List.of(provider)).toJson().path("providers"), "the list constructor loads its own library");
    }
  }

  @Test
  void contextAcceptsAnyObjectOwningARustHandle() {
    try (IshClient ish = IshClient.load(); ContextStore context = new ContextStore(ish.ops())) {
      JsonNode payload = new IshClient.AgentRequest("m", "s", "p").context(context).toJson();
      assertEquals(context.handle(), payload.path("context_handle").asText());
      assertEquals("custom", new IshClient.AgentRequest("m", "s", "p").context(() -> "custom").toJson().path("context_handle").asText());
    }
  }

  @Test
  void settersWriteTheWireNamesRustPublishes() {
    JsonNode payload = new IshClient.AgentRequest("m", "s", "p").maxTokens(5L).maxTurns(2).provider("openai_chat").baseUrl("http://x").temperature(0.5)
        .modelPromptCostPerMillionTokens(1.5).promptCostPerMillionTokens(2.5).contextOffload(10, "dir", 4).knownSecrets(List.of("a"))
        .lifecycleObservers(List.of(LifecycleObserver.builder().kind(LifecycleObserverKind.METRICS).handle("h").build())).options(Map.of("custom_member", 1)).toJson();
    assertEquals(5, payload.path("max_total_tokens").asInt());
    assertEquals(2, payload.path("max_turns").asInt());
    assertEquals("openai_chat", payload.path("model").path("provider").asText());
    assertEquals("http://x", payload.path("model").path("base_url").asText());
    assertEquals(0.5, payload.path("model").path("temperature").asDouble());
    assertEquals(1.5, payload.path("model").path("prompt_cost_per_million_tokens").asDouble());
    assertEquals(2.5, payload.path("prompt_cost_per_million_tokens").asDouble());
    assertEquals("dir", payload.path("context_offload").path("offload_dir").asText());
    assertEquals("a", payload.path("known_secrets").get(0).asText());
    assertEquals("metrics", payload.path("lifecycle_observers").get(0).path("kind").asText());
    assertEquals(1, payload.path("custom_member").asInt());
  }
}
