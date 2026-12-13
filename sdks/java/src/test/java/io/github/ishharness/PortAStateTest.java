package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.math.BigInteger;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;
import org.junit.jupiter.api.Assumptions;
import org.junit.jupiter.api.Test;

/** Ported from the old IshClientTest: native loading, durable context/memory/persistence, storage connectors and
 * workflow graphs. Rust owns every result asserted here. */
class PortAStateTest {
  private static final ObjectMapper MAPPER = new ObjectMapper();

  /** A storage connector serving a Rust persistence handle: it only stores rows (get, put, putIf, scan, delete); Rust applies
   * every filter, order and limit to what scan returns. */
  private static final class MemoryStorageConnector implements StorageConnector {
    private final ConcurrentHashMap<String, JsonNode> rows = new ConcurrentHashMap<>();
    private final java.util.concurrent.atomic.AtomicInteger scans = new java.util.concurrent.atomic.AtomicInteger();

    private static String key(String collection, String key) {
      return collection + "/" + key;
    }

    public JsonNode get(String collection, String key) {
      JsonNode value = rows.get(key(collection, key));
      return value == null ? null : value.deepCopy();
    }

    public void put(String collection, String key, JsonNode record) {
      rows.put(key(collection, key), record.deepCopy());
    }

    public boolean putIf(String collection, String key, JsonNode record, BigInteger expectedRevision) {
      String id = key(collection, key);
      if (expectedRevision == null) return rows.putIfAbsent(id, record.deepCopy()) == null;
      var changed = new java.util.concurrent.atomic.AtomicBoolean();
      rows.computeIfPresent(id, (ignored, current) -> {
        if (current.path("revision").bigIntegerValue().equals(expectedRevision)) {
          changed.set(true);
          return record.deepCopy();
        }
        return current;
      });
      return changed.get();
    }

    public List<JsonNode> scan(String collection) {
      scans.incrementAndGet();
      return rows.entrySet().stream().filter(row -> row.getKey().startsWith(collection + "/"))
          .map(row -> (JsonNode) row.getValue().deepCopy()).toList();
    }

    public boolean delete(String collection, String key) {
      return rows.remove(key(collection, key)) != null;
    }
  }

  private static void deleteDatabase(Path database) throws Exception {
    Files.deleteIfExists(database);
    Files.deleteIfExists(Path.of(database + "-wal"));
    Files.deleteIfExists(Path.of(database + "-shm"));
  }

  // -------------------------------------------------------------------------------------------- native library

  @Test
  void nativeLibraryLoadsAndExposesTheRustAbi() {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    assertTrue(library != null && Files.isRegularFile(Path.of(library)),
        "Set ISH_NATIVE_LIBRARY to the built Rust shared library before running the Java tests.");
    try (IshClient ish = new IshClient(library)) {
      assertEquals("crypto.sha256", ish.abiSchema(AbiSchemaRequest.builder().operation("crypto.sha256").build()).operation());
    }
  }

  @Test
  void nativeResourcePathCoversEverySupportedPlatform() {
    assertEquals("/native/linux-x86_64/libish_core.so", NativeLocator.resourcePath("Linux", "amd64"));
    assertEquals("/native/linux-aarch64/libish_core.so", NativeLocator.resourcePath("Linux", "aarch64"));
    assertEquals("/native/macos-arm64/libish_core.dylib", NativeLocator.resourcePath("Mac OS X", "arm64"));
    assertEquals("/native/windows-x86_64/ish_core.dll", NativeLocator.resourcePath("Windows 11", "amd64"));
    assertNull(NativeLocator.resourcePath("Linux", "riscv64"));
  }

  @Test
  void bundledNativeRuntimeCanBeExtractedAndLoadedWhenPackaged() {
    String resource = NativeLocator.resourcePath(System.getProperty("os.name", ""), System.getProperty("os.arch", ""));
    Assumptions.assumeTrue(resource != null && NativeLocator.class.getResource(resource) != null,
        "no native runtime is bundled in this build");
    try (IshClient ish = new IshClient(NativeLocator.extractBundled().toString())) {
      JsonNode hash = ish.invoke("crypto.sha256", MAPPER.createObjectNode().put("text", "hello"));
      assertTrue(hash.isObject());
    }
  }

  // ---------------------------------------------------------------------------------------- handles and context

  @Test
  void memoryStoreUsesRustHandleErrorAfterClose() {
    try (IshClient ish = new IshClient(); MemoryStore memory = new MemoryStore(ish)) {
      memory.close();
      memory.close();
      IshException error = assertThrows(IshException.class, () -> memory.get(MemoryGetRequest.builder().key("post-close").build()));
      assertTrue(error.getMessage().contains("Invalid memory handle"), error.getMessage());
    }
  }

