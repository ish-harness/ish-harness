package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import com.sun.net.httpserver.HttpServer;
import java.net.InetSocketAddress;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.List;
import java.util.Map;
import java.util.concurrent.atomic.AtomicInteger;
import org.junit.jupiter.api.Test;

/** Ported from IshClientTest: runner checkpoints are written, reconciled and resumed by Rust. */
class PortCCheckpointTest {
  private static final ObjectMapper MAPPER = new ObjectMapper();

  private static HttpServer server(AtomicInteger calls, boolean failFirst, String content) throws Exception {
    var server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext("/", exchange -> {
      try {
        exchange.getRequestBody().readAllBytes();
        int call = calls.incrementAndGet();
        var body = MAPPER.createObjectNode();
        if (failFirst && call == 1) {
          body.set("error", MAPPER.createObjectNode().put("message", "fixture outage; no model result was received"));
        } else {
          var choice = MAPPER.createObjectNode();
          choice.set("message", MAPPER.createObjectNode().put("role", "assistant").put("content", content));
          body.set("choices", MAPPER.createArrayNode().add(choice));
          body.set("usage", MAPPER.createObjectNode().put("prompt_tokens", 1).put("completion_tokens", 1));
        }
        byte[] payload = MAPPER.writeValueAsBytes(body);
        exchange.getResponseHeaders().set("Content-Type", "application/json");
        exchange.sendResponseHeaders(failFirst && call == 1 ? 503 : 200, payload.length);
        exchange.getResponseBody().write(payload);
      } finally {
        exchange.close();
      }
    });
    server.start();
    return server;
  }

  private static Map<String, Object> checkpoint(IshClient ish, String handle, String runId) {
    return ish.runnerCheckpointGet(RunnerCheckpointGetRequest.builder().handle(handle).runId(runId).build()).checkpoint();
  }

  private static void deleteDatabase(Path directory, Path database) throws Exception {
    for (var suffix : List.of("", "-wal", "-shm")) Files.deleteIfExists(Path.of(database + suffix));
    Files.deleteIfExists(directory);
  }

  private static void reconcileAndResume(String namePrefix) throws Exception {
    var directory = Files.createTempDirectory("ish-java-runner-reconcile-");
    var database = directory.resolve("runner.db");
    var modelCalls = new AtomicInteger();
    var server = server(modelCalls, true, "recovered result");
    try (var ish = new IshClient();
        var persistence = new PersistenceStore(ish, PersistenceCreateRequest.builder().path(database.toString()).build())) {
      var baseUrl = "http://127.0.0.1:" + server.getAddress().getPort() + "/v1";
      java.util.function.Supplier<IshClient.AgentRequest> request = () ->
          new IshClient.AgentRequest("reconcile-model", "Be concise.", "Recover after provider failure.")
              .model(MAPPER.createObjectNode().put("provider", "openai_chat").put("model", "reconcile-model")
                  .put("api_key", "test").put("base_url", baseUrl).put("retry_attempts", 0))
              .persistenceHandle(persistence.handle()).checkpointRunId("java-reconcile-run").executionFingerprint("reconcile-model-v1");
      assertThrows(IshException.class, () -> ish.run(request.get()));
      var uncertain = checkpoint(ish, persistence.handle(), "java-reconcile-run");
      assertEquals("model_in_flight", uncertain.get("status"), namePrefix);
      long sequence = ((Number) uncertain.get("sequence")).longValue() + 1;
      ObjectNode state = (ObjectNode) MAPPER.readTree((String) uncertain.get("state_json"));
      state.put("sequence", sequence);
      var reconciled = ish.runnerCheckpointReconcile(RunnerCheckpointReconcileRequest.builder().handle(persistence.handle())
          .runId("java-reconcile-run").expectedRevision(((Number) uncertain.get("revision")).longValue()).sequence(sequence)
          .state(MAPPER.convertValue(state, new com.fasterxml.jackson.core.type.TypeReference<Map<String, Object>>() {})).build());
      assertEquals("ready", reconciled.checkpoint().get("status"));
      var resumed = ish.run(request.get().resumeCheckpoint(true));
      assertEquals("recovered result", resumed.path("content").asText());
      assertEquals(2, modelCalls.get());
      assertEquals("completed", checkpoint(ish, persistence.handle(), "java-reconcile-run").get("status"));
    } finally {
      server.stop(0);
      deleteDatabase(directory, database);
    }
  }

  @Test
  void runnerCheckpointStoreUsesRustPersistenceDefaultsWhenPathIsOmitted() {
    try (var ish = new IshClient(); var persistence = new PersistenceStore(ish)) {
      assertFalse(persistence.handle().isBlank());
      // The handle is a working Rust persistence handle: an unknown run has no checkpoint but the call is accepted or refused by Rust, not Java.
      try {
        var unknown = checkpoint(ish, persistence.handle(), "no-such-run");
        assertTrue(unknown == null || unknown.isEmpty() || unknown.get("status") == null, String.valueOf(unknown));
      } catch (IshException refused) {
        assertFalse(refused.getMessage().isBlank());
      }
    }
  }

  @Test
  void agentResumesCompletedRunnerCheckpointWithoutAnotherModelRequest() throws Exception {
    var directory = Files.createTempDirectory("ish-java-runner-checkpoint-");
    var database = directory.resolve("runner.db");
    var modelCalls = new AtomicInteger();
    var server = server(modelCalls, false, "checkpoint result");
    try (var ish = new IshClient();
        var persistence = new PersistenceStore(ish, PersistenceCreateRequest.builder().path(database.toString()).build())) {
      var baseUrl = "http://127.0.0.1:" + server.getAddress().getPort() + "/v1";
      java.util.function.Supplier<IshClient.AgentRequest> request = () ->
          new IshClient.AgentRequest("checkpoint-model", "Be concise", "Resume this result.")
              .model(MAPPER.createObjectNode().put("provider", "openai_chat").put("model", "checkpoint-model")
                  .put("api_key", "test").put("base_url", baseUrl))
              .persistenceHandle(persistence.handle()).checkpointRunId("java-checkpoint-run").executionFingerprint("checkpoint-model-v1");
      var first = ish.run(request.get());
      var resumed = ish.run(request.get().resumeCheckpoint(true));
      assertEquals("checkpoint result", first.path("content").asText());
      assertEquals(first.path("content").asText(), resumed.path("content").asText());
      assertEquals(1, modelCalls.get());
      assertEquals("completed", checkpoint(ish, persistence.handle(), "java-checkpoint-run").get("status"));
    } finally {
      server.stop(0);
      deleteDatabase(directory, database);
    }
  }

  @Test
  void agentResumesReconciledModelInFlightCheckpoint() throws Exception {
    reconcileAndResume("agent");
  }

  @Test
  void runnerCheckpointStoreReconcilesAndResumesModelInFlightRun() throws Exception {
    reconcileAndResume("runner");
  }
}
