package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import org.junit.jupiter.api.Test;

/** Ports of the mailbox / events / jobs / workflow / scratchpad / data-table / plan / prompt slices of the old shared-operations
 * test, issued through the Rust operations the old hand-written classes forwarded to. */
class PortDRuntimeStoresTest {
  private static final ObjectMapper MAPPER = new ObjectMapper();

  /** Builds a payload from alternating key/value pairs. */
  private static ObjectNode payload(Object... keyValues) {
    Map<String, Object> map = new LinkedHashMap<>();
    for (int i = 0; i < keyValues.length; i += 2) map.put((String) keyValues[i], keyValues[i + 1]);
    return MAPPER.valueToTree(map);
  }

  private static String create(IshClient ish, String op, Object... keyValues) {
    return ish.invoke(op, payload(keyValues)).path("handle").asText();
  }

  @Test
  void asyncJobLifecycleIsServedByRustTest() {
    try (var ish = IshClient.load()) {
      String handle = create(ish, "async_jobs.create");
      JsonNode job = ish.invoke("async_jobs.launch", payload("handle", handle, "subagent_name", "reviewer", "prompt", "Inspect the change")).path("job");
      assertEquals("running", job.path("status").asText());
      assertEquals("completed", ish.invoke("async_jobs.complete",
          payload("handle", handle, "job_id", job.path("job_id").asText(), "result", "Looks good")).path("job").path("status").asText());
    }
  }

  @Test
  void durableWorkflowStepsAreExecutedAndKeyedByRustTest() {
    try (var ish = IshClient.load()) {
      String handle = create(ish, "persistence.create", "mode", "Memory");
      JsonNode input = payload("text", "shared workflow");
      JsonNode step = ish.invoke("workflow.run_step", payload("handle", handle, "workflow_id", "hash-check", "step_name", "hash",
          "operation", "crypto.sha256", "input", input));
      assertEquals("completed", step.path("status").asText());
      assertEquals(64, step.path("output").path("sha256").asText().length());
      assertEquals(1, steps(ish, handle).size());
      ish.invoke("workflow.run_step", payload("handle", handle, "workflow_id", "hash-check", "step_name", "hash-repeat",
          "operation", "crypto.sha256", "input", input, "position", 1));
      ish.invoke("workflow.run_step", payload("handle", handle, "workflow_id", "hash-check", "step_name", "hash-repeat",
          "operation", "crypto.sha256", "input", input, "position", 2));
      JsonNode steps = steps(ish, handle);
      assertEquals(3, steps.size());
      assertNotEquals(steps.get(1).path("step_key").asText(), steps.get(2).path("step_key").asText());
    }
  }

  private static JsonNode steps(IshClient ish, String handle) {
    return ish.invoke("persistence.workflow.steps", payload("handle", handle, "workflow_id", "hash-check")).path("steps");
  }

  @Test
  void eventBusPublishPollAndMqttTopicGrammarAreServedByRustTest() {
    try (var ish = IshClient.load()) {
      String bus = create(ish, "events.create");
      String subscription = ish.invoke("events.subscribe", payload("handle", bus, "pattern", "task.*")).path("subscription").asText();
      assertEquals("task.done", ish.invoke("events.publish",
          payload("handle", bus, "topic", "task.done", "payload", payload("ok", true), "source", "worker")).path("event").path("topic").asText());
      assertEquals(1, ish.invoke("events.poll", payload("handle", bus, "subscription", subscription, "limit", 10)).path("messages").size());
      assertTrue(ish.invoke("events.unsubscribe", payload("handle", bus, "subscription", subscription)).path("unsubscribed").asBoolean());

      String mqtt = create(ish, "events.create", "grammar", "mqtt");
      String mqttSubscription = ish.invoke("events.subscribe", payload("handle", mqtt, "pattern", "sensor.+")).path("subscription").asText();
      ish.invoke("events.publish", payload("handle", mqtt, "topic", "sensor.cpu", "payload", payload("value", 90)));
      ish.invoke("events.publish", payload("handle", mqtt, "topic", "sensor.server.cpu", "payload", payload("value", 95)));
      JsonNode messages = ish.invoke("events.poll", payload("handle", mqtt, "subscription", mqttSubscription, "limit", 10)).path("messages");
      assertEquals(1, messages.size());
      assertEquals("{\"value\":90}", messages.get(0).asText());
    }
  }

