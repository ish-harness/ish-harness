package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Base64;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import org.junit.jupiter.api.Test;

/** Ported from IshClientTest.skillCatalogUsesRustSharedOperationsWhenNativeLibraryIsConfigured: web tools, sandbox, permissions,
 * data-plane policy, secret masker, security checks and the A2A/ACP routers. */
class PortESandboxSecurityTest {
  private static final ObjectMapper MAPPER = new ObjectMapper();

  private static JsonNode call(IshClient ish, String op, Object payload) {
    return ish.invoke(op, MAPPER.valueToTree(payload));
  }

  private static Map<String, Object> m(Object... kv) {
    Map<String, Object> map = new LinkedHashMap<>();
    for (int i = 0; i < kv.length; i += 2) map.put((String) kv[i], kv[i + 1]);
    return map;
  }

  private static List<String> names(JsonNode tools) {
    List<String> out = new ArrayList<>();
    tools.forEach(tool -> out.add(tool.path("name").asText()));
    return out;
  }

  @Test
  void webToolsAreDescribedByRustAndBlockNonHttpUrls() {
    try (var ish = new IshClient()) {
      JsonNode tools = call(ish, OpNames.WEB_TOOLS, Map.of()).path("tools");
      assertEquals(List.of("fetch_page"), names(tools));
      assertEquals("web.fetch_page", tools.get(0).path("operation").asText());
      assertTrue(call(ish, OpNames.WEB_FETCH_PAGE, m("url", "file:///tmp/blocked")).path("output").asText()
          .startsWith("Error fetching file:///tmp/blocked:"));
    }
  }

  @Test
  void sandboxFileToolsAndProcessExecutionRunInRust() throws Exception {
    Path directory = Files.createTempDirectory("ish-native-sandbox-");
    try (var ish = new IshClient()) {
      JsonNode created = call(ish, OpNames.SANDBOX_CREATE, m("root_dir", directory.toString()));
      String sandbox = created.path("handle").asText();
      try {
        List<String> expected = List.of("read_file", "write_file", "edit_file", "delete", "ls", "glob", "grep", "execute");
        JsonNode tools = call(ish, OpNames.SANDBOX_TOOLS, Map.of()).path("tools");
        assertEquals(expected, names(tools));

        call(ish, OpNames.SANDBOX_WRITE_FILE, m("handle", sandbox, "path", "notes.txt", "content", "initial value"));
        call(ish, OpNames.SANDBOX_EDIT_FILE, m("handle", sandbox, "path", "notes.txt", "target", "initial", "replacement", "updated"));
        assertTrue(call(ish, OpNames.SANDBOX_READ_FILE, m("handle", sandbox, "path", "notes.txt")).path("output").asText().contains("updated value"));
        assertTrue(call(ish, OpNames.SANDBOX_GREP, m("handle", sandbox, "query", "updated", "path", ".", "case_sensitive", true))
            .path("output").asText().contains("notes.txt"));

        JsonNode process = call(ish, OpNames.SANDBOX_PROCESS_EXECUTE, m("handle", sandbox, "command", "echo shared"));
        assertTrue(process.path("stdout").asText().contains("shared"));
        assertEquals(0, process.path("exit_code").asInt());
        assertFalse(process.path("timed_out").asBoolean());
        JsonNode processSandbox = call(ish, OpNames.SANDBOX_PROCESS_EXECUTE,
            m("handle", sandbox, "command", "echo process-sandbox-ready", "process_sandbox", true));
        assertTrue(processSandbox.path("stdout").asText().contains("process-sandbox-ready"));
        assertEquals(0, processSandbox.path("exit_code").asInt());

        String kernelBackend = created.path("kernel_isolation_backend").isTextual() ? created.path("kernel_isolation_backend").asText() : null;
        if (kernelBackend != null) {
          JsonNode kernel = call(ish, OpNames.SANDBOX_PROCESS_EXECUTE, m("handle", sandbox, "command", "echo kernel-ready",
              "timeout_ms", 3000, "kernel_isolation", true, "network", false));
          assertEquals(kernelBackend, kernel.path("isolation_backend").asText());
          assertTrue(kernel.path("stdout").asText().contains("kernel-ready"));
        } else {
          IshException refused = assertThrows(IshException.class, () -> call(ish, OpNames.SANDBOX_PROCESS_EXECUTE,
              m("handle", sandbox, "command", "echo must-not-run", "timeout_ms", 3000, "kernel_isolation", true)));
          assertTrue(refused.getMessage().contains("refusing to run unrestricted"), refused.getMessage());
        }

        JsonNode wasi = call(ish, OpNames.SANDBOX_WASM_EXECUTE, m("module_b64", "AGFzbQEAAAABBAFgAAADAgEABwoBBl9zdGFydAAACgQBAgAL",
            "args", List.of(), "env", Map.of(), "stdin_b64", Base64.getEncoder().encodeToString(new byte[0])));
        assertEquals(0, wasi.path("exit_code").asInt());
        assertEquals(0, Base64.getDecoder().decode(wasi.path("stdout_b64").asText()).length);
        assertTrue(call(ish, OpNames.SANDBOX_ASSESS, m("profile", Map.of(), "capabilities", Map.of())).has("accepted"));
      } finally {
        call(ish, OpNames.HANDLE_CLOSE, m("handle", sandbox));
        Files.deleteIfExists(directory.resolve("notes.txt"));
        Files.deleteIfExists(directory);
      }
    }
  }

