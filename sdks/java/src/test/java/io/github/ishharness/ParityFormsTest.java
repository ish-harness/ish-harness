package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.math.BigInteger;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.Optional;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CompletionStage;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;
import org.junit.jupiter.api.Test;

/** The parity forms: the same call set on Agent and client (pull, asynchronous pull, callbacks, SSE, policy), the add*
 * registration on both, and an asynchronous form for every host handler kind (subagent, persistence, draft model, storage
 * connector, step store, durable steps, handler tables, *WithEngine, event-bus poll, HTTP adapter). */
class ParityFormsTest {
  private static JsonNode parameters() {
    ObjectNode schema = IshJson.MAPPER.createObjectNode().put("type", "object");
    schema.putObject("properties").putObject("value").put("type", "string");
    return schema;
  }

  private static <T> CompletableFuture<T> later(T value) {
    return CompletableFuture.supplyAsync(() -> value, CompletableFuture.delayedExecutor(10, TimeUnit.MILLISECONDS));
  }

  private static IshClient.Tool echo(String name) {
    return new IshClient.Tool(name).description("Echo").parameters(parameters()).execute(arguments -> name + ":ok");
  }

  private static IshClient.AgentRequest scripted(List<JsonNode> seen, Object... responses) {
    AtomicInteger calls = new AtomicInteger();
    return new IshClient.AgentRequest("go").modelProvider(JsonModels.json(request -> {
      seen.add(request);
      int call = calls.getAndIncrement();
      return call < responses.length ? responses[call] : MockModelSupport.finalAnswer("done");
    }));
  }

  private static IshClient.AgentRequest echoRun() {
    return scripted(new ArrayList<>(), MockModelSupport.toolCall("echo", Map.of("value", "x"))).addTool(echo("echo"));
  }

  @Test
  void agentAndClientPullStreamsAsynchronouslyWithTheSameEvents() throws Exception {
    try (IshClient ish = new IshClient()) {
      List<String> blocking = new ArrayList<>();
      try (var stream = ish.stream(echoRun())) {
        stream.forEach(event -> blocking.add(event.eventType()));
      }
      for (AsyncAgentStream stream : List.of(ish.streamAsync(echoRun()), new Agent(ish, echoRun()).streamAsync())) {
        List<String> pulled = new ArrayList<>();
        for (Optional<StreamEvent> event = stream.next().get(); event.isPresent(); event = stream.next().get())
          pulled.add(event.get().eventType());
        assertEquals(blocking, pulled);
        assertEquals("done", stream.result().get().path("content").asText());
        assertTrue(stream.next().get().isEmpty(), "an ended stream stays ended");
      }
      try (AsyncSseStream frames = new Agent(ish, echoRun()).streamSseAsync()) {
        Optional<String> first = frames.next().get();
        assertTrue(first.orElseThrow().startsWith("event: tool_start\n"));
      }
      List<String> clientFrames = new ArrayList<>();
      assertEquals("done", ish.streamSseToAsync(echoRun(), clientFrames::add).get().path("content").asText());
      assertEquals(blocking.size(), clientFrames.size());
      try (SseStream frames = ish.streamSse(echoRun())) {
        assertEquals(blocking.size(), (int) java.util.stream.StreamSupport.stream(frames.spliterator(), false).count());
      }
    }
  }

  @Test
  void anAsyncPullStreamCanBeClosedEarly() throws Exception {
    try (IshClient ish = new IshClient()) {
      AsyncAgentStream stream = ish.streamAsync(echoRun());
      assertTrue(stream.next().get().isPresent());
      stream.close();
      // the run has ended: its result completes at once, and the early stop is not an error
      stream.result().get(30, java.util.concurrent.TimeUnit.SECONDS);
    }
  }