  @Test
  void boundedMailboxSendPopAndStatsAreServedByRustTest() {
    try (var ish = IshClient.load()) {
      String mailbox = create(ish, "events.mailbox.create");
      assertEquals(1, ish.invoke("events.mailbox.send", payload("handle", mailbox, "topic", "telemetry", "payload", payload("value", 1))).path("sequence").asInt());
      assertEquals("telemetry", ish.invoke("events.mailbox.pop", payload("handle", mailbox)).path("message").path("topic").asText());
      assertEquals(0, ish.invoke("events.mailbox.stats", payload("handle", mailbox)).path("len").asInt());
    }
  }

  @Test
  void durableMailboxClaimAndAckAreServedByRustTest() throws Exception {
    Path directory = Files.createTempDirectory("ish-durable-mailbox-");
    Path path = directory.resolve("mailbox.sqlite");
    try (var ish = IshClient.load()) {
      String mailbox = create(ish, "events.durable_mailbox.open", "path", path.toString());
      long sequence = ish.invoke("events.durable_mailbox.send",
          payload("handle", mailbox, "topic", "jobs.review", "payload", payload("task", "inspect"))).path("sequence").asLong();
      JsonNode claim = ish.invoke("events.durable_mailbox.claim", payload("handle", mailbox)).path("claim");
      assertEquals(sequence, claim.path("message").path("seq").asLong(), claim.toString());
      assertTrue(ish.invoke("events.durable_mailbox.ack",
          payload("handle", mailbox, "seq", sequence, "lease_token", claim.path("lease_token").asText())).path("acknowledged").asBoolean());
      assertEquals(0, ish.invoke("events.durable_mailbox.stats", payload("handle", mailbox)).path("len").asInt());
      ish.invoke("events.durable_mailbox.close", payload("handle", mailbox));
    } finally {
      Files.deleteIfExists(path);
      Files.deleteIfExists(directory);
    }
  }

  @Test
  void lwwScratchpadMergeKeepsTheLatestWriterAndBreaksTiesByNodeIdTest() {
    try (var ish = IshClient.load()) {
      String pad = create(ish, "scratchpad.create", "node_id", "test-node");
      ish.invoke("scratchpad.set", payload("handle", pad, "key", "status", "value", payload("phase", "build"), "timestamp", 10));
      assertEquals("build", get(ish, pad).path("phase").asText());
      assertEquals(1, merge(ish, pad, payload("phase", "test"), 11, "node-b"));
      assertEquals("test", get(ish, pad).path("phase").asText());
      assertEquals(0, merge(ish, pad, payload("phase", "stale"), 9, "node-z"));
      assertEquals("test", get(ish, pad).path("phase").asText());
      assertEquals(1, merge(ish, pad, payload("phase", "tie-winner"), 11, "node-z"));
      assertEquals(0, merge(ish, pad, payload("phase", "tie-loser"), 11, "node-a"));
      assertEquals("tie-winner", get(ish, pad).path("phase").asText());
    }
  }

  private static JsonNode get(IshClient ish, String pad) {
    return ish.invoke("scratchpad.get", payload("handle", pad, "key", "status")).path("value");
  }

  private static int merge(IshClient ish, String pad, JsonNode value, int timestamp, String nodeId) {
    return ish.invoke("scratchpad.merge", payload("handle", pad,
        "entries", payload("status", payload("value", value, "timestamp", timestamp, "node_id", nodeId)))).path("merged").asInt();
  }

