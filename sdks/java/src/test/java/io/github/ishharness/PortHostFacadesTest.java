package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import java.io.StringReader;
import java.io.StringWriter;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.atomic.AtomicInteger;
import org.junit.jupiter.api.Test;

/** Ported from IshClientTest (McpServer, A2ARouter, ACPServer), OpsCoverageStoresTest.a2aRouterClearAndUnregisterEndpoint and
 * OpsMutationValuesTest.a2aAppendMessageReportsAppended: the generated McpServer / A2ARouter / ACPServer host classes. Rust plans,
 * dispatches and encodes; the tests register handlers and assert what Rust returns. */
class PortHostFacadesTest {
  private static final String SCHEMA = "{\"type\":\"object\",\"properties\":{\"value\":{\"type\":\"integer\"}},\"required\":[\"value\"]}";

  @SuppressWarnings("unchecked")
  private static Map<String, Object> map(Object value) {
    return (Map<String, Object>) value;
  }

  @SuppressWarnings("unchecked")
  private static List<Object> list(Object value) {
    return (List<Object>) value;
  }

  private static Map<String, Object> descriptor(Object... kv) {
    Map<String, Object> out = new LinkedHashMap<>();
    for (int i = 0; i < kv.length; i += 2) out.put((String) kv[i], kv[i + 1]);
    return out;
  }

  private static Map<String, Object> rpc(int id, String method, Object params) {
    return descriptor("jsonrpc", "2.0", "id", id, "method", method, "params", params);
  }

  private static Map<String, Object> result(Map<String, Object> response) {
    assertNotNull(response);
    assertNull(response.get("error"), String.valueOf(response));
    return map(response.get("result"));
  }

  private static Map<String, Object> text(String value) {
    return descriptor("contents", List.of(descriptor("uri", "x://r", "text", value)));
  }

  private static Map<String, Object> schema() throws Exception {
    return map(IshJson.MAPPER.readValue(SCHEMA, Map.class));
  }

  /** The server of IshClientTest's mcpServer: one tool, resource, template and prompt, instructions and a completion handler. */
  private static McpServer fullServer(Ops ops) throws Exception {
    McpServer server = new McpServer(ops, "example", "2.0.0").setInstructions("Use the catalog tool.");
    server.addTool(descriptor("name", "increment", "inputSchema", schema(), "outputSchema",
        descriptor("type", "object", "properties", descriptor("result", descriptor("type", "integer")), "required", List.of("result"))),
        args -> descriptor("result", ((Number) args.get("value")).intValue() + 1));
    server.addResource(descriptor("uri", "file:///guide", "name", "guide", "mimeType", "text/plain"),
        args -> descriptor("contents", List.of(descriptor("uri", args.get("uri"), "text", "Use Rust dispatch."))));
    server.addTemplate(descriptor("uriTemplate", "file:///docs/{path}", "name", "document", "mimeType", "text/plain"), args -> {
      String path = (String) args.get("path");
      return descriptor("contents", List.of(descriptor("uri", "file:///docs/" + path, "text", "Document " + path)));
    });
    server.addPrompt(descriptor("name", "review", "description", "Review a topic",
        "arguments", List.of(descriptor("name", "topic", "required", true))),
        args -> descriptor("messages", List.of(descriptor("role", "user", "content",
            descriptor("type", "text", "text", "Review " + args.get("topic"))))));
    server.setCompletion(args -> descriptor("completion", descriptor("values",
        List.of("review".equals(map(args.get("reference")).get("name")) && "par".equals(map(args.get("argument")).get("value")) ? "catalog" : "unexpected"))));
    return server;
  }