  @Test
  void oneLambdaShapeServesSyncAndAsyncPoliciesOnTheAgent() throws Exception {
    try (IshClient ish = new IshClient()) {
      Agent agent = new Agent(ish, echoRun().sanitizeLiteralArguments(true));
      AtomicInteger asked = new AtomicInteger();
      assertEquals("done", agent.runWithPolicy(request -> asked.incrementAndGet() > 0).path("content").asText());
      assertEquals("done", agent.runWithPolicyAsync(request -> later(true)).get().path("content").asText());
      assertEquals("done", agent.runWithPolicy("again", request -> Map.of("allowed", true)).path("content").asText());
      assertTrue(asked.get() > 0);
      var refused = assertThrows(AsyncHandlerInSyncCallException.class,
          () -> new Agent(ish, echoRun().sanitizeLiteralArguments(true)).runWithPolicy(request -> later(true)));
      assertEquals("async_handler_in_sync_call", refused.code());
    }
  }

  @Test
  void agentRegistersToolsWorkflowsAndSubagentsLikeTheRequest() {
    try (IshClient ish = new IshClient()) {
      List<JsonNode> seen = new CopyOnWriteArrayList<>();
      var helper = new IshClient.SubagentDefinition("helper").instructions("Help.").description("Helps");
      new Agent(ish, scripted(seen)).addTools(List.of(echo("echo"), echo("lookup"))).addWorkflow(echo("publish"))
          .addSubagents(List.of(helper)).run();
      List<String> names = new ArrayList<>();
      seen.get(0).path("tools").forEach(tool -> names.add(tool.path("function").path("name").asText(tool.path("name").asText())));
      names.sort(null);
      assertEquals(List.of("echo", "lookup", "publish", "task"), names);
    }
  }

  @Test
  void hostSubagentAndDraftModelHaveAsyncForms() throws Exception {
    try (IshClient ish = new IshClient()) {
      ObjectNode delegate = IshJson.MAPPER.createObjectNode();
      ObjectNode call = delegate.putArray("tool_calls").addObject().put("id", "call_1").put("name", "task");
      call.putObject("arguments").put("subagent_name", "helper").put("prompt", "go");
      var helper = new IshClient.HostSubagent("helper", "Helps", (String task, String context, IshClient.CancellationToken token) -> later("ok"));
      assertEquals("done", ish.runAsync(scripted(new ArrayList<>(), delegate).addSubagent(helper)).get().path("content").asText());
      assertThrows(AsyncHandlerInSyncCallException.class, () -> ish.run(scripted(new ArrayList<>(), delegate).addSubagent(
          new IshClient.HostSubagent("helper", "Helps", (String task, String context, IshClient.CancellationToken token) -> later("ok")))));

      var readOnly = new IshClient.Tool("echo").description("Echo").parameters(parameters()).execute(arguments -> "echo:ok")
          .readOnly(true);
      AtomicInteger drafts = new AtomicInteger();
      var request = scripted(new ArrayList<>(), MockModelSupport.toolCall("echo", Map.of("value", "x"))).addTool(readOnly)
          .draftModelProvider(JsonModels.json(draft -> {
            drafts.incrementAndGet();
            return MockModelSupport.finalAnswer("draft");
          }));
      assertEquals(true, request.toJson().path("speculative_draft_model").path("host").asBoolean());
      assertEquals("done", ish.run(request).path("content").asText());
      assertTrue(drafts.get() > 0, "Rust asked the host draft model");
      AtomicInteger asyncDrafts = new AtomicInteger();
      var asyncRequest = scripted(new ArrayList<>(), MockModelSupport.toolCall("echo", Map.of("value", "x"))).addTool(readOnly)
          .draftModelProvider(JsonModels.json(draft -> {
            asyncDrafts.incrementAndGet();
            return later(MockModelSupport.finalAnswer("draft"));
          }));
      assertEquals("done", ish.runAsync(asyncRequest).get().path("content").asText());
      assertTrue(asyncDrafts.get() > 0);
    }
  }

