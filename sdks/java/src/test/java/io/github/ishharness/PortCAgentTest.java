package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.sun.net.httpserver.HttpServer;
import java.net.InetSocketAddress;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;
import org.junit.jupiter.api.Test;

/** Ported from IshClientTest: budget, compaction, lifecycle failure and the agent request ABI shape, against real Rust. */
class PortCAgentTest {
  private static final ObjectMapper MAPPER = new ObjectMapper();

  private static String chatReply(String content) throws Exception {
    var choice = MAPPER.createObjectNode();
    choice.set("message", MAPPER.createObjectNode().put("role", "assistant").put("content", content));
    var body = MAPPER.createObjectNode();
    body.set("choices", MAPPER.createArrayNode().add(choice));
    body.set("usage", MAPPER.createObjectNode().put("prompt_tokens", 1).put("completion_tokens", 1));
    return MAPPER.writeValueAsString(body);
  }

  private interface Handler {
    byte[] handle(JsonNode body) throws Exception;
  }

  private static HttpServer server(Handler handler, int status) throws Exception {
    var server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext("/v1/chat/completions", exchange -> {
      try {
        byte[] bytes = exchange.getRequestBody().readAllBytes();
        byte[] payload;
        try {
          payload = handler.handle(bytes.length == 0 ? MAPPER.createObjectNode() : MAPPER.readTree(bytes));
        } catch (Exception error) {
          exchange.sendResponseHeaders(599, -1);
          return;
        }
        exchange.getResponseHeaders().set("Content-Type", "application/json");
        exchange.sendResponseHeaders(status, payload.length);
        exchange.getResponseBody().write(payload);
      } finally {
        exchange.close();
      }
    });
    server.start();
    return server;
  }

  private static IshClient.AgentRequest request(HttpServer server, String name, String user) {
    return new IshClient.AgentRequest(name, "Be concise.", user)
        .model(MAPPER.createObjectNode().put("provider", "openai_chat").put("model", name)
            .put("api_key", "test").put("base_url", "http://127.0.0.1:" + server.getAddress().getPort() + "/v1").put("retry_attempts", 0));
  }

  @Test
  void agentEnforcesTokenBudgetThroughSharedRustPolicy() throws Exception {
    var server = server(body -> chatReply("over budget").getBytes(StandardCharsets.UTF_8), 200);
    try (var ish = new IshClient()) {
      var request = request(server, "budget-test", "Exceed the token budget.").maxTotalTokens(0).onBudgetExceeded("raise");
      var error = assertThrows(IshException.class, () -> ish.run(request));
      assertTrue(error.getMessage().contains("Token budget of 0 exceeded"), error.getMessage());
    } finally {
      server.stop(0);
    }
  }

  @Test
  void agentCompactsOnlyAfterHistoryExceedsConfiguredThreshold() throws Exception {
    var observedTurns = new ArrayList<JsonNode>();
    var server = server(body -> {
      observedTurns.add(body.path("messages").deepCopy());
      return chatReply("threshold check complete").getBytes(StandardCharsets.UTF_8);
    }, 200);
    try (var ish = new IshClient()) {
      ArrayNode history = MAPPER.createArrayNode()
          .add(MAPPER.createObjectNode().put("role", "system").put("content", "System anchor"))
          .add(MAPPER.createObjectNode().put("role", "user").put("content", "Root objective"))
          .add(MAPPER.createObjectNode().put("role", "assistant").put("content", "Prior step"))
          .add(MAPPER.createObjectNode().put("role", "tool").put("name", "read_doc").put("content", "Prior observation"));
      var base = request(server, "compaction-threshold-test", "Current question").contextCompaction(true).compactionTurnThreshold(5);
      ish.run(base.history(history));
      ArrayNode above = history.deepCopy().add(MAPPER.createObjectNode().put("role", "assistant").put("content", "Another prior step"));
      ish.run(base.history(above));
      assertEquals(5, observedTurns.get(0).size());
      assertFalse(observedTurns.get(0).toString().contains("Dual-Horizon Context Compaction Digest"));
      assertTrue(observedTurns.get(1).toString().contains("Dual-Horizon Context Compaction Digest"));
    } finally {
      server.stop(0);
    }
  }

