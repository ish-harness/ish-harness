package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import com.sun.net.httpserver.HttpServer;
import java.net.InetSocketAddress;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;
import java.util.function.BiFunction;
import org.junit.jupiter.api.Test;

/** Ported from the old IshClientTest: agent runs against a real local HTTP model endpoint that Rust calls. */
class PortBAgentTest {
  private static final ObjectMapper MAPPER = new ObjectMapper();

  /** Serves /path with the JSON body the function returns for (call number, parsed request body). */
  private static HttpServer serve(String path, BiFunction<Integer, JsonNode, ObjectNode> responder) throws Exception {
    var calls = new AtomicInteger();
    var server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext(path, exchange -> {
      try {
        JsonNode body = MAPPER.readTree(exchange.getRequestBody().readAllBytes());
        byte[] payload = MAPPER.writeValueAsBytes(responder.apply(calls.incrementAndGet(), body));
        exchange.getResponseHeaders().set("Content-Type", "application/json");
        exchange.sendResponseHeaders(200, payload.length);
        exchange.getResponseBody().write(payload);
      } finally {
        exchange.close();
      }
    });
    server.start();
    return server;
  }

  private static ObjectNode chatReply(ObjectNode message) {
    var body = MAPPER.createObjectNode();
    body.set("choices", MAPPER.createArrayNode().add(MAPPER.createObjectNode().set("message", message)));
    body.set("usage", MAPPER.createObjectNode().put("prompt_tokens", 1).put("completion_tokens", 1));
    return body;
  }

  private static ObjectNode text(String content) {
    return chatReply(MAPPER.createObjectNode().put("role", "assistant").put("content", content));
  }

  private static ObjectNode toolCall(String id, String name, String arguments) {
    var message = MAPPER.createObjectNode().put("role", "assistant").putNull("content");
    var call = MAPPER.createObjectNode().put("id", id).put("type", "function");
    call.set("function", MAPPER.createObjectNode().put("name", name).put("arguments", arguments));
    message.set("tool_calls", MAPPER.createArrayNode().add(call));
    return chatReply(message);
  }

  private static IshClient.AgentRequest request(HttpServer server, String name, String prompt) {
    return new IshClient.AgentRequest(name, "Be concise.", prompt)
        .model(MAPPER.createObjectNode().put("provider", "openai_chat").put("model", name)
            .put("api_key", "test").put("base_url", "http://127.0.0.1:" + server.getAddress().getPort() + "/v1").put("retry_attempts", 0));
  }

  private static JsonNode lastToolObservation(JsonNode result) {
    JsonNode observation = null;
    for (JsonNode message : result.path("history"))
      if (message.path("role").asText().equals("tool")) observation = message.path("content");
    return observation;
  }

  private static JsonNode lookupSchema() throws Exception {
    return MAPPER.readTree("{\"type\":\"object\",\"properties\":{\"value\":{\"type\":\"string\"}},\"required\":[\"value\"]}");
  }

  @Test
  void agentRunFailsClosedWhenHostPolicyCallbackThrows() throws Exception {
    var toolInvocations = new AtomicInteger();
    var policyCalls = new AtomicInteger();
    var thrown = new IllegalStateException("policy service unavailable");
    var server = serve("/v1/chat/completions", (call, body) -> toolCall("policy-failure-call", "lookup", "{\"value\":\"$SOURCE_DATA:restricted\"}"));
    try (var ish = new IshClient();
        var policy = new DataPlanePolicy(ish, null).withEngine(request -> {
          policyCalls.incrementAndGet();
          throw thrown;
        })) {
      var request = request(server, "policy-failure-model", "Try a protected lookup")
          .maxTurns(2)
          .initialSourceData(MAPPER.createObjectNode().put("restricted", "sensitive value"))
          .addTool(new IshClient.Tool("lookup").description("Read a protected value").parameters(lookupSchema()).execute(arguments -> {
            toolInvocations.incrementAndGet();
            return "should not execute";
          }));
      IshException failure = assertThrows(IshException.class, () -> ish.run(request.dataPolicyHandle(policy.handle())));
      // Rust fails the run closed with its own policy text and names the failed policy callback: its exception is the cause.
      assertTrue(failure.getMessage().contains("Access denied"), failure.getMessage());
      assertInstanceOf(DataPlanePolicyViolationException.class, failure);
      assertSame(thrown, failure.getCause(), failure.responseJson());
      assertEquals("policy", failure.callbackKind());
      assertTrue(policyCalls.get() > 0);
      assertEquals(0, toolInvocations.get());
    } finally {
      server.stop(0);
    }
  }

