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
        .addTool(new IshClient.Tool("second").description("s").parameters(objectSchema()).execute(arguments -> "b"))
        .addTool(new IshClient.Tool("first").description("f").parameters(objectSchema()).execute(arguments -> "a"))
        .addSubagents(List.of(new IshClient.HostSubagent("reviewer", "Reviews text", (String task, String context, IshClient.CancellationToken token) -> "x", Map.of("return_direct", true, "requires_approval", true))));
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
  void fieldsConstructorSendsTheRunFieldsAndOmitsUnsetOnes() {
    var request = new IshClient.AgentRequest(AgentRunRequest.builder().agentName("planner").userPrompt("go").maxTurns(3L).build())
        .addTool(new IshClient.Tool("t").description("d").parameters(objectSchema()).execute(arguments -> "x"));
    JsonNode payload = request.toJson();
    assertEquals("planner", payload.path("agent_name").asText());
    assertEquals("go", payload.path("user_prompt").asText());
    assertEquals(3, payload.path("max_turns").asInt());
    assertFalse(payload.has("system_prompt"), "an unset field is omitted so Rust applies its default");
    assertEquals("t", payload.path("registered_tools").get(0).asText());
  }

  @Test
  void portableSubagentsAreSentAndHostSubagentsAreNot() {
    var request = new IshClient.AgentRequest("m", "system", "prompt").addSubagents(List.of(
        new IshClient.SubagentDefinition("portable").instructions("Runs in Rust"),
        new IshClient.HostSubagent("hosted", "", (String task, String context, IshClient.CancellationToken token) -> "x")));
    JsonNode payload = request.toJson();
    assertEquals(1, payload.path("subagents").size());
    assertEquals("portable", payload.path("subagents").get(0).path("name").asText());
    assertEquals(1, payload.path("host_subagents").size());
  }

  @Test
  void duplicateToolNamesAreRejectedByRustWhenTheRunIsPlanned() {
    var request = new IshClient.AgentRequest("m", "s", "p").addTool(new IshClient.Tool("dup").description("d").parameters(objectSchema()).execute(arguments -> "a"));
    // Registration is plain glue; Rust rejects the duplicate when the request is planned.
    request.addTool(new IshClient.Tool("dup").description("d").parameters(objectSchema()).execute(arguments -> "b"));
    try (IshClient ish = new IshClient()) {
      request.modelProvider(JsonModels.json(model -> MockModelSupport.finalAnswer("never")));
      IshException error = assertThrows(IshException.class, () -> ish.run(request));
      assertTrue(error.getMessage().contains("Duplicate tool name: dup"), error.getMessage());
    }
  }

  @Test
  void unregisteredToolAndUnregisteredHostSubagentFailWithTheDocumentedMessages() throws Exception {
    var request = new IshClient.AgentRequest("m", "s", "p").addTool(new IshClient.Tool("known").description("d").parameters(objectSchema()).execute(arguments -> "a"))
        .addSubagents(List.of(new IshClient.HostSubagent("reviewer", "", (String task, String context, IshClient.CancellationToken token) -> "x")));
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
        .addTool(new IshClient.Tool("text").description("d").parameters(objectSchema()).execute(arguments -> "plain"))
        .addTool(new IshClient.Tool("json").description("d").parameters(objectSchema()).execute(arguments -> Map.of("a", 1)))
        .addTool(new IshClient.Tool("nothing").description("d").parameters(objectSchema()).execute(arguments -> null))
        .addTool(new IshClient.Tool("boom").description("d").parameters(objectSchema()).execute(arguments -> {
          throw new IllegalStateException("kaboom");
        }))
        .addTool(new IshClient.Tool("async-failure").description("d").parameters(objectSchema()).executeAsync(arguments -> CompletableFuture.failedFuture(new IllegalArgumentException("async kaboom"))));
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
    try (IshClient ish = new IshClient()) {
      var request = new IshClient.AgentRequest("m", "system", "prompt").maxTurns(3)
          .addTool(new IshClient.Tool("flaky").description("d").parameters(objectSchema()).execute(arguments -> {
            throw new IllegalStateException("flaky tool exploded");
          }));
      var run = MockModelSupport.run(ish, request, turn -> turn == 0 ? MockModelSupport.toolCall("flaky", Map.of()) : MockModelSupport.finalAnswer("recovered"));
      assertEquals("recovered", run.result().path("content").asText());
      assertTrue(run.request(1).toString().contains("flaky tool exploded"), run.request(1).toString());
    }
  }

  @Test
  void toolHandlerReceivesTheArgumentsTheModelSent() {
    try (IshClient ish = new IshClient()) {
      var seen = new AtomicReference<JsonNode>();
      var request = new IshClient.AgentRequest("m", "system", "prompt").maxTurns(3).addTool(new IshClient.Tool("echo").description("d").parameters(objectSchema()).execute(arguments -> {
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
    try (IshClient ish = new IshClient()) {
      var seen = new AtomicReference<JsonNode>();
      var request = new IshClient.AgentRequest("m", "system", "prompt").maxTurns(3)
          .addSubagents(List.of(new IshClient.HostSubagent("reviewer", "", (String task, String context, IshClient.CancellationToken token) -> {
            seen.set(MAPPER.createObjectNode().put("subagent_name", "reviewer").put("prompt", task));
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
    try (IshClient ish = new IshClient()) {
      var inside = new AtomicReference<JsonNode>();
      var given = new AtomicReference<JsonNode>();
      var explicit = new AtomicReference<JsonNode>();
      var request = new IshClient.AgentRequest("m", "system", "prompt").maxTurns(3)
          .addSubagents(List.of(new IshClient.HostSubagent("reviewer", "", (String task, String context, IshClient.CancellationToken token) -> {
            given.set(AgentDelegation.delegationFromContext().deepCopy());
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
    try (IshClient ish = new IshClient()) {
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
    try (IshClient ish = new IshClient()) {
      var request = new IshClient.AgentRequest("m", "system", "prompt");
      request.modelProvider(JsonModels.json(model -> MockModelSupport.finalAnswer("async answer")));
      JsonNode ran = ish.runAsync(request).toCompletableFuture().get();
      assertEquals("async answer", ran.path("content").asText());
      List<String> events = new CopyOnWriteArrayList<>();
      JsonNode streamed = ish.streamToAsync(request, event -> events.add(event.eventType())).toCompletableFuture().get();
      assertEquals("async answer", streamed.path("content").asText());
      assertFalse(events.isEmpty(), "stream events reach the handler");
    }
  }

  @Test
  void aModelGivenByNameIsSentAsTheNameRustResolves() {
    try (IshClient ish = new IshClient()) {
      var request = new IshClient.AgentRequest("prompt").model("gpt-4o-mini");
      assertEquals("gpt-4o-mini", request.toJson().path("model").asText());
      assertEquals("gpt-4o-mini", ModelConfig.fromName("gpt-4o-mini").name());
      request.modelProvider(JsonModels.json(model -> MockModelSupport.finalAnswer("named")));
      assertEquals("named", ish.run(request).path("content").asText());
    }
  }

  @Test
  void aDraftModelGivenByNameIsSentAsTheNameRustResolves() {
    try (IshClient ish = new IshClient()) {
      var byName = new IshClient.AgentRequest("prompt").model("gpt-4o-mini").speculativeDraftModel("small");
      assertEquals("small", byName.toJson().path("speculative_draft_model").asText());
      var config = new IshClient.AgentRequest("prompt").model("gpt-4o-mini").speculativeDraftModel(ModelConfig.fromName("small"));
      assertEquals("small", config.toJson().path("speculative_draft_model").path("name").asText());
      for (var request : java.util.List.of(byName, config)) {
        request.modelProvider(JsonModels.json(model -> MockModelSupport.finalAnswer("named")));
        assertEquals("named", ish.run(request).path("content").asText());
      }
      var options = new RunnerOptions().speculativeDraftModel("small");
      assertEquals("small", options.config().toJson().path("speculative_draft_model").asText());
    }
  }

  @Test
  void streamEventsAreDeliveredInOrderAndAHandlerFailureFailsTheStream() {
    try (IshClient ish = new IshClient()) {
      var request = new IshClient.AgentRequest("m", "system", "prompt");
      request.modelProvider(JsonModels.json(model -> MockModelSupport.finalAnswer("streamed")));
      List<String> types = new ArrayList<>();
      JsonNode result = ish.streamTo(request, event -> types.add(event.eventType()));
      assertEquals("streamed", result.path("content").asText());
      assertFalse(types.isEmpty());
      IshException error = assertThrows(IshException.class, () -> ish.streamTo(request, event -> {
        throw new IllegalStateException("handler failed");
      }));
      assertTrue(IshJson.message(error).contains("handler failed") || error.getCause() != null, error.toString());
    }
  }

  @Test
  void cancellationTokensCancelOnceAndRefuseUseAfterClose() {
    try (IshClient ish = new IshClient()) {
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
    try (IshClient ish = new IshClient(); IshClient.CancellationToken token = ish.newCancellationToken()) {
      var request = new IshClient.AgentRequest("m", "system", "prompt").maxTurns(5)
          .addTool(new IshClient.Tool("stop").description("d").parameters(objectSchema()).execute((arguments, cancellation) -> {
            cancellation.cancel();
            return "stopped";
          }));
      request.modelProvider(JsonModels.json(model -> MockModelSupport.toolCall("stop", Map.of())));
      IshException error = assertThrows(IshException.class, () -> ish.run(request, token));
      assertTrue(token.isCancelled());
      assertTrue(IshJson.message(error).toLowerCase().contains("cancel"), error.getMessage());
      CompletableFuture<JsonNode> later = ish.runAsync(new IshClient.AgentRequest("m", "s", "p"), ish.newCancellationToken()).toCompletableFuture();
      assertNotNull(later);
    }
  }

  @Test
  void agentRunsWithItsRequestAndAReplacementPrompt() throws Exception {
    try (IshClient ish = new IshClient()) {
      List<String> prompts = new CopyOnWriteArrayList<>();
      var request = new IshClient.AgentRequest("m", "system", "first prompt");
      request.modelProvider(JsonModels.json(model -> {
        for (JsonNode message : model.path("messages")) if ("user".equals(message.path("role").asText())) prompts.add(message.path("content").asText());
        return MockModelSupport.finalAnswer("ok");
      }));
      {
        Agent agent = new Agent(ish, request);
        assertEquals("ok", agent.run().path("content").asText());
        assertEquals("ok", agent.run("second prompt").path("content").asText());
        assertEquals("ok", agent.runAsync().toCompletableFuture().get().path("content").asText());
        List<String> events = new ArrayList<>();
        assertEquals("ok", agent.streamTo("third prompt", event -> events.add(event.eventType())).path("content").asText());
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
        .addTool(new IshClient.Tool("hash_data").description("Hash").parameters(parameters).execute(arguments -> {
          toolInputs.add(arguments.path("text").asText());
          return "hashed";
        }));
  }

  @Test
  void policyAuthorizerAndAsyncEvaluatorAnswerRustsPolicyCallbackForRunAndStream() throws Exception {
    try (IshClient ish = new IshClient()) {
      List<String> inputs = new CopyOnWriteArrayList<>();
      List<String> actions = new CopyOnWriteArrayList<>();
      var request = sanitizingRequest(inputs);
      MockModelSupport.Run run = MockModelSupport.run(ish, request, turn -> turn == 0
          ? MockModelSupport.toolCall("hash_data", Map.of("text", "private literal")) : MockModelSupport.finalAnswer("done"));
      assertEquals("done", run.result().path("content").asText());
      inputs.clear();

      var again = sanitizingRequest(inputs);
      again.modelProvider(JsonModels.json(model -> model.path("messages").size() > 3 || inputs.size() > 0 ? MockModelSupport.finalAnswer("done") : MockModelSupport.toolCall("hash_data", Map.of("text", "private literal"))));
      JsonNode result = ish.runWithPolicy(again, (IshClient.PolicyEvaluator) request2 -> {
        actions.add(request2.path("action").asText());
        return true;
      });
      assertEquals("done", result.path("content").asText());
      assertTrue(actions.contains("sanitize") || !actions.isEmpty(), "Rust asked the host policy: " + actions);

      List<String> streamedInputs = new CopyOnWriteArrayList<>();
      var streamed = sanitizingRequest(streamedInputs);
      streamed.modelProvider(JsonModels.json(model -> streamedInputs.isEmpty() ? MockModelSupport.toolCall("hash_data", Map.of("text", "private literal")) : MockModelSupport.finalAnswer("done")));
      List<String> events = new CopyOnWriteArrayList<>();
      JsonNode answer = ish.streamWithPolicyAsync(streamed, event -> events.add(event.eventType()),
          (IshClient.PolicyEvaluator) policyRequest -> CompletableFuture.completedFuture(policyRequest.path("action").asText().equals("sanitize")
              ? Map.of("allowed", true, "sanitized_payload", "[POLICY]") : Map.of("allowed", true))).toCompletableFuture().get();
      assertEquals("done", answer.path("content").asText());
      assertEquals(List.of("[POLICY]"), streamedInputs, "the async policy's sanitized payload reached the tool");
      assertFalse(events.isEmpty());
    }
  }

  @Test
  void policyCallbackFailureFailsTheRunClosed() throws Exception {
    try (IshClient ish = new IshClient()) {
      List<String> inputs = new CopyOnWriteArrayList<>();
      var request = sanitizingRequest(inputs);
      request.modelProvider(JsonModels.json(model -> MockModelSupport.toolCall("hash_data", Map.of("text", "private literal"))));
      assertThrows(IshException.class, () -> ish.runWithPolicy(request, (IshClient.PolicyEvaluator) policyRequest -> {
        throw new IllegalStateException("policy unavailable");
      }));
      assertTrue(inputs.isEmpty(), "the tool never ran");
    }
  }

  // ----------------------------------------------------------------------------- policy engine, model cascade

  @Test
  void policyWithoutAnEngineLeavesTheDecisionToRust() {
    try (IshClient ish = new IshClient(); DataPlanePolicy rulesOnly = new DataPlanePolicy(ish)) {
      assertFalse(rulesOnly.handle().isBlank());
      // No engine kept: Rust's own policy answers the engine call.
      assertEquals(PolicyTestSupport.check(rulesOnly, "agent", "", ""),
          PolicyTestSupport.raw(rulesOnly, MAPPER.createObjectNode()).path("allowed").asBoolean());
      assertEquals("plain text", PolicyTestSupport.sanitize(rulesOnly, "plain text"));
    }
  }

  @Test
  void policyEngineWrapsEngineFailuresAndSupportsCancellation() {
    try (IshClient ish = new IshClient()) {
      try (DataPlanePolicy failing = new DataPlanePolicy(ish, null).withEngine(request -> {
        throw new IllegalStateException("engine broke");
      })) {
        // Rust asks the engine it keeps; the engine's exception is the cause of the failed call.
        IshException error = assertThrows(IshException.class, () -> PolicyTestSupport.raw(failing, MAPPER.createObjectNode()));
        assertInstanceOf(IllegalStateException.class, error.getCause());
        assertEquals("engine broke", error.getCause().getMessage());
      }
      try (DataPlanePolicy pending = new DataPlanePolicy(ish, null).withEngine(request -> new CompletableFuture<Object>())) {
        IshClient.CancellationToken token = ish.newCancellationToken();
        CompletableFuture.runAsync(() -> {
          try {
            Thread.sleep(100);
          } catch (InterruptedException ignored) {
            Thread.currentThread().interrupt();
          }
          token.cancel();
        });
        // Cancelling the token cancels the call in Rust, which abandons the engine's pending request.
        assertThrows(CancelledException.class, () -> PolicyTestSupport.raw(pending, MAPPER.createObjectNode(), token));
      }
      try (DataPlanePolicy allowing = new DataPlanePolicy(ish, null).withEngine(request -> Map.of("allowed", true))) {
        assertTrue(PolicyTestSupport.raw(allowing, MAPPER.createObjectNode()).path("allowed").asBoolean());
        
      }
    }
  }

  @Test
  void modelCascadeIsNormalisedByRustAndAttachedToTheRequest() {
    try (IshClient ish = new IshClient()) {
      JsonNode provider = MAPPER.createObjectNode().put("provider", "openai_chat").put("model", "gpt-4o-mini");
      ModelCascade cascade = new ModelCascade(List.of(provider));
      JsonNode expected = ish.invoke(OpNames.MODEL_CASCADE_NORMALIZE, MAPPER.valueToTree(Map.of("providers", List.of(provider)))).path("providers");
      assertEquals(expected, cascade.toModelConfig().path("providers"));
      JsonNode payload = new IshClient.AgentRequest("m", "s", "p").model(cascade.toModelConfig()).toJson();
      assertEquals(expected, payload.path("model").path("providers"));
      assertEquals(expected, new ModelCascade(List.of(provider)).toModelConfig().path("providers"), "the list constructor loads its own library");
    }
  }

  @Test
  void contextAcceptsAnyObjectOwningARustHandle() {
    try (IshClient ish = new IshClient(); ContextStore context = new ContextStore(ish)) {
      JsonNode payload = new IshClient.AgentRequest("m", "s", "p").context(context).toJson();
      assertEquals(context.handle(), payload.path("context_handle").asText());
      assertEquals("custom", new IshClient.AgentRequest("m", "s", "p").contextHandle("custom").toJson().path("context_handle").asText());
    }
  }

  @Test
  void settersWriteTheWireNamesRustPublishes() {
    JsonNode payload = new IshClient.AgentRequest("m", "s", "p").maxTotalTokens(5L).maxTurns(2)
        .model(MAPPER.createObjectNode().put("provider", "openai_chat").put("base_url", "http://x").put("temperature", 0.5).put("prompt_cost_per_million_tokens", 1.5))
        .promptCostPerMillionTokens(2.5)
        .contextOffload(MAPPER.createObjectNode().put("max_bytes", 10).put("offload_dir", "dir").put("preview_chars", 4))
        .knownSecrets(List.of("a"))
        .lifecycleObservers(List.of(LifecycleObserver.builder().kind(LifecycleObserverKind.METRICS).handle("h").build())).extra(Map.of("custom_member", 1)).toJson();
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
