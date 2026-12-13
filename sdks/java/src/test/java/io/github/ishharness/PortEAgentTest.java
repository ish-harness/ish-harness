package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import com.sun.net.httpserver.HttpServer;
import java.net.InetSocketAddress;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.ConcurrentLinkedQueue;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.Executors;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;
import org.junit.jupiter.api.Test;

/** Ported from IshClientTest: subagent support contracts, portable subagent builders and limits, speculative drafting,
 * portable subagent dispatch with a child model, and cancellation through a child model call. The model server is a local
 * HTTP server, as in the old tests; Rust is real. */
class PortEAgentTest {
  private static final ObjectMapper MAPPER = new ObjectMapper();

  private static JsonNode call(IshClient ish, String op, Object payload) {
    return ish.invoke(op, MAPPER.valueToTree(payload));
  }

  private static Map<String, Object> m(Object... kv) {
    Map<String, Object> map = new LinkedHashMap<>();
    for (int i = 0; i < kv.length; i += 2) map.put((String) kv[i], kv[i + 1]);
    return map;
  }

  @Test
  void subagentTaskSchemaNormalizationPreparationAndRecursionGuardsComeFromRust() {
    try (var ish = new IshClient()) {
      JsonNode schema = call(ish, OpNames.SUBAGENT_TASK_SCHEMA, m("subagents", Map.of("analyst", "Analyze data"))).path("parameters");
      assertEquals("subagent_name", schema.path("required").get(0).asText());
      assertEquals("analyst", schema.path("properties").path("subagent_name").path("enum").get(0).asText());

      JsonNode normalized = call(ish, OpNames.SUBAGENT_TASK_NORMALIZE,
          m("arguments", Map.of("subagent_type", "analyst", "description", "Review invoice")));
      assertEquals("analyst", normalized.path("subagent_name").asText());
      assertEquals("Review invoice", normalized.path("prompt").asText());

      JsonNode prepared = call(ish, OpNames.SUBAGENT_TASK_PREPARE, m("prompt", "Review invoice totals",
          "source_data", List.of(Map.of("key", "invoice_data", "value", "total = 12"), Map.of("key", "unrelated_notes", "value", "omit this")),
          "pass_by_reference", false, "subagent_instructions", ""));
      assertTrue(prepared.path("prompt").asText().contains("[Source Data — invoice_data]"));
      assertEquals("total = 12", prepared.path("source_data").path("invoice_data").asText());
      assertTrue(prepared.path("source_data").path("unrelated_notes").isMissingNode());

      JsonNode cycle = call(ish, OpNames.SUBAGENT_GUARD_CHECK, m("target_agent", "parent", "depth", 1, "chain", List.of("parent"), "max_depth", 4));
      assertFalse(cycle.path("allowed").asBoolean());
      assertEquals("cycle", cycle.path("reason").asText());
      JsonNode depth = call(ish, OpNames.SUBAGENT_GUARD_CHECK, m("target_agent", "child", "depth", 3, "chain", List.of("parent"), "max_depth", 3));
      assertFalse(depth.path("allowed").asBoolean());
      assertEquals("depth", depth.path("reason").asText());
    }
  }

  @Test
  void portableSubagentBuilderPreservesNestedDescriptionsAndOptions() {
    ObjectNode model = MAPPER.createObjectNode().put("provider", "openai_responses").put("model", "gpt-4o-mini")
        .put("timeout", 30).put("retry_attempts", 2).put("max_output_tokens", 512);
    var child = new IshClient.SubagentDefinition("reviewer").instructions("Check source evidence").description("Review the source document").model(model).tools(List.of("search", "read")).maxTurns(6).maxDepth(2).passByReference(true);
    var nested = new IshClient.SubagentDefinition("fact_checker").description("Verify extracted facts");
    child.subagents(List.of(nested));

    JsonNode request = new IshClient.AgentRequest("gpt-4o-mini", "Review", "Check this file").addSubagents(List.of(child)).toJson();
    JsonNode encoded = request.path("subagents").get(0);
    assertEquals("Review the source document", encoded.path("description").asText());
    assertEquals("Check source evidence", encoded.path("instructions").asText());
    assertEquals(6, encoded.path("max_turns").asInt());
    assertEquals(2, encoded.path("max_depth").asInt());
    assertTrue(encoded.path("pass_by_reference").asBoolean());
    assertEquals("openai_responses", encoded.path("model").path("provider").asText());
    assertEquals(List.of("search", "read"), List.of(encoded.path("tools").get(0).asText(), encoded.path("tools").get(1).asText()));
    assertEquals("Verify extracted facts", encoded.path("subagents").get(0).path("description").asText());
  }