  @Test
  void cancellationInterruptsPendingAsyncPolicyCallbackBeforeToolDispatch() throws Exception {
    var toolInvocations = new AtomicInteger();
    var policyStarted = new CountDownLatch(1);
    var never = new CompletableFuture<Object>();
    var server = serve("/v1/chat/completions", (call, body) -> toolCall("policy-cancel-call", "lookup", "{\"value\":\"$SOURCE_DATA:restricted\"}"));
    try (var ish = new IshClient();
        var token = ish.newCancellationToken();
        var policy = new DataPlanePolicy(ish, null).withEngine(request -> {
          policyStarted.countDown();
          return never;
        })) {
      var request = request(server, "policy-cancel-model", "Try a protected lookup")
          .maxTurns(2)
          .initialSourceData(MAPPER.createObjectNode().put("restricted", "sensitive value"))
          .addTool(new IshClient.Tool("lookup").description("Read a protected value").parameters(lookupSchema()).execute(arguments -> {
            toolInvocations.incrementAndGet();
            return "should not execute";
          }));
      // A pending (async) policy handler belongs to the async call form; the blocking form refuses it.
      var running = ish.runAsync(request.dataPolicyHandle(policy.handle()), token);
      assertTrue(policyStarted.await(5, TimeUnit.SECONDS), "authorization callback did not start");
      token.cancel();
      var failure = assertThrows(ExecutionException.class, () -> running.get(5, TimeUnit.SECONDS));
      assertTrue(failure.getCause().getMessage().contains("StreamCancelled"), String.valueOf(failure.getCause()));
      assertEquals(0, toolInvocations.get());
    } finally {
      never.cancel(true);
      server.stop(0);
    }
  }

  @Test
  void agentKnownSecretsMaskHostToolObservationsThroughRust() throws Exception {
    var modelCalls = new AtomicInteger();
    var server = serve("/v1/chat/completions", (call, body) -> {
      modelCalls.incrementAndGet();
      return call == 1 ? toolCall("known-secret-call", "reveal_secret", "{}") : text("done");
    });
    try (var ish = new IshClient()) {
      var request = request(server, "known-secret-model", "Call the tool.")
          .maxTurns(3)
          .knownSecrets(List.of("private-token-456"))
          .addTool(new IshClient.Tool("reveal_secret").description("Reveal a test token.").parameters(MAPPER.createObjectNode().put("type", "object")).execute(arguments -> "private-token-456"));
      JsonNode result = ish.run(request);
      JsonNode observation = lastToolObservation(result);
      assertEquals("done", result.path("content").asText());
      assertEquals(2, modelCalls.get());
      assertNotNull(observation);
      assertFalse(observation.asText().contains("private-token-456"), observation.asText());
    } finally {
      server.stop(0);
    }
  }

  @Test
  void agentTombstonesOversizedPriorObservationsAndRetainsNewest() throws Exception {
    var observedMessages = new AtomicReference<JsonNode>();
    var server = serve("/v1/chat/completions", (call, body) -> {
      observedMessages.set(body.path("messages"));
      return text("synthesized");
    });
    try (var ish = new IshClient()) {
      var history = MAPPER.createArrayNode()
          .add(MAPPER.createObjectNode().put("role", "system").put("content", "System anchor"))
          .add(MAPPER.createObjectNode().put("role", "user").put("content", "Root objective"))
          .add(MAPPER.createObjectNode().put("role", "tool").put("name", "heavy_query").put("content", "old-result:" + "x".repeat(120)))
          .add(MAPPER.createObjectNode().put("role", "assistant").put("content", "Next query"))
          .add(MAPPER.createObjectNode().put("role", "tool").put("name", "heavy_query").put("content", "latest-result:" + "y".repeat(120)));
      var request = request(server, "tombstone-test", "Synthesize recent results.")
          .history(history)
          .tombstoneObservations(true)
          .tombstoneThreshold(100);
      JsonNode result = ish.run(request);
      var tools = observedMessages.get().findParents("role").stream()
          .filter(message -> message.path("role").asText().equals("tool")).toList();
      assertEquals("synthesized", result.path("content").asText());
      assertEquals(2, tools.size());
      assertTrue(tools.getFirst().path("content").asText().contains("retained in storage -> $SOURCE_DATA:heavy_query"));
      assertTrue(tools.get(1).path("content").asText().contains("latest-result:"));
    } finally {
      server.stop(0);
    }
  }