  @Test
  void sandboxToolDescriptorsAcceptTheSandboxHandleAsBasePayload() throws Exception {
    Path directory = Files.createTempDirectory("ish-native-sandbox-tools-");
    try (var ish = new IshClient();
        var sandbox = new Sandbox(ish, SandboxCreateRequest.builder().rootDir(directory.toString()).build())) {
      JsonNode tools = call(ish, OpNames.SANDBOX_TOOLS, Map.of()).path("tools");
      var request = new IshClient.AgentRequest("mock", "Use sandbox tools", "write a file");
      for (JsonNode tool : tools) {
        var descriptor = (com.fasterxml.jackson.databind.node.ObjectNode) tool.deepCopy();
        var base = descriptor.has("base_payload") && descriptor.get("base_payload").isObject()
            ? (com.fasterxml.jackson.databind.node.ObjectNode) descriptor.get("base_payload") : descriptor.putObject("base_payload");
        base.put("handle", sandbox.handle());
        request.addTools(IshClient.Tool.fromDescriptors(IshJson.MAPPER.createArrayNode().add(descriptor)));
      }
      assertEquals(sandbox.handle(), request.toJson().path("tools").get(0).path("base_payload").path("handle").asText());
      assertEquals(8, request.toJson().path("tools").size());
    } finally {
      Files.deleteIfExists(directory);
    }
  }

  @Test
  void permissionsRulesAndDefaultModeAreEvaluatedByRust() {
    try (var ish = new IshClient()) {
      String permissions = call(ish, OpNames.PERMISSIONS_CREATE, m("rules",
          List.of(m("paths", List.of("/tmp/*"), "operations", List.of("read"), "mode", "allow")), "default_mode", "deny")).path("handle").asText();
      String defaults = call(ish, OpNames.PERMISSIONS_CREATE, Map.of()).path("handle").asText();
      try {
        assertTrue(call(ish, OpNames.PERMISSIONS_CHECK, m("handle", permissions, "operation", "read", "path", "/tmp/item")).path("allowed").asBoolean());
        assertFalse(call(ish, OpNames.PERMISSIONS_CHECK, m("handle", permissions, "operation", "write", "path", "/tmp/item")).path("allowed").asBoolean());
        assertTrue(call(ish, OpNames.PERMISSIONS_CHECK, m("handle", defaults, "operation", "read", "path", "any/path")).path("allowed").asBoolean());
      } finally {
        call(ish, OpNames.HANDLE_CLOSE, m("handle", permissions));
        call(ish, OpNames.HANDLE_CLOSE, m("handle", defaults));
      }
    }
  }

  @Test
  void dataPlanePolicyAllowsByDefaultAndSanitizerMasksKnownSecrets() {
    try (var ish = new IshClient()) {
      String policy = call(ish, OpNames.DATA_POLICY_CREATE, Map.of()).path("handle").asText();
      String masker = call(ish, OpNames.SECURITY_MASKER_CREATE, m("known_secrets", List.of("known-secret-value"))).path("handle").asText();
      try {
        assertTrue(call(ish, OpNames.DATA_POLICY_CHECK, m("handle", policy, "agent_name", "worker", "source_tool", "lookup", "target_tool", "store")).path("allowed").asBoolean());
        assertFalse(call(ish, OpNames.SECURITY_MASKER_MASK, m("handle", masker, "text", "known-secret-value")).path("text").asText().contains("known-secret-value"));
        JsonNode info = call(ish, OpNames.SECURITY_MASKER_INFO, m("handle", masker));
        assertFalse(info.path("session_id").asText().isBlank());
        assertFalse(info.path("tenant_id").asText().isBlank());
        assertEquals(3600.0, info.path("default_ttl_secs").asDouble());
      } finally {
        call(ish, OpNames.HANDLE_CLOSE, m("handle", policy));
        call(ish, OpNames.HANDLE_CLOSE, m("handle", masker));
      }
    }
  }