  @Test
  void agentRunRejectsInvalidPortableSubagentLimitsThroughSharedRust() {
    try (var ish = new IshClient()) {
      JsonNode request = new IshClient.AgentRequest("gpt-4o-mini", "Coordinate", "Delegate")
          .addSubagents(List.of(new IshClient.SubagentDefinition("reviewer").maxTurns(0))).toJson();
      IshException error = assertThrows(IshException.class, () -> ish.invoke(OpNames.AGENT_RUN, request));
      assertTrue(error.getMessage().contains("max_turns must be a positive integer"), error.getMessage());

      ObjectNode invalidModel = MAPPER.createObjectNode();
      invalidModel.set("providers", MAPPER.createArrayNode());
      JsonNode modelRequest = new IshClient.AgentRequest("gpt-4o-mini", "Coordinate", "Delegate")
          .addSubagents(List.of(new IshClient.SubagentDefinition("reviewer").model(invalidModel))).toJson();
      IshException modelError = assertThrows(IshException.class, () -> ish.invoke(OpNames.AGENT_RUN, modelRequest));
      assertTrue(modelError.getMessage().contains("providers must not be empty"), modelError.getMessage());
    }
  }

  private static void respond(com.sun.net.httpserver.HttpExchange exchange, JsonNode response) throws java.io.IOException {
    ((ObjectNode) response).set("usage", MAPPER.createObjectNode().put("prompt_tokens", 1).put("completion_tokens", 1));
    byte[] bytes = MAPPER.writeValueAsBytes(response);
    exchange.getResponseHeaders().set("Content-Type", "application/json");
    exchange.sendResponseHeaders(200, bytes.length);
    exchange.getResponseBody().write(bytes);
    exchange.close();
  }

  private static JsonNode chat(String text) {
    return MAPPER.createObjectNode().set("choices", MAPPER.createArrayNode()
        .add(MAPPER.createObjectNode().set("message", MAPPER.createObjectNode().put("role", "assistant").put("content", text))));
  }

  private static JsonNode chatToolCall(String id, String name, String arguments) {
    var message = MAPPER.createObjectNode().put("role", "assistant");
    message.putNull("content");
    message.set("tool_calls", MAPPER.createArrayNode().add(MAPPER.createObjectNode().put("id", id).put("type", "function")
        .set("function", MAPPER.createObjectNode().put("name", name).put("arguments", arguments))));
    return MAPPER.createObjectNode().set("choices", MAPPER.createArrayNode().add(MAPPER.createObjectNode().set("message", message)));
  }

  @Test
  void agentRunUsesRustSpeculativeDraftingAndReadOnlyGating() throws Exception {
    var requestedModels = new ConcurrentLinkedQueue<String>();
    var executed = new CopyOnWriteArrayList<String>();
    var server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext("/v1/chat/completions", exchange -> {
      JsonNode request = MAPPER.readTree(exchange.getRequestBody());
      String model = request.path("model").asText();
      requestedModels.add(model);
      JsonNode response = "draft-model".equals(model) ? chatToolCall("draft-read", "read_metrics", "{}") : chat("primary answer");
      respond(exchange, response);
    });
    server.start();
    String baseUrl = "http://127.0.0.1:" + server.getAddress().getPort() + "/v1";
    try (var ish = new IshClient()) {
      JsonNode draftModel = MAPPER.createObjectNode().put("provider", "openai_chat").put("model", "draft-model")
          .put("api_key", "test").put("base_url", baseUrl).put("retry_attempts", 0);
      var request = new IshClient.AgentRequest("primary-model", "Be helpful", "Check system metrics")
          .model(MAPPER.createObjectNode().put("provider", "openai_chat").put("model", "primary-model")
              .put("api_key", "test").put("base_url", baseUrl)).maxTurns(2).preset("nano")
          .speculativeDraftModel(draftModel).speculativeGate("read_only")
          .addTool(new IshClient.Tool("read_metrics").description("Read system metrics").parameters(MAPPER.readTree("{\"type\":\"object\"}")).execute((IshClient.ToolHandler) arguments -> {
                executed.add("read_metrics");
                return "CPU: 42%";
              }).readOnly(true));
      JsonNode result = ish.run(request);
      assertEquals("primary answer", result.path("content").asText());
      assertTrue(requestedModels.contains("draft-model"));
      assertTrue(requestedModels.contains("primary-model"));
      assertEquals(List.of("read_metrics"), executed);
    } finally {
      server.stop(0);
    }
  }

