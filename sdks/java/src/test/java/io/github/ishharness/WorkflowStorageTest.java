package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.JsonNode;
import java.math.BigInteger;
import java.util.List;
import java.util.Map;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.atomic.AtomicInteger;
import org.junit.jupiter.api.Test;

/** The generated workflow graph builder, Condition constructors, step dispatch and storage connector. Hand-written test. */
class WorkflowStorageTest {
  private static class MemoryConnector implements StorageConnector, WorkflowStepStore {
    final Map<String, JsonNode> rows = new ConcurrentHashMap<>();
    final AtomicInteger scans = new AtomicInteger();

    public JsonNode get(String collection, String key) {
      return rows.get(collection + "/" + key);
    }

    public void put(String collection, String key, JsonNode record) {
      rows.put(collection + "/" + key, record);
    }

    public boolean putIf(String collection, String key, JsonNode record, BigInteger expectedRevision) {
      synchronized (rows) {
        JsonNode row = rows.get(collection + "/" + key);
        BigInteger current = row != null && row.has("revision") ? row.get("revision").bigIntegerValue() : null;
        if (!java.util.Objects.equals(current, expectedRevision)) return false;
        rows.put(collection + "/" + key, record);
        return true;
      }
    }

    public List<JsonNode> scan(String collection) {
      scans.incrementAndGet();
      return rows.entrySet().stream().filter(e -> e.getKey().startsWith(collection + "/")).map(Map.Entry::getValue).toList();
    }

    public boolean delete(String collection, String key) {
      return rows.remove(collection + "/" + key) != null;
    }

    public JsonNode getStepResult(JsonNode arguments) {
      return rows.get(stepKey(arguments));
    }

    public boolean claimWorkflowStep(JsonNode arguments) {
      return rows.putIfAbsent(stepKey(arguments), row(arguments, "running")) == null;
    }

    public void saveStepResult(JsonNode arguments) {
      rows.put(stepKey(arguments), row(arguments, arguments.get("status").asText()));
    }

    private static JsonNode row(JsonNode arguments, String status) {
      return IshJson.MAPPER.valueToTree(Map.of("snapshot_id", arguments.path("snapshot_id"), "status", status,
          "input", arguments.path("input_payload"), "output", arguments.path("output_payload")));
    }

    private static String stepKey(JsonNode arguments) {
      return arguments.get("workflow_id").asText() + "/" + arguments.get("step_name").asText() + "/" + arguments.get("step_key").asText();
    }
  }

  @Test
  void graphBuilderAndConditionsRunThroughRust() {
    try (IshClient client = new IshClient(); PersistenceStore store = new PersistenceStore(client)) {
      WorkflowGraph graph = new WorkflowGraphBuilder().entry("start")
          .addStep("start", "noop")
          .addNode(GraphNode.builder().id("map").kind(GraphNodeKind.MAP_FAN_OUT).handler("map_item").itemsPath("items").outputKey("mapped").maxConcurrency(2L).build())
          .addNode(GraphNode.builder().id("draft").kind(GraphNodeKind.STEP).handler("draft").maxVisits(3L).build())
          .addStep("verify", "noop")
          .addEdge("start", "map").addEdge("map", "draft").addEdge("draft", "verify")
          .setConditionalEdge("verify", new ConditionalEdges(
              List.of(new ConditionalBranch("draft", Condition.all(Condition.lt("score", 0.8), Condition.gte("score", 0.0)))), "END"))
          .maxSteps(24L).build();
      List<String> calls = new CopyOnWriteArrayList<>();
      StepHandler handler = (name, input) -> {
        calls.add(name);
        return switch (name) {
          case "map_item" -> input.get("item");
          case "draft" -> Map.of("score", input.get("score").asDouble() + 0.4);
          default -> Map.of();
        };
      };
      WorkflowGraphRunRequest request = WorkflowGraphRunRequest.builder().handle(store.handle()).workflowId("java-graph").graph(graph)
          .initialState(Map.of("items", List.of("a", "b", "c"), "score", 0.0)).build();
      WorkflowGraphRunResponse first = client.workflowGraphRunHandlers(request, null, handler);
      JsonNode state = IshJson.MAPPER.valueToTree(first.state());
      assertTrue(state.get("score").asDouble() >= 0.8, "conditional loop did not converge: " + state);
      assertEquals(3, state.get("mapped").size());
      assertEquals(3, calls.stream().filter("map_item"::equals).count());
      assertEquals(2, calls.stream().filter("draft"::equals).count());
      int before = calls.size();
      client.workflowGraphRunHandlers(request, null, handler);
      assertEquals(before, calls.size(), "a replay must not call the handlers again");
    }
  }

  @Test
  void rustRejectsAStepNobodyRegistered() {
    try (IshClient client = new IshClient(); PersistenceStore store = new PersistenceStore(client)) {
      WorkflowGraph graph = new WorkflowGraphBuilder().entry("a").addStep("a", "missing").addEdge("a", "END").build();
      WorkflowGraphRunRequest request = WorkflowGraphRunRequest.builder().handle(store.handle()).workflowId("java-missing").graph(graph).initialState(Map.of()).build();
      AtomicInteger ran = new AtomicInteger();
      IshException error = assertThrows(IshException.class, () -> client.workflowGraphRunHandlers(request, Map.of("other", (name, input) -> {
        ran.incrementAndGet();
        return null;
      })));
      assertTrue(error.getMessage().contains("no callback registered for workflow step 'missing'"), error.getMessage());
      assertEquals(0, ran.get());
    }
  }