  @Test
  void mcpServerServesToolResourceTemplatePromptAndCompletionThroughRust() throws Exception {
    try (IshClient ish = IshClient.load()) {
      McpServer server = fullServer(ish.ops());
      Map<String, Object> init = result(server.handleRequest(rpc(1, "initialize", descriptor())));
      assertEquals("example", map(init.get("serverInfo")).get("name"));
      assertEquals("2.0.0", map(init.get("serverInfo")).get("version"));
      assertEquals("Use the catalog tool.", init.get("instructions"));

      Map<String, Object> called = result(server.handleRequest(rpc(21, "tools/call", descriptor("name", "increment", "arguments", descriptor("value", 4)))));
      assertEquals(5, ((Number) map(called.get("structuredContent")).get("result")).intValue());
      assertEquals(List.of("increment"), list(result(server.handleRequest(rpc(2, "tools/list", null))).get("tools")).stream()
          .map(tool -> map(tool).get("name")).toList());

      Map<String, Object> resource = result(server.handleRequest(rpc(22, "resources/read", descriptor("uri", "file:///guide"))));
      assertEquals("Use Rust dispatch.", map(list(resource.get("contents")).get(0)).get("text"));
      Map<String, Object> template = result(server.handleRequest(rpc(24, "resources/read", descriptor("uri", "file:///docs/start"))));
      assertEquals("Document start", map(list(template.get("contents")).get(0)).get("text"));

      Map<String, Object> prompt = result(server.handleRequest(rpc(23, "prompts/get", descriptor("name", "review", "arguments", descriptor("topic", "parity")))));
      assertEquals("Review a topic", prompt.get("description"));
      assertEquals("Review parity", map(map(list(prompt.get("messages")).get(0)).get("content")).get("text"));

      Map<String, Object> completion = result(server.handleRequest(rpc(25, "completion/complete", descriptor(
          "ref", descriptor("type", "ref/prompt", "name", "review"), "argument", descriptor("name", "topic", "value", "par")))));
      assertEquals(List.of("catalog"), map(completion.get("completion")).get("values"));
      Map<String, Object> async = result(server.handleRequestAsync(rpc(26, "completion/complete", descriptor(
          "ref", descriptor("type", "ref/prompt", "name", "review"), "argument", descriptor("name", "topic", "value", "par")))).join());
      assertEquals(List.of("catalog"), map(async.get("completion")).get("values"));
    }
  }

  @Test
  void mcpServerHandlersReceiveRustsInputObjects() throws Exception {
    try (IshClient ish = IshClient.load()) {
      List<Object> seen = new ArrayList<>();
      McpServer server = new McpServer(ish.ops());
      server.addTool(descriptor("name", "echo"), args -> {
        seen.add(args);
        return "echoed";
      });
      server.addTool(descriptor("name", "bare"), args -> {
        seen.add(args);
        return "bare";
      });
      server.addResource(descriptor("uri", "file://raw", "name", "raw", "mimeType", "image/png"), args -> {
        seen.add(args.get("uri"));
        return new byte[] {1, 2, 3};
      });
      server.addTemplateAsync(descriptor("uriTemplate", "file://t/{id}", "name", "t"), args -> {
        seen.add(args);
        return java.util.concurrent.CompletableFuture.completedFuture(new byte[] {4});
      });
      server.addPrompt(descriptor("name", "p", "arguments", List.of(descriptor("name", "a"))), args -> {
        seen.add(args);
        return descriptor("messages", List.of());
      });
      server.setCompletionAsync(args -> {
        seen.add(List.of(map(args.get("reference")).get("type"), map(args.get("argument")).get("name"), map(map(args.get("context")).get("arguments")).get("b")));
        return java.util.concurrent.CompletableFuture.completedFuture(descriptor("completion", descriptor("values", List.of())));
      });
      Map<String, Object> called = result(server.handleRequest(rpc(7, "tools/call", descriptor("name", "echo", "arguments", descriptor("k", "v")))));
      assertEquals("echoed", map(list(called.get("content")).get(0)).get("text"));
      result(server.handleRequest(rpc(8, "tools/call", descriptor("name", "bare"))));
      Map<String, Object> blob = map(list(result(server.handleRequest(rpc(9, "resources/read", descriptor("uri", "file://raw")))).get("contents")).get(0));
      assertEquals("AQID", blob.get("blob"));
      assertEquals("image/png", blob.get("mimeType"));
      Map<String, Object> templated = map(list(result(server.handleRequest(rpc(10, "resources/read", descriptor("uri", "file://t/42")))).get("contents")).get(0));
      assertEquals("BA==", templated.get("blob"));
      result(server.handleRequest(rpc(11, "prompts/get", descriptor("name", "p", "arguments", descriptor("a", "b")))));
      result(server.handleRequest(rpc(12, "completion/complete", descriptor("ref", descriptor("type", "ref/prompt", "name", "p"),
          "argument", descriptor("name", "a", "value", "x"), "context", descriptor("arguments", descriptor("b", "c"))))));
      assertEquals(List.of(descriptor("k", "v"), descriptor(), "file://raw", descriptor("id", "42"), descriptor("a", "b"),
          List.of("ref/prompt", "a", "c")), seen);
    }
  }

