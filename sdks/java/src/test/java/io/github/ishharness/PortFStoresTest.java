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
import java.util.concurrent.atomic.AtomicReference;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

/** Ported from OpsCoverageStoresTest: store-like handles whose answers Rust owns. */
class PortFStoresTest {
  private static final ObjectMapper JSON = new ObjectMapper();

  /** Builds a request object from alternating key/value pairs. */
  private static ObjectNode req(Object... kv) {
    ObjectNode node = JSON.createObjectNode();
    for (int i = 0; i < kv.length; i += 2) node.set((String) kv[i], JSON.valueToTree(kv[i + 1]));
    return node;
  }

  private static void close(IshClient ish, String handle) {
    ish.ops().handleClose(HandleCloseRequest.builder().handle(handle).build());
  }

  @Test
  void a2aRouterClearAndUnregisterEndpoint() {
    try (IshClient ish = IshClient.load()) {
      String h = ish.invoke("a2a.create", req()).path("handle").asText();
      ish.invoke("a2a.endpoint.register", req("handle", h, "name", "worker"));
      JsonNode message = ish.invoke("a2a.message.create",
          req("handle", h, "sender", "planner", "recipient", "worker", "action", "ping", "payload", Map.of("n", 1)))
          .path("message");
      assertEquals("ping", message.path("action").asText());
      JsonNode route = ish.invoke("a2a.message.route", req("handle", h, "message", message));
      assertEquals("dispatched", route.path("status").asText());
      assertEquals(1, ish.invoke("a2a.history", req("handle", h)).path("messages").size());
      assertTrue(ish.invoke("a2a.endpoint.unregister", req("handle", h, "name", "worker")).path("removed").asBoolean());
      assertFalse(ish.invoke("a2a.endpoint.unregister", req("handle", h, "name", "worker")).path("removed").asBoolean());
      ish.invoke("a2a.clear", req("handle", h));
      assertTrue(ish.invoke("a2a.history", req("handle", h)).path("messages").isEmpty());
      close(ish, h);
    }
  }

  @Test
  void contextListAndClear() {
    try (IshClient ish = IshClient.load(); ContextStore context = new ContextStore(ish.ops())) {
      context.set(ContextSetRequest.builder().key("alpha").value("one").build());
      context.set(ContextSetRequest.builder().key("beta").value("two").build());
      assertEquals(2, context.list().size());
      ish.invoke("context.clear", req("handle", context.handle()));
      assertTrue(context.list().isEmpty());
    }
  }

  @Test
  void blobDeleteRemovesStoredReference(@TempDir Path dir) {
    try (IshClient ish = IshClient.load()) {
      String h = ish.invoke("data.blob.create", req("directory", dir.toString())).path("handle").asText();
      String ref = ish.invoke("data.blob.store",
          req("handle", h, "text", "payload", "mime_type", "text/plain", "filename", "a.txt")).path("reference").asText();
      assertFalse(ref.isBlank());
      assertTrue(ish.invoke("data.blob.contains", req("handle", h, "reference", ref)).path("contains").asBoolean());
      assertTrue(ish.invoke("data.blob.delete", req("handle", h, "reference", ref)).path("deleted").asBoolean());
      assertFalse(ish.invoke("data.blob.contains", req("handle", h, "reference", ref)).path("contains").asBoolean());
      assertFalse(ish.invoke("data.blob.delete", req("handle", h, "reference", ref)).path("deleted").asBoolean());
      close(ish, h);
    }
  }

  @Test
  void eventBusToolActionHistoryAndDiagnostics() {
    try (IshClient ish = IshClient.load()) {
      String h = ish.invoke("events.create", req()).path("handle").asText();
      String text = ish.invoke("events.tool_action", req("handle", h, "name", "publish_event",
          "arguments", Map.of("topic", "alerts.warning", "message", "High temp"), "agent_name", "agent_a"))
          .path("text").asText();
      assertFalse(text.isBlank());
      assertFalse(ish.invoke("events.history", req("handle", h)).path("events").isEmpty());
      ish.invoke("events.clear_history", req("handle", h));
      assertTrue(ish.invoke("events.history", req("handle", h)).path("events").isEmpty());
      assertTrue(ish.invoke("events.failures", req("handle", h)).path("failures").isEmpty());
      ish.invoke("events.clear_failures", req("handle", h));
      assertTrue(ish.invoke("events.failures", req("handle", h)).path("failures").isEmpty());
      close(ish, h);
    }
  }

