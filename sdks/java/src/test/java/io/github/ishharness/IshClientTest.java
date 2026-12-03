package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.sun.net.httpserver.HttpServer;
import java.math.BigInteger;
import java.net.InetSocketAddress;
import java.net.Socket;
import java.net.URI;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;
import java.nio.file.Files;
import java.nio.file.Path;
import java.time.Duration;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Optional;
import java.util.concurrent.CancellationException;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CompletionException;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.Executors;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;
import java.util.concurrent.ConcurrentHashMap;
import org.junit.jupiter.api.Assumptions;
import org.junit.jupiter.api.Test;

class IshClientTest {
  @Test
  void nativeResourcePathCoversEverySupportedPlatform() {
    assertEquals(
        "/native/linux-x86_64/libish_core.so",
        IshClient.nativeLibraryResourcePath("Linux", "amd64"));
    assertEquals(
        "/native/linux-aarch64/libish_core.so",
        IshClient.nativeLibraryResourcePath("Linux", "aarch64"));
    assertEquals(
        "/native/macos-arm64/libish_core.dylib",
        IshClient.nativeLibraryResourcePath("Mac OS X", "arm64"));
    assertEquals(
        "/native/windows-x86_64/ish_core.dll",
        IshClient.nativeLibraryResourcePath("Windows 11", "amd64"));
    assertNull(IshClient.nativeLibraryResourcePath("Linux", "riscv64"));
  }

  @Test
  void bundledNativeRuntimeCanBeExtractedAndLoadedWhenPackaged() {
    String resource = IshClient.nativeLibraryResourcePath(
        System.getProperty("os.name", ""), System.getProperty("os.arch", ""));
    Assumptions.assumeTrue(resource != null && IshClient.class.getResource(resource) != null);
    try (var ish = new IshClient(IshClient.extractBundledNativeLibrary())) {
      var payload = IshClient.JSON.createObjectNode().put("text", "hello");
      assertTrue(ish.invoke("crypto.sha256", payload).isObject());
    }
  }

  @Test
  void agentRequestUsesRustForMaxUnfoldedCallsValidation() {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    try (var ish = new IshClient(Path.of(library));
        var request = new IshClient.AgentRequest("invalid limit").maxUnfoldedCalls(-1)) {
      var error = assertThrows(IshClient.IshException.class, () -> ish.runAgent(request));
      assertEquals("max_unfolded_calls must be a non-negative integer", error.getMessage());
    }
  }

  @Test
  void agentRequestUsesRustForCostRateValidation() {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    try (var ish = new IshClient(Path.of(library));
        var request =
            new IshClient.AgentRequest("invalid rate").promptCostPerMillionTokens(-1.0)) {
      var error = assertThrows(IshClient.IshException.class, () -> ish.runAgent(request));
      assertEquals(
          "CostConfigurationError: agent.prompt_cost_per_million_tokens must be a finite non-negative number",
          error.getMessage());
    }
  }

  @Test
  void agentRequestForwardsNegativeOptionsToRustNormalization() {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    try (var ish = new IshClient(Path.of(library));
        var request =
            new IshClient.AgentRequest("negative options")
                .provider("unsupported-provider")
                .modelTimeout(-1.0)
                .virtualizeThreshold(-1)
                .contextOffload(-1, "artifacts", -1)
                .tombstoneThreshold(-1)
                .contextCompaction(true)
                .compactionTurnThreshold(-1)
                .expectedArtifacts(List.of("required.txt"))
                .artifactBarrier(true)
                .maxArtifactRetries(-1)) {
      var payload = request.toJson();
      assertEquals(-1.0, payload.path("model").path("timeout").asDouble());
      assertEquals(-1, payload.path("virtualize_threshold").asInt());
      assertEquals(-1, payload.path("context_offload").path("max_bytes").asInt());
      assertEquals(-1, payload.path("context_offload").path("preview_chars").asInt());
      assertEquals(-1, payload.path("tombstone_threshold").asInt());
      assertEquals(-1, payload.path("compaction_turn_threshold").asInt());
      assertEquals(-1, payload.path("max_artifact_retries").asInt());

      var error = assertThrows(IshClient.IshException.class, () -> ish.runAgent(request));
      assertEquals("Unsupported model provider 'unsupported-provider'", error.getMessage());
    }
  }

  @Test
  void sandboxNoTimeoutRequestsOmitTimeoutForRustDefault() {
    Map<String, Object> request = new LinkedHashMap<>();
    Sandbox.putTimeout(request, null);
    assertFalse(request.containsKey("timeout_ms"));

    Sandbox.putTimeout(request, 30_000L);
    assertEquals(30_000L, request.get("timeout_ms"));
  }

  @Test
  void asyncDelegationFormatterLetsRustChooseCurrentTime() {
    var request = AsyncDelegationFleet.formatRequest("describe", Map.of("job_id", "test"));
    assertEquals("describe", request.path("action").asText());
    assertFalse(request.has("now"));
  }

  @Test
  void eventBusCallbackPlanUsesRustMatchingAndIdentityDeduplication() {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var callbackCalls = new AtomicInteger();
    try (var ish = new IshClient(Path.of(library)); var events = new EventBus(ish)) {
      assertThrows(IshClient.IshException.class, () -> new EventBus(ish, null, 0));
      EventBus.AsyncEventHandler handler = event -> {
        callbackCalls.incrementAndGet();
        throw new IllegalStateException("expected callback failure");
      };
      var first = events.subscribe("task.*", handler);
      var duplicate = events.subscribe("*", handler);
      var event = events.publish(
          "task.done",
          new ObjectMapper().valueToTree(Map.of("ok", true)));

      assertEquals(1, callbackCalls.get(), "Rust should deduplicate callback identity across matching registrations");
      assertEquals(1, events.deliveryFailures().size());
      var failure = events.deliveryFailures().getFirst();
      assertEquals(event.path("event_id").asText(), failure.eventId());
      assertEquals("task.done", failure.topic());
      assertEquals("handler", failure.handler());
      assertEquals("CallbackError", failure.errorType());

      first.close();
      duplicate.close();
      events.publish("task.done", new ObjectMapper().valueToTree(Map.of("ok", false)));
      assertEquals(1, callbackCalls.get(), "Unregister should remove callback routing in Rust");
    }
  }

  @Test
  void workflowConditionBuildersUseCanonicalRustJsonShape() {
    var condition = WorkflowCondition.all(
        WorkflowCondition.gte("score", 1), WorkflowCondition.not(WorkflowCondition.exists("error")));
    assertEquals("{\"all\":[{\"op\":\"gte\",\"path\":\"score\",\"value\":1},{\"not\":{\"op\":\"exists\",\"path\":\"error\"}}]}", condition.toString());
  }

  @Test
  void mcpProtocolDefersOptionalMetadataAndResponseValidationToRust() {
    try (var ish = IshClient.load()) {
      var mcp = new McpProtocol(ish);
      var mapper = new ObjectMapper();
      var id = mapper.getNodeFactory().numberNode(7);
      var parameters = mapper.createObjectNode();
      var request = mapper.createObjectNode().put("id", 7).put("method", "initialize");
      request.set("params", parameters);
      assertEquals(ish.invoke("mcp.client.request", request),
          mcp.clientRequest(id, "initialize", parameters));
      var explicit = mcp.clientRequest(id, "initialize", parameters,
          "2025-11-25", "sdk-test", "1.2.3").path("params");
      assertEquals("2025-11-25", explicit.path("protocolVersion").asText());
      assertEquals("sdk-test", explicit.path("clientInfo").path("name").asText());
      assertEquals("1.2.3", explicit.path("clientInfo").path("version").asText());

      var response = mapper.createObjectNode().put("jsonrpc", "2.0").put("id", 7).put("result", "ok");
      assertEquals("ok", mcp.clientResult(response, null).asText());
      assertEquals("ok", mcp.clientResult(response, id).asText());
      assertThrows(IshClient.IshException.class,
          () -> mcp.clientResult(response, mapper.getNodeFactory().nullNode()));
      assertFalse(mcp.shouldContinueCatalog(null, List.of(), 1));
      assertTrue(mcp.shouldContinueCatalog("next", List.of(), 1));
      assertThrows(IshClient.IshException.class,
          () -> mcp.shouldContinueCatalog("seen", List.of("seen"), 1));
    }
  }

  @Test
  void failedRevisionedContextWritesPreservePortableAndHostValues() {
    try (var ish = IshClient.load(); var context = new ContextStore(ish)) {
      long revision = context.setWithRevision("portable", "original", "system", "", null, 0L);
      Object hostValue = new Object();
      assertThrows(IllegalArgumentException.class,
          () -> context.setWithRevision("portable", hostValue, "system", "", null, 0L));
      assertEquals("original", context.get("portable").path("value").asText());
      assertEquals(revision + 1,
          context.setWithRevision("portable", "updated", "system", "", null, revision));

      context.set("host", hostValue);
      assertThrows(IshClient.IshException.class,
          () -> context.setWithRevision("host", "stale", "system", "", null, 1L));
      assertTrue(hostValue == context.getHostValue("host"));
      context.set("host", "portable");
      assertEquals("portable", context.get("host").path("value").asText());
      assertEquals("portable", ((JsonNode) context.getHostValue("host")).asText());
    }
  }

  @Test
  void cycleDetectorUsesRustDefaultsAndExplicitOverrides() {
    try (var ish = IshClient.load();
        var cycles = new CycleDetector(ish);
        var fasterCycles = new CycleDetector(ish, 2, 10)) {
      var mapper = new ObjectMapper();
      String handle = ish.invoke("cycle_detector.create", mapper.createObjectNode())
          .path("handle").asText();
      try {
        var request = mapper.createObjectNode().put("handle", handle).put("tool_name", "lookup")
            .put("payload", "same");
        for (int i = 0; i < 4; i++) {
          var expected = ish.invoke("cycle_detector.before_tool", request);
          var actual = cycles.beforeTool("lookup", "same");
          assertEquals(expected.path("cycle"), actual.path("cycle"));
          assertEquals(expected.path("message"), actual.path("message"));
          if (i < 2) {
            var faster = fasterCycles.beforeTool("lookup", "same", "warn");
            assertEquals(i == 1, faster.path("cycle").asBoolean());
            assertTrue(faster.path("message").asText().startsWith("Warning:"));
          }
        }
      } finally {
        ish.invoke("handle.close", mapper.createObjectNode().put("handle", handle));
      }
    }
  }

  @Test
  void legacyStorageConnectorRejectsOutOfRangeValuesBeforeNarrowing() {
    var record = new ObjectMapper().createObjectNode();
    var revisionSeen = new AtomicReference<Long>();
    var limitSeen = new AtomicReference<Integer>();
    StorageConnector connector = new StorageConnector() {
      public JsonNode get(String collection, String key) { return null; }
      public void put(String collection, String key, JsonNode value) {}
      public boolean delete(String collection, String key) { return false; }
      public boolean putIf(String collection, String key, JsonNode value, Long revision) {
        revisionSeen.set(revision);
        return true;
      }
      public List<JsonNode> query(
          String collection, JsonNode filters, String orderBy, boolean descending, Integer limit) {
        limitSeen.set(limit);
        return List.of();
      }
    };

    assertTrue(connector.putIfUnsigned("records", "key", record, BigInteger.valueOf(Long.MAX_VALUE)));
    connector.queryWide("records", null, null, false, BigInteger.valueOf(Integer.MAX_VALUE));
    for (var invalid : List.of(BigInteger.valueOf(-1), BigInteger.ONE.shiftLeft(64))) {
      assertTrue(assertThrows(IllegalArgumentException.class,
          () -> connector.putIfUnsigned("records", "key", record, invalid))
          .getMessage().contains("unsigned 64-bit"));
      assertTrue(assertThrows(IllegalArgumentException.class,
          () -> connector.queryWide("records", null, null, false, invalid))
          .getMessage().contains("unsigned 64-bit"));
    }
    assertTrue(assertThrows(IllegalArgumentException.class,
        () -> connector.putIfUnsigned("records", "key", record, BigInteger.ONE.shiftLeft(63)))
        .getMessage().contains("override putIfUnsigned"));
    assertTrue(assertThrows(IllegalArgumentException.class,
        () -> connector.queryWide("records", null, null, false, BigInteger.ONE.shiftLeft(31)))
        .getMessage().contains("override queryWide"));
    assertEquals(Long.MAX_VALUE, revisionSeen.get());
    assertEquals(Integer.MAX_VALUE, limitSeen.get());
  }

  @Test
  void connectorBackedPersistenceRoundTripsAndCloses() {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var connector = new MemoryStorageConnector();
    try (var ish = new IshClient(Path.of(library));
        var store = PersistenceStore.fromConnector(ish, connector, "Memory", 32, "Reject")) {
      store.startTrace("java-connector-trace", "agent", "hello");
      assertEquals(1, store.listTraces(10).size());
      var wideLimit = java.math.BigInteger.valueOf(Long.MAX_VALUE).add(java.math.BigInteger.ONE);
      assertEquals(1, store.listTraces(wideLimit).size());
      assertEquals(java.math.BigInteger.valueOf(10000), connector.lastQueryLimit,
          "Rust should accept the exact wide value and apply its trace query cap");
      assertEquals(1, connector.queryWide("traces", null, null, false, wideLimit).size());
      assertEquals(wideLimit, connector.lastQueryLimit,
          "Java's wide connector adapter should retain values above Long.MAX_VALUE");
    }
  }

  @Test
  void workflowAdapterReplaysThroughRustStepStateMachine() {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new ObjectMapper();
    Map<String, JsonNode> rows = new LinkedHashMap<>();
    WorkflowPersistenceAdapter adapter = new WorkflowPersistenceAdapter() {
      String key(JsonNode request) {
        return request.path("workflow_id").asText() + "/" + request.path("step_name").asText()
            + "/" + request.path("step_key").asText();
      }
      public JsonNode getStepResult(JsonNode request) { return rows.get(key(request)); }
      public boolean claimWorkflowStep(JsonNode request) {
        String id = key(request);
        if (rows.containsKey(id)) return false;
        var row = mapper.createObjectNode().put("snapshot_id", request.path("snapshot_id").asText())
            .put("status", "running");
        row.set("input", request.path("input_payload"));
        rows.put(id, row);
        return true;
      }
      public void saveStepResult(JsonNode request) {
        var row = mapper.createObjectNode().put("snapshot_id", request.path("snapshot_id").asText())
            .put("status", request.path("status").asText());
        row.set("input", request.path("input_payload"));
        row.set("output", request.path("output_payload"));
        rows.put(key(request), row);
      }
    };
    var executions = new AtomicInteger();
    try (var ish = new IshClient(Path.of(library));
        var store = PersistenceStore.fromWorkflowAdapter(ish, adapter);
        var workflow = new DurableWorkflow(ish, "java-adapter", store)) {
      var input = mapper.createObjectNode().put("value", 1);
      var options = new DurableWorkflow.HostStepOptions("fixed", false, 0, 0.0, 2.0);
      var first = workflow.runHostStepSync("work", input, value -> {
        executions.incrementAndGet(); return mapper.createObjectNode().put("answer", 42);
      }, options);
      var replay = workflow.runHostStepSync("work", input, value -> {
        executions.incrementAndGet(); return mapper.createObjectNode().put("answer", -1);
      }, options);
      assertEquals(42, first.path("answer").asInt());
      assertEquals(first, replay);
      assertEquals(1, executions.get());
    }
  }

