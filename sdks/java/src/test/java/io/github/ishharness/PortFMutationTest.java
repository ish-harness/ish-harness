package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import com.sun.net.httpserver.HttpServer;
import java.net.InetSocketAddress;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.atomic.AtomicInteger;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

/** Ported from OpsMutationAcksTest and OpsMutationValuesTest: every assertion is on a value Rust returned. */
class PortFMutationTest {
  private static final ObjectMapper JSON = new ObjectMapper();

  private static ObjectNode req(Object... kv) {
    ObjectNode node = JSON.createObjectNode();
    for (int i = 0; i < kv.length; i += 2) node.set((String) kv[i], JSON.valueToTree(kv[i + 1]));
    return node;
  }

  private static JsonNode parse(String json) {
    try {
      return JSON.readTree(json);
    } catch (Exception e) {
      throw new IllegalStateException(e);
    }
  }

  private static void close(IshClient ish, String handle) {
    ish.ops().handleClose(HandleCloseRequest.builder().handle(handle).build());
  }

  // ---------------------------------------------------------------------------------------------- OpsMutationAcks

  @Test
  void blobTableClearAcknowledged(@TempDir Path dir) {
    try (IshClient ish = IshClient.load()) {
      String h = ish.invoke("data.blob.create", req("directory", dir.toString())).path("handle").asText();
      String ref = ish.invoke("data.blob.store",
          req("handle", h, "text", "payload", "mime_type", "text/plain", "filename", "a.txt")).path("reference").asText();
      assertTrue(ish.invoke("data.blob.contains", req("handle", h, "reference", ref)).path("contains").asBoolean());
      ish.invoke("data.blob.clear", req("handle", h));
      JsonNode stats = ish.invoke("data.blob.cache_stats", req("handle", h));
      assertFalse(stats.isEmpty(), stats.toString());
      close(ish, h);
    }
  }

  @Test
  void metricsLifecycleRecorded() {
    try (IshClient ish = IshClient.load()) {
      String h = ish.invoke("metrics.create", req()).path("handle").asText();
      ish.invoke("metrics.record_call", req("handle", h, "entity_type", "tool", "duration_ms", 12.5));
      ish.invoke("metrics.record_error", req("handle", h));
      ish.invoke("metrics.on_lifecycle", req("handle", h,
          "request", parse("{\"event\":\"before_model\",\"context\":{\"agent_name\":\"a\"}}")));
      JsonNode snapshot = ish.invoke("metrics.snapshot", req("handle", h));
      assertFalse(snapshot.isEmpty(), snapshot.toString());
      close(ish, h);
    }
  }

  @Test
  void workflowRejectAcknowledged(@TempDir Path dir) throws Exception {
    try (IshClient ish = IshClient.load()) {
      String h = ish.ops().persistenceCreate(
          PersistenceCreateRequest.builder().path(dir.resolve("w.sqlite").toString()).build()).handle();
      AtomicInteger calls = new AtomicInteger();
      var paused = ish.runWorkflowStepAsync(
          WorkflowCallbackStepRunRequest.builder().handle(h).workflowId("ops-reject").stepName("reject_step")
              .stepKey("reject-key").input(Map.of("value", 1)).requiresApproval(true).retries(1L).backoffSeconds(0.0)
              .backoffFactor(2.0).build(),
          (input, token) -> {
            calls.incrementAndGet();
            return CompletableFuture.completedFuture(JSON.createObjectNode().put("answer", 42));
          },
          new WorkflowStepCancellationToken()).toCompletableFuture().get();
      String snapshotId = paused.snapshotId();
      assertNotNull(snapshotId);
      assertFalse(snapshotId.isBlank());
      JsonNode rejected = ish.invoke("workflow.reject", req("handle", h, "snapshot_id", snapshotId, "feedback", "not allowed"));
      assertTrue(rejected.path("rejected").asBoolean(), rejected.toString());
      assertEquals(0, calls.get());
      close(ish, h);
    }
  }

  // -------------------------------------------------------------------------------------------- OpsMutationValues

