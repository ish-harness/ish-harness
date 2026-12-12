package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Comparator;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import org.junit.jupiter.api.Test;

/** Ported from IshClientTest.skillCatalogUsesRustSharedOperationsWhenNativeLibraryIsConfigured and
 * IshClientTest.contextStoreUsesRustRootedFileOperations: context documents, plan, cycle detector, metrics, guardrails, BM25,
 * compaction, prompt assembly, offload, AGENTS.md memory, data tables and the LWW scratchpad. */
class PortEContextDataTest {
  private static final ObjectMapper MAPPER = new ObjectMapper();

  private static JsonNode call(IshClient ish, String op, Object payload) {
    return ish.invoke(op, MAPPER.valueToTree(payload));
  }

  private static Map<String, Object> m(Object... kv) {
    Map<String, Object> map = new LinkedHashMap<>();
    for (int i = 0; i < kv.length; i += 2) map.put((String) kv[i], kv[i + 1]);
    return map;
  }

  private static void deleteTree(Path root) throws Exception {
    try (var files = Files.walk(root)) {
      for (Path path : files.sorted(Comparator.reverseOrder()).toList()) Files.deleteIfExists(path);
    }
  }

  private static JsonNode ctx(IshClient ish, String handle, String op, Object... kv) {
    Map<String, Object> payload = m(kv);
    payload.put("handle", handle);
    return call(ish, op, payload);
  }

  @Test
  void contextDocumentsAreInspectedSearchedAndReadByRust() {
    try (var ish = IshClient.load()) {
      String h = call(ish, OpNames.CONTEXT_CREATE, Map.of()).path("handle").asText();
      try {
        ctx(ish, h, OpNames.CONTEXT_SET, "key", "service-config", "value", Map.of("service", Map.of("name", "catalog-api", "port", 8123)));
        assertTrue(ctx(ish, h, OpNames.CONTEXT_HAS, "key", "service-config").path("exists").asBoolean());
        assertEquals("catalog-api", ctx(ish, h, OpNames.CONTEXT_GET, "key", "service-config").path("entry").path("value").path("service").path("name").asText());
        assertTrue(ctx(ish, h, OpNames.CONTEXT_DOCUMENT_INSPECT, "key", "service-config").path("output").asText().contains("catalog-api"));
        assertTrue(ctx(ish, h, OpNames.CONTEXT_DOCUMENT_SEARCH, "key", "service-config", "query", "catalog-api", "limit", 6).path("output").asText().contains("catalog-api"));
        assertTrue(ctx(ish, h, OpNames.CONTEXT_DOCUMENT_SEARCH, "key", "service-config", "query", "catalog-api").path("output").asText().contains("catalog-api"));
        assertTrue(ctx(ish, h, OpNames.CONTEXT_DOCUMENT_READ, "key", "service-config").path("output").asText().contains("catalog-api"));
        assertTrue(ctx(ish, h, OpNames.CONTEXT_DOCUMENT_READ, "key", "service-config", "start_line", 1).path("output").asText().contains("catalog-api"));
        assertTrue(ctx(ish, h, OpNames.CONTEXT_DOCUMENT_READ, "key", "service-config", "start_line", 1, "end_line", 50, "path", "service")
            .path("output").asText().contains("catalog-api"));

        ctx(ish, h, OpNames.CONTEXT_SET, "key", "release-notes", "value", "Alpha released on Monday. Beta is scheduled for Friday.");
        List<Map<String, String>> queries = List.of(Map.of("label", "alpha", "query", "Alpha released Monday"),
            Map.of("label", "beta", "query", "Beta scheduled Friday"));
        assertTrue(ctx(ish, h, OpNames.CONTEXT_DOCUMENT_COMPARE, "key", "release-notes", "queries", queries, "limit_each", 1).path("output").asText().contains("alpha"));
        assertTrue(ctx(ish, h, OpNames.CONTEXT_DOCUMENT_COMPARE, "key", "release-notes", "queries", queries).path("output").asText().contains("alpha"));
      } finally {
        call(ish, OpNames.HANDLE_CLOSE, m("handle", h));
      }
    }
  }