  @Test
  void dataObjectAndBlobTablesRoundTripBytesThroughRustTest() {
    try (var ish = IshClient.load()) {
      String objects = create(ish, "data.object.create");
      List<Integer> raw = List.of(0, 127, 255, 10);
      String objectRef = ish.invoke("data.object.store", payload("handle", objects, "bytes", raw)).path("reference").asText();
      JsonNode stored = ish.invoke("data.object.get", payload("handle", objects, "reference", objectRef)).path("bytes");
      List<Integer> back = new ArrayList<>();
      stored.forEach(value -> back.add(value.asInt() & 0xff));
      assertEquals(raw, back);

      String blobs = create(ish, "data.blob.create");
      String reference = ish.invoke("data.blob.store",
          payload("handle", blobs, "text", "shared blob", "mime_type", "text/plain", "filename", "sample.txt")).path("reference").asText();
      assertEquals("sample.txt", ish.invoke("data.blob.metadata", payload("handle", blobs, "reference", reference)).path("metadata").path("filename").asText());
      byte[] blob = toBytes(ish.invoke("data.blob.get", payload("handle", blobs, "reference", reference)).path("bytes"));
      assertEquals("shared blob", new String(blob, StandardCharsets.UTF_8));
      String defaultMime = ish.invoke("data.blob.store", payload("handle", blobs, "text", "default MIME text")).path("reference").asText();
      assertEquals("application/octet-stream", ish.invoke("data.blob.metadata", payload("handle", blobs, "reference", defaultMime)).path("metadata").path("mime_type").asText());
    }
  }

  private static byte[] toBytes(JsonNode array) {
    byte[] out = new byte[array.size()];
    for (int i = 0; i < out.length; i++) out[i] = (byte) array.get(i).asInt();
    return out;
  }

  @Test
  void planCycleDetectorMetricsAndGuardrailsAreServedByRustTest() {
    try (var ish = IshClient.load()) {
      String plan = create(ish, "plan.create");
      var step = payload("step", "inspect", "description", "Inspect repository", "status", "in_progress", "details", "Read code");
      var invalid = payload("task", "Verify behavior", "status", "invalid");
      String markdown = ish.invoke("plan.update", payload("handle", plan, "steps", List.of(step, invalid))).path("markdown").asText();
      assertTrue(markdown.contains("Inspect"));
      assertTrue(ish.invoke("plan.markdown", payload("handle", plan)).path("markdown").asText().contains("Inspect"));
      JsonNode steps = ish.invoke("plan.steps", payload("handle", plan)).path("steps");
      assertEquals("inspect", steps.get(0).path("id").asText());
      assertEquals("Inspect repository", steps.get(0).path("title").asText());
      assertEquals("in_progress", steps.get(0).path("status").asText());
      assertEquals("Read code", steps.get(0).path("notes").asText());
      assertEquals("2", steps.get(1).path("id").asText());
      assertEquals("Verify behavior", steps.get(1).path("title").asText());
      assertEquals("pending", steps.get(1).path("status").asText());
      assertTrue(steps.get(1).path("notes").isNull());

      String cycles = create(ish, "cycle_detector.create", "max_repeated_calls", 2, "window_size", 10);
      assertFalse(record(ish, cycles).path("cycle").asBoolean());
      record(ish, cycles);
      assertTrue(record(ish, cycles).path("cycle").asBoolean());

      String metrics = create(ish, "metrics.create");
      ish.invoke("metrics.record_call", payload("handle", metrics, "entity_type", "tool", "duration_ms", 2.5));
      ish.invoke("metrics.record_error", payload("handle", metrics));
      assertEquals(1, ish.invoke("metrics.snapshot", payload("handle", metrics)).path("calls").path("tool").asInt());

      String guardrails = create(ish, "guardrail.create", "denied_commands", List.of("rm -rf"), "blocked_keywords", List.of());
      assertFalse(ish.invoke("guardrail.check", payload("handle", guardrails, "payload", "rm -rf /tmp/data")).path("violation").isNull());
    }
  }

  private static JsonNode record(IshClient ish, String handle) {
    return ish.invoke("cycle_detector.record", payload("handle", handle, "tool_name", "lookup", "payload_hash", "same"));
  }

