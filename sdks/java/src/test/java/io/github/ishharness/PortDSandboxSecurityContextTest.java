package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import org.junit.jupiter.api.Test;

/** Ports of the sandbox, permissions, secret-masker, evaluation and context-store slices of the old shared-operations test. */
class PortDSandboxSecurityContextTest {
  private static final ObjectMapper MAPPER = new ObjectMapper();

  private static ObjectNode payload(Object... keyValues) {
    Map<String, Object> map = new LinkedHashMap<>();
    for (int i = 0; i < keyValues.length; i += 2) map.put((String) keyValues[i], keyValues[i + 1]);
    return MAPPER.valueToTree(map);
  }

  @Test
  void sandboxFileToolsAndProcessExecutionAreServedByRustTest() throws Exception {
    Path directory = Files.createTempDirectory("ish-native-sandbox-");
    try (var ish = IshClient.load()) {
      var created = ish.invoke("sandbox.create", payload("root_dir", directory.toString()));
      String handle = created.path("handle").asText();
      String kernelBackend = created.path("kernel_isolation_backend").isNull() ? null : created.path("kernel_isolation_backend").asText(null);
      ish.invoke("sandbox.write_file", payload("handle", handle, "path", "notes.txt", "content", "initial value"));
      ish.invoke("sandbox.edit_file", payload("handle", handle, "path", "notes.txt", "target", "initial", "replacement", "updated"));
      assertTrue(ish.invoke("sandbox.read_file", payload("handle", handle, "path", "notes.txt")).toString().contains("updated value"));
      assertTrue(ish.invoke("sandbox.grep", payload("handle", handle, "query", "updated", "path", ".", "case_sensitive", true)).toString().contains("notes.txt"));

      JsonNode process = ish.invoke("sandbox.process.execute", payload("handle", handle, "command", "echo shared"));
      assertTrue(process.path("stdout").asText().contains("shared"), process.toString());
      assertEquals(0, process.path("exit_code").asInt());
      assertFalse(process.path("timed_out").asBoolean());
      JsonNode processSandbox = ish.invoke("sandbox.process.execute", payload("handle", handle, "command", "echo process-sandbox-ready", "process_sandbox", true));
      assertTrue(processSandbox.path("stdout").asText().contains("process-sandbox-ready"), processSandbox.toString());
      assertEquals(0, processSandbox.path("exit_code").asInt());

      if (kernelBackend != null) {
        JsonNode kernel = ish.invoke("sandbox.process.execute", payload("handle", handle, "command", "echo kernel-ready", "timeout_ms", 3000, "kernel_isolation", true));
        assertEquals(kernelBackend, kernel.path("isolation_backend").asText());
        assertTrue(kernel.path("stdout").asText().contains("kernel-ready"));
      } else {
        var error = assertThrows(IshException.class, () -> ish.invoke("sandbox.process.execute",
            payload("handle", handle, "command", "echo must-not-run", "timeout_ms", 3000, "kernel_isolation", true)));
        assertTrue(error.getMessage().contains("refusing to run unrestricted"), error.getMessage());
      }

      JsonNode wasi = ish.invoke("sandbox.wasm.execute", payload(
          "module_b64", "AGFzbQEAAAABBAFgAAADAgEABwoBBl9zdGFydAAACgQBAgAL", "args", List.of(), "env", Map.of(), "stdin_b64", ""));
      assertEquals(0, wasi.path("exit_code").asInt(), wasi.toString());
      assertEquals("", wasi.path("stdout_b64").asText());
      assertTrue(ish.invoke("sandbox.assess", payload("profile", payload(), "capabilities", payload())).has("accepted"));
      ish.invoke("handle.close", payload("handle", handle));
    } finally {
      Files.deleteIfExists(directory.resolve("notes.txt"));
      Files.deleteIfExists(directory);
    }
  }