  @Test
  void secretCapabilityTokensResolveOnlyForTheAllowedPrincipalTargetAndPath() {
    try (var ish = new IshClient()) {
      String masker = call(ish, OpNames.SECURITY_MASKER_CREATE, m("known_secrets", List.of("known-secret-value"))).path("handle").asText();
      try {
        String token = call(ish, OpNames.SECURITY_MASKER_REGISTER_CAPABILITY, m("handle", masker, "secret", "capability-secret-1",
            "provenance", "vault", "calling_principal", "worker-*", "allowed_targets", List.of("payments.*"),
            "allowed_argument_paths", List.of("payload.credentials.*"), "ttl_secs", 30.0)).path("reference").asText();
        assertTrue(call(ish, OpNames.SECURITY_MASKER_HAS, m("handle", masker, "token", token)).path("has_token").asBoolean());
        assertTrue(call(ish, OpNames.SECURITY_MASKER_VALID, m("handle", masker, "token", token)).path("valid").asBoolean());
        assertEquals("capability-secret-1", call(ish, OpNames.SECURITY_MASKER_RESOLVE, m("handle", masker, "token", token,
            "principal", "worker-7", "target_tool", "payments.charge", "argument_path", "payload.credentials.api_key")).path("secret").asText());
        var nested = MAPPER.createObjectNode();
        nested.putObject("payload").putObject("credentials").put("api_key", token);
        JsonNode unmasked = call(ish, OpNames.SECURITY_MASKER_UNMASK_NESTED, m("handle", masker, "value", nested,
            "principal", "worker-7", "target_tool", "payments.charge", "argument_path", "", "fail_closed", true));
        assertEquals("capability-secret-1", unmasked.path("payload").path("credentials").path("api_key").asText());
        assertTrue(call(ish, OpNames.SECURITY_MASKER_REVOKE, m("handle", masker, "token", token)).path("revoked").asBoolean());
        assertFalse(call(ish, OpNames.SECURITY_MASKER_VALID, m("handle", masker, "token", token)).path("valid").asBoolean());
      } finally {
        call(ish, OpNames.HANDLE_CLOSE, m("handle", masker));
      }
    }
  }

  @Test
  void domainAllowListIsEnforcedByRust() {
    try (var ish = new IshClient()) {
      assertTrue(call(ish, OpNames.SECURITY_CHECK_DOMAIN,
          m("url", "https://allowed.test/path", "allowed_domains", List.of("allowed.test"), "default_allow", false)).path("allowed").asBoolean());
    }
  }

  @Test
  void a2aRouterDispatchesToTheRegisteredHostEndpointAndRecordsHistory() throws Exception {
    try (var ish = new IshClient()) {
      String router = call(ish, OpNames.A2A_CREATE, Map.of()).path("handle").asText();
      try {
        call(ish, OpNames.A2A_ENDPOINT_REGISTER, m("handle", router, "name", "worker"));
        JsonNode message = call(ish, OpNames.A2A_MESSAGE_CREATE,
            m("handle", router, "sender", "client", "recipient", "worker", "action", "delegate", "payload", Map.of("task", "review"))).path("message");
        JsonNode route = call(ish, OpNames.A2A_MESSAGE_ROUTE, m("handle", router, "message", message));
        assertEquals("dispatched", route.path("status").asText());
        assertEquals("review", message.path("payload").path("task").asText());
        assertEquals(1, call(ish, OpNames.A2A_HISTORY, m("handle", router)).path("messages").size());
      } finally {
        call(ish, OpNames.HANDLE_CLOSE, m("handle", router));
      }
    }
  }

  @Test
  void acpServerInitializesCreatesSessionsAndCompletesPromptTurns() {
    try (var ish = new IshClient()) {
      String acp = call(ish, OpNames.ACP_CREATE, Map.of()).path("handle").asText();
      try {
        assertTrue(call(ish, OpNames.ACP_HANDLE_RPC, m("handle", acp, "request", "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}"))
            .path("response").path("result").path("capabilities").path("sessions").asBoolean());
        JsonNode created = call(ish, OpNames.ACP_HANDLE_RPC, m("handle", acp, "request", "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session/create\"}"));
        String sessionId = created.path("response").path("result").path("sessionId").asText();
        assertFalse(sessionId.isEmpty());
        JsonNode dispatch = call(ish, OpNames.ACP_HANDLE_RPC, m("handle", acp, "request",
            "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"session/prompt\",\"params\":{\"sessionId\":\"" + sessionId + "\",\"prompt\":\"check build\"}}"));
        assertTrue(dispatch.path("needs_agent_prompt").asBoolean());
        String answer = "handled: " + dispatch.path("prompt").asText();
        JsonNode response = call(ish, OpNames.ACP_COMPLETE_TURN,
            m("id", dispatch.path("id"), "response", answer, "session_id", dispatch.path("session_id")));
        assertEquals("handled: check build", response.path("result").path("response").asText());
        assertEquals("ready", call(ish, OpNames.ACP_SESSION_STATUS, m("handle", acp, "session_id", sessionId)).path("status").asText());
      } finally {
        call(ish, OpNames.HANDLE_CLOSE, m("handle", acp));
      }
    }
  }
}