  @Test
  void agentVirtualizesHostToolObservationsIntoReadableRustBlobReferences() throws Exception {
    var modelCalls = new AtomicInteger();
    var server = serve("/v1/chat/completions", (call, body) -> {
      modelCalls.incrementAndGet();
      return call == 1 ? toolCall("large-output-call", "large_output", "{}") : text("done");
    });
    try (var ish = new IshClient();
        var blobs = ish.dataBlobCreateHandle()) {
      var request = request(server, "virtualization-test", "Call the large output tool.")
          .maxTurns(3)
          .blobTableHandle(blobs.id())
          .autoVirtualize(true)
          .virtualizeThreshold(32)
          .addTool(new IshClient.Tool("large_output").description("Return a large observation.").parameters(MAPPER.createObjectNode().put("type", "object")).execute(arguments -> "observation-payload-" + "x".repeat(256)));
      JsonNode result = ish.run(request);
      JsonNode observation = lastToolObservation(result);
      var stored = MAPPER.readTree(observation.asText());
      assertEquals("done", result.path("content").asText());
      assertEquals(2, modelCalls.get());
      assertEquals("stored", stored.path("status").asText());
      assertTrue(stored.path("handle").asText().startsWith("$DATA:"));
      assertEquals("observation-payload-" + "x".repeat(256),
          blobs.get(DataBlobGetRequest.builder().reference(stored.path("handle").asText()).build()).text());
    } finally {
      server.stop(0);
    }
  }

  @Test
  void agentTripsSharedRustCircuitBreakerAfterThreeIdenticalCalls() throws Exception {
    var modelCalls = new AtomicInteger();
    var executions = new AtomicInteger();
    var server = serve("/v1/chat/completions", (call, body) -> {
      modelCalls.incrementAndGet();
      if (call <= 3) {
        var reply = toolCall("retry-" + call, "flaky_query", "{\"query\":\"stuck_key\"}");
        ((ObjectNode) reply.path("choices").get(0).path("message")).put("content", "Retrying query.");
        return reply;
      }
      assertTrue(body.path("messages").toString().contains("[Circuit Breaker] Trip"));
      return text("Circuit breaker acknowledged.");
    });
    try (var ish = new IshClient()) {
      var request = request(server, "circuit-breaker-test", "Find record.")
          .maxTurns(6)
          .enableCircuitBreaker(true)
          .addTool(new IshClient.Tool("flaky_query").description("Look up a record.").parameters(MAPPER.createObjectNode().put("type", "object")).execute(arguments -> {
            executions.incrementAndGet();
            return "Not found";
          }));
      JsonNode result = ish.run(request);
      assertEquals("Circuit breaker acknowledged.", result.path("content").asText());
      assertEquals(2, executions.get());
      assertEquals(4, modelCalls.get());
    } finally {
      server.stop(0);
    }
  }

  private static ObjectNode rateCard(String revision, double expiresAt) {
    return MAPPER.createObjectNode().put("source", "test-rate-card").put("revision", revision).put("expires_at_unix", expiresAt);
  }