  @Test
  void contextLineOperationsFormatSliceGrepAndEditDocuments() {
    try (var ish = IshClient.load()) {
      String h = call(ish, OpNames.CONTEXT_CREATE, Map.of()).path("handle").asText();
      try {
        ctx(ish, h, OpNames.CONTEXT_SET, "key", "notes", "value", "# Plan\nalpha\nbeta\n");
        assertTrue(ctx(ish, h, OpNames.CONTEXT_READ_FORMATTED, "key", "notes", "start_line", 2, "end_line", 2).path("output").asText().contains("2 | alpha"));
        assertTrue(ctx(ish, h, OpNames.CONTEXT_SEARCH_FORMATTED, "key", "notes", "query", "beta").path("output").asText().contains("Match at line 3:"));
        assertTrue(ctx(ish, h, OpNames.CONTEXT_LIST_FORMATTED).path("output").asText().contains("- notes: 3 lines"));
        assertEquals(2, ctx(ish, h, OpNames.CONTEXT_APPEND, "key", "notes", "content", "gamma").path("revision").asLong());
        assertTrue(ctx(ish, h, OpNames.CONTEXT_READ_LINES, "key", "notes", "start_line", 2, "end_line", 2).path("slice").path("content").asText().contains("beta"));
        assertTrue(ctx(ish, h, OpNames.CONTEXT_READ_LINES, "key", "notes").path("slice").path("content").asText().contains("Plan"));
        ctx(ish, h, OpNames.CONTEXT_SET, "key", "byte-defaults", "value", "Hello 🌍 World!");
        assertEquals("Hello 🌍 World!", ctx(ish, h, OpNames.CONTEXT_READ_BYTES, "key", "byte-defaults").path("slice").path("content").asText());
        assertEquals("gamma", ctx(ish, h, OpNames.CONTEXT_GREP, "key", "notes", "pattern", "gamma", "context_lines", 2, "max_matches", 20)
            .path("matches").get(0).path("line_text").asText());
        assertEquals("gamma", ctx(ish, h, OpNames.CONTEXT_GREP, "key", "notes", "pattern", "gamma").path("matches").get(0).path("line_text").asText());
        assertTrue(ctx(ish, h, OpNames.CONTEXT_SECTIONS, "key", "notes").path("output").asText().contains("Plan"));
        assertTrue(ctx(ish, h, OpNames.CONTEXT_SECTION, "key", "notes", "heading", "Plan").path("output").asText().contains("alpha"));
        assertTrue(ctx(ish, h, OpNames.CONTEXT_SECTION, "key", "notes").path("output").asText().contains("Plan"));

        ctx(ish, h, OpNames.CONTEXT_SET, "key", "replace-defaults", "value", "before");
        assertEquals(2L, ctx(ish, h, OpNames.CONTEXT_REPLACE_LINES, "key", "replace-defaults", "start_line", 1, "end_line", 1, "replacement", "after").path("revision").asLong());
        assertEquals("after", ctx(ish, h, OpNames.CONTEXT_GET, "key", "replace-defaults").path("entry").path("value").asText());

        ctx(ish, h, OpNames.CONTEXT_SET, "key", "json-config", "value", Map.of("service", Map.of("name", "ledger")));
        assertTrue(ctx(ish, h, OpNames.CONTEXT_PROJECT, "key", "json-config", "path", "service.name").path("output").asText().contains("ledger"));
        ctx(ish, h, OpNames.CONTEXT_PATCH, "key", "json-config", "path", "service.name", "content", "catalog", "author", "system");
        assertEquals("catalog", ctx(ish, h, OpNames.CONTEXT_GET, "key", "json-config").path("entry").path("value").path("service").path("name").asText());
        assertEquals(3L, ctx(ish, h, OpNames.CONTEXT_PATCH, "key", "json-config", "path", "service.name", "content", "default-author").path("revision").asLong());
        assertEquals("default-author", ctx(ish, h, OpNames.CONTEXT_GET, "key", "json-config").path("entry").path("value").path("service").path("name").asText());
      } finally {
        call(ish, OpNames.HANDLE_CLOSE, m("handle", h));
      }
    }
  }