  @Test
  void storageConnectorServesARustPersistenceHandle() {
    try (IshClient client = new IshClient()) {
      MemoryConnector connector = new MemoryConnector();
      try (PersistenceStore store = client.openStorageConnector(PersistenceOpenConnectorRequest.builder().scanMode(true).build(), connector)) {
        store.startTrace(PersistenceTraceStartRequest.builder().traceId("t1").agentName("a").inputPrompt("p").build());
        store.flush();
        String traces = IshJson.text(store.listTraces());
        assertTrue(traces.contains("t1"), "trace not listed through the connector: " + traces);
        assertTrue(!connector.rows.isEmpty() && connector.scans.get() > 0, "Rust did not use the host connector");
      }
    }
  }

  /** A connector that also serves query pushdown; it records every query Rust sends. */
  private static final class QueryingConnector extends MemoryConnector implements StorageQuerier {
    final List<JsonNode> queries = new CopyOnWriteArrayList<>();

    public List<JsonNode> query(String collection, JsonNode filters, String orderBy, boolean descending, BigInteger limit) {
      queries.add(IshJson.MAPPER.valueToTree(Map.of(
          "collection", collection, "filters", filters, "order_by", String.valueOf(orderBy), "descending", descending, "limit", String.valueOf(limit))));
      java.util.stream.Stream<JsonNode> found = rows.entrySet().stream().filter(e -> e.getKey().startsWith(collection + "/")).map(Map.Entry::getValue)
          .filter(row -> {
            for (var it = filters.fields(); it.hasNext();) {
              var f = it.next();
              JsonNode value = row;
              for (String part : f.getKey().split("\\.")) value = value.path(part);
              if (!value.equals(f.getValue())) return false;
            }
            return true;
          });
      if (orderBy != null) {
        java.util.Comparator<JsonNode> order = java.util.Comparator.comparing(row -> row.path(orderBy),
            (a, b) -> a.isNumber() && b.isNumber() ? Double.compare(a.asDouble(), b.asDouble()) : a.asText().compareTo(b.asText()));
        found = found.sorted(descending ? order.reversed() : order);
      }
      if (limit != null) found = found.limit(limit.longValue());
      return found.toList();
    }
  }

  private static JsonNode listings(IshClient client, StorageConnector connector) {
    try (PersistenceStore store = client.openStorageConnector(connector)) {
      for (int i = 0; i < 3; i++) {
        store.startTrace(PersistenceTraceStartRequest.builder().traceId("t" + i).agentName("a").inputPrompt("p").startTime(100.0 + i).build());
        store.logSpan(PersistenceSpanLogRequest.builder().traceId("t1").spanId("s" + i).name("n" + i).durationMs(1.0 + i).build());
      }
      store.flush();
      return IshJson.MAPPER.valueToTree(Map.of("traces", store.listTraces(PersistenceTraceListRequest.builder().limit(2L).build()),
          "spans", store.listSpans(PersistenceSpanListRequest.builder().traceId("t1").build())));
    }
  }

  @Test
  void storageQuerierReceivesPushdownAndMatchesScanMode() {
    try (IshClient client = new IshClient()) {
      MemoryConnector scanning = new MemoryConnector();
      QueryingConnector querying = new QueryingConnector();
      JsonNode scanned = listings(client, scanning);
      JsonNode pushed = listings(client, querying);
      assertEquals(scanned, pushed, "pushdown results differ from scan mode");
      assertEquals(2, pushed.get("traces").size(), "limit not applied: " + pushed);
      assertEquals(3, pushed.get("spans").size(), "span filter: " + pushed);
      assertTrue(scanning.scans.get() > 0, "the scan-only connector was not scanned");
      assertEquals(0, querying.scans.get(), "a querier connector must not be scanned: " + querying.queries);
      String queries = querying.queries.toString();
      assertTrue(querying.queries.stream().anyMatch(q -> !q.get("limit").asText().equals("null")), "no limit pushed down: " + queries);
      assertTrue(querying.queries.stream().anyMatch(q -> !q.get("order_by").asText().equals("null")), "no order pushed down: " + queries);
      assertTrue(querying.queries.stream().anyMatch(q -> q.get("filters").path("trace_id").asText().equals("t1")), "no filter pushed down: " + queries);
    }
  }

  @Test
  void workflowStepStoreRunsADurableCallbackStepOnce() {
    try (IshClient client = new IshClient()) {
      MemoryConnector steps = new MemoryConnector();
      try (PersistenceStore store = client.openWorkflowStepStore(steps)) {
        AtomicInteger executions = new AtomicInteger();
        WorkflowCallbackStepRunRequest request = WorkflowCallbackStepRunRequest.builder().handle(store.handle()).workflowId("java-adapter")
            .stepName("work").stepKey("fixed").input(Map.of("value", 1)).build();
        Callbacks.JsonHandler execute = input -> {
          executions.incrementAndGet();
          return Map.of("answer", input.get("value").asInt() + 41);
        };
        WorkflowCallbackStepRunResponse first = client.workflowCallbackStepRunHandler(request, execute);
        WorkflowCallbackStepRunResponse replay = client.workflowCallbackStepRunHandler(request, execute);
        assertEquals(Map.of("answer", 42), first.output());
        assertEquals(Map.of("answer", 42), replay.output());
        assertEquals(1, executions.get(), "host executions");
        assertFalse(steps.rows.isEmpty(), "Rust did not persist through the step store");
      }
    }
  }
}
