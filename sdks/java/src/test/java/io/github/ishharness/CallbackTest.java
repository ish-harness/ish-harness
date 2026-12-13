package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.JsonNode;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.atomic.AtomicInteger;
import org.junit.jupiter.api.Test;

/** Host requests driven by Rust through the completion entry point: model, tool, lifecycle, policy, stream, cancellation and
 * failure capture. The model is served by the host model provider, so no HTTP server is involved. Hand-written test. */
class CallbackTest {
  private static final JsonNode ECHO_PARAMETERS = IshJson.MAPPER.valueToTree(Map.of("type", "object", "properties", Map.of("text", Map.of("type", "string"))));

  private static IshClient.AgentRequest request(String name) {
    return new IshClient.AgentRequest("m", "Use tools.", "go").agentName(name);
  }

  private static Object finalAnswer(String content) {
    return Map.of("content", content, "tool_calls", List.of(), "prompt_tokens", 1, "completion_tokens", 1);
  }

  private static Object toolCall(String text) {
    Map<String, Object> response = new java.util.LinkedHashMap<>();
    response.put("content", null);
    response.put("prompt_tokens", 1);
    response.put("completion_tokens", 1);
    response.put("tool_calls", List.of(Map.of("id", "c1", "name", "echo", "arguments", Map.of("text", text))));
    return response;
  }

  @Test
  void modelToolAndLifecycleRequestsAreDrivenByRust() {
    try (IshClient client = new IshClient()) {
      AtomicInteger modelCalls = new AtomicInteger(), lifecycleCalls = new AtomicInteger();
      List<String> seen = new CopyOnWriteArrayList<>();
      JsonNode result = client.run(request("java-host-model")
          .modelProvider(JsonModels.json(r -> modelCalls.incrementAndGet() == 1 ? toolCall("hello") : finalAnswer("42")))
          .addTool(new IshClient.Tool("echo").description("Echo text").parameters(ECHO_PARAMETERS).execute(arguments -> {
            seen.add("echo:" + arguments.get("text").asText());
            return "echoed";
          }))
          .lifecycle(r -> {
            lifecycleCalls.incrementAndGet();
            return null; // no change
          }));
      assertEquals("42", result.get("content").asText());
      assertEquals(1, result.get("tool_calls_count").asInt());
      assertEquals(2, modelCalls.get());
      assertEquals(List.of("echo:hello"), seen);
      assertTrue(lifecycleCalls.get() > 0, "Rust never called the lifecycle hook");
    }
  }

  @Test
  void streamReceivesEvents() {
    try (IshClient client = new IshClient()) {
      List<StreamEvent> events = new CopyOnWriteArrayList<>();
      JsonNode result = client.streamTo(request("java-stream").modelProvider(JsonModels.json(r -> finalAnswer("done"))), events::add);
      assertEquals("done", result.get("content").asText());
      assertTrue(!events.isEmpty() && events.stream().allMatch(java.util.Objects::nonNull), "stream events: " + events.size());
    }
  }

  @Test
  void policyDecisionIsAppliedByRust() {
    try (IshClient client = new IshClient()) {
      AtomicInteger asked = new AtomicInteger(), calls = new AtomicInteger();
      List<String> seen = new CopyOnWriteArrayList<>();
      IshClient.AgentRequest request = request("java-policy").extra(Map.of("sanitize_literal_arguments", true))
          .addTool(new IshClient.Tool("echo").description("Echo text").parameters(ECHO_PARAMETERS).execute(arguments -> {
            seen.add(arguments.get("text").asText());
            return "ok";
          }))
          .modelProvider(JsonModels.json(r -> calls.incrementAndGet() == 1 ? toolCall("password=hunter2") : finalAnswer("ok")));
      try (DataPlanePolicy policy = new DataPlanePolicy(client, null).withEngine(decision -> {
        asked.incrementAndGet();
        if (decision.path("action").asText().equals("sanitize"))
          return Map.of("allowed", true, "sanitized_payload", decision.get("payload").asText().replace("password=hunter2", "password=[REDACTED_PASSWORD]"));
        return Map.of("allowed", true);
      })) {
        client.run(request.dataPolicyHandle(policy.handle()));
      }
      assertTrue(asked.get() > 0, "Rust never asked the host policy");
      assertEquals(List.of("password=[REDACTED_PASSWORD]"), seen);
    }
  }

