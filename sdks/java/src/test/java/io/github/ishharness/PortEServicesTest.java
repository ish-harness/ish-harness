package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import org.junit.jupiter.api.Test;

/** Ported from IshClientTest.skillCatalogUsesRustSharedOperationsWhenNativeLibraryIsConfigured: skills, memory, async jobs,
 * durable workflow steps, event bus and mailboxes, called through the generated operations. */
class PortEServicesTest {
  private static final ObjectMapper MAPPER = new ObjectMapper();

  private static JsonNode call(IshClient ish, String op, Object payload) {
    return ish.invoke(op, MAPPER.valueToTree(payload));
  }

  private static Map<String, Object> m(Object... kv) {
    Map<String, Object> map = new LinkedHashMap<>();
    for (int i = 0; i < kv.length; i += 2) map.put((String) kv[i], kv[i + 1]);
    return map;
  }

  private static List<String> texts(JsonNode array) {
    List<String> out = new ArrayList<>();
    array.forEach(item -> out.add(item.asText()));
    return out;
  }

  private static void register(IshClient ish, String handle, String name, String description, String content) {
    call(ish, OpNames.SKILLS_REGISTER, m("handle", handle, "name", name, "description", description, "content", content));
  }

  @Test
  void skillCatalogRegistersSearchesAndFormatsPrompts() {
    try (var ish = new IshClient()) {
      String catalog = call(ish, OpNames.SKILLS_CREATE, Map.of()).path("handle").asText();
      try {
        register(ish, catalog, "incident-review", "Review an incident", "Check the timeline and evidence.");
        assertEquals("Check the timeline and evidence.",
            call(ish, OpNames.SKILLS_GET, m("handle", catalog, "name", "incident-review")).path("content").asText());
        assertEquals("incident-review",
            call(ish, OpNames.SKILLS_SEARCH, m("handle", catalog, "query", "incident")).path("skills").get(0).asText());
        assertTrue(call(ish, OpNames.SKILLS_PROMPT, m("handle", catalog)).path("prompt").asText().contains("incident-review"));
        assertEquals("## Available Skills (use `read_skill(name)`)\n- `incident-review`: Review an incident",
            call(ish, OpNames.SKILLS_PROMPT, m("handle", catalog, "max_items", 40, "catalog_format", "compact")).path("prompt").asText());
        assertThrows(IshException.class,
            () -> call(ish, OpNames.SKILLS_PROMPT, m("handle", catalog, "max_items", 40, "catalog_format", "unknown")));
        assertEquals("Steps",
            call(ish, OpNames.SKILLS_PARSE_MARKDOWN,
                m("content", "---\nname: incident-review\ndescription: Review an incident\n---\nSteps")).path("body").asText());
      } finally {
        call(ish, OpNames.HANDLE_CLOSE, m("handle", catalog));
      }
    }
  }

  @Test
  void skillReferenceFilesDefaultToTheReferencesSubdirectory() throws Exception {
    Path root = Files.createTempDirectory("ish-skill-references-");
    Path file = Files.createDirectories(root.resolve("references")).resolve("details.md");
    try (var ish = new IshClient()) {
      Files.writeString(file, "Reference details");
      JsonNode defaulted = call(ish, OpNames.SKILLS_LIST_FILES, m("skill_dir", root.toString()));
      JsonNode explicit = call(ish, OpNames.SKILLS_LIST_FILES, m("skill_dir", root.toString(), "subdir", "references"));
      assertEquals(explicit.path("files"), defaulted.path("files"));
      assertTrue(texts(defaulted.path("files")).stream().anyMatch(path -> path.endsWith("details.md")));
    } finally {
      Files.deleteIfExists(file);
      Files.deleteIfExists(file.getParent());
      Files.deleteIfExists(root);
    }
  }