  @Test
  void bm25IndexSearchReturnsMetadataFromRustTest() {
    try (var ish = IshClient.load()) {
      String index = create(ish, "bm25.create");
      ish.invoke("bm25.add", payload("handle", index, "text", "router deployment rollback steps", "metadata", payload("source", "runbook")));
      JsonNode results = ish.invoke("bm25.search", payload("handle", index, "query", "deployment rollback"));
      assertEquals("runbook", results.path("results").get(0).path("metadata").path("source").asText(), results.toString());
    }
  }

  @Test
  void contextCompactionPromptAssemblyAndCacheMarkersAreServedByRustTest() {
    try (var ish = IshClient.load()) {
      var conversation = List.of(payload("role", "user", "content", "first"), payload("role", "assistant", "content", "middle"),
          payload("role", "user", "content", "last"));
      JsonNode compacted = ish.invoke("context.compact_messages", payload("messages", conversation, "max_messages", 2, "keep_first", 1, "keep_last", 1));
      JsonNode messages = compacted;
      assertEquals(3, messages.size(), compacted.toString());
      boolean marker = false;
      for (JsonNode message : messages) marker |= message.path("content").asText().contains("Context Compaction");
      assertTrue(marker);

      String prompt = ish.invoke("prompt.assemble", payload("base_instructions", "Base rules",
          "subagents", List.of(payload("name", "researcher", "description", "Find sources")),
          "context_projections", List.of(payload("key", "ticket", "value", "T-42")),
          "context_block", "Context tools available")).path("prompt").asText();
      assertTrue(prompt.contains("### Available Subagents"), prompt);
      assertTrue(prompt.contains("### Shared Context: `ticket`\nT-42"), prompt);
      assertTrue(prompt.endsWith("Context tools available"), prompt);

      JsonNode cacheable = ish.invoke("model.cacheable_text", payload("content", "stable instructions")).path("block");
      assertEquals("text", cacheable.path("type").asText());
      assertEquals("stable instructions", cacheable.path("text").asText());
      assertEquals("ephemeral", cacheable.path("cache_control").path("type").asText());
    }
  }

  @Test
  void contextOffloadOperationOffloadsOnlyOversizedOutputTest() throws Exception {
    Path directory = Files.createTempDirectory("ish-output-offload-");
    try (var ish = IshClient.load()) {
      JsonNode small = ish.invoke("context.offload_output", payload("output", "small", "max_bytes", 16, "offload_dir", directory.toString(),
          "entity_name", "tool", "span_id", "small", "preview_chars", 8)).path("offloaded");
      assertTrue(small.isNull() || small.isMissingNode(), small.toString());
      String large = ish.invoke("context.offload_output", payload("output", "x".repeat(2048), "max_bytes", 16, "offload_dir", directory.toString(),
          "entity_name", "tool", "span_id", "large", "preview_chars", 8)).path("offloaded").asText();
      assertTrue(large.contains("Output truncated: 2048 bytes"), large);
      assertTrue(large.contains("Preview:\nxxxxxxxx"), large);
    } finally {
      try (var files = Files.walk(directory)) {
        files.sorted(java.util.Comparator.reverseOrder()).forEach(path -> path.toFile().delete());
      }
    }
  }

  @Test
  void agentsMdMemoryAppendsGuidanceAndPitfallsThroughRustTest() throws Exception {
    Path file = Files.createTempFile("ish-agents-memory-", ".md");
    try (var ish = IshClient.load()) {
      String memory = create(ish, "agents_md.create", "path", file.toString());
      ish.invoke("agents_md.append", payload("handle", memory, "content", "# Shared guidance"));
      ish.invoke("agents_md.append_pitfall", payload("handle", memory, "pitfall", "Do not skip validation", "context", "Deployment workflow"));
      String loaded = ish.invoke("agents_md.load", payload("handle", memory)).path("content").asText();
      assertTrue(loaded.contains("Shared guidance"), loaded);
      assertTrue(loaded.contains("Do not skip validation"), loaded);
    } finally {
      Files.deleteIfExists(file);
    }
  }
}