  @Test
  void agentCompactsLongHistoryWithSharedRustAnchorAndHorizonPolicy() throws Exception {
    var observedMessages = new AtomicReference<JsonNode>();
    var server = server(body -> {
      observedMessages.set(body.path("messages").deepCopy());
      return chatReply("Final compacted response.").getBytes(StandardCharsets.UTF_8);
    }, 200);
    try (var ish = new IshClient()) {
      ArrayNode history = MAPPER.createArrayNode();
      history.add(MAPPER.createObjectNode().put("role", "system").put("content", "System instruction anchor"));
      history.add(MAPPER.createObjectNode().put("role", "user").put("content", "Turn 1: Root objective"));
      for (int index = 0; index < 20; index++) {
        history.add(MAPPER.createObjectNode().put("role", "assistant").put("content", "Step " + index + " completed"));
        history.add(MAPPER.createObjectNode().put("role", "tool").put("name", "read_doc").put("content", "Document snippet " + index));
      }
      history.add(MAPPER.createObjectNode().put("role", "user").put("content", "Turn 22: What is the current summary?"));
      var request = request(server, "compaction-test", "What is the current summary?")
          .maxTurns(2).contextCompaction(true).compactionTurnThreshold(15).history(history);
      JsonNode result = ish.run(request);
      JsonNode compacted = observedMessages.get();
      assertEquals("Final compacted response.", result.path("content").asText());
      assertTrue(compacted.size() < history.size() + 1, compacted.toPrettyString());
      assertEquals("System instruction anchor", compacted.get(0).path("content").asText());
      assertEquals("Turn 1: Root objective", compacted.get(1).path("content").asText());
      assertTrue(compacted.toString().contains("Dual-Horizon Context Compaction Digest"));
      assertTrue(compacted.get(compacted.size() - 1).path("content").asText().contains("What is the current summary?"));
    } finally {
      server.stop(0);
    }
  }