  @Test
  void sandboxFacadeAgentToolListIsServedByRustTest() throws Exception {
    Path directory = Files.createTempDirectory("ish-native-sandbox-tools-");
    try (var ish = IshClient.load(); var sandbox = new Sandbox(ish.ops(), SandboxCreateRequest.builder().rootDir(directory.toString()).build())) {
      JsonNode tools = ish.invoke("sandbox.tools", payload());
      List<String> names = new java.util.ArrayList<>();
      tools.path("tools").forEach(tool -> names.add(tool.path("name").asText()));
      assertEquals(List.of("read_file", "write_file", "edit_file", "delete", "ls", "glob", "grep", "execute"), names, tools.toString());
      assertEquals("web.fetch_page", ish.invoke("web.tools", payload()).path("tools").get(0).path("operation").asText());
      assertTrue(ish.invoke("web.fetch_page", payload("url", "file:///tmp/blocked")).toString().contains("Error fetching file:///tmp/blocked:"));
    } finally {
      Files.deleteIfExists(directory);
    }
  }

  @Test
  void permissionsAndDataPolicyChecksAreServedByRustTest() {
    try (var ish = IshClient.load()) {
      String permissions = ish.invoke("permissions.create", payload("rules", List.of(payload("paths", List.of("/tmp/*"), "operations", List.of("read"), "mode", "allow")),
          "default_mode", "deny")).path("handle").asText();
      assertTrue(ish.invoke("permissions.check", payload("handle", permissions, "operation", "read", "path", "/tmp/item")).path("allowed").asBoolean());
      assertFalse(ish.invoke("permissions.check", payload("handle", permissions, "operation", "write", "path", "/tmp/item")).path("allowed").asBoolean());
      String defaults = ish.invoke("permissions.create", payload()).path("handle").asText();
      assertTrue(ish.invoke("permissions.check", payload("handle", defaults, "operation", "read", "path", "any/path")).path("allowed").asBoolean());

      String policy = ish.invoke("data_policy.create", payload()).path("handle").asText();
      assertTrue(ish.invoke("data_policy.check", payload("handle", policy, "agent_name", "worker", "source_tool", "lookup", "target_tool", "store")).path("allowed").asBoolean());
    }
  }

  @Test
  void secretMaskerCapabilityTokensAreScopedAndRevocableByRustTest() {
    try (var ish = IshClient.load()) {
      var info = ish.invoke("security.masker.create", payload("known_secrets", List.of("known-secret-value")));
      String masker = info.path("handle").asText();
      assertFalse(ish.invoke("security.masker.mask", payload("handle", masker, "text", "known-secret-value")).path("text").asText().contains("known-secret-value"));
      var details = ish.invoke("security.masker.info", payload("handle", masker));
      assertFalse(details.path("session_id").asText().isBlank());
      assertFalse(details.path("tenant_id").asText().isBlank());
      assertEquals(3600.0, details.path("default_ttl_secs").asDouble());

      String token = ish.invoke("security.masker.register_capability", payload("handle", masker, "secret", "capability-secret-1",
          "provenance", "vault", "calling_principal", "worker-*", "allowed_targets", List.of("payments.*"),
          "allowed_argument_paths", List.of("payload.credentials.*"), "ttl_secs", 30.0)).path("reference").asText();
      assertTrue(ish.invoke("security.masker.has", payload("handle", masker, "token", token)).path("has_token").asBoolean());
      assertTrue(ish.invoke("security.masker.valid", payload("handle", masker, "token", token)).path("valid").asBoolean());
      assertEquals("capability-secret-1", ish.invoke("security.masker.resolve", payload("handle", masker, "token", token,
          "principal", "worker-7", "target_tool", "payments.charge", "argument_path", "payload.credentials.api_key")).path("secret").asText());

      var nested = payload();
      nested.putObject("payload").putObject("credentials").put("api_key", token);
      var unmasked = ish.invoke("security.masker.unmask_nested", payload("handle", masker, "value", nested,
          "principal", "worker-7", "target_tool", "payments.charge", "argument_path", "", "fail_closed", true));
      assertEquals("capability-secret-1", unmasked.path("payload").path("credentials").path("api_key").asText(), unmasked.toString());
      assertTrue(ish.invoke("security.masker.revoke", payload("handle", masker, "token", token)).path("revoked").asBoolean());
      assertFalse(ish.invoke("security.masker.valid", payload("handle", masker, "token", token)).path("valid").asBoolean());
      assertTrue(ish.invoke("security.check_domain", payload("url", "https://allowed.test/path", "allowed_domains", List.of("allowed.test"), "default_allow", false)).path("allowed").asBoolean());
    }
  }