  @Test
  void hostPersistenceHasAnAsyncForm() throws Exception {
    try (IshClient ish = new IshClient()) {
      List<String> hooks = new CopyOnWriteArrayList<>();
      var persistence = new IshClient.HostPersistence(
          IshClient.PersistenceHook.async(request -> {
            hooks.add("start_trace");
            return later(null);
          }), null, null,
          IshClient.PersistenceHook.async(request -> {
            hooks.add("end_trace");
            return later(null);
          }), null);
      var request = echoRun().hostPersistence(persistence);
      assertEquals(List.of("end_trace", "start_trace"),
          IshJson.MAPPER.convertValue(request.toJson().path("host_persistence").path("hooks"), List.class));
      assertEquals("done", ish.runAsync(request).get().path("content").asText());
      assertEquals(List.of("start_trace", "end_trace"), hooks);
    }
  }

  /** An asynchronous in-memory connector (scan mode). */
  private static final class AsyncMemoryConnector implements AsyncStorageConnector {
    final Map<String, JsonNode> rows = new ConcurrentHashMap<>();
    final AtomicInteger calls = new AtomicInteger();

    private <T> CompletionStage<T> done(T value) {
      calls.incrementAndGet();
      return CompletableFuture.completedFuture(value);
    }

    public CompletionStage<JsonNode> getAsync(String collection, String key) { return done(rows.get(collection + "/" + key)); }
    public CompletionStage<Void> putAsync(String collection, String key, JsonNode record) { rows.put(collection + "/" + key, record); return done(null); }
    public CompletionStage<Boolean> putIfAsync(String collection, String key, JsonNode record, BigInteger expectedRevision) {
      String id = collection + "/" + key;
      JsonNode current = rows.get(id);
      boolean matches = expectedRevision == null ? current == null : current != null && current.path("revision").bigIntegerValue().equals(expectedRevision);
      if (matches) rows.put(id, record);
      return done(matches);
    }
    public CompletionStage<List<JsonNode>> scanAsync(String collection) {
      List<JsonNode> out = new ArrayList<>();
      rows.forEach((id, row) -> { if (id.startsWith(collection + "/")) out.add(row); });
      return done(out);
    }
    public CompletionStage<Boolean> deleteAsync(String collection, String key) { return done(rows.remove(collection + "/" + key) != null); }
  }

  @Test
  void storageConnectorsAndStepStoresHaveAsyncForms() throws Exception {
    var connector = new AsyncMemoryConnector();
    try (IshClient ish = new IshClient(); PersistenceStore store = ish.openStorageConnector(connector)) {
      store.startTrace(PersistenceTraceStartRequest.builder().traceId("async-connector").build());
      assertEquals(1, store.listTraces(PersistenceTraceListRequest.builder().limit(10L).build()).size());
      assertTrue(connector.calls.get() > 0);
    }
    Map<String, JsonNode> rows = new ConcurrentHashMap<>();
    AsyncWorkflowStepStore steps = new AsyncWorkflowStepStore() {
      String key(JsonNode request) { return request.path("step_name").asText() + "/" + request.path("step_key").asText(); }
      public CompletionStage<JsonNode> getStepResultAsync(JsonNode request) { return later(rows.get(key(request))); }
      public CompletionStage<Boolean> claimWorkflowStepAsync(JsonNode request) {
        ObjectNode row = IshJson.MAPPER.createObjectNode().put("snapshot_id", request.path("snapshot_id").asText()).put("status", "running");
        row.set("input", request.path("input_payload"));
        return later(rows.putIfAbsent(key(request), row) == null);
      }
      public CompletionStage<Void> saveStepResultAsync(JsonNode request) {
        ObjectNode row = IshJson.MAPPER.createObjectNode().put("snapshot_id", request.path("snapshot_id").asText())
            .put("status", request.path("status").asText());
        row.set("input", request.path("input_payload"));
        row.set("output", request.path("output_payload"));
        rows.put(key(request), row);
        return later(null);
      }
    };
    AtomicInteger executions = new AtomicInteger();
    try (IshClient ish = new IshClient(); PersistenceStore store = ish.openWorkflowStepStore(steps)) {
      var request = WorkflowCallbackStepRunRequest.builder().handle(store.handle()).workflowId("async-steps").stepName("work").stepKey("k")
          .input(Map.of("value", 1)).build();
      // An asynchronous step body (a JsonHandler answering with a stage), run blocking and asynchronously; the replay is stored.
      var first = ish.workflowCallbackStepRunHandlerAsync(request, (Callbacks.AsyncJsonHandler) input -> {
        executions.incrementAndGet();
        return later(Map.of("answer", 42));
      }).get();
      var replay = ish.workflowCallbackStepRunHandler(request, (Callbacks.JsonHandler) input -> Map.of("answer", -1));
      assertEquals(Map.of("answer", 42), first.output());
      assertEquals(first.output(), replay.output());
      assertEquals(1, executions.get());
    }
  }