  @Test
  void skillActivationTransitionsApplyLruCapacityInRust() {
    try (var ish = new IshClient()) {
      String catalog = call(ish, OpNames.SKILLS_CREATE, Map.of()).path("handle").asText();
      try {
        register(ish, catalog, "incident-review", "Review an incident", "Check the timeline and evidence.");
        JsonNode stateless = call(ish, OpNames.SKILLS_ACTIVATE_STATELESS,
            m("handle", catalog, "name", "incident-review", "active_skills", List.of("legacy"), "max_active", 1));
        assertEquals("Review an incident", stateless.path("description").asText());
        assertEquals("Check the timeline and evidence.", stateless.path("content").asText());
        assertEquals(List.of("incident-review"), texts(stateless.path("active_skills")));
        assertEquals(List.of("legacy"), texts(stateless.path("evicted")));

        JsonNode activation = call(ish, OpNames.SKILLS_ACTIVATION_TRANSITION,
            m("active_skills", List.of("alpha", "beta"), "skill_name", "gamma", "max_active", 2));
        assertEquals(List.of("beta", "gamma"), texts(activation.path("active_skills")));
        assertEquals(List.of("alpha"), texts(activation.path("evicted")));
        JsonNode deactivation = call(ish, OpNames.SKILLS_ACTIVATION_TRANSITION,
            m("action", "deactivate", "active_skills", texts(activation.path("active_skills")), "skill_name", "beta"));
        assertEquals(List.of("gamma"), texts(deactivation.path("active_skills")));
        assertEquals(List.of(), texts(deactivation.path("evicted")));

        assertEquals("skills.activate", call(ish, OpNames.SKILLS_AGENT_TOOLS, m("handle", catalog, "max_active", 1))
            .path("tools").get(2).path("operation").asText());

        JsonNode current = call(ish, OpNames.SKILLS_ACTIVATE, m("handle", catalog, "name", "incident-review", "max_active", 1));
        assertEquals(List.of("incident-review"), texts(current.path("active_skills")));
        register(ish, catalog, "deployment", "Deploy safely", "Use a rollback plan.");
        current = call(ish, OpNames.SKILLS_ACTIVATE, m("handle", catalog, "name", "deployment", "max_active", 1));
        assertEquals(List.of("deployment"), texts(current.path("active_skills")));
        assertEquals(List.of("incident-review"), texts(current.path("evicted")));
        assertEquals(List.of("deployment"), texts(call(ish, OpNames.SKILLS_ACTIVE, m("handle", catalog)).path("active_skills")));
        assertEquals(List.of(), texts(call(ish, OpNames.SKILLS_DEACTIVATE, m("handle", catalog, "name", "deployment")).path("active_skills")));
      } finally {
        call(ish, OpNames.HANDLE_CLOSE, m("handle", catalog));
      }
    }
  }

  @Test
  void skillSearchPathLoadsSkillManifestFromDisk() throws Exception {
    Path root = Files.createTempDirectory("ish-skills-");
    Path manifest = Files.createDirectories(root.resolve("deployment")).resolve("SKILL.md");
    try (var ish = new IshClient()) {
      String catalog = call(ish, OpNames.SKILLS_CREATE, Map.of()).path("handle").asText();
      try {
        Files.writeString(manifest, "---\nname: deployment\ndescription: Release safety checks\n---\nVerify the rollback plan.");
        JsonNode loaded = call(ish, OpNames.SKILLS_ADD_SEARCH_PATH, m("handle", catalog, "path", root.toString()));
        assertEquals(List.of("deployment"), texts(loaded.path("loaded")));
        assertTrue(loaded.path("diagnostics").isEmpty());
        assertEquals("Verify the rollback plan.",
            call(ish, OpNames.SKILLS_GET, m("handle", catalog, "name", "deployment")).path("content").asText());
        assertTrue(call(ish, OpNames.SKILLS_REMOVE, m("handle", catalog, "name", "deployment")).path("removed").asBoolean());
        assertTrue(call(ish, OpNames.SKILLS_GET, m("handle", catalog, "name", "deployment")).path("content").isNull());
      } finally {
        call(ish, OpNames.HANDLE_CLOSE, m("handle", catalog));
        Files.deleteIfExists(manifest);
        Files.deleteIfExists(manifest.getParent());
        Files.deleteIfExists(root);
      }
    }
  }

  @Test
  void skillCatalogAttachedToAgentRequestExposesRustPlannedTools() {
    try (var ish = new IshClient()) {
      String catalog = call(ish, OpNames.SKILLS_CREATE, Map.of()).path("handle").asText();
      try {
        register(ish, catalog, "incident-review", "Review an incident", "Check the timeline and evidence.");
        var request = new IshClient.AgentRequest("mock", "Use catalog tools", "Find the release skill")
            .skillCatalogHandle(catalog).maxActiveSkills(1);
        assertEquals(catalog, request.toJson().path("skill_catalog_handle").asText());
        assertEquals(1, request.toJson().path("max_active_skills").asInt());
        assertTrue(request.toJson().path("tools").isMissingNode());
        var run = MockModelSupport.run(ish, request, turn -> MockModelSupport.finalAnswer("done"));
        List<String> expected = new ArrayList<>();
        call(ish, OpNames.SKILLS_AGENT_TOOLS, m("handle", catalog, "max_active", 1)).path("tools")
            .forEach(tool -> expected.add(tool.path("name").asText()));
        expected.sort(String::compareTo);
        assertEquals(expected, run.toolNames(0));
        assertFalse(expected.isEmpty());
      } finally {
        call(ish, OpNames.HANDLE_CLOSE, m("handle", catalog));
      }
    }
  }