  @Test
  void agentRequestUsesTheRustAbiShape() {
    JsonNode rustDefaultsRequest = new IshClient.AgentRequest("Hello").toJson();
    assertEquals("Hello", rustDefaultsRequest.path("user_prompt").asText());
    assertFalse(rustDefaultsRequest.has("model"));
    assertFalse(rustDefaultsRequest.has("system_prompt"));
    assertFalse(rustDefaultsRequest.has("max_turns"));
    assertFalse(rustDefaultsRequest.has("sovereign"));
    JsonNode schema = MAPPER.createObjectNode().put("type", "object");
    JsonNode history = MAPPER.createArrayNode().add(MAPPER.createObjectNode().put("role", "user").put("content", "prior"));
    JsonNode traceContext = MAPPER.createObjectNode().put("traceparent", "00-0123456789abcdef0123456789abcdef-0123456789abcdef-01");
    JsonNode initialSource = MAPPER.createObjectNode().put("lookup", "cached source");
    JsonNode approvedAction = MAPPER.createObjectNode().put("name", "lookup").set("arguments", MAPPER.createObjectNode());
    var modelNode = MAPPER.createObjectNode()
        .put("provider", "openai_responses").put("name", "gpt-4o-mini").put("timeout", 42).put("store", true)
        .put("stream_options_include_usage", true).put("anthropic_prompt_caching", true)
        .put("prompt_cost_per_million_tokens", 1.25).put("completion_cost_per_million_tokens", 2.5)
        .put("cached_prompt_cost_per_million_tokens", 0.2).put("cache_write_cost_per_million_tokens", 0.4);
    modelNode.set("extra_headers", MAPPER.createObjectNode().put("X-Request-Tag", "sdk-parity"));
    modelNode.set("extra_body", MAPPER.createObjectNode().put("metadata", "test"));
    modelNode.set("cost_rate_provenance", MAPPER.createObjectNode().put("source", "provider").put("revision", "test").put("expires_at_unix", 1_800_000_000.0));
    JsonNode request = new IshClient.AgentRequest("gpt-4o-mini", "Be concise", "Hello")
        .agentName("reviewer")
        .preset("nano")
        .sovereign(true)
        .speculativeDraftModel(MAPPER.createObjectNode().put("provider", "openai_chat").put("model", "gpt-4o-mini"))
        .speculativeGate("read_only")
        .model(modelNode)
        .maxTurns(7)
        .maxUnfoldedCalls(24)
        .onBudgetExceeded("raise")
        .enableCircuitBreaker(true)
        .promptCostPerMillionTokens(4.0)
        .completionCostPerMillionTokens(12.0)
        .cachedPromptCostPerMillionTokens(0.4)
        .cacheWriteCostPerMillionTokens(5.0)
        .costRateProvenance(MAPPER.createObjectNode().put("source", "test-pricing").put("revision", "2026-11").put("expires_at_unix", 1_800_000_000.0))
        .addTool(new IshClient.Tool("fanout").description("Fan out values").parameters(schema).execute((IshClient.ToolHandler) arguments -> "ok")
                .unfoldable(true).unfoldStrategy("zip").readOnly(false).mutates(true).returnDirect(true)
                .exposedToModel(false).requiresApproval(true).secretInputs(List.of("credentials.token"))
                .rawHandles(true).parallelSafe(false))
        .autoVirtualize(true)
        .virtualizeThreshold(700)
        .contextOffload(MAPPER.createObjectNode().put("max_bytes", 1024).put("offload_dir", "offload-test").put("preview_chars", 80))
        .tombstoneObservations(true)
        .tombstoneThreshold(160)
        .structuredOutputSchema(schema)
        .structuredOutputRetries(2)
        .artifactBarrier(true)
        .expectedArtifacts(List.of("answer.json", "summary.md"))
        .maxArtifactRetries(3)
        .contextCompaction(true)
        .compactionTurnThreshold(12)
        .timeout(25)
        .history(history)
        .traceContext(traceContext)
        .workerId(3)
        .checkpointRunId("checkpoint-1")
        .resumeCheckpoint(true)
        .executionFingerprint("sha256:abc")
        .initialSourceData(initialSource)
        .inheritedSourceData(initialSource)
        .dataPlanePolicy(MAPPER.createObjectNode())
        .dataPolicyHandle("policy-handle")
        .secretMaskerHandle("masker-handle")
        .objectTableHandle("objects-handle")
        .blobTableHandle("blobs-handle")
        .skipRustDeref(true)
        .resolveSourceDataInRust(true)
        .knownSecrets(List.of("secret-value"))
        .approvedActions(List.of(approvedAction))
        .guardrails(MAPPER.createObjectNode())
        .addTool(new IshClient.Tool("lookup").description("Look up a value").parameters(schema).executeAsync((IshClient.AsyncToolHandler) arguments -> java.util.concurrent.CompletableFuture.completedFuture(arguments.path("key").asText())).readOnly(true).parallelSafe(true))
        .addTool(new IshClient.Tool("hash").operation("crypto.sha256")
            .description("Hash text in Rust")
            .parameters(schema)
            .resultTextField("sha256")
            .basePayload(MAPPER.createObjectNode())
            .readOnly(true).mutates(false).parallelSafe(true))
        .toJson();

    JsonNode model = request.path("model");
    assertEquals("openai_responses", model.path("provider").asText());
    assertEquals("gpt-4o-mini", model.path("name").asText());
    assertEquals(42, model.path("timeout").asInt());
    assertTrue(model.path("store").asBoolean());
    assertEquals("sdk-parity", model.path("extra_headers").path("X-Request-Tag").asText());
    assertEquals("test", model.path("extra_body").path("metadata").asText());
    assertTrue(model.path("stream_options_include_usage").asBoolean());
    assertTrue(model.path("anthropic_prompt_caching").asBoolean());
    assertEquals(1.25, model.path("prompt_cost_per_million_tokens").asDouble());
    assertEquals(2.5, model.path("completion_cost_per_million_tokens").asDouble());
    assertEquals(0.2, model.path("cached_prompt_cost_per_million_tokens").asDouble());
    assertEquals(0.4, model.path("cache_write_cost_per_million_tokens").asDouble());
    assertEquals("provider", model.path("cost_rate_provenance").path("source").asText());
    assertEquals("Be concise", request.path("system_prompt").asText());
    assertEquals("Hello", request.path("user_prompt").asText());
    assertEquals("reviewer", request.path("agent_name").asText());
    assertEquals("nano", request.path("preset").asText());
    assertTrue(request.path("sovereign").asBoolean());
    assertEquals("gpt-4o-mini", request.path("speculative_draft_model").path("model").asText());
    assertEquals("read_only", request.path("speculative_gate").asText());
    assertEquals(25, request.path("timeout").asInt());
    assertEquals("prior", request.path("history").get(0).path("content").asText());
    assertEquals(3, request.path("worker_id").asInt());
    assertEquals("checkpoint-1", request.path("checkpoint_run_id").asText());
    assertTrue(request.path("resume_checkpoint").asBoolean());
    assertEquals("sha256:abc", request.path("execution_fingerprint").asText());
    assertEquals("cached source", request.path("initial_source_data").path("lookup").asText());
    assertEquals("policy-handle", request.path("data_policy_handle").asText());
    assertEquals("masker-handle", request.path("secret_masker_handle").asText());
    assertEquals("objects-handle", request.path("object_table_handle").asText());
    assertEquals("blobs-handle", request.path("blob_table_handle").asText());
    assertTrue(request.path("skip_rust_deref").asBoolean());
    assertTrue(request.path("resolve_source_data_in_rust").asBoolean());
    assertEquals("secret-value", request.path("known_secrets").get(0).asText());
    assertEquals("lookup", request.path("approved_actions").get(0).path("name").asText());
    assertEquals(7, request.path("max_turns").asInt());
    assertEquals(24, request.path("max_unfolded_calls").asInt());
    assertEquals("raise", request.path("on_budget_exceeded").asText());
    assertTrue(request.path("enable_circuit_breaker").asBoolean());
    assertEquals(4.0, request.path("prompt_cost_per_million_tokens").asDouble());
    assertEquals(12.0, request.path("completion_cost_per_million_tokens").asDouble());
    assertEquals(0.4, request.path("cached_prompt_cost_per_million_tokens").asDouble());
    assertEquals(5.0, request.path("cache_write_cost_per_million_tokens").asDouble());
    assertEquals("test-pricing", request.path("cost_rate_provenance").path("source").asText());
    assertTrue(request.path("auto_virtualize").asBoolean());
    assertEquals(700, request.path("virtualize_threshold").asInt());
    assertEquals(1024, request.path("context_offload").path("max_bytes").asInt());
    assertEquals("offload-test", request.path("context_offload").path("offload_dir").asText());
    assertEquals(80, request.path("context_offload").path("preview_chars").asInt());
    assertTrue(request.path("tombstone_observations").asBoolean());
    assertEquals(160, request.path("tombstone_threshold").asInt());
    assertEquals("object", request.path("structured_output_schema").path("type").asText());
    assertEquals(2, request.path("structured_output_retries").asInt());
    assertTrue(request.path("artifact_barrier").asBoolean());
    assertEquals(List.of("answer.json", "summary.md"),
        MAPPER.convertValue(request.path("expected_artifacts"), new com.fasterxml.jackson.core.type.TypeReference<List<String>>() {}));
    assertEquals(3, request.path("max_artifact_retries").asInt());
    assertTrue(request.path("context_compaction").asBoolean());
    assertEquals(12, request.path("compaction_turn_threshold").asInt());
    JsonNode fanout = request.path("tools").get(0);
    assertEquals("fanout", fanout.path("name").asText());
    assertTrue(fanout.path("unfoldable").asBoolean());
    assertEquals("zip", fanout.path("unfold_strategy").asText());
    assertFalse(fanout.path("read_only").asBoolean());
    assertTrue(fanout.path("mutates").asBoolean());
    assertTrue(fanout.path("return_direct").asBoolean());
    assertFalse(fanout.path("exposed_to_model").asBoolean());
    assertTrue(fanout.path("requires_approval").asBoolean());
    assertEquals("credentials.token", fanout.path("secret_inputs").get(0).asText());
    assertTrue(fanout.path("raw_handles").asBoolean());
    assertFalse(fanout.path("parallel_safe").asBoolean());
    JsonNode lookup = request.path("tools").get(1);
    assertEquals("lookup", lookup.path("name").asText());
    assertEquals("object", lookup.path("parameters").path("type").asText());
    assertTrue(lookup.path("read_only").asBoolean());
    JsonNode hash = request.path("tools").get(2);
    assertEquals("hash", hash.path("name").asText());
    assertEquals("crypto.sha256", hash.path("operation").asText());
    assertEquals("sha256", hash.path("result_text_field").asText());
    assertEquals("object", hash.path("parameters").path("type").asText());
    assertTrue(hash.path("read_only").asBoolean());
    assertFalse(hash.path("mutates").asBoolean());
    assertTrue(hash.path("parallel_safe").asBoolean());
    assertTrue(model.isObject());
  }

