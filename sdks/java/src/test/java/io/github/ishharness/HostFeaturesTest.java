package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicReference;
import java.util.regex.Pattern;
import org.junit.jupiter.api.Test;

/** Host features Rust owns and the adapter only delivers: run cancellation reaching a pending host model and an in-flight
 * read-only host tool, the host persistence object, delegation refusals, mcp.transport.agent_tools and persistence.resolve. */
class HostFeaturesTest {
  private static final ObjectMapper MAPPER = new ObjectMapper();

  private static JsonNode objectSchema() {
    return MAPPER.createObjectNode().put("type", "object");
  }

  /** Cancels token on another thread once entered counts down. */
  private static void cancelWhenEntered(CountDownLatch entered, IshClient.CancellationToken token) {
    Thread thread = new Thread(() -> {
      try {
        if (entered.await(10, TimeUnit.SECONDS)) token.cancel();
      } catch (InterruptedException ignored) {
        Thread.currentThread().interrupt();
      }
    });
    thread.setDaemon(true);
    thread.start();
  }

  // A host callback Rust abandons is also interrupted: the wait ends either way and reports what the token says.
  private static boolean awaitCancelled(IshClient.CancellationToken token) {
    long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(10);
    try {
      while (!token.isCancelled() && System.nanoTime() < deadline) Thread.sleep(5);
    } catch (InterruptedException interrupted) {
      // the kernel interrupts the request's thread when Rust abandons it
    }
    return token.isCancelled();
  }

  // ------------------------------------------------------------------------------------------- cancellation

  @Test
  void aCancellableModelProviderObservesTheRunsCancellation() throws Exception {
    try (IshClient ish = IshClient.load(); IshClient.CancellationToken token = ish.newCancellationToken()) {
      CountDownLatch entered = new CountDownLatch(1);
      AtomicReference<IshClient.CancellationToken> given = new AtomicReference<>();
      CountDownLatch done = new CountDownLatch(1);
      AtomicBoolean observed = new AtomicBoolean();
      var request = new IshClient.AgentRequest("m", "system", "prompt").maxTurns(2)
          .modelProvider((IshClient.CancellableHostModelProvider) (model, cancellation) -> {
            given.set(cancellation);
            entered.countDown();
            observed.set(awaitCancelled(cancellation));
            done.countDown();
            return MockModelSupport.finalAnswer("late");
          });
      cancelWhenEntered(entered, token);
      IshException error = assertThrows(IshException.class, () -> ish.run(request, token));
      // Rust stopped waiting for the pending request; the provider still finishes on its own thread.
      assertTrue(done.await(10, TimeUnit.SECONDS));
      assertNotSame(token, given.get(), "the provider receives its request's own token");
      assertTrue(given.get().isCancelled(), "the request's token follows the run's");
      assertTrue(observed.get(), "the provider saw the cancellation while its request was pending");
      assertTrue(IshJson.message(error).toLowerCase().contains("cancel"), error.getMessage());
    }
  }

  @Test
  void theOneArgumentModelProviderStillWorks() {
    try (IshClient ish = IshClient.load()) {
      var request = new IshClient.AgentRequest("m", "system", "prompt").modelProvider(model -> MockModelSupport.finalAnswer("plain"));
      assertEquals("plain", ish.run(request).path("content").asText());
    }
  }