  @Test
  void memoryStoreRecallsSearchesAndExposesAgentTools() {
    try (var ish = new IshClient()) {
      String memory = call(ish, OpNames.MEMORY_CREATE, Map.of()).path("handle").asText();
      try {
        call(ish, OpNames.MEMORY_STORE, m("handle", memory, "key", "crimson-router",
            "content", "Preserve the crimson router configuration.", "scope", "ops"));
        assertEquals("Preserve the crimson router configuration.",
            call(ish, OpNames.MEMORY_GET, m("handle", memory, "key", "crimson-router", "scope", "ops")).path("value").asText());
        assertEquals("crimson-router",
            call(ish, OpNames.MEMORY_SEARCH, m("handle", memory, "query", "crimson-router", "scope", "ops"))
                .path("results").get(0).path("key").asText());
        assertEquals("[OPS] crimson-router: Preserve the crimson router configuration.",
            call(ish, OpNames.MEMORY_RECALL, m("handle", memory, "query", "crimson-router", "scope", "ops")).path("text").asText());
        assertTrue(call(ish, OpNames.MEMORY_PROMPT, m("handle", memory)).path("prompt_block").asText().contains("recall_memory"));
        JsonNode tools = call(ish, OpNames.MEMORY_AGENT_TOOLS, m("handle", memory)).path("tools");
        assertEquals("memory.recall", tools.get(0).path("operation").asText());
        assertEquals("text", tools.get(0).path("result_text_field").asText());
        assertEquals("memory.store", tools.get(1).path("operation").asText());
        // The descriptors Rust returns are accepted by the generated request builder unchanged.
        var request = new IshClient.AgentRequest("mock", "Use memory tools", "Recall the router");
        request.addTools(IshClient.Tool.fromDescriptors(IshJson.MAPPER.valueToTree(tools)));
        assertEquals("memory.recall", request.toJson().path("tools").get(0).path("operation").asText());
        call(ish, OpNames.MEMORY_CLEAR, m("handle", memory));
        assertTrue(call(ish, OpNames.MEMORY_GET, m("handle", memory, "key", "crimson-router", "scope", "ops")).path("value").isNull());
      } finally {
        call(ish, OpNames.HANDLE_CLOSE, m("handle", memory));
      }
    }
  }

  @Test
  void asyncJobStoreLaunchesAndCompletesJobs() {
    try (var ish = new IshClient()) {
      String jobs = call(ish, OpNames.ASYNC_JOBS_CREATE, Map.of()).path("handle").asText();
      try {
        JsonNode job = call(ish, OpNames.ASYNC_JOBS_LAUNCH, m("handle", jobs, "subagent_name", "reviewer", "prompt", "Inspect the change")).path("job");
        assertEquals("running", job.path("status").asText());
        assertEquals("completed", call(ish, OpNames.ASYNC_JOBS_COMPLETE,
            m("handle", jobs, "job_id", job.path("job_id").asText(), "result", "Looks good")).path("job").path("status").asText());
      } finally {
        call(ish, OpNames.HANDLE_CLOSE, m("handle", jobs));
      }
    }
  }

  @Test
  void durableWorkflowStepsAreHashedAndRepeatedStepsGetDistinctKeys() {
    try (var ish = new IshClient()) {
      String persistence = call(ish, OpNames.PERSISTENCE_CREATE, Map.of()).path("handle").asText();
      try {
        Map<String, Object> input = Map.of("text", "shared workflow");
        JsonNode step = call(ish, OpNames.WORKFLOW_RUN_STEP, m("handle", persistence, "workflow_id", "hash-check",
            "step_name", "hash", "operation", "crypto.sha256", "input", input));
        assertEquals("completed", step.path("status").asText());
        assertEquals(64, step.path("output").path("sha256").asText().length());
        assertEquals(1, call(ish, OpNames.PERSISTENCE_WORKFLOW_STEPS, m("handle", persistence, "workflow_id", "hash-check")).path("steps").size());
        for (int position = 1; position <= 2; position++)
          call(ish, OpNames.WORKFLOW_RUN_STEP, m("handle", persistence, "workflow_id", "hash-check", "step_name", "hash-repeat",
              "operation", "crypto.sha256", "input", input, "position", position));
        JsonNode steps = call(ish, OpNames.PERSISTENCE_WORKFLOW_STEPS, m("handle", persistence, "workflow_id", "hash-check")).path("steps");
        assertEquals(3, steps.size());
        assertNotEquals(steps.get(1).path("step_key").asText(), steps.get(2).path("step_key").asText());
      } finally {
        call(ish, OpNames.HANDLE_CLOSE, m("handle", persistence));
      }
    }
  }