  @Test
  void mcpServerEncodesBinaryResourceAsBlob() throws Exception {
    try (IshClient ish = IshClient.load()) {
      McpServer server = new McpServer(ish.ops(), "binary-test", "1.0.0");
      server.addResource(descriptor("uri", "file://binary", "name", "binary", "mimeType", "application/octet-stream"),
          args -> McpServer.binaryContent(new byte[] {0, 127, (byte) 255, 10}, "application/octet-stream"));
      Map<String, Object> content = map(list(result(server.handleRequest(rpc(26, "resources/read", descriptor("uri", "file://binary")))).get("contents")).get(0));
      assertEquals("AH//Cg==", content.get("blob"));
      assertEquals("application/octet-stream", content.get("mimeType"));
      assertNull(content.get("text"));
      assertEquals(descriptor("base64", "AH//Cg=="), McpServer.binaryContent(new byte[] {0, 127, (byte) 255, 10}, null));
      assertEquals(descriptor("base64", "", "mime_type", "text/plain"), McpServer.binaryContent(new byte[0], "text/plain"));
    }
  }

  @Test
  void mcpServerReportsInvalidResourceContentsAsReadFailure() throws Exception {
    try (IshClient ish = IshClient.load()) {
      McpServer server = new McpServer(ish.ops());
      server.addResource(descriptor("uri", "file://bad", "name", "bad"), args -> descriptor("base64", "***not base64***"));
      server.addResource(descriptor("uri", "file://boom", "name", "boom"), args -> {
        throw new IllegalStateException("disk gone");
      });
      for (String uri : List.of("file://bad", "file://boom")) {
        Map<String, Object> response = server.handleRequest(rpc(3, "resources/read", descriptor("uri", uri)));
        assertEquals(-32603, ((Number) map(response.get("error")).get("code")).intValue(), uri);
        assertTrue(String.valueOf(map(response.get("error")).get("message")).startsWith("Resource read failed"), String.valueOf(response));
        assertNull(response.get("result"));
      }
    }
  }

  @Test
  void mcpServerKeepsRustsFirstDescriptorAndTheFirstHandlerForDuplicateNames() throws Exception {
    try (IshClient ish = IshClient.load()) {
      McpServer server = new McpServer(ish.ops());
      server.addTool(descriptor("name", "same", "description", "first"), args -> "from-first");
      server.addTool(descriptor("name", "same", "description", "second"), args -> "from-second");
      server.addResource(descriptor("uri", "file://same", "name", "one"), args -> text("first-resource"));
      server.addResource(descriptor("uri", "file://same", "name", "two"), args -> text("second-resource"));
      List<Object> tools = list(result(server.handleRequest(rpc(1, "tools/list", null))).get("tools"));
      assertEquals(1, tools.size());
      assertEquals("first", map(tools.get(0)).get("description"));
      Map<String, Object> called = result(server.handleRequest(rpc(2, "tools/call", descriptor("name", "same", "arguments", descriptor()))));
      assertEquals("from-first", map(list(called.get("content")).get(0)).get("text"));
      Map<String, Object> read = result(server.handleRequest(rpc(3, "resources/read", descriptor("uri", "file://same"))));
      assertEquals("first-resource", map(list(read.get("contents")).get(0)).get("text"));
    }
  }