  @Test
  void cycleDetectorRecordsEventsAndHistory() {
    try (IshClient ish = IshClient.load()) {
      String h = ish.invoke("cycle_detector.create", req("max_repeated_calls", 2, "window_size", 10)).path("handle").asText();
      JsonNode first = ish.invoke("cycle_detector.record_event",
          req("handle", h, "tool_name", "search", "payload_json", "{\"q\":\"x\"}"));
      assertFalse(first.path("cycle_detected").asBoolean());
      ish.invoke("cycle_detector.record_event", req("handle", h, "tool_name", "search", "payload_json", "{\"q\":\"x\"}"));
      ish.invoke("cycle_detector.record_event", req("handle", h, "tool_name", "search", "payload_json", "{\"q\":\"x\"}"));
      assertFalse(ish.invoke("cycle_detector.history", req("handle", h)).path("cycles").isEmpty());
      close(ish, h);
    }
  }

  @Test
  void skillCatalogListsRegisteredSkills() {
    try (IshClient ish = IshClient.load(); SkillCatalog skills = new SkillCatalog(ish.ops())) {
      skills.register(SkillsRegisterRequest.builder().name("greeter").description("Says hello")
          .content("Say hello politely.").build());
      List<List<String>> listed = skills.list();
      assertEquals(1, listed.size());
      assertEquals("greeter", listed.get(0).get(0));
      assertEquals("Says hello", listed.get(0).get(1));
    }
  }

  @Test
  void permissionsCheckToolCallIsRustDecision() {
    try (IshClient ish = IshClient.load()) {
      String h = ish.invoke("permissions.create", req("default_mode", "deny", "rules",
          List.of(Map.of("paths", List.of("/tmp/*"), "operations", List.of("read"), "mode", "allow")))).path("handle").asText();
      JsonNode allowed = ish.invoke("permissions.check_tool_call",
          req("handle", h, "tool_name", "read_file", "input_payload", Map.of("path", "/tmp/x")));
      JsonNode denied = ish.invoke("permissions.check_tool_call",
          req("handle", h, "tool_name", "read_file", "input_payload", Map.of("path", "/etc/passwd")));
      assertTrue(allowed.toString().contains("allow"), allowed.toString());
      assertNotEquals(allowed.toString(), denied.toString());
      close(ish, h);
    }
  }

  @Test
  void securitySanitizeAndUnmask() {
    try (IshClient ish = IshClient.load()) {
      String sanitized = ish.invoke("security.sanitize",
          req("payload", "token=abc123def456ghi789", "mask_secrets", true, "mask_pii", false)).path("sanitized").asText();
      assertFalse(sanitized.isBlank());
      assertEquals("plain text", ish.invoke("security.sanitize", req("payload", "plain text")).path("sanitized").asText());
      String h = ish.invoke("security.masker.create", req("known_secrets", List.of("hunter2-secret"))).path("handle").asText();
      String masked = ish.invoke("security.masker.mask", req("handle", h, "text", "use hunter2-secret now")).path("text").asText();
      assertFalse(masked.contains("hunter2-secret"), masked);
      assertEquals("use hunter2-secret now",
          ish.invoke("security.masker.unmask", req("handle", h, "text", masked)).path("text").asText());
      close(ish, h);
    }
  }

  @Test
  void remoteAgentRunPostsPromptToConfiguredEndpoint() throws Exception {
    AtomicReference<String> path = new AtomicReference<>();
    AtomicReference<String> body = new AtomicReference<>();
    HttpServer server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext("/", exchange -> {
      path.set(exchange.getRequestURI().getPath());
      body.set(new String(exchange.getRequestBody().readAllBytes(), StandardCharsets.UTF_8));
      byte[] reply = "{\"content\":\"done\"}".getBytes(StandardCharsets.UTF_8);
      exchange.sendResponseHeaders(200, reply.length);
      exchange.getResponseBody().write(reply);
      exchange.close();
    });
    server.start();
    try (IshClient ish = IshClient.load()) {
      JsonNode result = ish.invoke("remote_agent.run", req(
          "url", "http://127.0.0.1:" + server.getAddress().getPort() + "/agent///", "prompt", "run it")).path("result");
      assertEquals("done", result.path("content").asText());
      assertEquals("/agent/run", path.get());
      assertTrue(body.get().contains("run it"), body.get());
    } finally {
      server.stop(0);
    }
  }
}
