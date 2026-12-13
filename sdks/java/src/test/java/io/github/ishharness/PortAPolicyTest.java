package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import com.sun.net.httpserver.HttpServer;
import java.net.InetSocketAddress;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.security.MessageDigest;
import java.util.ArrayList;
import java.util.HexFormat;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.atomic.AtomicInteger;
import org.junit.jupiter.api.Test;

/** Ported from the old IshClientTest: sandbox defaults and validation, and the data-plane policy engine. */
class PortAPolicyTest {
  private static final ObjectMapper MAPPER = new ObjectMapper();

  // --------------------------------------------------------------------------------------------------- sandbox

  @Test
  void sandboxNoTimeoutRequestsOmitTimeoutForRustDefault() throws Exception {
    // An unset timeout is not sent at all, so Rust applies its default; an explicit one is sent as given.
    assertFalse(MAPPER.valueToTree(SandboxProcessExecuteRequest.builder().command("echo hi").build()).has("timeout_ms"));
    assertEquals(30_000L, MAPPER.valueToTree(SandboxProcessExecuteRequest.builder().command("echo hi").timeoutMs(30_000L).build())
        .path("timeout_ms").asLong());
    Path root = Files.createTempDirectory("ish-sandbox-no-timeout-");
    try (IshClient ish = new IshClient(); Sandbox sandbox = new Sandbox(ish, SandboxCreateRequest.builder().rootDir(root.toString()).build())) {
      ProcessExecution result = sandbox.executeProcess(SandboxProcessExecuteRequest.builder().command("echo hello").build());
      assertTrue(MAPPER.valueToTree(result).toString().contains("hello"), MAPPER.valueToTree(result).toString());
    } finally {
      Files.deleteIfExists(root);
    }
  }

  @Test
  void sandboxDeleteDefaultIsNonRecursive() throws Exception {
    Path root = Files.createTempDirectory("ish-sandbox-delete-default-");
    Path nested = Files.createDirectories(root.resolve("nested"));
    Path child = Files.writeString(nested.resolve("keep.txt"), "keep");
    try (IshClient ish = new IshClient(); Sandbox sandbox = new Sandbox(ish, SandboxCreateRequest.builder().rootDir(root.toString()).build())) {
      assertTrue(sandbox.delete(SandboxDeleteRequest.builder().path("nested").build()).startsWith("Error deleting 'nested':"));
      assertTrue(Files.exists(child));
      assertTrue(sandbox.delete(SandboxDeleteRequest.builder().path("nested").recursive(true).build()).startsWith("Successfully deleted directory"));
      assertFalse(Files.exists(nested));
    } finally {
      Files.deleteIfExists(child);
      Files.deleteIfExists(nested);
      Files.deleteIfExists(root);
    }
  }