  @Test
  void agentRunDispatchesPortableSubagentUsingChildModel() throws Exception {
    var requestedModels = new ConcurrentLinkedQueue<String>();
    var childPrompt = new AtomicReference<>("");
    var grandchildPrompt = new AtomicReference<>("");
    var server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext("/", exchange -> {
      JsonNode request = MAPPER.readTree(exchange.getRequestBody());
      String model = request.path("model").asText();
      requestedModels.add(model);
      StringBuilder prompt = new StringBuilder();
      for (JsonNode message : request.path("messages"))
        if ("user".equals(message.path("role").asText())) prompt.append(message.path("content").asText()).append('\n');
      if ("child-test-model".equals(model)) childPrompt.set(prompt.toString());
      if ("grandchild-test-model".equals(model)) grandchildPrompt.set(prompt.toString());
      long parentRequests = requestedModels.stream().filter("parent-test-model"::equals).count();
      long childRequests = requestedModels.stream().filter("child-test-model"::equals).count();
      boolean dispatch = ("parent-test-model".equals(model) && parentRequests == 1) || ("child-test-model".equals(model) && childRequests == 1);
      String target = "parent-test-model".equals(model) ? "reviewer" : "verifier";
      String taskPrompt = "parent-test-model".equals(model) ? "Review invoice_data" : "Verify invoice_data";
      respond(exchange, dispatch
          ? chatToolCall("call_child", "task", MAPPER.createObjectNode().put("subagent_name", target).put("prompt", taskPrompt).toString())
          : chat("Grandchild verified invoice_data."));
    });
    server.start();
    String baseUrl = "http://127.0.0.1:" + server.getAddress().getPort() + "/v1";
    try (var ish = new IshClient()) {
      String persistence = call(ish, OpNames.PERSISTENCE_CREATE, Map.of()).path("handle").asText();
      try {
        var childModel = MAPPER.createObjectNode().put("provider", "openai_chat").put("model", "child-test-model").put("api_key", "test").put("base_url", baseUrl);
        var grandchildModel = MAPPER.createObjectNode().put("provider", "openai_chat").put("model", "grandchild-test-model").put("api_key", "test").put("base_url", baseUrl);
        var request = new IshClient.AgentRequest("parent-test-model", "Coordinate", "Review the source")
            .model(MAPPER.createObjectNode().put("provider", "openai_chat").put("model", "parent-test-model")
                .put("api_key", "test").put("base_url", baseUrl)).maxTurns(3)
            .traceId("portable-subagent-trace").persistenceHandle(persistence)
            .initialSourceData(MAPPER.createObjectNode().put("invoice_data", "invoice total = 42").put("unrelated_notes", "private unrelated notes"))
            .addSubagents(List.of(new IshClient.SubagentDefinition("reviewer").instructions("Review source evidence").model(childModel).tools(List.of()).returnDirect(true).subagents(List.of(new IshClient.SubagentDefinition("verifier").instructions("Verify invoice records").model(grandchildModel).tools(List.of()).returnDirect(true)))));
        JsonNode result = ish.run(request);
        assertEquals("Grandchild verified invoice_data.", result.path("content").asText());
        assertEquals(1, requestedModels.stream().filter("parent-test-model"::equals).count());
        assertEquals(1, requestedModels.stream().filter("child-test-model"::equals).count());
        assertEquals(1, requestedModels.stream().filter("grandchild-test-model"::equals).count());
        assertTrue(childPrompt.get().contains("invoice total = 42"));
        assertFalse(childPrompt.get().contains("private unrelated notes") || childPrompt.get().contains("unrelated_notes"));
        assertTrue(grandchildPrompt.get().contains("invoice total = 42"));
        assertFalse(grandchildPrompt.get().contains("private unrelated notes") || grandchildPrompt.get().contains("unrelated_notes"));

        JsonNode spans = call(ish, OpNames.PERSISTENCE_SPAN_LIST, m("handle", persistence, "trace_id", "portable-subagent-trace")).path("spans");
        for (String childName : List.of("reviewer", "verifier")) {
          JsonNode childRunSpan = null;
          for (JsonNode span : spans)
            if (span.path("name").asText().equals(childName) && span.path("entity_type").asText().equals("agent_run")) childRunSpan = span;
          assertNotNull(childRunSpan, childName + " run span was not recorded");
          String parentSpanId = childRunSpan.path("parent_span_id").asText();
          assertFalse(parentSpanId.isBlank(), childName + " run span has no parent link");
          assertTrue(spans.findValuesAsText("span_id").contains(parentSpanId), childName + " run parent span is missing from the trace");
        }
      } finally {
        call(ish, OpNames.HANDLE_CLOSE, m("handle", persistence));
      }
    } finally {
      server.stop(0);
    }
  }

