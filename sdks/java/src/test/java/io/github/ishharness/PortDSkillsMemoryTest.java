package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.List;
import java.util.Map;
import org.junit.jupiter.api.Test;

/** Ports of the skill-catalog, memory and native-utility slices of the old shared-operations test. */
class PortDSkillsMemoryTest {
  private static final ObjectMapper MAPPER = new ObjectMapper();

  private static JsonNode obj(Object value) {
    return MAPPER.valueToTree(value);
  }

  private static SkillsRegisterRequest skill(String name, String description, String content) {
    return SkillsRegisterRequest.builder().name(name).description(description).content(content).build();
  }

  @Test
  void skillCatalogRegisterGetSearchAndPromptAreServedByRustTest() throws Exception {
    try (var ish = IshClient.load(); var catalog = new SkillCatalog(ish.ops())) {
      catalog.register(skill("incident-review", "Review an incident", "Check the timeline and evidence."));
      assertEquals("Check the timeline and evidence.", catalog.get(SkillsGetRequest.builder().name("incident-review").build()));
      assertEquals("incident-review", catalog.search(SkillsSearchRequest.builder().query("incident").build()).getFirst());
      assertTrue(catalog.getCatalogPrompt().contains("incident-review"));
      assertEquals("## Available Skills (use `read_skill(name)`)\n- `incident-review`: Review an incident",
          catalog.getCatalogPrompt(SkillsPromptRequest.builder().maxItems(40L)
              .catalogFormat(SkillsPromptRequestCatalogFormat.COMPACT).build()));
      assertEquals("Steps", catalog.parseMarkdown(SkillsParseMarkdownRequest.builder()
          .content("---\nname: incident-review\ndescription: Review an incident\n---\nSteps").build()).body());
    }
  }

  @Test
  void skillCatalogListFilesDefaultsToTheReferencesSubdirectoryTest() throws Exception {
    try (var ish = IshClient.load(); var catalog = new SkillCatalog(ish.ops())) {
      Path root = Files.createTempDirectory("ish-skill-references-");
      Path referenceFile = Files.createDirectories(root.resolve("references")).resolve("details.md");
      try {
        Files.writeString(referenceFile, "Reference details");
        assertEquals(
            catalog.listFiles(SkillsListFilesRequest.builder().skillDir(root.toString()).build()),
            catalog.listFiles(SkillsListFilesRequest.builder().skillDir(root.toString()).subdir("references").build()));
        assertTrue(catalog.listFiles(SkillsListFilesRequest.builder().skillDir(root.toString()).build()).stream()
            .anyMatch(path -> path.endsWith("details.md")));
      } finally {
        Files.deleteIfExists(referenceFile);
        Files.deleteIfExists(referenceFile.getParent());
        Files.deleteIfExists(root);
      }
    }
  }

  @Test
  void skillCatalogActivationUsesRustEvictionRulesTest() {
    try (var ish = IshClient.load(); var catalog = new SkillCatalog(ish.ops())) {
      catalog.register(skill("incident-review", "Review an incident", "Check the timeline and evidence."));
      var activated = catalog.activateStateless(SkillsActivateStatelessRequest.builder()
          .name("incident-review").activeSkills(List.of("legacy")).maxActive(1L).build());
      assertEquals("Review an incident", activated.description());
      assertEquals("Check the timeline and evidence.", activated.content());
      assertEquals(List.of("incident-review"), activated.activeSkills());
      assertEquals(List.of("legacy"), activated.evicted());

      var activation = catalog.activationTransition(SkillsActivationTransitionRequest.builder()
          .activeSkills(List.of("alpha", "beta")).skillName("gamma").maxActive(2L).build());
      assertEquals(List.of("beta", "gamma"), activation.activeSkills());
      assertEquals(List.of("alpha"), activation.evicted());
      var deactivation = catalog.activationTransition(SkillsActivationTransitionRequest.builder()
          .activeSkills(activation.activeSkills()).skillName("beta")
          .action(SkillsActivationTransitionRequestAction.DEACTIVATE).build());
      assertEquals(List.of("gamma"), deactivation.activeSkills());
      assertEquals(List.of(), deactivation.evicted());

      var current = catalog.activate(SkillsActivateRequest.builder().name("incident-review").maxActive(1L).build());
      assertEquals(List.of("incident-review"), current.activeSkills());
      catalog.register(skill("deployment", "Deploy safely", "Use a rollback plan."));
      current = catalog.activate(SkillsActivateRequest.builder().name("deployment").maxActive(1L).build());
      assertEquals(List.of("deployment"), current.activeSkills());
      assertEquals(List.of("incident-review"), current.evicted());
      assertEquals(List.of("deployment"), catalog.activeSkills());
      assertEquals(List.of(), catalog.deactivate(SkillsDeactivateRequest.builder().name("deployment").build()));
    }
  }