  @Test
  void evaluationCaseArtifactDiffReplayAndPersistenceAreServedByRustTest() throws Exception {
    try (var ish = IshClient.load()) {
      assertEquals(4, ish.invoke("eval.normalize_concurrency", payload()).path("concurrency").asInt());
      assertEquals(1, ish.invoke("eval.normalize_concurrency", payload("concurrency", 0)).path("concurrency").asInt());
      assertEquals(3, ish.invoke("eval.normalize_concurrency", payload("concurrency", 3)).path("concurrency").asInt());

      var observed = payload("content", "status: ready", "history", List.of(), "duration_ms", 4, "total_tokens", 8, "total_cost_usd", 0);
      JsonNode evalResult = ish.invoke("eval.case", payload("content", "status: ready", "history", List.of(), "duration_ms", 4,
          "total_tokens", 8, "total_cost_usd", 0, "expected_output_contains", "ready"));
      assertTrue(evalResult.path("passed").asBoolean(), evalResult.toString());

      String caseId = ish.invoke("eval.case_id", payload("input", "ready status")).path("id").asText();
      assertFalse(caseId.isBlank());
      var evalCase = payload("id", caseId, "input", "ready status", "observed", observed, "expected", payload("expected_output_contains", "ready"));
      JsonNode artifact = ish.invoke("eval.suite", payload("cases", List.of(evalCase)));
      String artifactJson = MAPPER.writeValueAsString(artifact);
      JsonNode artifactNode = MAPPER.readTree(artifactJson);
      assertFalse(artifactNode.path("input_sha256").asText().isBlank(), artifactJson);
      assertEquals(0, ish.invoke("eval.diff", payload("before_artifact_json", artifactJson, "after_artifact_json", artifactJson)).path("changed").size());
      assertEquals(artifactNode.path("input_sha256").asText(),
          ish.invoke("eval.replay_artifact", payload("artifact", artifact)).path("artifact").path("input_sha256").asText());

      String persistence = ish.invoke("persistence.create", payload("mode", "Memory")).path("handle").asText();
      ish.invoke("eval.run.save", payload("handle", persistence, "run_id", "java-eval-run", "artifact_json", artifactJson));
      assertEquals("java-eval-run", ish.invoke("eval.run.list", payload("handle", persistence)).path("runs").get(0).path("run_id").asText());
      JsonNode got = ish.invoke("eval.run.get", payload("handle", persistence, "run_id", "java-eval-run"));
      assertEquals(artifactNode.path("input_sha256").asText(), MAPPER.readTree(got.path("artifact_json").asText()).path("input_sha256").asText(), got.toString());
      ish.invoke("handle.close", payload("handle", persistence));
    }
  }

