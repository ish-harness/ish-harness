package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import com.sun.net.httpserver.HttpServer;
import java.net.InetSocketAddress;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;
import java.util.function.IntFunction;
import org.junit.jupiter.api.Test;

/** Ports of the agent lifecycle / context-offload / fan-out tests: Rust drives an OpenAI-compatible HTTP provider. */
class PortDAgentTest {
  private static final ObjectMapper MAPPER = new ObjectMapper();

  private interface Responder {
    void respond(com.sun.net.httpserver.HttpExchange exchange, int call) throws Exception;
  }

  private static HttpServer server(AtomicInteger modelCalls, Responder responder) throws Exception {
    HttpServer server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext("/v1/chat/completions", exchange -> {
      try {
        exchange.getRequestBody().readAllBytes();
        responder.respond(exchange, modelCalls.incrementAndGet());
      } catch (RuntimeException | java.io.IOException e) {
        throw e;
      } catch (Exception e) {
        throw new RuntimeException(e);
      } finally {
        exchange.close();
      }
    });
    server.start();
    return server;
  }

  /** A server whose turn N answers with the JSON chat completion from {@code script(N)}. */
  private static HttpServer jsonServer(AtomicInteger modelCalls, IntFunction<JsonNode> messageForCall) throws Exception {
    return server(modelCalls, (exchange, call) -> {
      var body = MAPPER.createObjectNode();
      body.set("choices", MAPPER.createArrayNode().add(MAPPER.createObjectNode().set("message", messageForCall.apply(call))));
      body.set("usage", MAPPER.createObjectNode().put("prompt_tokens", 1).put("completion_tokens", 1));
      byte[] payload = MAPPER.writeValueAsBytes(body);
      exchange.getResponseHeaders().set("Content-Type", "application/json");
      exchange.sendResponseHeaders(200, payload.length);
      exchange.getResponseBody().write(payload);
    });
  }

  private static ObjectNode assistant() {
    return MAPPER.createObjectNode().put("role", "assistant");
  }

  private static JsonNode makeToolCall(String id, String name, String arguments) {
    var call = MAPPER.createObjectNode().put("id", id).put("type", "function");
    call.set("function", MAPPER.createObjectNode().put("name", name).put("arguments", arguments));
    return call;
  }

  private static IshClient.AgentRequest request(HttpServer server, String name, String prompt) {
    return new IshClient.AgentRequest(name, "Be concise.", prompt)
        .model(MAPPER.createObjectNode().put("provider", "openai_chat").put("model", name)
            .put("api_key", "test").put("base_url", "http://127.0.0.1:" + server.getAddress().getPort() + "/v1").put("retry_attempts", 0));
  }