  @Test
  void revisionedContextWritesPreservePortableValues() {
    try (IshClient ish = new IshClient(); ContextStore context = new ContextStore(ish)) {
      long revision = context.set(ContextSetRequest.builder().key("portable").value("original").author("system")
          .description("").expectedRev(0L).build());
      assertEquals("original", context.get(ContextGetRequest.builder().key("portable").build()).value());
      assertEquals(revision + 1, context.set(ContextSetRequest.builder().key("portable").value("updated").author("system")
          .description("").expectedRev(revision).build()));
      assertEquals("updated", context.get(ContextGetRequest.builder().key("portable").build()).value());
    }
  }

  @Test
  void durableStateNamespaceValidationComesFromRust() throws Exception {
    Path database = Files.createTempFile("ish-namespace-validation-", ".db");
    try (IshClient ish = new IshClient();
        PersistenceStore persistence = new PersistenceStore(ish, PersistenceCreateRequest.builder().path(database.toString()).build())) {
      IshException contextError = assertThrows(IshException.class,
          () -> new ContextStore(ish, ContextCreateRequest.builder().namespace(" \t ").build(), persistence));
      assertEquals("persistence_handle and namespace must not be empty", contextError.getMessage());
      IshException memoryError = assertThrows(IshException.class,
          () -> new MemoryStore(ish, MemoryCreateRequest.builder().namespace(" \t ").build(), persistence));
      assertEquals("persistence_handle and namespace must not be empty", memoryError.getMessage());

      IshException unpaired = assertThrows(IshException.class,
          () -> ish.contextCreate(ContextCreateRequest.builder().persistenceHandle(persistence.handle()).build()));
      assertEquals("persistence_handle and namespace must be provided together", unpaired.getMessage());
    } finally {
      deleteDatabase(database);
    }
  }

  @Test
  void durableContextAndMemoryStoresReopenByNamespace() throws Exception {
    Path database = Files.createTempFile("ish-context-memory-", ".db");
    try (IshClient ish = new IshClient();
        PersistenceStore persistence = new PersistenceStore(ish, PersistenceCreateRequest.builder().path(database.toString()).build())) {
      IshClient ops = ish;
      try (ContextStore context = new ContextStore(ops, ContextCreateRequest.builder().namespace("customer-42").build(), persistence)) {
        context.set(ContextSetRequest.builder().key("profile").value(Map.of("name", "Ada")).build());
      }
      try (ContextStore reopened = new ContextStore(ops, ContextCreateRequest.builder().namespace("customer-42").build(), persistence)) {
        assertEquals(Map.of("name", "Ada"), reopened.get(ContextGetRequest.builder().key("profile").build()).value());
      }
      try (ContextStore isolated = new ContextStore(ops, ContextCreateRequest.builder().namespace("customer-43").build(), persistence)) {
        assertFalse(isolated.has(ContextHasRequest.builder().key("profile").build()));
      }

      MemoryCreateRequest user42 = MemoryCreateRequest.builder().namespace("customer-42").defaultScope("user").build();
      try (MemoryStore memory = new MemoryStore(ops, user42, persistence)) {
        memory.store(MemoryStoreRequest.builder().key("preference").content("prefers concise answers").build());
      }
      try (MemoryStore reopened = new MemoryStore(ops, user42, persistence)) {
        assertEquals("prefers concise answers", reopened.get(MemoryGetRequest.builder().key("preference").build()));
        assertEquals(1, reopened.search(MemorySearchRequest.builder().query("concise").build()).results().size());
      }
      MemoryCreateRequest user43 = MemoryCreateRequest.builder().namespace("customer-43").defaultScope("user").build();
      try (MemoryStore isolated = new MemoryStore(ops, user43, persistence)) {
        assertNull(isolated.get(MemoryGetRequest.builder().key("preference").build()));
      }
    } finally {
      deleteDatabase(database);
    }
  }

  // ------------------------------------------------------------------------------------- connector persistence