  @Test
  void aReadOnlyCancellableToolIsInterruptedWhenTheRunIsCancelled() throws Exception {
    try (IshClient ish = IshClient.load(); IshClient.CancellationToken token = ish.newCancellationToken()) {
      CountDownLatch entered = new CountDownLatch(1);
      CountDownLatch released = new CountDownLatch(1);
      CountDownLatch saw = new CountDownLatch(1);
      AtomicBoolean observed = new AtomicBoolean();
      AtomicBoolean returned = new AtomicBoolean();
      var request = new IshClient.AgentRequest("m", "system", "prompt").maxTurns(3)
          .addTool(IshClient.AgentTool.of("lookup", "Reads", objectSchema(), (IshClient.CancellableToolHandler) (arguments, cancellation) -> {
            entered.countDown();
            observed.set(awaitCancelled(cancellation));
            saw.countDown();
            released.await(10, TimeUnit.SECONDS); // keeps running after the cancellation: Rust must not wait for it
            returned.set(true);
            return "late";
          }).options(new IshClient.AgentToolOptions().readOnly(true)));
      request.modelProvider(model -> MockModelSupport.toolCall("lookup", Map.of()));
      cancelWhenEntered(entered, token);
      try {
        IshException error = assertThrows(IshException.class, () -> ish.run(request, token));
        assertTrue(IshJson.message(error).toLowerCase().contains("cancel"), error.getMessage());
        assertFalse(returned.get(), "Rust abandoned the read-only call instead of waiting for it");
        assertTrue(saw.await(10, TimeUnit.SECONDS));
        assertTrue(observed.get(), "the in-flight tool saw the cancellation");
      } finally {
        released.countDown();
      }
    }
  }

  // ---------------------------------------------------------------------------------------- host persistence

  /** Records every hook call as {hook, fields}. */
  static final class Recorder implements IshClient.HostPersistence {
    final List<Map<String, Object>> calls = new CopyOnWriteArrayList<>();
    final AtomicReference<IshClient.CancellationToken> cancelOnStart = new AtomicReference<>();

    List<String> hookNames() {
      return calls.stream().map(call -> (String) call.get("hook")).toList();
    }

    @Override
    public void startTrace(String traceId, String agentName, String inputPrompt, double startTime) {
      calls.add(Map.of("hook", "start_trace", "trace_id", traceId, "agent_name", agentName, "input_prompt", inputPrompt, "start_time", startTime));
    }

    @Override
    public JsonNode getSessionHistory(String sessionId) {
      calls.add(Map.of("hook", "get_session_history", "session_id", sessionId));
      return MAPPER.valueToTree(List.of(Map.of("role", "user", "content", "earlier"), Map.of("role", "assistant", "content", "before")));
    }

    @Override
    public void logSpan(String traceId, String spanId, String parentSpanId, String entityType, String entityName, JsonNode inputPayload, JsonNode outputPayload) {
      calls.add(Map.of("hook", "log_span", "trace_id", traceId, "span_id", spanId, "entity_type", entityType, "entity_name", entityName));
    }

    @Override
    public void endTrace(String traceId, String outputResponse, Double endTime, Double durationMs, String error, String status) {
      var call = new java.util.HashMap<String, Object>();
      call.put("hook", "end_trace");
      call.put("trace_id", traceId);
      call.put("output_response", outputResponse);
      call.put("duration_ms", durationMs);
      call.put("error", error);
      call.put("status", status);
      calls.add(call);
    }

    @Override
    public void saveSessionMessage(String sessionId, String role, String content, JsonNode toolCalls, String toolCallId, String name) {
      calls.add(Map.of("hook", "save_session_message", "session_id", sessionId, "role", role, "content", content == null ? "" : content));
    }
  }

  private static IshClient.AgentRequest persistenceRequest(Recorder recorder) {
    return new IshClient.AgentRequest("m", "s", "p").agentName("keeper").traceId("tr_java").sessionId("sess-1").maxTurns(3)
        .addTool(IshClient.AgentTool.of("echo", "Echoes", objectSchema(), arguments -> "echoed")).hostPersistence(recorder);
  }