  @Test
  void contextRevisionChecksRejectStaleWritesAndRootedFilesStayInsideTheStorageDirectory() throws Exception {
    Path root = Files.createTempDirectory("ish-context-files-").resolve("artifacts");
    try (var ish = IshClient.load()) {
      String storage = call(ish, OpNames.CONTEXT_STORAGE_CREATE, m("storage_dir", root.toString())).path("path").asText();
      String h = call(ish, OpNames.CONTEXT_CREATE, Map.of()).path("handle").asText();
      try {
        JsonNode tools = call(ish, OpNames.CONTEXT_AGENT_TOOLS,
            m("handle", h, "agent_name", "reviewer", "default_key", "document", "storage_dir", storage)).path("tools");
        assertEquals(9, tools.size());
        assertEquals("context.blackboard.action", tools.get(0).path("operation").asText());
        assertEquals("document", tools.get(0).path("base_payload").path("default_key").asText());
        ctx(ish, h, OpNames.CONTEXT_SET, "key", "document", "value", "shared document");

        assertEquals(1L, ctx(ish, h, OpNames.CONTEXT_SET, "key", "revisioned", "value", "value", "author", "system", "description", "", "expected_rev", 0).path("revision").asLong());
        assertThrows(IshException.class, () -> ctx(ish, h, OpNames.CONTEXT_SET, "key", "revisioned", "value", "stale", "author", "system", "expected_rev", 0));
        assertEquals(2L, ctx(ish, h, OpNames.CONTEXT_SET, "key", "revisioned", "value", "updated", "author", "system", "expected_rev", 1).path("revision").asLong());
        assertThrows(IshException.class, () -> ctx(ish, h, OpNames.CONTEXT_DELETE, "key", "revisioned", "expected_rev", 1));
        assertTrue(ctx(ish, h, OpNames.CONTEXT_DELETE, "key", "revisioned", "expected_rev", 2).path("deleted").asBoolean());

        assertEquals(1L, ctx(ish, h, OpNames.CONTEXT_SET, "key", "revisioned-lines", "value", "one\ntwo", "author", "system", "expected_rev", 0).path("revision").asLong());
        assertEquals(2L, ctx(ish, h, OpNames.CONTEXT_APPEND, "key", "revisioned-lines", "content", "three", "author", "system", "expected_rev", 1).path("revision").asLong());
        assertThrows(IshException.class, () -> ctx(ish, h, OpNames.CONTEXT_APPEND, "key", "revisioned-lines", "content", "stale", "author", "system", "expected_rev", 1));
        assertEquals(3L, ctx(ish, h, OpNames.CONTEXT_REPLACE_LINES, "key", "revisioned-lines", "start_line", 3, "end_line", 3,
            "replacement", "four", "author", "system", "expected_rev", 2).path("revision").asLong());
        assertThrows(IshException.class, () -> ctx(ish, h, OpNames.CONTEXT_REPLACE_LINES, "key", "revisioned-lines", "start_line", 1, "end_line", 1,
            "replacement", "stale", "author", "system", "expected_rev", 2));

        assertEquals(1L, ctx(ish, h, OpNames.CONTEXT_SET, "key", "revisioned-json", "value", Map.of("state", "draft"), "author", "system", "expected_rev", 0).path("revision").asLong());
        assertEquals(2L, ctx(ish, h, OpNames.CONTEXT_PATCH, "key", "revisioned-json", "path", "state", "content", "reviewed", "author", "system", "expected_rev", 1).path("revision").asLong());
        assertThrows(IshException.class, () -> ctx(ish, h, OpNames.CONTEXT_PATCH, "key", "revisioned-json", "path", "state", "content", "stale", "author", "system", "expected_rev", 1));
        assertEquals("reviewed", ctx(ish, h, OpNames.CONTEXT_GET, "key", "revisioned-json").path("entry").path("value").path("state").asText());

        ObjectNode action = tools.get(0).path("base_payload").deepCopy();
        action.put("action", "read");
        assertTrue(call(ish, OpNames.CONTEXT_BLACKBOARD_ACTION, action).path("output").asText().contains("shared document"));

        assertTrue(call(ish, OpNames.CONTEXT_CHECK_STORAGE_PATH, m("storage_dir", storage, "filename", "nested/result.txt"))
            .path("path").asText().replace('\\', '/').endsWith("nested/result.txt"));
        call(ish, OpNames.CONTEXT_FILE_WRITE, m("storage_dir", storage, "filename", "nested/result.txt", "content", "written by Rust"));
        assertEquals("written by Rust", call(ish, OpNames.CONTEXT_FILE_READ, m("storage_dir", storage, "filename", "nested/result.txt")).path("content").asText());
        assertEquals("written by Rust", Files.readString(Path.of(storage).resolve("nested/result.txt")));
        assertThrows(IshException.class, () -> call(ish, OpNames.CONTEXT_FILE_WRITE, m("storage_dir", storage, "filename", "../escape.txt", "content", "denied")));
        assertFalse(Files.exists(root.resolveSibling("escape.txt")));
      } finally {
        call(ish, OpNames.HANDLE_CLOSE, m("handle", h));
        deleteTree(root.getParent());
      }
    }
  }