  @Test
  void connectorBackedPersistenceRoundTripsAndCloses() throws Exception {
    MemoryStorageConnector connector = new MemoryStorageConnector();
    try (IshClient ish = new IshClient();
        PersistenceStore store = ish.openStorageConnector(
            PersistenceOpenConnectorRequest.builder().mode(PersistenceOpenConnectorRequestMode.MEMORY).capacity(32L)
                .overflowPolicy(PersistenceOpenConnectorRequestOverflowPolicy.REJECT).build(), connector)) {
      store.startTrace(PersistenceTraceStartRequest.builder().traceId("java-connector-trace").agentName("agent").inputPrompt("hello").build());
      assertEquals(1, store.listTraces(PersistenceTraceListRequest.builder().limit(10L).build()).size());
      // A limit above Long.MAX_VALUE cannot be written in the typed request: send the exact wide number through the
      // raw operation. Rust accepts it and applies its own trace query cap.
      BigInteger wideLimit = BigInteger.valueOf(Long.MAX_VALUE).add(BigInteger.ONE);
      ObjectNode wide = MAPPER.createObjectNode().put("handle", store.handle());
      wide.put("limit", wideLimit);
      JsonNode listed = ish.invoke("persistence.trace.list", wide);
      assertEquals(1, listed.path("traces").size());
      assertTrue(connector.scans.get() > 0, "Rust applied the query itself over the connector's scans (scan mode is the only mode)");
    }
  }

  @Test
  void connectorPersistenceUsesRustDefaultsForOmittedOptions() {
    try (IshClient ish = new IshClient();
        PersistenceStore store = ish.openStorageConnector(
            PersistenceOpenConnectorRequest.builder().capacity(16L).build(), new MemoryStorageConnector())) {
      store.startTrace(PersistenceTraceStartRequest.builder().traceId("java-connector-defaults").build());
      store.finishTrace(PersistenceTraceFinishRequest.builder().traceId("java-connector-defaults").build());
      assertEquals(16L, store.getRingBufferStats().capacity());
      assertEquals("completed", store.listTraces(PersistenceTraceListRequest.builder().limit(10L).build()).get(0).status());
    }
  }

  @Test
  void workflowAdapterReplaysThroughRustStepStateMachine() {
    Map<String, JsonNode> rows = new java.util.LinkedHashMap<>();
    WorkflowStepStore adapter = new WorkflowStepStore() {
      String key(JsonNode request) {
        return request.path("workflow_id").asText() + "/" + request.path("step_name").asText() + "/" + request.path("step_key").asText();
      }

      public JsonNode getStepResult(JsonNode request) {
        return rows.get(key(request));
      }

      public boolean claimWorkflowStep(JsonNode request) {
        String id = key(request);
        if (rows.containsKey(id)) return false;
        ObjectNode row = MAPPER.createObjectNode().put("snapshot_id", request.path("snapshot_id").asText()).put("status", "running");
        row.set("input", request.path("input_payload"));
        rows.put(id, row);
        return true;
      }

      public void saveStepResult(JsonNode request) {
        ObjectNode row = MAPPER.createObjectNode().put("snapshot_id", request.path("snapshot_id").asText())
            .put("status", request.path("status").asText());
        row.set("input", request.path("input_payload"));
        row.set("output", request.path("output_payload"));
        rows.put(key(request), row);
      }
    };
    var executions = new AtomicInteger();
    try (IshClient ish = new IshClient(); PersistenceStore store = ish.openWorkflowStepStore(adapter)) {
      WorkflowCallbackStepRunRequest request = WorkflowCallbackStepRunRequest.builder().handle(store.handle())
          .workflowId("java-adapter").stepName("work").stepKey("fixed").input(Map.of("value", 1)).build();
      var first = ish.workflowCallbackStepRunHandler(request, (Callbacks.JsonHandler) input -> {
        executions.incrementAndGet();
        return Map.of("answer", 42);
      });
      var replay = ish.workflowCallbackStepRunHandler(request, (Callbacks.JsonHandler) input -> {
        executions.incrementAndGet();
        return Map.of("answer", -1);
      });
      assertEquals(Map.of("answer", 42), first.output());
      assertEquals(first.output(), replay.output());
      assertEquals(1, executions.get());
      assertEquals(1, rows.size());
      assertEquals("completed", rows.values().iterator().next().path("status").asText());
    }
  }

  // ------------------------------------------------------------------------------------------ workflow graphs