  @Test
  void durableStepsAcceptAsyncBodiesAndTheRunHasAnAsyncForm() throws Exception {
    try (var ish = new IshClient(); var wf = new DurableWorkflow(ish, "java-async-steps")) {
      wf.entry("a").addStepAsync("a", input -> later(Map.of("a", 1)), null).addStepAsync("b", input -> later(Map.of("b", 2)), null)
          .addStep("c", input -> Map.of("c", 3), null).addJoinStepAsync("j", input -> later(Map.of("j", 4)), null)
          .addParallel("a", "b", "c").addEdge("b", "j").addEdge("c", "j").addEdge("j", "END");
      var out = wf.runAsync(Map.of("start", true)).get();
      assertEquals(WorkflowGraphRunResponseStatus.COMPLETED, out.status());
      assertEquals(4L, out.executedSteps());
    }
  }

  @Test
  void handlerTableCallsWithEngineAndEventPollHaveAsyncForms() throws Exception {
    try (IshClient ish = new IshClient();
        var policy = new DataPlanePolicy(ish, DataPolicyCreateRequest.builder().build())) {
      var check = DataPolicyEngineCheckRequest.builder().agentName("worker").sourceTool("fetch").targetTool("summarize").payload("hello").build();
      List<Map<String, Object>> seen = new CopyOnWriteArrayList<>();
      HostHandler engine = args -> {
        seen.add(args);
        return Map.of("allowed", true);
      };
      assertEquals(policy.checkWithEngine(check, engine), policy.checkWithEngineAsync(check, engine).get());
      assertEquals(2, seen.size());

      IshClient ops = ish;
      String bus = ops.eventsCreate().handle();
      try (EventBus events = EventBus.fromHandle(ops, bus)) {
        String subscription = events.subscribe();
        var polled = events.pollAsync(EventsPollRequest.builder().subscription(subscription).waitMs(5_000L).build());
        events.publish(EventsPublishRequest.builder().topic("t").payload(Map.of("n", 1)).build());
        assertEquals(1, polled.get(10, TimeUnit.SECONDS).messages().size());
        var cancelled = new Cancellation();
        var waiting = events.pollAsync(EventsPollRequest.builder().subscription(subscription).waitMs(10_000L).build(), cancelled);
        cancelled.cancel();
        var failure = assertThrows(java.util.concurrent.ExecutionException.class, () -> waiting.get(10, TimeUnit.SECONDS));
        assertInstanceOf(IshException.class, failure.getCause());
      }
    }
  }

  @Test
  void httpAdapterCallbacksMayAnswerWithAStage() throws Exception {
    try (IshClient ish = new IshClient()) {
      HttpAgentAdapter adapter = new HttpAgentAdapter((prompt, token) -> later(Map.of("content", "async:" + prompt)), null, null, null, null, null, null, null, null, null, null, null);
      var server = new AgentHttpServer(ish, adapter, HttpServerOptions.builder().port(0L).build());
      try {
        var address = server.start();
        var client = java.net.http.HttpClient.newHttpClient();
        var response = client.send(java.net.http.HttpRequest.newBuilder(java.net.URI.create("http://127.0.0.1:" + address.port() + "/run"))
            .header("content-type", "application/json").POST(java.net.http.HttpRequest.BodyPublishers.ofString("{\"prompt\":\"hi\"}")).build(),
            java.net.http.HttpResponse.BodyHandlers.ofString());
        assertEquals(200, response.statusCode(), response.body());
        assertTrue(response.body().contains("async:hi"), response.body());
      } finally {
        server.stop();
      }
    }
  }