  @Test
  void eventBusPublishesPollsAndUnsubscribes() {
    try (var ish = new IshClient()) {
      String events = call(ish, OpNames.EVENTS_CREATE, Map.of()).path("handle").asText();
      try {
        String subscription = call(ish, OpNames.EVENTS_SUBSCRIBE, m("handle", events, "pattern", "task.*")).path("subscription").asText();
        assertEquals("task.done", call(ish, OpNames.EVENTS_PUBLISH,
            m("handle", events, "topic", "task.done", "payload", Map.of("ok", true), "source", "worker")).path("event").path("topic").asText());
        assertEquals(1, call(ish, OpNames.EVENTS_POLL, m("subscription", subscription, "limit", 10)).path("messages").size());
        assertTrue(call(ish, OpNames.EVENTS_UNSUBSCRIBE, m("subscription", subscription)).path("unsubscribed").asBoolean());
      } finally {
        call(ish, OpNames.HANDLE_CLOSE, m("handle", events));
      }
    }
  }

  @Test
  void mqttEventBusMatchesSingleLevelWildcardOnly() {
    try (var ish = new IshClient()) {
      String events = call(ish, OpNames.EVENTS_CREATE, m("grammar", "mqtt")).path("handle").asText();
      try {
        String subscription = call(ish, OpNames.EVENTS_SUBSCRIBE, m("handle", events, "pattern", "sensor.+")).path("subscription").asText();
        call(ish, OpNames.EVENTS_PUBLISH, m("handle", events, "topic", "sensor.cpu", "payload", Map.of("value", 90)));
        call(ish, OpNames.EVENTS_PUBLISH, m("handle", events, "topic", "sensor.server.cpu", "payload", Map.of("value", 95)));
        JsonNode messages = call(ish, OpNames.EVENTS_POLL, m("subscription", subscription, "limit", 10)).path("messages");
        assertEquals(1, messages.size());
        assertEquals("{\"value\":90}", messages.get(0).asText());
        assertTrue(call(ish, OpNames.EVENTS_UNSUBSCRIBE, m("subscription", subscription)).path("unsubscribed").asBoolean());
      } finally {
        call(ish, OpNames.HANDLE_CLOSE, m("handle", events));
      }
    }
  }

  @Test
  void boundedMailboxSendsPopsAndReportsStats() {
    try (var ish = new IshClient()) {
      String mailbox = call(ish, OpNames.EVENTS_MAILBOX_CREATE, Map.of()).path("handle").asText();
      try {
        assertEquals(1, call(ish, OpNames.EVENTS_MAILBOX_SEND,
            m("handle", mailbox, "topic", "telemetry", "payload", Map.of("value", 1))).path("sequence").asLong());
        assertEquals("telemetry", call(ish, OpNames.EVENTS_MAILBOX_POP, m("handle", mailbox)).path("message").path("topic").asText());
        assertEquals(0, call(ish, OpNames.EVENTS_MAILBOX_STATS, m("handle", mailbox)).path("len").asInt());
      } finally {
        call(ish, OpNames.HANDLE_CLOSE, m("handle", mailbox));
      }
    }
  }

  @Test
  void durableMailboxClaimAndAckRoundTrip() throws Exception {
    Path directory = Files.createTempDirectory("ish-durable-mailbox-");
    Path path = directory.resolve("mailbox.sqlite");
    try (var ish = new IshClient()) {
      String mailbox = call(ish, OpNames.EVENTS_DURABLE_MAILBOX_OPEN, m("path", path.toString())).path("handle").asText();
      try {
        long sequence = call(ish, OpNames.EVENTS_DURABLE_MAILBOX_SEND,
            m("handle", mailbox, "topic", "jobs.review", "payload", Map.of("task", "inspect"))).path("sequence").asLong();
        JsonNode claim = call(ish, OpNames.EVENTS_DURABLE_MAILBOX_CLAIM, m("handle", mailbox)).path("claim");
        assertEquals(sequence, claim.path("message").path("seq").asLong());
        assertTrue(call(ish, OpNames.EVENTS_DURABLE_MAILBOX_ACK,
            m("handle", mailbox, "seq", sequence, "lease_token", claim.path("lease_token").asText())).path("acknowledged").asBoolean());
        assertEquals(0, call(ish, OpNames.EVENTS_DURABLE_MAILBOX_STATS, m("handle", mailbox)).path("len").asInt());
      } finally {
        call(ish, OpNames.EVENTS_DURABLE_MAILBOX_CLOSE, m("handle", mailbox));
      }
    } finally {
      Files.deleteIfExists(path);
      Files.deleteIfExists(directory);
    }
  }
}