  @Test
  void mcpServerToolFailureIsAToolErrorResultAndMissingHandlersAreRustErrors() throws Exception {
    try (IshClient ish = IshClient.load()) {
      McpServer server = new McpServer(ish.ops());
      server.addTool(descriptor("name", "fail"), args -> {
        throw new IllegalStateException("fixture failed");
      });
      Map<String, Object> failed = result(server.handleRequest(rpc(1, "tools/call", descriptor("name", "fail", "arguments", descriptor()))));
      assertEquals(Boolean.TRUE, failed.get("isError"));
      assertTrue(String.valueOf(map(list(failed.get("content")).get(0)).get("text")).contains("fixture failed"));
      server.addPrompt(descriptor("name", "p", "arguments", List.of(descriptor("name", "a"))), args -> descriptor("messages", List.of()));
      // no completion handler registered: Rust reports the missing callback as -32603; the call itself does not fail
      Map<String, Object> noCompletion = server.handleRequest(rpc(2, "completion/complete", descriptor(
          "ref", descriptor("type", "ref/prompt", "name", "p"), "argument", descriptor("name", "a", "value", "v"))));
      assertEquals(-32603, ((Number) map(noCompletion.get("error")).get("code")).intValue());
      assertTrue(String.valueOf(map(noCompletion.get("error")).get("message")).equals("Completion provider failed"), String.valueOf(noCompletion));
      server.setCompletion(args -> descriptor("completion", descriptor("values", List.of("x"))));
      assertEquals(List.of("x"), map(result(server.handleRequest(rpc(5, "completion/complete", descriptor(
          "ref", descriptor("type", "ref/prompt", "name", "p"), "argument", descriptor("name", "a", "value", "v"))))).get("completion")).get("values"));
      // a descriptor Rust lists but the table of this call does not serve
      McpServerHandleRequest request = McpServerHandleRequest.builder().tools(List.of(descriptor("name", "ghost")))
          .request(rpc(4, "tools/call", descriptor("name", "ghost", "arguments", descriptor()))).build();
      Map<String, Object> unserved = map(result(ish.ops().mcpServerHandle(request, Map.of()).response()));
      assertEquals(Boolean.TRUE, unserved.get("isError"));
      assertTrue(String.valueOf(map(list(unserved.get("content")).get(0)).get("text")).contains("host callback is not registered"));
    }
  }

  @Test
  void mcpServerRejectsDescriptorsWithoutAKeyOrHandler() {
    try (IshClient ish = IshClient.load()) {
      McpServer server = new McpServer(ish.ops());
      assertTrue(assertThrows(IshException.class, () -> server.addTool(descriptor("description", "no name"), args -> null)).getMessage()
          .contains("tool needs a string name and a handler"));
      assertTrue(assertThrows(IshException.class, () -> server.addTool(descriptor("name", 5), args -> null)).getMessage().contains("tool needs"));
      assertTrue(assertThrows(IshException.class, () -> server.addTool(descriptor("name", "t"), null)).getMessage().contains("tool needs"));
      assertTrue(assertThrows(IshException.class, () -> server.addResource(descriptor("name", "r"), args -> null)).getMessage()
          .contains("resource needs a string uri and a handler"));
      assertTrue(assertThrows(IshException.class, () -> server.addTemplate(descriptor("uri", "x"), args -> null)).getMessage()
          .contains("template needs a string uriTemplate and a handler"));
      assertTrue(assertThrows(IshException.class, () -> server.addPrompt(descriptor("uri", "x"), args -> null)).getMessage()
          .contains("prompt needs a string name and a handler"));
      assertEquals(0, list(result(server.handleRequest(rpc(1, "tools/list", null))).get("tools")).size());
    }
  }