  @Test
  void agentEnforcesCostBudgetFromSharedRatesAndProvenance() throws Exception {
    var providerCalls = new AtomicInteger();
    var server = serve("/v1/chat/completions", (call, body) -> {
      providerCalls.incrementAndGet();
      return text("over budget");
    });
    try (var ish = new IshClient()) {
      var request = request(server, "cost-budget-test", "Exceed the cost budget.")
          .maxCostUsd(0.5)
          .onBudgetExceeded("raise")
          .promptCostPerMillionTokens(1_000_000)
          .completionCostPerMillionTokens(1_000_000)
          .costRateProvenance(rateCard("1", 4_000_000_000.0));
      var error = assertThrows(IshException.class, () -> ish.run(request));
      assertTrue(error.getMessage().contains("Cost budget of $0.5000 exceeded"), error.getMessage());
      var stale = request(server, "cost-budget-test", "Reject stale rates.")
          .maxCostUsd(0.5)
          .promptCostPerMillionTokens(1_000_000)
          .completionCostPerMillionTokens(1_000_000)
          .costRateProvenance(rateCard("expired", 1.0));
      var staleError = assertThrows(IshException.class, () -> ish.run(stale));
      assertTrue(staleError.getMessage().contains("stale or invalid pricing"), staleError.getMessage());
      assertEquals(1, providerCalls.get(), "stale rates must be rejected before a provider call");
    } finally {
      server.stop(0);
    }
  }

  @Test
  void agentPricesCachedPromptTokensWithSharedCachedRate() throws Exception {
    var server = serve("/v1/chat/completions", (call, body) -> {
      var reply = text("within budget");
      ((ObjectNode) reply.path("usage")).set("prompt_tokens_details", MAPPER.createObjectNode().put("cached_tokens", 1));
      return reply;
    });
    try (var ish = new IshClient()) {
      var request = request(server, "cached-cost-rate-test", "Use the cached prompt rate.")
          .maxCostUsd(0.5)
          .onBudgetExceeded("raise")
          .promptCostPerMillionTokens(1_000_000)
          .cachedPromptCostPerMillionTokens(0)
          .completionCostPerMillionTokens(0)
          .costRateProvenance(rateCard("1", 4_000_000_000.0));
      JsonNode result = ish.run(request);
      assertEquals("within budget", result.path("content").asText());
      assertEquals(1, result.path("model_usages").get(0).path("cached_prompt_tokens").asInt());
    } finally {
      server.stop(0);
    }
  }

  @Test
  void agentPricesAnthropicCacheWriteTokensWithSharedCacheWriteRate() throws Exception {
    var server = serve("/messages", (call, body) -> {
      var reply = MAPPER.createObjectNode();
      reply.set("content", MAPPER.createArrayNode().add(MAPPER.createObjectNode().put("type", "text").put("text", "within budget")));
      reply.set("usage", MAPPER.createObjectNode().put("input_tokens", 0).put("cache_creation_input_tokens", 1).put("output_tokens", 1));
      return reply;
    });
    try (var ish = new IshClient()) {
      var request = new IshClient.AgentRequest("cache-write-rate-test", "Be concise.", "Use the cache-write rate.")
          .model(MAPPER.createObjectNode().put("provider", "anthropic").put("model", "cache-write-rate-test")
              .put("api_key", "test").put("base_url", "http://127.0.0.1:" + server.getAddress().getPort()).put("retry_attempts", 0))
          .maxCostUsd(0.5)
          .onBudgetExceeded("raise")
          .promptCostPerMillionTokens(1_000_000)
          .cacheWriteCostPerMillionTokens(0)
          .completionCostPerMillionTokens(0)
          .costRateProvenance(rateCard("1", 4_000_000_000.0));
      JsonNode result = ish.run(request);
      assertEquals("within budget", result.path("content").asText());
      assertEquals(1, result.path("model_usages").get(0).path("cache_write_tokens").asInt());
    } finally {
      server.stop(0);
    }
  }

  @Test
  void agentEnforcesTokenBudgetThroughSharedRustPolicy() throws Exception {
    var server = serve("/v1/chat/completions", (call, body) -> text("over budget"));
    try (var ish = new IshClient()) {
      var request = request(server, "budget-test", "Exceed the token budget.").maxTotalTokens(0).onBudgetExceeded("raise");
      var error = assertThrows(IshException.class, () -> ish.run(request));
      assertTrue(error.getMessage().contains("Token budget of 0 exceeded"), error.getMessage());
    } finally {
      server.stop(0);
    }
  }
}