  @Test
  void a2aAppendMessageReportsAppended() {
    try (IshClient ish = IshClient.load()) {
      String h = ish.invoke("a2a.create", req()).path("handle").asText();
      JsonNode message = ish.invoke("a2a.message.create", req("handle", h, "sender", "planner", "recipient", "worker",
          "action", "ping", "payload", Map.of("n", 1), "correlation_id", "corr-1")).path("message");
      assertTrue(ish.invoke("a2a.message.append", req("handle", h, "message", message)).path("appended").asBoolean());
      JsonNode history = ish.invoke("a2a.history", req("handle", h)).path("messages");
      assertEquals(1, history.size());
      assertEquals("corr-1", history.get(0).path("correlation_id").asText());
      close(ish, h);
    }
  }

  @Test
  void contextPromptIsRustRendering() {
    try (IshClient ish = IshClient.load(); ContextStore context = new ContextStore(ish.ops())) {
      context.set(ContextSetRequest.builder().key("alpha").value("one-value").build());
      String prompt = context.prompt();
      assertTrue(prompt.contains("alpha"), prompt);
      assertTrue(prompt.contains("one-value"), prompt);
      assertFalse(prompt.contains("~MUTATED"));
    }
  }

  private static int count(IshClient ish, String h) {
    return ish.invoke("data.object.len", req("handle", h)).path("count").asInt();
  }

  private static boolean contains(IshClient ish, String h, String ref) {
    return ish.invoke("data.object.contains", req("handle", h, "reference", ref)).path("contains").asBoolean();
  }

  private static boolean delete(IshClient ish, String h, String ref) {
    return ish.invoke("data.object.delete", req("handle", h, "reference", ref)).path("deleted").asBoolean();
  }

  private static String store(IshClient ish, String h, String text) {
    return ish.invoke("data.object.store", req("handle", h, "text", text)).path("reference").asText();
  }

  @Test
  void objectTableCountsAndMembership() {
    try (IshClient ish = IshClient.load()) {
      String h = ish.invoke("data.object.create", req()).path("handle").asText();
      assertEquals(0, count(ish, h));
      String ref = store(ish, h, "hello");
      assertEquals(1, count(ish, h));
      assertTrue(contains(ish, h, ref));
      assertFalse(contains(ish, h, "missing-ref"));
      assertFalse(delete(ish, h, "missing-ref"));
      assertTrue(delete(ish, h, ref));
      assertEquals(0, count(ish, h));
      store(ish, h, "a");
      store(ish, h, "b");
      assertEquals(2, count(ish, h));
      ish.invoke("data.object.clear", req("handle", h));
      assertEquals(0, count(ish, h));
      close(ish, h);
    }
  }

  @Test
  void parseJsonlReturnsCases() {
    try (IshClient ish = IshClient.load()) {
      JsonNode cases = ish.invoke("eval.parse_jsonl",
          req("text", "{\"input\":\"first prompt\"}\n{\"input\":\"second prompt\"}\n")).path("cases");
      assertEquals(2, cases.size());
      assertEquals("first prompt", cases.get(0).path("input").asText());
      assertEquals("second prompt", cases.get(1).path("input").asText());
    }
  }

  @Test
  void publishBatchReturnsRustEvents() {
    try (IshClient ish = IshClient.load()) {
      String h = ish.invoke("events.create", req()).path("handle").asText();
      JsonNode events = ish.invoke("events.publish_batch", req("handle", h, "source", "unit-source", "events", List.of(
          Map.of("topic", "alerts.one", "payload", Map.of("n", 1)),
          Map.of("topic", "alerts.two", "payload", Map.of("n", 2))))).path("events");
      assertEquals(2, events.size());
      assertEquals("alerts.one", events.get(0).path("topic").asText());
      assertEquals("alerts.two", events.get(1).path("topic").asText());
      assertEquals("unit-source", events.get(0).path("source").asText());
      assertTrue(events.get(1).toString().contains("alerts.two"), events.toString());
      assertFalse(events.get(1).path("event_id").asText().isBlank(), events.toString());
      close(ish, h);
    }
  }