  @Test
  void skillCatalogAgentToolsAndSearchPathAreServedByRustTest() throws Exception {
    try (var ish = IshClient.load(); var catalog = new SkillCatalog(ish.ops())) {
      var tools = ish.ops().skillsAgentTools(SkillsAgentToolsRequest.builder().handle(catalog.handle()).maxActive(1L).build()).tools();
      assertEquals("skills.activate", tools.get(2).get("operation"));
      assertEquals(catalog.handle(), ((Map<?, ?>) tools.get(0).get("base_payload")).get("handle"));

      Path root = Files.createTempDirectory("ish-skills-");
      Path manifest = Files.createDirectories(root.resolve("deployment")).resolve("SKILL.md");
      try {
        Files.writeString(manifest, "---\nname: deployment\ndescription: Release safety checks\n---\nVerify the rollback plan.");
        var loaded = catalog.addSearchPath(SkillsAddSearchPathRequest.builder().path(root.toString()).build());
        assertEquals(List.of("deployment"), loaded.loaded());
        assertTrue(loaded.diagnostics().isEmpty());
        assertEquals("Verify the rollback plan.", catalog.get(SkillsGetRequest.builder().name("deployment").build()));
        assertTrue(catalog.remove(SkillsRemoveRequest.builder().name("deployment").build()));
        assertNull(catalog.get(SkillsGetRequest.builder().name("deployment").build()));
      } finally {
        Files.deleteIfExists(manifest);
        Files.deleteIfExists(manifest.getParent());
        Files.deleteIfExists(root);
      }
    }
  }

  @Test
  void skillCatalogToolsAreMountedOnAnAgentRunTest() {
    try (var ish = IshClient.load(); var catalog = new SkillCatalog(ish.ops())) {
      var tools = ish.ops().skillsAgentTools(SkillsAgentToolsRequest.builder().handle(catalog.handle()).maxActive(1L).build()).tools();
      var request = new IshClient.AgentRequest("mock", "Use catalog tools", "Find the release skill")
          .skillCatalogHandle(catalog.handle()).maxActiveSkills(1);
      for (Map<String, Object> tool : tools) {
        var operationTool = new IshClient.AgentOperationTool(String.valueOf(tool.get("name")), String.valueOf(tool.get("operation")))
            .description(String.valueOf(tool.get("description")));
        if (tool.get("parameters") != null) operationTool.parameters(obj(tool.get("parameters")));
        if (tool.get("base_payload") != null) operationTool.basePayload(obj(tool.get("base_payload")));
        if (tool.get("result_text_field") != null) operationTool.resultTextField(String.valueOf(tool.get("result_text_field")));
        request.operationTool(operationTool);
      }
      var run = MockModelSupport.run(ish, request, turn -> MockModelSupport.finalAnswer("done"));
      assertEquals(tools.stream().map(tool -> String.valueOf(tool.get("name"))).sorted().toList(), run.toolNames(0));
    }
  }

