package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import java.net.URI;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;
import java.time.Duration;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CompletionException;
import java.util.concurrent.atomic.AtomicBoolean;
import org.junit.jupiter.api.Test;

/** CompletionStage-returning host handlers (the old SDK's handler form) for McpServer, A2ARouter, ACPServer and workflow steps, and
 * the per-request handler timeout of AgentHttpServer. See sdks/generator/TEST_PORT_LEDGER.md. */
class PortAsyncHandlerTest {
  private static Map<String, Object> descriptor(Object... kv) {
    Map<String, Object> out = new LinkedHashMap<>();
    for (int i = 0; i < kv.length; i += 2) out.put((String) kv[i], kv[i + 1]);
    return out;
  }

  private static Map<String, Object> rpc(int id, String method, Object params) {
    return descriptor("jsonrpc", "2.0", "id", id, "method", method, "params", params);
  }

  @SuppressWarnings("unchecked")
  private static Map<String, Object> map(Object value) {
    return (Map<String, Object>) value;
  }

  private static String firstText(Map<String, Object> response) {
    assertNull(response.get("error"), String.valueOf(response));
    return (String) map(((List<Object>) map(response.get("result")).get("content")).get(0)).get("text");
  }

  @Test
  void mcpAsyncToolHandlerIsAwaited() throws Exception {
    try (IshClient ish = new IshClient()) {
      McpServer server = new McpServer(ish);
      server.addToolAsync(descriptor("name", "later"), args -> CompletableFuture.supplyAsync(() -> {
        try {
          Thread.sleep(30);
        } catch (InterruptedException e) {
          throw new IllegalStateException(e);
        }
        return "async-result";
      }));
      assertEquals("async-result", firstText(server.handleRequestAsync(rpc(1, "tools/call", descriptor("name", "later", "arguments", descriptor()))).get()));
      // A blocking call refuses the pending stage with Rust's async_handler_in_sync_call.
      String refused = IshJson.text(server.handleRequest(rpc(2, "tools/call", descriptor("name", "later", "arguments", descriptor()))));
      assertTrue(refused.contains("use the asynchronous form of the call"), refused);
    }
  }

  @Test
  void mcpAsyncFailureIsTheHandlersFailureWithTheCauseUnwrapped() throws Exception {
    try (IshClient ish = new IshClient()) {
      McpServer server = new McpServer(ish);
      server.addToolAsync(descriptor("name", "boom"), args -> CompletableFuture.failedFuture(new IllegalStateException("async handler exploded")));
      String text = IshJson.text(server.handleRequest(rpc(1, "tools/call", descriptor("name", "boom", "arguments", descriptor()))));
      assertTrue(text.contains("async handler exploded"), text);
      assertFalse(text.contains("ExecutionException"), text);
    }
  }

  @Test
  void mcpAsyncResourceAndFixedSettersWork() throws Exception {
    try (IshClient ish = new IshClient()) {
      McpServer server = new McpServer(ish);
      server.addResourceAsync(descriptor("uri", "mem://a", "name", "a"),
          args -> CompletableFuture.completedFuture("resource-body"));
      String text = IshJson.text(server.handleRequest(rpc(1, "resources/read", descriptor("uri", "mem://a"))));
      assertTrue(text.contains("resource-body"), text);
      assertThrows(InvalidArgumentException.class, () -> HostHandler.async(null));
    }
  }

  @Test
  void a2aAsyncEndpointRuns() throws Exception {
    try (IshClient ish = new IshClient(); A2ARouter router = new A2ARouter(ish)) {
      AtomicBoolean ran = new AtomicBoolean();
      router.registerEndpointAsync("worker", message -> {
        ran.set(true);
        return CompletableFuture.completedFuture(descriptor("accepted", true));
      });
      var created = router.createMessage("a", "worker", "ping", null, null);
      router.send(created);
      assertTrue(ran.get());
    }
  }