  @Test
  void workflowGraphRoutesAndPersistsThroughRust() {
    Thread callerThread = Thread.currentThread();
    AtomicReference<Thread> callbackThread = new AtomicReference<>();
    MemoryStorageConnector connector = new MemoryStorageConnector();
    try (IshClient ish = new IshClient();
        PersistenceStore store = ish.openStorageConnector(
            PersistenceOpenConnectorRequest.builder().capacity(32L).build(), connector)) {
      WorkflowGraph graph = new WorkflowGraphBuilder().entry("start").addStep("start", "echo").addEdge("start", "END").build();
      assertTrue(ish.workflowGraphValidate(WorkflowGraphValidateRequest.builder().graph(graph).build()).valid());
      WorkflowGraphRunResponse result = ish.workflowGraphRunHandlers(
          WorkflowGraphRunRequest.builder().handle(store.handle()).workflowId("java-graph-test").graph(graph)
              .initialState(Map.of("value", 42)).build(),
          Map.of(), (name, input) -> {
            callbackThread.set(Thread.currentThread());
            return input;
          });
      assertEquals(42, MAPPER.valueToTree(result.state()).path("value").asInt());
      assertNotNull(callbackThread.get());
      assertNotSame(callerThread, callbackThread.get(),
          "Rust dispatches workflow callbacks on a worker thread; the FFM upcall arena must be shared");
      assertFalse(connector.rows.isEmpty(), "Rust persisted the run through the host connector");
    }
  }

  @Test
  void workflowPerStepCallbacksCoverStepsJoinsAndMaps() throws Exception {
    JsonNode items = MAPPER.readTree("[\"a\",\"b\"]");
    try (IshClient ish = new IshClient(); PersistenceStore store = new PersistenceStore(ish)) {
      WorkflowGraph mapGraph = new WorkflowGraphBuilder().entry("start")
          .addStep("start", "start_handler")
          .addNode(GraphNode.builder().id("map").kind(GraphNodeKind.MAP_FAN_OUT).handler("map_handler").itemsPath("items").outputKey("mapped").build())
          .addEdge("start", "map").addEdge("map", "END").build();
      Map<String, StepHandler> mapHandlers = Map.of(
          "start_handler", (name, input) -> MAPPER.createObjectNode().set("items", items),
          "map_handler", (name, input) -> input.path("item"));
      WorkflowGraphRunResponse result = ish.workflowGraphRunHandlers(
          WorkflowGraphRunRequest.builder().handle(store.handle()).workflowId("java-per-step-callbacks").graph(mapGraph)
              .initialState(Map.of()).build(), mapHandlers);
      assertEquals(MAPPER.readTree("[\"a\",\"b\"]"), MAPPER.valueToTree(result.state()).path("mapped"));

      WorkflowGraph joinGraph = new WorkflowGraphBuilder().entry("start")
          .addStep("start", "start_handler")
          .addStep("left", "left_handler")
          .addStep("right", "right_handler")
          .addNode(GraphNode.builder().id("join").kind(GraphNodeKind.STEP).handler("join_handler").join(true).build())
          .addParallelEdge("start", "left", "right")
          .addEdge("left", "join").addEdge("right", "join").addEdge("join", "END").build();
      Map<String, StepHandler> joinHandlers = Map.of(
          "start_handler", (name, input) -> MAPPER.createObjectNode().put("value", 1),
          "left_handler", (name, input) -> MAPPER.createObjectNode().put("left", true),
          "right_handler", (name, input) -> MAPPER.createObjectNode().put("right", true),
          "join_handler", (name, input) -> MAPPER.createObjectNode().put("joined", true));
      JsonNode joined = MAPPER.valueToTree(ish.workflowGraphRunHandlers(
          WorkflowGraphRunRequest.builder().handle(store.handle()).workflowId("java-per-step-join").graph(joinGraph)
              .initialState(Map.of()).build(), joinHandlers).state());
      assertTrue(joined.path("joined").asBoolean(), joined.toString());
      assertTrue(joined.path("left").asBoolean());
      assertTrue(joined.path("right").asBoolean());
    }
  }

  @Test
  void workflowConditionBuildersUseCanonicalRustJsonShape() throws Exception {
    Condition condition = Condition.all(Condition.gte("score", 1), Condition.not(Condition.exists("error")));
    assertEquals("{\"all\":[{\"op\":\"gte\",\"path\":\"score\",\"value\":1},{\"not\":{\"op\":\"exists\",\"path\":\"error\"}}]}",
        MAPPER.writeValueAsString(condition));
    // Rust accepts the canonical shape inside a graph and rejects nothing about it.
    try (IshClient ish = new IshClient()) {
      WorkflowGraph graph = new WorkflowGraphBuilder().entry("a").addStep("a", "h")
          .setConditionalEdge("a", new ConditionalEdges(List.of(new ConditionalBranch("END", condition)), "END")).build();
      assertTrue(ish.workflowGraphValidate(WorkflowGraphValidateRequest.builder().graph(graph).build()).valid());
    }
  }