  @Test
  void hostPersistenceHooksRunInRustsOrderWithRustsSpanIds() {
    try (IshClient ish = IshClient.load()) {
      Recorder recorder = new Recorder();
      var request = persistenceRequest(recorder);
      assertEquals(5, request.toJson().path("host_persistence").path("hooks").size(), "an object overriding every hook declares all five");
      var run = MockModelSupport.run(ish, request, turn -> turn == 0
          ? MockModelSupport.toolCall("echo", Map.of())
          : MockModelSupport.finalAnswer("finished"));
      assertEquals("finished", run.result().path("content").asText());
      List<String> names = recorder.hookNames();
      assertEquals(List.of("start_trace", "get_session_history", "log_span", "log_span", "log_span", "end_trace"), names.subList(0, 6), names.toString());
      assertTrue(names.size() > 6 && names.subList(6, names.size()).stream().allMatch("save_session_message"::equals), names.toString());
      var calls = recorder.calls;
      assertEquals("tr_java", calls.get(0).get("trace_id"));
      assertEquals("keeper", calls.get(0).get("agent_name"));
      assertEquals("p", calls.get(0).get("input_prompt"));
      assertTrue((double) calls.get(0).get("start_time") > 1.0e9);
      assertEquals("sess-1", calls.get(1).get("session_id"));
      Pattern spanId = Pattern.compile("^sp_(model|tool)_tr_java_\\d+_[0-9a-f]{6}$");
      assertEquals(List.of("model", "tool", "model"), calls.subList(2, 5).stream().map(call -> call.get("entity_type")).toList());
      for (var span : calls.subList(2, 5)) assertTrue(spanId.matcher((String) span.get("span_id")).matches(), span.toString());
      assertEquals("echo", calls.get(3).get("entity_name"));
      assertEquals("finished", calls.get(5).get("output_response"));
      assertNull(calls.get(5).get("status"));
      String first = run.request(0).toString();
      assertTrue(first.contains("earlier") && first.contains("before"), "the model continues the session Rust read through get_session_history: " + first);
      assertTrue(calls.subList(6, calls.size()).stream().allMatch(call -> "sess-1".equals(call.get("session_id"))));
      assertEquals("finished", calls.get(calls.size() - 1).get("content"));
    }
  }

  @Test
  void onlyTheDeclaredHooksAreCalled() {
    try (IshClient ish = IshClient.load()) {
      List<String> ended = new CopyOnWriteArrayList<>();
      IshClient.HostPersistence endOnly = new IshClient.HostPersistence() {
        @Override
        public void endTrace(String traceId, String outputResponse, Double endTime, Double durationMs, String error, String status) {
          ended.add(traceId);
        }
      };
      var request = new IshClient.AgentRequest("m", "s", "p").agentName("keeper").traceId("tr_java").maxTurns(3).hostPersistence(endOnly);
      assertEquals("[\"end_trace\"]", request.toJson().path("host_persistence").path("hooks").toString());
      MockModelSupport.run(ish, request, turn -> MockModelSupport.finalAnswer("done"));
      assertEquals(List.of("tr_java"), ended);
      var none = new IshClient.AgentRequest("m", "s", "p").maxTurns(3).hostPersistence(new IshClient.HostPersistence() {});
      IshException refused = assertThrows(IshException.class, () -> MockModelSupport.run(ish, none, turn -> MockModelSupport.finalAnswer("never")));
      assertTrue(IshJson.message(refused).contains("declares no hooks"), refused.getMessage());
    }
  }

  @Test
  void aStreamCancelledEarlyEndsTheTraceAsCancelled() {
    try (IshClient ish = IshClient.load(); IshClient.CancellationToken token = ish.newCancellationToken()) {
      Recorder recorder = new Recorder();
      var request = persistenceRequest(recorder).modelProvider((IshClient.CancellableHostModelProvider) (model, cancellation) -> {
        cancellation.cancel();
        return MockModelSupport.finalAnswer("never used");
      });
      IshException error = assertThrows(IshException.class, () -> ish.stream(request, event -> {}, token));
      assertTrue(IshJson.message(error).toLowerCase().contains("cancel"), error.getMessage());
      var last = recorder.calls.get(recorder.calls.size() - 1);
      assertEquals("end_trace", last.get("hook"), recorder.hookNames().toString());
      assertEquals("cancelled", last.get("status"));
      assertNotNull(last.get("error"));
      assertFalse(recorder.hookNames().contains("log_span"));
    }
  }

  // -------------------------------------------------------------------------------------------- delegation