  @Test
  void protocolHostClassesHaveCancellableBlockingAndAsyncForms() throws Exception {
    try (IshClient ish = new IshClient(); A2ARouter router = new A2ARouter(ish)) {
      router.registerEndpointAsync("worker", message -> later(Map.of("accepted", true)));
      var async = router.requestAsync("a", "worker", "ping", Map.of(), new Cancellation()).get();
      assertEquals(async.status(), router.requestAsync("a", "worker", "ping", Map.of()).get().status());
      var refused = assertThrows(IshException.class, () -> router.request("a", "worker", "ping", Map.of(), new Cancellation()));
      assertEquals("async_handler_in_sync_call", refused.code());
      var created = router.createMessage("a", "worker", "ping", null, null);
      @SuppressWarnings("unchecked")
      Map<String, Object> message = created;
      assertEquals(async.status(), router.sendAsync(message, null).get().status());
    }
    try (IshClient ish = new IshClient()) {
      McpServer server = new McpServer(ish);
      server.addToolAsync(Map.of("name", "later"), args -> later("async-result"));
      Map<String, Object> call = Map.of("jsonrpc", "2.0", "id", 1, "method", "tools/call", "params", Map.of("name", "later", "arguments", Map.of()));
      assertTrue(IshJson.text(server.handleRequestAsync(call, new Cancellation()).get()).contains("async-result"));
      assertTrue(IshJson.text(server.handleRequest(call, new Cancellation())).contains("use the asynchronous form of the call"));
      var out = new java.io.StringWriter();
      String line = IshJson.text(call) + "\n";
      assertEquals(1L, server.serveStdioAsync(new java.io.StringReader(line), out).get());
      assertTrue(out.toString().contains("async-result"), out.toString());
      var bytes = new java.io.ByteArrayOutputStream();
      assertEquals(1L, server.serveStdioAsync(new java.io.ByteArrayInputStream(line.getBytes(java.nio.charset.StandardCharsets.UTF_8)), bytes,
          new Cancellation()).get());
      assertTrue(bytes.toString(java.nio.charset.StandardCharsets.UTF_8).contains("async-result"));
    }
    try (IshClient ish = new IshClient();
        ACPServer acp = acpServerAsync(ish, (prompt, session) -> later("async:" + prompt))) {
      Map<String, Object> created = acp.handleRPCAsync("{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"session/create\"}", new Cancellation()).get();
      @SuppressWarnings("unchecked")
      String sessionId = (String) ((Map<String, Object>) created.get("result")).get("sessionId");
      String prompt = IshJson.text(Map.of("jsonrpc", "2.0", "id", 5, "method", "session/prompt", "params", Map.of("sessionId", sessionId, "prompt", "go")));
      assertTrue(IshJson.text(acp.handleRPCAsync(prompt).get()).contains("async:go"));
      assertNotNull(acp.handleRPC("{\"jsonrpc\":\"2.0\",\"id\":6,\"method\":\"initialize\",\"params\":{}}", new Cancellation()));
    }
  }

  private static ACPServer acpServer(IshClient ops, ACPServer.TurnRunner runner) {
    ACPServer server = new ACPServer(ops);
    server.setRunner(runner);
    return server;
  }

  private static ACPServer acpServerAsync(IshClient ops, ACPServer.AsyncTurnRunner runner) {
    ACPServer server = new ACPServer(ops);
    server.setRunnerAsync(runner);
    return server;
  }
}