  @Test
  void sandboxSupportsPartialReadGlobGrepDefaultsAndZeroTimeout() throws Exception {
    Path root = Files.createTempDirectory("ish-sandbox-partial-defaults-");
    Files.writeString(root.resolve("root.txt"), "Needle on line one\nneedle on line two\n");
    Path nested = Files.createDirectories(root.resolve("nested"));
    Files.writeString(nested.resolve("child.txt"), "needle in child\n");
    try (IshClient ish = new IshClient(); Sandbox sandbox = new Sandbox(ish, SandboxCreateRequest.builder().rootDir(root.toString()).build())) {
      assertTrue(sandbox.readFile(SandboxReadFileRequest.builder().path("root.txt").offset(2L).build()).contains("2: needle on line two"));
      String limited = sandbox.readFile(SandboxReadFileRequest.builder().path("root.txt").limit(1L).build());
      assertTrue(limited.contains("1: Needle on line one"), limited);
      assertFalse(limited.contains("line two"), limited);
      IshException negativeFileOffset = assertThrows(IshException.class,
          () -> sandbox.readFile(SandboxReadFileRequest.builder().path("root.txt").offset(-1L).limit(1L).build()));
      assertTrue(negativeFileOffset.getMessage().contains("offset must be a non-negative integer"), negativeFileOffset.getMessage());
      IshException negativeFileLimit = assertThrows(IshException.class,
          () -> sandbox.readFile(SandboxReadFileRequest.builder().path("root.txt").offset(1L).limit(-1L).build()));
      assertTrue(negativeFileLimit.getMessage().contains("limit must be a non-negative integer"), negativeFileLimit.getMessage());
      try (ContextStore context = new ContextStore(ish)) {
        context.set(ContextSetRequest.builder().key("document").value("first passage\nsecond passage\n").build());
        IshException negativeSearchLimit = assertThrows(IshException.class, () -> context.searchDocument(
            ContextDocumentSearchRequest.builder().key("document").query("passage").limit(-1L).build()));
        assertTrue(negativeSearchLimit.getMessage().contains("limit must be a non-negative integer"), negativeSearchLimit.getMessage());
        IshException negativeReadStart = assertThrows(IshException.class, () -> context.readDocument(
            ContextDocumentReadRequest.builder().key("document").startLine(-1L).full(false).build()));
        assertTrue(negativeReadStart.getMessage().contains("start_line must be a non-negative integer"), negativeReadStart.getMessage());
      }
      assertTrue(sandbox.glob().contains("root.txt"));
      assertTrue(sandbox.glob(SandboxGlobRequest.builder().pattern("*.txt").build()).contains("root.txt"));
      assertTrue(sandbox.glob(SandboxGlobRequest.builder().path("nested").build()).replace('\\', '/').contains("nested/child.txt"));
      assertTrue(sandbox.grep(SandboxGrepRequest.builder().query("Needle").build()).contains("root.txt"));
      assertTrue(sandbox.grep(SandboxGrepRequest.builder().query("needle").path("nested").build()).replace('\\', '/').contains("nested/child.txt"));
      assertTrue(sandbox.grep(SandboxGrepRequest.builder().query("needle").caseSensitive(false).build()).contains("root.txt"));
      IshException zeroTimeout = assertThrows(IshException.class,
          () -> sandbox.executeProcess(SandboxProcessExecuteRequest.builder().command("sleep 5").timeoutMs(0L).build()));
      assertTrue(zeroTimeout.getMessage().contains("timeout must be greater than zero"), zeroTimeout.getMessage());
    } finally {
      Files.deleteIfExists(nested.resolve("child.txt"));
      Files.deleteIfExists(nested);
      Files.deleteIfExists(root.resolve("root.txt"));
      Files.deleteIfExists(root);
    }
  }

  // ------------------------------------------------------------------------------------------------ policy