  @Test
  void mcpServerNotificationsHaveNoResponseAndMalformedLinesAreParseErrors() throws Exception {
    try (IshClient ish = IshClient.load()) {
      McpServer server = fullServer(ish.ops());
      assertNull(server.handleRequest(descriptor("jsonrpc", "2.0", "method", "notifications/initialized")));
      assertNull(server.handleRequest("{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}"));
      Map<String, Object> parse = server.handleRequest("{not json");
      assertEquals(-32700, ((Number) map(parse.get("error")).get("code")).intValue());
      Map<String, Object> raw = server.handleRequest("{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"tools/list\"}");
      assertEquals(9, ((Number) raw.get("id")).intValue());
      assertEquals(1, list(map(raw.get("result")).get("tools")).size());
    }
  }

  @Test
  void mcpServerStdioLoopIsRustsAndWritesOneLinePerResponse() throws Exception {
    try (IshClient ish = IshClient.load()) {
      McpServer server = fullServer(ish.ops());
      String input = String.join("\n",
          "{\"jsonrpc\":\"2.0\",\"id\":26,\"method\":\"tools/list\"}",
          "{broken\r",
          "",
          "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}",
          "{\"jsonrpc\":\"2.0\",\"id\":27,\"method\":\"tools/call\",\"params\":{\"name\":\"increment\",\"arguments\":{\"value\":1}}}") + "\n";
      StringWriter out = new StringWriter();
      assertEquals(4L, server.serveStdio(new StringReader(input), out), "Rust skips the blank line and counts every message");
      String[] lines = out.toString().split("\n");
      assertEquals(3, lines.length, out.toString());
      Map<String, Object> first = map(IshJson.MAPPER.readValue(lines[0], Map.class));
      assertEquals("increment", map(list(map(first.get("result")).get("tools")).get(0)).get("name"));
      assertEquals(26, ((Number) first.get("id")).intValue());
      assertEquals(-32700, ((Number) map(map(IshJson.MAPPER.readValue(lines[1], Map.class)).get("error")).get("code")).intValue());
      Map<String, Object> third = map(IshJson.MAPPER.readValue(lines[2], Map.class));
      assertEquals(2, ((Number) map(map(third.get("result")).get("structuredContent")).get("result")).intValue());
      assertTrue(out.toString().endsWith("\n"));

      java.io.ByteArrayOutputStream bytes = new java.io.ByteArrayOutputStream();
      server.serveStdio(new java.io.ByteArrayInputStream("{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n".getBytes(java.nio.charset.StandardCharsets.UTF_8)), bytes);
      assertEquals("increment", map(list(map(map(IshJson.MAPPER.readValue(bytes.toByteArray(), Map.class)).get("result")).get("tools")).get(0)).get("name"));
    }
  }

  @Test
  void a2aRouterRoutesToEndpointHandlersAndRustOwnsHistory() throws Exception {
    try (IshClient ish = IshClient.load(); A2ARouter router = new A2ARouter(ish.ops())) {
      router.registerEndpoint("worker", args -> "received: " + map(args.get("payload")).get("task"));
      Map<String, Object> message = IshJson.MAPPER.convertValue(router.createMessage(A2aMessageCreateRequest.builder()
          .sender("client").recipient("worker").action("delegate").payload(Map.of("task", "review")).build()).message(), Map.class);
      A2aMessageSendResponse sent = router.send(message);
      assertEquals(A2aMessageSendResponseStatus.DISPATCHED, sent.status());
      assertEquals("received: review", sent.result());
      assertEquals("received: review", router.request("client", "worker", "delegate", Map.of("task", "review")).result());
      assertEquals("dispatched", router.route(A2aMessageRouteRequest.builder().message(message).build()).status().toString().toLowerCase());
      assertEquals(3, router.history().messages().size());

      // the handler is chosen by recipient; Rust refuses an unknown recipient and records nothing
      Map<String, Object> stray = IshJson.MAPPER.convertValue(router.createMessage(A2aMessageCreateRequest.builder()
          .sender("client").recipient("missing").action("delegate").payload(Map.of()).build()).message(), Map.class);
      A2aMessageSendResponse unknown = router.send(stray);
      assertEquals(A2aMessageSendResponseStatus.UNKNOWN_RECIPIENT, unknown.status());
      assertNull(unknown.result());
      assertEquals(3, router.history().messages().size());
      assertEquals("received: review", router.sendAsync(message).join().result());
      assertEquals(4, router.history().messages().size());
    }
  }