  @Test
  void runCancellationInterruptsPortableChildModelCall() throws Exception {
    var childStarted = new CountDownLatch(1);
    var releaseChild = new CountDownLatch(1);
    var parentModelCalls = new AtomicInteger();
    var server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.setExecutor(Executors.newCachedThreadPool());
    server.createContext("/", exchange -> {
      try {
        JsonNode request = MAPPER.readTree(exchange.getRequestBody());
        String model = request.path("model").asText();
        int modelCall = "parent-cancel-model".equals(model) ? parentModelCalls.incrementAndGet() : 0;
        JsonNode response;
        if (modelCall == 1) {
          response = chatToolCall("call_reviewer", "task", "{\"subagent_name\":\"reviewer\",\"prompt\":\"Review invoice_data\"}");
        } else if (modelCall == 2) {
          childStarted.countDown();
          releaseChild.await(5, TimeUnit.SECONDS);
          response = chat("child completed");
        } else {
          response = chat("parent completed");
        }
        respond(exchange, response);
      } catch (Exception ignored) {
        // The cancelled client may close the child model request early.
      } finally {
        exchange.close();
      }
    });
    server.start();
    var executor = Executors.newSingleThreadExecutor();
    try (var ish = new IshClient(); var token = ish.newCancellationToken()) {
      var request = new IshClient.AgentRequest("parent-cancel-model", "Coordinate", "Coordinate the review")
          .model(MAPPER.createObjectNode().put("provider", "openai_chat").put("model", "parent-cancel-model")
              .put("api_key", "test").put("base_url", "http://127.0.0.1:" + server.getAddress().getPort() + "/v1"))
          .maxTurns(3).addSubagents(List.of(new IshClient.SubagentDefinition("reviewer").tools(List.of())));
      var run = executor.submit(() -> ish.run(request, token));
      if (!childStarted.await(5, TimeUnit.SECONDS)) {
        if (run.isDone()) {
          try {
            run.get();
          } catch (ExecutionException error) {
            throw new AssertionError("parent failed before reaching the child model", error.getCause());
          }
          throw new AssertionError("parent completed before reaching the child model");
        }
        throw new AssertionError("parent did not dispatch the child model call");
      }
      token.cancel();
      releaseChild.countDown();
      ExecutionException failure = assertThrows(ExecutionException.class, () -> run.get(5, TimeUnit.SECONDS));
      assertTrue(failure.getCause() instanceof IshException, "expected Rust cancellation error but received " + failure.getCause());
    } finally {
      releaseChild.countDown();
      executor.shutdownNow();
      server.stop(0);
    }
  }
}
