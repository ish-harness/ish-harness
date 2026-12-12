package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.List;
import java.util.Map;
import org.junit.jupiter.api.Test;

/** Ported from IshClientTest.skillCatalogUsesRustSharedOperationsWhenNativeLibraryIsConfigured (utility, evaluation and trace slices)
 * and IshClientTest.evaluationRunPrepareClaimPreventsDuplicateRunAcrossHandles. */
class PortEUtilitiesTest {
  private static final ObjectMapper MAPPER = new ObjectMapper();

  private static JsonNode call(IshClient ish, String op, Object payload) {
    return ish.invoke(op, MAPPER.valueToTree(payload));
  }

  @Test
  void environmentFingerprintDetectsFileDrift() throws Exception {
    Path directory = Files.createTempDirectory("ish-fingerprint-");
    Path file = directory.resolve("source.txt");
    try (var ish = IshClient.load()) {
      Files.writeString(file, "before");
      JsonNode fingerprint = call(ish, OpNames.ENV_FINGERPRINT, Map.of("base_dir", directory.toString()));
      assertTrue(fingerprint.path("file_hashes").has("source.txt"));
      assertTrue(fingerprint.path("timestamp").asDouble() > 0);
      Files.writeString(file, "after");
      JsonNode verified = call(ish, OpNames.ENV_VERIFY,
          Map.of("file_hashes", fingerprint.path("file_hashes"), "base_dir", directory.toString()));
      assertTrue(verified.path("drift").has("source.txt"));
      JsonNode drift = verified.path("drift").path("source.txt");
      assertNotEquals(drift.path(0).asText(), drift.path(1).asText());
    } finally {
      Files.deleteIfExists(file);
      Files.deleteIfExists(directory);
    }
  }

  @Test
  void secretInputPathsAreResolvedFromSchemaByRust() throws Exception {
    try (var ish = IshClient.load()) {
      JsonNode schema = MAPPER.readTree(
          "{\"type\":\"object\",\"properties\":{\"account\":{\"type\":\"object\",\"properties\":{\"token\":{\"type\":\"string\",\"x-ish-secret-input\":true}}}}}");
      assertTrue(call(ish, OpNames.TOOL_ACCEPTS_SECRET_PATH,
          Map.of("secret_input_paths", List.of(), "schema", schema, "path", "account.token")).path("accepted").asBoolean());
      assertFalse(call(ish, OpNames.TOOL_ACCEPTS_SECRET_PATH,
          Map.of("secret_input_paths", List.of(), "schema", schema, "path", "account.public")).path("accepted").asBoolean());
    }
  }

  @Test
  void traceContextParseFormatAndDeriveChild() {
    try (var ish = IshClient.load()) {
      String traceparent = "00-0123456789abcdef0123456789abcdef-0123456789abcdef-01";
      assertEquals("0123456789abcdef0123456789abcdef",
          call(ish, OpNames.TRACE_CONTEXT_PARSE, Map.of("traceparent", traceparent)).path("traceparent").path("trace_id").asText());
      assertEquals("00-0123456789abcdef0123456789abcdef-abcdef0123456789-01",
          call(ish, OpNames.TRACE_CONTEXT_FORMAT,
              Map.of("trace_id", "0123456789abcdef0123456789abcdef", "parent_id", "abcdef0123456789")).path("traceparent").asText());
      assertEquals("abcdef0123456789",
          call(ish, OpNames.TRACE_CONTEXT_CHILD, Map.of("traceparent", traceparent, "child_span_id","abcdef0123456789"))
              .path("traceparent").path("parent_id").asText());
    }
  }

  @Test
  void aguiEventIsValidatedAndEncodedAsSse() {
    try (var ish = IshClient.load()) {
      JsonNode validated = call(ish, OpNames.AGUI_EVENT_VALIDATE,
          Map.of("event_type", "thought", "data", "Analyzing query requirements...", "timestamp", 1.25));
      assertEquals(1.25, validated.path("timestamp").asDouble());
      JsonNode sse = call(ish, OpNames.AGUI_EVENT_SSE,
          Map.of("event_type", "thought", "data", "Analyzing query requirements...", "timestamp", 1.25));
      assertEquals("event: thought\n"
          + "data: {\"event_type\": \"thought\", \"data\": \"Analyzing query requirements...\", \"timestamp\": 1.25}\n\n",
          sse.path("sse").asText());
      JsonNode defaulted = call(ish, OpNames.AGUI_EVENT_VALIDATE, Map.of("event_type", "status", "data", "ready"));
      double timestamp = defaulted.path("timestamp").asDouble();
      assertTrue(Double.isFinite(timestamp) && timestamp > 0);
    }
  }

  @Test
  void otelSpanProjectionAndIdGenerationAndModelCapabilities() {
    try (var ish = IshClient.load()) {
      assertEquals("0123456789abcdef0123456789abcdef",
          call(ish, OpNames.OTEL_BUILD_SPAN,
              Map.of("trace_id", "0123456789abcdef0123456789abcdef", "span_id", "0123456789abcdef")).path("traceId").asText());
      assertEquals("plain value", call(ish, OpNames.OTEL_PROJECT, Map.of("value", "plain value")).path("projected").asText());
      assertTrue(call(ish, OpNames.ID_GENERATE, Map.of("prefix", "sdk_", "hex_chars", 12)).path("id").asText().matches("sdk_[0-9a-f]{12}"));
      assertTrue(call(ish, OpNames.ID_GENERATE, Map.of()).path("id").asText().matches("[0-9a-f]{32}"));
      assertTrue(call(ish, OpNames.MODEL_SUPPORTS_TEMPERATURE, Map.of("model", "gpt-4.1")).path("supported").asBoolean());
    }
  }