  @Test
  void workflowMapStepOptionsArePassedToRustValidation() {
    try (IshClient ish = new IshClient()) {
      WorkflowGraph graph = new WorkflowGraphBuilder().entry("map")
          .addNode(GraphNode.builder().id("map").kind(GraphNodeKind.MAP_FAN_OUT).handler("map_item").itemsPath("items").outputKey("mapped").maxConcurrency(1L).maxVisits(0L).build())
          .build();
      IshException error = assertThrows(IshException.class,
          () -> ish.workflowGraphValidate(WorkflowGraphValidateRequest.builder().graph(graph).build()));
      assertTrue(error.getMessage().contains("max_visits"), error.getMessage());
    }
  }

  @Test
  void workflowGraphOrdersMapAndParallelReducersAndRunsBoundedLoop() throws Exception {
    MemoryStorageConnector connector = new MemoryStorageConnector();
    try (IshClient ish = new IshClient();
        PersistenceStore store = ish.openStorageConnector(PersistenceOpenConnectorRequest.builder().capacity(64L).build(), connector)) {
      var calls = new ConcurrentHashMap<String, AtomicInteger>();
      var activeMap = new AtomicInteger();
      var maxActiveMap = new AtomicInteger();
      WorkflowGraph graph = new WorkflowGraphBuilder().entry("start")
          .addStep("start", "noop")
          .addNode(GraphNode.builder().id("map").kind(GraphNodeKind.MAP_FAN_OUT).handler("map_item").itemsPath("items").outputKey("mapped").maxConcurrency(2L).build())
          .addStep("fork", "noop")
          .addStep("branch_a", "branch_a")
          .addStep("branch_b", "branch_b")
          .addNode(GraphNode.builder().id("join").kind(GraphNodeKind.STEP).handler("noop").join(true).build())
          .addStep("draft", "draft")
          .addStep("verify", "noop")
          .addEdge("start", "map").addEdge("map", "fork")
          .addParallelEdge("fork", "branch_a", "branch_b")
          .addEdge("branch_a", "join").addEdge("branch_b", "join").addEdge("join", "draft").addEdge("draft", "verify")
          .setConditionalEdge("verify", new ConditionalEdges(
              List.of(new ConditionalBranch("draft", Condition.all(Condition.lt("score", 0.8), Condition.gte("score", 0)))), "END"))
          .setReducer("ordered", StateReducer.APPEND).setReducer("sum", StateReducer.SUM).maxSteps(24L).build();
      WorkflowGraphRunResponse response = ish.workflowGraphRunHandlers(
          WorkflowGraphRunRequest.builder().handle(store.handle()).workflowId("java-graph-fanout-loop").graph(graph)
              .initialState(Map.of("items", List.of("first", "second", "third"), "score", 0)).build(),
          Map.of(), (name, state) -> {
            calls.computeIfAbsent(name, ignored -> new AtomicInteger()).incrementAndGet();
            if (name.equals("map_item")) {
              int active = activeMap.incrementAndGet();
              maxActiveMap.accumulateAndGet(active, Math::max);
              try {
                Thread.sleep(state.path("index").asInt() == 0 ? 4 : 2);
                return state.path("item");
              } finally {
                activeMap.decrementAndGet();
              }
            }
            if (name.equals("branch_a")) {
              Thread.sleep(2);
              return MAPPER.readTree("{\"ordered\":[\"a\"],\"sum\":1}");
            }
            if (name.equals("branch_b")) return MAPPER.readTree("{\"ordered\":[\"b\"],\"sum\":2}");
            if (name.equals("draft")) return MAPPER.createObjectNode().put("score", state.path("score").asDouble() + 0.4);
            return MAPPER.createObjectNode();
          });
      JsonNode state = MAPPER.valueToTree(response.state());
      assertEquals(MAPPER.readTree("[\"first\",\"second\",\"third\"]"), state.path("mapped"));
      assertEquals(MAPPER.readTree("[\"a\",\"b\"]"), state.path("ordered"));
      assertEquals(3, state.path("sum").asDouble());
      assertEquals(0.8, state.path("score").asDouble(), 1e-9);
      assertEquals(3, calls.get("map_item").get());
      assertTrue(maxActiveMap.get() >= 1 && maxActiveMap.get() <= 2, "map concurrency " + maxActiveMap.get());
      assertEquals(1, calls.get("branch_a").get());
      assertEquals(1, calls.get("branch_b").get());
      assertEquals(2, calls.get("draft").get());
    }
  }
}
