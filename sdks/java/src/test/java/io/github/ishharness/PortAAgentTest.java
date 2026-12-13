package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import com.sun.net.httpserver.HttpServer;
import java.net.InetSocketAddress;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CancellationException;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.Executors;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;
import org.junit.jupiter.api.Test;

/** Ported from the old IshClientTest (agent request validation, host model, host tools and subagents, structured
 * output and artifact barrier retries, cancellation). Rust plans and runs; these assert on what it returns. */
class PortAAgentTest {
  private static final ObjectMapper MAPPER = new ObjectMapper();

  private static ObjectNode objectSchema() {
    return MAPPER.createObjectNode().put("type", "object");
  }

  /** A local OpenAI-compatible chat endpoint; {@code answer} maps the 0-based request index to a message. */
  private static HttpServer chatServer(List<JsonNode> seen, java.util.function.IntFunction<ObjectNode> answer) throws Exception {
    HttpServer server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext("/v1/chat/completions", exchange -> {
      try {
        JsonNode body = MAPPER.readTree(exchange.getRequestBody().readAllBytes());
        int index;
        synchronized (seen) {
          index = seen.size();
          seen.add(body);
        }
        ObjectNode message = answer.apply(index);
        ObjectNode response = MAPPER.createObjectNode();
        response.set("choices", MAPPER.createArrayNode().add(MAPPER.createObjectNode().set("message", message)));
        response.set("usage", MAPPER.createObjectNode().put("prompt_tokens", 1).put("completion_tokens", 1));
        byte[] payload = MAPPER.writeValueAsBytes(response);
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

  private static IshClient.AgentRequest httpRequest(String name, String system, String prompt, HttpServer server) {
    return new IshClient.AgentRequest(name, system, prompt)
        .model(MAPPER.createObjectNode()
            .put("provider", "openai_chat")
            .put("model", name)
            .put("api_key", "test")
            .put("base_url", "http://127.0.0.1:" + server.getAddress().getPort() + "/v1")
            .put("retry_attempts", 0));
  }

  private static ObjectNode assistant(String content) {
    return MAPPER.createObjectNode().put("role", "assistant").put("content", content);
  }

  @Test
  void asyncDelegationFleetRustToolDefinitionsAndHostLaunchScheduling() throws Exception {
    try (IshClient ish = new IshClient()) {
      IshClient ops = ish;
      List<Map<String, Object>> definitions = ops.asyncJobToolDefinitions().tools();
      assertEquals(6, definitions.size());
      List<String> names = definitions.stream().map(tool -> String.valueOf(tool.get("name"))).toList();
      assertTrue(names.contains("launch_subagent"), names.toString());

      AsyncJobsHandle jobs = ops.asyncJobsCreateHandle();
      var prompt = new AtomicReference<String>();
      var callbackFinished = new CountDownLatch(1);
      var launchResult = new AtomicReference<String>();
      // The host registers each Rust fleet tool as a host tool that forwards to Rust (async_jobs.tool_action) and
      // then runs the delegated subagent callback for the job Rust created.
      var request = new IshClient.AgentRequest("fixture", "Delegate then answer.", "Inspect this");
      for (Map<String, Object> definition : definitions) {
        String toolName = String.valueOf(definition.get("name"));
        request.addTool(new IshClient.Tool(toolName).description(String.valueOf(definition.get("description"))).parameters(MAPPER.valueToTree(definition.get("parameters"))).execute(arguments -> {
          AsyncJobsToolActionResponse response = ops.asyncJobsToolAction(AsyncJobsToolActionRequest.builder()
              .handle(jobs.id()).toolName(AsyncJobsToolActionRequestToolName.fromValue(toolName))
              .arguments(MAPPER.convertValue(arguments, new com.fasterxml.jackson.core.type.TypeReference<Map<String, Object>>() {}))
              .subagents(List.of("fleet_worker")).build());
          String text = IshJson.MAPPER.writeValueAsString(response);
          if (toolName.equals("launch_subagent")) {
            launchResult.set(text);
            prompt.set(arguments.path("prompt").asText());
            callbackFinished.countDown();
          }
          return text;
        }));
      }
      var run = MockModelSupport.run(ish, request, turn -> turn == 0
          ? MockModelSupport.toolCall("launch_subagent", Map.of("subagent_name", "fleet_worker", "prompt", "inspect the workspace"))
          : MockModelSupport.finalAnswer("delegation accepted"));
      assertEquals("delegation accepted", run.result().path("content").asText());
      assertTrue(callbackFinished.await(2, TimeUnit.SECONDS));
      assertEquals("inspect the workspace", prompt.get());
      assertNotNull(launchResult.get());
      assertTrue(launchResult.get().contains("fleet_worker"), launchResult.get());
      assertEquals(6, run.toolNames(0).size());
      jobs.close();
    }
  }

  @Test
  void agentRequestUsesRustForMaxUnfoldedCallsValidation() {
    try (IshClient ish = new IshClient()) {
      var request = new IshClient.AgentRequest("invalid limit").maxUnfoldedCalls(-1);
      IshException error = assertThrows(IshException.class, () -> ish.run(request));
      assertEquals("max_unfolded_calls must be a non-negative integer", error.getMessage());
    }
  }

  @Test
  void agentRequestUsesRustForCostRateValidation() {
    try (IshClient ish = new IshClient()) {
      var request = new IshClient.AgentRequest("invalid rate").promptCostPerMillionTokens(-1.0);
      IshException error = assertThrows(IshException.class, () -> ish.run(request));
      assertEquals("CostConfigurationError: agent.prompt_cost_per_million_tokens must be a finite non-negative number",
          error.getMessage());
    }
  }

  @Test
  void agentRequestForwardsNegativeOptionsToRustNormalization() {
    try (IshClient ish = new IshClient()) {
      var request = new IshClient.AgentRequest("negative options")
          .model(MAPPER.createObjectNode().put("provider", "unsupported-provider").put("timeout", -1.0))
          .virtualizeThreshold(-1)
          .contextOffload(MAPPER.createObjectNode().put("max_bytes", -1).put("storage_dir", "artifacts").put("preview_chars", -1))
          .tombstoneThreshold(-1)
          .contextCompaction(true)
          .compactionTurnThreshold(-1)
          .expectedArtifacts(List.of("required.txt"))
          .artifactBarrier(true)
          .maxArtifactRetries(-1);
      JsonNode payload = request.toJson();
      assertEquals(-1.0, payload.path("model").path("timeout").asDouble());
      assertEquals(-1, payload.path("virtualize_threshold").asInt());
      assertEquals(-1, payload.path("context_offload").path("max_bytes").asInt());
      assertEquals(-1, payload.path("context_offload").path("preview_chars").asInt());
      assertEquals(-1, payload.path("tombstone_threshold").asInt());
      assertEquals(-1, payload.path("compaction_turn_threshold").asInt());
      assertEquals(-1, payload.path("max_artifact_retries").asInt());

      IshException error = assertThrows(IshException.class, () -> ish.run(request));
      assertEquals("Unsupported model provider 'unsupported-provider'", error.getMessage());
    }
  }

  @Test
  void hostModelProviderReceivesSharedRequestAndUsesRustToolOrchestration() throws Exception {
    List<JsonNode> requests = new ArrayList<>();
    AtomicInteger modelCalls = new AtomicInteger();
    AtomicInteger toolCalls = new AtomicInteger();
    JsonNode answerSchema = MAPPER.readTree(
        "{\"type\":\"object\",\"properties\":{\"answer\":{\"type\":\"string\"}},\"required\":[\"answer\"]}");
    try (IshClient ish = new IshClient()) {
      var request = new IshClient.AgentRequest("host-fixture", "Use lookup, then report.", "Look up value");
      request
          .model(MAPPER.createObjectNode().put("model", "host-fixture").put("temperature", 0.25))
          .structuredOutputSchema(answerSchema)
          .addTool(new IshClient.Tool("lookup").description("Lookup a value").parameters(MAPPER.readTree("{\"type\":\"object\",\"properties\":{\"key\":{\"type\":\"string\"}},\"required\":[\"key\"]}")).execute(arguments -> {
                assertEquals("value", arguments.path("key").asText());
                toolCalls.incrementAndGet();
                return "found value";
              }))
          .modelProvider(JsonModels.json(modelRequest -> {
            requests.add(modelRequest.deepCopy());
            if (modelCalls.incrementAndGet() == 1)
              return Map.of("content", "", "tool_calls",
                  List.of(Map.of("id", "call-1", "name", "lookup", "arguments", Map.of("key", "value"))),
                  "prompt_tokens", 2, "completion_tokens", 1, "total_tokens", 3, "latency_ms", 0.1,
                  "provider", "host", "model", "fixture");
            return Map.of("content", "{\"answer\":\"host callback completed\"}", "tool_calls", List.of(),
                "prompt_tokens", 3, "completion_tokens", 2, "total_tokens", 5, "latency_ms", 0.1,
                "provider", "host", "model", "fixture");
          }));

      JsonNode result = ish.run(request);
      assertEquals("{\"answer\":\"host callback completed\"}", result.path("content").asText());
      assertEquals(2, modelCalls.get());
      assertEquals(1, toolCalls.get());
      JsonNode first = requests.getFirst();
      assertEquals("Look up value", first.path("messages").get(first.path("messages").size() - 1).path("content").asText());
      assertEquals("lookup", first.path("tools").get(0).path("function").path("name").asText());
      assertEquals(0.25, first.path("options").path("temperature").asDouble());
      assertEquals(answerSchema, first.path("output_schema"));
      assertEquals("key", first.path("tools").get(0).path("function").path("parameters").path("required").get(0).asText());

      List<StreamEvent> events = new ArrayList<>();
      {
        var streamRequest = new IshClient.AgentRequest("host-fixture", "Stream the response.", "Stream from the host model");
        streamRequest.modelProvider(JsonModels.json(modelRequest -> {
          requests.add(modelRequest.deepCopy());
          return Map.of("content", "host stream completed", "tool_calls", List.of(), "prompt_tokens", 1,
              "completion_tokens", 2, "total_tokens", 3, "latency_ms", 0.1, "provider", "host", "model", "fixture");
        }));
        JsonNode streamed = ish.streamTo(streamRequest, events::add);
        assertEquals("host stream completed", streamed.path("content").asText());
        assertTrue(events.stream().anyMatch(event -> event.toString().contains("host stream completed")));
        JsonNode last = requests.getLast();
        assertEquals("Stream from the host model",
            last.path("messages").get(last.path("messages").size() - 1).path("content").asText());
      }
    }
  }

  @Test
  void metricsInterceptorRecordsAnAgentRunThroughItsObserver() {
    try (IshClient ish = new IshClient(); MetricsInterceptor metrics = new MetricsInterceptor(ish)) {
      var request = new IshClient.AgentRequest("metrics-fixture", "Answer.", "Say hello");
      assertFalse(metrics.handle().isEmpty());
      assertEquals(0L, metrics.errorsCount());
      // observer() is Rust's metrics.observer descriptor, the LifecycleObserver the agent request takes as is.
      LifecycleObserver observer = metrics.observer();
      assertEquals(LifecycleObserverKind.METRICS, observer.kind());
      request.lifecycleObservers(List.of(observer));
      MockModelSupport.run(ish, request, turn -> MockModelSupport.finalAnswer("hello"));
      MetricsSnapshotResponse snapshot = metrics.snapshot();
      assertTrue(snapshot.calls().size() > 0, "Rust fed the observer: " + snapshot);
      metrics.recordError();
      assertEquals(1L, metrics.errorsCount());
      metrics.close();
      assertThrows(IshException.class, metrics::snapshot);
    }
  }

  @Test
  void asyncHostModelProviderAnswersTheRun() {
    try (IshClient ish = new IshClient()) {
      var request = new IshClient.AgentRequest("async-host-fixture", "Answer.", "Say hello");
      AtomicInteger calls = new AtomicInteger();
      request.modelProvider(JsonModels.json(modelRequest -> java.util.concurrent.CompletableFuture.supplyAsync(() -> {
        calls.incrementAndGet();
        return Map.of("content", "async hello", "tool_calls", List.of(), "prompt_tokens", 1, "completion_tokens", 1,
            "total_tokens", 2, "latency_ms", 0.1, "provider", "host", "model", "fixture");
      })));
      // An asynchronous provider is awaited by the asynchronous form; a blocking run refuses its pending stage.
      assertEquals("async hello", ish.runAsync(request).join().path("content").asText());
      assertEquals(1, calls.get());
    }
    try (IshClient ish = new IshClient()) {
      var request = new IshClient.AgentRequest("async-host-failure", "Answer.", "Say hello");
      request.modelProvider(JsonModels.json(modelRequest -> java.util.concurrent.CompletableFuture.failedFuture(new IllegalStateException("provider offline"))));
      IshException failed = assertThrows(IshException.class, () -> ish.run(request));
      assertTrue(String.valueOf(failed.getMessage()).contains("provider offline") || String.valueOf(failed.getCause()).contains("provider offline"), String.valueOf(failed));
    }
  }

  @Test
  void duplicateToolRegistrationIsRefusedAndRustPlanningRejectsDuplicateToolDefinitions() {
    try (IshClient ish = new IshClient()) {
      // The adapter keeps no duplicate check: registering twice is accepted and Rust rejects the planned request.
      var request = new IshClient.AgentRequest("duplicate-tool-test", "system", "prompt");
      IshClient.ToolHandler handler = arguments -> "ok";
      request.addTool(new IshClient.Tool("lookup").description("Lookup").parameters(objectSchema()).execute(handler));
      request.addTool(new IshClient.Tool("lookup").description("Lookup again").parameters(objectSchema()).execute(handler));
      request.modelProvider(JsonModels.json(model -> {
        throw new AssertionError("model must not run when Rust planning rejects the request");
      }));
      IshException planned = assertThrows(IshException.class, () -> ish.run(request));
      assertTrue(planned.getMessage().contains("Duplicate tool name: lookup"), planned.getMessage());

      // Rust itself rejects duplicate tool definitions in a raw agent.run request, before the model is called.
      JsonNode tool = IshJson.MAPPER.valueToTree(Map.of("name", "lookup", "description", "Lookup", "parameters", Map.of("type", "object")));
      var raw = new IshClient.AgentRequest("m", "system", "prompt").agentName("duplicate-tool-test").addTools(IshClient.Tool.fromDescriptors(IshJson.MAPPER.createArrayNode().add(tool).add(tool)))
          .modelProvider(JsonModels.json(model -> {
            throw new AssertionError("model must not run when Rust planning rejects the request");
          }));
      IshException error = assertThrows(IshException.class, () -> ish.run(raw));
      assertTrue(error.getMessage().contains("Duplicate tool name: lookup"), error.getMessage());
    }
  }

  @Test
  void hostSubagentRoutesThroughRustPlannedTaskAndReplacesUserTaskTool() {
    try (IshClient ish = new IshClient()) {
      var received = new AtomicReference<JsonNode>();
      var userTaskCalls = new AtomicInteger();
      var request = new IshClient.AgentRequest("host-subagent-test", "system", "prompt")
          .addTool(new IshClient.Tool("task").description("user task").parameters(objectSchema()).execute(arguments -> {
            userTaskCalls.incrementAndGet();
            return "user task";
          }))
          .addSubagents(List.of(new IshClient.HostSubagent("reviewer", "", (String task, String context, IshClient.CancellationToken token) -> {
            received.set(MAPPER.createObjectNode().put("subagent_name", "reviewer").put("prompt", task).set("delegation", AgentDelegation.delegationFromContext()));
            return "reviewed";
          })));
      var run = MockModelSupport.run(ish, request, turn -> turn == 0
          ? MockModelSupport.toolCall("task", Map.of("subagent_type", "reviewer", "description", "check this"))
          : MockModelSupport.finalAnswer("final"));
      assertEquals("final", run.result().path("content").asText());
      assertEquals(0, userTaskCalls.get());
      assertEquals("reviewer", received.get().path("subagent_name").asText());
      assertEquals("check this", received.get().path("prompt").asText());
      assertTrue(received.get().path("delegation").path("depth").asInt() >= 1);
      assertTrue(run.systemPrompt(0).contains("reviewer"));
      assertTrue(run.request(1).toString().contains("reviewed"));
    }
  }

  @Test
  void standaloneAgentRequestPlanOperationPlansHostSubagentTask() {
    try (IshClient ish = new IshClient()) {
      AgentRequestPlanResponse planned = ish.agentRequestPlan(AgentRequestPlanRequest.builder()
          .agentName("planner-check").instructions("Base instructions.")
          .hostSubagents(List.of(Map.of("name", "reviewer", "description", "Reviews text"))).build());
      assertTrue(planned.systemPrompt().contains("- `reviewer`: Reviews text"), planned.systemPrompt());
      assertEquals(1, planned.tools().size());
      assertEquals("task", planned.tools().get(0).get("name"));
      assertEquals(List.of("reviewer"), planned.hostSubagentNames());
    }
  }

  @Test
  void unknownHostSubagentNameIsAnsweredByRustWithoutCallingTheHost() {
    try (IshClient ish = new IshClient()) {
      var hostCalls = new AtomicInteger();
      var request = new IshClient.AgentRequest("unknown-subagent-test", "system", "prompt")
          .addSubagents(List.of(new IshClient.HostSubagent("reviewer", "", (String task, String context, IshClient.CancellationToken token) -> {
            hostCalls.incrementAndGet();
            return "no";
          })));
      var run = MockModelSupport.run(ish, request, turn -> turn == 0
          ? MockModelSupport.toolCall("task", Map.of("subagent_name", "ghost", "prompt", "x"))
          : MockModelSupport.finalAnswer("recovered"));
      assertEquals("recovered", run.result().path("content").asText());
      assertEquals(0, hostCalls.get());
      assertTrue(run.request(1).toString().contains("Unknown subagent 'ghost'. Available: reviewer"));
    }
  }

  @Test
  void toolWithoutHostCallbackFailsBeforeTheFirstModelCall() {
    try (IshClient ish = new IshClient()) {
      var request = new IshClient.AgentRequest("unregistered-tool-test", "system", "prompt")
          .addTool(new IshClient.Tool("orphan").parameters(objectSchema()));
      request.modelProvider(JsonModels.json(modelRequest -> {
        throw new AssertionError("model must not run");
      }));
      IshException error = assertThrows(IshException.class, () -> ish.run(request));
      assertTrue(error.getMessage().contains("no callback registered for tool 'orphan'"), error.getMessage());
    }
  }

  @Test
  void emptySkillMetadataValidationIsDeferredToRustPlanning() {
    try (IshClient ish = new IshClient()) {
      var request = new IshClient.AgentRequest("empty-skill-test", "system", "prompt")
          .addTool(new IshClient.Tool("lookup").description("Lookup").parameters(objectSchema()).execute(arguments -> "ok").requiresSkill(""));
      JsonNode planned = request.toJson();
      assertTrue(planned.path("tools").get(0).path("requires_skill").isTextual());
      assertEquals("", planned.path("tools").get(0).path("requires_skill").asText());
    }
  }

  @Test
  void knownSecretsBuilderDoesNotApplyJavaOnlyNullElementPolicy() {
    try (IshClient ish = new IshClient()) {
      var secrets = new ArrayList<String>();
      secrets.add("secret");
      secrets.add(null);
      JsonNode request = new IshClient.AgentRequest("null-secret-test", "system", "prompt").knownSecrets(secrets).toJson();
      assertEquals("secret", request.path("known_secrets").get(0).asText());
      assertTrue(request.path("known_secrets").get(1).isNull());
    }
  }

  @Test
  void hostToolReceivesRunCancellationToken() throws Exception {
    List<JsonNode> seen = new CopyOnWriteArrayList<>();
    HttpServer server = chatServer(seen, index -> {
      ObjectNode call = MAPPER.createObjectNode().put("id", "pending-tool").put("type", "function");
      call.set("function", MAPPER.createObjectNode().put("name", "wait").put("arguments", "{}"));
      ObjectNode message = MAPPER.createObjectNode().put("role", "assistant").putNull("content");
      message.set("tool_calls", MAPPER.createArrayNode().add(call));
      return message;
    });
    var callbackStarted = new CountDownLatch(1);
    var callbackObservedCancellation = new AtomicBoolean();
    try (IshClient ish = new IshClient(); var cancellation = ish.newCancellationToken()) {
      var request = httpRequest("tool-cancel-test", "Use the wait tool", "Wait.", server)
          .addTool(new IshClient.Tool("wait").description("Wait for cancellation").parameters(objectSchema()).executeAsync((arguments, token) -> CompletableFuture.supplyAsync(() -> {
            callbackStarted.countDown();
            while (!token.isCancelled()) Thread.onSpinWait();
            callbackObservedCancellation.set(true);
            throw new CancellationException("host tool cancelled");
          })));
      var executor = Executors.newSingleThreadExecutor();
      try {
        var run = executor.submit(() -> ish.runAsync(request, cancellation).join());
        assertTrue(callbackStarted.await(5, TimeUnit.SECONDS));
        cancellation.cancel();
        assertThrows(ExecutionException.class, () -> run.get(5, TimeUnit.SECONDS));
        assertTrue(callbackObservedCancellation.get());
      } finally {
        executor.shutdownNow();
      }
    } finally {
      server.stop(0);
    }
  }

  @Test
  void agentStructuredOutputRepairUsesRustRetryBound() throws Exception {
    List<JsonNode> modelRequests = new CopyOnWriteArrayList<>();
    HttpServer server = chatServer(modelRequests, index -> assistant(index == 0 ? "{\"answer\":42}" : "{\"answer\":\"ok\"}"));
    try (IshClient ish = new IshClient()) {
      JsonNode schema = MAPPER.readTree(
          "{\"type\":\"object\",\"required\":[\"answer\"],\"properties\":{\"answer\":{\"type\":\"string\"}}}");
      var request = httpRequest("structured-repair-test", "Return JSON", "Return an answer.", server)
          .maxTurns(3).structuredOutputSchema(schema).structuredOutputRetries(1);
      JsonNode result = ish.run(request);
      assertEquals("{\"answer\":\"ok\"}", result.path("content").asText());
      assertEquals(2, modelRequests.size());
      assertTrue(modelRequests.get(1).path("messages").get(3).path("content").asText().contains("Validation errors"),
          modelRequests.get(1).toPrettyString());
    } finally {
      server.stop(0);
    }
  }

  @Test
  void agentArtifactBarrierRetriesMissingArtifactThroughRust() throws Exception {
    List<JsonNode> modelRequests = new CopyOnWriteArrayList<>();
    HttpServer server = chatServer(modelRequests, index -> assistant("Done."));
    String requiredArtifact = Path.of(System.getProperty("java.io.tmpdir"), "ish-missing-artifact-" + java.util.UUID.randomUUID()).toString();
    try (IshClient ish = new IshClient()) {
      var request = httpRequest("artifact-barrier-test", "Create the required artifact.", "Create it.", server)
          .maxTurns(3).artifactBarrier(true).expectedArtifacts(List.of(requiredArtifact)).maxArtifactRetries(1);
      JsonNode result = ish.run(request);
      assertEquals(2, modelRequests.size());
      assertTrue(modelRequests.get(1).path("messages").get(3).path("content").asText().contains("System Checklist Barrier"),
          modelRequests.get(1).toPrettyString());
      assertEquals("incomplete", result.path("verification").path("status").asText());
      assertEquals(requiredArtifact, result.path("verification").path("missing_artifacts").get(0).asText());
    } finally {
      server.stop(0);
    }
  }
}