  @Test
  void planNormalizesStepsAndCycleDetectorFlagsRepeatedCalls() {
    try (var ish = IshClient.load()) {
      String plan = call(ish, OpNames.PLAN_CREATE, Map.of()).path("handle").asText();
      String cycles = call(ish, OpNames.CYCLE_DETECTOR_CREATE, m("max_repeated_calls", 2, "window_size", 10)).path("handle").asText();
      try {
        List<Map<String, Object>> steps = List.of(
            m("step", "inspect", "description", "Inspect repository", "status", "in_progress", "details", "Read code"),
            m("task", "Verify behavior", "status", "invalid"));
        assertTrue(call(ish, OpNames.PLAN_UPDATE, m("handle", plan, "steps", steps)).path("markdown").asText().contains("Inspect"));
        assertTrue(call(ish, OpNames.PLAN_MARKDOWN, m("handle", plan)).path("markdown").asText().contains("Inspect"));
        JsonNode stored = call(ish, OpNames.PLAN_STEPS, m("handle", plan)).path("steps");
        assertEquals(2, stored.size());
        assertEquals("inspect", stored.get(0).path("id").asText());
        assertEquals("Inspect repository", stored.get(0).path("title").asText());
        assertEquals("in_progress", stored.get(0).path("status").asText());
        assertEquals("Read code", stored.get(0).path("notes").asText());
        assertEquals("2", stored.get(1).path("id").asText());
        assertEquals("Verify behavior", stored.get(1).path("title").asText());
        assertEquals("pending", stored.get(1).path("status").asText());
        assertTrue(stored.get(1).path("notes").isNull());
        JsonNode tool = call(ish, OpNames.PLAN_MARKDOWN, m("handle", plan)).path("tools").get(0);
        assertEquals("update_plan", tool.path("name").asText());
        assertEquals("plan.update", tool.path("operation").asText());
        assertFalse(tool.path("base_payload").path("handle").asText().isBlank());

        Map<String, Object> same = m("handle", cycles, "tool_name", "lookup", "payload_hash", "same");
        assertFalse(call(ish, OpNames.CYCLE_DETECTOR_RECORD, same).path("cycle").asBoolean());
        call(ish, OpNames.CYCLE_DETECTOR_RECORD, same);
        assertTrue(call(ish, OpNames.CYCLE_DETECTOR_RECORD, same).path("cycle").asBoolean());
      } finally {
        call(ish, OpNames.HANDLE_CLOSE, m("handle", plan));
        call(ish, OpNames.HANDLE_CLOSE, m("handle", cycles));
      }
    }
  }

  @Test
  void metricsSnapshotCountsRecordedCallsAndGuardrailsReportViolations() {
    try (var ish = IshClient.load()) {
      String metrics = call(ish, OpNames.METRICS_CREATE, Map.of()).path("handle").asText();
      String guardrails = call(ish, OpNames.GUARDRAIL_CREATE, m("denied_commands", List.of("rm -rf"), "blocked_keywords", List.of())).path("handle").asText();
      try {
        call(ish, OpNames.METRICS_RECORD_CALL, m("handle", metrics, "entity_type", "tool", "duration_ms", 2.5));
        call(ish, OpNames.METRICS_RECORD_ERROR, m("handle", metrics));
        assertEquals(1, call(ish, OpNames.METRICS_SNAPSHOT, m("handle", metrics)).path("calls").path("tool").asInt());
        JsonNode violation = call(ish, OpNames.GUARDRAIL_CHECK, m("handle", guardrails, "payload", "rm -rf /tmp/data")).path("violation");
        assertFalse(violation.isNull() || violation.isMissingNode());
        JsonNode clean = call(ish, OpNames.GUARDRAIL_CHECK, m("handle", guardrails, "payload", "ls /tmp/data")).path("violation");
        assertTrue(clean.isNull() || clean.isMissingNode());
      } finally {
        call(ish, OpNames.HANDLE_CLOSE, m("handle", metrics));
        call(ish, OpNames.HANDLE_CLOSE, m("handle", guardrails));
      }
    }
  }