  @Test
  void dataPlanePolicyExposesRawHostCallbackResultForRustNormalization() {
    try (IshClient ish = new IshClient();
        DataPlanePolicy policy = new DataPlanePolicy(ish, null).withEngine(request -> {
          if (request.path("action").asText().equals("sanitize"))
            return Map.of("allowed", true, "sanitized_payload", "[CUSTOM_REDACTION]");
          return Map.of("allowed", request.path("target_tool").asText().equals("safe_export"), "reason", "blocked by policy");
        });
        DataPlanePolicy broken = new DataPlanePolicy(ish, null).withEngine(request -> {
          throw new IllegalStateException("policy unavailable");
        })) {
      JsonNode decision = PolicyTestSupport.raw(policy, MAPPER.createObjectNode().put("action", "authorize").put("target_tool", "safe_export"));
      assertTrue(decision.path("allowed").asBoolean());
      // The raw host answer is handed to Rust unmodified; Rust normalises it.
      JsonNode denied = PolicyTestSupport.raw(policy, MAPPER.createObjectNode().put("action", "authorize").put("target_tool", "other"));
      assertFalse(denied.path("allowed").asBoolean());
      PolicyDecision normalized = ish.dataPolicyNormalizeCallbackResult(
          DataPolicyNormalizeCallbackResultRequest.builder().action(DataPolicyNormalizeCallbackResultRequestAction.AUTHORIZE)
              .result(MAPPER.convertValue(denied, Map.class)).build());
      assertFalse(normalized.allowed());
      assertEquals("blocked by policy", normalized.reason());
      JsonNode sanitized = PolicyTestSupport.raw(policy, MAPPER.createObjectNode().put("action", "sanitize"));
      assertEquals("[CUSTOM_REDACTION]", sanitized.path("sanitized_payload").asText());
      assertEquals("[CUSTOM_REDACTION]", ish.dataPolicyNormalizeCallbackResult(
          DataPolicyNormalizeCallbackResultRequest.builder().action(DataPolicyNormalizeCallbackResultRequestAction.SANITIZE)
              .result(MAPPER.convertValue(sanitized, Map.class)).build()).sanitizedPayload());

      // The host exception is the cause of the failed call; Rust decides what a failing engine means for the run.
      assertInstanceOf(IllegalStateException.class, assertThrows(IshException.class,
          () -> PolicyTestSupport.raw(broken, MAPPER.createObjectNode().put("action", "authorize"))).getCause());
      assertInstanceOf(IllegalStateException.class, assertThrows(IshException.class,
          () -> PolicyTestSupport.raw(broken, MAPPER.createObjectNode().put("action", "sanitize"))).getCause());
    }
  }

  @Test
  void dataPlanePolicyUsesRustAllowDefaultAndHonorsExplicitOverrides() {
    try (IshClient ish = new IshClient();
        DataPlanePolicy defaultPolicy = new DataPlanePolicy(ish);
        DataPlanePolicy allowPolicy = new DataPlanePolicy(ish, DataPolicyCreateRequest.builder().rules(List.of())
            .defaultMode("allow").maskPii(false).maskSecrets(false).customPatterns(List.of()).build());
        DataPlanePolicy denyPolicy = new DataPlanePolicy(ish, DataPolicyCreateRequest.builder().rules(List.of())
            .defaultMode("deny").maskPii(false).maskSecrets(false).customPatterns(List.of()).build())) {
      assertTrue(PolicyTestSupport.check(defaultPolicy, "agent", "source", "target"));
      assertTrue(PolicyTestSupport.check(allowPolicy, "agent", "source", "target"));
      assertFalse(PolicyTestSupport.check(denyPolicy, "agent", "source", "target"));
      String handle = allowPolicy.handle();
      assertFalse(handle.isBlank());
      allowPolicy.close();
      assertEquals(handle, allowPolicy.handle());
    }
  }

  @Test
  void policyCallbackNormalizationIsExposedByRustOperations() {
    try (IshClient ish = new IshClient()) {
      IshClient ops = ish;
      List<Long> lengths = new ArrayList<>();
      for (String payload : List.of("data", "é🙂", "", ""))
        lengths.add(ops.dataPolicyPayloadLength(DataPolicyPayloadLengthRequest.builder().payload(payload).build()).payloadLength());
      assertEquals(List.of(4L, 6L, 0L, 0L), lengths);
      var allow = ops.dataPolicyNormalizeCallbackResult(DataPolicyNormalizeCallbackResultRequest.builder()
          .action(DataPolicyNormalizeCallbackResultRequestAction.AUTHORIZE).result(Map.of("allowed", true)).build());
      var deny = ops.dataPolicyNormalizeCallbackResult(DataPolicyNormalizeCallbackResultRequest.builder()
          .action(DataPolicyNormalizeCallbackResultRequestAction.AUTHORIZE).result(Map.of("allowed", false)).build());
      var sanitize = ops.dataPolicyNormalizeCallbackResult(DataPolicyNormalizeCallbackResultRequest.builder()
          .action(DataPolicyNormalizeCallbackResultRequestAction.SANITIZE).result(Map.of("allowed", true, "sanitized_payload", "redacted")).build());
      assertTrue(allow.allowed());
      assertFalse(deny.allowed());
      assertEquals("redacted", sanitize.sanitizedPayload());
    }
  }