  @Test
  void modelDecideReturnsProviderAnswers() throws Exception {
    HttpServer server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext("/", exchange -> {
      exchange.getRequestBody().readAllBytes();
      byte[] reply = ("{\"content\":[{\"type\":\"tool_use\",\"name\":\"submit_decisions\","
          + "\"input\":{\"is_open\":true,\"priority\":\"high\"}}],"
          + "\"usage\":{\"input_tokens\":9,\"output_tokens\":3}}").getBytes(StandardCharsets.UTF_8);
      exchange.getResponseHeaders().add("Content-Type", "application/json");
      exchange.sendResponseHeaders(200, reply.length);
      exchange.getResponseBody().write(reply);
      exchange.close();
    });
    server.start();
    try (IshClient ish = IshClient.load()) {
      JsonNode questions = parse(
          "[{\"type\":\"predicate\",\"name\":\"is_open\",\"instructions\":\"Open?\"},"
              + "{\"type\":\"choice\",\"name\":\"priority\",\"instructions\":\"Priority?\","
              + "\"choices\":[\"high\",\"low\"]}]");
      ObjectNode request = req("provider", "anthropic", "model", "claude-unit-model",
          "base_url", "http://127.0.0.1:" + server.getAddress().getPort(), "api_key", "unit-key",
          "input", "Ticket is open and high priority.");
      request.set("questions", questions);
      JsonNode result = ish.invoke("model.decide", request);
      assertEquals("anthropic", result.path("provider").asText());
      assertEquals("claude-unit-model", result.path("model").asText());
      assertEquals(9, result.path("input_tokens").asInt());
      assertEquals(3, result.path("output_tokens").asInt());
      assertTrue(result.path("answers").toString().contains("high"), result.toString());
      assertTrue(result.toString().contains("true"), result.toString());
    } finally {
      server.stop(0);
    }
  }

  @Test
  void updateIntentStatusReturnsSequence(@TempDir Path dir) {
    try (IshClient ish = IshClient.load()) {
      String h = ish.ops().persistenceCreate(
          PersistenceCreateRequest.builder().path(dir.resolve("i.sqlite").toString()).build()).handle();
      ObjectNode intent = req("intent_id", "intent-1", "step_id", "step-1", "idempotency_key", "key-1",
          "tool_name", "tool", "arguments_json", "{}", "capability_tier", "StableIdempotency",
          "status", "PendingIntent", "created_at", 1.0, "updated_at", 1.0);
      long saved = ish.invoke("persistence.intent.save", req("handle", h, "intent", intent)).path("sequence").asLong();
      long updated = ish.invoke("persistence.intent.update", req("handle", h, "intent_id", "intent-1",
          "status", "Completed", "result_json", "{\"ok\":1}")).path("sequence").asLong();
      assertTrue(saved >= 0 && saved < 1000, "saved " + saved);
      assertTrue(updated > saved && updated < 1000, "updated " + updated);
      assertEquals("Completed",
          ish.invoke("persistence.intent.get", req("handle", h, "intent_id", "intent-1")).path("intent").path("status").asText());
      close(ish, h);
    }
  }

  @Test
  void skillAttachPromptCombinesPromptAndCatalog() {
    try (IshClient ish = IshClient.load(); SkillCatalog skills = new SkillCatalog(ish.ops())) {
      skills.register(SkillsRegisterRequest.builder().name("greeter").description("Says hello")
          .content("Say hello politely.").build());
      IshClient.AgentRequest request = new IshClient.AgentRequest("claude-x", "BASE-PROMPT", "hi")
          .skillCatalogHandle(skills.handle());
      String prompt = MockModelSupport.run(ish, request, turn -> MockModelSupport.finalAnswer("done")).systemPrompt(0);
      assertTrue(prompt.contains("BASE-PROMPT"), prompt);
      assertTrue(prompt.contains("greeter"), prompt);
      assertFalse(prompt.contains("~MUTATED"));
    }
  }
}