  @Test
  void bm25IndexReturnsDocumentMetadataForMatchingQuery() {
    try (var ish = IshClient.load()) {
      String index = call(ish, OpNames.BM25_CREATE, Map.of()).path("handle").asText();
      try {
        call(ish, OpNames.BM25_ADD, m("handle", index, "text", "router deployment rollback steps", "metadata", Map.of("source", "runbook")));
        assertEquals("runbook", call(ish, OpNames.BM25_SEARCH, m("handle", index, "query", "deployment rollback"))
            .path("results").get(0).path("metadata").path("source").asText());
      } finally {
        call(ish, OpNames.HANDLE_CLOSE, m("handle", index));
      }
    }
  }

  @Test
  void contextCompactionPromptAssemblyAndCacheableTextAreRustOwned() {
    try (var ish = IshClient.load()) {
      List<Map<String, String>> conversation = List.of(Map.of("role", "user", "content", "first"),
          Map.of("role", "assistant", "content", "middle"), Map.of("role", "user", "content", "last"));
      JsonNode compacted = call(ish, OpNames.CONTEXT_COMPACT_MESSAGES, m("messages", conversation, "max_messages", 2, "keep_first", 1, "keep_last", 1));
      assertEquals(3, compacted.size());
      boolean marker = false;
      for (JsonNode message : compacted) marker |= message.path("content").asText().contains("Context Compaction");
      assertTrue(marker);

      String prompt = call(ish, OpNames.PROMPT_ASSEMBLE, m("base_instructions", "Base rules",
          "subagents", List.of(Map.of("name", "researcher", "description", "Find sources")),
          "context_projections", List.of(Map.of("key", "ticket", "value", "T-42")),
          "context_block", "Context tools available")).path("prompt").asText();
      assertTrue(prompt.contains("### Available Subagents"));
      assertTrue(prompt.contains("### Shared Context: `ticket`\nT-42"));
      assertTrue(prompt.endsWith("Context tools available"));
      assertEquals(call(ish, OpNames.PROMPT_ASSEMBLE, MAPPER.createObjectNode()).path("prompt").asText(),
          call(ish, OpNames.PROMPT_ASSEMBLE, m()).path("prompt").asText());

      JsonNode cacheable = call(ish, OpNames.MODEL_CACHEABLE_TEXT, m("content", "stable instructions")).path("block");
      assertEquals("text", cacheable.path("type").asText());
      assertEquals("stable instructions", cacheable.path("text").asText());
      assertEquals("ephemeral", cacheable.path("cache_control").path("type").asText());
    }
  }

  @Test
  void largeOutputIsOffloadedToDiskWithAPreview() throws Exception {
    Path directory = Files.createTempDirectory("ish-output-offload-");
    try (var ish = IshClient.load()) {
      assertTrue(call(ish, OpNames.CONTEXT_OFFLOAD_OUTPUT, m("output", "small", "max_bytes", 16, "directory", directory.toString(),
          "entity_name", "tool", "span_id", "small", "preview_chars", 8)).path("offloaded").isNull());
      JsonNode large = call(ish, OpNames.CONTEXT_OFFLOAD_OUTPUT, m("output", "x".repeat(2048), "max_bytes", 16, "directory", directory.toString(),
          "entity_name", "tool", "span_id", "large", "preview_chars", 8)).path("offloaded");
      assertTrue(large.isTextual());
      assertTrue(large.asText().contains("Output truncated: 2048 bytes"));
      assertTrue(large.asText().contains("Preview:\nxxxxxxxx"));
    } finally {
      deleteTree(directory);
    }
  }

  @Test
  void agentsMdMemoryAppendsGuidanceAndPitfalls() throws Exception {
    Path file = Files.createTempFile("ish-agents-memory-", ".md");
    try (var ish = IshClient.load()) {
      String memory = call(ish, OpNames.AGENTS_MD_CREATE, m("path", file.toString())).path("handle").asText();
      try {
        call(ish, OpNames.AGENTS_MD_APPEND, m("handle", memory, "content", "# Shared guidance"));
        call(ish, OpNames.AGENTS_MD_APPEND_PITFALL, m("handle", memory, "pitfall", "Do not skip validation", "context", "Deployment workflow"));
        String loaded = call(ish, OpNames.AGENTS_MD_LOAD, m("handle", memory)).path("content").asText();
        assertTrue(loaded.contains("Shared guidance"));
        assertTrue(loaded.contains("Do not skip validation"));
        assertTrue(Files.readString(file).contains("Do not skip validation"));
      } finally {
        call(ish, OpNames.HANDLE_CLOSE, m("handle", memory));
      }
    } finally {
      Files.deleteIfExists(file);
    }
  }