  @Test
  void rustRefusesDelegationCyclesAndRunsPastTheDepthLimit() {
    try (IshClient ish = IshClient.load()) {
      AtomicReference<IshException> cycle = new AtomicReference<>();
      AtomicReference<IshException> depth = new AtomicReference<>();
      var request = new IshClient.AgentRequest("m", "system", "prompt").agentName("parent").maxDepth(1).maxTurns(3)
          .addSubagents(List.of(new IshClient.AgentSubagent("reviewer", "Reviews").hostExecute((arguments, token) -> {
            // The nested runs carry the delegation Rust handed over (chain [parent], max_depth 1).
            var back = new IshClient.AgentRequest("m", "s", "loop").agentName("parent").modelProvider(model -> MockModelSupport.finalAnswer("x"));
            cycle.set(assertThrows(IshException.class, () -> ish.run(back)));
            var deeper = new IshClient.AgentRequest("m", "s", "deeper").agentName("reviewer").modelProvider(model -> MockModelSupport.finalAnswer("x"));
            depth.set(assertThrows(IshException.class, () -> ish.run(deeper)));
            return "refused";
          })));
      MockModelSupport.run(ish, request, turn -> turn == 0
          ? MockModelSupport.toolCall("task", Map.of("subagent_name", "reviewer", "prompt", "go"))
          : MockModelSupport.finalAnswer("final"));
      assertEquals("subagent_cycle", cycle.get().code(), cycle.get().getMessage());
      assertTrue(cycle.get().getMessage().contains("parent"), cycle.get().getMessage());
      assertEquals("subagent_depth_exceeded", depth.get().code(), depth.get().getMessage());
    }
  }

  // ------------------------------------------------------------------------------- generated operations

  @Test
  void mcpTransportAgentToolsLetRustCallTheMcpToolItself() {
    try (IshClient ish = IshClient.load();
        McpTransportHandle transport = ish.ops().mcpTransportStartStdioHandle(McpTransportStartStdioRequest.builder().command(PortEMcpTransportTest.peerCommand()).build())) {
      var tools = transport.agentTools().tools();
      assertEquals(1, tools.size());
      var echo = tools.get(0);
      assertEquals("echo", echo.name());
      assertEquals(OpNames.MCP_TRANSPORT_CALL, echo.operation());
      assertEquals(transport.id(), echo.basePayload().get("handle"));
      assertEquals("call_tool", echo.basePayload().get("action"));
      assertEquals("params.arguments", echo.argumentsField());
      var request = new IshClient.AgentRequest("m", "system", "prompt").maxTurns(3).operationTool(MAPPER.valueToTree(echo));
      assertTrue(request.toJson().path("registered_tools").isEmpty(), "no host callback serves the MCP tool");
      var run = MockModelSupport.run(ish, request, turn -> turn == 0
          ? MockModelSupport.toolCall("echo", Map.of("value", 7))
          : MockModelSupport.finalAnswer("final"));
      assertEquals("final", run.result().path("content").asText());
      assertTrue(run.request(1).toString().contains("shared transport works"), "Rust called the MCP tool and returned its text");
    }
  }

  @Test
  void persistenceResolveCreatesReusesAndRefuses() throws Exception {
    try (IshClient ish = IshClient.load()) {
      Path dir = Files.createTempDirectory("ish-resolve");
      String db = dir.resolve("store.db").toString();
      var created = ish.ops().persistenceResolve(PersistenceResolveRequest.builder().path(db).build());
      assertTrue(created.created());
      assertFalse(created.memory());
      assertEquals(db, created.dbPath());
      var reused = ish.ops().persistenceResolve(PersistenceResolveRequest.builder().handle(created.handle()).build());
      assertFalse(reused.created());
      assertEquals(created.handle(), reused.handle());
      var defaulted = ish.ops().persistenceResolve();
      assertTrue(defaulted.created());
      assertNotEquals(created.handle(), defaulted.handle());
      IshException refused = assertThrows(IshException.class,
          () -> ish.ops().persistenceResolve(PersistenceResolveRequest.builder().path("postgresql://localhost/db").build()));
      assertTrue(refused.getMessage().toLowerCase().contains("not implemented"), refused.getMessage());
      ish.ops().closeHandle(created.handle());
      ish.ops().closeHandle(defaulted.handle());
    }
  }
}