  @Test
  void a2aRouterClearAndUnregisterEndpoint() {
    try (IshClient ish = IshClient.load(); A2ARouter router = new A2ARouter(ish.ops())) {
      router.registerEndpoint("worker", args -> args);
      Map<String, Object> message = IshJson.MAPPER.convertValue(router.createMessage(A2aMessageCreateRequest.builder()
          .sender("planner").recipient("worker").action("ping").payload(Map.of("n", 1)).build()).message(), Map.class);
      assertEquals("ping", map(router.send(message).result()).get("action"));
      assertEquals(1, router.history().messages().size());
      assertTrue(router.unregisterEndpoint("worker"));
      assertFalse(router.unregisterEndpoint("worker"));
      assertEquals(A2aMessageSendResponseStatus.UNKNOWN_RECIPIENT, router.send(message).status());
      router.clear();
      assertTrue(router.history().messages().isEmpty());
    }
  }

  @Test
  void a2aAppendMessageReportsAppended() {
    try (IshClient ish = IshClient.load(); A2ARouter router = new A2ARouter(ish.ops())) {
      var message = router.createMessage(A2aMessageCreateRequest.builder().sender("planner").recipient("worker").action("ping")
          .payload(Map.of("n", 1)).correlationId("corr-1").build()).message();
      assertTrue(router.appendMessage(A2aMessageAppendRequest.builder().message(IshJson.MAPPER.convertValue(message, Map.class)).build()).appended());
      List<Object> history = router.history().messages();
      assertEquals(1, history.size());
      assertEquals("corr-1", map(history.get(0)).get("correlation_id"));
      assertEquals(1, router.history(A2aHistoryRequest.builder().correlationId("corr-1").build()).messages().size());
      assertEquals(0, router.history(A2aHistoryRequest.builder().correlationId("other").build()).messages().size());
    }
  }

  @Test
  void a2aRouterReportsHistoryFullAndHandlerFailures() {
    try (IshClient ish = IshClient.load(); A2ARouter full = new A2ARouter(ish.ops(), A2aCreateRequest.builder().maxMessages(0L).build());
        A2ARouter router = new A2ARouter(ish.ops())) {
      AtomicInteger calls = new AtomicInteger();
      full.registerEndpoint("worker", args -> calls.incrementAndGet());
      Map<String, Object> created = IshJson.MAPPER.convertValue(full.createMessage(A2aMessageCreateRequest.builder().sender("a").recipient("worker")
          .action("ping").payload(Map.of()).build()).message(), Map.class);
      assertEquals(A2aMessageSendResponseStatus.HISTORY_FULL, full.send(created).status());
      assertEquals(0, calls.get(), "Rust refused the message, so the host handler is not called");

      IllegalStateException exploded = new IllegalStateException("endpoint exploded");
      router.registerEndpoint("worker", args -> {
        throw exploded;
      });
      Map<String, Object> routed = IshJson.MAPPER.convertValue(router.createMessage(A2aMessageCreateRequest.builder().sender("a").recipient("worker")
          .action("ping").payload(Map.of()).build()).message(), Map.class);
      IshException failed = assertThrows(IshException.class, () -> router.send(routed));
      assertTrue(failed.getMessage().contains("endpoint exploded"));
      assertSame(exploded, failed.getCause(), "the endpoint's exception is the cause");
      assertTrue(assertThrows(IshException.class, () -> router.registerEndpoint("x", null)).getMessage().contains("endpoint handler is required"));

      // an endpoint Rust knows but the host table does not serve fails the call, never a silent success
      router.handle().endpointRegister(A2aEndpointRegisterRequest.builder().name("orphan").build());
      Map<String, Object> orphan = new LinkedHashMap<>(routed);
      orphan.put("recipient", "orphan");
      assertTrue(assertThrows(IshException.class, () -> router.send(orphan)).getMessage().contains("no callback registered for A2A endpoint 'orphan'"));
    }
  }