  @Test
  void memoryStoreServesRecallSearchAndPromptBlockFromRustTest() {
    try (var ish = IshClient.load(); var memory = new MemoryStore(ish.ops())) {
      memory.store(MemoryStoreRequest.builder().key("crimson-router").content("Preserve the crimson router configuration.").scope("ops").build());
      assertEquals("Preserve the crimson router configuration.",
          memory.get(MemoryGetRequest.builder().key("crimson-router").scope("ops").build()));
      assertEquals("crimson-router",
          memory.search(MemorySearchRequest.builder().query("crimson-router").scope("ops").build()).results().getFirst().key());
      assertEquals("[OPS] crimson-router: Preserve the crimson router configuration.",
          memory.recallFormatted(MemoryRecallRequest.builder().query("crimson-router").scope("ops").build()));
      assertTrue(memory.getSystemPromptBlock().contains("recall_memory"));
      var tools = ish.ops().memoryAgentTools(MemoryAgentToolsRequest.builder().handle(memory.handle()).build()).tools();
      assertEquals("memory.recall", tools.get(0).operation());
      assertEquals("text", tools.get(0).resultTextField());
      assertEquals("memory.store", tools.get(1).operation());
      memory.clear();
      assertNull(memory.get(MemoryGetRequest.builder().key("crimson-router").scope("ops").build()));
    }
  }

  @Test
  void nativeUtilitiesFingerprintSecretPathAndIdsAreServedByRustTest() throws Exception {
    try (var ish = IshClient.load()) {
      Path directory = Files.createTempDirectory("ish-fingerprint-");
      Path file = directory.resolve("source.txt");
      try {
        Files.writeString(file, "before");
        JsonNode fingerprint = ish.invoke("env.fingerprint", obj(Map.of("base_dir", directory.toString())));
        Files.writeString(file, "after");
        JsonNode verified = ish.invoke("env.verify", obj(Map.of("file_hashes", fingerprint.path("file_hashes"), "base_dir", directory.toString())));
        assertTrue(verified.path("drift").has("source.txt"), verified.toString());
        JsonNode schema = MAPPER.readTree("{\"type\":\"object\",\"properties\":{\"account\":{\"type\":\"object\",\"properties\":{\"token\":{\"type\":\"string\",\"x-ish-secret-input\":true}}}}}");
        assertTrue(ish.invoke("tool.accepts_secret_path", obj(Map.of("secret_input_paths", List.of(), "schema", schema, "path", "account.token"))).path("accepted").asBoolean());
        assertFalse(ish.invoke("tool.accepts_secret_path", obj(Map.of("secret_input_paths", List.of(), "schema", schema, "path", "account.public"))).path("accepted").asBoolean());
      } finally {
        Files.deleteIfExists(file);
        Files.deleteIfExists(directory);
      }
      assertTrue(ish.invoke("id.generate", obj(Map.of("prefix", "sdk_", "hex_chars", 12))).path("id").asText().matches("sdk_[0-9a-f]{12}"));
      assertTrue(ish.invoke("id.generate", MAPPER.createObjectNode()).path("id").asText().matches("[0-9a-f]{32}"));
      assertTrue(ish.invoke("model.supports_temperature", obj(Map.of("model", "gpt-4.1"))).path("supported").asBoolean());
    }
  }

  @Test
  void nativeUtilitiesTraceContextAndOtelProjectionAreServedByRustTest() {
    try (var ish = IshClient.load()) {
      String traceparent = "00-0123456789abcdef0123456789abcdef-0123456789abcdef-01";
      assertEquals("0123456789abcdef0123456789abcdef",
          ish.invoke("trace.context.parse", obj(Map.of("traceparent", traceparent))).path("traceparent").path("trace_id").asText());
      assertEquals("00-0123456789abcdef0123456789abcdef-abcdef0123456789-01",
          ish.invoke("trace.context.format", obj(Map.of("trace_id", "0123456789abcdef0123456789abcdef", "parent_id", "abcdef0123456789")))
              .path("traceparent").asText());
      assertEquals("abcdef0123456789",
          ish.invoke("trace.context.child", obj(Map.of("traceparent", traceparent, "child_span_id", "abcdef0123456789")))
              .path("traceparent").path("parent_id").asText());
      assertEquals("0123456789abcdef0123456789abcdef",
          ish.invoke("otel.build_span", obj(Map.of("trace_id", "0123456789abcdef0123456789abcdef", "span_id", "0123456789abcdef")))
              .path("traceId").asText());
      assertEquals("plain value", ish.invoke("otel.project", obj(Map.of("value", "plain value"))).path("projected").asText());
    }
  }
}