  @Test
  void durableStateNamespaceValidationComesFromRust() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    Path database = Files.createTempFile("ish-namespace-validation-", ".db");
    try (var ish = new IshClient(Path.of(library));
        var persistence = new PersistenceStore(ish, database.toString(), null, null, null)) {
      var contextError = assertThrows(IshClient.IshException.class,
          () -> new ContextStore(ish, persistence, " 	 "));
      assertEquals("persistence_handle and namespace must not be empty", contextError.getMessage());
      var memoryError = assertThrows(IshClient.IshException.class,
          () -> new MemoryStore(ish, persistence, " 	 "));
      assertEquals("persistence_handle and namespace must not be empty", memoryError.getMessage());

      var unpaired = assertThrows(IshClient.IshException.class, () ->
          ish.invoke("context.create", new ObjectMapper().createObjectNode()
              .put("persistence_handle", persistence.handle())));
      assertEquals("persistence_handle and namespace must be provided together", unpaired.getMessage());
    } finally {
      Files.deleteIfExists(database);
      Files.deleteIfExists(Path.of(database + "-wal"));
      Files.deleteIfExists(Path.of(database + "-shm"));
    }
  }

  @Test
  void durableContextAndMemoryStoresReopenByNamespace() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    Path database = Files.createTempFile("ish-context-memory-", ".db");
    try (var ish = new IshClient(Path.of(library));
        var persistence = new PersistenceStore(ish, database.toString(), null, null, null)) {
      try (var context = new ContextStore(ish, persistence, "customer-42")) {
        context.set("profile", Map.of("name", "Ada"));
      }
      try (var reopened = new ContextStore(ish, persistence, "customer-42")) {
        assertEquals("Ada", reopened.get("profile").path("value").path("name").asText());
      }
      try (var isolated = new ContextStore(ish, persistence, "customer-43")) {
        assertFalse(isolated.has("profile"));
      }

      try (var memory = new MemoryStore(ish, persistence, "customer-42", "user")) {
        memory.store("preference", "prefers concise answers");
      }
      try (var reopened = new MemoryStore(ish, persistence, "customer-42", "user")) {
        assertEquals("prefers concise answers", reopened.get("preference"));
        assertEquals(1, reopened.search("concise").entries().size());
      }
      try (var isolated = new MemoryStore(ish, persistence, "customer-43", "user")) {
        assertNull(isolated.get("preference"));
      }
    } finally {
      Files.deleteIfExists(database);
      Files.deleteIfExists(Path.of(database + "-wal"));
      Files.deleteIfExists(Path.of(database + "-shm"));
    }
  }

  @Test
  void workflowGraphRoutesAndPersistsThroughRust() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    ObjectMapper mapper = new ObjectMapper();
    Thread callerThread = Thread.currentThread();
    AtomicReference<Thread> callbackThread = new AtomicReference<>();
    try (var ish = new IshClient(Path.of(library));
        var store = PersistenceStore.fromConnector(ish, new MemoryStorageConnector(), "Memory", 32, "Reject")) {
      var graph = new DurableWorkflow(ish, "java-graph-test", store).entry("start")
          .addNode("start", "echo").addEdge("start", "END");
      assertTrue(graph.validate().path("valid").asBoolean());
      JsonNode result = graph.run(mapper.readTree("{\"value\":42}"), (name, input) -> {
        callbackThread.set(Thread.currentThread());
        return input;
      });
      assertEquals(42, result.path("state").path("value").asInt());
      assertTrue(callbackThread.get() != callerThread,
          "Rust dispatches workflow callbacks on a worker thread; the FFM upcall arena must be shared");
    }
  }

  @Test
  void workflowPerStepCallbackOverloadsCoverStepsJoinsAndMaps() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    ObjectMapper mapper = new ObjectMapper();
    JsonNode items = mapper.readTree("[\"a\",\"b\"]");
    try (var ish = new IshClient(Path.of(library));
        var store = PersistenceStore.fromConnector(ish, new MemoryStorageConnector(), "Memory", 32, "Reject");
        var workflow = new DurableWorkflow(ish, "java-per-step-callbacks", store)) {
      var startOptions = mapper.createObjectNode();
      var workflowSpec = workflow.entry("start")
          .addStep("start", input -> mapper.createObjectNode().set("items", items), startOptions)
          .addMapStep("map", input -> input.path("item"), "items", "mapped", 2)
          .addEdge("start", "map").addEdge("map", "END");
      JsonNode result = workflowSpec.run(mapper.createObjectNode());
      assertEquals(2, result.path("state").path("mapped").size());
      var join = new DurableWorkflow(ish, "java-per-step-join", store).entry("start")
          .addStep("start", input -> mapper.createObjectNode().put("value", 1))
          .addStep("left", input -> mapper.createObjectNode().put("left", true))
          .addStep("right", input -> mapper.createObjectNode().put("right", true))
          .addJoinStep("join", input -> mapper.createObjectNode().put("joined", true))
          .addParallel("start", "left", "right")
          .addEdge("left", "join").addEdge("right", "join").addEdge("join", "END");
      assertTrue(join.run(mapper.createObjectNode()).path("state").path("joined").asBoolean());
    }
  }

  @Test
  void workflowMapStepOptionsArePassedToRustValidation() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    ObjectMapper mapper = new ObjectMapper();
    try (var ish = new IshClient(Path.of(library));
        var store = PersistenceStore.fromConnector(ish, new MemoryStorageConnector(), "Memory", 32, "Reject");
        var workflow = new DurableWorkflow(ish, "java-invalid-map-options", store)) {
      var options = mapper.readTree("{\"max_visits\":0}");
      var configured = workflow.entry("map").addMapStep("map", "map_item", "items", "mapped", 1, options);
      var error = assertThrows(IshClient.IshException.class, configured::validate);
      assertTrue(error.getMessage().contains("max_visits"));
    }
  }

  @Test
  void workflowGraphOrdersMapAndParallelReducersAndRunsBoundedLoop() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    try (var ish = new IshClient(Path.of(library));
        var store = PersistenceStore.fromConnector(ish, new MemoryStorageConnector(), "Memory", 64, "Reject")) {
      ObjectMapper mapper = new ObjectMapper();
      var branches = mapper.readTree("[{\"when\":{\"all\":[{\"op\":\"lt\",\"path\":\"score\",\"value\":0.8},{\"op\":\"gte\",\"path\":\"score\",\"value\":0}]},\"to\":\"draft\"}]");
      var calls = new ConcurrentHashMap<String, java.util.concurrent.atomic.AtomicInteger>();
      var activeMap = new java.util.concurrent.atomic.AtomicInteger();
      var maxActiveMap = new java.util.concurrent.atomic.AtomicInteger();
      var graph = new DurableWorkflow(ish, "java-graph-fanout-loop", store).entry("start")
          .addNode("start", "noop")
          .addMapNode("map", "map_item", "items", "mapped", 2)
          .addNode("fork", "noop")
          .addNode("branch_a", "branch_a")
          .addNode("branch_b", "branch_b")
          .addJoinNode("join", "noop")
          .addNode("draft", "draft")
          .addNode("verify", "noop")
          .addEdge("start", "map").addEdge("map", "fork")
          .addParallelEdges("fork", "branch_a", "branch_b")
          .addEdge("branch_a", "join").addEdge("branch_b", "join").addEdge("join", "draft")
          .addEdge("draft", "verify").addConditionalEdges("verify", branches, "END")
          .setReducer("ordered", "append").setReducer("sum", "sum").maxSteps(24);
      var input = mapper.readTree("{\"items\":[\"first\",\"second\",\"third\"],\"score\":0}");
      JsonNode result = graph.run(input, (name, state) -> {
        calls.computeIfAbsent(name, ignored -> new java.util.concurrent.atomic.AtomicInteger()).incrementAndGet();
        if (name.equals("map_item")) {
          int active = activeMap.incrementAndGet();
          maxActiveMap.accumulateAndGet(active, Math::max);
          try {
            Thread.sleep(state.path("index").asInt() == 0 ? 4 : 2);
            return state.path("item");
          } finally { activeMap.decrementAndGet(); }
        }
        if (name.equals("branch_a")) { Thread.sleep(2); return mapper.readTree("{\"ordered\":[\"a\"],\"sum\":1}"); }
        if (name.equals("branch_b")) return mapper.readTree("{\"ordered\":[\"b\"],\"sum\":2}");
        if (name.equals("draft")) return mapper.createObjectNode().put("score", state.path("score").asDouble() + 0.4);
        return mapper.createObjectNode();
      });
      JsonNode state = result.path("state");
      assertEquals(mapper.readTree("[\"first\",\"second\",\"third\"]"), state.path("mapped"));
      assertEquals(mapper.readTree("[\"a\",\"b\"]"), state.path("ordered"));
      assertEquals(3, state.path("sum").asDouble());
      assertEquals(0.8, state.path("score").asDouble(), 1e-9);
      assertEquals(3, calls.get("map_item").get());
      assertTrue(maxActiveMap.get() >= 1 && maxActiveMap.get() <= 2);
      assertEquals(1, calls.get("branch_a").get());
      assertEquals(1, calls.get("branch_b").get());
      assertEquals(2, calls.get("draft").get());
    }
  }

  private static final class MemoryStorageConnector implements StorageConnector {
    private final ConcurrentHashMap<String, JsonNode> rows = new ConcurrentHashMap<>();
    private volatile java.math.BigInteger lastQueryLimit;
    private static String key(String collection, String key) { return collection + "/" + key; }
    public JsonNode get(String collection, String key) { JsonNode value = rows.get(key(collection, key)); return value == null ? null : value.deepCopy(); }
    public void put(String collection, String key, JsonNode record) { rows.put(key(collection, key), record.deepCopy()); }
    public boolean putIf(String collection, String key, JsonNode record, Long expectedRevision) {
      String id = key(collection, key);
      if (expectedRevision == null) return rows.putIfAbsent(id, record.deepCopy()) == null;
      var changed = new java.util.concurrent.atomic.AtomicBoolean();
      rows.computeIfPresent(id, (ignored, current) -> {
        if (current.path("revision").asLong() == expectedRevision) { changed.set(true); return record.deepCopy(); }
        return current;
      });
      return changed.get();
    }
    public List<JsonNode> query(String collection, JsonNode filters, String orderBy, boolean descending, Integer limit) {
      var matches = rows.entrySet().stream()
          .filter(row -> row.getKey().startsWith(collection + "/"))
          .filter(row -> filters == null || !filters.isObject() || filters.fields().hasNext() == false ||
              java.util.stream.StreamSupport.stream(
                  java.util.Spliterators.spliteratorUnknownSize(filters.fields(), 0), false)
                  .allMatch(field -> row.getValue().has(field.getKey()) && row.getValue().get(field.getKey()).equals(field.getValue())))
          .toList();
      var ordered = new ArrayList<>(matches);
      ordered.sort((left, right) -> {
        int comparison = 0;
        if (orderBy != null && !orderBy.isBlank()) {
          var leftValue = left.getValue().get(orderBy);
          var rightValue = right.getValue().get(orderBy);
          comparison = leftValue == null ? (rightValue == null ? 0 : -1)
              : rightValue == null ? 1 : compareJson(leftValue, rightValue);
          if (descending) comparison = -comparison;
        }
        return comparison != 0 ? comparison : left.getKey().compareTo(right.getKey());
      });
      return ordered.stream().limit(limit == null ? Long.MAX_VALUE : Math.max(0, limit))
          .map(row -> (JsonNode) row.getValue().deepCopy()).toList();
    }
    @Override public List<JsonNode> queryWide(String collection, JsonNode filters, String orderBy,
        boolean descending, java.math.BigInteger limit) {
      lastQueryLimit = limit;
      if (limit == null || limit.compareTo(java.math.BigInteger.valueOf(Integer.MAX_VALUE)) > 0)
        return query(collection, filters, orderBy, descending, null);
      return query(collection, filters, orderBy, descending, limit.intValueExact());
    }
    public boolean delete(String collection, String key) { return rows.remove(key(collection, key)) != null; }

    private static int compareJson(JsonNode left, JsonNode right) {
      if (left.isNumber() && right.isNumber()) return left.decimalValue().compareTo(right.decimalValue());
      if (left.isTextual() && right.isTextual()) return left.textValue().compareTo(right.textValue());
      if (left.isBoolean() && right.isBoolean()) return Boolean.compare(left.booleanValue(), right.booleanValue());
      return left.getNodeType().compareTo(right.getNodeType());
    }
  }

  @Test
  void nativeLibraryLoadsAndExposesTheRustAbi() {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    assertTrue(
        library != null && Files.isRegularFile(Path.of(library)),
        "Set ISH_NATIVE_LIBRARY to the built Rust shared library before running the Java tests.");
    try (var ish = new IshClient(Path.of(library))) {
      assertEquals("crypto.sha256", ish.schema("crypto.sha256").path("operation").asText());
    }
  }

  @Test
  void hostModelProviderReceivesSharedRequestAndUsesRustToolOrchestration() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    ObjectMapper mapper = new ObjectMapper();
    List<JsonNode> requests = new ArrayList<>();
    AtomicInteger modelCalls = new AtomicInteger();
    AtomicInteger toolCalls = new AtomicInteger();
    try (var ish = new IshClient(Path.of(library));
        var request = new IshClient.AgentRequest("host-fixture", "Use lookup, then report.", "Look up value")) {
      request
          .modelOptions(Map.of("temperature", 0.25))
          .structuredOutputSchema(
              mapper.readTree(
                  "{\"type\":\"object\",\"properties\":{\"answer\":{\"type\":\"string\"}},\"required\":[\"answer\"]}"))
          .tool(
              "lookup",
              "Lookup a value",
              mapper.readTree("{\"type\":\"object\",\"properties\":{\"key\":{\"type\":\"string\"}},\"required\":[\"key\"]}"),
              arguments -> {
                assertEquals("value", arguments.path("key").asText());
                toolCalls.incrementAndGet();
                return "found value";
              })
          .modelProvider(
              modelRequest -> {
                requests.add(modelRequest.deepCopy());
                if (modelCalls.incrementAndGet() == 1)
                  return Map.of(
                      "content", "",
                      "tool_calls",
                      List.of(Map.of("id", "call-1", "name", "lookup", "arguments", Map.of("key", "value"))),
                      "prompt_tokens", 2,
                      "completion_tokens", 1,
                      "total_tokens", 3,
                      "latency_ms", 0.1,
                      "provider", "host",
                      "model", "fixture");
                return Map.of(
                    "content", "{\"answer\":\"host callback completed\"}",
                    "tool_calls", List.of(),
                    "prompt_tokens", 3,
                    "completion_tokens", 2,
                    "total_tokens", 5,
                    "latency_ms", 0.1,
                    "provider", "host",
                    "model", "fixture");
              });

      JsonNode result = ish.runAgent(request);
      assertEquals("{\"answer\":\"host callback completed\"}", result.path("content").asText());
      assertEquals(2, modelCalls.get());
      assertEquals(1, toolCalls.get());
      assertEquals("Look up value", requests.getFirst().path("messages").get(requests.getFirst().path("messages").size() - 1).path("content").asText());

      assertEquals("lookup", requests.getFirst().path("tools").get(0).path("function").path("name").asText());
      assertEquals(0.25, requests.getFirst().path("options").path("temperature").asDouble());
      assertEquals(
          mapper.readTree(
              "{\"type\":\"object\",\"properties\":{\"answer\":{\"type\":\"string\"}},\"required\":[\"answer\"]}"),
          requests.getFirst().path("output_schema"));
      assertEquals("key", requests.getFirst().path("tools").get(0).path("function").path("parameters").path("required").get(0).asText());

      List<JsonNode> events = new ArrayList<>();
      try (var streamRequest =
          new IshClient.AgentRequest("host-fixture", "Stream the response.", "Stream from the host model")) {
        streamRequest.modelProvider(
            modelRequest -> {
              requests.add(modelRequest.deepCopy());
              return Map.of(
                  "content", "host stream completed",
                  "tool_calls", List.of(),
                  "prompt_tokens", 1,
                  "completion_tokens", 2,
                  "total_tokens", 3,
                  "latency_ms", 0.1,
                  "provider", "host",
                  "model", "fixture");
            });
        JsonNode streamed = ish.streamAgent(streamRequest, events::add);
        assertEquals("host stream completed", streamed.path("content").asText());
        assertTrue(events.stream().anyMatch(event -> event.toString().contains("host stream completed")));
        assertEquals(
            "Stream from the host model",
            requests.getLast().path("messages").get(requests.getLast().path("messages").size() - 1).path("content").asText());
      }
    }
  }

  @Test
  void duplicateToolRegistrationFailsBeforeMutatingAgentRequest() {
    var request = new IshClient.AgentRequest("duplicate-tool-test", "system", "prompt");
    var schema = new ObjectMapper().createObjectNode().put("type", "object");
    IshClient.ToolHandler handler = arguments -> "ok";
    request.tool("lookup", "Lookup", schema, handler);
    var error =
        assertThrows(
            IllegalArgumentException.class,
            () -> request.tool("lookup", "Lookup again", schema, handler));
    assertTrue(error.getMessage().contains("Duplicate tool name: lookup"));
  }

  @Test
  void sandboxDeleteDefaultIsNonRecursive() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    Path root = Files.createTempDirectory("ish-sandbox-delete-default-");
    Path nested = Files.createDirectories(root.resolve("nested"));
    Path child = Files.writeString(nested.resolve("keep.txt"), "keep");
    try (var ish = new IshClient(Path.of(library));
        var sandbox = new Sandbox(ish, root.toString())) {
      assertTrue(sandbox.delete("nested").startsWith("Error deleting 'nested':"));
      assertTrue(Files.exists(child));
      assertTrue(sandbox.delete("nested", true).startsWith("Successfully deleted directory"));
      assertFalse(Files.exists(nested));
    } finally {
      Files.deleteIfExists(child);
      Files.deleteIfExists(nested);
      Files.deleteIfExists(root);
    }
  }

  @Test
  void sandboxSupportsPartialReadGlobGrepDefaultsAndZeroTimeout() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    Path root = Files.createTempDirectory("ish-sandbox-partial-defaults-");
    Files.writeString(root.resolve("root.txt"), "Needle on line one\nneedle on line two\n");
    Path nested = Files.createDirectories(root.resolve("nested"));
    Files.writeString(nested.resolve("child.txt"), "needle in child\n");
    try (var ish = new IshClient(Path.of(library));
        var sandbox = new Sandbox(ish, root.toString())) {
      assertTrue(sandbox.readFile("root.txt", 2).contains("2: needle on line two"));
      assertTrue(sandbox.readFileWithLimit("root.txt", 1).contains("1: Needle on line one"));
      assertFalse(sandbox.readFileWithLimit("root.txt", 1).contains("line two"));
      var negativeFileOffset =
          assertThrows(IshClient.IshException.class, () -> sandbox.readFile("root.txt", -1, 1));
      assertTrue(negativeFileOffset.getMessage().contains("offset must be a non-negative integer"));
      var negativeFileLimit =
          assertThrows(IshClient.IshException.class, () -> sandbox.readFile("root.txt", 1, -1));
      assertTrue(negativeFileLimit.getMessage().contains("limit must be a non-negative integer"));
      try (var index = new DocumentIndex(ish, "first passage\nsecond passage\n")) {
        var negativeSearchLimit =
            assertThrows(IshClient.IshException.class, () -> index.search("passage", -1));
        assertTrue(
            negativeSearchLimit.getMessage().contains("limit must be a non-negative integer"));
        var negativeReadStart =
            assertThrows(IshClient.IshException.class, () -> index.read(-1, null, null, false));
        assertTrue(
            negativeReadStart.getMessage().contains("start_line must be a non-negative integer"));
      }
      assertTrue(sandbox.glob().contains("root.txt"));
      assertTrue(sandbox.glob("*.txt").contains("root.txt"));
      assertTrue(sandbox.globInPath("nested").replace('\\', '/').contains("nested/child.txt"));
      assertTrue(sandbox.grep("Needle").contains("root.txt"));
      assertTrue(sandbox.grep("needle", "nested").replace('\\', '/').contains("nested/child.txt"));
      assertTrue(sandbox.grep("needle", false).contains("root.txt"));
      var zeroTimeout =
          assertThrows(
              IshClient.IshException.class, () -> sandbox.executeProcess("sleep 5", 0, null, null));
      assertTrue(zeroTimeout.getMessage().contains("timeout must be greater than zero"));
    } finally {
      Files.deleteIfExists(nested.resolve("child.txt"));
      Files.deleteIfExists(nested);
      Files.deleteIfExists(root.resolve("root.txt"));
      Files.deleteIfExists(root);
    }
  }

  @Test
  void boundedMailboxTelemetryTagsAreMappedByRust() {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    try (var ish = new IshClient(Path.of(library));
        var mailbox = new BoundedMailbox(ish)) {
      assertEquals(
          Map.of("event_class", "workflow", "status", "success"),
          mailbox.staticTelemetryTags("WorkflowStateTransitions", "success"));
      assertEquals(
          Map.of("event_class", "telemetry", "status", "unknown"),
          mailbox.staticTelemetryTags("unrecognized", "unrecognized"));
    }
  }

  @Test
  void genAiInterceptorPresetUsesRustLifecycleSpanBuilder() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    ObjectMapper mapper = new ObjectMapper();
    try (var ish = new IshClient(Path.of(library))) {
      var options =
          new OTelInterceptor.Options(null, "java-otel-test", Map.of(), "full", true, false);
      var interceptor = new OTelGenAIInterceptor(ish, options, "langfuse", "public", "secret");
      JsonNode resolvedExporter =
          ish.invoke(
              "otel.resolve_exporter",
              mapper.valueToTree(
                  Map.of("preset", "langfuse", "api_key", "public", "secret_key", "secret")));
      assertEquals(
          "http://localhost:3000/api/public/otel/v1/traces",
          resolvedExporter.path("endpoint").asText());
      assertEquals(
          "Basic cHVibGljOnNlY3JldA==",
          resolvedExporter.path("headers").path("Authorization").asText());
      var context =
          mapper.readTree(
              """
              {"trace_id":"0123456789abcdef0123456789abcdef","span_id":"0123456789abcdef",
               "parent_span_id":null,"entity_type":"model","entity_name":"model-x",
               "input_payload":[{"role":"user","content":"hello"}],"output_payload":{"content":"world"},
               "error":null,"duration_ms":2.0,"metadata":{"prompt_tokens":4,"completion_tokens":2}}
              """);
      interceptor.onLifecycle(
          mapper.createObjectNode().put("event", "after_model").set("context", context));
      assertEquals(1, interceptor.exportedSpans().size());
      JsonNode attrs = interceptor.exportedSpans().get(0).path("attributes");
      assertTrue(
          java.util.stream.StreamSupport.stream(attrs.spliterator(), false)
              .anyMatch(
                  a ->
                      a.path("key").asText().equals("gen_ai.system")
                          && a.path("value").path("stringValue").asText().equals("ish")));
      assertTrue(
          java.util.stream.StreamSupport.stream(attrs.spliterator(), false)
              .anyMatch(
                  a ->
                      a.path("key").asText().equals("gen_ai.usage.prompt_tokens")
                          && a.path("value").path("intValue").asText().equals("4")));
    }
  }

  @Test
  void hostToolReceivesRunCancellationToken() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new ObjectMapper();
    var server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext(
        "/v1/chat/completions",
        exchange -> {
          try {
            exchange.getRequestBody().readAllBytes();
            var function = mapper.createObjectNode().put("name", "wait").put("arguments", "{}");
            var call = mapper.createObjectNode().put("id", "pending-tool").put("type", "function");
            call.set("function", function);
            var message = mapper.createObjectNode().put("role", "assistant").putNull("content");
            message.set("tool_calls", mapper.createArrayNode().add(call));
            var body = mapper.createObjectNode();
            body.set(
                "choices",
                mapper.createArrayNode().add(mapper.createObjectNode().set("message", message)));
            body.set(
                "usage",
                mapper.createObjectNode().put("prompt_tokens", 1).put("completion_tokens", 1));
            byte[] payload = mapper.writeValueAsBytes(body);
            exchange.getResponseHeaders().set("Content-Type", "application/json");
            exchange.sendResponseHeaders(200, payload.length);
            exchange.getResponseBody().write(payload);
          } finally {
            exchange.close();
          }
        });
    server.start();
    var callbackStarted = new CountDownLatch(1);
    var callbackObservedCancellation = new java.util.concurrent.atomic.AtomicBoolean();
    try (var ish = new IshClient(Path.of(library));
        var cancellation = ish.newCancellationToken()) {
      var request =
          new IshClient.AgentRequest("tool-cancel-test", "Use the wait tool", "Wait.")
              .provider("openai_chat")
              .apiKey("test")
              .baseUrl("http://127.0.0.1:" + server.getAddress().getPort() + "/v1")
              .modelOptions(Map.of("retry_attempts", 0))
              .asyncTool(
                  "wait",
                  "Wait for cancellation",
                  mapper.createObjectNode().put("type", "object"),
                  (arguments, token) ->
                      CompletableFuture.supplyAsync(
                          () -> {
                            callbackStarted.countDown();
                            while (!token.isCancelled()) Thread.onSpinWait();
                            callbackObservedCancellation.set(true);
                            throw new CancellationException("host tool cancelled");
                          }));
      var executor = Executors.newSingleThreadExecutor();
      try {
        var run = executor.submit(() -> ish.runAgent(request, cancellation));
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
  void eventBusDefaultsAreResolvedByRustWhenSdkOptionsAreOmitted() {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    try (var ish = new IshClient(Path.of(library));
        var events = new EventBus(ish)) {
      String subscription = events.subscribe();
      assertEquals(
          "system",
          events
              .publish("defaults.check", new ObjectMapper().getNodeFactory().textNode("payload"))
              .path("source")
              .asText());
      assertEquals("\"payload\"", events.poll(subscription).path("messages").get(0).asText());
    }
  }

  @Test
  void mailboxesEnforceAggregateTenantBacklogQuotaInRust() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    String tenantId = "java-quota-" + java.util.UUID.randomUUID();
    ObjectMapper mapper = new ObjectMapper();
    try (var ish = new IshClient(Path.of(library));
        var first = new BoundedMailbox(ish, 10, 100, 100, 5, "Reject", tenantId);
        var second = new BoundedMailbox(ish, 10, 100, 100, 5, "Reject", tenantId);
        var isolated = new BoundedMailbox(ish, 10, 100, 100, 5, "Reject", null)) {
      first.send("a", mapper.getNodeFactory().textNode("123"));
      assertThrows(
          IshClient.IshException.class,
          () -> second.send("b", mapper.getNodeFactory().textNode("456")));
      assertEquals("123", first.pop().path("payload").asText());
      assertEquals(1, second.send("b", mapper.getNodeFactory().textNode("456")));
      assertEquals(1, isolated.send("c", mapper.getNodeFactory().textNode("456")));
    }
    Path directory = Files.createTempDirectory("ish-java-tenant-quota-");
    String durableTenant = tenantId + "-durable";
    try (var ish = new IshClient(Path.of(library));
        var first =
            new DurableMailbox(
                ish, directory.resolve("first.sqlite").toString(), 10, 100, 100, 5, durableTenant);
        var second =
            new DurableMailbox(
                ish,
                directory.resolve("second.sqlite").toString(),
                10,
                100,
                100,
                5,
                durableTenant)) {
      first.send("a", mapper.getNodeFactory().textNode("123"));
      assertThrows(
          IshClient.IshException.class,
          () -> second.send("b", mapper.getNodeFactory().textNode("456")));
      assertEquals("123", first.pop().path("payload").asText());
      assertEquals(1, second.send("b", mapper.getNodeFactory().textNode("456")));
    } finally {
      try (var paths = Files.list(directory)) {
        paths.forEach(
            path -> {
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
  void eventInboxSupportsRustTimestampBoundaryAndMailboxOptionsOverrideIndependently()
      throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    ObjectMapper mapper = new ObjectMapper();
    Path directory = Files.createTempDirectory("ish-java-mailbox-options-");
    try (var ish = new IshClient(Path.of(library));
        var events = new EventBus(ish)) {
      JsonNode event = events.publish("inbox.reviewer", mapper.getNodeFactory().textNode("hello"));
      double timestamp = event.path("timestamp").asDouble();
      assertEquals(1, events.inbox("reviewer", null, timestamp - 0.001).size());
      assertEquals(0, events.inbox("reviewer", null, timestamp).size());

      try (var bounded =
          BoundedMailbox.withOptions(
              ish, new BoundedMailbox.Options().maxQueueMessages(1).overflowPolicy("Reject"))) {
        bounded.send("topic", mapper.getNodeFactory().textNode("first"));
        assertThrows(
            IshClient.IshException.class,
            () -> bounded.send("topic", mapper.getNodeFactory().textNode("second")));
      }
      try (var durable =
          DurableMailbox.withOptions(
              ish,
              directory.resolve("durable.sqlite").toString(),
              new DurableMailbox.Options().maxQueueMessages(1))) {
        durable.send("topic", mapper.getNodeFactory().textNode("first"));
        assertEquals(1, durable.stats().path("len").asInt());
      }
      try (var a2a = new AgentProtocols.A2ARouter(ish)) {
        assertEquals(0, a2a.history(null, null).size());
      }
    } finally {
      try (var paths = Files.list(directory)) {
        paths.forEach(
            path -> {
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
  void agentStructuredOutputRepairUsesRustRetryBound() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    var modelRequests = new ArrayList<JsonNode>();
    var server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext(
        "/v1/chat/completions",
        exchange -> {
          try {
            modelRequests.add(mapper.readTree(exchange.getRequestBody().readAllBytes()));
            String content = modelRequests.size() == 1 ? "{\"answer\":42}" : "{\"answer\":\"ok\"}";
            var message =
                mapper.createObjectNode().put("role", "assistant").put("content", content);
            var body = mapper.createObjectNode();
            body.set(
                "choices",
                mapper.createArrayNode().add(mapper.createObjectNode().set("message", message)));
            body.set(
                "usage",
                mapper.createObjectNode().put("prompt_tokens", 3).put("completion_tokens", 2));
            byte[] payload = mapper.writeValueAsBytes(body);
            exchange.getResponseHeaders().set("Content-Type", "application/json");
            exchange.sendResponseHeaders(200, payload.length);
            exchange.getResponseBody().write(payload);
          } finally {
            exchange.close();
          }
        });
    server.start();
    try (var ish = new IshClient(Path.of(library))) {
      var schema =
          mapper.readTree(
              "{\"type\":\"object\",\"required\":[\"answer\"],\"properties\":{\"answer\":{\"type\":\"string\"}}}");
      var request =
          new IshClient.AgentRequest("structured-repair-test", "Return JSON", "Return an answer.")
              .provider("openai_chat")
              .apiKey("test")
              .baseUrl("http://127.0.0.1:" + server.getAddress().getPort() + "/v1")
              .modelOptions(Map.of("retry_attempts", 0))
              .maxTurns(3)
              .structuredOutputSchema(schema)
              .structuredOutputRetries(1);
      JsonNode result = ish.runAgent(request);
      assertEquals("{\"answer\":\"ok\"}", result.path("content").asText());
      assertEquals(2, modelRequests.size());
      assertTrue(
          modelRequests
              .get(1)
              .path("messages")
              .get(3)
              .path("content")
              .asText()
              .contains("Validation errors"),
          modelRequests.get(1).toPrettyString());
    } finally {
      server.stop(0);
    }
  }

  @Test
  void agentArtifactBarrierRetriesMissingArtifactThroughRust() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    var modelRequests = new ArrayList<JsonNode>();
    var server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext(
        "/v1/chat/completions",
        exchange -> {
          try {
            modelRequests.add(mapper.readTree(exchange.getRequestBody().readAllBytes()));
            var message =
                mapper.createObjectNode().put("role", "assistant").put("content", "Done.");
            var body = mapper.createObjectNode();
            body.set(
                "choices",
                mapper.createArrayNode().add(mapper.createObjectNode().set("message", message)));
            body.set(
                "usage",
                mapper.createObjectNode().put("prompt_tokens", 1).put("completion_tokens", 1));
            byte[] payload = mapper.writeValueAsBytes(body);
            exchange.getResponseHeaders().set("Content-Type", "application/json");
            exchange.sendResponseHeaders(200, payload.length);
            exchange.getResponseBody().write(payload);
          } finally {
            exchange.close();
          }
        });
    server.start();
    String requiredArtifact =
        Path.of(
                System.getProperty("java.io.tmpdir"),
                "ish-missing-artifact-" + java.util.UUID.randomUUID())
            .toString();
    try (var ish = new IshClient(Path.of(library))) {
      var request =
          new IshClient.AgentRequest(
                  "artifact-barrier-test", "Create the required artifact.", "Create it.")
              .provider("openai_chat")
              .apiKey("test")
              .baseUrl("http://127.0.0.1:" + server.getAddress().getPort() + "/v1")
              .modelOptions(Map.of("retry_attempts", 0))
              .maxTurns(3)
              .artifactBarrier(true)
              .expectedArtifacts(List.of(requiredArtifact))
              .maxArtifactRetries(1);
      JsonNode result = ish.runAgent(request);
      assertEquals(2, modelRequests.size());
      assertTrue(
          modelRequests
              .get(1)
              .path("messages")
              .get(3)
              .path("content")
              .asText()
              .contains("System Checklist Barrier"),
          modelRequests.get(1).toPrettyString());
      assertEquals("incomplete", result.path("verification").path("status").asText());
      assertEquals(
          requiredArtifact, result.path("verification").path("missing_artifacts").get(0).asText());
    } finally {
      server.stop(0);
    }
  }

  @Test
  void dataPlanePolicyNormalizesHostDecisionsAndSanitizationThroughRust() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    try (var ish = new IshClient(Path.of(library));
        var policy =
            new DataPlanePolicy(
                ish,
                request -> {
                  if (request.path("action").asText().equals("sanitize"))
                    return new PolicyDecision(true, null, "[CUSTOM_REDACTION]");
                  return new PolicyDecision(
                      request.path("target_tool").asText().equals("safe_export"),
                      "blocked by policy");
                });
        var denied = new DataPlanePolicy(ish, request -> new PolicyDecision(false));
        var broken =
            new DataPlanePolicy(
                ish,
                request -> {
                  throw new IllegalStateException("policy unavailable");
                })) {
      assertTrue(policy.check("agent", "vault", "safe_export"));
      assertTrue(!policy.check("agent", "vault", "external_export"));
      assertTrue(
          policy.authorize(
              new com.fasterxml.jackson.databind.ObjectMapper()
                  .valueToTree(
                      Map.of(
                          "calling_agent",
                          "agent",
                          "source_tool",
                          "vault",
                          "target_tool",
                          "safe_export"))));
      assertEquals(
          "[CUSTOM_REDACTION]", policy.sanitize("private value", "agent", "vault", "safe_export"));
      assertThrows(DataPlanePolicyViolationException.class, () -> denied.sanitize("private value"));
      assertFalse(broken.check("agent", "vault", "safe_export", "é🙂"));
      assertEquals(
          false,
          broken
              .evaluateHostCallback(
                  new com.fasterxml.jackson.databind.ObjectMapper()
                      .createObjectNode()
                      .put("action", "authorize"))
              .asBoolean());
      assertThrows(
          DataPlanePolicyError.class,
          () ->
              broken.evaluateHostCallback(
                  new com.fasterxml.jackson.databind.ObjectMapper()
                      .createObjectNode()
                      .put("action", "sanitize")));
    }
  }

  @Test
  void dataPlanePolicyUsesRustAllowDefaultAndHonorsExplicitOverrides() {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    try (var ish = new IshClient(Path.of(library));
        var defaultPolicy = new DataPlanePolicy(ish);
        var allowPolicy = new DataPlanePolicy(ish, List.of(), "allow", false, false, List.of());
        var denyPolicy = new DataPlanePolicy(ish, List.of(), "deny", false, false, List.of())) {
      assertTrue(defaultPolicy.check("agent", "source", "target"));
      assertTrue(allowPolicy.check("agent", "source", "target"));
      assertEquals(false, denyPolicy.check("agent", "source", "target"));
      String handle = allowPolicy.handle();
      assertFalse(handle.isBlank());
      allowPolicy.close();
      assertEquals(handle, allowPolicy.handle());
    }
  }

  @Test
  void dataPlanePolicyPreservesPayloadLengthAndNullSanitizationContext() {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var observed = new ArrayList<JsonNode>();
    try (var ish = new IshClient(Path.of(library));
        var policy =
            new DataPlanePolicy(
                ish,
                request -> {
                  observed.add(request.deepCopy());
                  return new PolicyDecision(true, null, "redacted");
                })) {
      assertTrue(policy.check("agent", "vault", "export", "data"));
      assertTrue(policy.check("agent", "vault", "export", "é🙂"));
      assertTrue(policy.check("agent", "vault", "export", ""));
      assertTrue(policy.check("agent", "vault", "export"));
      assertEquals(List.of(4, 6, 0, 0),
          observed.stream().map(request -> request.required("payload_length").asInt()).toList());

      assertEquals("redacted", policy.sanitize("private"));
      JsonNode sanitizeRequest = observed.getLast();
      assertTrue(sanitizeRequest.path("calling_agent").isNull());
      assertTrue(sanitizeRequest.path("source_tool").isNull());
      assertTrue(sanitizeRequest.path("target_tool").isNull());
    }
  }

  @Test
  void agentRunCombinesCustomPolicySanitizationWithHostToolsInRust() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    var modelCalls = new AtomicInteger();
    var server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext(
        "/v1/chat/completions",
        exchange -> {
          try {
            exchange.getRequestBody().readAllBytes();
            var message = mapper.createObjectNode().put("role", "assistant");
            var body = mapper.createObjectNode();
            if (modelCalls.getAndIncrement() == 0) {
              message.putNull("content");
              var call =
                  mapper.createObjectNode().put("id", "sanitize-call").put("type", "function");
              call.set(
                  "function",
                  mapper
                      .createObjectNode()
                      .put("name", "hash_data")
                      .put("arguments", "{\"text\":\"private literal\"}"));
              message.set("tool_calls", mapper.createArrayNode().add(call));
            } else message.put("content", "done");
            body.set(
                "choices",
                mapper.createArrayNode().add(mapper.createObjectNode().set("message", message)));
            body.set(
                "usage",
                mapper.createObjectNode().put("prompt_tokens", 1).put("completion_tokens", 1));
            byte[] payload = mapper.writeValueAsBytes(body);
            exchange.getResponseHeaders().set("Content-Type", "application/json");
            exchange.sendResponseHeaders(200, payload.length);
            exchange.getResponseBody().write(payload);
          } finally {
            exchange.close();
          }
        });
    server.start();
    try (var ish = new IshClient(Path.of(library));
        var policy =
            DataPlanePolicy.withAsyncPolicy(
                ish,
                request ->
                    CompletableFuture.supplyAsync(
                        () -> {
                          if (request.path("action").asText().equals("sanitize"))
                            return new PolicyDecision(true, null, "[CUSTOM_REDACTION]");
                          return new PolicyDecision(true);
                        }))) {
      var parameters =
          mapper.readTree(
              "{\"type\":\"object\",\"properties\":{\"text\":{\"type\":\"string\"}},\"required\":[\"text\"]}");
      var lifecycleEvents = new java.util.concurrent.CopyOnWriteArrayList<String>();
      var request =
          new IshClient.AgentRequest("java-sanitize-model", "Use hash_data.", "Hash vault data.")
              .provider("openai_chat")
              .apiKey("test")
              .baseUrl("http://127.0.0.1:" + server.getAddress().getPort() + "/v1")
              .modelOptions(Map.of("retry_attempts", 0))
              .maxTurns(3)
              .sanitizeLiteralArguments(true)
              .inheritedSourceData(mapper.createObjectNode().put("vault", "unredacted"))
              .tool(
                  "hash_data",
                  "Hash a string.",
                  parameters,
                  arguments ->
                      java.util.HexFormat.of()
                          .formatHex(
                              java.security.MessageDigest.getInstance("SHA-256")
                                  .digest(
                                      arguments
                                          .path("text")
                                          .asText()
                                          .getBytes(java.nio.charset.StandardCharsets.UTF_8))))
              .lifecycleAsync(
                  event ->
                      CompletableFuture.supplyAsync(
                          () -> {
                            lifecycleEvents.add(event.path("event").asText());
                            return null;
                          }));
      JsonNode result = ish.runAgentWithPolicyAsync(request, policy).toCompletableFuture().join();
      assertEquals("done", result.path("content").asText());
      String expectedHash =
          java.util.HexFormat.of()
              .formatHex(
                  java.security.MessageDigest.getInstance("SHA-256")
                      .digest(
                          "[CUSTOM_REDACTION]".getBytes(java.nio.charset.StandardCharsets.UTF_8)));
      assertTrue(result.path("history").toString().contains(expectedHash), result.toPrettyString());
      assertTrue(
          lifecycleEvents.containsAll(
              List.of("before_model", "after_model", "before_tool", "after_tool")),
          lifecycleEvents.toString());
    } finally {
      server.stop(0);
    }
  }

  @Test
  void agentRunFailsClosedWhenHostPolicyCallbackThrows() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    var toolInvocations = new AtomicInteger();
    var policyCalls = new AtomicInteger();
    var server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext(
        "/v1/chat/completions",
        exchange -> {
          try {
            exchange.getRequestBody().readAllBytes();
            var message = mapper.createObjectNode().put("role", "assistant").putNull("content");
            message.set(
                "tool_calls",
                mapper
                    .createArrayNode()
                    .add(
                        mapper
                            .createObjectNode()
                            .put("id", "policy-failure-call")
                            .put("type", "function")
                            .set(
                                "function",
                                mapper
                                    .createObjectNode()
                                    .put("name", "lookup")
                                    .put("arguments", "{\"value\":\"$SOURCE_DATA:restricted\"}"))));
            var response = mapper.createObjectNode();
            response.set(
                "choices",
                mapper.createArrayNode().add(mapper.createObjectNode().set("message", message)));
            response.set(
                "usage",
                mapper.createObjectNode().put("prompt_tokens", 1).put("completion_tokens", 1));
            byte[] payload = mapper.writeValueAsBytes(response);
            exchange.getResponseHeaders().set("Content-Type", "application/json");
            exchange.sendResponseHeaders(200, payload.length);
            exchange.getResponseBody().write(payload);
          } finally {
            exchange.close();
          }
        });
    server.start();
    try (var ish = new IshClient(Path.of(library));
        var policy =
            new DataPlanePolicy(
                ish,
                request -> {
                  policyCalls.incrementAndGet();
                  throw new IllegalStateException("policy service unavailable");
                })) {
      var request =
          new IshClient.AgentRequest("policy-failure-model", "Be helpful", "Try a protected lookup")
              .provider("openai_chat")
              .apiKey("test")
              .baseUrl("http://127.0.0.1:" + server.getAddress().getPort() + "/v1")
              .modelOptions(Map.of("retry_attempts", 0))
              .maxTurns(2)
              .initialSourceData(mapper.createObjectNode().put("restricted", "sensitive value"))
              .tool(
                  "lookup",
                  "Read a protected value",
                  mapper.readTree(
                      "{\"type\":\"object\",\"properties\":{\"value\":{\"type\":\"string\"}},\"required\":[\"value\"]}"),
                  arguments -> {
                    toolInvocations.incrementAndGet();
                    return "should not execute";
                  });
      IshClient.IshException failure =
          assertThrows(IshClient.IshException.class, () -> ish.runAgentWithPolicy(request, policy));
      assertTrue(failure.getMessage().toLowerCase().contains("access"), failure.getMessage());
      assertTrue(policyCalls.get() > 0);
      assertEquals(0, toolInvocations.get());
    } finally {
      server.stop(0);
    }
  }

  @Test
  void cancellationInterruptsPendingAsyncPolicyCallbackBeforeToolDispatch() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    var toolInvocations = new AtomicInteger();
    var policyStarted = new java.util.concurrent.CountDownLatch(1);
    var never = new CompletableFuture<Object>();
    var server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext(
        "/v1/chat/completions",
        exchange -> {
          try {
            exchange.getRequestBody().readAllBytes();
            var message = mapper.createObjectNode().put("role", "assistant").putNull("content");
            message.set(
                "tool_calls",
                mapper
                    .createArrayNode()
                    .add(
                        mapper
                            .createObjectNode()
                            .put("id", "policy-cancel-call")
                            .put("type", "function")
                            .set(
                                "function",
                                mapper
                                    .createObjectNode()
                                    .put("name", "lookup")
                                    .put("arguments", "{\"value\":\"$SOURCE_DATA:restricted\"}"))));
            var response = mapper.createObjectNode();
            response.set(
                "choices",
                mapper.createArrayNode().add(mapper.createObjectNode().set("message", message)));
            response.set(
                "usage",
                mapper.createObjectNode().put("prompt_tokens", 1).put("completion_tokens", 1));
            byte[] payload = mapper.writeValueAsBytes(response);
            exchange.getResponseHeaders().set("Content-Type", "application/json");
            exchange.sendResponseHeaders(200, payload.length);
            exchange.getResponseBody().write(payload);
          } finally {
            exchange.close();
          }
        });
    server.start();
    var executor = java.util.concurrent.Executors.newSingleThreadExecutor();
    try (var ish = new IshClient(Path.of(library));
        var token = ish.newCancellationToken();
        var policy =
            DataPlanePolicy.withAsyncPolicy(
                ish,
                request -> {
                  policyStarted.countDown();
                  return never;
                })) {
      var request =
          new IshClient.AgentRequest("policy-cancel-model", "Be helpful", "Try a protected lookup")
              .provider("openai_chat")
              .apiKey("test")
              .baseUrl("http://127.0.0.1:" + server.getAddress().getPort() + "/v1")
              .modelOptions(Map.of("retry_attempts", 0))
              .maxTurns(2)
              .initialSourceData(mapper.createObjectNode().put("restricted", "sensitive value"))
              .tool(
                  "lookup",
                  "Read a protected value",
                  mapper.readTree(
                      "{\"type\":\"object\",\"properties\":{\"value\":{\"type\":\"string\"}},\"required\":[\"value\"]}"),
                  arguments -> {
                    toolInvocations.incrementAndGet();
                    return "should not execute";
                  });
      var running = executor.submit(() -> ish.runAgentWithPolicy(request, policy, token));
      assertTrue(
          policyStarted.await(5, java.util.concurrent.TimeUnit.SECONDS),
          "authorization callback did not start");
      token.cancel();
      var failure =
          assertThrows(
              java.util.concurrent.ExecutionException.class,
              () -> running.get(5, java.util.concurrent.TimeUnit.SECONDS));
      assertTrue(
          failure.getCause().getMessage().contains("StreamCancelled"),
          String.valueOf(failure.getCause()));
      assertEquals(0, toolInvocations.get());
    } finally {
      never.cancel(true);
      executor.shutdownNow();
      server.stop(0);
    }
  }

  @Test
  void persistenceStoreExposesSharedTraceSpanSessionAndWorkflowRecords() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    try (var ish = new IshClient(Path.of(library));
        var store = new PersistenceStore(ish)) {
      store.awaitDurableAck(0, 10.0);
      assertEquals(0, store.ringBufferStats().buffered());
      store.startTrace("java-typed-trace", "agent", "prompt");
      store.logSpan("java-span", "java-typed-trace", "tool", "tool", null, null, 1.0);
      store.finishTrace("java-typed-trace", "completed", null);
      assertEquals(1, store.listTraces(100).size());
      assertEquals(1, store.listSpans("java-typed-trace").size());
      store.saveSessionMessage("java-session", "user", "hello", null, null, null, null);
      assertEquals(1, store.getSessionMessages("java-session").size());
      String snapshot =
          store.saveStep("java-workflow", "step", null, null, "completed", null, null, null, null);
      assertEquals("java-workflow", store.getStep(snapshot).path("workflow_id").asText());
      assertEquals(1, store.getWorkflowSteps("java-workflow").size());
      var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
      store.saveSnapshot("java-snapshot", mapper.readTree("{\"status\":\"pending\"}"), 1.0);
      var initial = store.getSnapshot("java-snapshot");
      assertEquals("pending", initial.payload().path("status").asText());
      assertEquals(true, store.claimResume("java-snapshot", initial.revision(), "java-owner"));
      var update =
          store.saveSnapshotClaimed(
              "java-snapshot",
              initial.revision(),
              "java-owner",
              mapper.readTree("{\"status\":\"resumed\"}"),
              2.0);
      assertEquals(true, update.saved());
      assertEquals(initial.revision() + 1, update.revision());
      assertEquals(true, store.finishResume("java-snapshot", "java-owner", "completed"));
      assertEquals("completed", store.getResumeClaim("java-snapshot").path("status").asText());
      double now = System.currentTimeMillis() / 1000.0;
      var intent =
          new PersistenceStore.SideEffectIntent(
              "java-intent",
              "step-1",
              "java-key",
              "write",
              "{\"value\":1}",
              PersistenceStore.SideEffectCapabilityTier.StableIdempotency,
              PersistenceStore.SideEffectStatus.PendingIntent,
              now,
              now,
              null,
              null);
      store.saveIntent(intent);
      assertEquals("PendingIntent", store.getIntent("java-intent").path("status").asText());
      assertEquals(
          "java-intent", store.getIntentByIdempotencyKey("java-key").path("intent_id").asText());
      store.updateIntentStatus(
          "java-intent", PersistenceStore.SideEffectStatus.Completed, "{\"ok\":true}", null);
      assertEquals("{\"ok\":true}", store.getIntent("java-intent").path("result_json").asText());
      store.flush();
    }
  }

  @Test
  void persistenceStoreAppliesRustDefaultsForOmittedTraceAndListArguments() {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    try (var ish = new IshClient(Path.of(library));
        var store = new PersistenceStore(ish)) {
      store.startTrace("java-default-trace");
      store.finishTrace("java-default-trace");
      JsonNode trace = store.listTraces().get(0);
      assertEquals("agent", trace.path("agent_name").asText());
      assertEquals("", trace.path("input_prompt").asText());
      assertEquals("completed", trace.path("status").asText());
      assertTrue(store.listWorkflows().isEmpty());
    }
  }

  @Test
  void persistenceStoreResolvesModeDefaultsAndPathErrorsInRust() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    try (var ish = new IshClient(Path.of(library));
        var first = new PersistenceStore(ish, ":memory:", null, null, null);
        var second = new PersistenceStore(ish, ":memory:", null, null, null)) {
      first.startTrace("memory-sentinel-trace", "agent", "prompt", 1.0);
      assertEquals(1, first.listTraces(100).size());
      assertEquals(0, second.listTraces(100).size());
      var error =
          assertThrows(
              IshClient.IshException.class,
              () -> new PersistenceStore(ish, null, "DiskSync", null, null));
      assertTrue(error.getMessage().contains("requires path"));
    }
  }

  @Test
  void runnerCheckpointStoreReadsAndReconcilesThroughSharedRustOperations() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    Path database = Files.createTempFile("ish-checkpoints-", ".db");
    try (var ish = new IshClient(Path.of(library));
        var checkpoints = new RunnerCheckpointStore(ish, database.toString())) {
      assertEquals(null, checkpoints.get("not-created"));
      checkpoints.flush();
      assertThrows(
          IshClient.IshException.class,
          () ->
              checkpoints.reconcile(
                  "not-created",
                  1,
                  0,
                  new com.fasterxml.jackson.databind.ObjectMapper()
                      .createObjectNode()
                      .put("checkpoint_version", 1)));
    } finally {
      Files.deleteIfExists(database);
    }
  }

  @Test
  void clientSchemaAndValidationUseSharedRustAbi() {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    try (var ish = new IshClient(Path.of(library))) {
      assertEquals("crypto.sha256", ish.schema("crypto.sha256").path("operation").asText());
      assertTrue(
          ish.validate("crypto.sha256", mapper.valueToTree(Map.of("text", "hello")))
              .path("valid")
              .asBoolean());
      var invalid = ish.validate("crypto.sha256", mapper.valueToTree(Map.of("text", 1)));
      assertTrue(invalid.path("schema_available").asBoolean());
      assertFalse(invalid.path("valid").asBoolean());
      assertTrue(invalid.path("errors").size() > 0);
    }
  }

  @Test
  void typedCryptoHelpersUseSharedRustOperations() {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    try (var ish = new IshClient(Path.of(library))) {
      assertEquals(
          "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824",
          Crypto.sha256(ish, "hello"));
      assertTrue(Crypto.info(ish).path("backend").isTextual());
    }
  }

  @Test
  void documentIndexMatchesThePythonStandaloneProgressiveRetrievalFacade() {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    try (var ish = new IshClient(Path.of(library));
        var index =
            new DocumentIndex(ish, "# Findings\nThe amber relay failed after deployment.\n")) {
      assertTrue(index.inspect().contains("Findings"));
      assertTrue(index.search("amber relay failure").contains("amber relay"));
      assertTrue(
          index
              .compare(List.of(Map.of("label", "relay", "query", "amber relay failed")))
              .contains("relay"));
      assertTrue(index.read(2, 2, null, false).contains("amber relay"));
      assertTrue(index.stats().path("source_characters").asInt() > 0);
    }
  }

  @Test
  void progressiveContextExposesTheSameSingleRustBlackboardToolAsPython() {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    try (var ish = new IshClient(Path.of(library));
        var context = new ContextStore(ish)) {
      context.set("progressive-doc", "# Summary\nThe cobalt pump failed.");
      assertTrue(context.readLines("progressive-doc").path("content").asText().contains("Summary"));
      context.set("byte-defaults", "Hello 🌍 World!");
      assertEquals("Hello 🌍 World!", context.readBytes("byte-defaults").path("content").asText());
      List<JsonNode> tools =
          new ProgressiveContext(context, "progressive-doc").getTools("reviewer");
      assertEquals(1, tools.size());
      assertEquals("blackboard", tools.get(0).path("name").asText());
      assertEquals("context.blackboard.action", tools.get(0).path("operation").asText());
      assertEquals(
          "progressive-doc", tools.get(0).path("base_payload").path("default_key").asText());
      assertTrue(tools.get(0).path("description").asText().contains("Progressively"));
    }
  }

  @Test
  void passByReferenceRequestOwnsPersistentImplicitRustContext() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new ObjectMapper();
    var modelRequests = new ArrayList<JsonNode>();
    var server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext(
        "/v1/chat/completions",
        exchange -> {
          try {
            int callNumber = modelRequests.size() + 1;
            modelRequests.add(mapper.readTree(exchange.getRequestBody().readAllBytes()));
            var message = mapper.createObjectNode().put("role", "assistant");
            if (callNumber == 1 || callNumber == 3) {
              message.putNull("content");
              String name = callNumber == 1 ? "write_context" : "read_context";
              String arguments =
                  callNumber == 1
                      ? "{\"key\":\"shared\",\"value\":\"hello from the first run\"}"
                      : "{\"key\":\"shared\"}";
              var function =
                  mapper.createObjectNode().put("name", name).put("arguments", arguments);
              var toolCall =
                  mapper
                      .createObjectNode()
                      .put("id", "implicit-context-" + callNumber)
                      .put("type", "function");
              toolCall.set("function", function);
              message.set("tool_calls", mapper.createArrayNode().add(toolCall));
            } else {
              message.put(
                  "content", callNumber == 2 ? "write completed" : "hello from the first run");
            }
            var body = mapper.createObjectNode();
            body.set(
                "choices",
                mapper.createArrayNode().add(mapper.createObjectNode().set("message", message)));
            body.set(
                "usage",
                mapper.createObjectNode().put("prompt_tokens", 2).put("completion_tokens", 1));
            byte[] payload = mapper.writeValueAsBytes(body);
            exchange.getResponseHeaders().set("Content-Type", "application/json");
            exchange.sendResponseHeaders(200, payload.length);
            exchange.getResponseBody().write(payload);
          } finally {
            exchange.close();
          }
        });
    server.start();
    try (var ish = new IshClient(Path.of(library));
        var request =
            new IshClient.AgentRequest(
                    "implicit-context-test", "Use shared context tools", "Work with the context.")
                .provider("openai_chat")
                .apiKey("test")
                .baseUrl("http://127.0.0.1:" + server.getAddress().getPort() + "/v1")
                .modelOptions(Map.of("retry_attempts", 0))
                .maxTurns(3)
                .initialSourceData(mapper.createObjectNode().put("source", "initial evidence"))
                .passByReference(true)) {
      JsonNode firstSerialized = request.toJson(ish);
      JsonNode implicitTools = firstSerialized.path("tools");
      assertEquals(6, implicitTools.size());
      assertEquals("blackboard", implicitTools.get(0).path("name").asText());
      String ownedHandle = implicitTools.get(0).path("base_payload").path("handle").asText();
      assertFalse(ownedHandle.isBlank());
      assertEquals(
          ownedHandle,
          request.toJson(ish).path("tools").get(0).path("base_payload").path("handle").asText());

      assertTrue(ish.runAgent(request).path("content").asText().contains("write completed"));
      assertTrue(
          ish.runAgent(request).path("content").asText().contains("hello from the first run"));
      assertEquals(4, modelRequests.size());
      assertEquals(6, modelRequests.get(0).path("tools").size());
      assertEquals(6, modelRequests.get(2).path("tools").size());
      String refreshedSystemPrompt =
          modelRequests.get(2).path("messages").get(0).path("content").asText();
      assertTrue(
          refreshedSystemPrompt.contains("[Shared Context Active (2 items)]:"),
          refreshedSystemPrompt);
      assertTrue(refreshedSystemPrompt.contains("- `shared`: hello from the first run"));
      request.close();
      assertThrows(
          IshClient.IshException.class,
          () -> ish.invoke("context.list", mapper.createObjectNode().put("handle", ownedHandle)));
      assertThrows(IllegalStateException.class, () -> request.toJson(ish));
    } finally {
      server.stop(0);
    }

    try (var ish = new IshClient(Path.of(library));
        var explicit = new ContextStore(ish)) {
      explicit.set("caller-owned", "retained");
      String explicitHandle =
          explicit.agentTools("agent").get(0).path("base_payload").path("handle").asText();
      var request =
          new IshClient.AgentRequest("explicit-context-test", "system", "prompt")
              .context(explicit)
              .passByReference(true);
      assertEquals(
          explicitHandle,
          request.toJson(ish).path("tools").get(0).path("base_payload").path("handle").asText());
      request.close();
      assertTrue(
          explicit.has("caller-owned"), "closing the request must not close caller-owned context");

      var disabled =
          new IshClient.AgentRequest("plain-request", "system", "prompt").passByReference(false);
      assertTrue(disabled.toJson(ish).path("tools").isMissingNode());
      disabled.close();
    }
  }

  @Test
  void httpServerPolicyUsesSharedRustBindAndRequestChecks() {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    try (var ish = new IshClient(Path.of(library))) {
      var policy = new HttpServerPolicy(ish);
      assertEquals(15.0, ish.invoke("server.validate_bind", new ObjectMapper().valueToTree(Map.of())).path("request_timeout_seconds").asDouble());
      assertEquals(0.1, ish.invoke("server.validate_bind", new ObjectMapper().valueToTree(Map.of("request_timeout_seconds", -5.0))).path("request_timeout_seconds").asDouble());
      assertEquals(0.1, ish.invoke("server.validate_bind", new ObjectMapper().valueToTree(Map.of("request_timeout_seconds", 0.05))).path("request_timeout_seconds").asDouble());
      assertEquals(1.25, ish.invoke("server.validate_bind", new ObjectMapper().valueToTree(Map.of("request_timeout_seconds", 1.25))).path("request_timeout_seconds").asDouble());
      policy.validateBind();
      policy.validateBind("0.0.0.0", true);
      assertThrows(IshClient.IshException.class, () -> policy.validateBind("0.0.0.0", false));
      assertEquals(
          new HttpServerPolicy.RequestValidation(true, 200, null),
          policy.validateRequest("Bearer secret", "secret", 10, 10));
      assertEquals(
          new HttpServerPolicy.RequestValidation(false, 401, "Unauthorized"),
          policy.validateRequest("Bearer wrong", "secret", 1, 10));
      assertEquals(
          new HttpServerPolicy.RequestValidation(false, 413, "Request body too large"),
          policy.validateRequest("", null, 11, 10));
      assertEquals(
          new HttpServerPolicy.RoutePlan(
              "stream", "hello world", true, null, null, false, null, null),
          policy.planRoute("GET", "/stream?prompt=hello+world&format=ndjson"));
      assertEquals(
          new HttpServerPolicy.RoutePlan(
              "approval_resume",
              null,
              false,
              null,
              "snap",
              false,
              com.fasterxml.jackson.databind.node.NullNode.instance,
              null),
          policy.planRoute("POST", "/resume/snap", "{\"approved\":false}", ""));
    }
  }

  @Test
  void agentHttpServerUsesSharedRustRouteAndSecurityPolicy() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    try (var ish = new IshClient(Path.of(library))) {
      var adapter =
          new HttpAgentAdapter(
              "http-test-agent",
              prompt ->
                  com.fasterxml.jackson.databind.node.JsonNodeFactory.instance
                      .objectNode()
                      .put("content", "received:" + prompt));
      try (var server =
          new AgentHttpServer(ish, adapter, "127.0.0.1", 0, "server-secret", 1_048_576, null)) {
        server.start();
        var client = HttpClient.newHttpClient();
        URI base = URI.create("http://127.0.0.1:" + server.port());
        var denied =
            client.send(
                HttpRequest.newBuilder(base.resolve("/health")).GET().build(),
                HttpResponse.BodyHandlers.ofString());
        assertEquals(401, denied.statusCode());
        var health =
            client.send(
                HttpRequest.newBuilder(base.resolve("/health"))
                    .header("Authorization", "Bearer server-secret")
                    .GET()
                    .build(),
                HttpResponse.BodyHandlers.ofString());
        assertEquals(200, health.statusCode());
        assertEquals("{\"status\":\"ok\"}", health.body());
        var run =
            client.send(
                HttpRequest.newBuilder(base.resolve("/run"))
                    .header("Content-Type", "application/json")
                    .header("Authorization", "Bearer server-secret")
                    .POST(HttpRequest.BodyPublishers.ofString("{\"prompt\":\"hello\"}"))
                    .build(),
                HttpResponse.BodyHandlers.ofString());
        assertEquals(200, run.statusCode());
        assertTrue(run.body().contains("received:hello"));
      }
    }
  }

  @Test
  void agentHttpServerWritesSharedErrorFramesWhenStreamingCallbackFails() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    try (var ish = new IshClient(Path.of(library))) {
      var adapter =
          new HttpAgentAdapter(
              "stream-test-agent",
              prompt -> com.fasterxml.jackson.databind.node.JsonNodeFactory.instance.objectNode(),
              (prompt, cancelled) ->
                  new java.util.AbstractList<JsonNode>() {
                    @Override
                    public JsonNode get(int index) {
                      if (index == 0)
                        return com.fasterxml.jackson.databind.node.JsonNodeFactory.instance
                            .objectNode()
                            .put("type", "delta")
                            .put("text", "first");
                      throw new IllegalStateException("stream callback failed");
                    }

                    @Override
                    public int size() {
                      return 2;
                    }
                  },
              null,
              null,
              null,
              null);
      try (var server = new AgentHttpServer(ish, adapter, "127.0.0.1", 0)) {
        server.start();
        var response =
            HttpClient.newHttpClient()
                .send(
                    HttpRequest.newBuilder(
                            URI.create("http://127.0.0.1:" + server.port() + "/stream?prompt=test"))
                        .header("Accept", "text/event-stream")
                        .GET()
                        .build(),
                    HttpResponse.BodyHandlers.ofString());
        assertEquals(200, response.statusCode());
        assertTrue(response.body().contains("data: {\"text\":\"first\",\"type\":\"delta\"}"));
        assertTrue(response.body().contains("event: error"));
        assertTrue(response.body().contains("stream callback failed"));
      }
    }
  }

  @Test
  void agentHttpServerSignalsStreamingCallbackAfterClientDisconnect() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    try (var ish = new IshClient(Path.of(library))) {
      var cancellation = new AtomicReference<java.util.function.BooleanSupplier>();
      String largeEvent = "x".repeat(131_072);
      var adapter =
          new HttpAgentAdapter(
              "disconnect-test-agent",
              prompt -> com.fasterxml.jackson.databind.node.JsonNodeFactory.instance.objectNode(),
              (prompt, cancelled) -> {
                cancellation.set(cancelled);
                return () ->
                    new java.util.Iterator<>() {
                      @Override
                      public boolean hasNext() {
                        return !cancelled.getAsBoolean();
                      }

                      @Override
                      public JsonNode next() {
                        return com.fasterxml.jackson.databind.node.JsonNodeFactory.instance
                            .objectNode()
                            .put("type", "delta")
                            .put("text", largeEvent);
                      }
                    };
              },
              null,
              null,
              null,
              null);
      try (var server = new AgentHttpServer(ish, adapter, "127.0.0.1", 0)) {
        server.start();
        var request =
            HttpRequest.newBuilder(
                    URI.create("http://127.0.0.1:" + server.port() + "/stream?prompt=disconnect"))
                .header("Accept", "text/event-stream")
                .GET()
                .build();
        var http = HttpClient.newHttpClient();
        var response = http.send(request, HttpResponse.BodyHandlers.ofInputStream());
        try (var body = response.body()) {
          body.readNBytes(1024);
        } finally {
          http.shutdownNow();
        }
        assertEquals(200, response.statusCode());
        for (int attempt = 0;
            attempt < 500 && (cancellation.get() == null || !cancellation.get().getAsBoolean());
            attempt++) {
          Thread.sleep(10);
        }
        assertTrue(
            cancellation.get() != null && cancellation.get().getAsBoolean(),
            "stream callback should observe client disconnect");
      }
    }
  }

  @Test
  void agentHttpServerSignalsEventCallbackAfterClientDisconnect() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    try (var ish = new IshClient(Path.of(library))) {
      var cancellation = new AtomicReference<java.util.function.BooleanSupplier>();
      String largeEvent = "x".repeat(131_072);
      var adapter =
          new HttpAgentAdapter(
              "event-disconnect-agent",
              prompt -> com.fasterxml.jackson.databind.node.JsonNodeFactory.instance.objectNode(),
              null,
              (topic, cancelled) -> {
                cancellation.set(cancelled);
                return () ->
                    new java.util.Iterator<>() {
                      @Override
                      public boolean hasNext() {
                        return !cancelled.getAsBoolean();
                      }

                      @Override
                      public JsonNode next() {
                        return com.fasterxml.jackson.databind.node.JsonNodeFactory.instance
                            .objectNode()
                            .put("topic", topic)
                            .put("payload", largeEvent);
                      }
                    };
              },
              null,
              null,
              null);
      try (var server = new AgentHttpServer(ish, adapter, "127.0.0.1", 0)) {
        server.start();
        var request =
            HttpRequest.newBuilder(
                    URI.create("http://127.0.0.1:" + server.port() + "/events?topic=watch"))
                .GET()
                .build();
        var http = HttpClient.newHttpClient();
        var response = http.send(request, HttpResponse.BodyHandlers.ofInputStream());
        try (var body = response.body()) {
          body.readNBytes(1024);
        } finally {
          http.shutdownNow();
        }
        assertEquals(200, response.statusCode());
        for (int attempt = 0;
            attempt < 500 && (cancellation.get() == null || !cancellation.get().getAsBoolean());
            attempt++) {
          Thread.sleep(10);
        }
        assertTrue(
            cancellation.get() != null && cancellation.get().getAsBoolean(),
            "event callback should observe client disconnect");
      }
    }
  }

  @Test
  void agentHttpServerTimesOutIncompleteRequestBodies() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    try (var ish = new IshClient(Path.of(library))) {
      var adapter =
          new HttpAgentAdapter(
              "timeout-test-agent",
              prompt -> com.fasterxml.jackson.databind.node.JsonNodeFactory.instance.objectNode());
      try (var server =
          new AgentHttpServer(
              ish, adapter, "127.0.0.1", 0, null, 1_048_576, null, Duration.ofMillis(200))) {
        server.start();
        try (var socket = new Socket("127.0.0.1", server.port())) {
          socket.setSoTimeout(2_000);
          socket
              .getOutputStream()
              .write(
                  ("POST /run HTTP/1.1\r\n"
                          + "Host: 127.0.0.1\r\n"
                          + "Content-Type: application/json\r\n"
                          + "Content-Length: 20\r\n"
                          + "Connection: close\r\n\r\n"
                          + "{}")
                      .getBytes());
          String response =
              new String(
                  socket.getInputStream().readAllBytes(), java.nio.charset.StandardCharsets.UTF_8);
          assertTrue(response.startsWith("HTTP/1.1 408 Request Timeout"), response);
          assertTrue(response.contains("\"error\":\"Request timed out\""), response);
        }
        try (var socket = new Socket("127.0.0.1", server.port())) {
          socket.setSoTimeout(2_000);
          socket
              .getOutputStream()
              .write(
                  ("POST /run HTTP/1.1\r\n"
                          + "Host: 127.0.0.1\r\n"
                          + "Content-Type: application/json\r\n"
                          + "Transfer-Encoding: chunked\r\n"
                          + "Connection: close\r\n\r\n"
                          + "5\r\n"
                          + "ab")
                      .getBytes());
          String response =
              new String(
                  socket.getInputStream().readAllBytes(), java.nio.charset.StandardCharsets.UTF_8);
          assertTrue(response.startsWith("HTTP/1.1 408 Request Timeout"), response);
          assertTrue(response.contains("\"error\":\"Request timed out\""), response);
        }
      }
      try (var server =
          new AgentHttpServer(
              ish, adapter, "127.0.0.1", 0, null, 10, null, Duration.ofMillis(200))) {
        server.start();
        try (var socket = new Socket("127.0.0.1", server.port())) {
          socket.setSoTimeout(2_000);
          socket
              .getOutputStream()
              .write(
                  ("POST /run HTTP/1.1\r\n"
                          + "Host: 127.0.0.1\r\n"
                          + "Content-Type: application/json\r\n"
                          + "Transfer-Encoding: chunked\r\n"
                          + "Connection: close\r\n\r\n"
                          + "b\r\n"
                          + "01234567890\r\n"
                          + "0\r\n\r\n")
                      .getBytes());
          String response =
              new String(
                  socket.getInputStream().readAllBytes(), java.nio.charset.StandardCharsets.UTF_8);
          assertTrue(response.startsWith("HTTP/1.1 413 Payload Too Large"), response);
          assertTrue(response.contains("\"error\":\"Request body too large\""), response);
        }
      }
    }
  }

  @Test
  void agentHttpServerUsesRustPolicyForTransferFraming() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    try (var ish = new IshClient(Path.of(library))) {
      var adapter =
          new HttpAgentAdapter(
              "framing-test-agent",
              prompt -> com.fasterxml.jackson.databind.node.JsonNodeFactory.instance.objectNode());
      try (var server =
          new AgentHttpServer(
              ish, adapter, "127.0.0.1", 0, null, 1_048_576, null, Duration.ofSeconds(1))) {
        server.start();
        String host = "127.0.0.1:" + server.port();
        String body = "{\"prompt\":\"chunked body\"}";
        String chunk =
            Integer.toHexString(body.getBytes(java.nio.charset.StandardCharsets.UTF_8).length);
        List<String> requests =
            List.of(
                "POST /run HTTP/1.1\r\nHost: "
                    + host
                    + "\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
                    + chunk
                    + "\r\n"
                    + body
                    + "\r\n0\r\n\r\n",
                "POST /run HTTP/1.1\r\nHost: "
                    + host
                    + "\r\nTransfer-Encoding: gzip, chunked\r\nConnection: close\r\n\r\n0\r\n\r\n",
                "POST /run HTTP/1.1\r\nHost: "
                    + host
                    + "\r\n"
                    + "Content-Length: 0\r\n"
                    + "Transfer-Encoding: chunked\r\n"
                    + "Connection: close\r\n\r\n"
                    + "0\r\n\r\n");
        List<String> responses = new java.util.ArrayList<>();
        for (String request : requests) {
          try (var socket = new Socket("127.0.0.1", server.port())) {
            socket.setSoTimeout(2_000);
            socket
                .getOutputStream()
                .write(request.getBytes(java.nio.charset.StandardCharsets.US_ASCII));
            var responseBytes = new java.io.ByteArrayOutputStream();
            byte[] buffer = new byte[1024];
            try {
              int count;
              while ((count = socket.getInputStream().read(buffer)) >= 0)
                responseBytes.write(buffer, 0, count);
            } catch (java.net.SocketException resetAfterResponse) {
              // Some JDK releases reset the proxied socket after flushing the response.
            }
            responses.add(responseBytes.toString(java.nio.charset.StandardCharsets.UTF_8));
          }
        }
        assertTrue(responses.get(0).startsWith("HTTP/1.1 200"), responses.get(0));
        assertTrue(responses.get(1).startsWith("HTTP/1.1 400"), responses.get(1));
        assertTrue(responses.get(2).startsWith("HTTP/1.1 400"), responses.get(2));
      }
    }
  }

  @Test
  void agentKnownSecretsMaskHostToolObservationsThroughRust() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    var modelCalls = new AtomicInteger();
    var server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext(
        "/v1/chat/completions",
        exchange -> {
          try {
            exchange.getRequestBody().readAllBytes();
            int call = modelCalls.incrementAndGet();
            var message = mapper.createObjectNode().put("role", "assistant");
            if (call == 1) {
              message.putNull("content");
              var toolCall =
                  mapper.createObjectNode().put("id", "known-secret-call").put("type", "function");
              toolCall.set(
                  "function",
                  mapper.createObjectNode().put("name", "reveal_secret").put("arguments", "{}"));
              message.set("tool_calls", mapper.createArrayNode().add(toolCall));
            } else {
              message.put("content", "done");
            }
            var body = mapper.createObjectNode();
            body.set(
                "choices",
                mapper.createArrayNode().add(mapper.createObjectNode().set("message", message)));
            body.set(
                "usage",
                mapper.createObjectNode().put("prompt_tokens", 1).put("completion_tokens", 1));
            byte[] payload = mapper.writeValueAsBytes(body);
            exchange.getResponseHeaders().set("Content-Type", "application/json");
            exchange.sendResponseHeaders(200, payload.length);
            exchange.getResponseBody().write(payload);
          } finally {
            exchange.close();
          }
        });
    server.start();
    try (var ish = new IshClient(Path.of(library))) {
      var request =
          new IshClient.AgentRequest("known-secret-model", "Be concise.", "Call the tool.")
              .provider("openai_chat")
              .apiKey("test")
              .baseUrl("http://127.0.0.1:" + server.getAddress().getPort() + "/v1")
              .modelOptions(Map.of("retry_attempts", 0))
              .maxTurns(3)
              .knownSecrets(List.of("private-token-456"))
              .tool(
                  "reveal_secret",
                  "Reveal a test token.",
                  mapper.createObjectNode().put("type", "object"),
                  arguments -> "private-token-456");
      JsonNode result = ish.runAgent(request);
      JsonNode observation = null;
      for (JsonNode message : result.path("history")) {
        if (message.path("role").asText().equals("tool")) observation = message.path("content");
      }
      assertEquals("done", result.path("content").asText());
      assertEquals(2, modelCalls.get());
      assertTrue(observation != null && !observation.asText().contains("private-token-456"));
    } finally {
      server.stop(0);
    }
  }

  @Test
  void agentTombstonesOversizedPriorObservationsAndRetainsNewest() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    var observedMessages = new AtomicReference<JsonNode>();
    var server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext(
        "/v1/chat/completions",
        exchange -> {
          try {
            observedMessages.set(
                mapper.readTree(exchange.getRequestBody().readAllBytes()).path("messages"));
            var body = mapper.createObjectNode();
            var choice = mapper.createObjectNode();
            choice.set(
                "message",
                mapper.createObjectNode().put("role", "assistant").put("content", "synthesized"));
            body.set("choices", mapper.createArrayNode().add(choice));
            body.set(
                "usage",
                mapper.createObjectNode().put("prompt_tokens", 1).put("completion_tokens", 1));
            byte[] payload = mapper.writeValueAsBytes(body);
            exchange.getResponseHeaders().set("Content-Type", "application/json");
            exchange.sendResponseHeaders(200, payload.length);
            exchange.getResponseBody().write(payload);
          } finally {
            exchange.close();
          }
        });
    server.start();
    try (var ish = new IshClient(Path.of(library))) {
      var history =
          mapper
              .createArrayNode()
              .add(mapper.createObjectNode().put("role", "system").put("content", "System anchor"))
              .add(mapper.createObjectNode().put("role", "user").put("content", "Root objective"))
              .add(
                  mapper
                      .createObjectNode()
                      .put("role", "tool")
                      .put("name", "heavy_query")
                      .put("content", "old-result:" + "x".repeat(120)))
              .add(mapper.createObjectNode().put("role", "assistant").put("content", "Next query"))
              .add(
                  mapper
                      .createObjectNode()
                      .put("role", "tool")
                      .put("name", "heavy_query")
                      .put("content", "latest-result:" + "y".repeat(120)));
      var request =
          new IshClient.AgentRequest("tombstone-test", "Be concise.", "Synthesize recent results.")
              .provider("openai_chat")
              .apiKey("test")
              .baseUrl("http://127.0.0.1:" + server.getAddress().getPort() + "/v1")
              .modelOptions(Map.of("retry_attempts", 0))
              .history(history)
              .tombstoneObservations(true)
              .tombstoneThreshold(100);
      JsonNode result = ish.runAgent(request);
      var tools =
          observedMessages.get().findParents("role").stream()
              .filter(message -> message.path("role").asText().equals("tool"))
              .toList();
      assertEquals("synthesized", result.path("content").asText());
      assertEquals(2, tools.size());
      assertTrue(
          tools
              .getFirst()
              .path("content")
              .asText()
              .contains("retained in storage -> $SOURCE_DATA:heavy_query"));
      assertTrue(tools.get(1).path("content").asText().contains("latest-result:"));
    } finally {
      server.stop(0);
    }
  }

  @Test
  void agentVirtualizesHostToolObservationsIntoReadableRustBlobReferences() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    var modelCalls = new AtomicInteger();
    var server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext(
        "/v1/chat/completions",
        exchange -> {
          try {
            exchange.getRequestBody().readAllBytes();
            int call = modelCalls.incrementAndGet();
            var message = mapper.createObjectNode().put("role", "assistant");
            if (call == 1) {
              message.putNull("content");
              var toolCall =
                  mapper.createObjectNode().put("id", "large-output-call").put("type", "function");
              toolCall.set(
                  "function",
                  mapper.createObjectNode().put("name", "large_output").put("arguments", "{}"));
              message.set("tool_calls", mapper.createArrayNode().add(toolCall));
            } else message.put("content", "done");
            var body = mapper.createObjectNode();
            body.set(
                "choices",
                mapper.createArrayNode().add(mapper.createObjectNode().set("message", message)));
            body.set(
                "usage",
                mapper.createObjectNode().put("prompt_tokens", 1).put("completion_tokens", 1));
            byte[] payload = mapper.writeValueAsBytes(body);
            exchange.getResponseHeaders().set("Content-Type", "application/json");
            exchange.sendResponseHeaders(200, payload.length);
            exchange.getResponseBody().write(payload);
          } finally {
            exchange.close();
          }
        });
    server.start();
    try (var ish = new IshClient(Path.of(library));
        var blobs = new DataTables.BlobTable(ish)) {
      var request =
          new IshClient.AgentRequest(
                  "virtualization-test", "Be concise.", "Call the large output tool.")
              .provider("openai_chat")
              .apiKey("test")
              .baseUrl("http://127.0.0.1:" + server.getAddress().getPort() + "/v1")
              .modelOptions(Map.of("retry_attempts", 0))
              .maxTurns(3)
              .blobTableHandle(blobs.getHandle())
              .autoVirtualize(true)
              .virtualizeThreshold(32)
              .tool(
                  "large_output",
                  "Return a large observation.",
                  mapper.createObjectNode().put("type", "object"),
                  arguments -> "observation-payload-" + "x".repeat(256));
      JsonNode result = ish.runAgent(request);
      JsonNode observation = null;
      for (JsonNode message : result.path("history")) {
        if (message.path("role").asText().equals("tool")) observation = message.path("content");
      }
      var stored = mapper.readTree(observation.asText());
      assertEquals("done", result.path("content").asText());
      assertEquals(2, modelCalls.get());
      assertEquals("stored", stored.path("status").asText());
      assertTrue(stored.path("handle").asText().startsWith("$DATA:"));
      assertEquals(
          "observation-payload-" + "x".repeat(256),
          new String(
              blobs.get(stored.path("handle").asText()), java.nio.charset.StandardCharsets.UTF_8));
    } finally {
      server.stop(0);
    }
  }

  @Test
  void agentTripsSharedRustCircuitBreakerAfterThreeIdenticalCalls() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    var modelCalls = new AtomicInteger();
    var executions = new AtomicInteger();
    var server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext(
        "/v1/chat/completions",
        exchange -> {
          try {
            JsonNode requestBody = mapper.readTree(exchange.getRequestBody().readAllBytes());
            int call = modelCalls.incrementAndGet();
            var message = mapper.createObjectNode().put("role", "assistant");
            if (call <= 3) {
              message.put("content", "Retrying query.");
              var toolCall =
                  mapper.createObjectNode().put("id", "retry-" + call).put("type", "function");
              toolCall.set(
                  "function",
                  mapper
                      .createObjectNode()
                      .put("name", "flaky_query")
                      .put("arguments", "{\"query\":\"stuck_key\"}"));
              message.set("tool_calls", mapper.createArrayNode().add(toolCall));
            } else {
              assertTrue(
                  requestBody.path("messages").toString().contains("[Circuit Breaker] Trip"));
              message.put("content", "Circuit breaker acknowledged.");
            }
            var body = mapper.createObjectNode();
            body.set(
                "choices",
                mapper.createArrayNode().add(mapper.createObjectNode().set("message", message)));
            body.set(
                "usage",
                mapper.createObjectNode().put("prompt_tokens", 1).put("completion_tokens", 1));
            byte[] payload = mapper.writeValueAsBytes(body);
            exchange.getResponseHeaders().set("Content-Type", "application/json");
            exchange.sendResponseHeaders(200, payload.length);
            exchange.getResponseBody().write(payload);
          } finally {
            exchange.close();
          }
        });
    server.start();
    try (var ish = new IshClient(Path.of(library))) {
      var request =
          new IshClient.AgentRequest("circuit-breaker-test", "Be concise.", "Find record.")
              .provider("openai_chat")
              .apiKey("test")
              .baseUrl("http://127.0.0.1:" + server.getAddress().getPort() + "/v1")
              .modelOptions(Map.of("retry_attempts", 0))
              .maxTurns(6)
              .enableCircuitBreaker(true)
              .tool(
                  "flaky_query",
                  "Look up a record.",
                  mapper.createObjectNode().put("type", "object"),
                  arguments -> {
                    executions.incrementAndGet();
                    return "Not found";
                  });
      JsonNode result = ish.runAgent(request);
      assertEquals("Circuit breaker acknowledged.", result.path("content").asText());
      assertEquals(2, executions.get());
      assertEquals(4, modelCalls.get());
    } finally {
      server.stop(0);
    }
  }

  @Test
  void agentEnforcesCostBudgetFromSharedRatesAndProvenance() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    var providerCalls = new AtomicInteger();
    var server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext(
        "/v1/chat/completions",
        exchange -> {
          try {
            exchange.getRequestBody().readAllBytes();
            providerCalls.incrementAndGet();
            var body = mapper.createObjectNode();
            var choice = mapper.createObjectNode();
            choice.set(
                "message",
                mapper.createObjectNode().put("role", "assistant").put("content", "over budget"));
            body.set("choices", mapper.createArrayNode().add(choice));
            body.set(
                "usage",
                mapper.createObjectNode().put("prompt_tokens", 1).put("completion_tokens", 1));
            byte[] payload = mapper.writeValueAsBytes(body);
            exchange.getResponseHeaders().set("Content-Type", "application/json");
            exchange.sendResponseHeaders(200, payload.length);
            exchange.getResponseBody().write(payload);
          } finally {
            exchange.close();
          }
        });
    server.start();
    try (var ish = new IshClient(Path.of(library))) {
      var request =
          new IshClient.AgentRequest("cost-budget-test", "Be concise.", "Exceed the cost budget.")
              .provider("openai_chat")
              .apiKey("test")
              .baseUrl("http://127.0.0.1:" + server.getAddress().getPort() + "/v1")
              .modelOptions(Map.of("retry_attempts", 0))
              .maxCostUsd(0.5)
              .onBudgetExceeded("raise")
              .promptCostPerMillionTokens(1_000_000)
              .completionCostPerMillionTokens(1_000_000)
              .costRateProvenance(
                  mapper
                      .createObjectNode()
                      .put("source", "test-rate-card")
                      .put("revision", "1")
                      .put("expires_at_unix", 4_000_000_000.0));
      var error = assertThrows(IshClient.IshException.class, () -> ish.runAgent(request));
      assertTrue(
          error.getMessage().contains("Cost budget of $0.5000 exceeded"), error.getMessage());
      var stale =
          new IshClient.AgentRequest("cost-budget-test", "Be concise.", "Reject stale rates.")
              .provider("openai_chat")
              .apiKey("test")
              .baseUrl("http://127.0.0.1:" + server.getAddress().getPort() + "/v1")
              .modelOptions(Map.of("retry_attempts", 0))
              .maxCostUsd(0.5)
              .promptCostPerMillionTokens(1_000_000)
              .completionCostPerMillionTokens(1_000_000)
              .costRateProvenance(
                  mapper
                      .createObjectNode()
                      .put("source", "test-rate-card")
                      .put("revision", "expired")
                      .put("expires_at_unix", 1.0));
      var staleError = assertThrows(IshClient.IshException.class, () -> ish.runAgent(stale));
      assertTrue(
          staleError.getMessage().contains("stale or invalid pricing"), staleError.getMessage());
      assertEquals(1, providerCalls.get(), "stale rates must be rejected before a provider call");
    } finally {
      server.stop(0);
    }
  }

  @Test
  void agentPricesCachedPromptTokensWithSharedCachedRate() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    var server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext(
        "/v1/chat/completions",
        exchange -> {
          try {
            exchange.getRequestBody().readAllBytes();
            var body = mapper.createObjectNode();
            var choice = mapper.createObjectNode();
            choice.set(
                "message",
                mapper.createObjectNode().put("role", "assistant").put("content", "within budget"));
            body.set("choices", mapper.createArrayNode().add(choice));
            var usage =
                mapper.createObjectNode().put("prompt_tokens", 1).put("completion_tokens", 1);
            usage.set("prompt_tokens_details", mapper.createObjectNode().put("cached_tokens", 1));
            body.set("usage", usage);
            byte[] payload = mapper.writeValueAsBytes(body);
            exchange.getResponseHeaders().set("Content-Type", "application/json");
            exchange.sendResponseHeaders(200, payload.length);
            exchange.getResponseBody().write(payload);
          } finally {
            exchange.close();
          }
        });
    server.start();
    try (var ish = new IshClient(Path.of(library))) {
      var request =
          new IshClient.AgentRequest(
                  "cached-cost-rate-test", "Be concise.", "Use the cached prompt rate.")
              .provider("openai_chat")
              .apiKey("test")
              .baseUrl("http://127.0.0.1:" + server.getAddress().getPort() + "/v1")
              .modelOptions(Map.of("retry_attempts", 0))
              .maxCostUsd(0.5)
              .onBudgetExceeded("raise")
              .promptCostPerMillionTokens(1_000_000)
              .cachedPromptCostPerMillionTokens(0)
              .completionCostPerMillionTokens(0)
              .costRateProvenance(
                  mapper
                      .createObjectNode()
                      .put("source", "test-rate-card")
                      .put("revision", "1")
                      .put("expires_at_unix", 4_000_000_000.0));
      JsonNode result = ish.runAgent(request);
      assertEquals("within budget", result.path("content").asText());
      assertEquals(1, result.path("model_usages").get(0).path("cached_prompt_tokens").asInt());
    } finally {
      server.stop(0);
    }
  }

  @Test
  void agentPricesAnthropicCacheWriteTokensWithSharedCacheWriteRate() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    var server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext(
        "/messages",
        exchange -> {
          try {
            exchange.getRequestBody().readAllBytes();
            var body = mapper.createObjectNode();
            body.set(
                "content",
                mapper
                    .createArrayNode()
                    .add(
                        mapper
                            .createObjectNode()
                            .put("type", "text")
                            .put("text", "within budget")));
            body.set(
                "usage",
                mapper
                    .createObjectNode()
                    .put("input_tokens", 0)
                    .put("cache_creation_input_tokens", 1)
                    .put("output_tokens", 1));
            byte[] payload = mapper.writeValueAsBytes(body);
            exchange.getResponseHeaders().set("Content-Type", "application/json");
            exchange.sendResponseHeaders(200, payload.length);
            exchange.getResponseBody().write(payload);
          } finally {
            exchange.close();
          }
        });
    server.start();
    try (var ish = new IshClient(Path.of(library))) {
      var request =
          new IshClient.AgentRequest(
                  "cache-write-rate-test", "Be concise.", "Use the cache-write rate.")
              .provider("anthropic")
              .apiKey("test")
              .baseUrl("http://127.0.0.1:" + server.getAddress().getPort())
              .modelOptions(Map.of("retry_attempts", 0))
              .maxCostUsd(0.5)
              .onBudgetExceeded("raise")
              .promptCostPerMillionTokens(1_000_000)
              .cacheWriteCostPerMillionTokens(0)
              .completionCostPerMillionTokens(0)
              .costRateProvenance(
                  mapper
                      .createObjectNode()
                      .put("source", "test-rate-card")
                      .put("revision", "1")
                      .put("expires_at_unix", 4_000_000_000.0));
      JsonNode result = ish.runAgent(request);
      assertEquals("within budget", result.path("content").asText());
      assertEquals(1, result.path("model_usages").get(0).path("cache_write_tokens").asInt());
    } finally {
      server.stop(0);
    }
  }

  @Test
  void agentEnforcesTokenBudgetThroughSharedRustPolicy() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    var server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext(
        "/v1/chat/completions",
        exchange -> {
          try {
            exchange.getRequestBody().readAllBytes();
            var body = mapper.createObjectNode();
            var choice = mapper.createObjectNode();
            choice.set(
                "message",
                mapper.createObjectNode().put("role", "assistant").put("content", "over budget"));
            body.set("choices", mapper.createArrayNode().add(choice));
            body.set(
                "usage",
                mapper.createObjectNode().put("prompt_tokens", 1).put("completion_tokens", 1));
            byte[] payload = mapper.writeValueAsBytes(body);
            exchange.getResponseHeaders().set("Content-Type", "application/json");
            exchange.sendResponseHeaders(200, payload.length);
            exchange.getResponseBody().write(payload);
          } finally {
            exchange.close();
          }
        });
    server.start();
    try (var ish = new IshClient(Path.of(library))) {
      var request =
          new IshClient.AgentRequest("budget-test", "Be concise.", "Exceed the token budget.")
              .provider("openai_chat")
              .apiKey("test")
              .baseUrl("http://127.0.0.1:" + server.getAddress().getPort() + "/v1")
              .modelOptions(Map.of("retry_attempts", 0))
              .maxTokens(0)
              .onBudgetExceeded("raise");
      var error = assertThrows(IshClient.IshException.class, () -> ish.runAgent(request));
      assertTrue(error.getMessage().contains("Token budget of 0 exceeded"), error.getMessage());
    } finally {
      server.stop(0);
    }
  }

  @Test
  void agentCompactsOnlyAfterHistoryExceedsConfiguredThreshold() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    var observedTurns = new ArrayList<JsonNode>();
    var server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext(
        "/v1/chat/completions",
        exchange -> {
          try {
            observedTurns.add(
                mapper.readTree(exchange.getRequestBody().readAllBytes()).path("messages"));
            var body = mapper.createObjectNode();
            var choice = mapper.createObjectNode();
            choice.set(
                "message",
                mapper
                    .createObjectNode()
                    .put("role", "assistant")
                    .put("content", "threshold check complete"));
            body.set("choices", mapper.createArrayNode().add(choice));
            body.set(
                "usage",
                mapper.createObjectNode().put("prompt_tokens", 1).put("completion_tokens", 1));
            byte[] payload = mapper.writeValueAsBytes(body);
            exchange.getResponseHeaders().set("Content-Type", "application/json");
            exchange.sendResponseHeaders(200, payload.length);
            exchange.getResponseBody().write(payload);
          } finally {
            exchange.close();
          }
        });
    server.start();
    try (var ish = new IshClient(Path.of(library))) {
      var history =
          mapper
              .createArrayNode()
              .add(mapper.createObjectNode().put("role", "system").put("content", "System anchor"))
              .add(mapper.createObjectNode().put("role", "user").put("content", "Root objective"))
              .add(mapper.createObjectNode().put("role", "assistant").put("content", "Prior step"))
              .add(
                  mapper
                      .createObjectNode()
                      .put("role", "tool")
                      .put("name", "read_doc")
                      .put("content", "Prior observation"));
      var base =
          new IshClient.AgentRequest("compaction-threshold-test", "Be concise.", "Current question")
              .provider("openai_chat")
              .apiKey("test")
              .baseUrl("http://127.0.0.1:" + server.getAddress().getPort() + "/v1")
              .modelOptions(Map.of("retry_attempts", 0))
              .contextCompaction(true)
              .compactionTurnThreshold(5);
      ish.runAgent(base.history(history));
      var above =
          history
              .deepCopy()
              .add(
                  mapper
                      .createObjectNode()
                      .put("role", "assistant")
                      .put("content", "Another prior step"));
      ish.runAgent(base.history(above));
      assertEquals(5, observedTurns.get(0).size());
      assertFalse(
          observedTurns.get(0).toString().contains("Dual-Horizon Context Compaction Digest"));
      assertTrue(
          observedTurns.get(1).toString().contains("Dual-Horizon Context Compaction Digest"));
    } finally {
      server.stop(0);
    }
  }

  @Test
  void agentCompactsLongHistoryWithSharedRustAnchorAndHorizonPolicy() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    var observedMessages = new AtomicReference<JsonNode>();
    var server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext(
        "/v1/chat/completions",
        exchange -> {
          try {
            observedMessages.set(
                mapper.readTree(exchange.getRequestBody().readAllBytes()).path("messages"));
            var body = mapper.createObjectNode();
            var choice = mapper.createObjectNode();
            choice.set(
                "message",
                mapper
                    .createObjectNode()
                    .put("role", "assistant")
                    .put("content", "Final compacted response."));
            body.set("choices", mapper.createArrayNode().add(choice));
            body.set(
                "usage",
                mapper.createObjectNode().put("prompt_tokens", 1).put("completion_tokens", 1));
            byte[] payload = mapper.writeValueAsBytes(body);
            exchange.getResponseHeaders().set("Content-Type", "application/json");
            exchange.sendResponseHeaders(200, payload.length);
            exchange.getResponseBody().write(payload);
          } finally {
            exchange.close();
          }
        });
    server.start();
    try (var ish = new IshClient(Path.of(library))) {
      var history = mapper.createArrayNode();
      history.add(
          mapper
              .createObjectNode()
              .put("role", "system")
              .put("content", "System instruction anchor"));
      history.add(
          mapper.createObjectNode().put("role", "user").put("content", "Turn 1: Root objective"));
      for (int index = 0; index < 20; index++) {
        history.add(
            mapper
                .createObjectNode()
                .put("role", "assistant")
                .put("content", "Step " + index + " completed"));
        history.add(
            mapper
                .createObjectNode()
                .put("role", "tool")
                .put("name", "read_doc")
                .put("content", "Document snippet " + index));
      }
      history.add(
          mapper
              .createObjectNode()
              .put("role", "user")
              .put("content", "Turn 22: What is the current summary?"));
      var request =
          new IshClient.AgentRequest(
                  "compaction-test", "Be concise.", "What is the current summary?")
              .provider("openai_chat")
              .apiKey("test")
              .baseUrl("http://127.0.0.1:" + server.getAddress().getPort() + "/v1")
              .modelOptions(Map.of("retry_attempts", 0))
              .maxTurns(2)
              .contextCompaction(true)
              .compactionTurnThreshold(15)
              .history(history);
      JsonNode result = ish.runAgent(request);
      JsonNode compacted = observedMessages.get();
      assertEquals("Final compacted response.", result.path("content").asText());
      assertTrue(compacted.size() < history.size() + 1, compacted.toPrettyString());
      assertEquals("System instruction anchor", compacted.get(0).path("content").asText());
      assertEquals("Turn 1: Root objective", compacted.get(1).path("content").asText());
      assertTrue(compacted.toString().contains("Dual-Horizon Context Compaction Digest"));
      assertTrue(
          compacted
              .get(compacted.size() - 1)
              .path("content")
              .asText()
              .contains("What is the current summary?"));
    } finally {
      server.stop(0);
    }
  }

  @Test
  void modelProviderOptionsLeaveModelNameSemanticsToRust() {
    var options = new ModelProviderOptions("openai_chat", "");
    assertEquals("", options.toJson().path("model").asText());
    assertEquals(" ", new ModelProviderOptions(" ").toJson().path("model").asText());
    try (var ish = IshClient.load()) {
      var normalized = ish.invoke("model.provider.normalize", options.toJson());
      assertFalse(normalized.path("model").asText().isBlank());
    }
    assertThrows(IllegalArgumentException.class, () -> ModelCascade.fromOptions(List.of(options)));
    assertThrows(NullPointerException.class, () -> new ModelProviderOptions(null));
    assertThrows(IllegalArgumentException.class, () -> options.temperature(Double.NaN));
    assertThrows(IllegalArgumentException.class,
        () -> options.extraHeaders(new ObjectMapper().createArrayNode()));
  }

  @Test
  void durableHostStepWithOmittedOptionsUsesConsecutivePositions() {
    try (var ish = IshClient.load(); var workflow = new DurableWorkflow(ish, "java-callback-defaults")) {
      var mapper = new ObjectMapper();
      var input = mapper.createObjectNode().put("value", 1);
      var runs = new AtomicInteger();
      for (int expected = 1; expected <= 2; expected++) {
        var output = workflow.runHostStep("defaults", input, ignored ->
            CompletableFuture.completedFuture(mapper.getNodeFactory().numberNode(runs.incrementAndGet())))
            .toCompletableFuture().join();
        assertEquals(expected, output.asInt());
      }
    }
  }

  @Test
  void modelCascadeBuildsRustProviderConfiguration() {
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    var deferredValidation =
        new ModelProviderOptions("openai_chat", "deferred-validation")
            .timeout(-1)
            .retryAttempts(11)
            .maxOutputTokens(0)
            .promptCostPerMillionTokens(-1);
    assertEquals(-1, deferredValidation.toJson().path("timeout").asDouble());
    assertEquals(11, deferredValidation.toJson().path("retry_attempts").asInt());
    assertEquals(0, deferredValidation.toJson().path("max_output_tokens").asInt());
    assertEquals(-1, deferredValidation.toJson().path("prompt_cost_per_million_tokens").asDouble());
    var cascade =
        new ModelCascade(
            List.of(
                mapper
                    .createObjectNode()
                    .put("provider", "openai_chat")
                    .put("model", "primary")
                    .put("temperature", 0.2),
                mapper
                    .createObjectNode()
                    .put("provider", "anthropic")
                    .put("model", "backup")
                    .put("retry_attempts", 1)));
    var request =
        new IshClient.AgentRequest("unused", "system", "prompt").modelCascade(cascade).toJson();
    assertEquals("primary", request.path("model").path("providers").get(0).path("model").asText());
    assertEquals("backup", request.path("model").path("providers").get(1).path("model").asText());
    assertFalse(
        new ModelCascade(List.of(mapper.createObjectNode().put("model", "defaulted")))
            .toJson()
            .path("providers")
            .get(0)
            .has("provider"));
    var typedCascade =
        ModelCascade.fromOptions(
            List.of(
                new ModelProviderOptions("anthropic", "typed-backup")
                    .temperature(0.1)
                    .timeout(12)
                    .retryAttempts(2)
                    .maxOutputTokens(256)
                    .extraHeaders(mapper.createObjectNode().put("X-Provider", "typed"))));
    assertEquals(
        "typed-backup", typedCascade.toJson().path("providers").get(0).path("model").asText());
    assertEquals(
        "anthropic", typedCascade.toJson().path("providers").get(0).path("provider").asText());
    assertEquals(12, typedCascade.toJson().path("providers").get(0).path("timeout").asInt());
    assertEquals(
        "typed",
        typedCascade
            .toJson()
            .path("providers")
            .get(0)
            .path("extra_headers")
            .path("X-Provider")
            .asText());
    assertThrows(IllegalArgumentException.class, () -> new ModelCascade(List.of()));
    assertThrows(
        IllegalArgumentException.class,
        () ->
            new ModelCascade(
                List.of(
                    mapper
                        .createObjectNode()
                        .put("model", "outer")
                        .set("providers", mapper.createArrayNode()))));
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    try (var ish = new IshClient(Path.of(library))) {
      var validation =
          ish.invoke(
              "abi.validate",
              mapper.valueToTree(
                  Map.of(
                      "operation",
                      "agent.run",
                      "payload",
                      request
                          .deepCopy()
                          .set("system_prompt", mapper.getNodeFactory().textNode("system")))));
      assertTrue(validation.path("valid").asBoolean());
    }
  }

  @Test
  void durableWorkflowSharesImplicitPositionsAcrossStepTypes() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    try (var ish = new IshClient(Path.of(library)); var store = new PersistenceStore(ish)) {
      var mapper = new ObjectMapper();
      var input = mapper.createObjectNode().put("text", "same input");
      var calls = new AtomicInteger();
      java.util.function.Function<JsonNode, JsonNode> execute =
          value -> mapper.getNodeFactory().numberNode(calls.incrementAndGet());
      for (int run = 0; run < 2; run++) {
        try (var workflow = new DurableWorkflow(ish, "implicit-positions", store)) {
          workflow.runStep("hash", "crypto.sha256", input);
          workflow.runHostStepSync("hash", input, execute,
              new DurableWorkflow.HostStepOptions(8, null, false, 0, 0.5, 2.0));
          workflow.runHostStepSync("hash", input, execute, null);
          var actualKeys = workflow.steps().stream().map(step -> step.path("step_key").asText()).collect(java.util.stream.Collectors.toSet());
          var expectedKeys = java.util.stream.Stream.of(0, 1, 8)
              .map(position -> workflow.stepKey("hash", position, input)).collect(java.util.stream.Collectors.toSet());
          assertEquals(expectedKeys, actualKeys);
          assertEquals(3, workflow.steps().stream().map(step -> step.path("step_key").asText().split(":")[0]).distinct().count());
        }
      }
      assertEquals(2, calls.get());
      try (var workflow = new DurableWorkflow(ish, "concurrent-positions", store);
          var executor = java.util.concurrent.Executors.newFixedThreadPool(4)) {
        var futures = java.util.stream.IntStream.range(0, 4)
            .mapToObj(i -> executor.submit(() -> workflow.runHostStepSync("hash", input, execute, null)))
            .toList();
        for (var future : futures) future.get();
        assertEquals(6, calls.get());
        var keys = workflow.steps().stream().map(step -> step.path("step_key").asText()).collect(java.util.stream.Collectors.toSet());
        var expected = java.util.stream.IntStream.range(0, 4)
            .mapToObj(i -> workflow.stepKey("hash", i, input)).collect(java.util.stream.Collectors.toSet());
        assertEquals(expected, keys);
        assertEquals(4, keys.size());
      }
    }
  }

  @Test
  void durableWorkflowRunsHostCallbackAndReplaysFromRustWhenNativeLibraryIsConfigured() {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    var executions = new AtomicInteger();
    try (var ish = new IshClient(Path.of(library));
        var workflow = new DurableWorkflow(ish, "java-host-callback-check")) {
      var input = mapper.createObjectNode().put("value", 41);
      var options = new DurableWorkflow.HostStepOptions("host-callback-key", false, 0, 0.0, 2.0);
      var first =
          workflow.runHostStepSync(
              "host-callback",
              input,
              value -> {
                executions.incrementAndGet();
                return mapper.createObjectNode().put("value", value.path("value").asInt() + 1);
              },
              options);
      var replay =
          workflow.runHostStepSync(
              "host-callback",
              input,
              value -> {
                executions.incrementAndGet();
                return mapper.createObjectNode().put("value", -1);
              },
              options);
      assertEquals(42, first.path("value").asInt());
      assertEquals(first, replay);
      assertEquals(1, executions.get());
      assertEquals(2, workflow.steps().size());
    }
  }

  @Test
  void durableWorkflowHostCallbackSharesApprovalAndRetryWithRustWhenNativeLibraryIsConfigured() {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    var attempts = new AtomicInteger();
    try (var ish = new IshClient(Path.of(library));
        var workflow = new DurableWorkflow(ish, "java-host-callback-approval-check")) {
      var input = mapper.createObjectNode().put("value", 8);
      var options =
          new DurableWorkflow.HostStepOptions("approved-host-callback", true, 1, 0.0, 1.0);
      var paused =
          assertThrows(
              CompletionException.class,
              () -> workflow.runHostStepSync("approved-work", input, value -> value, options));
      assertTrue(paused.getCause() instanceof WorkflowStepApprovalRequiredException);
      var snapshotId = ((WorkflowStepApprovalRequiredException) paused.getCause()).snapshotId();
      assertEquals("pending_approval", workflow.steps().getFirst().path("status").asText());
      workflow.approve(snapshotId);
      var output =
          workflow.runHostStepSync(
              "approved-work",
              input,
              value -> {
                if (attempts.incrementAndGet() == 1)
                  throw new IllegalStateException("retry this callback");
                return mapper.createObjectNode().put("value", value.path("value").asInt() + 1);
              },
              options);
      assertEquals(9, output.path("value").asInt());
      assertEquals(2, attempts.get());
      assertEquals("completed", workflow.steps().getLast().path("status").asText());
    }
  }

  @Test
  void
      durableWorkflowTerminalHostCallbackFailureRequiresExplicitReconciliationWhenNativeLibraryIsConfigured() {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    var executions = new AtomicInteger();
    try (var ish = new IshClient(Path.of(library));
        var workflow = new DurableWorkflow(ish, "java-host-callback-terminal-failure-check")) {
      var input = mapper.createObjectNode().put("value", 8);
      var options =
          new DurableWorkflow.HostStepOptions("terminal-host-callback", false, 0, 0.0, 1.0);
      var failure =
          assertThrows(
              CompletionException.class,
              () ->
                  workflow.runHostStepSync(
                      "terminal-work",
                      input,
                      value -> {
                        executions.incrementAndGet();
                        throw new IllegalStateException("terminal callback failure");
                      },
                      options));
      assertEquals("terminal callback failure", failure.getCause().getMessage());
      assertEquals(1, executions.get());
      assertEquals("failed", workflow.steps().getFirst().path("status").asText());
      assertEquals("uncertain", workflow.executionClaims().getFirst().path("status").asText());
      var retry =
          assertThrows(
              CompletionException.class,
              () ->
                  workflow.runHostStepSync(
                      "terminal-work",
                      input,
                      value -> {
                        executions.incrementAndGet();
                        return mapper.createObjectNode().put("value", 9);
                      },
                      options));
      assertTrue(retry.getCause().getMessage().contains("active or unresolved prior execution"));
      assertEquals(1, executions.get());
    }
  }

  @Test
  void
      durableWorkflowAtomicallyClaimsHostStepAcrossPersistenceHandlesWhenNativeLibraryIsConfigured()
          throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    var directory = Files.createTempDirectory("ish-workflow-claim-race-");
    var database = directory.resolve("workflow.db");
    var executions = new AtomicInteger();
    var callbackStarted = new CompletableFuture<Void>();
    var releaseCallback = new CompletableFuture<JsonNode>();
    try (var ish = new IshClient(Path.of(library));
        var workflowA = new DurableWorkflow(ish, "shared-claim-race", database.toString());
        var workflowB = new DurableWorkflow(ish, "shared-claim-race", database.toString())) {
      var input = mapper.createObjectNode().put("amount", 5);
      var options = new DurableWorkflow.HostStepOptions("race-key", false, 0, 0.0, 1.0);
      var first =
          workflowA.runHostStep(
              "charge",
              input,
              (value, token) -> {
                executions.incrementAndGet();
                callbackStarted.complete(null);
                return releaseCallback;
              },
              options);
      callbackStarted.get();
      var conflict =
          assertThrows(
              CompletionException.class,
              () ->
                  workflowB
                      .runHostStep(
                          "charge",
                          input,
                          (value, token) -> {
                            executions.incrementAndGet();
                            return CompletableFuture.completedFuture(
                                mapper.createObjectNode().put("charged", true));
                          },
                          options)
                      .toCompletableFuture()
                      .join());
      assertTrue(conflict.getCause().getMessage().contains("active or unresolved prior execution"));
      assertEquals(1, executions.get());
      releaseCallback.complete(mapper.createObjectNode().put("charged", true));
      assertTrue(first.toCompletableFuture().join().path("charged").asBoolean());
      assertEquals(1, executions.get());
    } finally {
      for (var suffix : List.of("", "-wal", "-shm"))
        Files.deleteIfExists(Path.of(database + suffix));
      Files.deleteIfExists(directory);
    }
  }

  @Test
  void
      agentResumesCompletedRunnerCheckpointWithoutAnotherModelRequestWhenNativeLibraryIsConfigured()
          throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    var directory = Files.createTempDirectory("ish-java-runner-checkpoint-");
    var database = directory.resolve("runner.db");
    var modelCalls = new AtomicInteger();
    var server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext(
        "/",
        exchange -> {
          try {
            exchange.getRequestBody().readAllBytes();
            modelCalls.incrementAndGet();
            var response = mapper.createObjectNode();
            var choice = mapper.createObjectNode();
            choice.set(
                "message",
                mapper
                    .createObjectNode()
                    .put("role", "assistant")
                    .put("content", "checkpoint result"));
            response.set("choices", mapper.createArrayNode().add(choice));
            response.set(
                "usage",
                mapper.createObjectNode().put("prompt_tokens", 1).put("completion_tokens", 1));
            byte[] payload = mapper.writeValueAsBytes(response);
            exchange.getResponseHeaders().set("Content-Type", "application/json");
            exchange.sendResponseHeaders(200, payload.length);
            exchange.getResponseBody().write(payload);
          } finally {
            exchange.close();
          }
        });
    server.start();
    try (var ish = new IshClient(Path.of(library));
        var checkpoints = new RunnerCheckpointStore(ish, database.toString())) {
      var request =
          new IshClient.AgentRequest("checkpoint-model", "Be concise", "Resume this result.")
              .provider("openai_chat")
              .apiKey("test")
              .baseUrl("http://127.0.0.1:" + server.getAddress().getPort() + "/v1")
              .persistenceHandle(checkpoints.handle())
              .checkpointRunId("java-checkpoint-run")
              .executionFingerprint("checkpoint-model-v1");
      var first = ish.runAgent(request);
      var resumed =
          ish.runAgent(
              new IshClient.AgentRequest("checkpoint-model", "Be concise", "Resume this result.")
                  .provider("openai_chat")
                  .apiKey("test")
                  .baseUrl("http://127.0.0.1:" + server.getAddress().getPort() + "/v1")
                  .persistenceHandle(checkpoints.handle())
                  .checkpointRunId("java-checkpoint-run")
                  .resumeCheckpoint(true)
                  .executionFingerprint("checkpoint-model-v1"));
      assertEquals("checkpoint result", first.path("content").asText());
      assertEquals(first.path("content").asText(), resumed.path("content").asText());
      assertEquals(1, modelCalls.get());
      assertEquals("completed", checkpoints.get("java-checkpoint-run").path("status").asText());
    } finally {
      server.stop(0);
      for (var suffix : List.of("", "-wal", "-shm"))
        Files.deleteIfExists(Path.of(database + suffix));
      Files.deleteIfExists(directory);
    }
  }

  @Test
  void agentResumesReconciledModelInFlightCheckpointWhenNativeLibraryIsConfigured()
      throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    var directory = Files.createTempDirectory("ish-java-runner-reconcile-");
    var database = directory.resolve("runner.db");
    var modelCalls = new AtomicInteger();
    var server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext(
        "/",
        exchange -> {
          try {
            exchange.getRequestBody().readAllBytes();
            int call = modelCalls.incrementAndGet();
            var body = mapper.createObjectNode();
            if (call == 1) {
              body.set(
                  "error",
                  mapper
                      .createObjectNode()
                      .put("message", "fixture outage; no model result was received"));
            } else {
              var choice = mapper.createObjectNode();
              choice.set(
                  "message",
                  mapper
                      .createObjectNode()
                      .put("role", "assistant")
                      .put("content", "recovered result"));
              body.set("choices", mapper.createArrayNode().add(choice));
              body.set(
                  "usage",
                  mapper.createObjectNode().put("prompt_tokens", 1).put("completion_tokens", 1));
            }
            byte[] payload = mapper.writeValueAsBytes(body);
            exchange.getResponseHeaders().set("Content-Type", "application/json");
            exchange.sendResponseHeaders(call == 1 ? 503 : 200, payload.length);
            exchange.getResponseBody().write(payload);
          } finally {
            exchange.close();
          }
        });
    server.start();
    try (var ish = new IshClient(Path.of(library));
        var checkpoints = new RunnerCheckpointStore(ish, database.toString())) {
      var baseUrl = "http://127.0.0.1:" + server.getAddress().getPort() + "/v1";
      var request =
          new IshClient.AgentRequest(
                  "reconcile-model", "Be concise.", "Recover after provider failure.")
              .provider("openai_chat")
              .apiKey("test")
              .baseUrl(baseUrl)
              .modelOptions(Map.of("retry_attempts", 0))
              .persistenceHandle(checkpoints.handle())
              .checkpointRunId("java-reconcile-run")
              .executionFingerprint("reconcile-model-v1");
      assertThrows(IshClient.IshException.class, () -> ish.runAgent(request));
      var uncertain = checkpoints.get("java-reconcile-run");
      assertEquals("model_in_flight", uncertain.path("status").asText());
      long sequence = uncertain.path("sequence").asLong() + 1;
      var state =
          (com.fasterxml.jackson.databind.node.ObjectNode)
              mapper.readTree(uncertain.path("state_json").asText());
      state.put("sequence", sequence);
      assertEquals(
          "ready",
          checkpoints
              .reconcile("java-reconcile-run", uncertain.path("revision").asLong(), sequence, state)
              .path("status")
              .asText());
      var resumed =
          ish.runAgent(
              new IshClient.AgentRequest(
                      "reconcile-model", "Be concise.", "Recover after provider failure.")
                  .provider("openai_chat")
                  .apiKey("test")
                  .baseUrl(baseUrl)
                  .modelOptions(Map.of("retry_attempts", 0))
                  .persistenceHandle(checkpoints.handle())
                  .checkpointRunId("java-reconcile-run")
                  .resumeCheckpoint(true)
                  .executionFingerprint("reconcile-model-v1"));
      assertEquals("recovered result", resumed.path("content").asText());
      assertEquals(2, modelCalls.get());
      assertEquals("completed", checkpoints.get("java-reconcile-run").path("status").asText());
    } finally {
      server.stop(0);
      for (var suffix : List.of("", "-wal", "-shm"))
        Files.deleteIfExists(Path.of(database + suffix));
      Files.deleteIfExists(directory);
    }
  }

  @Test
  void runnerCheckpointStoreReconcilesAndResumesModelInFlightRunWhenNativeLibraryIsConfigured()
      throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    var directory = Files.createTempDirectory("ish-java-runner-reconcile-");
    var database = directory.resolve("runner.db");
    var modelCalls = new AtomicInteger();
    var server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext(
        "/",
        exchange -> {
          try {
            exchange.getRequestBody().readAllBytes();
            int call = modelCalls.incrementAndGet();
            var body = mapper.createObjectNode();
            if (call == 1) {
              body.set(
                  "error",
                  mapper
                      .createObjectNode()
                      .put("message", "fixture outage; no model result was received"));
            } else {
              var choice = mapper.createObjectNode();
              choice.set(
                  "message",
                  mapper
                      .createObjectNode()
                      .put("role", "assistant")
                      .put("content", "recovered result"));
              body.set("choices", mapper.createArrayNode().add(choice));
              body.set(
                  "usage",
                  mapper.createObjectNode().put("prompt_tokens", 1).put("completion_tokens", 1));
            }
            byte[] payload = mapper.writeValueAsBytes(body);
            exchange.getResponseHeaders().set("Content-Type", "application/json");
            exchange.sendResponseHeaders(call == 1 ? 503 : 200, payload.length);
            exchange.getResponseBody().write(payload);
          } finally {
            exchange.close();
          }
        });
    server.start();
    try (var ish = new IshClient(Path.of(library));
        var checkpoints = new RunnerCheckpointStore(ish, database.toString())) {
      var baseUrl = "http://127.0.0.1:" + server.getAddress().getPort() + "/v1";
      var request =
          new IshClient.AgentRequest(
                  "reconcile-model", "Be concise.", "Recover after provider failure.")
              .provider("openai_chat")
              .apiKey("test")
              .baseUrl(baseUrl)
              .modelOptions(Map.of("retry_attempts", 0))
              .persistenceHandle(checkpoints.handle())
              .checkpointRunId("java-reconcile-run")
              .executionFingerprint("reconcile-model-v1");
      assertThrows(IshClient.IshException.class, () -> ish.runAgent(request));
      var uncertain = checkpoints.get("java-reconcile-run");
      assertEquals("model_in_flight", uncertain.path("status").asText());
      long sequence = uncertain.path("sequence").asLong() + 1;
      var state =
          (com.fasterxml.jackson.databind.node.ObjectNode)
              mapper.readTree(uncertain.path("state_json").asText());
      state.put("sequence", sequence);
      assertEquals(
          "ready",
          checkpoints
              .reconcile("java-reconcile-run", uncertain.path("revision").asLong(), sequence, state)
              .path("status")
              .asText());
      var resumed =
          ish.runAgent(
              new IshClient.AgentRequest(
                      "reconcile-model", "Be concise.", "Recover after provider failure.")
                  .provider("openai_chat")
                  .apiKey("test")
                  .baseUrl(baseUrl)
                  .modelOptions(Map.of("retry_attempts", 0))
                  .persistenceHandle(checkpoints.handle())
                  .checkpointRunId("java-reconcile-run")
                  .resumeCheckpoint(true)
                  .executionFingerprint("reconcile-model-v1"));
      assertEquals("recovered result", resumed.path("content").asText());
      assertEquals(2, modelCalls.get());
      assertEquals("completed", checkpoints.get("java-reconcile-run").path("status").asText());
    } finally {
      server.stop(0);
      for (var suffix : List.of("", "-wal", "-shm"))
        Files.deleteIfExists(Path.of(database + suffix));
      Files.deleteIfExists(directory);
    }
  }

  @Test
  void
      durableWorkflowCancellationStopsRetriesAndPersistsFailedClaimWhenNativeLibraryIsConfigured()
          throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    var cancellation = new WorkflowStepCancellationToken();
    var attempts = new AtomicInteger();
    var callbackStarted = new CountDownLatch(1);
    try (var ish = new IshClient(Path.of(library));
        var workflow = new DurableWorkflow(ish, "java-host-callback-cancel-check")) {
      var input = mapper.createObjectNode().put("value", 1);
      var pending = new CompletableFuture<JsonNode>();
      var running =
          workflow.runHostStep(
              "cancel-work",
              input,
              (value, token) -> {
                attempts.incrementAndGet();
                callbackStarted.countDown();
                return pending;
              },
              new DurableWorkflow.HostStepOptions("cancelled-host-callback", false, 2, 0.0, 1.0),
              cancellation);
      assertTrue(callbackStarted.await(5, TimeUnit.SECONDS), "host callback should start before cancellation");
      cancellation.cancel();
      assertThrows(CompletionException.class, () -> running.toCompletableFuture().join());
      assertTrue(pending.isCancelled());
      assertEquals(1, attempts.get());
      assertEquals("failed", workflow.steps().getFirst().path("status").asText());
      assertEquals("uncertain", workflow.executionClaims().getFirst().path("status").asText());
    }
  }

  @Test
  void agentRequestUsesTheRustAbiShape() {
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    JsonNode rustDefaultsRequest = new IshClient.AgentRequest("Hello").toJson();
    assertEquals("Hello", rustDefaultsRequest.path("user_prompt").asText());
    assertFalse(rustDefaultsRequest.has("model"));
    assertFalse(rustDefaultsRequest.has("system_prompt"));
    assertFalse(rustDefaultsRequest.has("max_turns"));
    assertFalse(rustDefaultsRequest.has("sovereign"));
    JsonNode schema = mapper.createObjectNode().put("type", "object");
    JsonNode history =
        mapper
            .createArrayNode()
            .add(mapper.createObjectNode().put("role", "user").put("content", "prior"));
    JsonNode traceContext =
        mapper
            .createObjectNode()
            .put("traceparent", "00-0123456789abcdef0123456789abcdef-0123456789abcdef-01");
    JsonNode initialSource = mapper.createObjectNode().put("lookup", "cached source");
    JsonNode approvedAction =
        mapper.createObjectNode().put("name", "lookup").set("arguments", mapper.createObjectNode());
    JsonNode request =
        new IshClient.AgentRequest("gpt-4o-mini", "Be concise", "Hello")
            .agentName("reviewer")
            .preset("nano")
            .sovereign(true)
            .speculativeDraftModel(
                mapper
                    .createObjectNode()
                    .put("provider", "openai_chat")
                    .put("model", "gpt-4o-mini"))
            .speculativeGate("read_only")
            .provider("openai_responses")
            .modelTimeout(42)
            .store(true)
            .extraHeaders(mapper.createObjectNode().put("X-Request-Tag", "sdk-parity"))
            .extraBody(mapper.createObjectNode().put("metadata", "test"))
            .streamOptionsIncludeUsage(true)
            .anthropicPromptCaching(true)
            .modelPromptCostPerMillionTokens(1.25)
            .modelCompletionCostPerMillionTokens(2.5)
            .modelCachedPromptCostPerMillionTokens(0.2)
            .modelCacheWriteCostPerMillionTokens(0.4)
            .modelCostRateProvenance(
                mapper
                    .createObjectNode()
                    .put("source", "provider")
                    .put("revision", "test")
                    .put("expires_at_unix", 1_800_000_000.0))
            .maxTurns(7)
            .maxUnfoldedCalls(24)
            .onBudgetExceeded("raise")
            .enableCircuitBreaker(true)
            .promptCostPerMillionTokens(4.0)
            .completionCostPerMillionTokens(12.0)
            .cachedPromptCostPerMillionTokens(0.4)
            .cacheWriteCostPerMillionTokens(5.0)
            .costRateProvenance(
                new com.fasterxml.jackson.databind.ObjectMapper()
                    .createObjectNode()
                    .put("source", "test-pricing")
                    .put("revision", "2026-11")
                    .put("expires_at_unix", 1_800_000_000.0))
            .tool(
                "fanout",
                "Fan out values",
                schema,
                arguments -> "ok",
                new IshClient.AgentToolOptions()
                    .unfoldable(true)
                    .unfoldStrategy("zip")
                    .readOnly(false)
                    .mutates(true)
                    .returnDirect(true)
                    .exposedToModel(false)
                    .requiresApproval(true)
                    .secretInputs(List.of("credentials.token"))
                    .rawHandles(true)
                    .parallelSafe(false))
            .autoVirtualize(true)
            .virtualizeThreshold(700)
            .contextOffload(1024, "offload-test", 80)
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
            .dataPlanePolicy(mapper.createObjectNode())
            .dataPolicyHandle("policy-handle")
            .secretMaskerHandle("masker-handle")
            .objectTableHandle("objects-handle")
            .blobTableHandle("blobs-handle")
            .skipRustDeref(true)
            .resolveSourceDataInRust(true)
            .knownSecrets(List.of("secret-value"))
            .approvedActions(List.of(approvedAction))
            .guardrails(mapper.createObjectNode())
            .asyncTool(
                "lookup",
                "Look up a value",
                schema,
                arguments ->
                    java.util.concurrent.CompletableFuture.completedFuture(
                        arguments.path("key").asText()),
                java.util.Map.of("read_only", true, "parallel_safe", true))
            .operationTool(
                new IshClient.AgentOperationTool("hash", "crypto.sha256")
                    .description("Hash text in Rust")
                    .parameters(schema)
                    .resultTextField("sha256")
                    .basePayload(mapper.createObjectNode())
                    .options(
                        new IshClient.AgentToolOptions()
                            .readOnly(true)
                            .mutates(false)
                            .parallelSafe(true)))
            .toJson();

    assertEquals("openai_responses", request.path("model").path("provider").asText());
    assertEquals("gpt-4o-mini", request.path("model").path("name").asText());
    assertEquals(42, request.path("model").path("timeout").asInt());
    assertTrue(request.path("model").path("store").asBoolean());
    assertEquals(
        "sdk-parity", request.path("model").path("extra_headers").path("X-Request-Tag").asText());
    assertEquals("test", request.path("model").path("extra_body").path("metadata").asText());
    assertTrue(request.path("model").path("stream_options_include_usage").asBoolean());
    assertTrue(request.path("model").path("anthropic_prompt_caching").asBoolean());
    assertEquals(1.25, request.path("model").path("prompt_cost_per_million_tokens").asDouble());
    assertEquals(2.5, request.path("model").path("completion_cost_per_million_tokens").asDouble());
    assertEquals(
        0.2, request.path("model").path("cached_prompt_cost_per_million_tokens").asDouble());
    assertEquals(0.4, request.path("model").path("cache_write_cost_per_million_tokens").asDouble());
    assertEquals(
        "provider", request.path("model").path("cost_rate_provenance").path("source").asText());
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
    assertEquals(
        List.of("answer.json", "summary.md"),
        new com.fasterxml.jackson.databind.ObjectMapper()
            .convertValue(
                request.path("expected_artifacts"),
                new com.fasterxml.jackson.core.type.TypeReference<List<String>>() {}));
    assertEquals(3, request.path("max_artifact_retries").asInt());
    assertTrue(request.path("context_compaction").asBoolean());
    assertEquals(12, request.path("compaction_turn_threshold").asInt());
    assertEquals("fanout", request.path("tools").get(0).path("name").asText());
    assertTrue(request.path("tools").get(0).path("unfoldable").asBoolean());
    assertEquals("zip", request.path("tools").get(0).path("unfold_strategy").asText());
    assertFalse(request.path("tools").get(0).path("read_only").asBoolean());
    assertTrue(request.path("tools").get(0).path("mutates").asBoolean());
    assertTrue(request.path("tools").get(0).path("return_direct").asBoolean());
    assertFalse(request.path("tools").get(0).path("exposed_to_model").asBoolean());
    assertTrue(request.path("tools").get(0).path("requires_approval").asBoolean());
    assertEquals(
        "credentials.token", request.path("tools").get(0).path("secret_inputs").get(0).asText());
    assertTrue(request.path("tools").get(0).path("raw_handles").asBoolean());
    assertFalse(request.path("tools").get(0).path("parallel_safe").asBoolean());
    assertEquals("lookup", request.path("tools").get(1).path("name").asText());
    assertEquals("object", request.path("tools").get(1).path("parameters").path("type").asText());
    assertTrue(request.path("tools").get(1).path("read_only").asBoolean());
    assertEquals("hash", request.path("tools").get(2).path("name").asText());
    assertEquals("crypto.sha256", request.path("tools").get(2).path("operation").asText());
    assertEquals("sha256", request.path("tools").get(2).path("result_text_field").asText());
    assertEquals("object", request.path("tools").get(2).path("parameters").path("type").asText());
    assertTrue(request.path("tools").get(2).path("read_only").asBoolean());
    assertFalse(request.path("tools").get(2).path("mutates").asBoolean());
    assertTrue(request.path("tools").get(2).path("parallel_safe").asBoolean());
    assertTrue(request.path("model").isObject());
  }

  @Test
  void beforeModelLifecycleFailurePreventsModelDispatch() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var modelCalls = new AtomicInteger();
    var server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext(
        "/v1/chat/completions",
        exchange -> {
          try {
            exchange.getRequestBody().readAllBytes();
            modelCalls.incrementAndGet();
            byte[] payload =
                "{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":\"unexpected\"}}]}"
                    .getBytes(java.nio.charset.StandardCharsets.UTF_8);
            exchange.getResponseHeaders().set("Content-Type", "application/json");
            exchange.sendResponseHeaders(200, payload.length);
            exchange.getResponseBody().write(payload);
          } finally {
            exchange.close();
          }
        });
    server.start();
    try (var ish = new IshClient(Path.of(library))) {
      var request =
          new IshClient.AgentRequest(
                  "lifecycle-failure-model",
                  "Be concise.",
                  "This request must stop before the model call.")
              .provider("openai_chat")
              .apiKey("test")
              .baseUrl("http://127.0.0.1:" + server.getAddress().getPort() + "/v1")
              .modelOptions(Map.of("retry_attempts", 0))
              .lifecycle(
                  event -> {
                    if (event.path("event").asText().equals("before_model"))
                      throw new IllegalStateException("before_model observer failed");
                    return null;
                  });
      assertThrows(RuntimeException.class, () -> ish.runAgent(request));
      assertEquals(0, modelCalls.get());
    } finally {
      server.stop(0);
    }
  }

  @Test
  void modelErrorObserverFailureDoesNotReplaceProviderError() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var modelCalls = new AtomicInteger();
    var events = new java.util.concurrent.CopyOnWriteArrayList<String>();
    var server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext(
        "/v1/chat/completions",
        exchange -> {
          try {
            exchange.getRequestBody().readAllBytes();
            modelCalls.incrementAndGet();
            byte[] payload =
                "provider request failed".getBytes(java.nio.charset.StandardCharsets.UTF_8);
            exchange.sendResponseHeaders(500, payload.length);
            exchange.getResponseBody().write(payload);
          } finally {
            exchange.close();
          }
        });
    server.start();
    try (var ish = new IshClient(Path.of(library))) {
      var request =
          new IshClient.AgentRequest(
                  "lifecycle-error-model", "Be concise.", "Exercise model-error observer handling.")
              .provider("openai_chat")
              .apiKey("test")
              .baseUrl("http://127.0.0.1:" + server.getAddress().getPort() + "/v1")
              .modelOptions(Map.of("retry_attempts", 0))
              .lifecycle(
                  event -> {
                    String name = event.path("event").asText();
                    events.add(name);
                    if (name.equals("model_error"))
                      throw new IllegalStateException("model_error observer failed");
                    return null;
                  });
      RuntimeException failure = assertThrows(RuntimeException.class, () -> ish.runAgent(request));
      assertFalse(failure.toString().contains("model_error observer failed"), failure.toString());
      assertEquals(List.of("before_model", "model_error"), events);
      assertEquals(1, modelCalls.get());
    } finally {
      server.stop(0);
    }
  }

  @Test
  void toolLifecycleFailuresPreserveTheRustDispatchBoundary() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    var modelCalls = new AtomicInteger();
    var toolCalls = new AtomicInteger();
    var events = new java.util.concurrent.CopyOnWriteArrayList<String>();
    var server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext(
        "/v1/chat/completions",
        exchange -> {
          try {
            exchange.getRequestBody().readAllBytes();
            int callNumber = modelCalls.incrementAndGet();
            var message = mapper.createObjectNode().put("role", "assistant");
            message.putNull("content");
            var toolCall =
                mapper
                    .createObjectNode()
                    .put("id", "lifecycle-tool-" + callNumber)
                    .put("type", "function");
            toolCall.set(
                "function", mapper.createObjectNode().put("name", "effect").put("arguments", "{}"));
            message.set("tool_calls", mapper.createArrayNode().add(toolCall));
            var body = mapper.createObjectNode();
            body.set(
                "choices",
                mapper.createArrayNode().add(mapper.createObjectNode().set("message", message)));
            body.set(
                "usage",
                mapper.createObjectNode().put("prompt_tokens", 1).put("completion_tokens", 1));
            byte[] payload = mapper.writeValueAsBytes(body);
            exchange.getResponseHeaders().set("Content-Type", "application/json");
            exchange.sendResponseHeaders(200, payload.length);
            exchange.getResponseBody().write(payload);
          } finally {
            exchange.close();
          }
        });
    server.start();
    try (var ish = new IshClient(Path.of(library))) {
      var beforeFailure =
          new IshClient.AgentRequest("lifecycle-tool-model", "Be concise.", "Stop before effect.")
              .provider("openai_chat")
              .apiKey("test")
              .baseUrl("http://127.0.0.1:" + server.getAddress().getPort() + "/v1")
              .modelOptions(Map.of("retry_attempts", 0))
              .tool(
                  "effect",
                  "Record an effect",
                  mapper.createObjectNode().put("type", "object"),
                  args -> {
                    toolCalls.incrementAndGet();
                    return "effect recorded";
                  })
              .lifecycle(
                  event -> {
                    String name = event.path("event").asText();
                    events.add(name);
                    if (name.equals("before_tool"))
                      throw new IllegalStateException("before_tool observer failed");
                    return null;
                  });
      RuntimeException beforeError =
          assertThrows(RuntimeException.class, () -> ish.runAgent(beforeFailure));
      assertTrue(beforeError.getCause() != null);
      assertEquals("before_tool observer failed", beforeError.getCause().getMessage());
      assertEquals(List.of("before_model", "after_model", "before_tool"), events);
      assertEquals(1, modelCalls.get());
      assertEquals(0, toolCalls.get());

      events.clear();
      var afterFailure =
          new IshClient.AgentRequest("lifecycle-tool-model", "Be concise.", "Stop after effect.")
              .provider("openai_chat")
              .apiKey("test")
              .baseUrl("http://127.0.0.1:" + server.getAddress().getPort() + "/v1")
              .modelOptions(Map.of("retry_attempts", 0))
              .tool(
                  "effect",
                  "Record an effect",
                  mapper.createObjectNode().put("type", "object"),
                  args -> {
                    toolCalls.incrementAndGet();
                    return "effect recorded";
                  })
              .lifecycle(
                  event -> {
                    String name = event.path("event").asText();
                    events.add(name);
                    if (name.equals("after_tool"))
                      throw new IllegalStateException("after_tool observer failed");
                    return null;
                  });
      RuntimeException afterError =
          assertThrows(RuntimeException.class, () -> ish.runAgent(afterFailure));
      assertTrue(afterError.getCause() != null);
      assertEquals("after_tool observer failed", afterError.getCause().getMessage());
      assertEquals(List.of("before_model", "after_model", "before_tool", "after_tool"), events);
      assertEquals(2, modelCalls.get());
      assertEquals(1, toolCalls.get());
    } finally {
      server.stop(0);
    }
  }

  @Test
  void agentRunAppliesSharedContextOffloadToHostToolOutputWhenNativeLibraryIsConfigured()
      throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    var directory = Files.createTempDirectory("ish-java-agent-offload-");
    var modelCalls = new AtomicInteger();
    var server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext(
        "/v1/chat/completions",
        exchange -> {
          try {
            exchange.getRequestBody().readAllBytes();
            int call = modelCalls.incrementAndGet();
            var message = mapper.createObjectNode().put("role", "assistant");
            var body = mapper.createObjectNode();
            if (call == 1) {
              message.putNull("content");
              var toolCall =
                  mapper.createObjectNode().put("id", "java-offload-call").put("type", "function");
              toolCall.set(
                  "function",
                  mapper.createObjectNode().put("name", "large_output").put("arguments", "{}"));
              message.set("tool_calls", mapper.createArrayNode().add(toolCall));
            } else {
              message.put("content", "done");
            }
            var choice = mapper.createObjectNode();
            choice.set("message", message);
            body.set("choices", mapper.createArrayNode().add(choice));
            body.set(
                "usage",
                mapper.createObjectNode().put("prompt_tokens", 1).put("completion_tokens", 1));
            byte[] payload = mapper.writeValueAsBytes(body);
            exchange.getResponseHeaders().set("Content-Type", "application/json");
            exchange.sendResponseHeaders(200, payload.length);
            exchange.getResponseBody().write(payload);
          } finally {
            exchange.close();
          }
        });
    server.start();
    try (var ish = new IshClient(Path.of(library))) {
      List<String> lifecycleEvents = new ArrayList<>();
      AtomicReference<String> lifecycleToolArgument = new AtomicReference<>();
      var request =
          new IshClient.AgentRequest(
                  "context-offload-model", "Be concise.", "Run the large output tool.")
              .provider("openai_chat")
              .apiKey("test")
              .baseUrl("http://127.0.0.1:" + server.getAddress().getPort() + "/v1")
              .modelOptions(Map.of("retry_attempts", 0))
              .maxTurns(3)
              .contextOffload(16, directory.toString(), 8)
              .tool(
                  "large_output",
                  "Return a large test payload.",
                  mapper.createObjectNode().put("type", "object"),
                  arguments -> {
                    lifecycleToolArgument.set(arguments.path("lifecycle_marker").asText());
                    return "payload-" + "x".repeat(256);
                  })
              .lifecycle(
                  event -> {
                    lifecycleEvents.add(event.path("event").asText());
                    if (event.path("event").asText().equals("before_tool")) {
                      var changed =
                          (com.fasterxml.jackson.databind.node.ObjectNode)
                              event.path("context").deepCopy();
                      ((com.fasterxml.jackson.databind.node.ObjectNode)
                              changed.path("input_payload"))
                          .put("lifecycle_marker", "mutated-by-rust");
                      return changed;
                    }
                    return null;
                  });
      JsonNode result = ish.runAgent(request);
      assertTrue(
          lifecycleEvents.contains("before_model") && lifecycleEvents.contains("after_model"));
      assertTrue(lifecycleEvents.contains("before_tool") && lifecycleEvents.contains("after_tool"));
      assertEquals("mutated-by-rust", lifecycleToolArgument.get());
      assertEquals("done", result.path("content").asText());
      assertEquals(2, modelCalls.get());
      JsonNode toolMessage = null;
      for (JsonNode message : result.path("history")) {
        if (message.path("role").asText().equals("tool")) toolMessage = message;
      }
      assertTrue(
          toolMessage != null
              && toolMessage
                  .path("content")
                  .asText()
                  .contains("Output truncated: 264 bytes offloaded"));
      Path artifact;
      try (var files = Files.list(directory)) {
        artifact = files.findFirst().orElseThrow();
      }
      assertEquals("payload-" + "x".repeat(256), Files.readString(artifact));
    } finally {
      server.stop(0);
      try (var files = Files.list(directory)) {
        files.forEach(
            path -> {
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
  void modelChunkLifecycleFailureIsBestEffort() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    var server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext(
        "/v1/chat/completions",
        exchange -> {
          try {
            exchange.getRequestBody().readAllBytes();
            exchange.getResponseHeaders().set("Content-Type", "text/event-stream");
            exchange.sendResponseHeaders(200, 0);
            exchange
                .getResponseBody()
                .write(
                    ("data: {\"choices\":[{\"delta\":{\"content\":\"chunk-survives\"}}]}\n\n"
                         + "data:"
                         + " {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}\n\n"
                         + "data: [DONE]\n\n")
                        .getBytes(java.nio.charset.StandardCharsets.UTF_8));
            exchange.getResponseBody().flush();
          } finally {
            exchange.close();
          }
        });
    server.start();
    try (var ish = new IshClient(Path.of(library))) {
      var lifecycleEvents = new java.util.concurrent.CopyOnWriteArrayList<String>();
      var streamEvents = new java.util.concurrent.CopyOnWriteArrayList<JsonNode>();
      var request =
          new IshClient.AgentRequest("java-best-effort-chunk", "Be concise.", "Stream a response.")
              .provider("openai_chat")
              .apiKey("test")
              .baseUrl("http://127.0.0.1:" + server.getAddress().getPort() + "/v1")
              .modelOptions(Map.of("retry_attempts", 0))
              .maxTurns(1)
              .lifecycle(
                  event -> {
                    String eventName = event.path("event").asText();
                    lifecycleEvents.add(eventName);
                    if (eventName.equals("model_chunk"))
                      throw new IllegalStateException("chunk observer failed");
                    return null;
                  });
      JsonNode result = ish.streamAgent(request, streamEvents::add);
      assertEquals("chunk-survives", result.path("content").asText());
      assertTrue(lifecycleEvents.contains("model_chunk"));
      assertTrue(
          streamEvents.stream()
              .anyMatch(event -> event.path("event_type").asText().equals("token")));
    } finally {
      server.stop(0);
    }
  }

  @Test
  void agentRunPreservesZipCartesianAndRustOperationFanOutMetadataWhenNativeLibraryIsConfigured()
      throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    var hostCalls = new java.util.ArrayList<String>();
    var modelCalls = new AtomicInteger();
    var server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext(
        "/v1/chat/completions",
        exchange -> {
          try {
            exchange.getRequestBody().readAllBytes();
            int call = modelCalls.incrementAndGet();
            var body = mapper.createObjectNode();
            var message = mapper.createObjectNode().put("role", "assistant");
            if (call == 1) {
              message.putNull("content");
              var toolCalls = mapper.createArrayNode();
              toolCalls.add(
                  makeToolCall(
                      mapper,
                      "zip-call",
                      "zip_values",
                      "{\"left\":[\"a\",\"b\",\"c\"],\"right\":[\"1\",\"2\"]}"));
              toolCalls.add(
                  makeToolCall(
                      mapper,
                      "product-call",
                      "product_values",
                      "{\"left\":[\"a\",\"b\"],\"right\":[\"1\",\"2\"]}"));
              toolCalls.add(
                  makeToolCall(mapper, "hash-call", "hash_values", "{\"text\":[\"a\",\"b\"]}"));
              message.set("tool_calls", toolCalls);
            } else {
              message.put("content", "done");
            }
            var choice = mapper.createObjectNode();
            choice.set("message", message);
            body.set("choices", mapper.createArrayNode().add(choice));
            body.set(
                "usage",
                mapper.createObjectNode().put("prompt_tokens", 1).put("completion_tokens", 1));
            byte[] payload = mapper.writeValueAsBytes(body);
            exchange.getResponseHeaders().set("Content-Type", "application/json");
            exchange.sendResponseHeaders(200, payload.length);
            exchange.getResponseBody().write(payload);
          } finally {
            exchange.close();
          }
        });
    server.start();
    try (var ish = new IshClient(Path.of(library))) {
      var pairSchema =
          mapper.readTree(
              "{\"type\":\"object\",\"properties\":{\"left\":{\"type\":\"array\",\"items\":{\"type\":\"string\"}},\"right\":{\"type\":\"array\",\"items\":{\"type\":\"string\"}}}}");
      var hashSchema =
          mapper.readTree(
              "{\"type\":\"object\",\"properties\":{\"text\":{\"type\":\"array\",\"items\":{\"type\":\"string\"}}}}");
      var request =
          new IshClient.AgentRequest("fanout-model", "Be concise", "Exercise fan-out")
              .provider("openai_chat")
              .apiKey("test")
              .baseUrl("http://127.0.0.1:" + server.getAddress().getPort() + "/v1")
              .modelOptions(Map.of("retry_attempts", 0))
              .maxTurns(3)
              .maxUnfoldedCalls(8)
              .tool(
                  "zip_values",
                  "Zip the arrays",
                  pairSchema,
                  args -> {
                    String value = args.path("left").asText() + args.path("right").asText();
                    hostCalls.add(value);
                    return value;
                  },
                  new IshClient.AgentToolOptions().unfoldable(true).unfoldStrategy("zip"))
              .tool(
                  "product_values",
                  "Cross the arrays",
                  pairSchema,
                  args -> {
                    String value = args.path("left").asText() + args.path("right").asText();
                    hostCalls.add(value);
                    return value;
                  },
                  new IshClient.AgentToolOptions()
                      .unfoldable(true)
                      .unfoldStrategy("cartesian_product"))
              .operationTool(
                  "hash_values",
                  "crypto.sha256",
                  "Hash each input",
                  hashSchema,
                  Map.of(),
                  Map.of("unfoldable", true));
      JsonNode result = ish.runAgent(request);
      assertEquals("done", result.path("content").asText());
      assertEquals(List.of("a1", "b2", "a1", "a2", "b1", "b2"), hostCalls);
      var callCounts = new java.util.ArrayList<Integer>();
      for (JsonNode message : result.path("history")) {
        if (message.path("role").asText().equals("tool")) {
          callCounts.add(
              mapper.readTree(message.path("content").asText()).path("total_calls").asInt());
        }
      }
      assertEquals(List.of(2, 4, 2), callCounts);
      assertEquals(2, modelCalls.get());
    } finally {
      server.stop(0);
    }
  }

  @Test
  void agentRunCountsHostCallbackExceptionsAsRecoverableFailedFanOutChildren() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    var modelCalls = new AtomicInteger();
    var server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext(
        "/v1/chat/completions",
        exchange -> {
          try {
            exchange.getRequestBody().readAllBytes();
            int call = modelCalls.incrementAndGet();
            var message = mapper.createObjectNode().put("role", "assistant");
            if (call == 1) {
              message.putNull("content");
              message.set(
                  "tool_calls",
                  mapper
                      .createArrayNode()
                      .add(
                          makeToolCall(
                              mapper,
                              "recoverable-call",
                              "process_values",
                              "{\"values\":[\"bad\",\"good\"]}")));
            } else {
              message.put("content", "recovered");
            }
            var body = mapper.createObjectNode();
            body.set(
                "choices",
                mapper.createArrayNode().add(mapper.createObjectNode().set("message", message)));
            body.set(
                "usage",
                mapper.createObjectNode().put("prompt_tokens", 1).put("completion_tokens", 1));
            byte[] payload = mapper.writeValueAsBytes(body);
            exchange.getResponseHeaders().set("Content-Type", "application/json");
            exchange.sendResponseHeaders(200, payload.length);
            exchange.getResponseBody().write(payload);
          } finally {
            exchange.close();
          }
        });
    server.start();
    try (var ish = new IshClient(Path.of(library))) {
      var schema =
          mapper.readTree(
              "{\"type\":\"object\",\"properties\":{\"values\":{\"type\":\"array\",\"items\":{\"type\":\"string\"}}}}");
      var request =
          new IshClient.AgentRequest("fanout-error-model", "Be concise", "Process both values")
              .provider("openai_chat")
              .apiKey("test")
              .baseUrl("http://127.0.0.1:" + server.getAddress().getPort() + "/v1")
              .modelOptions(Map.of("retry_attempts", 0))
              .tool(
                  "process_values",
                  "Process each value",
                  schema,
                  args -> {
                    String value = args.path("values").asText();
                    if (value.equals("bad")) throw new IllegalArgumentException("bad input");
                    return "processed " + value;
                  },
                  Map.of("unfoldable", true));
      JsonNode result = ish.runAgent(request);
      assertEquals("recovered", result.path("content").asText());
      var composite =
          mapper.readTree(
              result.path("history").findValuesAsText("content").stream()
                  .filter(content -> content.contains("\"unfolded\":true"))
                  .findFirst()
                  .orElseThrow());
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
  void agentRunEnforcesSharedFanOutLimitBeforeHostCallbackWhenNativeLibraryIsConfigured()
      throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    var hostCalls = new AtomicInteger();
    var server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext(
        "/v1/chat/completions",
        exchange -> {
          try {
            exchange.getRequestBody().readAllBytes();
            var toolCall =
                makeToolCall(
                    mapper, "too-many", "batch_values", "{\"values\":[\"a\",\"b\",\"c\"]}");
            var message = mapper.createObjectNode().put("role", "assistant").putNull("content");
            message.set("tool_calls", mapper.createArrayNode().add(toolCall));
            var body = mapper.createObjectNode();
            body.set(
                "choices",
                mapper.createArrayNode().add(mapper.createObjectNode().set("message", message)));
            body.set(
                "usage",
                mapper.createObjectNode().put("prompt_tokens", 1).put("completion_tokens", 1));
            byte[] payload = mapper.writeValueAsBytes(body);
            exchange.getResponseHeaders().set("Content-Type", "application/json");
            exchange.sendResponseHeaders(200, payload.length);
            exchange.getResponseBody().write(payload);
          } finally {
            exchange.close();
          }
        });
    server.start();
    try (var ish = new IshClient(Path.of(library))) {
      var schema =
          mapper.readTree(
              "{\"type\":\"object\",\"properties\":{\"values\":{\"type\":\"array\",\"items\":{\"type\":\"string\"}}}}}");
      var request =
          new IshClient.AgentRequest("fanout-limit-model", "Be concise", "Exercise fan-out limit.")
              .provider("openai_chat")
              .apiKey("test")
              .baseUrl("http://127.0.0.1:" + server.getAddress().getPort() + "/v1")
              .modelOptions(Map.of("retry_attempts", 0))
              .maxUnfoldedCalls(2)
              .tool(
                  "batch_values",
                  "Batch values",
                  schema,
                  args -> {
                    hostCalls.incrementAndGet();
                    return "unexpected";
                  },
                  new IshClient.AgentToolOptions().unfoldable(true));
      var error = assertThrows(IshClient.IshException.class, () -> ish.runAgent(request));
      assertTrue(
          error
              .getMessage()
              .contains("FanOutLimitExceededError: Unfolded calls count (3) exceeds limit of 2"));
      assertEquals(0, hostCalls.get());
    } finally {
      server.stop(0);
    }
  }

  @Test
  void agentRunApprovalBlocksFanOutBeforeHostCallbackWhenNativeLibraryIsConfigured()
      throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    var hostCalls = new AtomicInteger();
    var server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext(
        "/v1/chat/completions",
        exchange -> {
          try {
            exchange.getRequestBody().readAllBytes();
            var call =
                makeToolCall(
                    mapper, "approval-call", "protected_batch", "{\"values\":[\"a\",\"b\"]}");
            var message = mapper.createObjectNode().put("role", "assistant").putNull("content");
            message.set("tool_calls", mapper.createArrayNode().add(call));
            var body = mapper.createObjectNode();
            body.set(
                "choices",
                mapper.createArrayNode().add(mapper.createObjectNode().set("message", message)));
            body.set(
                "usage",
                mapper.createObjectNode().put("prompt_tokens", 1).put("completion_tokens", 1));
            byte[] payload = mapper.writeValueAsBytes(body);
            exchange.getResponseHeaders().set("Content-Type", "application/json");
            exchange.sendResponseHeaders(200, payload.length);
            exchange.getResponseBody().write(payload);
          } finally {
            exchange.close();
          }
        });
    server.start();
    try (var ish = new IshClient(Path.of(library))) {
      var schema =
          mapper.readTree(
              "{\"type\":\"object\",\"properties\":{\"values\":{\"type\":\"array\",\"items\":{\"type\":\"string\"}}}}}");
      var request =
          new IshClient.AgentRequest(
                  "fanout-approval-model", "Be concise", "Exercise approval gate.")
              .provider("openai_chat")
              .apiKey("test")
              .baseUrl("http://127.0.0.1:" + server.getAddress().getPort() + "/v1")
              .modelOptions(Map.of("retry_attempts", 0))
              .tool(
                  "protected_batch",
                  "Protected batch",
                  schema,
                  args -> {
                    hostCalls.incrementAndGet();
                    return "unexpected";
                  },
                  new IshClient.AgentToolOptions().unfoldable(true).requiresApproval(true));
      var error = assertThrows(IshClient.IshException.class, () -> ish.runAgent(request));
      assertEquals("approval_required", error.code());
      assertTrue(
          error
              .details()
              .path("reason")
              .asText()
              .contains("Action 'protected_batch' requires manual approval"));
      assertEquals("protected_batch", error.details().path("action").path("name").asText());
      assertEquals(0, hostCalls.get());

    } finally {
      server.stop(0);
    }
  }

  private static JsonNode makeToolCall(
      com.fasterxml.jackson.databind.ObjectMapper mapper,
      String id,
      String name,
      String arguments) {
    var call = mapper.createObjectNode().put("id", id).put("type", "function");
    call.set("function", mapper.createObjectNode().put("name", name).put("arguments", arguments));
    return call;
  }

  @Test
  void structuredOutputRetriesForwardValuesToRustForNormalization() {
    var request = new IshClient.AgentRequest("gpt-4o-mini", "Be concise", "Hello");
    assertEquals(
        -1, request.structuredOutputRetries(-1).toJson().path("structured_output_retries").asInt());
    assertEquals(
        6, request.structuredOutputRetries(6).toJson().path("structured_output_retries").asInt());
  }

  @Test
  void budgetBehaviorValidationIsDeferredToRust() {
    var request = new IshClient.AgentRequest("gpt-4o-mini", "Be concise", "Hello");
    assertEquals("ignore", request.onBudgetExceeded("ignore").toJson().path("on_budget_exceeded").asText());
    assertEquals(-0.1, request.promptCostPerMillionTokens(-0.1).toJson().path("prompt_cost_per_million_tokens").asDouble());
    org.junit.jupiter.api.Assertions.assertThrows(
        IllegalArgumentException.class, () -> request.cacheWriteCostPerMillionTokens(Double.NaN));
  }

  @Test
  void otelExporterTimeoutDefaultIsOwnedByRust() {
    var defaults = new OTelInterceptor.Options();
    assertNull(defaults.exportTimeout());
    assertNull(defaults.serviceName());
    assertNull(defaults.headers());
    assertNull(defaults.traceExportData());
    assertNull(new OTelInterceptor.Options(null, null, null, null, false, false).exportTimeout());
    assertEquals(
        java.time.Duration.ofMillis(1200),
        new OTelInterceptor.Options(null, null, null, null, false, false,
            java.time.Duration.ofMillis(1200)).exportTimeout());
  }

  @Test
  void evalCaseUsesSharedRustFieldNames() {
    JsonNode schema =
        new com.fasterxml.jackson.databind.ObjectMapper().createObjectNode().put("type", "object");
    JsonNode value =
        new EvaluationClient.EvalCase("Find the release note")
            .id("release-note")
            .expectedTools(List.of("skills.search"))
            .forbiddenTools(List.of("shell"))
            .expectedOutputContains("version 2")
            .expectedRegex("version\\s+2")
            .maxTurns(4)
            .maxTokens(800)
            .expectedOutputSchema(schema)
            .expectedToolSequence(List.of("skills.search", "skills.get"))
            .toJson();

    assertEquals("Find the release note", value.path("input").asText());
    assertEquals("release-note", value.path("id").asText());
    assertEquals("skills.search", value.path("expected_tools").get(0).asText());
    assertEquals("shell", value.path("forbidden_tools").get(0).asText());
    assertEquals("version 2", value.path("expected_output_contains").asText());
    assertEquals("version\\s+2", value.path("expected_regex").asText());
    assertEquals(4, value.path("max_turns").asInt());
    assertEquals(800, value.path("max_tokens").asInt());
    assertEquals("object", value.path("expected_output_schema").path("type").asText());
    assertEquals("skills.get", value.path("expected_tool_sequence").get(1).asText());
  }

  @Test
  void evaluationArtifactValidationIsOwnedByRust() {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    try (var ish = new IshClient(Path.of(library));
        var persistence = new PersistenceStore(ish)) {
      var incomplete = mapper.createObjectNode().put("version", 2);
      var evaluation = new EvaluationClient(ish);
      assertThrows(
          IshClient.IshException.class,
          () -> evaluation.diff(incomplete, incomplete));
      assertThrows(
          IshClient.IshException.class,
          () -> evaluation.saveRun(persistence.handle(), "invalid-artifact", incomplete));

      evaluation.claimRun(persistence.handle(), "invalid-claimed-artifact");
      assertThrows(
          IshClient.IshException.class,
          () -> evaluation.saveClaimedRun(
              persistence.handle(), "invalid-claimed-artifact", incomplete));
    }
  }

  @Test
  void approvalResumeBlankSnapshotIdValidationComesFromRust() {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    Path database;
    try {
      database = Files.createTempFile("ish-blank-snapshot-", ".db");
    } catch (java.io.IOException error) {
      throw new RuntimeException(error);
    }
    try (var ish = new IshClient(Path.of(library));
        var persistence = new PersistenceStore(ish, database.toString(), null, null, null)) {
      var support = new ApprovalResumeSupport(ish, persistence.handle());
      var error = assertThrows(IshClient.IshException.class,
          () -> support.begin(" 	 ", null, true, null));
      assertEquals("snapshot_id must not be empty", error.getMessage());
    } finally {
      try {
        Files.deleteIfExists(database);
        Files.deleteIfExists(Path.of(database + "-wal"));
        Files.deleteIfExists(Path.of(database + "-shm"));
      } catch (java.io.IOException error) {
        throw new RuntimeException(error);
      }
    }
  }

  @Test
  void approvalResumeSupportUsesSharedRustClaimLifecycleWhenNativeLibraryIsConfigured() {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    try (var ish = new IshClient(Path.of(library))) {
      String handle =
          ish.invoke("persistence.create", mapper.createObjectNode().put("mode", "Memory"))
              .path("handle")
              .asText();
      var snapshot =
          mapper
              .createObjectNode()
              .put("snapshot_id", "snap_java_resume")
              .put("trace_id", "tr_java_resume")
              .put("status", "pending_approval")
              .put("step_index", 0)
              .put("history_json", "[]")
              .put(
                  "pending_actions_json",
                  "[{\"id\":\"call-1\",\"name\":\"write\",\"arguments\":{}}]");
      ish.invoke(
          "persistence.snapshot.save",
          mapper
              .createObjectNode()
              .put("handle", handle)
              .put("snapshot_id", "snap_java_resume")
              .set("payload", snapshot));

      var resume = new ApprovalResumeSupport(ish, handle);
      var session = resume.begin("snap_java_resume");
      assertEquals(
          "approval:snap_java_resume:call-1",
          session.plan().path("actions").get(0).path("intent_id").asText());
      resume.saveProgress(
          session, (com.fasterxml.jackson.databind.node.ArrayNode) session.plan().path("history"));
      assertEquals(2, session.revision());
      assertEquals("resumed", session.snapshot().path("status").asText());
      assertEquals(
          ish.invoke(
                  "persistence.snapshot.get",
                  mapper.createObjectNode().put("handle", handle).put("snapshot_id", "snap_java_resume"))
              .path("payload"),
          session.snapshot());
      resume.finish(session);
      assertEquals(
          "completed",
          ish.invoke(
                  "persistence.snapshot.get_resume_claim",
                  mapper
                      .createObjectNode()
                      .put("handle", handle)
                      .put("snapshot_id", "snap_java_resume"))
              .path("claim")
              .path("status")
              .asText());
    }
  }

  @Test
  void approvalResumeSupportComposesHostCallbacksAroundSharedRustLifecycle() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    try (var ish = new IshClient(Path.of(library))) {
      String handle =
          ish.invoke("persistence.create", mapper.createObjectNode().put("mode", "Memory"))
              .path("handle")
              .asText();
      String snapshotId = "snap_java_resume_lifecycle";
      var snapshot =
          mapper
              .createObjectNode()
              .put("snapshot_id", snapshotId)
              .put("trace_id", "tr_java_resume_lifecycle")
              .put("status", "pending_approval")
              .put("step_index", 4)
              .put("history_json", "[]")
              .put(
                  "pending_actions_json",
                  "[{\"id\":\"call-2\",\"name\":\"write\",\"arguments\":{}}]")
              .put("environment_json", "{\"file_hashes\":{\"source.txt\":\"old-hash\"}}");
      ish.invoke(
          "persistence.snapshot.save",
          mapper
              .createObjectNode()
              .put("handle", handle)
              .put("snapshot_id", snapshotId)
              .set("payload", snapshot));
      var support = new ApprovalResumeSupport(ish, handle);
      var environmentRoot = Files.createTempDirectory("ish-java-resume-drift-");
      Files.writeString(environmentRoot.resolve("source.txt"), "current");
      var driftError =
          org.junit.jupiter.api.Assertions.assertThrows(
              ApprovalResumeSupport.ApprovalEnvironmentDriftException.class,
              () ->
                  support.resume(
                      snapshotId,
                      null,
                      true,
                      null,
                      true,
                      "raise",
                      environmentRoot.toString(),
                      action -> "written",
                      context -> "unreachable"));
      assertEquals("old-hash", driftError.drift().path("source.txt").get(0).asText());
      assertEquals(
          null,
          ish.invoke(
                  "persistence.snapshot.get_resume_claim",
                  mapper.createObjectNode().put("handle", handle).put("snapshot_id", snapshotId))
              .path("claim")
              .textValue());

      String result =
          support.resume(
              snapshotId,
              null,
              true,
              null,
              true,
              "warn",
              environmentRoot.toString(),
              action -> {
                assertEquals(
                    "approval:" + snapshotId + ":call-2", action.path("idempotency_key").asText());
                return "written";
              },
              context -> {
                assertEquals(
                    "written",
                    context.history().get(context.history().size() - 1).path("content").asText());
                assertTrue(context.environmentWarning().contains("1 files modified"));
                assertEquals(
                    "old-hash", context.environmentDrift().path("source.txt").get(0).asText());
                assertEquals(5, context.snapshot().path("step_index").asInt());
                return "continued";
              });
      assertEquals("continued", result);
      assertEquals(
          "completed",
          ish.invoke(
                  "persistence.snapshot.get_resume_claim",
                  mapper.createObjectNode().put("handle", handle).put("snapshot_id", snapshotId))
              .path("claim")
              .path("status")
              .asText());
      assertEquals(
          "Completed",
          ish.invoke(
                  "persistence.intent.get_by_key",
                  mapper
                      .createObjectNode()
                      .put("handle", handle)
                      .put("idempotency_key", "approval:" + snapshotId + ":call-2"))
              .path("intent")
              .path("status")
              .asText());

      String failingId = "snap_java_resume_failure";
      var failingSnapshot =
          snapshot
              .deepCopy()
              .put("snapshot_id", failingId)
              .put("trace_id", "tr_java_resume_failure");
      ish.invoke(
          "persistence.snapshot.save",
          mapper
              .createObjectNode()
              .put("handle", handle)
              .put("snapshot_id", failingId)
              .set("payload", failingSnapshot));
      org.junit.jupiter.api.Assertions.assertThrows(
          IllegalStateException.class,
          () ->
              support.resume(
                  failingId,
                  null,
                  true,
                  null,
                  action -> {
                    throw new IllegalStateException("host action failed");
                  },
                  context -> "unreachable"));
      assertEquals(
          "uncertain",
          ish.invoke(
                  "persistence.snapshot.get_resume_claim",
                  mapper.createObjectNode().put("handle", handle).put("snapshot_id", failingId))
              .path("claim")
              .path("status")
              .asText());
      assertEquals(
          "ManualReconciliationRequired",
          ish.invoke(
                  "persistence.intent.get_by_key",
                  mapper
                      .createObjectNode()
                      .put("handle", handle)
                      .put("idempotency_key", "approval:" + failingId + ":call-2"))
              .path("intent")
              .path("status")
              .asText());
    }
  }

  @Test
  void approvalResumeSupportPersistsFollowOnApprovalThroughRust() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    try (var ish = new IshClient(Path.of(library))) {
      String handle =
          ish.invoke("persistence.create", mapper.createObjectNode().put("mode", "Memory"))
              .path("handle")
              .asText();
      String snapshotId = "snap_java_reapproval";
      String nextSnapshotId = "snap_java_reapproval_next";
      var snapshot =
          mapper
              .createObjectNode()
              .put("snapshot_id", snapshotId)
              .put("trace_id", "tr_java_reapproval")
              .put("status", "pending_approval")
              .put("step_index", 0)
              .put("history_json", "[]")
              .put(
                  "pending_actions_json",
                  "[{\"id\":\"call-first\",\"name\":\"write\",\"arguments\":{}}]");
      ish.invoke(
          "persistence.snapshot.save",
          mapper
              .createObjectNode()
              .put("handle", handle)
              .put("snapshot_id", snapshotId)
              .set("payload", snapshot));

      var action = mapper.createObjectNode();
      action.put("id", "call-second").put("name", "write");
      action.set("arguments", mapper.createObjectNode().put("key", "second"));
      var history =
          mapper
              .createArrayNode()
              .add(mapper.createObjectNode().put("role", "user").put("content", "continue"));
      var signal =
          new ApprovalRequiredException(
              "confirm second write",
              action,
              nextSnapshotId,
              history,
              mapper.createObjectNode().put("doc", "current"),
              mapper.createObjectNode().put("parent", "inherited"));
      var support = new ApprovalResumeSupport(ish, handle);
      var raised =
          org.junit.jupiter.api.Assertions.assertThrows(
              ApprovalRequiredException.class,
              () ->
                  support.resume(
                      snapshotId,
                      null,
                      true,
                      null,
                      ignored -> "first complete",
                      context -> {
                        throw signal;
                      }));
      assertEquals(signal, raised);

      assertEquals(
          "completed",
          ish.invoke(
                  "persistence.snapshot.get_resume_claim",
                  mapper.createObjectNode().put("handle", handle).put("snapshot_id", snapshotId))
              .path("claim")
              .path("status")
              .asText());
      var next =
          ish.invoke(
                  "persistence.snapshot.get",
                  mapper
                      .createObjectNode()
                      .put("handle", handle)
                      .put("snapshot_id", nextSnapshotId))
              .path("payload");
      assertEquals("pending_approval", next.path("status").asText());
      assertEquals(
          "second",
          mapper
              .readTree(next.path("pending_actions_json").asText())
              .get(0)
              .path("arguments")
              .path("key")
              .asText());
      assertEquals(
          "current", mapper.readTree(next.path("source_data_json").asText()).path("doc").asText());
      assertEquals(
          "inherited",
          mapper
              .readTree(next.path("inherited_source_data_json").asText())
              .path("parent")
              .asText());
    }
  }

  @Test
  void transactionalSideEffectSupportUsesSharedCapabilityTierRecovery() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    try (var ish = new IshClient(Path.of(library))) {
      String handle =
          ish.invoke("persistence.create", mapper.createObjectNode().put("mode", "Memory"))
              .path("handle")
              .asText();
      var support = new TransactionalSideEffectSupport(ish, handle);
      var arguments = mapper.createObjectNode().put("amount", 5);
      var stable =
          new TransactionalSideEffectSupport.Request(
              "intent_java_stable",
              "step-1",
              "key_java_stable",
              "charge",
              arguments,
              TransactionalSideEffectSupport.CapabilityTier.StableIdempotency);
      AtomicInteger stableCalls = new AtomicInteger();
      var stableResult =
          support
              .execute(
                  stable,
                  (name, ignored, key) -> {
                    stableCalls.incrementAndGet();
                    return CompletableFuture.completedFuture(
                        mapper.getNodeFactory().textNode("charged"));
                  },
                  null)
              .toCompletableFuture()
              .join();
      assertEquals("charged", stableResult.asText());
      assertEquals(
          "charged",
          support
              .execute(
                  stable,
                  (name, ignored, key) -> {
                    stableCalls.incrementAndGet();
                    return CompletableFuture.completedFuture(
                        mapper.getNodeFactory().textNode("duplicate"));
                  },
                  null)
              .toCompletableFuture()
              .join()
              .asText());
      assertEquals(1, stableCalls.get());

      var status =
          new TransactionalSideEffectSupport.Request(
              "intent_java_status",
              "step-2",
              "key_java_status",
              "transfer",
              arguments,
              TransactionalSideEffectSupport.CapabilityTier.StatusLookup);
      assertThrows(
          CompletionException.class,
          () ->
              support
                  .execute(
                      status,
                      (name, ignored, key) ->
                          CompletableFuture.failedFuture(
                              new IllegalStateException("provider timed out")),
                      null)
                  .toCompletableFuture()
                  .join());
      AtomicInteger statusExecutions = new AtomicInteger();
      var recovered =
          support
              .execute(
                  status,
                  (name, ignored, key) -> {
                    statusExecutions.incrementAndGet();
                    return CompletableFuture.completedFuture(
                        mapper.getNodeFactory().textNode("duplicate"));
                  },
                  key ->
                      CompletableFuture.completedFuture(
                          Optional.of(mapper.getNodeFactory().textNode("settled"))))
              .toCompletableFuture()
              .join();
      assertEquals("settled", recovered.asText());
      assertEquals(0, statusExecutions.get());

      var miss =
          new TransactionalSideEffectSupport.Request(
              "intent_java_status_miss",
              "step-miss",
              "key_java_status_miss",
              "transfer",
              arguments,
              TransactionalSideEffectSupport.CapabilityTier.StatusLookup);
      assertThrows(
          CompletionException.class,
          () ->
              support
                  .execute(
                      miss,
                      (name, ignored, key) ->
                          CompletableFuture.failedFuture(new IllegalStateException("crash after commit")),
                      null)
                  .toCompletableFuture()
                  .join());
      var retried =
          support
              .execute(
                  miss,
                  (name, ignored, key) ->
                      CompletableFuture.completedFuture(
                          mapper.getNodeFactory().textNode("retried")),
                  key -> CompletableFuture.completedFuture(Optional.empty()))
              .toCompletableFuture()
              .join();
      assertEquals("retried", retried.asText());

      var uncertain =
          new TransactionalSideEffectSupport.Request(
              "intent_java_status_uncertain",
              "step-uncertain",
              "key_java_status_uncertain",
              "transfer",
              arguments,
              TransactionalSideEffectSupport.CapabilityTier.StatusLookup);
      assertThrows(
          CompletionException.class,
          () ->
              support
                  .execute(
                      uncertain,
                      (name, ignored, key) ->
                          CompletableFuture.failedFuture(new IllegalStateException("crash after commit")),
                      null)
                  .toCompletableFuture()
                  .join());
      assertThrows(
          CompletionException.class,
          () ->
              support
                  .execute(
                      uncertain,
                      (name, ignored, key) ->
                          CompletableFuture.completedFuture(
                              mapper.getNodeFactory().textNode("must not execute")),
                      key -> CompletableFuture.failedFuture(new IllegalStateException("lookup unavailable")))
                  .toCompletableFuture()
                  .join());
      assertEquals(
          "ManualReconciliationRequired",
          ish.invoke(
                  "persistence.intent.get_by_key",
                  mapper.createObjectNode().put("handle", handle).put("idempotency_key", uncertain.idempotencyKey()))
              .path("intent")
              .path("status")
              .asText());
    }
  }

  @Test
  void skillCatalogUsesRustSharedOperationsWhenNativeLibraryIsConfigured() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    try (var ish = new IshClient(Path.of(library));
        var catalog = new SkillCatalog(ish);
        var memory = new MemoryStore(ish);
        var jobs = new AsyncJobStore(ish);
        var workflow = new DurableWorkflow(ish, "hash-check");
        var events = new EventBus(ish);
        var mailbox = new BoundedMailbox(ish);
        var context = new ContextStore(ish);
        var objects = new DataTables.ObjectTable(ish);
        var blobs = new DataTables.BlobTable(ish);
        var scratchpad = new LwwScratchpad(ish, "test-node")) {
      Path fingerprintDirectory = Files.createTempDirectory("ish-fingerprint-");
      Path fingerprintPath = fingerprintDirectory.resolve("source.txt");
      try {
        Files.writeString(fingerprintPath, "before");
        var fingerprint =
            NativeUtilities.captureEnvironmentFingerprint(
                ish, fingerprintDirectory.toString(), null);
        Files.writeString(fingerprintPath, "after");
        assertTrue(
            NativeUtilities.verifyEnvironmentIntegrity(ish, fingerprint).containsKey("source.txt"));
        JsonNode secretSchema =
            new com.fasterxml.jackson.databind.ObjectMapper()
                .readTree(
                    "{\"type\":\"object\",\"properties\":{\"account\":{\"type\":\"object\",\"properties\":{\"token\":{\"type\":\"string\",\"x-ish-secret-input\":true}}}}}");
        assertTrue(
            NativeUtilities.acceptsSecretPath(ish, List.of(), secretSchema, "account.token"));
        assertTrue(
            !NativeUtilities.acceptsSecretPath(ish, List.of(), secretSchema, "account.public"));
        String traceparent = "00-0123456789abcdef0123456789abcdef-0123456789abcdef-01";
        assertEquals(
            "0123456789abcdef0123456789abcdef",
            NativeUtilities.parseTraceContext(ish, traceparent)
                .path("traceparent")
                .path("trace_id")
                .asText());
        assertEquals(
            "00-0123456789abcdef0123456789abcdef-abcdef0123456789-01",
            NativeUtilities.formatTraceparent(
                ish, "0123456789abcdef0123456789abcdef", "abcdef0123456789"));
        assertEquals(
            "abcdef0123456789",
            NativeUtilities.deriveChildTraceContext(ish, traceparent, "abcdef0123456789")
                .path("traceparent")
                .path("parent_id")
                .asText());
        var aguiEvent =
            new AGUIEvent(
                ish,
                "thought",
                new com.fasterxml.jackson.databind.ObjectMapper()
                    .getNodeFactory()
                    .textNode("Analyzing query requirements..."),
                1.25);
        assertEquals(
            "event: thought\n"
                + "data: {\"event_type\": \"thought\", \"data\": \"Analyzing query"
                + " requirements...\", \"timestamp\": 1.25}\n\n",
            aguiEvent.toSse());
        var defaultAguiEvent =
            new AGUIEvent(
                ish,
                "status",
                new com.fasterxml.jackson.databind.ObjectMapper()
                    .getNodeFactory()
                    .textNode("ready"));
        assertTrue(Double.isFinite(defaultAguiEvent.timestamp()) && defaultAguiEvent.timestamp() > 0);
        try (var aguiStream = new AGUIStream(ish)) {
          aguiStream.emit(
              "token",
              new com.fasterxml.jackson.databind.ObjectMapper().getNodeFactory().textNode("Hello"));
          aguiStream.close();
          assertEquals("token", aguiStream.events().iterator().next().eventType());
        }
        assertEquals(
            "0123456789abcdef0123456789abcdef",
            NativeUtilities.buildOtlpSpan(
                    ish,
                    new NativeUtilities.OtlpSpanOptions(
                        "0123456789abcdef0123456789abcdef", "0123456789abcdef"))
                .path("traceId")
                .asText());
        assertTrue(NativeUtilities.generateId(ish, "sdk_", 12).matches("sdk_[0-9a-f]{12}"));
        assertTrue(NativeUtilities.modelSupportsTemperature(ish, "gpt-4.1"));
      } finally {
        Files.deleteIfExists(fingerprintPath);
        Files.deleteIfExists(fingerprintDirectory);
      }
      var evaluation = new EvaluationClient(ish);
      assertEquals(4, evaluation.normalizeConcurrency(null));
      assertEquals(1, evaluation.normalizeConcurrency(0));
      assertEquals(3, evaluation.normalizeConcurrency(3));
      var mcp = new McpProtocol(ish);
      catalog.register("incident-review", "Review an incident", "Check the timeline and evidence.");
      assertEquals("Check the timeline and evidence.", catalog.get("incident-review"));
      assertEquals("incident-review", catalog.search("incident").getFirst());
      assertTrue(catalog.catalogPrompt().contains("incident-review"));
      assertEquals(
          "## Available Skills (use `read_skill(name)`)\n- `incident-review`: Review an incident",
          catalog.catalogPrompt(40, "compact"));
      assertThrows(IshClient.IshException.class, () -> catalog.catalogPrompt(40, "unknown"));
      Path defaultReferenceRoot = Files.createTempDirectory("ish-skill-references-");
      Path referenceFile =
          Files.createDirectories(defaultReferenceRoot.resolve("references")).resolve("details.md");
      try {
        Files.writeString(referenceFile, "Reference details");
        assertEquals(
            catalog.listFiles(defaultReferenceRoot.toString()),
            catalog.listFiles(defaultReferenceRoot.toString(), "references"));
        assertTrue(
            catalog.listFiles(defaultReferenceRoot.toString()).stream()
                .anyMatch(path -> path.endsWith("details.md")));
      } finally {
        Files.deleteIfExists(referenceFile);
        Files.deleteIfExists(referenceFile.getParent());
        Files.deleteIfExists(defaultReferenceRoot);
      }
      var activatedSkill = catalog.activate("incident-review", List.of("legacy"), 1);
      assertEquals("Review an incident", activatedSkill.description());
      assertEquals("Check the timeline and evidence.", activatedSkill.content());
      assertEquals(List.of("incident-review"), activatedSkill.activeSkills());
      assertEquals(List.of("legacy"), activatedSkill.evicted());
      var activation = catalog.activationTransition(List.of("alpha", "beta"), "gamma", 2);
      assertEquals(List.of("beta", "gamma"), activation.activeSkills());
      assertEquals(List.of("alpha"), activation.evicted());
      var deactivation =
          catalog.activationTransition(activation.activeSkills(), "beta", null, "deactivate");
      assertEquals(List.of("gamma"), deactivation.activeSkills());
      assertEquals(List.of(), deactivation.evicted());
      assertEquals("skills.activate", catalog.agentTools(1).get(2).path("operation").asText());
      var nativeActivation = catalog.activateCurrent("incident-review", 1);
      assertEquals(List.of("incident-review"), nativeActivation.activeSkills());
      catalog.register("deployment", "Deploy safely", "Use a rollback plan.");
      nativeActivation = catalog.activateCurrent("deployment", 1);
      assertEquals(List.of("deployment"), nativeActivation.activeSkills());
      assertEquals(List.of("incident-review"), nativeActivation.evicted());
      assertEquals(List.of("deployment"), catalog.activeSkills());
      assertEquals(List.of(), catalog.deactivateCurrent("deployment"));
      Path skillRoot = Files.createTempDirectory("ish-skills-");
      Path skillManifest =
          Files.createDirectories(skillRoot.resolve("deployment")).resolve("SKILL.md");
      try {
        Files.writeString(
            skillManifest,
            "---\n"
                + "name: deployment\n"
                + "description: Release safety checks\n"
                + "---\n"
                + "Verify the rollback plan.");
        SkillCatalog.SkillLoadResult loaded = catalog.addSearchPath(skillRoot.toString());
        assertEquals(List.of("deployment"), loaded.loaded());
        assertTrue(loaded.diagnostics().isEmpty());
        assertEquals("Verify the rollback plan.", catalog.get("deployment"));
        assertTrue(catalog.remove("deployment"));
        assertEquals(null, catalog.get("deployment"));
      } finally {
        Files.deleteIfExists(skillManifest);
        Files.deleteIfExists(skillManifest.getParent());
        Files.deleteIfExists(skillRoot);
      }
      JsonNode composedTools =
          catalog
              .attachTools(
                  new IshClient.AgentRequest("mock", "Use catalog tools", "Find the release skill"),
                  1)
              .toJson()
              .path("tools");
      assertEquals("skills.search", composedTools.get(0).path("operation").asText());
      assertEquals("skills.get", composedTools.get(1).path("operation").asText());
      assertEquals("skills.activate", composedTools.get(2).path("operation").asText());
      assertEquals(1, composedTools.get(2).path("base_payload").path("max_active").asInt());
      assertEquals(
          composedTools.get(0).path("base_payload").path("handle").asText(),
          composedTools.get(1).path("base_payload").path("handle").asText());
      assertEquals(
          "Steps",
          catalog
              .parseMarkdown(
                  "---\nname: incident-review\ndescription: Review an incident\n---\nSteps")
              .path("body")
              .asText());
      memory.store("crimson-router", "Preserve the crimson router configuration.", "ops");
      assertEquals(
          "Preserve the crimson router configuration.", memory.get("crimson-router", "ops"));
      assertEquals(
          "crimson-router", memory.search("crimson-router", "ops").entries().getFirst().key());
      assertEquals(
          "[OPS] crimson-router: Preserve the crimson router configuration.",
          memory.recallFormatted("crimson-router", "ops"));
      assertTrue(memory.systemPromptBlock().contains("recall_memory"));
      JsonNode memoryTools =
          memory
              .attachTools(
                  new IshClient.AgentRequest("mock", "Use memory tools", "Recall the router"))
              .toJson()
              .path("tools");
      assertEquals("memory.recall", memoryTools.get(0).path("operation").asText());
      assertEquals("text", memoryTools.get(0).path("result_text_field").asText());
      assertEquals("memory.store", memoryTools.get(1).path("operation").asText());
      memory.clear();
      assertEquals(null, memory.get("crimson-router", "ops"));
      JsonNode job = jobs.launch("reviewer", "Inspect the change");
      assertEquals("running", job.path("status").asText());
      assertEquals(
          "completed",
          jobs.complete(job.path("job_id").asText(), "Looks good").path("status").asText());
      JsonNode workflowInput =
          new com.fasterxml.jackson.databind.ObjectMapper()
              .valueToTree(java.util.Map.of("text", "shared workflow"));
      JsonNode step = workflow.runStep("hash", "crypto.sha256", workflowInput);
      assertEquals("completed", step.path("status").asText());
      assertEquals(64, step.path("output").path("sha256").asText().length());
      assertEquals(1, workflow.steps().size());
      workflow.runStep("hash-repeat", "crypto.sha256", workflowInput);
      workflow.runStep("hash-repeat", "crypto.sha256", workflowInput);
      assertEquals(3, workflow.steps().size());
      assertFalse(
          workflow
              .steps()
              .get(1)
              .path("step_key")
              .asText()
              .equals(workflow.steps().get(2).path("step_key").asText()));
      String subscription = events.subscribe("task.*");
      assertEquals(
          "task.done",
          events
              .publish(
                  "task.done",
                  new com.fasterxml.jackson.databind.ObjectMapper()
                      .valueToTree(java.util.Map.of("ok", true)),
                  "worker")
              .path("topic")
              .asText());
      assertEquals(1, events.poll(subscription, 10).path("messages").size());
      assertTrue(events.unsubscribe(subscription));
      try (var mqttEvents = new EventBus(ish, "mqtt")) {
        String mqttSubscription = mqttEvents.subscribe("sensor.+");
        mqttEvents.publish(
            "sensor.cpu",
            new com.fasterxml.jackson.databind.ObjectMapper()
                .valueToTree(java.util.Map.of("value", 90)));
        mqttEvents.publish(
            "sensor.server.cpu",
            new com.fasterxml.jackson.databind.ObjectMapper()
                .valueToTree(java.util.Map.of("value", 95)));
        JsonNode mqttMessages = mqttEvents.poll(mqttSubscription, 10).path("messages");
        assertEquals(1, mqttMessages.size());
        assertEquals("{\"value\":90}", mqttMessages.get(0).asText());
        assertTrue(mqttEvents.unsubscribe(mqttSubscription));
      }
      JsonNode mcpRequest =
          mcp.clientRequest(
              new com.fasterxml.jackson.databind.ObjectMapper().getNodeFactory().numberNode(7),
              "tools/list",
              new com.fasterxml.jackson.databind.ObjectMapper().createObjectNode());
      assertEquals("tools/list", mcpRequest.path("method").asText());
      JsonNode mcpSchema =
          new com.fasterxml.jackson.databind.ObjectMapper()
              .readTree(
                  "{\"type\":\"object\",\"properties\":{\"count\":{\"type\":\"integer\"}},\"required\":[\"count\"]}");
      JsonNode legacyCompletion =
          mcp.completeResult(
              mcpRequest.path("id"),
              new com.fasterxml.jackson.databind.ObjectMapper().createObjectNode());
      JsonNode modernCompletion =
          mcp.completeResult(
              mcpRequest.path("id"),
              new com.fasterxml.jackson.databind.ObjectMapper().createObjectNode(),
              "generic",
              true);
      assertEquals(false, legacyCompletion.path("result").has("resultType"));
      assertEquals("complete", modernCompletion.path("result").path("resultType").asText());
      JsonNode emptyToolResult =
          new com.fasterxml.jackson.databind.ObjectMapper().readTree("{\"content\":[]}");
      assertEquals(
          false, mcp.completeTool(mcpRequest.path("id"), "ok").path("result").has("resultType"));
      assertEquals(
          false,
          mcp.completeToolResult(mcpRequest.path("id"), emptyToolResult)
              .path("result")
              .has("resultType"));
      JsonNode validStructuredResult =
          new com.fasterxml.jackson.databind.ObjectMapper()
              .readTree(
                  "{\"content\":[{\"type\":\"text\",\"text\":\"{\\\"count\\\":2}\"}],\"structuredContent\":{\"count\":2}}");
      JsonNode invalidStructuredResult =
          new com.fasterxml.jackson.databind.ObjectMapper()
              .readTree(
                  "{\"content\":[{\"type\":\"text\",\"text\":\"{\\\"count\\\":\\\"two\\\"}\"}],\"structuredContent\":{\"count\":\"two\"}}");
      assertEquals(
          false,
          mcp.completeToolResult(
                  mcpRequest.path("id"),
                  validStructuredResult,
                  mcpSchema,
                  false,
                  true,
                  "ish-mcp-server",
                  "1.0")
              .path("result")
              .path("isError")
              .asBoolean());
      assertEquals(
          true,
          mcp.completeToolResult(
                  mcpRequest.path("id"),
                  invalidStructuredResult,
                  mcpSchema,
                  false,
                  true,
                  "ish-mcp-server",
                  "1.0")
              .path("result")
              .path("isError")
              .asBoolean());
      var serverOutputSchema =
          new com.fasterxml.jackson.databind.ObjectMapper()
              .readTree(
                  "{\"type\":\"object\",\"properties\":{\"result\":{\"type\":\"integer\"}},\"required\":[\"result\"]}");
      var completionResult = new com.fasterxml.jackson.databind.ObjectMapper().createObjectNode();
      completionResult.set(
          "completion",
          new com.fasterxml.jackson.databind.ObjectMapper()
              .createObjectNode()
              .set(
                  "values",
                  new com.fasterxml.jackson.databind.ObjectMapper()
                      .createArrayNode()
                      .add("catalog")));
      var mcpServer =
          new McpServer(
              ish,
              List.of(
                  new McpServer.Tool(
                      "increment",
                      args ->
                          java.util.concurrent.CompletableFuture.completedFuture(
                              new com.fasterxml.jackson.databind.ObjectMapper()
                                  .createObjectNode()
                                  .put("result", args.path("value").asInt() + 1)),
                      null,
                      new com.fasterxml.jackson.databind.ObjectMapper()
                          .readTree(
                              "{\"type\":\"object\",\"properties\":{\"value\":{\"type\":\"integer\"}},\"required\":[\"value\"]}"),
                      serverOutputSchema)),
              List.of(
                  new McpServer.Resource(
                      "file:///guide",
                      "guide",
                      uri -> {
                        var content =
                            new com.fasterxml.jackson.databind.ObjectMapper()
                                .createObjectNode()
                                .put("uri", uri)
                                .put("text", "Use Rust dispatch.");
                        return java.util.concurrent.CompletableFuture.completedFuture(
                            new com.fasterxml.jackson.databind.ObjectMapper()
                                .createObjectNode()
                                .set(
                                    "contents",
                                    new com.fasterxml.jackson.databind.ObjectMapper()
                                        .createArrayNode()
                                        .add(content)));
                      },
                      null,
                      "text/plain")),
              List.of(
                  new McpServer.ResourceTemplate(
                      "file:///docs/{path}",
                      "document",
                      arguments -> {
                        String path = arguments.path("path").asText();
                        var content =
                            new com.fasterxml.jackson.databind.ObjectMapper()
                                .createObjectNode()
                                .put("uri", "file:///docs/" + path)
                                .put("text", "Document " + path);
                        return java.util.concurrent.CompletableFuture.completedFuture(
                            new com.fasterxml.jackson.databind.ObjectMapper()
                                .createObjectNode()
                                .set(
                                    "contents",
                                    new com.fasterxml.jackson.databind.ObjectMapper()
                                        .createArrayNode()
                                        .add(content)));
                      },
                      null,
                      "text/plain")),
              List.of(
                  new McpServer.Prompt(
                      "review",
                      args -> {
                        var message =
                            new com.fasterxml.jackson.databind.ObjectMapper()
                                .createObjectNode()
                                .put("role", "user");
                        message.set(
                            "content",
                            new com.fasterxml.jackson.databind.ObjectMapper()
                                .createObjectNode()
                                .put("type", "text")
                                .put("text", "Review " + args.path("topic").asText()));
                        return java.util.concurrent.CompletableFuture.completedFuture(
                            new com.fasterxml.jackson.databind.ObjectMapper()
                                .createObjectNode()
                                .set(
                                    "messages",
                                    new com.fasterxml.jackson.databind.ObjectMapper()
                                        .createArrayNode()
                                        .add(message)));
                      },
                      List.of(
                          new com.fasterxml.jackson.databind.ObjectMapper()
                              .readTree("{\"name\":\"topic\",\"required\":true}")),
                      "Review a topic")),
              "example",
              "2.0.0",
              "Use the catalog tool.",
              (reference, argument, completionContext) ->
                  java.util.concurrent.CompletableFuture.completedFuture(completionResult));
      var toolCall =
          new com.fasterxml.jackson.databind.ObjectMapper()
              .readTree(
                  "{\"jsonrpc\":\"2.0\",\"id\":21,\"method\":\"tools/call\",\"params\":{\"name\":\"increment\",\"arguments\":{\"value\":4}}}");
      var serverToolResult = mcpServer.handleRequest(toolCall).toCompletableFuture().join();
      assertEquals(
          5, serverToolResult.path("result").path("structuredContent").path("result").asInt());
      var resourceCall =
          new com.fasterxml.jackson.databind.ObjectMapper()
              .readTree(
                  "{\"jsonrpc\":\"2.0\",\"id\":22,\"method\":\"resources/read\",\"params\":{\"uri\":\"file:///guide\"}}");
      assertEquals(
          "Use Rust dispatch.",
          mcpServer
              .handleRequest(resourceCall)
              .toCompletableFuture()
              .join()
              .path("result")
              .path("contents")
              .get(0)
              .path("text")
              .asText());
      var binaryMcpServer =
          new McpServer(
              ish,
              List.of(),
              List.of(
                  new McpServer.Resource(
                      "file://binary",
                      "binary",
                      uri ->
                          java.util.concurrent.CompletableFuture.completedFuture(
                              new byte[] {0, 127, (byte) 255, 10}),
                      null,
                      "application/octet-stream")),
              List.of(),
              List.of(),
              "binary-test",
              "1.0.0",
              null,
              null);
      var binaryResourceCall =
          new com.fasterxml.jackson.databind.ObjectMapper()
              .readTree(
                  "{\"jsonrpc\":\"2.0\",\"id\":26,\"method\":\"resources/read\",\"params\":{\"uri\":\"file://binary\"}}");
      assertEquals(
          "AH//Cg==",
          binaryMcpServer
              .handleRequest(binaryResourceCall)
              .toCompletableFuture()
              .join()
              .path("result")
              .path("contents")
              .get(0)
              .path("blob")
              .asText());
      var promptCall =
          new com.fasterxml.jackson.databind.ObjectMapper()
              .readTree(
                  "{\"jsonrpc\":\"2.0\",\"id\":23,\"method\":\"prompts/get\",\"params\":{\"name\":\"review\",\"arguments\":{\"topic\":\"parity\"}}}");
      var serverPromptResult = mcpServer.handleRequest(promptCall).toCompletableFuture().join();
      assertEquals(
          "Review a topic", serverPromptResult.path("result").path("description").asText());
      assertEquals(
          "Review parity",
          serverPromptResult
              .path("result")
              .path("messages")
              .get(0)
              .path("content")
              .path("text")
              .asText());
      var templateCall =
          new com.fasterxml.jackson.databind.ObjectMapper()
              .readTree(
                  "{\"jsonrpc\":\"2.0\",\"id\":24,\"method\":\"resources/read\",\"params\":{\"uri\":\"file:///docs/start\"}}");
      assertEquals(
          "Document start",
          mcpServer
              .handleRequest(templateCall)
              .toCompletableFuture()
              .join()
              .path("result")
              .path("contents")
              .get(0)
              .path("text")
              .asText());
      var completionCall =
          new com.fasterxml.jackson.databind.ObjectMapper()
              .readTree(
                  "{\"jsonrpc\":\"2.0\",\"id\":25,\"method\":\"completion/complete\",\"params\":{\"ref\":{\"type\":\"ref/prompt\",\"name\":\"review\"},\"argument\":{\"name\":\"topic\",\"value\":\"par\"}}}");
      assertEquals(
          "catalog",
          mcpServer
              .handleRequest(completionCall)
              .toCompletableFuture()
              .join()
              .path("result")
              .path("completion")
              .path("values")
              .get(0)
              .asText());
      var stdioOutput = new java.io.ByteArrayOutputStream();
      mcpServer.runStdio(
          new java.io.ByteArrayInputStream(
              "{\"jsonrpc\":\"2.0\",\"id\":26,\"method\":\"tools/list\"}\n"
                  .getBytes(java.nio.charset.StandardCharsets.UTF_8)),
          stdioOutput);
      assertEquals(
          "increment",
          new com.fasterxml.jackson.databind.ObjectMapper()
              .readTree(stdioOutput.toByteArray())
              .path("result")
              .path("tools")
              .get(0)
              .path("name")
              .asText());
      JsonNode mcpPage =
          mcp.catalogPage(
              new com.fasterxml.jackson.databind.ObjectMapper()
                  .valueToTree(
                      java.util.Map.of(
                          "tools",
                          List.of(java.util.Map.of("name", "lookup")),
                          "nextCursor",
                          "cursor-1")),
              "tools");
      assertEquals("cursor-1", mcpPage.path("next_cursor").asText());
      assertTrue(mcp.shouldContinueCatalog("cursor-1", List.of(), 1));
      try (var a2a = new AgentProtocols.A2ARouter(ish);
          var acp =
              new AgentProtocols.ACPServer(
                  ish,
                  prompt ->
                      java.util.concurrent.CompletableFuture.completedFuture(
                          "handled: " + prompt))) {
        a2a.registerEndpoint(
            "worker",
            message ->
                java.util.concurrent.CompletableFuture.completedFuture(
                    new com.fasterxml.jackson.databind.ObjectMapper()
                        .valueToTree(
                            "received: " + message.path("payload").path("task").asText())));
        JsonNode routed =
            a2a.request("client", "worker", "delegate", java.util.Map.of("task", "review")).join();
        assertEquals("received: review", routed.asText());
        assertEquals(1, a2a.history(null, null).size());
        assertTrue(
            acp.handleMessage("{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}")
                .toCompletableFuture()
                .join()
                .path("result")
                .path("capabilities")
                .path("sessions")
                .asBoolean());
        JsonNode created =
            acp.handleMessage("{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session/create\"}")
                .toCompletableFuture()
                .join();
        String sessionId = created.path("result").path("sessionId").asText();
        JsonNode response =
            acp.handleMessage(
                    "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"session/prompt\",\"params\":{\"sessionId\":\""
                        + sessionId
                        + "\",\"prompt\":\"check build\"}}")
                .toCompletableFuture()
                .join();
        assertEquals("handled: check build", response.path("result").path("response").asText());
        assertEquals("ready", acp.sessionStatus(sessionId));
      }
      assertEquals(
          1,
          mailbox.send(
              "telemetry",
              new com.fasterxml.jackson.databind.ObjectMapper()
                  .valueToTree(java.util.Map.of("value", 1))));
      assertEquals("telemetry", mailbox.pop().path("topic").asText());
      assertEquals(0, mailbox.stats().path("len").asInt());
      Path sandboxDirectory = Files.createTempDirectory("ish-native-sandbox-");
      try (var localSandbox = new Sandbox(ish, sandboxDirectory.toString())) {
        var webTools = WebTools.agentTools(ish);
        assertEquals(
            List.of("fetch_page"),
            webTools.stream().map(tool -> tool.path("name").asText()).toList());
        assertEquals("web.fetch_page", webTools.get(0).path("operation").asText());
        assertTrue(
            WebTools.fetchPage(ish, "file:///tmp/blocked")
                .startsWith("Error fetching file:///tmp/blocked:"));
        var agentTools = localSandbox.agentTools();
        assertEquals(
            List.of(
                "read_file", "write_file", "edit_file", "delete", "ls", "glob", "grep", "execute"),
            agentTools.stream().map(tool -> tool.path("name").asText()).toList());
        assertEquals(
            localSandbox.handle(), agentTools.get(0).path("base_payload").path("handle").asText());
        localSandbox.writeFile("notes.txt", "initial value");
        localSandbox.editFile("notes.txt", "initial", "updated");
        assertTrue(localSandbox.readFile("notes.txt").contains("updated value"));
        assertTrue(localSandbox.grep("updated", ".", true).contains("notes.txt"));
        Sandbox.ProcessExecution process = localSandbox.executeProcess("echo shared");
        assertTrue(process.stdout().contains("shared"));
        assertEquals(0, process.exitCode());
        assertFalse(process.timedOut());
        Sandbox.ProcessExecution processSandbox =
            localSandbox.executeProcessSandbox("echo process-sandbox-ready");
        assertTrue(processSandbox.stdout().contains("process-sandbox-ready"));
        assertEquals(0, processSandbox.exitCode());
        if (localSandbox.kernelIsolationBackend() != null) {
          Sandbox.ProcessExecution kernel =
              localSandbox.executeKernelProcess("echo kernel-ready", 3000, null, null, false);
          assertEquals(localSandbox.kernelIsolationBackend(), kernel.isolationBackend());
          assertTrue(kernel.stdout().contains("kernel-ready"));
        } else {
          assertTrue(
              assertThrows(
                      IshClient.IshException.class,
                      () ->
                          localSandbox.executeKernelProcess(
                              "echo must-not-run", 3000, null, null, false))
                  .getMessage()
                  .contains("refusing to run unrestricted"));
        }
        Sandbox.WasiResult wasi =
            localSandbox.runWasiModule(
                java.util.Base64.getDecoder()
                    .decode("AGFzbQEAAAABBAFgAAADAgEABwoBBl9zdGFydAAACgQBAgAL"),
                null,
                List.of(),
                java.util.Map.of(),
                new byte[0],
                null);
        assertEquals(0, wasi.exitCode());
        assertEquals(0, wasi.stdout().length);
        assertTrue(
            localSandbox
                .assessProfile(
                    new com.fasterxml.jackson.databind.ObjectMapper().createObjectNode(),
                    new com.fasterxml.jackson.databind.ObjectMapper().createObjectNode())
                .has("accepted"));
      } finally {
        Files.deleteIfExists(sandboxDirectory.resolve("notes.txt"));
        Files.deleteIfExists(sandboxDirectory);
      }
      try (var permissions =
              new PermissionsManager(
                  ish,
                  List.of(new PermissionsManager.Rule(List.of("/tmp/*"), List.of("read"), "allow")),
                  "deny");
          var policy = new DataPlanePolicy(ish);
          var masker = new SecretMasker(ish, List.of("known-secret-value"))) {
        assertTrue(permissions.check("read", "/tmp/item"));
        assertTrue(!permissions.check("write", "/tmp/item"));
        assertTrue(policy.check("worker", "lookup", "store"));
        assertTrue(!masker.mask("known-secret-value").contains("known-secret-value"));
        assertTrue(!masker.sessionId().isBlank());
        assertTrue(!masker.tenantId().isBlank());
        assertEquals(3600.0, masker.defaultTtlSecs());
        try (var defaultPermissions = new PermissionsManager(ish)) {
          assertTrue(defaultPermissions.check("read", "any/path"));
        }
        String token =
            masker.registerCapability(
                "capability-secret-1",
                new SecretMasker.CapabilityOptions(
                    "vault",
                    "worker-*",
                    List.of("payments.*"),
                    List.of("payload.credentials.*"),
                    30.0));
        assertTrue(masker.hasToken(token));
        assertTrue(masker.isValidToken(token));
        assertEquals(
            "capability-secret-1",
            masker.resolveSecretReference(
                token, "worker-7", "payments.charge", "payload.credentials.api_key", null));
        var nested = new com.fasterxml.jackson.databind.ObjectMapper().createObjectNode();
        nested.putObject("payload").putObject("credentials").put("api_key", token);
        var unmasked =
            masker.unmaskNested(
                nested,
                new SecretMasker.UnmaskOptions("worker-7", "payments.charge", "", null, true));
        assertEquals(
            "capability-secret-1",
            unmasked.path("payload").path("credentials").path("api_key").asText());
        assertTrue(masker.revoke(token));
        assertTrue(!masker.isValidToken(token));
        assertTrue(
            new SecurityClient(ish)
                .checkDomain("https://allowed.test/path", List.of("allowed.test"), false));
      }
      Path mailboxDirectory = Files.createTempDirectory("ish-durable-mailbox-");
      Path mailboxPath = mailboxDirectory.resolve("mailbox.sqlite");
      try (var durableMailbox = new DurableMailbox(ish, mailboxPath.toString())) {
        long sequence =
            durableMailbox.send(
                "jobs.review",
                new com.fasterxml.jackson.databind.ObjectMapper()
                    .valueToTree(java.util.Map.of("task", "inspect")));
        JsonNode claim = durableMailbox.claim();
        assertEquals(sequence, claim.path("message").path("seq").asLong());
        assertTrue(durableMailbox.ack(sequence, claim.path("lease_token").asText()));
        assertEquals(0, durableMailbox.stats().path("len").asInt());
      } finally {
        Files.deleteIfExists(mailboxPath);
        Files.deleteIfExists(mailboxDirectory);
      }
      JsonNode evalResult =
          evaluation.evaluateCase(
              new com.fasterxml.jackson.databind.ObjectMapper()
                  .valueToTree(
                      java.util.Map.of(
                          "content",
                          "status: ready",
                          "history",
                          List.of(),
                          "duration_ms",
                          4,
                          "total_tokens",
                          8,
                          "total_cost_usd",
                          0,
                          "expected_output_contains",
                          "ready")));
      assertTrue(evalResult.path("passed").asBoolean());
      JsonNode evalCase =
          new com.fasterxml.jackson.databind.ObjectMapper()
              .valueToTree(
                  java.util.Map.of(
                      "id",
                      evaluation.caseId("ready status"),
                      "input",
                      "ready status",
                      "observed",
                      java.util.Map.of(
                          "content",
                          "status: ready",
                          "history",
                          List.of(),
                          "duration_ms",
                          4,
                          "total_tokens",
                          8,
                          "total_cost_usd",
                          0),
                      "expected",
                      java.util.Map.of("expected_output_contains", "ready")));
      JsonNode artifact = evaluation.buildArtifact(List.of(evalCase));
      assertEquals(0, evaluation.diff(artifact, artifact).path("changed").size());
      assertEquals(
          artifact.path("input_sha256").asText(),
          evaluation.replayArtifact(artifact).path("input_sha256").asText());
      AgentEvaluator agentEvaluator =
          new AgentEvaluator(
              evaluation,
              prompt ->
                  new com.fasterxml.jackson.databind.ObjectMapper()
                      .valueToTree(
                          java.util.Map.of(
                              "content",
                              "42",
                              "history",
                              List.of(),
                              "total_tokens",
                              2,
                              "total_cost_usd",
                              0.0,
                              "trace_id",
                              "eval-test")));
      JsonNode evaluatedSuite =
          agentEvaluator.runCases(
              List.of(new EvaluationClient.EvalCase("Answer").expectedOutputContains("42")),
              2,
              true,
              true,
              null,
              null);
      assertEquals(1, evaluatedSuite.path("passed").asInt());
      assertTrue(
          evaluatedSuite.path("results").get(0).path("case_id").asText().startsWith("case_"));
      assertEquals(
          "42",
          evaluatedSuite
              .path("artifact")
              .path("source_cases")
              .get(0)
              .path("observed")
              .path("content")
              .asText());
      AgentEvaluator failingEvaluator =
          new AgentEvaluator(
              evaluation,
              prompt -> {
                throw new IllegalStateException("é".repeat(4100));
              });
      JsonNode failedCase = failingEvaluator.runCase(new EvaluationClient.EvalCase("Fail"));
      assertEquals(false, failedCase.path("passed").asBoolean());
      assertEquals(
          4096,
          failedCase
              .path("execution_error")
              .asText()
              .codePointCount(0, failedCase.path("execution_error").asText().length()));
      assertThrows(
          java.util.concurrent.CancellationException.class,
          () ->
              new AgentEvaluator(
                      evaluation,
                      prompt -> {
                        throw new java.util.concurrent.CancellationException("cancelled");
                      })
                  .runCase(new EvaluationClient.EvalCase("Cancel")));
      try (var cancellationToken = ish.newCancellationToken()) {
        var callbackEntered = new java.util.concurrent.CountDownLatch(1);
        var cancellableEvaluator =
            new AgentEvaluator(
                evaluation,
                (prompt, token) -> {
                  callbackEntered.countDown();
                  while (!token.isCancelled()) Thread.onSpinWait();
                  throw new java.util.concurrent.CancellationException("evaluation cancelled");
                });
        var executor = java.util.concurrent.Executors.newSingleThreadExecutor();
        try {
          var activeRun =
              executor.submit(
                  () ->
                      cancellableEvaluator.runCase(
                          new EvaluationClient.EvalCase("Cancel while running"),
                          cancellationToken));
          assertTrue(callbackEntered.await(5, java.util.concurrent.TimeUnit.SECONDS));
          cancellationToken.cancel();
          var cancelled =
              assertThrows(
                  java.util.concurrent.ExecutionException.class,
                  () -> activeRun.get(5, java.util.concurrent.TimeUnit.SECONDS));
          assertTrue(
              cancelled.getCause() instanceof java.util.concurrent.CancellationException,
              String.valueOf(cancelled.getCause()));
        } finally {
          executor.shutdownNow();
        }
      }
      try (var cancellationToken = ish.newCancellationToken()) {
        var callbacksStarted = new java.util.concurrent.CountDownLatch(2);
        var callbacksStopped = new java.util.concurrent.CountDownLatch(2);
        var suiteEvaluator =
            new AgentEvaluator(
                evaluation,
                (prompt, token) -> {
                  callbacksStarted.countDown();
                  try {
                    while (!token.isCancelled())
                      java.util.concurrent.locks.LockSupport.parkNanos(1_000_000);
                    throw new java.util.concurrent.CancellationException("suite cancelled");
                  } finally {
                    callbacksStopped.countDown();
                  }
                });
        var executor = java.util.concurrent.Executors.newSingleThreadExecutor();
        try {
          var suiteRun =
              executor.submit(
                  () ->
                      suiteEvaluator.runCases(
                          List.of(
                              new EvaluationClient.EvalCase("suite case one"),
                              new EvaluationClient.EvalCase("suite case two")),
                          2,
                          false,
                          true,
                          null,
                          null,
                          cancellationToken));
          assertTrue(callbacksStarted.await(5, java.util.concurrent.TimeUnit.SECONDS));
          cancellationToken.cancel();
          var cancelled =
              assertThrows(
                  java.util.concurrent.ExecutionException.class,
                  () -> suiteRun.get(5, java.util.concurrent.TimeUnit.SECONDS));
          Throwable cause = cancelled.getCause();
          while (cause != null && !(cause instanceof java.util.concurrent.CancellationException))
            cause = cause.getCause();
          assertTrue(cause != null, String.valueOf(cancelled.getCause()));
          assertTrue(callbacksStopped.await(5, java.util.concurrent.TimeUnit.SECONDS));
          assertEquals(0, callbacksStopped.getCount());
        } finally {
          executor.shutdownNow();
        }
      }
      assertEquals(
          1,
          agentEvaluator
              .reexecuteArtifact(evaluatedSuite.path("artifact"), 2, null, null)
              .path("passed")
              .asInt());
      assertTrue(agentEvaluator.formatScoreboard(evaluatedSuite).contains("PASS"));
      Path evalJsonl = Files.createTempFile("ish-eval-", ".jsonl");
      try {
        Files.writeString(
            evalJsonl, "# comment\n{\"input\":\"Answer\",\"expected_output_contains\":\"42\"}\n");
        assertEquals(1, agentEvaluator.runJsonl(evalJsonl, 2).path("passed").asInt());
      } finally {
        Files.deleteIfExists(evalJsonl);
      }
      String evalPersistence =
          ish.invoke(
                  "persistence.create",
                  new com.fasterxml.jackson.databind.ObjectMapper()
                      .valueToTree(java.util.Map.of("mode", "Memory")))
              .path("handle")
              .asText();
      try (var cancelledRunToken = ish.newCancellationToken()) {
        cancelledRunToken.cancel();
        AgentEvaluator cancelledRunEvaluator =
            new AgentEvaluator(
                evaluation,
                (prompt, token) -> {
                  throw new java.util.concurrent.CancellationException("suite cancelled");
                });
        assertThrows(
            java.util.concurrent.CancellationException.class,
            () ->
                cancelledRunEvaluator.runCases(
                    List.of(new EvaluationClient.EvalCase("cancel and release")),
                    1,
                    false,
                    true,
                    evalPersistence,
                    "released-after-cancel",
                    cancelledRunToken));
      }
      AgentEvaluator afterCancellation =
          new AgentEvaluator(
              evaluation,
              prompt ->
                  new com.fasterxml.jackson.databind.ObjectMapper()
                      .valueToTree(
                          java.util.Map.of("content", "recovered", "history", List.of())));
      assertEquals(
          1,
          afterCancellation
              .runCases(
                  List.of(new EvaluationClient.EvalCase("retry after cancel")),
                  1,
                  false,
                  true,
                  evalPersistence,
                  "released-after-cancel")
              .path("passed")
              .asInt());
      JsonNode savedArtifact = evaluation.saveRun(evalPersistence, "java-eval-run", artifact);
      assertEquals(
          artifact.path("input_sha256").asText(), savedArtifact.path("input_sha256").asText());
      assertEquals(
          "java-eval-run", evaluation.listRuns(evalPersistence).getFirst().path("run_id").asText());
      assertEquals(
          artifact.path("input_sha256").asText(),
          evaluation.getRun(evalPersistence, "java-eval-run").path("input_sha256").asText());
      var duplicateRunCalls = new AtomicInteger();
      AgentEvaluator duplicateEvaluator =
          new AgentEvaluator(
              evaluation,
              prompt -> {
                duplicateRunCalls.incrementAndGet();
                return new com.fasterxml.jackson.databind.ObjectMapper()
                    .valueToTree(
                        java.util.Map.of(
                            "content",
                            "unused",
                            "history",
                            List.of(),
                            "total_tokens",
                            0,
                            "total_cost_usd",
                            0.0));
              });
      assertThrows(
          IllegalArgumentException.class,
          () ->
              duplicateEvaluator.runCases(
                  List.of(new EvaluationClient.EvalCase("Should not execute")),
                  1,
                  false,
                  true,
                  evalPersistence,
                  "java-eval-run"));
      assertEquals(0, duplicateRunCalls.get(), "duplicate run ID must fail before agent execution");
      ish.invoke(
          "handle.close",
          new com.fasterxml.jackson.databind.ObjectMapper()
              .valueToTree(java.util.Map.of("handle", evalPersistence)));
      context.set(
          "service-config",
          java.util.Map.of("service", java.util.Map.of("name", "catalog-api", "port", 8123)));
      assertTrue(context.has("service-config"));
      assertEquals(
          "catalog-api",
          context.get("service-config").path("value").path("service").path("name").asText());
      assertTrue(context.inspectDocument("service-config").contains("catalog-api"));
      assertTrue(
          context.searchDocument("service-config", "catalog-api", 6).contains("catalog-api"));
      assertTrue(context.searchDocument("service-config", "catalog-api").contains("catalog-api"));
      assertTrue(context.readDocument("service-config").contains("catalog-api"));
      assertTrue(context.readDocument("service-config", 1).contains("catalog-api"));
      assertTrue(context.readDocument("service-config", 1, null).contains("catalog-api"));
      assertTrue(context.readDocument("service-config", 1, null, null).contains("catalog-api"));
      context.set("release-notes", "Alpha released on Monday. Beta is scheduled for Friday.");
      assertTrue(
          context
              .compareDocument(
                  "release-notes",
                  List.of(
                      java.util.Map.of("label", "alpha", "query", "Alpha released Monday"),
                      java.util.Map.of("label", "beta", "query", "Beta scheduled Friday")),
                  1)
              .contains("alpha"));
      assertTrue(
          context
              .compareDocument(
                  "release-notes",
                  List.of(
                      java.util.Map.of("label", "alpha", "query", "Alpha released Monday"),
                      java.util.Map.of("label", "beta", "query", "Beta scheduled Friday")))
              .contains("alpha"));
      context.set("notes", "# Plan\nalpha\nbeta\n");
      assertTrue(context.readFormattedSlice("notes", 2, 2).contains("2 | alpha"));
      assertTrue(context.searchFormatted("notes", "beta").contains("Match at line 3:"));
      assertTrue(context.listFormatted().contains("- notes: 3 lines"));
      assertEquals(2, context.append("notes", "gamma"));
      assertTrue(context.readLines("notes", 2, 2).path("content").asText().contains("beta"));
      assertTrue(context.readLines("notes").path("content").asText().contains("Plan"));
      context.set("byte-defaults", "Hello 🌍 World!");
      assertEquals("Hello 🌍 World!", context.readBytes("byte-defaults").path("content").asText());
      assertEquals(
          "gamma", context.grep("notes", "gamma", 2, 20).getFirst().path("line_text").asText());
      assertEquals("gamma", context.grep("notes", "gamma").getFirst().path("line_text").asText());
      assertTrue(context.listSections("notes").contains("Plan"));
      assertTrue(context.section("notes", "Plan", null, null).contains("alpha"));
      assertTrue(context.section("notes").contains("Plan"));
      assertTrue(context.section("notes", "Plan").contains("alpha"));
      context.set("replace-defaults", "before");
      assertEquals(2L, context.replaceLines("replace-defaults", 1, 1, "after"));
      assertEquals("after", context.get("replace-defaults").path("value").asText());
      context.set("json-config", java.util.Map.of("service", java.util.Map.of("name", "ledger")));
      assertTrue(context.project("json-config", "service.name").contains("ledger"));
      context.patch("json-config", "service.name", "catalog", "system", null);
      assertEquals(
          "catalog",
          context.get("json-config").path("value").path("service").path("name").asText());
      assertEquals(3L, context.patch("json-config", "service.name", "default-author"));
      assertEquals(
          "default-author",
          context.get("json-config").path("value").path("service").path("name").asText());
      var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
      try (var plan = new Plan(ish);
          var cycles = new CycleDetector(ish, 2, 10);
          var metrics = new Metrics(ish);
          var guardrails = new GuardrailChecker(ish, List.of("rm -rf"), List.of())) {
        JsonNode stepDefinition =
            mapper.valueToTree(
                java.util.Map.of(
                    "step",
                    "inspect",
                    "description",
                    "Inspect repository",
                    "status",
                    "in_progress",
                    "details",
                    "Read code"));
        JsonNode invalidStep =
            mapper.valueToTree(java.util.Map.of("task", "Verify behavior", "status", "invalid"));
        assertTrue(plan.update(List.of(stepDefinition, invalidStep)).contains("Inspect"));
        assertTrue(plan.toMarkdown().contains("Inspect"));
        assertEquals(
            List.of(
                new Plan.PlanStep("inspect", "Inspect repository", "in_progress", "Read code"),
                new Plan.PlanStep("2", "Verify behavior", "pending", null)),
            plan.steps());
        JsonNode updatePlanTool = plan.agentTools().getFirst();
        assertEquals("update_plan", updatePlanTool.path("name").asText());
        assertEquals("plan.update", updatePlanTool.path("operation").asText());
        assertFalse(updatePlanTool.path("base_payload").path("handle").asText().isBlank());
        assertTrue(!cycles.record("lookup", "same").path("cycle").asBoolean());
        cycles.record("lookup", "same");
        assertTrue(cycles.record("lookup", "same").path("cycle").asBoolean());
        metrics.recordCall("tool", 2.5);
        metrics.recordError();
        assertEquals(1, metrics.snapshot().path("calls").path("tool").asInt());
        assertTrue(guardrails.check("rm -rf /tmp/data") != null);
      }
      try (var bm25 = new BM25Index(ish)) {
        bm25.addDocument("router deployment rollback steps", java.util.Map.of("source", "runbook"));
        assertEquals(
            "runbook",
            bm25.search("deployment rollback").getFirst().metadata().path("source").asText());
      }
      List<JsonNode> conversation =
          List.of(
              new com.fasterxml.jackson.databind.ObjectMapper()
                  .valueToTree(java.util.Map.of("role", "user", "content", "first")),
              new com.fasterxml.jackson.databind.ObjectMapper()
                  .valueToTree(java.util.Map.of("role", "assistant", "content", "middle")),
              new com.fasterxml.jackson.databind.ObjectMapper()
                  .valueToTree(java.util.Map.of("role", "user", "content", "last")));
      List<JsonNode> compacted = ContextCompactor.compact(ish, conversation, 2, 1, 1);
      assertEquals(3, compacted.size());
      assertTrue(
          compacted.stream()
              .anyMatch(
                  message -> message.path("content").asText().contains("Context Compaction")));
      String assembledPrompt =
          new PromptAssembler(ish)
              .assemble(
                  "Base rules",
                  List.of(new PromptAssembler.Subagent("researcher", "Find sources")),
                  List.of(new PromptAssembler.ContextProjection("ticket", "T-42")),
                  "Context tools available");
      assertTrue(assembledPrompt.contains("### Available Subagents"));
      assertTrue(assembledPrompt.contains("### Shared Context: `ticket`\nT-42"));
      assertTrue(assembledPrompt.endsWith("Context tools available"));
      JsonNode cacheable = PromptCache.markCacheableText(ish, "stable instructions");
      assertEquals("text", cacheable.path("type").asText());
      assertEquals("stable instructions", cacheable.path("text").asText());
      assertEquals("ephemeral", cacheable.path("cache_control").path("type").asText());
      Path offloadDirectory = Files.createTempDirectory("ish-output-offload-");
      try {
        assertTrue(
            ContextOffloader.offload(
                    ish, "small", 16, offloadDirectory.toString(), "tool", "small", 8)
                .isEmpty());
        var offloaded =
            ContextOffloader.offload(
                ish, "x".repeat(2048), 16, offloadDirectory.toString(), "tool", "large", 8);
        assertTrue(offloaded.isPresent());
        assertTrue(offloaded.get().contains("Output truncated: 2048 bytes"));
        assertTrue(offloaded.get().contains("Preview:\nxxxxxxxx"));
      } finally {
        try (var files = Files.walk(offloadDirectory)) {
          files
              .sorted(java.util.Comparator.reverseOrder())
              .forEach(
                  path -> {
                    try {
                      Files.deleteIfExists(path);
                    } catch (java.io.IOException error) {
                      throw new RuntimeException(error);
                    }
                  });
        }
      }
      Path agentsFile = Files.createTempFile("ish-agents-memory-", ".md");
      try (var agentsMemory = new AgentsMdMemory(ish, agentsFile.toString())) {
        agentsMemory.append("# Shared guidance");
        agentsMemory.appendPitfall("Do not skip validation", "Deployment workflow");
        assertTrue(agentsMemory.load().contains("Shared guidance"));
        assertTrue(agentsMemory.load().contains("Do not skip validation"));
      } finally {
        Files.deleteIfExists(agentsFile);
      }
      byte[] raw = new byte[] {0, 127, (byte) 255, 10};
      String objectRef = objects.store(raw);
      assertArrayEquals(raw, objects.get(objectRef));
      DataTables.BlobData blob = blobs.store("shared blob", "text/plain", "sample.txt");
      assertEquals(
          "shared blob",
          new String(blobs.get(blob.reference()), java.nio.charset.StandardCharsets.UTF_8));
      assertEquals("sample.txt", blobs.metadata(blob.reference()).path("filename").asText());
      DataTables.BlobData defaultMimeBlob = blobs.store("default MIME text");
      assertEquals(
          "application/octet-stream",
          blobs.metadata(defaultMimeBlob.reference()).path("mime_type").asText());
      scratchpad.set("status", java.util.Map.of("phase", "build"), 10);
      assertEquals("build", scratchpad.get("status").path("phase").asText());
      assertEquals(
          1,
          scratchpad.merge(
              java.util.Map.of(
                  "status",
                  java.util.Map.of(
                      "value",
                      java.util.Map.of("phase", "test"),
                      "timestamp",
                      11,
                      "node_id",
                      "node-b"))));
      assertEquals("test", scratchpad.get("status").path("phase").asText());
      assertEquals(
          0,
          scratchpad.merge(
              java.util.Map.of(
                  "status",
                  java.util.Map.of(
                      "value",
                      java.util.Map.of("phase", "stale"),
                      "timestamp",
                      9,
                      "node_id",
                      "node-z"))));
      assertEquals("test", scratchpad.get("status").path("phase").asText());
      assertEquals(
          1,
          scratchpad.merge(
              java.util.Map.of(
                  "status",
                  java.util.Map.of(
                      "value",
                      java.util.Map.of("phase", "tie-winner"),
                      "timestamp",
                      11,
                      "node_id",
                      "node-z"))));
      assertEquals(
          0,
          scratchpad.merge(
              java.util.Map.of(
                  "status",
                  java.util.Map.of(
                      "value",
                      java.util.Map.of("phase", "tie-loser"),
                      "timestamp",
                      11,
                      "node_id",
                      "node-a"))));
      assertEquals("tie-winner", scratchpad.get("status").path("phase").asText());
    }
  }

  @Test
  void javaEvaluatorCancellationInterruptsAnActiveNativeAgentRun() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var requestStarted = new java.util.concurrent.CountDownLatch(1);
    var releaseResponse = new java.util.concurrent.CountDownLatch(1);
    var serverExecutor = java.util.concurrent.Executors.newCachedThreadPool();
    var server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.setExecutor(serverExecutor);
    server.createContext(
        "/v1/chat/completions",
        exchange -> {
          try {
            exchange.getRequestBody().readAllBytes();
            requestStarted.countDown();
            releaseResponse.await(5, java.util.concurrent.TimeUnit.SECONDS);
            byte[] body =
                "{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":\"unexpected completion\"}}]}"
                    .getBytes(java.nio.charset.StandardCharsets.UTF_8);
            exchange.getResponseHeaders().set("Content-Type", "application/json");
            exchange.sendResponseHeaders(200, body.length);
            exchange.getResponseBody().write(body);
          } catch (Exception ignored) {
            // Cancellation may close the model request before this response is released.
          } finally {
            exchange.close();
          }
        });
    server.start();
    var executor = java.util.concurrent.Executors.newSingleThreadExecutor();
    try (var ish = new IshClient(Path.of(library));
        var token = ish.newCancellationToken()) {
      var request =
          new IshClient.AgentRequest("eval-cancel-model", "Be concise.", "Wait for cancellation.")
              .provider("openai_chat")
              .apiKey("test")
              .baseUrl("http://127.0.0.1:" + server.getAddress().getPort() + "/v1")
              .modelOptions(Map.of("retry_attempts", 0));
      var evaluator =
          new AgentEvaluator(
              new EvaluationClient(ish),
              (prompt, cancellation) -> ish.runAgent(request, cancellation));
      var activeRun =
          executor.submit(
              () ->
                  evaluator.runCase(
                      new EvaluationClient.EvalCase("Cancel during model request"), token));
      assertTrue(
          requestStarted.await(5, java.util.concurrent.TimeUnit.SECONDS),
          "evaluator did not dispatch its active model request");
      token.cancel();
      releaseResponse.countDown();
      var failure =
          assertThrows(
              java.util.concurrent.ExecutionException.class,
              () -> activeRun.get(5, java.util.concurrent.TimeUnit.SECONDS));
      assertTrue(
          failure.getCause() instanceof java.util.concurrent.CancellationException,
          "active cancellation was converted to an evaluation result: " + failure.getCause());
    } finally {
      releaseResponse.countDown();
      executor.shutdownNow();
      server.stop(0);
      serverExecutor.shutdownNow();
    }
  }

  @Test
  void evaluationRunClaimPreventsConcurrentCallbacksAcrossSqliteHandles() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    Path directory = Files.createTempDirectory("ish-eval-claim-");
    Path database = directory.resolve("runs.sqlite");
    try (var ish = new IshClient(Path.of(library))) {
      var mapper = new ObjectMapper();
      var evaluation = new EvaluationClient(ish);
      String firstHandle =
          ish.invoke(
                  "persistence.create",
                  mapper.valueToTree(Map.of("path", database.toString(), "mode", "DiskSync")))
              .path("handle")
              .asText();
      String secondHandle =
          ish.invoke(
                  "persistence.create",
                  mapper.valueToTree(Map.of("path", database.toString(), "mode", "DiskSync")))
              .path("handle")
              .asText();
      var callbackStarted = new java.util.concurrent.CountDownLatch(1);
      var releaseCallback = new java.util.concurrent.CountDownLatch(1);
      var secondCalls = new java.util.concurrent.atomic.AtomicInteger();
      var firstEvaluator =
          new AgentEvaluator(
              evaluation,
              prompt -> {
                callbackStarted.countDown();
                try {
                  releaseCallback.await();
                } catch (InterruptedException error) {
                  Thread.currentThread().interrupt();
                  throw new RuntimeException(error);
                }
                var response = mapper.createObjectNode().put("content", "answer");
                response.set("history", mapper.createArrayNode());
                response.put("total_tokens", 1).put("total_cost_usd", 0.0);
                return response;
              });
      var secondEvaluator =
          new AgentEvaluator(
              evaluation,
              prompt -> {
                secondCalls.incrementAndGet();
                var response = mapper.createObjectNode().put("content", "answer");
                response.set("history", mapper.createArrayNode());
                response.put("total_tokens", 1).put("total_cost_usd", 0.0);
                return response;
              });
      var executor = java.util.concurrent.Executors.newSingleThreadExecutor();
      try {
        var firstRun =
            executor.submit(
                () ->
                    firstEvaluator.runCases(
                        List.of(
                            new EvaluationClient.EvalCase("first")
                                .expectedOutputContains("answer")),
                        1,
                        true,
                        true,
                        firstHandle,
                        "shared-run-id"));
        assertTrue(callbackStarted.await(5, java.util.concurrent.TimeUnit.SECONDS));
        var duplicate =
            assertThrows(
                IshClient.IshException.class,
                () ->
                    secondEvaluator.runCases(
                        List.of(new EvaluationClient.EvalCase("second")),
                        1,
                        true,
                        true,
                        secondHandle,
                        "shared-run-id"));
        assertTrue(duplicate.getMessage().contains("already in progress"), duplicate.getMessage());
        assertEquals(0, secondCalls.get());
        releaseCallback.countDown();
        JsonNode completed = firstRun.get(5, java.util.concurrent.TimeUnit.SECONDS);
        assertEquals(1, completed.path("passed").asInt());
        assertEquals(completed.path("artifact"), evaluation.getRun(firstHandle, "shared-run-id"));
      } finally {
        releaseCallback.countDown();
        executor.shutdownNow();
        ish.invoke("handle.close", mapper.createObjectNode().put("handle", firstHandle));
        ish.invoke("handle.close", mapper.createObjectNode().put("handle", secondHandle));
      }
    } finally {
      Files.deleteIfExists(database);
      Files.deleteIfExists(directory);
    }
  }

  @Test
  void subagentSupportUsesRustTaskAndContextContractsWhenNativeLibraryIsConfigured() {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    try (var ish = new IshClient(Path.of(library))) {
      var support = new SubagentSupport(ish);
      JsonNode schema = support.taskSchema(Map.of("analyst", "Analyze data"));
      assertEquals("subagent_name", schema.path("required").get(0).asText());
      assertEquals(
          "analyst", schema.path("properties").path("subagent_name").path("enum").get(0).asText());

      JsonNode normalized =
          support.normalizeTask(
              new com.fasterxml.jackson.databind.ObjectMapper()
                  .createObjectNode()
                  .put("subagent_type", "analyst")
                  .put("description", "Review invoice"));
      assertEquals("analyst", normalized.path("subagent_name").asText());
      assertEquals("Review invoice", normalized.path("prompt").asText());

      Map<String, String> sources = new LinkedHashMap<>();
      sources.put("invoice_data", "total = 12");
      sources.put("unrelated_notes", "omit this");
      var prepared = support.prepareTask("Review invoice totals", sources, false, "");
      assertTrue(prepared.prompt().contains("[Source Data — invoice_data]"));
      assertEquals("total = 12", prepared.sourceData().path("invoice_data").asText());
      assertTrue(prepared.sourceData().path("unrelated_notes").isMissingNode());

      JsonNode cycle = support.checkRecursion("parent", 1, List.of("parent"), 4);
      assertTrue(!cycle.path("allowed").asBoolean());
      assertEquals("cycle", cycle.path("reason").asText());
      JsonNode depth = support.checkRecursion("child", 3, List.of("parent"), 3);
      assertTrue(!depth.path("allowed").asBoolean());
      assertEquals("depth", depth.path("reason").asText());
    }
  }

  @Test
  void portableSubagentBuilderPreservesNestedDescriptionsAndOptions() {
    var child =
        new IshClient.AgentSubagent("reviewer", "Check source evidence")
            .description("Review the source document")
            .model(
                new ModelProviderOptions("openai_responses", "gpt-4o-mini")
                    .timeout(30)
                    .retryAttempts(2)
                    .maxOutputTokens(512))
            .tools(List.of("search", "read"))
            .maxTurns(6)
            .maxDepth(2)
            .passByReference(true);
    var nested = new IshClient.AgentSubagent("fact_checker").description("Verify extracted facts");
    child.subagents(List.of(nested));

    var request =
        new IshClient.AgentRequest("gpt-4o-mini", "Review", "Check this file")
            .subagents(List.of(child))
            .toJson();
    var encoded = request.path("subagents").get(0);
    assertEquals("Review the source document", encoded.path("description").asText());
    assertEquals("Check source evidence", encoded.path("instructions").asText());
    assertEquals(6, encoded.path("max_turns").asInt());
    assertEquals(2, encoded.path("max_depth").asInt());
    assertTrue(encoded.path("pass_by_reference").asBoolean());
    assertEquals("openai_responses", encoded.path("model").path("provider").asText());
    assertEquals(
        "Verify extracted facts", encoded.path("subagents").get(0).path("description").asText());
  }

  @Test
  void agentRunRejectsInvalidPortableSubagentLimitsThroughSharedRust() {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    try (var ish = new IshClient(Path.of(library))) {
      var request =
          new IshClient.AgentRequest("gpt-4o-mini", "Coordinate", "Delegate")
              .subagents(List.of(new IshClient.AgentSubagent("reviewer").maxTurns(0)))
              .toJson();
      var error =
          assertThrows(IshClient.IshException.class, () -> ish.invoke("agent.run", request));
      assertTrue(error.getMessage().contains("max_turns must be a positive integer"));

      var invalidModel = new com.fasterxml.jackson.databind.ObjectMapper().createObjectNode();
      invalidModel.set(
          "providers", new com.fasterxml.jackson.databind.ObjectMapper().createArrayNode());
      var modelRequest =
          new IshClient.AgentRequest("gpt-4o-mini", "Coordinate", "Delegate")
              .subagents(List.of(new IshClient.AgentSubagent("reviewer").model(invalidModel)))
              .toJson();
      var modelError =
          assertThrows(IshClient.IshException.class, () -> ish.invoke("agent.run", modelRequest));
      assertTrue(modelError.getMessage().contains("providers must not be empty"));
    }
  }

  @Test
  void agentRunUsesRustSpeculativeDraftingAndReadOnlyGating() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    var requestedModels = new java.util.concurrent.ConcurrentLinkedQueue<String>();
    var executed = new java.util.concurrent.CopyOnWriteArrayList<String>();
    var server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext(
        "/v1/chat/completions",
        exchange -> {
          var request = mapper.readTree(exchange.getRequestBody());
          String model = request.path("model").asText();
          requestedModels.add(model);
          JsonNode message =
              "draft-model".equals(model)
                  ? mapper
                      .createObjectNode()
                      .put("role", "assistant")
                      .put("content", "draft")
                      .set(
                          "tool_calls",
                          mapper
                              .createArrayNode()
                              .add(
                                  mapper
                                      .createObjectNode()
                                      .put("id", "draft-read")
                                      .put("type", "function")
                                      .set(
                                          "function",
                                          mapper
                                              .createObjectNode()
                                              .put("name", "read_metrics")
                                              .put("arguments", "{}"))))
                  : mapper
                      .createObjectNode()
                      .put("role", "assistant")
                      .put("content", "primary answer");
          var response = mapper.createObjectNode();
          response.set(
              "choices",
              mapper.createArrayNode().add(mapper.createObjectNode().set("message", message)));
          response.set(
              "usage",
              mapper.createObjectNode().put("prompt_tokens", 1).put("completion_tokens", 1));
          byte[] bytes = mapper.writeValueAsBytes(response);
          exchange.getResponseHeaders().set("Content-Type", "application/json");
          exchange.sendResponseHeaders(200, bytes.length);
          exchange.getResponseBody().write(bytes);
          exchange.close();
        });
    server.start();
    String baseUrl = "http://127.0.0.1:" + server.getAddress().getPort() + "/v1";
    try (var ish = new IshClient(Path.of(library))) {
      JsonNode draftModel =
          mapper
              .createObjectNode()
              .put("provider", "openai_chat")
              .put("model", "draft-model")
              .put("api_key", "test")
              .put("base_url", baseUrl)
              .put("retry_attempts", 0);
      var schema = mapper.readTree("{\"type\":\"object\"}");
      var request =
          new IshClient.AgentRequest("primary-model", "Be helpful", "Check system metrics")
              .provider("openai_chat")
              .apiKey("test")
              .baseUrl(baseUrl)
              .maxTurns(2)
              .preset("nano")
              .speculativeDraftModel(draftModel)
              .speculativeGate("read_only")
              .tool(
                  "read_metrics",
                  "Read system metrics",
                  schema,
                  arguments -> {
                    executed.add("read_metrics");
                    return "CPU: 42%";
                  },
                  new IshClient.AgentToolOptions().readOnly(true));
      JsonNode result = ish.runAgent(request);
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
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    var requestedModels = new java.util.concurrent.ConcurrentLinkedQueue<String>();
    var childPrompt = new java.util.concurrent.atomic.AtomicReference<>("");
    var grandchildPrompt = new java.util.concurrent.atomic.AtomicReference<>("");
    var server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext(
        "/",
        exchange -> {
          var request = mapper.readTree(exchange.getRequestBody());
          String model = request.path("model").asText();
          requestedModels.add(model);
          if ("child-test-model".equals(model)) {
            var prompt = new StringBuilder();
            for (JsonNode message : request.path("messages")) {
              if ("user".equals(message.path("role").asText())) {
                prompt.append(message.path("content").asText()).append('\n');
              }
            }
            childPrompt.set(prompt.toString());
          }
          if ("grandchild-test-model".equals(model)) {
            var prompt = new StringBuilder();
            for (JsonNode message : request.path("messages")) {
              if ("user".equals(message.path("role").asText())) {
                prompt.append(message.path("content").asText()).append('\n');
              }
            }
            grandchildPrompt.set(prompt.toString());
          }
          long parentRequests =
              requestedModels.stream().filter("parent-test-model"::equals).count();
          long childRequests = requestedModels.stream().filter("child-test-model"::equals).count();
          boolean dispatch =
              ("parent-test-model".equals(model) && parentRequests == 1)
                  || ("child-test-model".equals(model) && childRequests == 1);
          String target = "parent-test-model".equals(model) ? "reviewer" : "verifier";
          String taskPrompt =
              "parent-test-model".equals(model) ? "Review invoice_data" : "Verify invoice_data";
          JsonNode response =
              dispatch
                  ? mapper
                      .createObjectNode()
                      .set(
                          "choices",
                          mapper
                              .createArrayNode()
                              .add(
                                  mapper
                                      .createObjectNode()
                                      .set(
                                          "message",
                                          mapper
                                              .createObjectNode()
                                              .put("role", "assistant")
                                              .putNull("content")
                                              .set(
                                                  "tool_calls",
                                                  mapper
                                                      .createArrayNode()
                                                      .add(
                                                          mapper
                                                              .createObjectNode()
                                                              .put("id", "call_child")
                                                              .put("type", "function")
                                                              .set(
                                                                  "function",
                                                                  mapper
                                                                      .createObjectNode()
                                                                      .put("name", "task")
                                                                      .put(
                                                                          "arguments",
                                                                          mapper
                                                                              .createObjectNode()
                                                                              .put(
                                                                                  "subagent_name",
                                                                                  target)
                                                                              .put(
                                                                                  "prompt",
                                                                                  taskPrompt)
                                                                              .toString())))))))
                  : mapper
                      .createObjectNode()
                      .set(
                          "choices",
                          mapper
                              .createArrayNode()
                              .add(
                                  mapper
                                      .createObjectNode()
                                      .set(
                                          "message",
                                          mapper
                                              .createObjectNode()
                                              .put("role", "assistant")
                                              .put(
                                                  "content",
                                                  "Grandchild verified invoice_data."))));
          if (!response.has("usage")) {
            ((com.fasterxml.jackson.databind.node.ObjectNode) response)
                .set(
                    "usage",
                    mapper.createObjectNode().put("prompt_tokens", 1).put("completion_tokens", 1));
          }
          byte[] payload = mapper.writeValueAsBytes(response);
          exchange.getResponseHeaders().set("Content-Type", "application/json");
          exchange.sendResponseHeaders(200, payload.length);
          exchange.getResponseBody().write(payload);
          exchange.close();
        });
    server.start();
    String baseUrl = "http://127.0.0.1:" + server.getAddress().getPort() + "/v1";
    try (var ish = new IshClient(Path.of(library));
        var traceStore = new PersistenceStore(ish)) {
      var childModel =
          mapper
              .createObjectNode()
              .put("provider", "openai_chat")
              .put("model", "child-test-model")
              .put("api_key", "test")
              .put("base_url", baseUrl);
      var grandchildModel =
          mapper
              .createObjectNode()
              .put("provider", "openai_chat")
              .put("model", "grandchild-test-model")
              .put("api_key", "test")
              .put("base_url", baseUrl);
      var request =
          new IshClient.AgentRequest("parent-test-model", "Coordinate", "Review the source")
              .provider("openai_chat")
              .apiKey("test")
              .baseUrl(baseUrl)
              .maxTurns(3)
              .traceId("portable-subagent-trace")
              .persistenceHandle(traceStore.handle())
              .initialSourceData(
                  mapper
                      .createObjectNode()
                      .put("invoice_data", "invoice total = 42")
                      .put("unrelated_notes", "private unrelated notes"))
              .subagents(
                  List.of(
                      new IshClient.AgentSubagent("reviewer", "Review source evidence")
                          .model(childModel)
                          .tools(List.of())
                          .returnDirect(true)
                          .subagents(
                              List.of(
                                  new IshClient.AgentSubagent("verifier", "Verify invoice records")
                                      .model(grandchildModel)
                                      .tools(List.of())
                                      .returnDirect(true)))));
      JsonNode result = ish.runAgent(request);
      assertEquals("Grandchild verified invoice_data.", result.path("content").asText());
      assertEquals(1, requestedModels.stream().filter("parent-test-model"::equals).count());
      assertEquals(1, requestedModels.stream().filter("child-test-model"::equals).count());
      assertEquals(1, requestedModels.stream().filter("grandchild-test-model"::equals).count());
      assertTrue(childPrompt.get().contains("invoice total = 42"));
      assertTrue(
          !childPrompt.get().contains("private unrelated notes")
              && !childPrompt.get().contains("unrelated_notes"));
      assertTrue(grandchildPrompt.get().contains("invoice total = 42"));
      assertTrue(
          !grandchildPrompt.get().contains("private unrelated notes")
              && !grandchildPrompt.get().contains("unrelated_notes"));
      JsonNode spans = traceStore.listSpans("portable-subagent-trace");
      for (String childName : List.of("reviewer", "verifier")) {
        JsonNode childRunSpan = null;
        for (JsonNode span : spans) {
          if (span.path("name").asText().equals(childName)
              && span.path("entity_type").asText().equals("agent_run")) childRunSpan = span;
        }
        assertTrue(childRunSpan != null, childName + " run span was not recorded");
        String parentSpanId = childRunSpan.path("parent_span_id").asText();
        assertFalse(parentSpanId.isBlank(), childName + " run span has no parent link");
        assertTrue(
            spans.findValuesAsText("span_id").contains(parentSpanId),
            childName + " run parent span is missing from the trace");
      }
    } finally {
      server.stop(0);
    }
  }

  @Test
  void runAgentCancellationInterruptsPortableChildModelCall() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    var childStarted = new java.util.concurrent.CountDownLatch(1);
    var releaseChild = new java.util.concurrent.CountDownLatch(1);
    var parentModelCalls = new java.util.concurrent.atomic.AtomicInteger();
    var server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.setExecutor(java.util.concurrent.Executors.newCachedThreadPool());
    server.createContext(
        "/",
        exchange -> {
          try {
            var request = mapper.readTree(exchange.getRequestBody());
            String model = request.path("model").asText();
            JsonNode response;
            int modelCall =
                "parent-cancel-model".equals(model) ? parentModelCalls.incrementAndGet() : 0;
            if (modelCall == 1) {
              response =
                  mapper.readTree(
                      """
                      {"choices":[{"message":{"role":"assistant","content":null,"tool_calls":[
                        {"id":"call_reviewer","type":"function","function":{"name":"task","arguments":"{\\"subagent_name\\":\\"reviewer\\",\\"prompt\\":\\"Review invoice_data\\"}"}}
                      ]}}],"usage":{"prompt_tokens":1,"completion_tokens":1}}
                      """);
            } else if (modelCall == 2) {
              childStarted.countDown();
              releaseChild.await(5, java.util.concurrent.TimeUnit.SECONDS);
              response =
                  mapper.readTree(
                      """
                      {"choices":[{"message":{"role":"assistant","content":"child completed"}}],"usage":{"prompt_tokens":1,"completion_tokens":1}}
                      """);
            } else {
              response =
                  mapper.readTree(
                      """
                      {"choices":[{"message":{"role":"assistant","content":"parent completed"}}],"usage":{"prompt_tokens":1,"completion_tokens":1}}
                      """);
            }
            byte[] payload = mapper.writeValueAsBytes(response);
            exchange.getResponseHeaders().set("Content-Type", "application/json");
            exchange.sendResponseHeaders(200, payload.length);
            exchange.getResponseBody().write(payload);
          } catch (Exception ignored) {
            // The cancelled client may close the child model request early.
          } finally {
            exchange.close();
          }
        });
    server.start();
    var executor = java.util.concurrent.Executors.newSingleThreadExecutor();
    try (var ish = new IshClient(Path.of(library));
        var token = ish.newCancellationToken()) {
      var request =
          new IshClient.AgentRequest("parent-cancel-model", "Coordinate", "Coordinate the review")
              .provider("openai_chat")
              .apiKey("test")
              .baseUrl("http://127.0.0.1:" + server.getAddress().getPort() + "/v1")
              .maxTurns(3)
              .subagents(List.of(new IshClient.AgentSubagent("reviewer").tools(List.of())));
      var run = executor.submit(() -> ish.runAgent(request, token));
      if (!childStarted.await(5, java.util.concurrent.TimeUnit.SECONDS)) {
        if (run.isDone()) {
          try {
            run.get();
          } catch (java.util.concurrent.ExecutionException error) {
            throw new AssertionError(
                "parent failed before reaching the child model", error.getCause());
          }
          throw new AssertionError("parent completed before reaching the child model");
        }
        throw new AssertionError("parent did not dispatch the child model call");
      }
      token.cancel();
      releaseChild.countDown();
      var failure =
          assertThrows(
              java.util.concurrent.ExecutionException.class,
              () -> run.get(5, java.util.concurrent.TimeUnit.SECONDS));
      assertTrue(
          failure.getCause() instanceof IshClient.IshException,
          "expected Rust cancellation error but received " + failure.getCause());
    } finally {
      releaseChild.countDown();
      executor.shutdownNow();
      server.stop(0);
    }
  }

  @Test
  void mcpTransportClientRunsRustOwnedStdioLifecycleWhenNativeLibraryIsConfigured() {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    String javaName =
        System.getProperty("os.name", "").toLowerCase().contains("win") ? "java.exe" : "java";
    Path java = Path.of(System.getProperty("java.home"), "bin", javaName);
    try (var ish = new IshClient(Path.of(library));
        var transport =
            McpTransportClient.stdio(
                ish,
                List.of(
                    java.toString(),
                    "-cp",
                    System.getProperty("java.class.path"),
                    McpStdioTestServer.class.getName()))) {
      assertEquals("echo", transport.listTools().get(0).path("name").asText());
      var arguments =
          new com.fasterxml.jackson.databind.ObjectMapper().createObjectNode().put("value", 7);
      assertEquals("shared transport works", transport.callTool("echo", arguments));
      transport.notify("notifications/initialized", null);
      transport.close();
      assertThrows(IllegalStateException.class, transport::listTools);
    }
  }

  @Test
  void mcpTransportTimeoutDefaultsAndExplicitOverridesAreAppliedByRust() {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    String javaName =
        System.getProperty("os.name", "").toLowerCase().contains("win") ? "java.exe" : "java";
    Path java = Path.of(System.getProperty("java.home"), "bin", javaName);
    List<String> delayedPeer =
        List.of(
            java.toString(),
            "-cp",
            System.getProperty("java.class.path"),
            McpStdioTestServer.class.getName(),
            "100");
    try (var ish = new IshClient(Path.of(library));
        var defaultTimeout = McpTransportClient.stdio(ish, delayedPeer)) {
      assertEquals("echo", defaultTimeout.listTools().get(0).path("name").asText());
    }
    try (var ish = new IshClient(Path.of(library))) {
      IshClient.IshException timeout = assertThrows(
          IshClient.IshException.class,
          () -> {
            try (var shortTimeout =
                McpTransportClient.stdio(ish, delayedPeer, null, null, 0.01)) {
              shortTimeout.listTools();
            }
          });
      assertTrue(timeout.getMessage().toLowerCase().contains("timed out"), timeout.getMessage());
    }
  }

  @Test
  void asyncDelegationFleetExecutesRegisteredCallbackAndPersistsResult() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    try (var ish = new IshClient(Path.of(library));
        var fleet = new AsyncDelegationFleet(ish)) {
      var invalidName =
          assertThrows(
              IshClient.IshException.class,
              () ->
                  fleet.registerSubagent(
                      " ",
                      prompt -> java.util.concurrent.CompletableFuture.completedFuture("unused")));
      assertTrue(invalidName.getMessage().contains("subagent name must not be blank"));
      fleet.registerSubagent(
          "reviewer",
          prompt -> java.util.concurrent.CompletableFuture.completedFuture("Reviewed: " + prompt));
      String launched = fleet.launch("reviewer", "shared behavior");
      int marker = launched.indexOf("job_id: '");
      assertTrue(marker >= 0, launched);
      int start = marker + "job_id: '".length();
      String jobId = launched.substring(start, launched.indexOf("'", start));
      long deadline = System.nanoTime() + java.util.concurrent.TimeUnit.SECONDS.toNanos(5);
      JsonNode job;
      do {
        job = fleet.get(jobId);
        if ("completed".equals(job.path("status").asText())) break;
        Thread.sleep(10);
      } while (System.nanoTime() < deadline);
      assertEquals("completed", job.path("status").asText());
      assertEquals("Reviewed: shared behavior", job.path("result").asText());
      assertTrue(fleet.cancel(jobId).contains("already finished (status: completed)"));
      assertEquals(
          6,
          fleet
              .addTools(new IshClient.AgentRequest("mock", "system", "prompt"))
              .toJson()
              .path("tools")
              .size());
    }
  }

  @Test
  void asyncDelegationCancellationReachesCallbackAndFuture() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    try (var ish = new IshClient(Path.of(library));
        var fleet = new AsyncDelegationFleet(ish)) {
      var started = new java.util.concurrent.CountDownLatch(1);
      var tokenRef = new java.util.concurrent.atomic.AtomicReference<SubagentCancellationToken>();
      var futureRef =
          new java.util.concurrent.atomic.AtomicReference<
              java.util.concurrent.CompletableFuture<String>>();
      fleet.registerSubagent(
          "slow",
          (prompt, cancellation) -> {
            tokenRef.set(cancellation);
            var pending = new java.util.concurrent.CompletableFuture<String>();
            futureRef.set(pending);
            started.countDown();
            return pending;
          });
      String launched = fleet.launch("slow", "wait for cancellation");
      int marker = launched.indexOf("job_id: '");
      assertTrue(marker >= 0, launched);
      int start = marker + "job_id: '".length();
      String jobId = launched.substring(start, launched.indexOf("'", start));
      assertTrue(started.await(5, java.util.concurrent.TimeUnit.SECONDS));

      assertTrue(fleet.cancel(jobId).contains("Successfully cancelled"));
      long deadline = System.nanoTime() + java.util.concurrent.TimeUnit.SECONDS.toNanos(5);
      while (tokenRef.get() != null
          && !tokenRef.get().isCancelled()
          && System.nanoTime() < deadline) Thread.sleep(10);
      assertTrue(tokenRef.get().isCancelled());
      assertTrue(futureRef.get().isCancelled());
      assertEquals("cancelled", fleet.get(jobId).path("status").asText());
    }
  }

  @Test
  void asyncDelegationCloseDrainsCallbacksBeforeClosingRustJobStore() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    var releaseCallback = new java.util.concurrent.CountDownLatch(1);
    Path directory = Files.createTempDirectory("ish-delegation-drain-");
    Path database = directory.resolve("jobs.sqlite");
    try (var ish = new IshClient(Path.of(library))) {
      var fleet = new AsyncDelegationFleet(ish, database.toString());
      var started = new java.util.concurrent.CountDownLatch(1);
      var callbackFinished = new java.util.concurrent.CountDownLatch(1);
      var tokenRef = new java.util.concurrent.atomic.AtomicReference<SubagentCancellationToken>();
      fleet.registerSubagent(
          "drain",
          (prompt, token) -> {
            tokenRef.set(token);
            started.countDown();
            boolean released = false;
            while (!released) {
              try {
                released = releaseCallback.await(100, java.util.concurrent.TimeUnit.MILLISECONDS);
              } catch (InterruptedException ignored) {
                Thread.interrupted();
              }
            }
            callbackFinished.countDown();
            return java.util.concurrent.CompletableFuture.completedFuture("drained");
          });
      String launched = fleet.launch("drain", "hold callback open");
      int marker = launched.indexOf("job_id: '");
      assertTrue(marker >= 0, launched);
      int start = marker + "job_id: '".length();
      String jobId = launched.substring(start, launched.indexOf("'", start));
      assertTrue(started.await(5, java.util.concurrent.TimeUnit.SECONDS));

      var close = java.util.concurrent.CompletableFuture.runAsync(fleet::close);
      long cancellationDeadline =
          System.nanoTime() + java.util.concurrent.TimeUnit.SECONDS.toNanos(5);
      while ((tokenRef.get() == null || !tokenRef.get().isCancelled())
          && System.nanoTime() < cancellationDeadline) Thread.sleep(5);
      assertTrue(tokenRef.get().isCancelled());
      assertThrows(
          java.util.concurrent.TimeoutException.class,
          () -> close.get(5_200, java.util.concurrent.TimeUnit.MILLISECONDS),
          "close must wait for the callback to drain before closing the Rust job store");

      releaseCallback.countDown();
      close.get(5, java.util.concurrent.TimeUnit.SECONDS);
      assertEquals(0, callbackFinished.getCount());
      try (var reopened = new AsyncJobStore(ish, database.toString())) {
        assertEquals("cancelled", reopened.get(jobId).path("status").asText());
      }
    } finally {
      releaseCallback.countDown();
      Files.deleteIfExists(database);
      Files.deleteIfExists(directory);
    }
  }

  @Test
  void asyncDelegationLaunchAndCloseAreSerialized() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    Path directory = Files.createTempDirectory("ish-delegation-launch-close-");
    Path database = directory.resolve("jobs.sqlite");
    try (var ish = new IshClient(Path.of(library))) {
      var fleet = new AsyncDelegationFleet(ish, database.toString());
      fleet.registerSubagent(
          "race",
          (prompt, token) -> java.util.concurrent.CompletableFuture.completedFuture("completed"));
      var start = new java.util.concurrent.CountDownLatch(1);
      var executor = java.util.concurrent.Executors.newFixedThreadPool(2);
      var launch =
          executor.submit(
              () -> {
                start.await();
                return fleet.launch("race", "launch concurrently with close");
              });
      var close =
          executor.submit(
              () -> {
                start.await();
                fleet.close();
                return null;
              });
      start.countDown();
      try {
        try {
          launch.get(5, java.util.concurrent.TimeUnit.SECONDS);
        } catch (java.util.concurrent.ExecutionException expectedIfCloseWon) {
          assertTrue(
              expectedIfCloseWon.getCause() instanceof IllegalStateException,
              expectedIfCloseWon.getCause().toString());
        }
        close.get(5, java.util.concurrent.TimeUnit.SECONDS);
      } finally {
        executor.shutdownNow();
      }
      try (var reopened = new AsyncJobStore(ish, database.toString())) {
        for (JsonNode job : reopened.list())
          assertTrue(!"running".equals(job.path("status").asText()), job.toString());
      }
    } finally {
      Files.deleteIfExists(database);
      Files.deleteIfExists(directory);
    }
  }

  @Test
  void asyncDelegationStoresTheCallbackErrorMessageWithoutUnwrappingUserCauses() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    try (var ish = new IshClient(Path.of(library));
        var fleet = new AsyncDelegationFleet(ish)) {
      fleet.registerSubagent(
          "fails",
          prompt ->
              java.util.concurrent.CompletableFuture.failedFuture(
                  new IllegalStateException(
                      "outer callback failure", new IllegalArgumentException("inner cause"))));
      String launched = fleet.launch("fails", "trigger callback failure");
      int marker = launched.indexOf("job_id: '");
      int start = marker + "job_id: '".length();
      String jobId = launched.substring(start, launched.indexOf("'", start));
      long deadline = System.nanoTime() + java.util.concurrent.TimeUnit.SECONDS.toNanos(5);
      JsonNode job;
      do {
        job = fleet.get(jobId);
        if ("failed".equals(job.path("status").asText())) break;
        Thread.sleep(10);
      } while (System.nanoTime() < deadline);
      assertEquals("failed", job.path("status").asText());
      assertEquals("outer callback failure", job.path("error").asText());
    }
  }

  @Test
  void contextStoreUsesRustRootedFileOperations() throws Exception {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    Path root = Files.createTempDirectory("ish-context-files-").resolve("artifacts");
    try (var ish = new IshClient(Path.of(library));
        var context = new ContextStore(ish, root.toString())) {
      var tools = context.agentTools("reviewer", "document");
      assertEquals(9, tools.size());
      assertEquals("context.blackboard.action", tools.getFirst().path("operation").asText());
      assertEquals("document", tools.getFirst().path("base_payload").path("default_key").asText());
      context.set("document", "shared document");
      assertEquals(1L, context.setWithRevision("revisioned", "value", "system", "", null, 0L));
      assertThrows(
          IshClient.IshException.class,
          () -> context.setWithRevision("revisioned", "stale", "system", "", null, 0L));
      assertEquals(2L, context.setWithRevision("revisioned", "updated", "system", "", null, 1L));
      assertThrows(IshClient.IshException.class, () -> context.delete("revisioned", 1L));
      assertTrue(context.delete("revisioned", 2L));
      assertEquals(
          1L, context.setWithRevision("revisioned-lines", "one\ntwo", "system", "", null, 0L));
      assertEquals(2L, context.append("revisioned-lines", "three", "system", 1L));
      assertThrows(
          IshClient.IshException.class,
          () -> context.append("revisioned-lines", "stale", "system", 1L));
      assertEquals(3L, context.replaceLines("revisioned-lines", 3, 3, "four", "system", 2L));
      assertThrows(
          IshClient.IshException.class,
          () -> context.replaceLines("revisioned-lines", 1, 1, "stale", "system", 2L));
      assertEquals(
          1L,
          context.setWithRevision(
              "revisioned-json", Map.of("state", "draft"), "system", "", null, 0L));
      assertEquals(2L, context.patch("revisioned-json", "state", "reviewed", "system", 1L));
      assertThrows(
          IshClient.IshException.class,
          () -> context.patch("revisioned-json", "state", "stale", "system", 1L));
      assertEquals("reviewed", context.get("revisioned-json").path("value").path("state").asText());
      var action = tools.getFirst().path("base_payload").deepCopy();
      ((com.fasterxml.jackson.databind.node.ObjectNode) action).put("action", "read");
      assertTrue(
          ish.invoke("context.blackboard.action", action)
              .path("output")
              .asText()
              .contains("shared document"));
      assertTrue(
          context.checkStoragePath("nested/result.txt").replace('\\', '/').endsWith("nested/result.txt"));
      context.writeFile("nested/result.txt", "written by Rust");
      assertEquals("written by Rust", context.readFile("nested/result.txt"));
      assertTrue(
          context.listFiles().stream()
              .anyMatch(path -> path.replace('\\', '/').endsWith("nested/result.txt")));
      assertThrows(
          IshClient.IshException.class, () -> context.writeFile("../escape.txt", "denied"));
    } finally {
      try (var files = Files.walk(root.getParent())) {
        files
            .sorted(java.util.Comparator.reverseOrder())
            .forEach(
                path -> {
                  try {
                    Files.deleteIfExists(path);
                  } catch (java.io.IOException error) {
                    throw new RuntimeException(error);
                  }
                });
      }
    }
  }
}