  @Test
  void agentRequestShapeIsAcceptedByRustAbiValidation() {
    // The old ABI-shape test never asked Rust; this checks the same request shape against Rust's own schema.
    try (var ish = new IshClient()) {
      JsonNode schema = MAPPER.createObjectNode().put("type", "object");
      JsonNode payload = new IshClient.AgentRequest("gpt-4o-mini", "Be concise", "Hello")
          .model(MAPPER.createObjectNode().put("provider", "openai_responses").put("model", "gpt-4o-mini")).maxTurns(7).maxUnfoldedCalls(24).onBudgetExceeded("raise")
          .contextCompaction(true).compactionTurnThreshold(12)
          .addTool(new IshClient.Tool("fanout").description("Fan out values").parameters(schema).execute((IshClient.ToolHandler) arguments -> "ok").readOnly(false).mutates(true).parallelSafe(false))
          .toJson();
      var validation = ish.abiValidate(AbiValidateRequest.builder().operation("agent.run").payload(payload).build());
      assertTrue(validation.valid(), String.valueOf(validation));
    }
  }

  @Test
  void beforeModelLifecycleFailurePreventsModelDispatch() throws Exception {
    var modelCalls = new AtomicInteger();
    var server = server(body -> {
      modelCalls.incrementAndGet();
      return "{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":\"unexpected\"}}]}".getBytes(StandardCharsets.UTF_8);
    }, 200);
    try (var ish = new IshClient()) {
      var request = request(server, "lifecycle-failure-model", "This request must stop before the model call.")
          .lifecycle(event -> {
            if (event.path("event").asText().equals("before_model")) throw new IllegalStateException("before_model observer failed");
            return null;
          });
      assertThrows(RuntimeException.class, () -> ish.run(request));
      assertEquals(0, modelCalls.get());
    } finally {
      server.stop(0);
    }
  }

  @Test
  void modelErrorObserverFailureDoesNotReplaceProviderError() throws Exception {
    var modelCalls = new AtomicInteger();
    var events = new CopyOnWriteArrayList<String>();
    var server = server(body -> {
      modelCalls.incrementAndGet();
      return "provider request failed".getBytes(StandardCharsets.UTF_8);
    }, 500);
    try (var ish = new IshClient()) {
      var request = request(server, "lifecycle-error-model", "Exercise model-error observer handling.")
          .lifecycle(event -> {
            String name = event.path("event").asText();
            events.add(name);
            if (name.equals("model_error")) throw new IllegalStateException("model_error observer failed");
            return null;
          });
      RuntimeException failure = assertThrows(RuntimeException.class, () -> ish.run(request));
      assertFalse(failure.toString().contains("model_error observer failed"), failure.toString());
      assertEquals(List.of("before_model", "model_error"), events);
      assertEquals(1, modelCalls.get());
    } finally {
      server.stop(0);
    }
  }
}