  @Test
  void acpServerRunsTheAgentTurnRustAsksFor() {
    try (IshClient ish = IshClient.load()) {
      List<String> turns = new ArrayList<>();
      try (ACPServer acp = new ACPServer(ish.ops(), (prompt, session) -> {
        turns.add(prompt + "|" + session);
        return "handled: " + prompt;
      })) {
        Map<String, Object> init = map(acp.handleRPC("{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}").get("result"));
        assertEquals(Boolean.TRUE, map(init.get("capabilities")).get("sessions"));
        assertTrue(turns.isEmpty(), "initialize needs no agent turn");
        String sessionId = (String) map(acp.handleRPC("{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session/create\"}").get("result")).get("sessionId");
        Map<String, Object> response = acp.handleRPC("{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"session/prompt\",\"params\":{\"sessionId\":\""
            + sessionId + "\",\"prompt\":\"check build\"}}");
        assertEquals("handled: check build", map(response.get("result")).get("response"));
        assertEquals(3, ((Number) response.get("id")).intValue());
        assertEquals(List.of("check build|" + sessionId), turns);
        assertEquals("ready", acp.sessionStatus(sessionId));
        assertNull(acp.sessionStatus("no-such-session"));
        assertEquals("handled: again", map(acp.handleRPCAsync("{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"session/prompt\",\"params\":{\"sessionId\":\""
            + sessionId + "\",\"prompt\":\"again\"}}").join().get("result")).get("response"));
        Map<String, Object> malformed = acp.handleRPC("{nope");
        assertNotNull(malformed.get("error"));
      }
    }
  }

  @Test
  void acpServerAnswersARunnerFailureWithAJsonRpcError() {
    try (IshClient ish = IshClient.load()) {
      try (ACPServer acp = new ACPServer(ish.ops(), (prompt, session) -> {
        throw new IllegalStateException("agent down");
      })) {
        String sessionId = (String) map(acp.handleRPC("{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session/create\"}").get("result")).get("sessionId");
        String prompt = "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"session/prompt\",\"params\":{\"sessionId\":\""
            + sessionId + "\",\"prompt\":\"x\"}}";
        // A runner failure is a JSON-RPC error answer, and the server keeps serving.
        Map<String, Object> failed = acp.handleRPC(prompt);
        Map<String, Object> error = map(failed.get("error"));
        assertEquals(-32603, ((Number) error.get("code")).intValue());
        assertTrue(((String) error.get("message")).contains("agent down"));
        assertNull(failed.get("result"));
        assertNotNull(acp.handleRPC(prompt).get("error"));
      }
      assertTrue(assertThrows(IshException.class, () -> new ACPServer(ish.ops(), null)).getMessage().contains("agent runner is required"));
    }
  }

  @Test
  void hostOperationsAlwaysSendTheRegisteredHandlerNames() {
    try (IshClient ish = IshClient.load()) {
      // an empty table is still sent as an empty registered_handlers list, so Rust does not call a host that serves nothing
      var handle = ish.ops().acpCreateHandle();
      Map<String, Object> response = map(ish.ops().acpServeRpc(AcpServeRpcRequest.builder().handle(handle.id())
          .request("{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session/create\"}").build(), Map.of()).response());
      assertNotNull(map(response.get("result")).get("sessionId"));
      String sessionId = (String) map(response.get("result")).get("sessionId");
      String prompt = "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"session/prompt\",\"params\":{\"sessionId\":\"" + sessionId + "\",\"prompt\":\"x\"}}";
      assertTrue(assertThrows(IshException.class, () -> ish.ops().acpServeRpc(
          AcpServeRpcRequest.builder().handle(handle.id()).request(prompt).build(), null)).getMessage()
          .contains("no callback registered for ACP handler 'agent_prompt'"));
      assertEquals("x!", map(map(handle.serveRpc(AcpServeRpcRequest.builder().request(prompt).build(),
          Map.of("agent_prompt", args -> args.get("prompt") + "!")).response()).get("result")).get("response"));
      handle.close();
    }
  }
}