  @Test
  void evaluationConcurrencyIsNormalizedByRust() {
    try (var ish = IshClient.load()) {
      var evaluation = new EvaluationClient(ish.ops());
      assertEquals(4L, evaluation.normalizeConcurrency());
      assertEquals(1L, call(ish, OpNames.EVAL_NORMALIZE_CONCURRENCY, Map.of("concurrency", 0)).path("concurrency").asLong());
      assertEquals(3L, call(ish, OpNames.EVAL_NORMALIZE_CONCURRENCY, Map.of("concurrency", 3)).path("concurrency").asLong());
    }
  }

  private static Map<String, Object> observed() {
    return Map.of("content", "status: ready", "history", List.of(), "duration_ms", 4, "total_tokens", 8, "total_cost_usd", 0);
  }

  @Test
  void evaluationCaseArtifactDiffReplayAndPersistedRunsRoundTrip() throws Exception {
    try (var ish = IshClient.load()) {
      JsonNode evalResult = call(ish, OpNames.EVAL_CASE, Map.of("content", "status: ready", "history", List.of(),
          "duration_ms", 4, "total_tokens", 8, "total_cost_usd", 0, "expected_output_contains", "ready"));
      assertTrue(evalResult.path("passed").asBoolean());
      String caseId = call(ish, OpNames.EVAL_CASE_ID, Map.of("input", "ready status")).path("id").asText();
      JsonNode evalCase = MAPPER.valueToTree(Map.of("id", caseId, "input", "ready status", "observed", observed(),
          "expected", Map.of("expected_output_contains", "ready")));
      JsonNode artifact = call(ish, OpNames.EVAL_SUITE, Map.of("cases", List.of(evalCase)));
      assertFalse(artifact.path("input_sha256").asText().isEmpty());
      String json = MAPPER.writeValueAsString(artifact);
      assertEquals(0, call(ish, OpNames.EVAL_DIFF, Map.of("before_artifact_json", json, "after_artifact_json", json)).path("changed").size());
      assertEquals(artifact.path("input_sha256").asText(),
          call(ish, OpNames.EVAL_REPLAY_ARTIFACT, Map.of("artifact", artifact)).path("artifact").path("input_sha256").asText());

      String persistence = call(ish, OpNames.PERSISTENCE_CREATE, Map.of("mode", "Memory")).path("handle").asText();
      try {
        call(ish, OpNames.EVAL_RUN_SAVE, Map.of("handle", persistence, "run_id", "java-eval-run", "artifact_json", json));
        assertEquals("java-eval-run",
            call(ish, OpNames.EVAL_RUN_LIST, Map.of("handle", persistence)).path("runs").get(0).path("run_id").asText());
        JsonNode stored = MAPPER.readTree(call(ish, OpNames.EVAL_RUN_GET, Map.of("handle", persistence, "run_id", "java-eval-run")).path("artifact_json").asText());
        assertEquals(artifact.path("input_sha256").asText(), stored.path("input_sha256").asText());
      } finally {
        call(ish, OpNames.HANDLE_CLOSE, Map.of("handle", persistence));
      }
    }
  }

  @Test
  void evaluationRunPrepareClaimPreventsDuplicateRunAcrossHandles() throws Exception {
    Path directory = Files.createTempDirectory("ish-eval-claim-");
    Path database = directory.resolve("runs.sqlite");
    try (var ish = IshClient.load()) {
      Map<String, Object> open = Map.of("path", database.toString(), "mode", "DiskSync");
      String first = call(ish, OpNames.PERSISTENCE_CREATE, open).path("handle").asText();
      String second = call(ish, OpNames.PERSISTENCE_CREATE, open).path("handle").asText();
      try {
        JsonNode prepared = call(ish, OpNames.EVAL_RUN_PREPARE, Map.of("cases", List.of(Map.of("input", "first")), "concurrency", 1,
            "capture_artifact", true, "capture_inputs", true, "scheduler", true, "handle", first, "run_id", "shared-run-id"));
        IshException duplicate = assertThrows(IshException.class, () -> call(ish, OpNames.EVAL_RUN_PREPARE,
            Map.of("cases", List.of(Map.of("input", "second")), "concurrency", 1, "capture_artifact", true,
                "capture_inputs", true, "scheduler", true, "handle", second, "run_id", "shared-run-id")));
        assertTrue(duplicate.getMessage().contains("already in progress"), duplicate.getMessage());
        call(ish, OpNames.EVAL_RUN_FINISH, Map.of("status", "failed", "run_handle", prepared.path("run_handle").asText()));
      } finally {
        call(ish, OpNames.HANDLE_CLOSE, Map.of("handle", first));
        call(ish, OpNames.HANDLE_CLOSE, Map.of("handle", second));
      }
    } finally {
      Files.deleteIfExists(database);
      Files.deleteIfExists(directory);
    }
  }
}