  @Test
  void toolFailureIsReportedToTheModelAndModelFailureFailsTheRun() {
    try (IshClient client = new IshClient()) {
      AtomicInteger calls = new AtomicInteger();
      List<JsonNode> second = new ArrayList<>();
      JsonNode result = client.run(request("java-tool-failure")
          .addTool(new IshClient.Tool("echo").description("Echo text").parameters(ECHO_PARAMETERS).execute(arguments -> {
            throw new IllegalStateException("tool exploded");
          }))
          .modelProvider(JsonModels.json(r -> {
            if (calls.incrementAndGet() == 1) return toolCall("x");
            second.add(r);
            return finalAnswer("recovered");
          })));
      assertEquals("recovered", result.get("content").asText(), "a tool failure is not fatal");
      assertTrue(second.get(0).toString().contains("tool exploded"), "the model did not see the tool failure text");

      IshException error = assertThrows(IshException.class, () -> client.run(request("java-model-failure").modelProvider(JsonModels.json(r -> {
        throw new IllegalStateException("model callback boom");
      }))));
      assertTrue(error.getMessage().contains("model callback boom") && error.getCause() instanceof IllegalStateException, error.getMessage());
    }
  }

  @Test
  void cancellationCancelsTheRunInRust() {
    try (IshClient client = new IshClient()) {
      IshClient.CancellationToken cancellation = new IshClient.CancellationToken();
      AtomicInteger calls = new AtomicInteger();
      IshException error = assertThrows(IshException.class, () -> client.run(request("java-cancel")
          .addTool(new IshClient.Tool("echo").description("Echo text").parameters(ECHO_PARAMETERS).execute(arguments -> "again"))
          .modelProvider(JsonModels.json(r -> {
            if (calls.incrementAndGet() == 2) cancellation.cancel(); // from inside a request: must reach Rust before it returns
            return calls.get() > 50 ? finalAnswer("never cancelled") : toolCall("loop");
          })), cancellation));
      assertTrue(calls.get() < 50, "Rust kept running after cancellation (" + calls.get() + " model calls)");
      assertTrue(error.getMessage().toLowerCase().contains("cancel"), error.getMessage());

      IshClient.CancellationToken already = new IshClient.CancellationToken();
      already.cancel();
      AtomicInteger modelCalls = new AtomicInteger();
      assertThrows(IshException.class, () -> client.run(request("java-precancelled").modelProvider(JsonModels.json(r -> {
        modelCalls.incrementAndGet();
        return finalAnswer("ran");
      })), already));
      assertEquals(0, modelCalls.get(), "model calls after a pre-cancelled token");
    }
  }

  @Test
  void requestsMayCallBackIntoTheClient() {
    try (IshClient client = new IshClient()) {
      AtomicInteger calls = new AtomicInteger();
      JsonNode result = client.run(request("java-reentrant")
          .addTool(new IshClient.Tool("echo").description("Echo text").parameters(ECHO_PARAMETERS).execute(arguments -> IshJson.text(client.idGenerate())))
          .modelProvider(JsonModels.json(r -> calls.incrementAndGet() == 1 ? toolCall("x") : finalAnswer("done"))));
      assertEquals("done", result.get("content").asText());
    }
  }

  @Test
  void aRequestForAnUnknownSessionIsIgnored() throws Exception {
    // Rust's user data is a session id: a stale or forged id is looked up, never dereferenced, and nothing is served.
    try (IshClient client = new IshClient()) {
      var notify = NativeLib.notify;
      for (long user : new long[] {0, 8, 0x7fff0001L}) notify.notify(user, 1, "anything", "{}");
    }
  }
}