  @Test
  void contextStoreDocumentToolsAndLineEditsAreServedByRustTest() {
    try (var ish = IshClient.load(); var context = new ContextStore(ish.ops())) {
      Map<String, Object> config = Map.of("service", Map.of("name", "catalog-api", "port", 8123));
      context.set(ContextSetRequest.builder().key("service-config").value(config).build());
      assertTrue(context.has(ContextHasRequest.builder().key("service-config").build()));
      assertEquals("catalog-api", MAPPER.valueToTree(context.get(ContextGetRequest.builder().key("service-config").build()).value()).path("service").path("name").asText());
      assertTrue(context.inspectDocument(ContextDocumentInspectRequest.builder().key("service-config").build()).contains("catalog-api"));
      assertTrue(context.searchDocument(ContextDocumentSearchRequest.builder().key("service-config").query("catalog-api").limit(6L).build()).contains("catalog-api"));
      assertTrue(context.searchDocument(ContextDocumentSearchRequest.builder().key("service-config").query("catalog-api").build()).contains("catalog-api"));
      assertTrue(context.readDocument(ContextDocumentReadRequest.builder().key("service-config").build()).contains("catalog-api"));
      assertTrue(context.readDocument(ContextDocumentReadRequest.builder().key("service-config").startLine(1L).build()).contains("catalog-api"));

      context.set(ContextSetRequest.builder().key("release-notes").value("Alpha released on Monday. Beta is scheduled for Friday.").build());
      var queries = List.of(
          ContextDocumentCompareRequestQueriesItem.builder().label("alpha").query("Alpha released Monday").build(),
          ContextDocumentCompareRequestQueriesItem.builder().label("beta").query("Beta scheduled Friday").build());
      assertTrue(context.compareDocument(ContextDocumentCompareRequest.builder().key("release-notes").queries(queries).limitEach(1L).build()).contains("alpha"));
      assertTrue(context.compareDocument(ContextDocumentCompareRequest.builder().key("release-notes").queries(queries).build()).contains("alpha"));

      context.set(ContextSetRequest.builder().key("notes").value("# Plan\nalpha\nbeta\n").build());
      assertTrue(context.readFormattedSlice(ContextReadFormattedRequest.builder().key("notes").startLine(2L).endLine(2L).build()).contains("2 | alpha"));
      assertTrue(context.searchFormatted(ContextSearchFormattedRequest.builder().key("notes").query("beta").build()).contains("Match at line 3:"));
      assertTrue(context.listFormatted().contains("- notes: 3 lines"));
      assertEquals(2L, context.append(ContextAppendRequest.builder().key("notes").content("gamma").build()));
      assertTrue(context.readLines(ContextReadLinesRequest.builder().key("notes").startLine(2L).endLine(2L).build()).content().contains("beta"));
      assertTrue(context.readLines(ContextReadLinesRequest.builder().key("notes").build()).content().contains("Plan"));
      context.set(ContextSetRequest.builder().key("byte-defaults").value("Hello 🌍 World!").build());
      assertEquals("Hello 🌍 World!", context.readBytes(ContextReadBytesRequest.builder().key("byte-defaults").build()).content());
      assertEquals("gamma", context.grep(ContextGrepRequest.builder().key("notes").pattern("gamma").contextLines(2L).maxMatches(20L).build()).getFirst().lineText());
      assertEquals("gamma", context.grep(ContextGrepRequest.builder().key("notes").pattern("gamma").build()).getFirst().lineText());
      assertTrue(context.listSections(ContextSectionsRequest.builder().key("notes").build()).contains("Plan"));
      assertTrue(context.section(ContextSectionRequest.builder().key("notes").heading("Plan").build()).contains("alpha"));
      assertTrue(context.section(ContextSectionRequest.builder().key("notes").build()).contains("Plan"));

      context.set(ContextSetRequest.builder().key("replace-defaults").value("before").build());
      assertEquals(2L, context.replaceLines(ContextReplaceLinesRequest.builder().key("replace-defaults").startLine(1L).endLine(1L).replacement("after").build()));
      assertEquals("after", MAPPER.valueToTree(context.get(ContextGetRequest.builder().key("replace-defaults").build()).value()).asText());
      context.set(ContextSetRequest.builder().key("json-config").value(Map.of("service", Map.of("name", "ledger"))).build());
      assertTrue(context.project(ContextProjectRequest.builder().key("json-config").path("service.name").build()).contains("ledger"));
      context.patch(ContextPatchRequest.builder().key("json-config").path("service.name").content("catalog").author("system").build());
      assertEquals("catalog", MAPPER.valueToTree(context.get(ContextGetRequest.builder().key("json-config").build()).value()).path("service").path("name").asText());
      assertEquals(3L, context.patch(ContextPatchRequest.builder().key("json-config").path("service.name").content("default-author").build()));
      assertEquals("default-author", MAPPER.valueToTree(context.get(ContextGetRequest.builder().key("json-config").build()).value()).path("service").path("name").asText());
    }
  }
}