  private static List<Integer> unsigned(byte[] bytes) {
    List<Integer> values = new ArrayList<>();
    for (byte value : bytes) values.add(Byte.toUnsignedInt(value));
    return values;
  }

  private static byte[] bytesOf(JsonNode array) {
    byte[] out = new byte[array.size()];
    for (int i = 0; i < out.length; i++) out[i] = (byte) array.get(i).asInt();
    return out;
  }

  @Test
  void objectAndBlobTablesRoundTripBinaryAndTextData() {
    try (var ish = IshClient.load()) {
      String objects = call(ish, OpNames.DATA_OBJECT_CREATE, Map.of()).path("handle").asText();
      String blobs = call(ish, OpNames.DATA_BLOB_CREATE, Map.of()).path("handle").asText();
      try {
        byte[] raw = {0, 127, (byte) 255, 10};
        String objectRef = call(ish, OpNames.DATA_OBJECT_STORE, m("handle", objects, "bytes", unsigned(raw))).path("reference").asText();
        assertArrayEquals(raw, bytesOf(call(ish, OpNames.DATA_OBJECT_GET, m("handle", objects, "reference", objectRef)).path("bytes")));

        JsonNode stored = call(ish, OpNames.DATA_BLOB_STORE, m("handle", blobs, "text", "shared blob", "mime_type", "text/plain", "filename", "sample.txt"));
        String ref = stored.path("reference").asText();
        assertEquals("shared blob", new String(bytesOf(call(ish, OpNames.DATA_BLOB_GET, m("handle", blobs, "reference", ref)).path("bytes")), StandardCharsets.UTF_8));
        assertEquals("sample.txt", call(ish, OpNames.DATA_BLOB_METADATA, m("handle", blobs, "reference", ref)).path("metadata").path("filename").asText());

        Map<String, Object> noMime = m("handle", blobs, "text", "default MIME text");
        noMime.put("mime_type", null);
        String defaultRef = call(ish, OpNames.DATA_BLOB_STORE, noMime).path("reference").asText();
        assertEquals("application/octet-stream",
            call(ish, OpNames.DATA_BLOB_METADATA, m("handle", blobs, "reference", defaultRef)).path("metadata").path("mime_type").asText());
      } finally {
        call(ish, OpNames.HANDLE_CLOSE, m("handle", objects));
        call(ish, OpNames.HANDLE_CLOSE, m("handle", blobs));
      }
    }
  }

  @Test
  void lwwScratchpadResolvesConflictsByTimestampThenNodeId() {
    try (var ish = IshClient.load()) {
      String pad = call(ish, OpNames.SCRATCHPAD_CREATE, m("node_id", "test-node")).path("handle").asText();
      try {
        call(ish, OpNames.SCRATCHPAD_SET, m("handle", pad, "key", "status", "value", Map.of("phase", "build"), "timestamp", 10));
        assertEquals("build", call(ish, OpNames.SCRATCHPAD_GET, m("handle", pad, "key", "status")).path("value").path("phase").asText());
        assertEquals(1, merge(ish, pad, "test", 11, "node-b"));
        assertEquals("test", phase(ish, pad));
        assertEquals(0, merge(ish, pad, "stale", 9, "node-z"));
        assertEquals("test", phase(ish, pad));
        assertEquals(1, merge(ish, pad, "tie-winner", 11, "node-z"));
        assertEquals(0, merge(ish, pad, "tie-loser", 11, "node-a"));
        assertEquals("tie-winner", phase(ish, pad));
      } finally {
        call(ish, OpNames.HANDLE_CLOSE, m("handle", pad));
      }
    }
  }

  private static int merge(IshClient ish, String pad, String phase, int timestamp, String node) {
    return call(ish, OpNames.SCRATCHPAD_MERGE, m("handle", pad, "entries",
        Map.of("status", Map.of("value", Map.of("phase", phase), "timestamp", timestamp, "node_id", node)))).path("merged").asInt();
  }

  private static String phase(IshClient ish, String pad) {
    return call(ish, OpNames.SCRATCHPAD_GET, m("handle", pad, "key", "status")).path("value").path("phase").asText();
  }
}