  @Test
  void modelErrorObserverFailureDoesNotReplaceProviderErrorTest() throws Exception {
    var modelCalls = new AtomicInteger();
    var events = new CopyOnWriteArrayList<String>();
    HttpServer server = server(modelCalls, (exchange, call) -> {
      byte[] payload = "provider request failed".getBytes(StandardCharsets.UTF_8);
      exchange.sendResponseHeaders(500, payload.length);
      exchange.getResponseBody().write(payload);
    });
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

  @Test
  void toolLifecycleFailuresPreserveTheRustDispatchBoundaryTest() throws Exception {
    var modelCalls = new AtomicInteger();
    var toolCalls = new AtomicInteger();
    var events = new CopyOnWriteArrayList<String>();
    HttpServer server = jsonServer(modelCalls, call -> {
      var message = assistant();
      message.putNull("content");
      message.set("tool_calls", MAPPER.createArrayNode().add(makeToolCall("lifecycle-tool-" + call, "effect", "{}")));
      return message;
    });
    try (var ish = new IshClient()) {
      var beforeFailure = request(server, "lifecycle-tool-model", "Stop before effect.")
          .addTool(new IshClient.Tool("effect").description("Record an effect").parameters(MAPPER.createObjectNode().put("type", "object")).execute(args -> {
            toolCalls.incrementAndGet();
            return "effect recorded";
          }))
          .lifecycle(event -> {
            String name = event.path("event").asText();
            events.add(name);
            if (name.equals("before_tool")) throw new IllegalStateException("before_tool observer failed");
            return null;
          });
      RuntimeException beforeError = assertThrows(RuntimeException.class, () -> ish.run(beforeFailure));
      assertNotNull(beforeError.getCause());
      assertEquals("before_tool observer failed", beforeError.getCause().getMessage());
      assertEquals(List.of("before_model", "after_model", "before_tool"), events);
      assertEquals(1, modelCalls.get());
      assertEquals(0, toolCalls.get());

      events.clear();
      var afterFailure = request(server, "lifecycle-tool-model", "Stop after effect.")
          .addTool(new IshClient.Tool("effect").description("Record an effect").parameters(MAPPER.createObjectNode().put("type", "object")).execute(args -> {
            toolCalls.incrementAndGet();
            return "effect recorded";
          }))
          .lifecycle(event -> {
            String name = event.path("event").asText();
            events.add(name);
            if (name.equals("after_tool")) throw new IllegalStateException("after_tool observer failed");
            return null;
          });
      RuntimeException afterError = assertThrows(RuntimeException.class, () -> ish.run(afterFailure));
      assertNotNull(afterError.getCause());
      assertEquals("after_tool observer failed", afterError.getCause().getMessage());
      assertEquals(List.of("before_model", "after_model", "before_tool", "after_tool"), events);
      assertEquals(2, modelCalls.get());
      assertEquals(1, toolCalls.get());
    } finally {
      server.stop(0);
    }
  }

  @Test
  void agentRunAppliesSharedContextOffloadToHostToolOutputTest() throws Exception {
    var directory = Files.createTempDirectory("ish-java-agent-offload-");
    var modelCalls = new AtomicInteger();
    HttpServer server = jsonServer(modelCalls, call -> {
      var message = assistant();
      if (call == 1) {
        message.putNull("content");
        message.set("tool_calls", MAPPER.createArrayNode().add(makeToolCall("java-offload-call", "large_output", "{}")));
      } else {
        message.put("content", "done");
      }
      return message;
    });
    try (var ish = new IshClient()) {
      List<String> lifecycleEvents = new CopyOnWriteArrayList<>();
      AtomicReference<String> lifecycleToolArgument = new AtomicReference<>();
      var request = request(server, "context-offload-model", "Run the large output tool.")
          .maxTurns(3)
          .contextOffload(MAPPER.createObjectNode().put("max_bytes", 16).put("offload_dir", directory.toString()).put("preview_chars", 8))
          .addTool(new IshClient.Tool("large_output").description("Return a large test payload.").parameters(MAPPER.createObjectNode().put("type", "object")).execute(arguments -> {
            lifecycleToolArgument.set(arguments.path("lifecycle_marker").asText());
            return "payload-" + "x".repeat(256);
          }))
          .lifecycle(event -> {
            lifecycleEvents.add(event.path("event").asText());
            if (event.path("event").asText().equals("before_tool")) {
              var changed = (ObjectNode) event.path("context").deepCopy();
              ((ObjectNode) changed.path("input_payload")).put("lifecycle_marker", "mutated-by-rust");
              return changed;
            }
            return null;
          });
      JsonNode result = ish.run(request);
      assertTrue(lifecycleEvents.contains("before_model") && lifecycleEvents.contains("after_model"));
      assertTrue(lifecycleEvents.contains("before_tool") && lifecycleEvents.contains("after_tool"));
      assertEquals("mutated-by-rust", lifecycleToolArgument.get());
      assertEquals("done", result.path("content").asText());
      assertEquals(2, modelCalls.get());
      JsonNode toolMessage = null;
      for (JsonNode message : result.path("history")) {
        if (message.path("role").asText().equals("tool")) toolMessage = message;
      }
      assertTrue(toolMessage != null && toolMessage.path("content").asText().contains("Output truncated: 264 bytes offloaded"));
      Path artifact;
      try (var files = Files.list(directory)) {
        artifact = files.findFirst().orElseThrow();
      }
      assertEquals("payload-" + "x".repeat(256), Files.readString(artifact));
    } finally {
      server.stop(0);
      try (var files = Files.list(directory)) {
        files.forEach(path -> {
          try {
            Files.deleteIfExists(path);
          } catch (Exception ignored) {
          }
        });
      }
      Files.deleteIfExists(directory);
    }
  }

  @Test
  void modelChunkLifecycleFailureIsBestEffortTest() throws Exception {
    HttpServer server = server(new AtomicInteger(), (exchange, call) -> {
      exchange.getResponseHeaders().set("Content-Type", "text/event-stream");
      exchange.sendResponseHeaders(200, 0);
      exchange.getResponseBody().write(
          ("data: {\"choices\":[{\"delta\":{\"content\":\"chunk-survives\"}}]}\n\n"
              + "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}\n\n"
              + "data: [DONE]\n\n").getBytes(StandardCharsets.UTF_8));
      exchange.getResponseBody().flush();
    });
    try (var ish = new IshClient()) {
      var lifecycleEvents = new CopyOnWriteArrayList<String>();
      var streamEvents = new CopyOnWriteArrayList<StreamEvent>();
      var request = request(server, "java-best-effort-chunk", "Stream a response.")
          .maxTurns(1)
          .lifecycle(event -> {
            String eventName = event.path("event").asText();
            lifecycleEvents.add(eventName);
            if (eventName.equals("model_chunk")) throw new IllegalStateException("chunk observer failed");
            return null;
          });
      JsonNode result = ish.streamTo(request, streamEvents::add);
      assertEquals("chunk-survives", result.path("content").asText());
      assertTrue(lifecycleEvents.contains("model_chunk"));
      assertTrue(streamEvents.stream().anyMatch(event -> event.eventType().equals("token")));
    } finally {
      server.stop(0);
    }
  }

  @Test
  void agentRunPreservesZipCartesianAndRustOperationFanOutMetadataTest() throws Exception {
    var hostCalls = new CopyOnWriteArrayList<String>();
    var modelCalls = new AtomicInteger();
    HttpServer server = jsonServer(modelCalls, call -> {
      var message = assistant();
      if (call == 1) {
        message.putNull("content");
        var toolCalls = MAPPER.createArrayNode();
        toolCalls.add(makeToolCall("zip-call", "zip_values", "{\"left\":[\"a\",\"b\",\"c\"],\"right\":[\"1\",\"2\"]}"));
        toolCalls.add(makeToolCall("product-call", "product_values", "{\"left\":[\"a\",\"b\"],\"right\":[\"1\",\"2\"]}"));
        toolCalls.add(makeToolCall("hash-call", "hash_values", "{\"text\":[\"a\",\"b\"]}"));
        message.set("tool_calls", toolCalls);
      } else {
        message.put("content", "done");
      }
      return message;
    });
    try (var ish = new IshClient()) {
      var pairSchema = MAPPER.readTree("{\"type\":\"object\",\"properties\":{\"left\":{\"type\":\"array\",\"items\":{\"type\":\"string\"}},\"right\":{\"type\":\"array\",\"items\":{\"type\":\"string\"}}}}");
      var hashSchema = MAPPER.readTree("{\"type\":\"object\",\"properties\":{\"text\":{\"type\":\"array\",\"items\":{\"type\":\"string\"}}}}");
      var request = request(server, "fanout-model", "Exercise fan-out")
          .maxTurns(3)
          .maxUnfoldedCalls(8)
          .addTool(new IshClient.Tool("zip_values").description("Zip the arrays").parameters(pairSchema).execute(args -> {
            String value = args.path("left").asText() + args.path("right").asText();
            hostCalls.add(value);
            return value;
          }).unfoldable(true).unfoldStrategy("zip"))
          .addTool(new IshClient.Tool("product_values").description("Cross the arrays").parameters(pairSchema).execute(args -> {
            String value = args.path("left").asText() + args.path("right").asText();
            hostCalls.add(value);
            return value;
          }).unfoldable(true).unfoldStrategy("cartesian_product"))
          .addTool(new IshClient.Tool("hash_values").operation("crypto.sha256").description("Hash each input").parameters(hashSchema).unfoldable(true));
      JsonNode result = ish.run(request);
      assertEquals("done", result.path("content").asText());
      assertEquals(List.of("a1", "b2", "a1", "a2", "b1", "b2"), hostCalls);
      var callCounts = new ArrayList<Integer>();
      for (JsonNode message : result.path("history")) {
        if (message.path("role").asText().equals("tool")) {
          callCounts.add(MAPPER.readTree(message.path("content").asText()).path("total_calls").asInt());
        }
      }
      assertEquals(List.of(2, 4, 2), callCounts);
      assertEquals(2, modelCalls.get());
    } finally {
      server.stop(0);
    }
  }

  @Test
  void agentRunCountsHostCallbackExceptionsAsRecoverableFailedFanOutChildrenTest() throws Exception {
    var modelCalls = new AtomicInteger();
    HttpServer server = jsonServer(modelCalls, call -> {
      var message = assistant();
      if (call == 1) {
        message.putNull("content");
        message.set("tool_calls", MAPPER.createArrayNode().add(makeToolCall("recoverable-call", "process_values", "{\"values\":[\"bad\",\"good\"]}")));
      } else {
        message.put("content", "recovered");
      }
      return message;
    });
    try (var ish = new IshClient()) {
      var schema = MAPPER.readTree("{\"type\":\"object\",\"properties\":{\"values\":{\"type\":\"array\",\"items\":{\"type\":\"string\"}}}}");
      var request = request(server, "fanout-error-model", "Process both values")
          .addTool(new IshClient.Tool("process_values").description("Process each value").parameters(schema).execute(args -> {
            String value = args.path("values").asText();
            if (value.equals("bad")) throw new IllegalArgumentException("bad input");
            return "processed " + value;
          }).unfoldable(true));
      JsonNode result = ish.run(request);
      assertEquals("recovered", result.path("content").asText());
      var composite = MAPPER.readTree(result.path("history").findValuesAsText("content").stream()
          .filter(content -> content.contains("\"unfolded\":true")).findFirst().orElseThrow());
      assertEquals(1, composite.path("successful_calls").asInt());
      assertEquals(1, composite.path("failed_calls").asInt());
      assertEquals("error", composite.path("results").get(0).path("status").asText());
      assertTrue(composite.path("results").get(0).path("error").asText().contains("bad input"));
      assertEquals("success", composite.path("results").get(1).path("status").asText());
      assertEquals(2, modelCalls.get());
    } finally {
      server.stop(0);
    }
  }

  @Test
  void agentRunEnforcesSharedFanOutLimitBeforeHostCallbackTest() throws Exception {
    var hostCalls = new AtomicInteger();
    HttpServer server = jsonServer(new AtomicInteger(), call -> {
      var message = assistant().putNull("content");
      message.set("tool_calls", MAPPER.createArrayNode().add(makeToolCall("too-many", "batch_values", "{\"values\":[\"a\",\"b\",\"c\"]}")));
      return message;
    });
    try (var ish = new IshClient()) {
      var schema = MAPPER.readTree("{\"type\":\"object\",\"properties\":{\"values\":{\"type\":\"array\",\"items\":{\"type\":\"string\"}}}}");
      var request = request(server, "fanout-limit-model", "Exercise fan-out limit.")
          .maxUnfoldedCalls(2)
          .addTool(new IshClient.Tool("batch_values").description("Batch values").parameters(schema).execute(args -> {
            hostCalls.incrementAndGet();
            return "unexpected";
          }).unfoldable(true));
      var error = assertThrows(IshException.class, () -> ish.run(request));
      assertTrue(error.getMessage().contains("FanOutLimitExceededError: Unfolded calls count (3) exceeds limit of 2"), error.getMessage());
      assertEquals(0, hostCalls.get());
    } finally {
      server.stop(0);
    }
  }

  @Test
  void agentRunApprovalBlocksFanOutBeforeHostCallbackTest() throws Exception {
    var hostCalls = new AtomicInteger();
    HttpServer server = jsonServer(new AtomicInteger(), call -> {
      var message = assistant().putNull("content");
      message.set("tool_calls", MAPPER.createArrayNode().add(makeToolCall("approval-call", "protected_batch", "{\"values\":[\"a\",\"b\"]}")));
      return message;
    });
    try (var ish = new IshClient()) {
      var schema = MAPPER.readTree("{\"type\":\"object\",\"properties\":{\"values\":{\"type\":\"array\",\"items\":{\"type\":\"string\"}}}}");
      var request = request(server, "fanout-approval-model", "Exercise approval gate.")
          .addTool(new IshClient.Tool("protected_batch").description("Protected batch").parameters(schema).execute(args -> {
            hostCalls.incrementAndGet();
            return "unexpected";
          }).unfoldable(true).requiresApproval(true));
      var error = assertThrows(IshException.class, () -> ish.run(request));
      assertEquals("approval_required", error.code());
      assertTrue(error.details().path("reason").asText().contains("Action 'protected_batch' requires manual approval"));
      assertEquals("protected_batch", error.details().path("action").path("name").asText());
      assertEquals(0, hostCalls.get());
    } finally {
      server.stop(0);
    }
  }

  @Test
  void structuredOutputRetriesForwardValuesToRustForNormalizationTest() {
    var request = new IshClient.AgentRequest("gpt-4o-mini", "Be concise", "Hello");
    assertEquals(-1, request.structuredOutputRetries(-1).toJson().path("structured_output_retries").asInt());
    assertEquals(6, request.structuredOutputRetries(6).toJson().path("structured_output_retries").asInt());
  }

  @Test
  void budgetBehaviorSettersDoNotValidateLocallyTest() {
    var request = new IshClient.AgentRequest("gpt-4o-mini", "Be concise", "Hello");
    assertEquals("ignore", request.onBudgetExceeded("ignore").toJson().path("on_budget_exceeded").asText());
    assertEquals(-0.1, request.promptCostPerMillionTokens(-0.1).toJson().path("prompt_cost_per_million_tokens").asDouble());
    assertDoesNotThrow(() -> request.cacheWriteCostPerMillionTokens(Double.NaN));
  }
}