  private static String sha256(String text) throws Exception {
    return HexFormat.of().formatHex(MessageDigest.getInstance("SHA-256").digest(text.getBytes(StandardCharsets.UTF_8)));
  }

  @Test
  void agentRunCombinesCustomPolicySanitizationWithHostToolsInRust() throws Exception {
    var modelCalls = new AtomicInteger();
    HttpServer server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext("/v1/chat/completions", exchange -> {
      try {
        exchange.getRequestBody().readAllBytes();
        ObjectNode message = MAPPER.createObjectNode().put("role", "assistant");
        if (modelCalls.getAndIncrement() == 0) {
          message.putNull("content");
          ObjectNode call = MAPPER.createObjectNode().put("id", "sanitize-call").put("type", "function");
          call.set("function", MAPPER.createObjectNode().put("name", "hash_data").put("arguments", "{\"text\":\"private literal\"}"));
          message.set("tool_calls", MAPPER.createArrayNode().add(call));
        } else message.put("content", "done");
        ObjectNode body = MAPPER.createObjectNode();
        body.set("choices", MAPPER.createArrayNode().add(MAPPER.createObjectNode().set("message", message)));
        body.set("usage", MAPPER.createObjectNode().put("prompt_tokens", 1).put("completion_tokens", 1));
        byte[] payload = MAPPER.writeValueAsBytes(body);
        exchange.getResponseHeaders().set("Content-Type", "application/json");
        exchange.sendResponseHeaders(200, payload.length);
        exchange.getResponseBody().write(payload);
      } finally {
        exchange.close();
      }
    });
    server.start();
    try (IshClient ish = new IshClient();
        DataPlanePolicy policy = new DataPlanePolicy(ish, null).withEngine(request -> CompletableFuture.supplyAsync(() -> {
          if (request.path("action").asText().equals("sanitize"))
            return Map.of("allowed", true, "sanitized_payload", "[CUSTOM_REDACTION]");
          return Map.of("allowed", true);
        }))) {
      JsonNode parameters = MAPPER.readTree("{\"type\":\"object\",\"properties\":{\"text\":{\"type\":\"string\"}},\"required\":[\"text\"]}");
      List<String> lifecycleEvents = new CopyOnWriteArrayList<>();
      var request = new IshClient.AgentRequest("java-sanitize-model", "Use hash_data.", "Hash vault data.")
          .model(MAPPER.createObjectNode().put("provider", "openai_chat").put("model", "java-sanitize-model")
              .put("api_key", "test").put("base_url", "http://127.0.0.1:" + server.getAddress().getPort() + "/v1").put("retry_attempts", 0))
          .maxTurns(3)
          .sanitizeLiteralArguments(true)
          .inheritedSourceData(MAPPER.createObjectNode().put("vault", "unredacted"))
          .addTool(new IshClient.Tool("hash_data").description("Hash a string.").parameters(parameters).execute(arguments -> sha256(arguments.path("text").asText())))
          .lifecycle((IshClient.LifecycleHook.Async) event -> CompletableFuture.supplyAsync(() -> {
            lifecycleEvents.add(event.path("event").asText());
            return null;
          }));
      JsonNode result = ish.runAsync(request.dataPolicyHandle(policy.handle())).toCompletableFuture().join();
      assertEquals("done", result.path("content").asText());
      String expectedHash = sha256("[CUSTOM_REDACTION]");
      assertTrue(result.path("history").toString().contains(expectedHash), result.toPrettyString());
      assertTrue(lifecycleEvents.containsAll(List.of("before_model", "after_model", "before_tool", "after_tool")), lifecycleEvents.toString());
    } finally {
      server.stop(0);
    }
  }
}