  @Test
  void acpAsyncRunnerIsAwaited() throws Exception {
    try (IshClient ish = new IshClient();
        ACPServer acp = acpServerAsync(ish, (prompt, session) -> CompletableFuture.completedFuture("async:" + prompt))) {
      Map<String, Object> created = acp.handleRPC("{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"session/create\"}");
      String sessionId = (String) map(created.get("result")).get("sessionId");
      Map<String, Object> reply = acp.handleRPC(IshJson.text(rpc(5, "session/prompt", descriptor("sessionId", sessionId, "prompt", "go"))));
      assertTrue(IshJson.text(reply).contains("async:go"), String.valueOf(reply));
    }
  }

  @Test
  void workflowAsyncStepHandlerIsAwaited() throws Exception {
    try (IshClient ish = new IshClient()) {
      StepHandler handler = StepHandler.async((name, input) -> CompletableFuture.completedFuture(descriptor("ran", name)));
      assertEquals("ran", handler.handle("x", null) instanceof Map<?, ?> m ? m.keySet().iterator().next() : null);
      StepHandler failing = StepHandler.async((name, input) -> CompletableFuture.failedFuture(new IllegalArgumentException("step failed")));
      Exception error = assertThrows(IllegalArgumentException.class, () -> failing.handle("x", null));
      assertEquals("step failed", error.getMessage());
    }
  }

  // ---- the per-request handler timeout ----

  @Test
  void handlerTimeoutBoundsASlowRunAndRustAnswers() throws Exception {
    try (IshClient ish = new IshClient()) {
      AtomicBoolean release = new AtomicBoolean();
      HttpAgentAdapter adapter = new HttpAgentAdapter((prompt, cancellation) -> {
        if (prompt.equals("slow")) {
          for (int i = 0; i < 300 && !release.get(); i++) {
            try {
              Thread.sleep(10);
            } catch (InterruptedException e) {
              throw new IllegalStateException("handler interrupted by the timeout", e);
            }
          }
        }
        return IshJson.MAPPER.createObjectNode().put("content", "done:" + prompt);
      }, null, null, null, null, null, null, null, null, null, null, null);
      AgentHttpServer server = new AgentHttpServer(ish, adapter, HttpServerOptions.builder().port(0L).handlerTimeoutMs(300L).build());
      try {
        URI base = URI.create("http://127.0.0.1:" + server.start().port());
        HttpClient http = HttpClient.newHttpClient();
        var fast = http.send(HttpRequest.newBuilder(base.resolve("/run")).POST(HttpRequest.BodyPublishers.ofString("{\"prompt\":\"quick\"}")).build(),
            HttpResponse.BodyHandlers.ofString());
        assertEquals(200, fast.statusCode());
        long start = System.nanoTime();
        var slow = http.send(HttpRequest.newBuilder(base.resolve("/run")).POST(HttpRequest.BodyPublishers.ofString("{\"prompt\":\"slow\"}")).build(),
            HttpResponse.BodyHandlers.ofString());
        release.set(true);
        assertTrue(Duration.ofNanos(System.nanoTime() - start).toMillis() < 2_500, "the slow request was bounded by the handler timeout");
        assertEquals(504, slow.statusCode(), slow.body());
        assertEquals("{\"error\":\"Request handler timed out\"}", slow.body());
        var again = http.send(HttpRequest.newBuilder(base.resolve("/run")).POST(HttpRequest.BodyPublishers.ofString("{\"prompt\":\"again\"}")).build(),
            HttpResponse.BodyHandlers.ofString());
        assertEquals(200, again.statusCode(), "the server keeps serving after a timeout");
      } finally {
        server.stop();
      }
    }
  }

  @Test
  void handlerTimeoutIsValidatedByRustWhenTheServerOpens() throws Exception {
    try (IshClient ish = new IshClient()) {
      HttpAgentAdapter adapter = new HttpAgentAdapter((prompt, cancellation) -> IshJson.MAPPER.createObjectNode(), null, null, null, null, null, null, null, null, null, null, null);
      IshException refused = assertThrows(IshException.class,
          () -> new AgentHttpServer(ish, adapter, HttpServerOptions.builder().handlerTimeoutMs(-1L).build()));
      assertTrue(refused.getMessage().contains("handler_timeout"), refused.getMessage());
      new AgentHttpServer(ish, adapter, HttpServerOptions.builder().handlerTimeoutMs(0L).build()).stop();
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
