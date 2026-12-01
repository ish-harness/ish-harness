package io.github.ishharness;

import com.fasterxml.jackson.core.type.TypeReference;
import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.net.URI;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;
import java.time.Duration;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.ConcurrentLinkedQueue;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;

/** Entry point for the shared SDK conformance runner; invoked by sdks/conformance/run.py. */
public final class ConformanceRunner {
  private static final ObjectMapper JSON = new ObjectMapper();

  private static boolean jsonEquivalent(JsonNode left, JsonNode right) {
    if (left == null || right == null) return left == right;
    if (left.isNumber() && right.isNumber())
      return left.decimalValue().compareTo(right.decimalValue()) == 0;
    if (left.isObject() && right.isObject()) {
      if (left.size() != right.size()) return false;
      var fields = left.fieldNames();
      while (fields.hasNext()) {
        String name = fields.next();
        if (!right.has(name) || !jsonEquivalent(left.get(name), right.get(name))) return false;
      }
      return true;
    }
    if (left.isArray() && right.isArray()) {
      if (left.size() != right.size()) return false;
      for (int index = 0; index < left.size(); index++)
        if (!jsonEquivalent(left.get(index), right.get(index))) return false;
      return true;
    }
    return left.equals(right);
  }

  public static void main(String[] args) throws Exception {
    String caseFile = System.getenv("ISH_CONFORMANCE_CASE_FILE");
    String caseJson = caseFile == null
        ? System.getenv("ISH_CONFORMANCE_CASE_JSON")
        : Files.readString(Path.of(caseFile));
    JsonNode testCase = JSON.readTree(caseJson);
    String kind = testCase.path("kind").asText();
    List<String> events = new ArrayList<>();
    List<String> toolArguments = new ArrayList<>();
    AtomicInteger toolMetadataActive = new AtomicInteger();
    AtomicInteger toolMetadataMaxActive = new AtomicInteger();
    ConcurrentLinkedQueue<String> toolMetadataArguments = new ConcurrentLinkedQueue<>();
    ObjectNode hostModelResults = JSON.createObjectNode();
    AtomicInteger hostModelCallbackCalls = new AtomicInteger();
    List<JsonNode> hostModelRequests = new ArrayList<>();
    var history = JSON.createArrayNode();
    if (kind.equals("context_compaction")
        || kind.equals("context_compaction_boundary")
        || kind.equals("context_compaction_window")) {
      history.add(
          JSON.createObjectNode()
              .put("role", "system")
              .put("content", "System instruction anchor"));
      history.add(
          JSON.createObjectNode().put("role", "user").put("content", "Turn 1: Root objective"));
      for (int index = 0;
          (kind.equals("context_compaction") || kind.equals("context_compaction_window"))
              && index < testCase.path("history_turns").asInt();
          index++) {
        history.add(
            JSON.createObjectNode()
                .put("role", "assistant")
                .put("content", "Step " + index + " completed"));
        history.add(
            JSON.createObjectNode()
                .put("role", "tool")
                .put("name", "read_doc")
                .put("content", "Document snippet " + index));
      }
      if (kind.equals("context_compaction") || kind.equals("context_compaction_window"))
        history.add(
            JSON.createObjectNode()
                .put("role", "user")
                .put("content", "Turn 22: What is the current summary?"));
      else {
        history.add(JSON.createObjectNode().put("role", "assistant").put("content", "Prior step"));
        history.add(
            JSON.createObjectNode()
                .put("role", "tool")
                .put("name", "read_doc")
                .put("content", "Prior observation"));
      }
    }
    if (kind.equals("observation_tombstone") || kind.equals("nano_preset")) {
      history.add(
          JSON.createObjectNode()
              .put("role", "tool")
              .put("name", "heavy_query")
              .put("content", "old-result:" + "x".repeat(120)));
      history.add(JSON.createObjectNode().put("role", "assistant").put("content", "Next query"));
      history.add(
          JSON.createObjectNode()
              .put("role", "tool")
              .put("name", "heavy_query")
              .put("content", "latest-result:" + "y".repeat(120)));
    }
    var request =
        testCase.path("omit_system_prompt").asBoolean()
            ? new IshClient.AgentRequest(
                    testCase.path("user_prompt").asText("Return the expected response."))
                .model(testCase.path("root_model").asText("gpt-4.1"))
            : new IshClient.AgentRequest(
                testCase.path("root_model").asText("gpt-4.1"),
                "Follow the user instruction exactly.",
                testCase.path("user_prompt").asText("Return the expected response."));
    if (testCase.hasNonNull("agent_name")) request.agentName(testCase.path("agent_name").asText());
    if (testCase.hasNonNull("trace_context")) request.traceContext(testCase.path("trace_context"));
    JsonNode agentOptions = testCase.path("agent_options");
    if (agentOptions.has("checkpoint_run_id"))
      request.checkpointRunId(agentOptions.path("checkpoint_run_id").asText());
    if (agentOptions.has("resume_checkpoint"))
      request.resumeCheckpoint(agentOptions.path("resume_checkpoint").asBoolean());
    if (agentOptions.has("execution_fingerprint"))
      request.executionFingerprint(agentOptions.path("execution_fingerprint").asText());
    if (agentOptions.has("session_id"))
      request.sessionId(agentOptions.path("session_id").asText());
    if (agentOptions.has("worker_id"))
      request.workerId(agentOptions.path("worker_id").asLong());
    if (agentOptions.has("approved_actions") && agentOptions.path("approved_actions").isArray()) {
      List<JsonNode> actions = new ArrayList<>();
      agentOptions.path("approved_actions").forEach(actions::add);
      request.approvedActions(actions);
    }
    if (kind.equals("speculative_prefetch")) {
      ObjectNode draftModel = JSON.createObjectNode()
          .put("provider", "openai_chat")
          .put("model", "draft-model")
          .put("base_url", System.getenv("ISH_CONFORMANCE_MOCK_URL"))
          .put("api_key", "conformance-test-key")
          .put("retry_attempts", 0)
          .put("temperature", 0.0);
      request.speculativeDraftModel(draftModel).speculativeGate("read_only");
      ObjectNode emptySchema = JSON.createObjectNode().put("type", "object");
      emptySchema.set("properties", JSON.createObjectNode());
      request.tool("read_metrics", "Read system metrics", emptySchema,
          arguments -> { toolArguments.add("read_metrics"); return "CPU: 42%"; },
          new IshClient.AgentToolOptions().readOnly(true));
      request.tool("write_metrics", "Write system metrics", emptySchema,
          arguments -> { toolArguments.add("write_metrics"); return "written"; },
          new IshClient.AgentToolOptions().readOnly(false));
    }
    if (kind.equals("context_result_publication")) {
      request.tool(
          "echo",
          "Echo the supplied value",
          JSON.readTree(
              "{\"type\":\"object\",\"properties\":{\"value\":{\"type\":\"string\"}},\"required\":[\"value\"]}"),
          arguments -> {
            String value = arguments.path("value").asText();
            toolArguments.add(value);
            return "received:" + value;
          });
    }
    String duplicateToolError = null;
    if (kind.equals("duplicate_tool_names")) {
      var duplicateSchema = JSON.createObjectNode().put("type", "object");
      IshClient.ToolHandler duplicateHandler = arguments -> "unused";
      request.tool("duplicate_lookup", "First", duplicateSchema, duplicateHandler);
      try {
        request.tool("duplicate_lookup", "Second", duplicateSchema, duplicateHandler);
      } catch (IllegalArgumentException error) {
        duplicateToolError = error.getMessage();
      }
    }
    if (testCase.has("providers")) {
      List<JsonNode> cascadeProviders = new ArrayList<>();
      testCase
          .path("providers")
          .forEach(
              provider -> {
                ObjectNode configured = provider.deepCopy();
                configured.put("base_url", System.getenv("ISH_CONFORMANCE_MOCK_URL"));
                configured.put("api_key", "conformance-test-key");
                cascadeProviders.add(configured);
              });
      request.modelCascade(new ModelCascade(cascadeProviders));
    } else {
      request
          .provider(testCase.path("provider").asText("openai_chat"))
          .baseUrl(System.getenv("ISH_CONFORMANCE_MOCK_URL"))
          .apiKey("conformance-test-key")
          .modelOptions(
              !kind.equals("model_decisions_api") && testCase.hasNonNull("retry_attempts")
                  ? Map.of("retry_attempts", testCase.path("retry_attempts").asInt())
                  : Map.of());
    }
    if (testCase.has("model_options")) {
      request.modelOptions(
          JSON.convertValue(
              testCase.path("model_options"), new TypeReference<Map<String, Object>>() {}));
    }
    if (testCase.hasNonNull("preset")) request.preset(testCase.path("preset").asText());
    if (testCase.hasNonNull("tombstone_threshold"))
      request.tombstoneThreshold(testCase.path("tombstone_threshold").asInt());
    if (testCase.hasNonNull("prompt_cost_per_million_tokens"))
      request.promptCostPerMillionTokens(
          testCase.path("prompt_cost_per_million_tokens").asDouble());
    if (testCase.hasNonNull("completion_cost_per_million_tokens"))
      request.completionCostPerMillionTokens(
          testCase.path("completion_cost_per_million_tokens").asDouble());
    if (testCase.hasNonNull("cached_prompt_cost_per_million_tokens"))
      request.cachedPromptCostPerMillionTokens(
          testCase.path("cached_prompt_cost_per_million_tokens").asDouble());
    if (testCase.hasNonNull("cache_write_cost_per_million_tokens"))
      request.cacheWriteCostPerMillionTokens(
          testCase.path("cache_write_cost_per_million_tokens").asDouble());
    if (testCase.has("data_plane_policy"))
      request.dataPlanePolicy(testCase.path("data_plane_policy"));
    if (testCase.hasNonNull("sanitize_literal_arguments"))
      request.sanitizeLiteralArguments(testCase.path("sanitize_literal_arguments").asBoolean());
    if (testCase.has("known_secrets") && testCase.path("known_secrets").isArray()) {
      List<String> knownSecrets = new ArrayList<>();
      testCase.path("known_secrets").forEach(secret -> knownSecrets.add(secret.asText()));
      request.knownSecrets(knownSecrets);
    }
    if (testCase.hasNonNull("sovereign"))
      request.sovereign(testCase.path("sovereign").asBoolean());
    if (testCase.hasNonNull("max_turns")) request.maxTurns(testCase.path("max_turns").asInt());
    if (testCase.hasNonNull("timeout")) request.timeout(testCase.path("timeout").asDouble());
    if (testCase.hasNonNull("max_depth")) request.maxDepth(testCase.path("max_depth").asInt());
    if (testCase.hasNonNull("pass_by_reference"))
      request.passByReference(testCase.path("pass_by_reference").asBoolean());
    if (testCase.hasNonNull("max_unfolded_calls"))
      request.maxUnfoldedCalls(testCase.path("max_unfolded_calls").asInt());
    if (testCase.hasNonNull("auto_virtualize"))
      request.autoVirtualize(testCase.path("auto_virtualize").asBoolean());
    if (testCase.hasNonNull("virtualize_threshold"))
      request.virtualizeThreshold(testCase.path("virtualize_threshold").asInt());
    if (testCase.has("context_offload") && testCase.path("context_offload").isObject()) {
      var offload = testCase.path("context_offload");
      request.contextOffload(
          offload.path("max_bytes").asInt(10_240),
          offload.path("offload_dir").asText(".offload"),
          offload.path("preview_chars").asInt(500));
    }
    if (testCase.hasNonNull("resolve_source_data_in_rust"))
      request.resolveSourceDataInRust(testCase.path("resolve_source_data_in_rust").asBoolean());
    if (testCase.hasNonNull("skip_rust_deref"))
      request.skipRustDeref(testCase.path("skip_rust_deref").asBoolean());
    if (testCase.has("initial_source_data") && testCase.path("initial_source_data").isObject())
      request.initialSourceData((ObjectNode) testCase.path("initial_source_data"));
    if (testCase.has("inherited_source_data") && testCase.path("inherited_source_data").isObject())
      request.inheritedSourceData((ObjectNode) testCase.path("inherited_source_data"));
    if (kind.equals("host_subagent_callback")) {
      request.subagents(
          List.of(
              new IshClient.AgentSubagent("reviewer", "Review the source evidence.")
                  .description("Review source evidence")
                  .returnDirect(true)
                  .hostExecute(
                      (arguments, cancellationToken) -> {
                        toolArguments.add(arguments.path("prompt").asText());
                        return "host-child-result";
                      })));
    } else if (kind.equals("portable_subagent")
        || kind.equals("portable_subagent_tool_allowlist")
        || kind.equals("portable_subagent_defaults")) {
      var childModel =
          JSON.createObjectNode()
              .put("provider", "openai_chat")
              .put("model", "child-test-model")
              .put("base_url", System.getenv("ISH_CONFORMANCE_MOCK_URL"))
              .put("api_key", "conformance-test-key");
      if (testCase.has("child_model_options")) {
        var childOptions = testCase.path("child_model_options");
        if (childOptions.has("temperature"))
          childModel.set("temperature", childOptions.get("temperature"));
        if (childOptions.has("prompt_cost_per_million_tokens"))
          childModel.set(
              "prompt_cost_per_million_tokens", childOptions.get("prompt_cost_per_million_tokens"));
        if (childOptions.has("completion_cost_per_million_tokens"))
          childModel.set(
              "completion_cost_per_million_tokens",
              childOptions.get("completion_cost_per_million_tokens"));
      }
      request.subagents(
          List.of(
              new IshClient.AgentSubagent("reviewer", "Review the source evidence.")
                  .description("Review source evidence")
                  .model(childModel)
                  .tools(
                      kind.equals("portable_subagent_tool_allowlist")
                          ? JSON.convertValue(
                              testCase.path("child_tool_names"),
                              new TypeReference<List<String>>() {})
                          : List.of())
                  .returnDirect(true)));
    }
    if (kind.equals("portable_subagent_nested") || kind.equals("portable_subagent_depth")) {
      var childModel =
          JSON.createObjectNode()
              .put("provider", "openai_chat")
              .put("model", "child-test-model")
              .put("base_url", System.getenv("ISH_CONFORMANCE_MOCK_URL"))
              .put("api_key", "conformance-test-key");
      var grandchildModel =
          JSON.createObjectNode()
              .put("provider", "openai_chat")
              .put("model", "grandchild-test-model")
              .put("base_url", System.getenv("ISH_CONFORMANCE_MOCK_URL"))
              .put("api_key", "conformance-test-key");
      var verifier =
          new IshClient.AgentSubagent("verifier", "Verify invoice records.")
              .description("Verify invoice records")
              .model(grandchildModel)
              .tools(List.of())
              .returnDirect(true);
      if (testCase.hasNonNull("verifier_max_depth"))
        verifier.maxDepth(testCase.path("verifier_max_depth").asInt());
      if (testCase.hasNonNull("verifier_pass_by_reference"))
        verifier.passByReference(testCase.path("verifier_pass_by_reference").asBoolean());
      if (kind.equals("portable_subagent_depth")) {
        var auditorModel =
            JSON.createObjectNode()
                .put("provider", "openai_chat")
                .put("model", testCase.path("auditor_model").asText("auditor-test-model"))
                .put("base_url", System.getenv("ISH_CONFORMANCE_MOCK_URL"))
                .put("api_key", "conformance-test-key");
        verifier.subagents(
            List.of(
                new IshClient.AgentSubagent("auditor", "Audit invoice records.")
                    .description("Audit invoice records")
                    .model(auditorModel)
                    .tools(List.of())
                    .returnDirect(true)));
      }
      var reviewer =
          new IshClient.AgentSubagent("reviewer", "Review source evidence.")
              .description("Review source evidence")
              .model(childModel)
              .tools(List.of())
              .returnDirect(true);
      if (testCase.hasNonNull("reviewer_max_depth"))
        reviewer.maxDepth(testCase.path("reviewer_max_depth").asInt());
      if (testCase.hasNonNull("reviewer_pass_by_reference"))
        reviewer.passByReference(testCase.path("reviewer_pass_by_reference").asBoolean());
      request
          .initialSourceData(
              (com.fasterxml.jackson.databind.node.ObjectNode) testCase.get("initial_source_data"))
          .subagents(List.of(reviewer.subagents(List.of(verifier))));
    }
    if (kind.equals("context_compaction")
        || kind.equals("context_compaction_boundary")
        || kind.equals("context_compaction_window")) {
      request.contextCompaction(!kind.equals("context_compaction_window"));
      if (testCase.hasNonNull("context_window_tokens"))
        request.contextWindowTokens(testCase.path("context_window_tokens").asInt());
      request
          .compactionTurnThreshold(testCase.path("compaction_turn_threshold").asInt(20))
          .history(history);
    }
    if (kind.equals("observation_tombstone"))
      request
          .history(history)
          .tombstoneObservations(true)
          .tombstoneThreshold(testCase.path("tombstone_threshold").asInt());
    if (kind.equals("nano_preset")) request.history(history);
    if (testCase.path("enable_circuit_breaker").asBoolean()) request.enableCircuitBreaker(true);
    if (kind.equals("circuit_breaker")) {
      var flakySchema =
          JSON.readTree(
              "{\"type\":\"object\",\"properties\":{\"query\":{\"type\":\"string\"}},\"required\":[\"query\"]}");
      request.tool(
          "flaky_query",
          "Look up a record.",
          flakySchema,
          arguments -> {
            toolArguments.add(arguments.path("query").asText());
            return "Not found";
          });
    }
    if (testCase.hasNonNull("max_total_tokens"))
      request.maxTokens(testCase.path("max_total_tokens").asLong());
    if (testCase.hasNonNull("max_cost_usd"))
      request.maxCostUsd(testCase.path("max_cost_usd").asDouble());
    if (testCase.hasNonNull("cost_rate_provenance"))
      request.costRateProvenance(testCase.get("cost_rate_provenance"));
    if (testCase.hasNonNull("guardrails")) request.guardrails(testCase.get("guardrails"));
    if (testCase.hasNonNull("on_budget_exceeded"))
      request.onBudgetExceeded(testCase.path("on_budget_exceeded").asText());
    if (testCase.hasNonNull("structured_output_schema"))
      request
          .structuredOutputSchema(testCase.get("structured_output_schema"))
          .structuredOutputRetries(testCase.path("structured_output_retries").asInt(1));
    if (kind.equals("host_model_callback")) {
      request.tool(
          "lookup",
          "Look up a host model callback fixture.",
          JSON.readTree("{\"type\":\"object\",\"properties\":{\"key\":{\"type\":\"string\"}},\"required\":[\"key\"]}"),
          arguments -> {
            String key = arguments.path("key").asText();
            toolArguments.add(key);
            return "value:" + key;
          });
      request.modelProvider(
          modelRequest -> {
            int callbackCalls = hostModelCallbackCalls.incrementAndGet();
            hostModelRequests.add(modelRequest.deepCopy());
            JsonNode firstRequest = hostModelRequests.getFirst();
            JsonNode firstMessages = firstRequest.path("messages");
            JsonNode firstMessage = firstMessages.get(firstMessages.size() - 1);
            hostModelResults.put("callback_calls", callbackCalls);
            hostModelResults.put("first_message_role", firstMessage.path("role").asText());
            hostModelResults.put("first_message_content", firstMessage.path("content").asText());
            ArrayNode toolObservations = JSON.createArrayNode();
            if (hostModelRequests.size() > 1)
              hostModelRequests.get(1).path("messages").forEach(message -> {
                if (message.path("role").asText().equals("tool")) toolObservations.add(message.path("content").asText());
              });
            hostModelResults.set("second_request_tool_observations", toolObservations);
            ArrayNode names = JSON.createArrayNode();
            firstRequest.path("tools").forEach(item -> names.add(item.path("function").path("name").asText()));
            hostModelResults.set("tool_names", names);
            hostModelResults.set("output_schema", firstRequest.path("output_schema").deepCopy());
            ObjectNode options = JSON.createObjectNode();
            options.set("temperature", firstRequest.path("options").path("temperature").deepCopy());
            hostModelResults.set("options", options);
            if (callbackCalls == 1)
              return Map.of(
                  "content", "",
                  "tool_calls", List.of(Map.of("id", "host-call-1", "name", "lookup", "arguments", Map.of("key", "parity"))),
                  "prompt_tokens", 2,
                  "completion_tokens", 1,
                  "total_tokens", 3,
                  "provider", "host",
                  "model", "host-fixture");
            return Map.of(
                "content", "{\"answer\":\"host provider worked\"}",
                "tool_calls", List.of(),
                "prompt_tokens", 3,
                "completion_tokens", 2,
                "total_tokens", 5,
                "provider", "host",
                "model", "host-fixture");
          });
    }
    if (kind.equals("artifact_barrier") || kind.equals("artifact_barrier_complete"))
      request
          .artifactBarrier(true)
          .expectedArtifacts(List.of(testCase.path("artifact_path").asText()))
          .maxArtifactRetries(testCase.path("max_artifact_retries").asInt(1));
    JsonNode temperature = testCase.get("temperature");
    if (temperature != null && !temperature.isNull()) request.temperature(temperature.asDouble());
    if (kind.equals("portable_subagent_tool_allowlist")) {
      var valueSchema =
          JSON.readTree(
              "{\"type\":\"object\",\"properties\":{\"value\":{\"type\":\"string\"}},\"required\":[\"value\"]}");
      var querySchema =
          JSON.readTree(
              "{\"type\":\"object\",\"properties\":{\"query\":{\"type\":\"string\"}},\"required\":[\"query\"]}");
      request.tool(
          "echo",
          "Echo the supplied value",
          valueSchema,
          arguments -> {
            String value = arguments.path("value").asText();
            toolArguments.add(value);
            return "received:" + value;
          },
          new IshClient.AgentToolOptions());
      request.tool(
          "flaky_query",
          "Look up a record.",
          querySchema,
          arguments -> {
            String query = arguments.path("query").asText();
            toolArguments.add(query);
            return "Not found";
          },
          new IshClient.AgentToolOptions());
    }
    if (kind.equals("tool_metadata_batch")) {
      JsonNode flags = testCase.path("tool_flags");
      var metadataSchema =
          JSON.readTree(
              "{\"type\":\"object\",\"properties\":{\"value\":{\"type\":\"string\"}},\"required\":[\"value\"]}");
      for (String name : List.of("metadata_a", "metadata_b")) {
        var options = new IshClient.AgentToolOptions();
        if (flags.has("read_only")) options.readOnly(flags.path("read_only").asBoolean());
        if (flags.has("mutates")) options.mutates(flags.path("mutates").asBoolean());
        if (flags.has("parallel_safe"))
          options.parallelSafe(flags.path("parallel_safe").asBoolean());
        request.tool(
            name,
            "Observe tool metadata scheduling.",
            metadataSchema,
            arguments -> {
              int active = toolMetadataActive.incrementAndGet();
              toolMetadataMaxActive.accumulateAndGet(active, Math::max);
              String value = arguments.path("value").asText();
              toolMetadataArguments.add(value);
              try {
                Thread.sleep(100);
              } finally {
                toolMetadataActive.decrementAndGet();
              }
              return "metadata:" + value;
            },
            options);
      }
    }
    if (kind.equals("approved_action_tool")) {
      var schema = JSON.readTree(
          "{\"type\":\"object\",\"properties\":{\"value\":{\"type\":\"string\"}},\"required\":[\"value\"]}");
      request.tool(
          "echo",
          "Execute an approved action.",
          schema,
          arguments -> {
            String value = arguments.path("value").asText();
            toolArguments.add(value);
            return "received:" + value;
          },
          new IshClient.AgentToolOptions().requiresApproval(true));
    }
    if (kind.equals("tool_lifecycle")
        || kind.equals("tool_input_guardrail")
        || kind.equals("tool_input_guardrail_denied_command")
        || kind.equals("tool_output_guardrail")
        || kind.equals("literal_argument_sanitization")
        || kind.equals("data_policy_handle_attachment")
        || kind.equals("object_table_handle_resolution")
        || kind.equals("object_table_binary_reference_resolution")
        || kind.equals("blob_table_reference_resolution")
        || kind.equals("known_secret_masking")
        || kind.equals("secret_masker_attachment")
        || kind.equals("sovereign_secret_masking")
        || kind.equals("provider_tool_call")
        || kind.equals("source_register_resolution")) {
      var schema =
          JSON.readTree(
              kind.equals("source_register_resolution")
                  ? "{\"type\":\"object\",\"properties\":{\"value\":{\"type\":\"string\"},\"worker_id\":{\"type\":\"integer\"}},\"required\":[\"value\"]}"
                  : "{\"type\":\"object\",\"properties\":{\"value\":{\"type\":\"string\"}},\"required\":[\"value\"]}");
      request.tool(
          "echo",
          "Echo the supplied value",
          schema,
          arguments -> {
            JsonNode valueNode = arguments.path("value");
            String value = valueNode.isArray() ? valueNode.toString() : valueNode.asText();
            toolArguments.add(value);
            return kind.equals("sovereign_secret_masking")
                ? "password=\"" + value + "\""
                : "received:" + value;
          },
          kind.equals("source_register_resolution")
              ? new IshClient.AgentToolOptions().rawHandles(true)
              : new IshClient.AgentToolOptions());
    }
    if (kind.equals("tool_array_strategies")
        || kind.equals("tool_array_zip_unequal")
        || kind.equals("tool_array_empty")) {
      var pairSchema =
          JSON.readTree(
              "{\"type\":\"object\",\"properties\":{\"left\":{\"type\":\"array\",\"items\":{\"type\":\"string\"}},\"right\":{\"type\":\"array\",\"items\":{\"type\":\"string\"}}},\"required\":[\"left\",\"right\"]}");
      request.tool(
          "zip_pairs",
          "Pair corresponding entries.",
          pairSchema,
          arguments -> {
            String pair = arguments.path("left").asText() + "/" + arguments.path("right").asText();
            toolArguments.add(pair);
            return "pair:" + pair;
          },
          new IshClient.AgentToolOptions().unfoldable(true).unfoldStrategy("zip"));
      if (kind.equals("tool_array_strategies")) {
        request.tool(
            "cartesian_pairs",
            "Pair every left and right entry.",
            pairSchema,
            arguments -> {
              String pair =
                  arguments.path("left").asText() + "/" + arguments.path("right").asText();
              toolArguments.add(pair);
              return "pair:" + pair;
            },
            new IshClient.AgentToolOptions().unfoldable(true).unfoldStrategy("cartesian_product"));
      }
    }
    if (kind.equals("tool_array_invalid_strategy")) {
      var pairSchema =
          JSON.readTree(
              "{\"type\":\"object\",\"properties\":{\"left\":{\"type\":\"array\",\"items\":{\"type\":\"string\"}},\"right\":{\"type\":\"array\",\"items\":{\"type\":\"string\"}}},\"required\":[\"left\",\"right\"]}");
      request.tool(
          "invalid_pairs",
          "Pair arrays with an invalid strategy.",
          pairSchema,
          arguments -> {
            String pair = arguments.path("left").asText() + "/" + arguments.path("right").asText();
            toolArguments.add(pair);
            return "pair:" + pair;
          },
          new IshClient.AgentToolOptions().unfoldable(true).unfoldStrategy("invalid"));
    }
    if (kind.equals("tool_array_fanout") || kind.equals("tool_array_fanout_limit")) {
      var schema =
          JSON.readTree(
              "{\"type\":\"object\",\"properties\":{\"items\":{\"type\":\"array\",\"items\":{\"type\":\"string\"}}},\"required\":[\"items\"]}");
      request.tool(
          "batch_lookup",
          "Look up each supplied record.",
          schema,
          arguments -> {
            String item = arguments.path("items").asText();
            toolArguments.add(item);
            return "lookup:" + item;
          },
          new IshClient.AgentToolOptions().unfoldable(true));
    }
    if (kind.equals("auto_virtualize_large_tool_output")
        || kind.equals("context_offload_tool_output")) {
      var schema =
          JSON.readTree(
              "{\"type\":\"object\",\"properties\":{\"value\":{\"type\":\"string\"}},\"required\":[\"value\"]}");
      request.tool(
          "large_output",
          "Return a long record body.",
          schema,
          arguments -> {
            String value = arguments.path("value").asText();
            toolArguments.add(value);
            return "large-output:" + "x".repeat(128);
          });
    }
    if (kind.equals("model_lifecycle")
        || kind.equals("tool_lifecycle")
        || kind.equals("before_model_failure")
        || kind.equals("provider_failure")) {
      request.lifecycle(
          event -> {
            String name = event.path("event").asText();
            events.add(name);
            ObjectNode context = (ObjectNode) event.path("context").deepCopy();
            if (kind.equals("model_lifecycle") && name.equals("before_model")) {
              ((com.fasterxml.jackson.databind.node.ArrayNode) context.path("input_payload"))
                  .add(
                      JSON.createObjectNode()
                          .put("role", "system")
                          .put("content", "conformance-before-model"));
              return context;
            }
            if (kind.equals("model_lifecycle") && name.equals("after_model")) {
              ((ObjectNode) context.path("output_payload"))
                  .put("content", "conformance-after-model");
              return context;
            }
            if (kind.equals("tool_lifecycle") && name.equals("before_tool")) {
              ((ObjectNode) context.path("input_payload")).put("value", "conformance-mutated");
              return context;
            }
            if (kind.equals("tool_lifecycle") && name.equals("after_tool")) {
              context.put("output_payload", "conformance-after-tool");
              return context;
            }
            if (kind.equals("before_model_failure") && name.equals("before_model"))
              throw new IllegalStateException("conformance lifecycle failure");
            return null;
          });
    }
    JsonNode result = null;
    ArrayNode streamSummary = null;
    JsonNode abi;
    JsonNode state = null;
    JsonNode durableStateResults = null;
    JsonNode documentResults = null;
    JsonNode sandboxWebResults = null;
    JsonNode sandboxKernelIsolationResults = null;
    JsonNode protocolResults = null;
    JsonNode skillResults = null;
    JsonNode skillBundleResults = null;
    JsonNode skillLimitResults = null;
    JsonNode promptResults = null;
    JsonNode dataPlaneResults = null;
    JsonNode securityResults = null;
    JsonNode portableHelperResults = null;
    JsonNode abiValidationProbeResults = null;
    JsonNode hostObjectTableResults = null;
    JsonNode hostContextResults = null;
    JsonNode planResults = null;
    AtomicReference<JsonNode> planResultHolder = new AtomicReference<>();
    JsonNode memoryResults = null;
    JsonNode eventResults = null;
    JsonNode eventCallbackResults = null;
    JsonNode mailboxA2ALimitResults = null;
    JsonNode protocolEventProbes = null;
    JsonNode asyncDelegationResults = null;
    JsonNode workflowResults = null;
    JsonNode evaluationResults = null;
    JsonNode persistenceResults = null;
    JsonNode persistenceLimitResults = null;
    JsonNode modelConfigErrors = null;
    JsonNode implicitContextResults = null;
    JsonNode traceContextResults = null;
    JsonNode storageConnectorResults = null;
    JsonNode checkpointResults = null;
    Integer implicitContextToolCalls = null;
    JsonNode contextResultPublication = null;
    JsonNode decisionResults = null;
    JsonNode httpServerPolicyResults = null;
    ArrayNode otelResolution = null;
    JsonNode otelWrapperResolution = null;
    JsonNode otelLifecycleSpans = null;
    JsonNode otelNetworkExport = null;
    JsonNode otelMetricsSnapshot = null;
    JsonNode otelDirectMetricsSnapshot = null;
    Boolean otelDirectMetricsClosedRejected = null;
    boolean failed = duplicateToolError != null;
    String errorMessage = duplicateToolError;
    try (var ish = new IshClient(Path.of(System.getenv("ISH_NATIVE_LIBRARY")));
        var attachedSecretMasker =
            kind.equals("secret_masker_attachment")
                ? new SecretMasker(ish, List.of("private-token-456"))
                : null;
        var attachedDataPolicy =
            kind.equals("data_policy_handle_attachment")
                ? new DataPlanePolicy(ish, List.of(), null, true, true, List.of())
                : null;
        var attachedObjectTable =
            (kind.equals("object_table_handle_resolution") || kind.equals("object_table_binary_reference_resolution"))
                ? new DataTables.ObjectTable(ish) : null;
        var attachedBlobTable = kind.equals("blob_table_reference_resolution")
            ? new DataTables.BlobTable(ish, testCase.path("storage_path").asText()) : null) {
      if (attachedSecretMasker != null)
        request.secretMaskerHandle(attachedSecretMasker.handle());
      if (attachedDataPolicy != null)
        request.dataPolicyHandle(attachedDataPolicy.handle());
      PersistenceStore agentPersistenceStore = null;
      ConformanceStorageConnector agentTraceConnector = testCase.path("storage_connector_test").asBoolean()
          ? new ConformanceStorageConnector() : null;
      RunnerCheckpointStore runnerCheckpointStore = null;
      if (kind.equals("agent_trace_context")) {
        agentPersistenceStore = agentTraceConnector != null
            ? PersistenceStore.fromConnector(ish, agentTraceConnector, "Memory", 1024, "Reject")
            : new PersistenceStore(ish, null, "Memory", null, null);
        request.persistenceHandle(agentPersistenceStore.handle());
      }
      if (kind.equals("agent_checkpoint") || kind.equals("agent_checkpoint_stream")
          || testCase.path("agent_checkpoint_reconcile").asBoolean()) {
        String checkpointPath = Path.of(System.getProperty("java.io.tmpdir"),
            "ish-conformance-runner-checkpoint-" + System.nanoTime() + ".sqlite").toString();
        runnerCheckpointStore = new RunnerCheckpointStore(ish, checkpointPath);
        request.persistenceHandle(runnerCheckpointStore.handle());
      }
      if (kind.equals("agent_checkpoint_stream") && runnerCheckpointStore != null) {
        try {
          JsonNode firstResult = ish.streamAgent(request, event -> {});
          request.resumeCheckpoint(true);
          result = ish.streamAgent(request, event -> {});
          String runId = testCase.path("agent_options").path("checkpoint_run_id").asText();
          JsonNode checkpoint = runnerCheckpointStore.get(runId);
          runnerCheckpointStore.flush();
          boolean missingGetIsNull = runnerCheckpointStore.get("missing-conformance-run") == null;
          String missingReconcileError = "";
          try {
            runnerCheckpointStore.reconcile("missing-conformance-run", 1, 0,
                JSON.createObjectNode().put("checkpoint_version", 1));
          } catch (RuntimeException error) { missingReconcileError = error.getMessage(); }
          checkpointResults = JSON.createObjectNode()
              .put("first_content", firstResult.path("content").asText())
              .put("resumed_content", result.path("content").asText())
              .put("checkpoint_status", checkpoint.path("status").asText())
              .put("checkpoint_present", checkpoint != null && !checkpoint.isNull())
              .put("store_flush_succeeded", true)
              .put("missing_get_is_null", missingGetIsNull)
              .put("missing_reconcile_rejected", !missingReconcileError.isEmpty())
              .put("missing_reconcile_error_contains", missingReconcileError.contains("does not exist") ? "does not exist" : "");
        } catch (RuntimeException error) {
          failed = true;
          errorMessage = error.toString();
        }
      } else if (testCase.path("security_policy").asBoolean()) {
        var sanitizerContextWasNull = new java.util.concurrent.atomic.AtomicBoolean(false);
        var callbackPayloadLength = new java.util.concurrent.atomic.AtomicReference<Integer>();
        try (var defaultPermissions = new PermissionsManager(ish);
            var permissions =
                new PermissionsManager(
                    ish,
                    List.of(
                        new PermissionsManager.Rule(List.of("/safe/*"), List.of("read"), "allow")),
                    "deny");
            var policy =
                new DataPlanePolicy(
                    ish,
                    List.of(new DataPlanePolicy.Rule("worker", "fetch", "summarize", "allow")),
                    "deny",
                    true,
                    true,
                    List.of());
            var defaultPolicy = new DataPlanePolicy(ish);
            var callbackPolicy =
                new DataPlanePolicy(
                    ish,
                    List.of(),
                    "allow",
                    false,
                    false,
                    List.of(),
                    callbackRequest -> {
                      if ("sanitize".equals(callbackRequest.path("action").asText())) {
                        sanitizerContextWasNull.set(
                            List.of("calling_agent", "source_tool", "target_tool").stream()
                                .allMatch(key -> callbackRequest.path(key).isNull()));
                        return Map.of("allowed", true, "sanitized_payload", "sanitized");
                      }
                      int currentPayloadLength = callbackRequest.path("payload_length").asInt();
                      callbackPayloadLength.compareAndSet(null, currentPayloadLength);
                      return Map.of("allowed", currentPayloadLength == 6);
                    });
            var masker =
                new SecretMasker(
                    ish, List.of(), new SecretMasker.Options("session-a", "tenant-a", 60))) {
          JsonNode decision = permissions.explain("read", "/safe/config");
          String secretReference = masker.register("secret-value", "conformance");
          securityResults =
              JSON.createObjectNode()
                  .put("permissions_default_allow", defaultPermissions.check("read", "/unmatched"))
                  .put("permissions_explicit_allow", permissions.check("read", "/safe/config"))
                  .put("permissions_default_deny", permissions.check("write", "/unmatched"))
                  .put("permissions_explain_source", decision.path("source").asText())
                  .put("permissions_matched_pattern", decision.path("matched_pattern").asText())
                  .put("policy_explicit_allow", policy.check("worker", "fetch", "summarize"))
                  .put("policy_default_deny", policy.check("worker", "other", "summarize"))
                  .put(
                      "policy_omitted_default_allow",
                      defaultPolicy.check("worker", "source", "target"))
                  .put(
                      "policy_callback_payload_allowed",
                      callbackPolicy.check("worker", "source", "target", "é🙂"))
                  .put(
                      "policy_callback_payload_denied",
                      callbackPolicy.check("worker", "source", "target", "123"))
                  .put("policy_callback_payload_length_utf8", callbackPayloadLength.get())
                  .put("policy_callback_sanitized", callbackPolicy.sanitize("input"))
                  .put("policy_callback_missing_context_is_null", sanitizerContextWasNull.get())
                  .put("sanitized", policy.sanitize("password=hunter2 alice@example.com"))
                  .put("masker_session_id", masker.sessionId())
                  .put("masker_tenant_id", masker.tenantId())
                  .put("masker_default_ttl_secs", masker.defaultTtlSecs())
                  .put("masker_token_present", masker.hasToken(secretReference))
                  .put("masker_token_valid", masker.isValidToken(secretReference))
                  .put("masker_resolved_secret", masker.resolveSecretReference(secretReference));
        }
      }
      abi = ish.invoke("abi.schema", JSON.createObjectNode());
      IshClient planningCallbackClient =
          kind.equals("plan_agent_tool")
              ? new IshClient(Path.of(System.getenv("ISH_NATIVE_LIBRARY")))
              : null;
      Plan planningPlan = planningCallbackClient == null ? null : new Plan(planningCallbackClient);
      if (planningPlan != null) {
        JsonNode planTool = planningPlan.agentTools().get(0);
        request.tool(
            planTool.path("name").asText(),
            planTool.path("description").asText(),
            planTool.path("parameters"),
            arguments -> {
              List<JsonNode> steps = new ArrayList<>();
              arguments.path("steps").forEach(step -> steps.add(step.deepCopy()));
              String markdown = planningPlan.update(steps);
              ObjectNode capturedPlan = JSON.createObjectNode();
              capturedPlan.set("steps", JSON.valueToTree(planningPlan.steps()));
              capturedPlan.put("markdown", markdown);
              planResultHolder.set(capturedPlan);
              return markdown;
            });
      }
      DataTables.BlobTable virtualizationBlobTable = null;
      if (kind.equals("auto_virtualize_large_tool_output")) {
        virtualizationBlobTable = new DataTables.BlobTable(ish);
        request
            .autoVirtualize(true)
            .virtualizeThreshold(testCase.path("virtualize_threshold").asInt())
            .blobTableHandle(virtualizationBlobTable.getHandle());
      }
      if (attachedObjectTable != null) {
        byte[] payload = testCase.has("object_table_payload_bytes")
            ? JSON.treeToValue(testCase.path("object_table_payload_bytes"), byte[].class)
            : testCase.path("object_table_payload").asText().getBytes(java.nio.charset.StandardCharsets.UTF_8);
        String reference = attachedObjectTable.store(payload);
        if (!reference.equals(testCase.path("object_table_reference").asText()))
          throw new IllegalStateException("ObjectTable fixture reference mismatch: " + reference);
        request.objectTableHandle(attachedObjectTable.getHandle());
      }
      if (attachedBlobTable != null) {
        byte[] payload = testCase.has("blob_payload_bytes")
            ? JSON.treeToValue(testCase.path("blob_payload_bytes"), byte[].class)
            : testCase.path("blob_payload").asText().getBytes(java.nio.charset.StandardCharsets.UTF_8);
        var stored = attachedBlobTable.store(payload, "application/octet-stream", null);
        if (!stored.reference().equals(testCase.path("blob_reference").asText()))
          throw new IllegalStateException("BlobTable fixture reference mismatch: " + stored.reference());
        request.blobTableHandle(attachedBlobTable.getHandle());
      }
      Path durableMemoryRoot = testCase.path("durable_memory").asBoolean()
          ? Files.createTempDirectory("ish-conformance-memory-db-") : null;
      PersistenceStore durableMemoryPersistence = durableMemoryRoot != null
          ? new PersistenceStore(ish, durableMemoryRoot.resolve("memory.sqlite3").toString(), "DiskSync", null, "Reject") : null;
      MemoryStore portableMemory = null;
      if (testCase.path("memory_store").asBoolean()) {
        portableMemory = durableMemoryPersistence == null
            ? new MemoryStore(ish, "team")
            : new MemoryStore(ish, durableMemoryPersistence, "conformance-memory-user-a", "team");
        portableMemory.store("default-note", "Remember the shared API.");
        portableMemory.store("invoice", "Quartz ledger invoice INV-42.", "project");
        portableMemory.store("empty-scope-note", "A deliberate empty scope.", "");
        portableMemory.attachTools(request);
        request.systemPrompt(
            "Follow the user instruction exactly.\n\n" + portableMemory.systemPromptBlock());
      }
      SkillCatalog agentSkillCatalog = null;
      Path skillReferenceRoot = null;
      if (kind.equals("skill_tool_activation") || kind.equals("skill_tool_roundtrip") || kind.equals("skill_bundle_tool_activation")) {
        agentSkillCatalog = new SkillCatalog(ish);
        agentSkillCatalog.register(
            "incident-review", "Review incident evidence", "Use the timestamped source notes.");
        if (kind.equals("skill_tool_roundtrip")) {
          skillReferenceRoot = Files.createTempDirectory("ish-conformance-agent-skill-");
          Path skillDir = Files.createDirectories(skillReferenceRoot.resolve("field-guide"));
          Path referenceDir = Files.createDirectories(skillDir.resolve("references"));
          Files.writeString(
              skillDir.resolve("SKILL.md"),
              "---\n"
                  + "name: field-guide\n"
                  + "description: Read trace detail\n"
                  + "---\n"
                  + "# Field Guide\n"
                  + "Use trace ids.\n");
          Files.writeString(referenceDir.resolve("trace.md"), "trace-id: span-7\n");
          agentSkillCatalog.addSearchPath(skillReferenceRoot.toString());
        }
        agentSkillCatalog.attachTools(request, 1);
        if (kind.equals("skill_bundle_tool_activation")) {
          ObjectNode parameters = JSON.createObjectNode().put("type", "object");
          parameters.putObject("properties").putObject("case_id").put("type", "string");
          parameters.putArray("required").add("case_id");
          var toolOptions = agentSkillCatalog.bindTool(new IshClient.AgentToolOptions(), "incident-review");
          request.tool(
              "review_document",
              "Review a case document.",
              parameters,
              (arguments, cancellationToken) -> {
                toolArguments.add(arguments.path("case_id").asText());
                return "bundle-tool-result";
              },
              toolOptions);
        }
      }
      AsyncDelegationFleet asyncFleet = null;
      if (kind.equals("async_delegation")) {
        asyncFleet = new AsyncDelegationFleet(ish);
        asyncFleet.registerSubagent(
            "worker",
            prompt -> java.util.concurrent.CompletableFuture.completedFuture("done:" + prompt));
        asyncFleet.addTools(request);
      }
      if (testCase.path("context_state").asBoolean()) {
        try (var context = new ContextStore(ish)) {
          long revision =
              context.setWithRevision(
                  "conformance", testCase.path("context_value"), "system", "", null, null);
          JsonNode value = context.get("conformance").path("value");
          boolean existed = context.has("conformance");
          boolean deleted = context.delete("conformance");
          state = JSON.createObjectNode().put("revision", revision).set("value", value.deepCopy());
          ((ObjectNode) state)
              .put("existed", existed)
              .put("deleted", deleted)
              .put("exists_after_delete", context.has("conformance"));
        }
        if (testCase.path("durable_state").asBoolean()) {
          Path durableContextRoot = Files.createTempDirectory("ish-conformance-context-db-");
          try (var persistence = new PersistenceStore(ish, durableContextRoot.resolve("context.sqlite3").toString(), "DiskSync", null, "Reject");
              var first = new ContextStore(ish, persistence, "conformance-context-user-a");
              var second = new ContextStore(ish, persistence, "conformance-context-user-a")) {
            first.set("profile", Map.of("scope", "user", "theme", "dark"));
            second.set("locale", "en-US");
            try (var reopened = new ContextStore(ish, persistence, "conformance-context-user-a");
                var isolated = new ContextStore(ish, persistence, "conformance-context-user-b")) {
              durableStateResults = JSON.createObjectNode()
                  .set("context_reopened_value", reopened.get("profile").path("value").deepCopy());
              ((ObjectNode) durableStateResults).put("context_namespace_isolated", !isolated.has("profile"));
              ((ObjectNode) durableStateResults).put("context_multi_handle_shared_entries",
                  "en-US".equals(first.get("locale").path("value").asText())
                      && "dark".equals(second.get("profile").path("value").path("theme").asText()));
            }
          }
          try (var paths = Files.walk(durableContextRoot)) {
            for (Path path : paths.sorted(java.util.Comparator.reverseOrder()).toList()) Files.deleteIfExists(path);
          }
        }
      }
      if (testCase.path("context_document").asBoolean()) {
        String documentSource =
            "# Ledger Manual\n\n"
                + "The quartz ledger uses a rotating cipher.\n"
                + "Aster protocol differs from the quartz ledger.\n";
        try (var context = new ContextStore(ish, System.getenv("ISH_CONFORMANCE_STORAGE_DIR"));
            var index = new DocumentIndex(ish, documentSource)) {
          context.set("manual", documentSource);
          documentResults =
              JSON.createObjectNode()
                  .put("search", context.searchDocument("manual", "quartz rotating cipher", 2))
                  .put("read", context.readDocument("manual", 4, 4, null, false))
                  .put("sections", context.listSections("manual"))
                  .put("section", context.section("manual", "Ledger Manual", null, null))
                  .put("index_inspect", index.inspect())
                  .put("index_search", index.search("rotating cipher", 2))
                  .put(
                      "index_compare",
                      index.compare(
                          List.of(
                              Map.of("label", "Quartz", "query", "quartz"),
                              Map.of("label", "Aster", "query", "aster")),
                          1))
                  .put("index_full_read", index.read(1, null, null, true));
          ((ObjectNode) documentResults).set("index_stats", index.stats());
          context.set("json-config", Map.of("service", Map.of("name", "ledger", "port", 8123)));
          ((ObjectNode) documentResults).set("lines", context.readLines("manual", 3, 4));
          ((ObjectNode) documentResults).set("bytes", context.readBytes("manual", 0, 18));
          ((ObjectNode) documentResults)
              .put("formatted_slice", context.readFormattedSlice("manual", 3, 4));
          ((ObjectNode) documentResults)
              .put("formatted_search", context.searchFormatted("manual", "Aster", false, 1));
          ((ObjectNode) documentResults)
              .set("grep", JSON.valueToTree(context.grep("manual", "quartz|Aster", 0, 1)));
          ((ObjectNode) documentResults).put("list_formatted", context.listFormatted());
          ((ObjectNode) documentResults)
              .put("project", context.project("json-config", "service.name"));
          long patchRevision =
              context.patch("json-config", "service.name", "catalog", "system", 1L);
          context.set("editable", "alpha\nbeta\n");
          long appendRevision = context.append("editable", "gamma\n", "auditor", 1L);
          long replaceRevision = context.replaceLines("editable", 2, 2, "BETA", "auditor", 2L);
          context.writeFile("notes.txt", "shared storage note\n");
          List<JsonNode> contextTools = context.agentTools("conformance", "manual");
          JsonNode blackboardTool =
              contextTools.stream()
                  .filter(item -> "blackboard".equals(item.path("name").asText()))
                  .findFirst()
                  .orElseThrow();
          String blackboardOperation = blackboardTool.path("operation").asText();
          ObjectNode blackboardPayload =
              ((ObjectNode) blackboardTool.path("base_payload").deepCopy())
                  .put("action", "write")
                  .put("key", "blackboard-note")
                  .put("content", "shared working note");
          ish.invoke(blackboardOperation, blackboardPayload);
          blackboardPayload.put("action", "read");
          String blackboardRead =
              ish.invoke(blackboardOperation, blackboardPayload).path("output").asText();
          context.set("revision-conflict", "initial");
          boolean conflictDetected = false;
          try {
            context.setWithRevision("revision-conflict", "stale", "system", "", null, 0L);
          } catch (IshClient.IshException error) {
            conflictDetected = error.getMessage().contains("Conflict on key");
          }
          var compareQueries =
              List.of(
                  Map.of("label", "Quartz", "query", "quartz"),
                  Map.of("label", "Aster", "query", "aster"));
          context.set("default-lines", "alpha\nbeta\n");
          long defaultReplaceRevision = context.replaceLines("default-lines", 2, 2, "BETA");
          context.set("default-json", Map.of("service", Map.of("name", "before")));
          long defaultPatchRevision = context.patch("default-json", "service.name", "after");
          context.set("explicit-default-json", Map.of("service", Map.of("name", "before")));
          long explicitDefaultPatchRevision =
              context.patch("explicit-default-json", "service.name", "after", "system", null);
          ObjectNode defaultOverloads =
              JSON.createObjectNode()
                  .put(
                      "document_search",
                      context
                          .searchDocument("manual", "quartz rotating cipher")
                          .equals(context.searchDocument("manual", "quartz rotating cipher", 6)))
                  .put(
                      "document_read",
                      context
                          .readDocument("manual")
                          .equals(context.readDocument("manual", 1, null, null, false)))
                  .put(
                      "document_compare",
                      context
                          .compareDocument("manual", compareQueries)
                          .equals(context.compareDocument("manual", compareQueries, 1)))
                  .put(
                      "grep",
                      context
                          .grep("manual", "quartz|Aster")
                          .equals(context.grep("manual", "quartz|Aster", 2, 20)))
                  .put(
                      "document_index_search",
                      index.search("rotating cipher").equals(index.search("rotating cipher", 6)))
                  .put(
                      "document_index_compare",
                      index.compare(compareQueries).equals(index.compare(compareQueries, 1)))
                  .put("document_index_read", index.read().equals(index.read(1, null, null, false)))
                  .put(
                      "replace_lines",
                      defaultReplaceRevision == 2
                          && context
                              .get("default-lines")
                              .path("value")
                              .asText()
                              .equals("alpha\nBETA"))
                  .put(
                      "patch",
                      defaultPatchRevision == explicitDefaultPatchRevision
                          && defaultPatchRevision == 2
                          && context
                              .get("default-json")
                              .path("value")
                              .equals(context.get("explicit-default-json").path("value")))
                  .put(
                      "section",
                      context.section("manual").equals(context.section("manual", "", null, null)));
          ObjectNode negativeLimitErrors =
              JSON.createObjectNode()
                  .put("read_lines", errorText(() -> context.readLines("manual", -1, 1)))
                  .put("read_bytes", errorText(() -> context.readBytes("manual", 0, -1)))
                  .put("grep", errorText(() -> context.grep("manual", "quartz", -1, 20)))
                  .put(
                      "search_formatted",
                      errorText(() -> context.searchFormatted("manual", "quartz", false, -1)))
                  .put(
                      "document_search",
                      errorText(() -> context.searchDocument("manual", "quartz", -1)))
                  .put(
                      "document_compare",
                      errorText(() -> context.compareDocument("manual", compareQueries, -1)))
                  .put("document_read", errorText(() -> context.readDocument("manual", -1)))
                  .put(
                      "section",
                      errorText(() -> context.section("manual", "Ledger Manual", -1, null)));
          boolean indexCloseIdempotent = true;
          try {
            index.close();
          } catch (RuntimeException error) {
            indexCloseIdempotent = false;
          }
          try {
            index.close();
          } catch (RuntimeException error) {
            indexCloseIdempotent = false;
          }
          boolean indexPostCloseRejected = errorText(() -> index.search("quartz")) != null;
          ((ObjectNode) documentResults)
              .put("patch_revision", patchRevision)
              .put("patched_project", context.project("json-config", "service.name"))
              .put("append_revision", appendRevision)
              .put("replace_revision", replaceRevision)
              .put("edited_text", context.get("editable").path("value").asText());
          ((ObjectNode) documentResults).put("storage_file_content", context.readFile("notes.txt"));
          ((ObjectNode) documentResults)
              .set(
                  "context_tool_names",
                  JSON.valueToTree(
                      contextTools.stream().map(item -> item.path("name").asText()).toList()));
          ((ObjectNode) documentResults).put("blackboard_read", blackboardRead);
          ((ObjectNode) documentResults).put("revision_conflict_detected", conflictDetected);
          ((ObjectNode) documentResults).put("list_formatted", context.listFormatted());
          ((ObjectNode) documentResults).set("default_overloads_match_explicit", defaultOverloads);
          ((ObjectNode) documentResults).set("negative_limit_errors", negativeLimitErrors);
          ((ObjectNode) documentResults).put("index_close_idempotent", indexCloseIdempotent);
          ((ObjectNode) documentResults).put("index_post_close_rejected", indexPostCloseRejected);
        }
      }
      if (testCase.path("sandbox_web").asBoolean()) {
        try (var sandbox = new Sandbox(ish, ".")) {
          List<String> filesystemNames =
              sandbox.agentTools().stream().map(tool -> tool.path("name").asText()).toList();
          List<String> webNames =
              WebTools.agentTools(ish).stream().map(tool -> tool.path("name").asText()).toList();
          Path boundaryRoot = Files.createTempDirectory("ish-conformance-sandbox-");
          JsonNode boundaries;
          JsonNode filesystemOperations;
          try (var boundarySandbox = new Sandbox(ish, boundaryRoot.toString())) {
            boundarySandbox.writeFile("bounds.txt", "first\nsecond\n");
            String zeroLimitOutput = boundarySandbox.readFile("bounds.txt", 1, 0);
            String offsetOnlyOutput = boundarySandbox.readFile("bounds.txt", 2);
            String limitOnlyOutput = boundarySandbox.readFileWithLimit("bounds.txt", 1);
            boundarySandbox.writeFile("nonempty/child.txt", "payload\n");
            String nonrecursiveDeleteOutput = boundarySandbox.delete("nonempty");
            String recursiveDeleteOutput = boundarySandbox.delete("nonempty", true);
            JsonNode deleteDescriptor =
                sandbox.agentTools().stream()
                    .filter(item -> item.path("name").asText().equals("delete"))
                    .findFirst()
                    .orElseThrow();
            boolean toolRecursiveDefault =
                deleteDescriptor.path("base_payload").path("recursive").asBoolean(false);
            boundarySandbox.writeFile("tool-default-delete/child.txt", "payload\n");
            String toolDefaultDeleteOutput =
                boundarySandbox.delete("tool-default-delete", toolRecursiveDefault);
            boolean negativeReadLimitRejected = false;
            try {
              boundarySandbox.readFile("bounds.txt", 1, -1);
            } catch (RuntimeException expectedInvalidLimit) {
              negativeReadLimitRejected = true;
            }
            boolean zeroTimeoutRejected = false;
            try {
              boundarySandbox.executeProcess("true", 0, null, null);
            } catch (RuntimeException timeoutError) {
              zeroTimeoutRejected =
                  timeoutError
                      .toString()
                      .toLowerCase()
                      .contains("timeout must be greater than zero");
            }
            boolean invalidProcessOptionRejected = false;
            try {
              boundarySandbox.executeProcessSandbox("true", 5_000, -1L, null);
            } catch (RuntimeException invalidLimitError) {
              invalidProcessOptionRejected = true;
            }
            boundaries =
                JSON.createObjectNode()
                    .put("zero_limit_empty", zeroLimitOutput.equals("(empty file)"))
                    .put(
                        "read_offset_only_uses_default_limit",
                        offsetOnlyOutput.contains("second") && !offsetOnlyOutput.contains("first"))
                    .put(
                        "read_limit_only_uses_default_offset",
                        limitOnlyOutput.contains("first") && !limitOnlyOutput.contains("second"))
                    .put(
                        "default_delete_is_nonrecursive",
                        nonrecursiveDeleteOutput.startsWith("Error deleting"))
                    .put(
                        "explicit_recursive_delete_succeeds",
                        recursiveDeleteOutput.startsWith("Successfully deleted"))
                    .put(
                        "filesystem_tool_recursive_default_succeeds",
                        toolRecursiveDefault
                            && toolDefaultDeleteOutput.startsWith("Successfully deleted"))
                    .put("negative_read_limit_rejected", negativeReadLimitRejected)
                    .put("zero_timeout_rejected", zeroTimeoutRejected)
                    .put("invalid_process_option_rejected", invalidProcessOptionRejected);
            String writeOutput = boundarySandbox.writeFile(
                "operations/docs/readme.txt", "alpha beta\nsecond line\n");
            String editOutput = boundarySandbox.editFile(
                "operations/docs/readme.txt", "alpha", "gamma");
            String editedContent = boundarySandbox.readFile("operations/docs/readme.txt");
            String listing = boundarySandbox.list("operations/docs");
            String globResults = boundarySandbox.glob("*.txt", "operations/docs");
            String grepResults = boundarySandbox.grep("gamma", "operations/docs");
            var processResult = boundarySandbox.executeProcess(
                "printf sandbox-process-ok", 5_000, null, null);
            var processSandboxResult = boundarySandbox.executeProcessSandbox(
                "printf sandbox-mode-parity-ok", 5_000, null, null);
            filesystemOperations = JSON.createObjectNode()
                .put("write_success", writeOutput.startsWith("Successfully wrote"))
                .put("edit_success", editOutput.startsWith("Successfully edited"))
                .put("edited_content_visible", editedContent.contains("1: gamma beta"))
                .put("listing_contains_file", listing.contains("readme.txt"))
                .put("glob_contains_file", globResults.contains("operations/docs/readme.txt"))
                .put("grep_contains_line", grepResults.contains("operations/docs/readme.txt:1: gamma beta"))
                .put("process_exit_zero", "sandbox-process-ok".equals(processResult.stdout())
                    && processResult.exitCode() != null && processResult.exitCode() == 0
                    && !processResult.timedOut())
                .put("process_sandbox_exit_zero", "sandbox-mode-parity-ok".equals(processSandboxResult.stdout())
                    && processSandboxResult.exitCode() != null && processSandboxResult.exitCode() == 0
                    && !processSandboxResult.timedOut());
          }
          try (var paths = Files.walk(boundaryRoot)) {
            paths
                .sorted(java.util.Comparator.reverseOrder())
                .forEach(
                    path -> {
                      try {
                        Files.deleteIfExists(path);
                      } catch (java.io.IOException error) {
                        throw new RuntimeException(error);
                      }
                    });
          }
          sandboxWebResults =
              JSON.createObjectNode()
                  .set("filesystem_tool_names", JSON.valueToTree(filesystemNames));
          var wasiResult = sandbox.runWasiModule(
              java.util.Base64.getDecoder().decode("AGFzbQEAAAABBAFgAAADAgEABwoBBl9zdGFydAAACgQBAgAL"));
          ((ObjectNode) sandboxWebResults)
              .set(
                  "wasi_execution",
                  JSON.createObjectNode()
                      .put("exit_code_zero", wasiResult.exitCode() == 0)
                      .put("timed_out_false", !wasiResult.timedOut())
                      .put("output_truncated_false", !wasiResult.outputTruncated())
                      .put("stdout_bytes", wasiResult.stdout().length)
                      .put("stderr_bytes", wasiResult.stderr().length));
          ((ObjectNode) sandboxWebResults).set("web_tool_names", JSON.valueToTree(webNames));
          ((ObjectNode) sandboxWebResults)
              .put("file_url_error", WebTools.fetchPage(ish, "file:///tmp/blocked", 64));
          ((ObjectNode) sandboxWebResults).set("filesystem_boundaries", boundaries);
          ((ObjectNode) sandboxWebResults).set("filesystem_operations", filesystemOperations);
          SecurityClient networkPolicy = new SecurityClient(ish);
          ((ObjectNode) sandboxWebResults)
              .set(
                  "network_domain_checks",
                  JSON.createObjectNode()
                      .put(
                          "allowed_subdomain",
                          networkPolicy.checkDomain(
                              "https://api.example.com/v1", List.of("*.example.com"), false))
                      .put(
                          "blocked_domain",
                          networkPolicy.checkDomain(
                              "https://blocked.test/v1", List.of("*.example.com"), false))
                      .put(
                          "default_allow",
                          networkPolicy.checkDomain("https://any.test/v1", List.of(), true)));
        }
      }
      if (testCase.path("kernel_isolation").asBoolean()) {
        try (var kernelSandbox = new Sandbox(ish, ".")) {
          String backend = kernelSandbox.kernelIsolationBackend();
          boolean safeOutcome = false;
          try {
            var kernelResult = kernelSandbox.executeKernelProcess(
                "printf 'kernel-parity-ok'", 5_000, null, null, false);
            safeOutcome = backend != null
                && backend.equals(kernelResult.isolationBackend())
                && kernelResult.exitCode() != null && kernelResult.exitCode() == 0
                && !kernelResult.timedOut() && kernelResult.stdout().contains("kernel-parity-ok");
          } catch (RuntimeException error) {
            safeOutcome = backend == null
                && error.toString().contains("Kernel isolation is unavailable; refusing to run unrestricted.");
          }
          if (!safeOutcome) throw new IllegalStateException("kernel isolation did not execute or fail closed");
          sandboxKernelIsolationResults = JSON.createObjectNode().put("safe_outcome_verified", true);
        }
      }
      if (testCase.path("protocol_adapters").asBoolean()) {
        var protocolMcp =
            new McpServer(
                ish,
                List.of(
                    new McpServer.Tool(
                        "increment",
                        arguments ->
                            java.util.concurrent.CompletableFuture.completedFuture(
                                JSON.getNodeFactory()
                                    .textNode(
                                        "incremented:" + (arguments.path("value").asInt() + 1))),
                        "Increment a value",
                        JSON.readTree(
                            "{\"type\":\"object\",\"properties\":{\"value\":{\"type\":\"integer\"}},\"required\":[\"value\"]}"),
                        null)),
                List.of(),
                List.of(),
                List.of(),
                "conformance",
                "1.0.0",
                null,
                null);
        JsonNode listed =
            protocolMcp
                .handleRequest(
                    JSON.readTree("{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}"))
                .toCompletableFuture()
                .join();
        JsonNode called =
            protocolMcp
                .handleRequest(
                    JSON.readTree(
                        "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"increment\",\"arguments\":{\"value\":4}}}"))
                .toCompletableFuture()
                .join();
        JsonNode toolError =
            ish.invoke(
                "mcp.server.complete_tool",
                JSON.valueToTree(
                    Map.of(
                        "id", 3,
                        "tool_error", Map.of("kind", "execution", "message", "fixture failed"),
                        "modern", true,
                        "server_name", "conformance",
                        "server_version", "1.0.0")));
        try (var router = new AgentProtocols.A2ARouter(ish);
            var limitedRouter = new AgentProtocols.A2ARouter(ish, 1);
            var acp =
                new AgentProtocols.ACPServer(
                    ish,
                    prompt ->
                        java.util.concurrent.CompletableFuture.completedFuture(
                            "handled: " + prompt));
            var stream = new AGUIStream(ish)) {
          router.registerEndpoint(
              "worker",
              message ->
                  java.util.concurrent.CompletableFuture.completedFuture(
                      JSON.getNodeFactory()
                          .textNode("received: " + message.path("payload").path("task").asText())));
          JsonNode answer =
              router
                  .request("client", "worker", "delegate", Map.of("task", "review"))
                  .toCompletableFuture()
                  .join();
          boolean a2aUnknownRecipientRejected = false;
          try {
            router
                .request("client", "missing", "delegate", Map.of("task", "review"))
                .toCompletableFuture()
                .join();
          } catch (RuntimeException ignored) {
            a2aUnknownRecipientRejected = router.history(null, null).size() == 1;
          }
          limitedRouter.registerEndpoint(
              "worker",
              message ->
                  java.util.concurrent.CompletableFuture.completedFuture(
                      JSON.getNodeFactory().textNode("accepted")));
          limitedRouter
              .request("client", "worker", "delegate", Map.of("task", "first"))
              .toCompletableFuture()
              .join();
          limitedRouter
              .request("client", "worker", "delegate", Map.of("task", "second"))
              .toCompletableFuture()
              .join();
          List<JsonNode> limitedHistory = limitedRouter.history(null, null);
          boolean a2aSingleCapacityOverrideEnforced =
              limitedHistory.size() == 1
                  && limitedHistory
                      .getFirst()
                      .path("payload")
                      .path("task")
                      .asText()
                      .equals("second");
          acp.handleMessage("{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"initialize\"}")
              .toCompletableFuture()
              .join();
          JsonNode created =
              acp.handleMessage("{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"session/create\"}")
                  .toCompletableFuture()
                  .join();
          String sessionId = created.path("result").path("sessionId").asText();
          JsonNode prompted =
              acp.handleMessage(
                      "{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"session/prompt\",\"params\":{\"sessionId\":\""
                          + sessionId
                          + "\",\"prompt\":\"check build\"}}")
                  .toCompletableFuture()
                  .join();
          stream.emit("thought", JSON.getNodeFactory().textNode("Analyzing"));
          stream.emit("token", JSON.getNodeFactory().textNode("ok"));
          stream.close();
          List<List<String>> agui = new ArrayList<>();
          for (var event : stream.events())
            agui.add(List.of(event.eventType(), event.data().asText()));
          protocolResults =
              JSON.createObjectNode()
                  .set(
                      "mcp_tool_names",
                      JSON.valueToTree(
                          List.of(
                              listed.path("result").path("tools").get(0).path("name").asText())));
          ((ObjectNode) protocolResults)
              .put(
                  "mcp_tool_result",
                  called.path("result").path("content").get(0).path("text").asText())
              .put("mcp_tool_error", toolError.path("result").path("content").get(0).path("text").asText())
              .put("a2a_answer", answer.asText())
              .put("a2a_history_count", router.history(null, null).size())
              .put("a2a_unknown_recipient_rejected", a2aUnknownRecipientRejected)
              .put("a2a_single_capacity_override_enforced", a2aSingleCapacityOverrideEnforced)
              .put("acp_answer", prompted.path("result").path("response").asText())
              .put("acp_status", acp.sessionStatus(sessionId));
          ((ObjectNode) protocolResults).set("agui_events", JSON.valueToTree(agui));

          AtomicBoolean resourceCallbackCalled = new AtomicBoolean();
          AtomicBoolean promptCallbackCalled = new AtomicBoolean();
          AtomicBoolean completionCallbackCalled = new AtomicBoolean();
          var validationServer =
              new McpServer(
                  ish,
                  List.of(),
                  List.of(
                      new McpServer.Resource(
                          "conformance://invalid-result",
                          "invalid",
                          uri -> {
                            resourceCallbackCalled.set(true);
                            try {
                              return java.util.concurrent.CompletableFuture.completedFuture(
                                  JSON.readTree(
                                      "{\"contents\":[{\"uri\":\"conformance://invalid-result\",\"text\":\"invalid\",\"blob\":\"aW52YWxpZA==\"}]}"));
                            } catch (java.io.IOException error) {
                              throw new RuntimeException(error);
                            }
                          },
                          null,
                          null)),
                  List.of(),
                  List.of(
                      new McpServer.Prompt(
                          "search",
                          arguments -> {
                            promptCallbackCalled.set(true);
                            try {
                              return java.util.concurrent.CompletableFuture.completedFuture(
                                  JSON.readTree(
                                      "{\"messages\":[{\"role\":\"system\",\"content\":\"invalid\"}]}"));
                            } catch (java.io.IOException error) {
                              throw new RuntimeException(error);
                            }
                          },
                          List.of(JSON.readTree("{\"name\":\"query\"}")),
                          null)),
                  "conformance",
                  "1.0.0",
                  null,
                  (reference, argument, context) -> {
                    completionCallbackCalled.set(true);
                    try {
                      return java.util.concurrent.CompletableFuture.completedFuture(
                          JSON.readTree("{\"completion\":{\"values\":[1]}}"));
                    } catch (java.io.IOException error) {
                      throw new RuntimeException(error);
                    }
                  });
          ObjectNode callbackValidation = JSON.createObjectNode();
          callbackValidation.set(
              "resource",
              callbackErrorSummary(
                  validationServer.handleRequest(
                      JSON.readTree(
                          "{\"jsonrpc\":\"2.0\",\"id\":6,\"method\":\"resources/read\",\"params\":{\"uri\":\"conformance://invalid-result\"}}"))));
          callbackValidation.set(
              "prompt",
              callbackErrorSummary(
                  validationServer.handleRequest(
                      JSON.readTree(
                          "{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"prompts/get\",\"params\":{\"name\":\"search\",\"arguments\":{}}}"))));
          callbackValidation.set(
              "completion",
              callbackErrorSummary(
                  validationServer.handleRequest(
                      JSON.readTree(
                          "{\"jsonrpc\":\"2.0\",\"id\":8,\"method\":\"completion/complete\",\"params\":{\"ref\":{\"type\":\"ref/prompt\",\"name\":\"search\"},\"argument\":{\"name\":\"query\",\"value\":\"x\"}}}"))));
          callbackValidation.set(
              "callbacks_invoked",
              JSON.valueToTree(
                  Map.of(
                      "resource",
                      resourceCallbackCalled.get(),
                      "prompt",
                      promptCallbackCalled.get(),
                      "completion",
                      completionCallbackCalled.get())));
          ((ObjectNode) protocolResults).set("callback_result_validation", callbackValidation);
        }
        List<String> transportCommand =
            JSON.readValue(
                System.getenv("ISH_CONFORMANCE_MCP_SERVER_COMMAND"),
                new TypeReference<List<String>>() {});
        Map<String, Object> transportResults = new LinkedHashMap<>();
        try (var transport =
            McpTransportClient.stdio(ish, transportCommand, null, null, 5.0)) {
          transportResults.put("generic_request_pong", transport.request("ping", null).path("pong").asBoolean());
          var transportTools = transport.listTools();
          transportResults.put(
              "tool_names",
              transportTools.stream().map(item -> item.path("name").asText()).toList());
          var echoArgs = JSON.createObjectNode().put("value", 7);
          transportResults.put("tool_result", transport.callTool("echo", echoArgs));
          var notifyArgs = JSON.createObjectNode().put("token", "step-1");
          transport.notify("notifications/progress", notifyArgs);
          Path notificationPath = Path.of(System.getenv("ISH_CONFORMANCE_MCP_NOTIFY_MARKER"));
          for (int attempt = 0; attempt < 100 && !Files.exists(notificationPath); attempt++)
            Thread.sleep(10);
          transportResults.put(
              "notification_received",
              Files.exists(notificationPath) ? JSON.readTree(notificationPath.toFile()) : null);
          transport.close();
          transport.close();
          boolean closedOperationRejected = false;
          try {
            transport.listTools();
          } catch (IllegalStateException expected) {
            closedOperationRejected = true;
          }
          transportResults.put("closed_operation_rejected", closedOperationRejected);
        }
        ((ObjectNode) protocolResults).set("mcp_transport", JSON.valueToTree(transportResults));
        Map<String, Object> httpTransportResults = new LinkedHashMap<>();
        try (var httpTransport =
            McpTransportClient.http(
                ish,
                System.getenv("ISH_CONFORMANCE_MOCK_URL") + "/mcp",
                Map.of("X-ISH-Conformance", "mcp-http"),
                5.0)) {
          var httpPong = httpTransport.request("ping", null);
          httpTransportResults.put("generic_request_pong", httpPong.path("pong").asBoolean());
          httpTransportResults.put(
              "custom_header_forwarded", httpPong.path("customHeaderReceived").asBoolean());
          var httpTools = httpTransport.listTools();
          httpTransportResults.put(
              "tool_names",
              httpTools.stream().map(item -> item.path("name").asText()).toList());
          httpTransportResults.put(
              "tool_result",
              httpTransport.callTool("echo", JSON.createObjectNode().put("value", 9)));
          httpTransport.notify(
              "notifications/progress", JSON.createObjectNode().put("token", "http-step-1"));
          var httpAfterNotify = httpTransport.request("ping", null);
          httpTransportResults.put(
              "notification_received", httpAfterNotify.path("notifications").get(0));
          httpTransport.close();
          httpTransport.close();
          boolean httpClosedOperationRejected = false;
          try {
            httpTransport.request("ping", null);
          } catch (IllegalStateException expected) {
            httpClosedOperationRejected = true;
          }
          httpTransportResults.put("closed_operation_rejected", httpClosedOperationRejected);
        }
        ((ObjectNode) protocolResults).set("mcp_http_transport", JSON.valueToTree(httpTransportResults));
      }
      if (testCase.path("skill_catalog").asBoolean()) {
        try (var skills = new SkillCatalog(ish)) {
          skills.register(
              "incident-review",
              "Review incident evidence",
              "Check the timeline and preserve supporting evidence.");
          skills.register(
              "deployment", "Deploy changes safely", "Confirm rollback steps before deployment.");
          String catalogPrompt = skills.catalogPrompt(10);
          String catalogCompactPrompt = skills.catalogPrompt(10, "compact");
          boolean invalidCatalogFormatRejected = false;
          try {
            skills.catalogPrompt(10, "unsupported");
          } catch (IshClient.IshException expected) {
            invalidCatalogFormatRejected = true;
          }
          List<String> searchNames = skills.search("incident", 5);
          var activation = skills.activateCurrent("incident-review", 1);
          var secondActivation = skills.activateCurrent("deployment", 1);
          Path skillRoot = Files.createTempDirectory("ish-conformance-skill-");
          Path skillDir = Files.createDirectories(skillRoot.resolve("field-guide"));
          Path referenceDir = Files.createDirectories(skillDir.resolve("references"));
          String referenceMarkdown =
              "---\n"
                  + "name: field-guide\n"
                  + "description: Read trace detail\n"
                  + "---\n"
                  + "# Field Guide\n"
                  + "Use trace ids.\n";
          Files.writeString(
              skillDir.resolve("SKILL.md"), referenceMarkdown, StandardCharsets.UTF_8);
          Files.writeString(
              referenceDir.resolve("trace.md"), "trace-id: span-7\n", StandardCharsets.UTF_8);
          var loadResult = skills.addSearchPath(skillRoot.toString());
          var duplicateLoadResult = skills.addSearchPath(skillRoot.toString());
          JsonNode referenceParsed = skills.parseMarkdown(referenceMarkdown);
          skills.register("retire-me", "Temporary", "Remove this skill");
          boolean removed = skills.remove("retire-me");
          boolean removedAgain = skills.remove("retire-me");
          ObjectNode skillsJson = JSON.createObjectNode();
          skillsJson.put("catalog_prompt", catalogPrompt);
          skillsJson.put("catalog_compact_prompt", catalogCompactPrompt);
          skillsJson.put("invalid_catalog_format_rejected", invalidCatalogFormatRejected);
          skillsJson.set("search_names", JSON.valueToTree(searchNames));
          skillsJson.put("activation_content", activation.content());
          skillsJson.put("second_activation_content", secondActivation.content());
          skillsJson.set("active_skills", JSON.valueToTree(skills.activeSkills()));
          skillsJson.set("evicted", JSON.valueToTree(secondActivation.evicted()));
          skillsJson.set(
              "reference_files",
              JSON.valueToTree(skills.listFiles(skillDir.toString(), "references")));
          skillsJson.put(
              "reference_text",
              skills.readReference(skillDir.toString(), "field-guide", "references/trace.md"));
          skillsJson.set("reference_frontmatter", referenceParsed.path("frontmatter").deepCopy());
          skillsJson.put("reference_body", referenceParsed.path("body").asText());
          skillsJson.set("loaded_skills", JSON.valueToTree(loadResult.loaded()));
          skillsJson.put("load_diagnostic_count", loadResult.diagnostics().size());
          skillsJson.set("duplicate_loaded_skills", JSON.valueToTree(duplicateLoadResult.loaded()));
          skillsJson.put("removed", removed);
          skillsJson.put("removed_again", removedAgain);
          skillsJson.put("removed_skill_is_missing", skills.get("retire-me") == null);
          Files.delete(referenceDir.resolve("trace.md"));
          Files.delete(referenceDir);
          Files.delete(skillDir.resolve("SKILL.md"));
          Files.delete(skillDir);
          Files.delete(skillRoot);
          skillResults = skillsJson;
        }
      }
      if (testCase.path("skill_catalog_limits").asBoolean()) {
        try (var skills = new SkillCatalog(ish)) {
          for (int index = 0; index < 41; index++) {
            String suffix = String.format("%02d", index);
            skills.register(
                "limit-probe-" + suffix, "Description " + index, "Skill content " + index);
          }
          String negativeSearchError = "";
          try {
            skills.search("limit-probe", -1);
          } catch (IshClient.IshException error) {
            negativeSearchError = error.getMessage();
          }
          String negativePromptError = "";
          try {
            skills.catalogPrompt(-1);
          } catch (IshClient.IshException error) {
            negativePromptError = error.getMessage();
          }
          ObjectNode limitResults = JSON.createObjectNode();
          limitResults.set("default_search_names", JSON.valueToTree(skills.search("limit-probe")));
          limitResults.set("zero_search_names", JSON.valueToTree(skills.search("limit-probe", 0)));
          limitResults
              .put("default_prompt", skills.catalogPrompt())
              .put("zero_prompt", skills.catalogPrompt(0))
              .put(
                  "explicit_prompt_contains_last_skill",
                  skills.catalogPrompt(41).contains("- **limit-probe-40**: Description 40"))
              .put("negative_search_error", negativeSearchError)
              .put("negative_prompt_error", negativePromptError);
          skillLimitResults = limitResults;
        }
      }
      if (testCase.path("prompt_helpers").asBoolean()) {
        var assembler = new PromptAssembler(ish);
        String assembled =
            assembler.assemble(
                "Base rules",
                List.of(new PromptAssembler.Subagent("researcher", "Find sources")),
                List.of(new PromptAssembler.ContextProjection("ticket", "T-42")),
                "Context tools available");
        promptResults =
            JSON.createObjectNode()
                .put("assembled_prompt", assembled)
                .set("cacheable_block", PromptCache.markCacheableText(ish, "stable instructions"));
      }
      if (testCase.path("data_plane_tables").asBoolean()) {
        Path blobDirectory = Files.createTempDirectory("ish-conformance-blob-");
        try (var objects = new DataTables.ObjectTable(ish);
            var blobs = new DataTables.BlobTable(ish, blobDirectory.toString());
            var uncached =
                new DataTables.BlobTable(ish, blobDirectory.resolve("zero-cache").toString(), 0L);
            var scratchpad = new LwwScratchpad(ish, "node-a")) {
          String objectReference = objects.store("portable object payload");
          String objectText = objects.getString(objectReference);
          boolean objectMissingIsNull = objects.get("missing-object-reference") == null;
          boolean objectContains = objects.contains(objectReference);
          int objectCountBeforeDelete = objects.size();
          String binaryObjectReference = objects.store(new byte[] {(byte) 255, 0});
          boolean binaryObjectIsNotText = objects.getString(binaryObjectReference) == null;
          boolean objectBinaryDeleted = objects.delete(binaryObjectReference);
          int objectCountAfterDelete = objects.size();
          objects.clear();
          int objectCountAfterClear = objects.size();
          var blob = blobs.store("portable blob payload", "text/plain", "conformance.txt");
          JsonNode cacheBefore = blobs.cacheStats();
          var defaultMimeBlob = blobs.store("default mime payload");
          String defaultMimeType =
              blobs.metadata(defaultMimeBlob.reference()).path("mime_type").asText();
          JsonNode metadata = blobs.metadata(blob.reference());
          String blobPath = blobs.getPath(blob.reference());
          boolean pathMatches =
              blobPath.equals(metadata.path("path").asText()) && Files.exists(Path.of(blobPath));
          boolean blobContains = blobs.contains(blob.reference());
          boolean blobHandle = DataTables.BlobTable.isBlobHandle(blob.reference());
          blobs.clear();
          JsonNode cacheAfterClear = blobs.cacheStats();
          boolean containsAfterClear = blobs.contains(blob.reference());
          var uncachedBlob = uncached.store("uncached blob", "text/plain", null);
          JsonNode overrideStats = uncached.cacheStats();
          long maxCapacity;
          try (var maxCapacityTable =
              new DataTables.BlobTable(
                  ish, blobDirectory.resolve("max-cache").toString(), 9_007_199_254_740_991L)) {
            maxCapacity = maxCapacityTable.cacheStats().path("cache_capacity_bytes").asLong();
          }
          boolean rejectsNegativeCapacity;
          try (var invalidCapacity =
              new DataTables.BlobTable(
                  ish, blobDirectory.resolve("negative-cache").toString(), -1L)) {
            rejectsNegativeCapacity = false;
          } catch (IshClient.IshException expected) {
            rejectsNegativeCapacity = true;
          }
          boolean rejectsUnsafeCapacity;
          try (var invalidCapacity =
              new DataTables.BlobTable(
                  ish, blobDirectory.resolve("unsafe-cache").toString(), 9_007_199_254_740_992L)) {
            rejectsUnsafeCapacity = false;
          } catch (IshClient.IshException expected) {
            rejectsUnsafeCapacity = true;
          }
          scratchpad.set("task", Map.of("phase", 1), 10);
          scratchpad.merge(
              Map.of(
                  "task",
                  Map.of("value", Map.of("phase", 0), "timestamp", 9, "node_id", "node-b")));
          scratchpad.merge(
              Map.of(
                  "task",
                  Map.of("value", Map.of("phase", 2), "timestamp", 10, "node_id", "node-z")));
          scratchpad.merge(
              Map.of(
                  "task",
                  Map.of("value", Map.of("phase", 3), "timestamp", 10, "node_id", "node-y")));
          JsonNode entry = scratchpad.export().path("task");
          dataPlaneResults =
              JSON.createObjectNode()
                  .put("object_text", objectText)
                  .put("object_missing_is_null", objectMissingIsNull)
                  .put("object_contains", objectContains)
                  .put("object_count_before_delete", objectCountBeforeDelete)
                  .put("object_binary_is_not_text", binaryObjectIsNotText)
                  .put("object_binary_deleted", objectBinaryDeleted)
                  .put("object_count_after_delete", objectCountAfterDelete)
                  .put("object_count_after_clear", objectCountAfterClear)
                  .put(
                      "blob_text",
                      new String(
                          blobs.get(blob.reference()), java.nio.charset.StandardCharsets.UTF_8))
                  .put("blob_mime_type", metadata.path("mime_type").asText())
                  .put("blob_default_mime_type", defaultMimeType)
                  .put(
                      "blob_cache_capacity_bytes",
                      cacheBefore.path("cache_capacity_bytes").asLong())
                  .put("blob_cached_bytes_before_clear", cacheBefore.path("cached_bytes").asLong())
                  .put("blob_path_matches_metadata", pathMatches)
                  .put("blob_contains", blobContains)
                  .put("blob_is_handle", blobHandle)
                  .put(
                      "blob_cached_bytes_after_clear",
                      cacheAfterClear.path("cached_bytes").asLong())
                  .put("blob_contains_after_clear", containsAfterClear)
                  .put(
                      "blob_override_capacity_bytes",
                      overrideStats.path("cache_capacity_bytes").asLong())
                  .put("blob_override_cached_bytes", overrideStats.path("cached_bytes").asLong())
                  .put(
                      "blob_override_text",
                      new String(uncached.get(uncachedBlob.reference()), StandardCharsets.UTF_8))
                  .put("blob_max_capacity_bytes", maxCapacity)
                  .put("blob_rejects_negative_capacity", rejectsNegativeCapacity)
                  .put("blob_rejects_unsafe_capacity", rejectsUnsafeCapacity)
                  .set("scratchpad_value", scratchpad.get("task"));
          ((ObjectNode) dataPlaneResults)
              .put("scratchpad_timestamp", entry.path("timestamp").asDouble())
              .put("scratchpad_node_id", entry.path("node_id").asText());
        }
        try (var paths = Files.walk(blobDirectory)) {
          for (Path path : paths.sorted(java.util.Comparator.reverseOrder()).toList())
            Files.deleteIfExists(path);
        }
      }
      if (kind.equals("portable_rust_helpers")) {
        ArrayNode validationProbes = JSON.createArrayNode();
        for (JsonNode probe : testCase.path("abi_validation_probes")) {
          String operation = probe.path("operation").asText();
          ObjectNode validationRequest = JSON.createObjectNode();
          validationRequest.put("operation", operation);
          validationRequest.set("payload", probe.path("payload").deepCopy());
          ObjectNode row = JSON.createObjectNode();
          row.put("operation", operation);
          row.put("probe_id", probe.path("probe_id").asText());
          row.set("validation", ish.invoke("abi.validate", validationRequest));
          validationProbes.add(row);
        }
        abiValidationProbeResults = validationProbes;
        try (var bm25 = new BM25Index(ish, 1.2, 0.4);
            var helperPermissions =
                new PermissionsManager(
                    ish, List.of(new PermissionsManager.Rule(List.of("secret/**"), List.of("read"), "deny")), "allow")) {
          Path environmentDirectory = Files.createTempDirectory("ish-conformance-env-");
          Path sourcePath = environmentDirectory.resolve("source.txt");
          Files.writeString(sourcePath, "environment baseline");
          var fingerprint = NativeUtilities.captureEnvironmentFingerprint(ish, environmentDirectory.toString(), 1L);
          var emptyFingerprint = NativeUtilities.captureEnvironmentFingerprint(ish, environmentDirectory.toString(), 0L);
          var maxSafeFingerprint = NativeUtilities.captureEnvironmentFingerprint(ish, environmentDirectory.toString(), 9_007_199_254_740_991L);
          var unchangedDrift = NativeUtilities.verifyEnvironmentIntegrity(ish, fingerprint.fileHashes(), environmentDirectory.toString());
          Files.writeString(sourcePath, "environment changed");
          var modifiedDrift = NativeUtilities.verifyEnvironmentIntegrity(ish, fingerprint.fileHashes(), environmentDirectory.toString());
          Files.delete(sourcePath);
          var deletedDrift = NativeUtilities.verifyEnvironmentIntegrity(ish, fingerprint.fileHashes(), environmentDirectory.toString());
          String abiGenericUnknownError = null;
          try { ish.invoke("not.a.real.operation", JSON.createObjectNode()); }
          catch (IshClient.IshException error) { abiGenericUnknownError = error.getMessage(); }
          boolean rejectsNegativeMaxFiles = false;
          try { NativeUtilities.captureEnvironmentFingerprint(ish, environmentDirectory.toString(), -1L); }
          catch (IllegalArgumentException expected) { rejectsNegativeMaxFiles = true; }
          boolean rejectsUnsafeMaxFiles = false;
          try { NativeUtilities.captureEnvironmentFingerprint(ish, environmentDirectory.toString(), 9_007_199_254_740_992L); }
          catch (IllegalArgumentException expected) { rejectsUnsafeMaxFiles = true; }
          Path offloadDirectory = Files.createTempDirectory("ish-conformance-offload-");
          var atLimit = ContextOffloader.offload(ish, "0123456789", 10,
              offloadDirectory.toString(), "tool", "span", 500);
          var offloaded = ContextOffloader.offload(ish, "0123456789", 4,
              offloadDirectory.toString(), "parity", "probe", 3);
          String offloadedValue = offloaded.orElseThrow();
          String artifactUri = offloadedValue.substring(offloadedValue.indexOf("file://"), offloadedValue.indexOf("]"));
          boolean artifactMatches = Files.readString(Path.of(java.net.URI.create(artifactUri))).equals("0123456789");
          boolean previewMatches = offloadedValue.contains("10 bytes offloaded") && offloadedValue.contains("Preview:\n012...");
          boolean rejectsNegativeOffloadMaxBytes = false;
          try { ContextOffloader.offload(ish, "x", -1, offloadDirectory.toString(), "tool", "span", 500); }
          catch (RuntimeException expected) { rejectsNegativeOffloadMaxBytes = true; }
          boolean rejectsNegativePreviewChars = false;
          try { ContextOffloader.offload(ish, "x", 0, offloadDirectory.toString(), "tool", "span", -1); }
          catch (RuntimeException expected) { rejectsNegativePreviewChars = true; }
          String invalidOutputError = null;
          try { ContextOffloader.offload(ish, null, 10_240, offloadDirectory.toString(), "tool", "span", 500); }
          catch (RuntimeException error) { invalidOutputError = error.getMessage(); }
          try (var paths = Files.walk(offloadDirectory)) {
            for (Path path : paths.sorted(java.util.Comparator.reverseOrder()).toList()) Files.deleteIfExists(path);
          }
          Files.delete(environmentDirectory);
          int firstId = bm25.addDocument("Aster deployment rollback", Map.of("tag", "ops"));
          bm25.addDocument("Beta incident");
          JsonNode decision = helperPermissions.explainFileTool("read_file", "secret/api-key");
          ObjectNode helperResults = JSON.createObjectNode();
          helperResults.set("bm25_tokens", JSON.valueToTree(bm25.tokenize("Aster BETA_2")));
          portableHelperResults = helperResults;
          String skillHandle = ish.invoke("skills.create", JSON.createObjectNode()).path("handle").asText();
          ish.invoke("skills.register", JSON.createObjectNode().put("handle", skillHandle)
              .put("name", "release").put("description", "release checks")
              .put("content", "Run tests before release."));
          JsonNode statelessActivation = ish.invoke("skills.activate_stateless", JSON.createObjectNode()
              .put("handle", skillHandle).put("name", "release").put("max_active", 1)
              .set("active_skills", JSON.valueToTree(List.of("previous"))));
          JsonNode skillGetDefault = ish.invoke("skills.get", JSON.createObjectNode()
              .put("handle", skillHandle).put("name", "release"));
          JsonNode skillGetDirectory = ish.invoke("skills.get", JSON.createObjectNode()
              .put("handle", skillHandle).put("name", "release").put("include_directory", true));
          ObjectNode providerRequest = JSON.createObjectNode().put("provider", "openai_chat")
              .put("model", "fixture-model").put("base_url", "https://fixture.example/v1///")
              .put("api_key", "fixture-key").put("max_output_tokens", 128)
              .put("retry_attempts", 2).put("prompt_cost_per_million_tokens", 1.0);
          JsonNode providerConfig = ish.invoke("model.provider.normalize", providerRequest);
          JsonNode sqliteConfig = ish.invoke("sqlite.dsn.parse", JSON.createObjectNode()
              .put("dsn", "sqlite:///tmp/ish-conformance.db"));
          JsonNode percentileConfig = ish.invoke("statistics.percentiles", JSON.createObjectNode()
              .set("values", JSON.valueToTree(List.of(1, 2, 3, 4))));
          ish.invoke("handle.close", JSON.createObjectNode().put("handle", skillHandle));
          ObjectNode operationProbes = JSON.createObjectNode();
          for (JsonNode probe : testCase.path("operation_probes")) {
            String operation = probe.path("operation").asText();
            String key = probe.path("key").asText(operation);
            operationProbes.set(key, ish.invoke(operation, probe.path("payload")));
          }
          ObjectNode centralizedOps = JSON.createObjectNode();
          ObjectNode skillActivationResult = JSON.createObjectNode();
          skillActivationResult.set("name", statelessActivation.path("name").deepCopy());
          skillActivationResult.set("content", statelessActivation.path("content").deepCopy());
          skillActivationResult.set("active_skills", statelessActivation.path("active_skills").deepCopy());
          skillActivationResult.set("evicted", statelessActivation.path("evicted").deepCopy());
          centralizedOps.set("skill_activation", skillActivationResult);
          ObjectNode providerResult = JSON.createObjectNode();
          providerResult.set("model", providerConfig.path("model").deepCopy());
          providerResult.set("base_url", providerConfig.path("base_url").deepCopy());
          providerResult.set("api_key", providerConfig.path("api_key").deepCopy());
          providerResult.set("max_output_tokens", providerConfig.path("max_output_tokens").deepCopy());
          providerResult.set("retry_attempts", providerConfig.path("retry_attempts").deepCopy());
          providerResult.set("prompt_cost_per_million_tokens", providerConfig.path("prompt_cost_per_million_tokens").deepCopy());
          centralizedOps.set("model_provider", providerResult);
          ObjectNode sqliteResult = JSON.createObjectNode();
          sqliteResult.set("scheme", sqliteConfig.path("scheme").deepCopy());
          sqliteResult.set("path", sqliteConfig.path("path").deepCopy());
          centralizedOps.set("sqlite_dsn", sqliteResult);
          centralizedOps.set("percentiles", percentileConfig.deepCopy());
          ObjectNode skillGetDirectoryResult = JSON.createObjectNode();
          skillGetDirectoryResult.put("default_omitted", !skillGetDefault.has("directory"));
          skillGetDirectoryResult.put("requested_included", skillGetDirectory.has("directory"));
          skillGetDirectoryResult.put("requested_is_null", skillGetDirectory.path("directory").isNull());
          centralizedOps.set("skill_get_directory", skillGetDirectoryResult);
          centralizedOps.set("operation_probes", operationProbes);
          helperResults.set("centralized_ops", centralizedOps);
          helperResults.put("abi_generic_sha256", ish.invoke("crypto.sha256", JSON.createObjectNode().put("text", "conformance")).path("sha256").asText());
          helperResults.put("abi_generic_unknown_error", abiGenericUnknownError);
          helperResults.put("bm25_doc_count", bm25.documentCount());
          helperResults.put("bm25_first_id", firstId);
          helperResults.set("bm25_search_ids", JSON.valueToTree(bm25.search("aster").stream().map(BM25Index.Hit::documentId).toList()));
          helperResults.set("bm25_search_metadata", bm25.search("aster").getFirst().metadata().deepCopy());
          helperResults.set("permission_file_tool_allowed", JSON.valueToTree(helperPermissions.checkFileTool("read_file", "secret/api-key")));
          helperResults.set("permission_explanation", decision);
          helperResults.set("permission_write_tool_allowed", JSON.valueToTree(helperPermissions.checkFileTool("write_file", "secret/config")));
          helperResults.set("permission_unknown_tool_allowed", JSON.valueToTree(helperPermissions.checkFileTool("custom_tool", "secret/api-key")));
          helperResults.set("permission_unknown_tool_explanation", JSON.valueToTree(helperPermissions.explainFileTool("custom_tool", "secret/api-key")));
          helperResults.put("environment_max_files_one_count", fingerprint.fileHashes().size());
          helperResults.put("environment_max_files_zero_count", emptyFingerprint.fileHashes().size());
          helperResults.put("environment_max_files_safe_boundary_count", maxSafeFingerprint.fileHashes().size());
          helperResults.put("environment_unchanged_empty", unchangedDrift.isEmpty());
          helperResults.put("environment_detects_modification", modifiedDrift.containsKey("source.txt") && !modifiedDrift.get("source.txt").current().equals(fingerprint.fileHashes().get("source.txt")));
          helperResults.put("environment_detects_deletion", deletedDrift.containsKey("source.txt") && deletedDrift.get("source.txt").current().equals("DELETED"));
          helperResults.put("environment_rejects_negative_max_files", rejectsNegativeMaxFiles);
          helperResults.put("environment_rejects_unsafe_max_files", rejectsUnsafeMaxFiles);
          helperResults.put("context_offload_exact_limit_returns_none", atLimit.isEmpty());
          helperResults.put("context_offload_over_limit_preview_matches", previewMatches);
          helperResults.put("context_offload_artifact_content_matches", artifactMatches);
          helperResults.put("context_offload_rejects_negative_max_bytes", rejectsNegativeOffloadMaxBytes);
          helperResults.put("context_offload_rejects_negative_preview_chars", rejectsNegativePreviewChars);
          helperResults.put("context_offload_invalid_output_error", invalidOutputError);
          if ((testCase.path("id").asText().equals("workflow_spec_validation") || testCase.path("id").asText().equals("workflow_fanout_conditional_loop_and_replay"))) {
            try (var graphStore = PersistenceStore.fromConnector(ish, new ConformanceStorageConnector(), "Memory", 1024L, "Reject")) {
              JsonNode branches = JSON.readTree("[{\"when\":{\"all\":[{\"op\":\"lt\",\"path\":\"score\",\"value\":0.8},{\"op\":\"gte\",\"path\":\"score\",\"value\":0}]},\"to\":\"draft\"}]");
              var graphCalls = new ConcurrentLinkedQueue<String>();
              var graph = new DurableWorkflow(ish, "conformance-graph-run", graphStore).entry("start")
                  .addNode("start", "noop").addMapNode("map", "map_item", "items", "mapped", 2)
                  .addNode("fork", "noop").addNode("branch_a", "branch_a").addNode("branch_b", "branch_b")
                  .addJoinNode("join", "noop").addNode("draft", "draft", JSON.createObjectNode().put("max_visits", 2)).addNode("verify", "noop")
                  .addEdge("start", "map").addEdge("map", "fork").addParallelEdges("fork", "branch_a", "branch_b")
                  .addEdge("branch_a", "join").addEdge("branch_b", "join").addEdge("join", "draft")
                  .addEdge("draft", "verify").addConditionalEdges("verify", branches, "END")
                  .setReducer("ordered", "append").setReducer("sum", "sum").maxSteps(24);
              JsonNode initial = JSON.readTree("{\"items\":[\"first\",\"second\",\"third\"],\"score\":0}");
              var graphStep = (DurableWorkflow.StepHandler) (name, input) -> {
                graphCalls.add(name);
                if (name.equals("map_item")) return input.path("item");
                if (name.equals("branch_a")) return JSON.readTree("{\"ordered\":[\"a\"],\"sum\":1}");
                if (name.equals("branch_b")) return JSON.readTree("{\"ordered\":[\"b\"],\"sum\":2}");
                if (name.equals("draft")) return JSON.createObjectNode().put("score", input.path("score").asDouble() + 0.4);
                return JSON.createObjectNode();
              };
              JsonNode graphResult = graph.run(initial, graphStep);
              int callsAfterFirst = graphCalls.size();
              JsonNode replayResult = graph.run(initial, graphStep);
              ObjectNode graphEvidence = JSON.createObjectNode();
              graphEvidence.put("status", graphResult.path("status").asText());
              graphEvidence.set("state", graphResult.path("state").deepCopy());
              graphEvidence.put("step_calls", callsAfterFirst);
              graphEvidence.put("replay_state_matches", graphResult.path("state").equals(replayResult.path("state")));
              graphEvidence.put("replay_added_calls", graphCalls.size() - callsAfterFirst);
              graphEvidence.put("map_calls", graphCalls.stream().filter("map_item"::equals).count());
              graphEvidence.put("branch_a_calls", graphCalls.stream().filter("branch_a"::equals).count());
              graphEvidence.put("branch_b_calls", graphCalls.stream().filter("branch_b"::equals).count());
              graphEvidence.put("draft_calls", graphCalls.stream().filter("draft"::equals).count());
              helperResults.set("workflow_execution", graphEvidence);
              if (testCase.path("id").asText().equals("workflow_fanout_conditional_loop_and_replay")) {
                java.util.function.BiFunction<PersistenceStore, String, ObjectNode> approvalTrial = (store, workflowId) -> {
                  var approvalCalls = new ConcurrentLinkedQueue<String>();
                  var approvalGraph = new DurableWorkflow(ish, workflowId, store).entry("prepare")
                      .addNode("prepare", "prepare")
                      .addNode("deploy", "deploy", JSON.createObjectNode().put("requires_approval", true))
                      .addEdge("prepare", "deploy").addEdge("deploy", "END");
                  DurableWorkflow.StepHandler approvalStep = (name, input) -> {
                    approvalCalls.add(name);
                    return JSON.createObjectNode().put(name.equals("prepare") ? "prepared" : "deployed", true);
                  };
                  JsonNode pending = approvalGraph.run(JSON.createObjectNode(), approvalStep);
                  String snapshotId = pending.path("snapshot_id").asText();
                  approvalGraph.approve(snapshotId);
                  JsonNode resumed = approvalGraph.run(JSON.createObjectNode(), approvalStep);
                  int afterResume = approvalCalls.size();
                  JsonNode replayed = approvalGraph.run(JSON.createObjectNode(), approvalStep);
                  return JSON.createObjectNode()
                      .put("pause_status", pending.path("status").asText())
                      .put("approval_node", pending.path("node_id").asText())
                      .put("pre_approval_callback_count", 1)
                      .put("resume_status", resumed.path("status").asText())
                      .put("post_resume_callback_count", afterResume)
                      .put("replay_status", replayed.path("status").asText())
                      .put("replay_added_calls", approvalCalls.size() - afterResume);
                };
                try (var sqliteApprovalStore = new PersistenceStore(ish, null, "Memory", 1024L, "Reject")) {
                  ObjectNode approvalEvidence = JSON.createObjectNode();
                  approvalEvidence.set("connector", approvalTrial.apply(graphStore, "conformance-graph-approval-connector"));
                  approvalEvidence.set("sqlite", approvalTrial.apply(sqliteApprovalStore, "conformance-graph-approval-sqlite"));
                  helperResults.set("workflow_approval_replay", approvalEvidence);
                }
              }
            }
          }
        }
      }
      if (kind.equals("host_object_table")) {
        var table = new DataTables.HostObjectTable();
        var value = new java.util.LinkedHashMap<String, Object>();
        value.put("value", "identity");
        String reference = table.store(value);
        Object fallback = new Object();
        table.store(value, "$REF:fixed");
        table.store(null, "$REF:null-value");
        boolean nullDelete = table.delete("$REF:null-value");
        boolean identityPreserved = table.get(reference) == value;
        boolean bareReferenceResolves = table.get("fixed") == value;
        boolean containsPrefixed = table.contains("$REF:fixed");
        boolean missingReturnsDefault = table.get("missing", fallback) == fallback;
        int countBeforeClear = table.size();
        table.clear();
        hostObjectTableResults =
            JSON.createObjectNode()
                .put("reference_prefix", reference.startsWith("$REF:"))
                .put("identity_preserved", identityPreserved)
                .put("bare_reference_resolves", bareReferenceResolves)
                .put("contains_prefixed", containsPrefixed)
                .put("missing_returns_default", missingReturnsDefault)
                .put("null_value_deletes", nullDelete)
                .put("count_before_clear", countBeforeClear)
                .put("count_after_clear", table.size());
      }
      if (kind.equals("host_context_non_json_value")) {
        try (var context = new ContextStore(ish)) {
          var value = new HostOnlyContextValue();
          value.self = value;
          long revision =
              context.setWithRevision("opaque", value, "system", "", null, null);
          long nullValueRevision = context.setHostValue("null-value", null);
          boolean nullValuePresent = context.has("null-value");
          boolean nullValueDeleted = context.delete("null-value");
          hostContextResults =
              JSON.createObjectNode()
                  .put("revision", revision)
                  .put("identity_preserved", context.getHostValue("opaque") == value)
                  .put("has_after_set", context.has("opaque"))
                  .put("prompt_contains_preview", context.prompt().contains("host-value-preview"))
                  .put("deleted", context.delete("opaque"))
                  .put("absent_after_delete", !context.has("opaque"))
                  .put("null_value_revision", nullValueRevision)
                  .put("null_value_present", nullValuePresent)
                  .put("null_value_deleted", nullValueDeleted)
                  .put("null_value_absent_after_delete", !context.has("null-value"));
        }
      }
      if (testCase.path("plan_state").asBoolean()) {
        try (var plan = new Plan(ish)) {
          JsonNode stepArray =
              JSON.valueToTree(
                  List.of(
                      Map.of(
                          "title", "Inspect", "status", "completed", "notes", "evidence collected"),
                      Map.of(
                          "id",
                          "custom",
                          "title",
                          "Implement",
                          "status",
                          "in_progress",
                          "notes",
                          "patch pending")));
          List<JsonNode> stepNodes = new ArrayList<>();
          stepArray.forEach(stepNodes::add);
          plan.update(stepNodes);
          planResults = JSON.createObjectNode().set("steps", JSON.valueToTree(plan.steps()));
          ((ObjectNode) planResults).put("markdown", plan.toMarkdown());
        }
      }
      if (testCase.path("agents_md_memory").asBoolean()) {
        var directory = java.nio.file.Files.createTempDirectory("ish-conformance-agents-md-");
        var path = directory.resolve("AGENTS.md");
        java.nio.file.Files.writeString(path, "# Project Notes\nExisting guidance.\n");
        try (var memory = new AgentsMdMemory(ish, path.toString())) {
          String initial = memory.load();
          memory.append("Use the shared API.");
          memory.appendPitfall("Avoid stale state", "cross-SDK");
          memoryResults =
              JSON.createObjectNode().put("initial", initial).put("final", memory.load());
        }
        java.nio.file.Files.deleteIfExists(path);
        java.nio.file.Files.deleteIfExists(directory);
      }
      if (testCase.path("event_bus").asBoolean()) {
        try (var bus = new EventBus(ish);
            var mailbox = new BoundedMailbox(ish)) {
          String subscription = bus.subscribe("tasks.ready");
          var payload = JSON.createObjectNode().put("task", "inspect").put("attempt", 2);
          bus.publish("tasks.ready", payload, "conformance");
          JsonNode poll = bus.poll(subscription);
          JsonNode event = bus.history().get(0);
          JsonNode polledPayload = JSON.readTree(poll.path("messages").path(0).asText());
          String defaultLimitSubscription = bus.subscribe("limit.default");
          for (int index = 0; index < 102; index++) {
            bus.publish(
                "limit.default", JSON.createObjectNode().put("sequence", index), "conformance");
          }
          JsonNode defaultLimitPoll = bus.poll(defaultLimitSubscription);
          String zeroLimitSubscription = bus.subscribe("limit.zero");
          for (int index = 0; index < 2; index++) {
            bus.publish(
                "limit.zero", JSON.createObjectNode().put("sequence", index), "conformance");
          }
          JsonNode zeroLimitPoll = bus.poll(zeroLimitSubscription, 0);
          String negativeLimitError = null;
          try {
            bus.poll(zeroLimitSubscription, -1);
          } catch (RuntimeException error) {
            negativeLimitError = error.getMessage();
          }
          bus.publish(
              "inbox.worker",
              JSON.createObjectNode().put("message", "timestamp probe"),
              "conformance");
          int inboxSinceZero = bus.inbox("worker", null, 0.0).size();
          int inboxSinceFuture = bus.inbox("worker", null, 4102444800.0).size();
          mailbox.send("stats.probe", JSON.createObjectNode().put("sequence", 1));
          JsonNode mailboxStats = mailbox.stats();
          try (var overrideMailbox =
              BoundedMailbox.withOptions(ish, new BoundedMailbox.Options().maxQueueMessages(1))) {
            overrideMailbox.send("override.probe", JSON.createObjectNode().put("sequence", 1));
            overrideMailbox.send("override.probe", JSON.createObjectNode().put("sequence", 2));
            JsonNode overrideStats = overrideMailbox.stats();
            var tags = mailbox.staticTelemetryTags("WorkflowStateTransitions", "success");
            mailbox.close();
            boolean closedMailboxRejected = false;
            try {
              mailbox.stats();
            } catch (IllegalStateException expectedClosed) {
              closedMailboxRejected = true;
            }
            eventResults =
                JSON.createObjectNode()
                    .put("topic", event.path("topic").asText())
                    .put("source", event.path("source").asText())
                    .set("payload", polledPayload);
            ((ObjectNode) eventResults)
                .put("lagged", poll.path("lagged").asInt())
                .put("count", poll.path("messages").size())
                .put("default_limit_count", defaultLimitPoll.path("messages").size())
                .put("zero_limit_count", zeroLimitPoll.path("messages").size())
                .put("negative_limit_error", negativeLimitError)
                .put("inbox_since_zero_count", inboxSinceZero)
                .put("inbox_since_future_count", inboxSinceFuture)
                .put("mailbox_stats_len", mailboxStats.path("len").asInt())
                .put("mailbox_stats_has_bytes", mailboxStats.path("current_bytes").asLong() > 0)
                .put("single_quota_override_len", overrideStats.path("len").asInt())
                .put("closed_mailbox_rejected", closedMailboxRejected);
            ((ObjectNode) eventResults).set("telemetry_tags", JSON.valueToTree(tags));
          }
        }
      }
      if (kind.equals("host_event_bus_callbacks")) {
        try (var callbackBus = new EventBus(ish, 1)) {
          List<JsonNode> received = new ArrayList<>();
          List<String> unmatched = new ArrayList<>();
          List<JsonNode> batchReceived = new ArrayList<>();
          var removeGood = callbackBus.subscribe("callbacks.ok", (EventBus.EventBusEvent item) ->
              received.add(JSON.createObjectNode().put("topic", item.topic()).put("source", item.source()).set("payload", item.payload().deepCopy())));
          var unmatchedToken = callbackBus.subscribe("callbacks.unmatched", (EventBus.EventBusEvent item) -> unmatched.add(item.topic()));
          callbackBus.publish("callbacks.ok", JSON.createObjectNode().put("value", 1), "conformance");
          removeGood.close();
          callbackBus.publish("callbacks.ok", JSON.createObjectNode().put("value", 2), "conformance");
          var batchToken = callbackBus.subscribe("callbacks.batch", (EventBus.EventBusEvent item) -> batchReceived.add(item.payload().deepCopy()));
          callbackBus.publishBatch(List.of(
              JSON.createObjectNode().put("topic", "callbacks.batch").set("payload", JSON.createObjectNode().put("sequence", 1)),
              JSON.createObjectNode().put("topic", "callbacks.batch").set("payload", JSON.createObjectNode().put("sequence", 2))), "conformance");
          List<JsonNode> dedupReceived = new ArrayList<>();
          EventBus.AsyncEventHandler dedupHandler = item -> { dedupReceived.add(item.payload().deepCopy()); return java.util.concurrent.CompletableFuture.completedFuture(null); };
          var dedupToken1 = callbackBus.subscribe("callbacks.dedup.*", dedupHandler);
          var dedupToken2 = callbackBus.subscribe("callbacks.dedup.p0", dedupHandler);
          var dedupToken3 = callbackBus.subscribe("callbacks.dedup*", dedupHandler);
          callbackBus.publish("callbacks.dedup.p0", JSON.createObjectNode().put("sequence", 1), "conformance");
          var syncFailureToken = callbackBus.subscribe("callbacks.fail.sync", (EventBus.EventBusEvent item) -> { throw new IllegalStateException("callback failure"); });
          callbackBus.publish("callbacks.fail.sync", JSON.createObjectNode().put("sequence", 1), "conformance");
          var asyncFailureToken = callbackBus.subscribe("callbacks.fail.async", (EventBus.EventBusEvent item) -> java.util.concurrent.CompletableFuture.failedFuture(new IllegalStateException("async callback failure")));
          callbackBus.publish("callbacks.fail.async", JSON.createObjectNode().put("sequence", 2), "conformance");
          List<EventBus.EventDeliveryFailure> failures = callbackBus.deliveryFailures();
          ObjectNode callbackResult = JSON.createObjectNode();
          callbackResult.set("received", JSON.valueToTree(received));
          callbackResult.put("unmatched_count", unmatched.size());
          callbackResult.set("batch_payloads", JSON.valueToTree(batchReceived));
          callbackResult.put("dedup_callback_count", dedupReceived.size());
          callbackResult.put("failure_count_before_clear", failures.size());
          callbackResult.put("last_failure_topic", failures.isEmpty() ? null : failures.get(failures.size() - 1).topic());
          callbackResult.put("last_failure_type", failures.isEmpty() ? null : failures.get(failures.size() - 1).errorType());
          callbackResult.put("failure_timestamp_present", !failures.isEmpty() && failures.get(failures.size() - 1).timestamp() > 0);
          callbackBus.clearDeliveryFailures();
          callbackResult.put("failure_count_after_clear", callbackBus.deliveryFailures().size());
          eventCallbackResults = callbackResult;
          removeGood.close(); unmatchedToken.close(); batchToken.close(); syncFailureToken.close(); asyncFailureToken.close();
          dedupToken1.close(); dedupToken2.close(); dedupToken3.close();
        }
      }
      if (testCase.path("mailbox_a2a_limit_probes").asBoolean()) {
        java.util.function.Function<Runnable, String> captureLimitError =
            action -> {
              try {
                action.run();
                return "accepted";
              } catch (RuntimeException error) {
                return error.getMessage();
              }
            };
        try (var defaultMailbox = new BoundedMailbox(ish);
            var zeroMailbox =
                BoundedMailbox.withOptions(ish, new BoundedMailbox.Options().maxQueueMessages(0));
            var defaultRouter = new AgentProtocols.A2ARouter(ish);
            var zeroCapacityRouter = new AgentProtocols.A2ARouter(ish, 0);
            var zeroHistoryRouter = new AgentProtocols.A2ARouter(ish)) {
          String a2aHandle =
              ish.invoke("a2a.create", JSON.createObjectNode()).path("handle").asText();
          ObjectNode mailboxNegative =
              JSON.createObjectNode()
                  .put(
                      "max_queue_messages",
                      captureLimitError.apply(
                          () ->
                              BoundedMailbox.withOptions(
                                  ish, new BoundedMailbox.Options().maxQueueMessages(-1))))
                  .put(
                      "max_queue_bytes",
                      captureLimitError.apply(
                          () ->
                              BoundedMailbox.withOptions(
                                  ish, new BoundedMailbox.Options().maxQueueBytes(-1))))
                  .put(
                      "max_message_bytes",
                      captureLimitError.apply(
                          () ->
                              BoundedMailbox.withOptions(
                                  ish, new BoundedMailbox.Options().maxMessageBytes(-1))))
                  .put(
                      "max_tenant_backlog_bytes",
                      captureLimitError.apply(
                          () ->
                              BoundedMailbox.withOptions(
                                  ish, new BoundedMailbox.Options().maxTenantBacklogBytes(-1))));
          ObjectNode mailboxFractional =
              JSON.createObjectNode()
                  .put(
                      "max_queue_messages",
                      captureLimitError.apply(
                          () ->
                              ish.invoke(
                                  "events.mailbox.create",
                                  JSON.valueToTree(Map.of("max_queue_messages", 1.5)))))
                  .put(
                      "max_queue_bytes",
                      captureLimitError.apply(
                          () ->
                              ish.invoke(
                                  "events.mailbox.create",
                                  JSON.valueToTree(Map.of("max_queue_bytes", 1.5)))))
                  .put(
                      "max_message_bytes",
                      captureLimitError.apply(
                          () ->
                              ish.invoke(
                                  "events.mailbox.create",
                                  JSON.valueToTree(Map.of("max_message_bytes", 1.5)))))
                  .put(
                      "max_tenant_backlog_bytes",
                      captureLimitError.apply(
                          () ->
                              ish.invoke(
                                  "events.mailbox.create",
                                  JSON.valueToTree(Map.of("max_tenant_backlog_bytes", 1.5)))));
          ObjectNode a2aNegative =
              JSON.createObjectNode()
                  .put(
                      "max_messages",
                      captureLimitError.apply(() -> new AgentProtocols.A2ARouter(ish, -1)))
                  .put(
                      "max_bytes",
                      captureLimitError.apply(() -> new AgentProtocols.A2ARouter(ish, null, -1L)))
                  .put(
                      "history_limit",
                      captureLimitError.apply(() -> defaultRouter.history(null, -1)));
          ObjectNode a2aFractional =
              JSON.createObjectNode()
                  .put(
                      "max_messages",
                      captureLimitError.apply(
                          () ->
                              ish.invoke(
                                  "a2a.create", JSON.valueToTree(Map.of("max_messages", 1.5)))))
                  .put(
                      "max_bytes",
                      captureLimitError.apply(
                          () ->
                              ish.invoke("a2a.create", JSON.valueToTree(Map.of("max_bytes", 1.5)))))
                  .put(
                      "history_limit",
                      captureLimitError.apply(
                          () ->
                              ish.invoke(
                                  "a2a.history",
                                  JSON.valueToTree(Map.of("handle", a2aHandle, "limit", 1.5)))));
          mailboxA2ALimitResults =
              JSON.createObjectNode()
                  .put("mailbox_default_len", defaultMailbox.stats().path("len").asInt())
                  .put("mailbox_zero_len", zeroMailbox.stats().path("len").asInt())
                  .set("mailbox_negative_errors", mailboxNegative);
          ((ObjectNode) mailboxA2ALimitResults).set("mailbox_fractional_errors", mailboxFractional);
          ((ObjectNode) mailboxA2ALimitResults)
              .put("a2a_default_history_count", defaultRouter.history(null, null).size())
              .put("a2a_zero_capacity_history_count", zeroCapacityRouter.history(null, null).size())
              .put("a2a_zero_history_limit_count", zeroHistoryRouter.history(null, 0).size());
          ((ObjectNode) mailboxA2ALimitResults).set("a2a_negative_errors", a2aNegative);
          ((ObjectNode) mailboxA2ALimitResults).set("a2a_fractional_errors", a2aFractional);
        }
      }
      if (testCase.path("id").asText().equals("protocol_event_wire_state_boundaries")
          || testCase.path("protocol_event_wire_state_probes").asBoolean())
        protocolEventProbes = runProtocolEventProbes(ish);
      if (kind.equals("fractional_model_options") || kind.equals("model_option_probes")) {
        ObjectNode errors = JSON.createObjectNode();
        ObjectNode probes;
        if (!kind.equals("model_option_probes")) {
          probes = JSON.createObjectNode();
          probes.set("retry_attempts", JSON.createArrayNode().add(1.5));
          probes.set("max_output_tokens", JSON.createArrayNode().add(1.5));
        } else {
          probes = (ObjectNode) testCase.path("model_option_probes");
        }
        var fields = probes.fields();
        while (fields.hasNext()) {
          var entry = fields.next();
          ArrayNode results = JSON.createArrayNode();
          for (JsonNode value : entry.getValue()) {
            ObjectNode modelConfig =
                JSON.createObjectNode()
                    .put("provider", "openai_chat")
                    .put("model", "gpt-4.1")
                    .put("base_url", System.getenv("ISH_CONFORMANCE_MOCK_URL"))
                    .put("api_key", "conformance-test-key");
            modelConfig.set(entry.getKey(), value.deepCopy());
            ObjectNode payload = JSON.createObjectNode().put("agent_name", "model-option-probes");
            payload.set("model", modelConfig);
            payload
                .put("system_prompt", "Follow the user instruction exactly.")
                .put("user_prompt", "Return the expected response.");
            String error = captureIshError(ish, "agent.run", payload);
            results.add(error.equals("accepted") ? null : JSON.getNodeFactory().textNode(error));
          }
          if (kind.equals("fractional_model_options")) errors.set(entry.getKey(), results.get(0));
          else errors.set(entry.getKey(), results);
        }
        modelConfigErrors = errors;

      } else if (kind.equals("provider_model_name_default") || kind.equals("provider_inference")) {
        ObjectNode modelConfig =
            kind.equals("provider_model_name_default")
                ? JSON.createObjectNode().put("provider", "openai_chat")
                : (ObjectNode) testCase.path("model_config").deepCopy();
        modelConfig.put(
            "base_url",
            kind.equals("provider_model_name_default")
                ? System.getenv("ISH_CONFORMANCE_MOCK_URL")
                : System.getenv("ISH_CONFORMANCE_MOCK_URL"));
        if (kind.equals("provider_model_name_default"))
          modelConfig.put("api_key", "conformance-test-key");
        ObjectNode payload =
            JSON.createObjectNode()
                .put("agent_name", "provider-default-probe")
                .put("system_prompt", "Follow the user instruction exactly.")
                .put("user_prompt", "Return the expected response.")
                .put("max_turns", 1);
        payload.set("model", modelConfig);
        result = ish.invoke("agent.run", payload);
      } else if (kind.equals("otel_exporter_preset_resolution")) {
        otelResolution = JSON.createArrayNode();
        for (JsonNode requestConfig : testCase.path("otel_requests")) {
          otelResolution.add(ish.invoke("otel.resolve_exporter", requestConfig));
        }
        var interceptor =
            new OTelInterceptor(
                ish,
                new OTelInterceptor.Options(
                    null, "ish-agent", Map.of("x-custom", "kept"), "digest", true, false),
                "langtrace",
                "trace-token",
                null);
        otelWrapperResolution =
            ish.invoke(
                "otel.resolve_exporter",
                JSON.valueToTree(
                    Map.of(
                        "preset", "langtrace",
                        "api_key", "trace-token",
                        "headers", Map.of("x-custom", "kept"))));
        var standard =
            new OTelInterceptor(
                ish,
                new OTelInterceptor.Options(
                    null, "conformance-otel", Map.of(), "full", true, false));
        var genai =
            new OTelGenAIInterceptor(
                ish,
                new OTelInterceptor.Options(
                    null, "conformance-otel", Map.of(), "full", true, false));
        JsonNode lifecycleContexts = testCase.path("otel_lifecycle_contexts");
        ObjectNode beforeModel = JSON.createObjectNode().put("event", "before_model");
        beforeModel.set("context", lifecycleContexts.get(0).path("context").deepCopy());
        standard.onLifecycle(beforeModel);
        ObjectNode modelChunk = beforeModel.deepCopy().put("event", "model_chunk");
        modelChunk.put("chunk", "ignored-stream-chunk");
        standard.onLifecycle(modelChunk);
        genai.onLifecycle(beforeModel.deepCopy().put("event", "before_tool"));
        genai.onLifecycle(modelChunk);
        for (JsonNode entry : lifecycleContexts) {
          ObjectNode spanRequest = JSON.createObjectNode().put("event", entry.path("event").asText());
          spanRequest.set("context", entry.path("context").deepCopy());
          standard.onLifecycle(spanRequest);
          genai.onLifecycle(spanRequest);
        }
        ObjectNode spanResults = JSON.createObjectNode();
        spanResults.set("standard", JSON.valueToTree(standard.exportedSpans()));
        spanResults.set("genai", JSON.valueToTree(genai.exportedSpans()));
        otelLifecycleSpans = spanResults;
        var networked = new OTelInterceptor(
            ish,
            new OTelInterceptor.Options(
                System.getenv("ISH_CONFORMANCE_MOCK_URL") + "/traces",
                "conformance-otel-network",
                Map.of("x-conformance-export", "kept"),
                "full",
                false,
                false));
        ObjectNode networkEvent = JSON.createObjectNode().put("event", "after_model");
        networkEvent.set("context", lifecycleContexts.get(0).path("context").deepCopy());
        networked.onLifecycle(networkEvent);
        HttpRequest barrierRequest = HttpRequest.newBuilder(
                URI.create(System.getenv("ISH_CONFORMANCE_MOCK_URL") + "/__wait_for_otel"))
            .timeout(Duration.ofSeconds(12))
            .GET()
            .build();
        JsonNode barrier = JSON.readTree(HttpClient.newHttpClient()
            .send(barrierRequest, HttpResponse.BodyHandlers.ofString()).body());
        JsonNode captured = barrier.path("requests").path(0);
        JsonNode resourceSpans = captured.path("body").path("resourceSpans");
        JsonNode spans = resourceSpans.path(0).path("scopeSpans").path(0).path("spans");
        String serviceName = null;
        for (JsonNode attribute : resourceSpans.path(0).path("resource").path("attributes")) {
          if (attribute.path("key").asText().equals("service.name"))
            serviceName = attribute.path("value").path("stringValue").asText();
        }
        otelNetworkExport = JSON.createObjectNode()
            .put("request_count", barrier.path("requests").size())
            .put("content_type", captured.path("headers").path("content-type").asText().split(";", 2)[0])
            .put("custom_header", captured.path("headers").path("x-conformance-export").asText())
            .put("service_name", serviceName)
            .put("span_count", spans.size())
            .put("span_name", spans.path(0).path("name").asText());
        try (var metricsInterceptor = new MetricsInterceptor(ish)) {
          ObjectNode ignoredEvent = JSON.createObjectNode().put("event", "before_model");
          ignoredEvent.set("context", lifecycleContexts.get(0).path("context").deepCopy());
          metricsInterceptor.onLifecycle(ignoredEvent);
          for (JsonNode entry : lifecycleContexts) {
            ObjectNode metricsRequest = JSON.createObjectNode().put("phase", entry.path("metrics_phase").asText());
            metricsRequest.set("context", entry.path("context").deepCopy());
            metricsInterceptor.onLifecycle(metricsRequest);
          }
          otelMetricsSnapshot = metricsInterceptor.snapshot();
        }
        var directMetrics = new Metrics(ish);
        directMetrics.recordCall("model", 125.0);
        directMetrics.recordCall("tool", 21.0);
        directMetrics.recordError();
        otelDirectMetricsSnapshot = directMetrics.snapshot();
        directMetrics.close();
        try {
          directMetrics.snapshot();
          otelDirectMetricsClosedRejected = false;
        } catch (IllegalStateException expectedClosed) {
          otelDirectMetricsClosedRejected = true;
        }
      } else if (kind.equals("model_decisions_api")) {
        ObjectNode payload = JSON.createObjectNode()
            .put("provider", testCase.path("provider").asText())
            .put("model", testCase.path("model").asText())
            .put("base_url", System.getenv("ISH_CONFORMANCE_MOCK_URL"))
            .put("api_key", "conformance-test-key")
            .put("input", testCase.path("input").asText());
        if (testCase.hasNonNull("timeout"))
          payload.put("timeout", testCase.path("timeout").asDouble());
        if (testCase.hasNonNull("retry_attempts"))
          payload.set("retry_attempts", testCase.path("retry_attempts").deepCopy());
        payload.set("questions", testCase.path("questions").deepCopy());
        // Java's invoke() unwraps successful ABI envelopes and throws on errors.
        try {
          JsonNode questions = payload.remove("questions");
          JsonNode response = new DecisionsClient(ish, payload.path("provider").asText(), payload.path("model").asText(),
              payload.path("base_url").asText(), payload.path("api_key").asText()).decide(payload.path("input").asText(), questions, payload);
          ObjectNode normalized = JSON.createObjectNode()
              .put("model", response.path("model").asText())
              .put("provider", response.path("provider").asText())
              .put("input_tokens", response.path("input_tokens").asLong())
              .put("output_tokens", response.path("output_tokens").asLong());
          normalized.set("answers", response.path("answers").deepCopy());
          decisionResults = normalized;
        } catch (RuntimeException error) {
          failed = true;
          errorMessage = error.getMessage();
        }
      } else if (failed) {
        // Duplicate tool registration is rejected before the Rust runner or model is invoked.
      } else if (kind.equals("provider_model_name_default") || kind.equals("provider_inference")) {
        // Raw Rust agent.run result was captured above.
      } else if (kind.equals("implicit_context")) {
        JsonNode firstRun = ish.runAgent(request);
        request.userPrompt(testCase.path("second_prompt").asText());
        result = ish.runAgent(request);
        int firstToolCalls = firstRun.path("tool_calls_count").asInt();
        int secondToolCalls = result.path("tool_calls_count").asInt();
        implicitContextToolCalls = firstToolCalls + secondToolCalls;
        implicitContextResults =
            JSON.createObjectNode()
                .put("first_content", firstRun.path("content").asText())
                .put("second_content", result.path("content").asText())
                .put("first_tool_calls", firstToolCalls)
                .put("second_tool_calls", secondToolCalls);
        request.close();
      } else if (kind.equals("context_result_publication")) {
        try (var context = new ContextStore(ish)) {
          request.context(context);
          result = ish.runAgent(request);
          JsonNode entry = context.get("echo");
          ObjectNode observed = JSON.createObjectNode();
          if (entry == null) observed.putNull("value");
          else observed.set("value", entry.path("value").deepCopy());
          if (entry == null || entry.path("author").isMissingNode()) observed.putNull("author");
          else observed.set("author", entry.path("author").deepCopy());
          contextResultPublication = observed;
        }
      } else if (kind.equals("portable_subagent_nested")
          || kind.equals("portable_subagent_depth")) {
        try (var context = new ContextStore(ish)) {
          testCase
              .path("initial_source_data")
              .fields()
              .forEachRemaining(entry -> context.set(entry.getKey(), entry.getValue().asText()));
          request.systemPrompt("Follow the user instruction exactly.");
          request.context(context);
          result = ish.runAgent(request);
        }
      } else if (kind.equals("async_delegation")) {
        try {
          boolean invalidNameRejected = false;
          try {
            asyncFleet.registerSubagent(
                " ", prompt -> java.util.concurrent.CompletableFuture.completedFuture("unused"));
          } catch (IshClient.IshException expected) {
            invalidNameRejected = true;
          }
          result = ish.runAgent(request);
          List<JsonNode> jobs = List.of();
          for (int attempt = 0; attempt < 100; attempt++) {
            jobs = asyncFleet.list();
            if (!jobs.isEmpty() && !"running".equals(jobs.getFirst().path("status").asText()))
              break;
            Thread.sleep(10);
          }
          asyncDelegationResults =
              JSON.createObjectNode()
                  .set(
                      "tool_names",
                      JSON.valueToTree(
                          List.of(
                              "launch_subagent",
                              "check_subagent",
                              "update_subagent",
                              "cancel_subagent",
                              "list_subagents",
                              "reconcile_subagent")));
          ((ObjectNode) asyncDelegationResults)
              .put("status", jobs.isEmpty() ? "" : jobs.getFirst().path("status").asText());
          ((ObjectNode) asyncDelegationResults)
              .put("result", jobs.isEmpty() ? "" : jobs.getFirst().path("result").asText());
          ((ObjectNode) asyncDelegationResults).put("invalid_name_rejected", invalidNameRejected);
          Path storeDatabase = Files.createTempFile("ish-conformance-job-store-", ".sqlite");
          try (var store = new AsyncJobStore(ish, storeDatabase.toString())) {
            JsonNode created = store.launch("store-worker", "initial");
            String jobId = created.path("job_id").asText();
            boolean listed =
                store.list().stream().anyMatch(job -> job.path("job_id").asText().equals(jobId));
            JsonNode updated = store.update(jobId, "updated");
            boolean launchGetListUpdate =
                store.get(jobId).path("prompt").asText().endsWith("[Updated Guidance]: updated")
                    && listed
                    && updated.path("prompt").asText().endsWith("[Updated Guidance]: updated");
            JsonNode firstClaim = store.claim("worker-a");
            String firstToken = firstClaim.path("claim").path("token").asText();
            boolean claimDefault =
                "worker-a".equals(firstClaim.path("claim").path("worker_id").asText());
            JsonNode renewed = store.renew(jobId, "worker-a", firstToken);
            boolean renewDefault =
                "worker-a".equals(renewed.path("claim").path("worker_id").asText());
            store.release(jobId, "worker-a", firstToken);
            JsonNode secondClaim = store.claim("worker-b");
            String secondToken = secondClaim.path("claim").path("token").asText();
            boolean releaseReclaim =
                "worker-b".equals(secondClaim.path("claim").path("worker_id").asText());
            boolean staleClaimRejected = false;
            try {
              store.completeClaimed(jobId, "worker-a", firstToken, "stale");
            } catch (RuntimeException expected) {
              staleClaimRejected = true;
            }
            JsonNode completed = store.completeClaimed(jobId, "worker-b", secondToken, "done");
            JsonNode unclaimedCompleted = store.complete(store.launch("store-worker", "complete").path("job_id").asText(), "plain done");
            JsonNode unclaimedFailed = store.fail(store.launch("store-worker", "fail").path("job_id").asText(), "plain failure");
            JsonNode unclaimedCancelled = store.cancel(store.launch("store-worker", "cancel").path("job_id").asText());
            String callbackHandle = ish.invoke("async_jobs.create", JSON.createObjectNode()).path("handle").asText();
            ObjectNode callbackLaunchArgs = JSON.createObjectNode();
            callbackLaunchArgs.put("handle", callbackHandle).put("subagent_name", "worker").put("prompt", "callback-result");
            String callbackJobId = ish.invoke("async_jobs.launch", callbackLaunchArgs).path("job").path("job_id").asText();
            ObjectNode callbackResultArgs = JSON.createObjectNode();
            callbackResultArgs.put("handle", callbackHandle).put("job_id", callbackJobId).put("result", "callback done");
            JsonNode callbackTransition = ish.invoke("async_jobs.callback_result", callbackResultArgs);
            callbackResultArgs.put("result", "late");
            JsonNode callbackDuplicate = ish.invoke("async_jobs.callback_result", callbackResultArgs);
            ObjectNode callbackCancelLaunchArgs = JSON.createObjectNode();
            callbackCancelLaunchArgs.put("handle", callbackHandle).put("subagent_name", "worker").put("prompt", "callback-cancel");
            String callbackCancelJobId = ish.invoke("async_jobs.launch", callbackCancelLaunchArgs).path("job").path("job_id").asText();
            ObjectNode callbackCancelArgs = JSON.createObjectNode();
            callbackCancelArgs.put("handle", callbackHandle).put("job_id", callbackCancelJobId).put("cancelled", true);
            JsonNode callbackCancel = ish.invoke("async_jobs.callback_result", callbackCancelArgs);
            ObjectNode callbackClose = JSON.createObjectNode();
            callbackClose.put("handle", callbackHandle);
            ish.invoke("handle.close", callbackClose);
            JsonNode updateClaimJob = store.launch("store-worker", "claimed update");
            String updateClaimId = updateClaimJob.path("job_id").asText();
            JsonNode updateClaim = store.claim("worker-update");
            String updateClaimToken = updateClaim.path("claim").path("token").asText();
            JsonNode claimedUpdate = store.updateClaimed(updateClaimId, "worker-update", updateClaimToken, "more guidance");
            boolean claimedPromptUpdate = claimedUpdate.path("prompt").asText().endsWith("[Updated Guidance]: more guidance");
            store.cancel(updateClaimId);
            String failureJobId = store.launch("store-worker", "claimed fail").path("job_id").asText();
            JsonNode failureClaim = store.claim("worker-fail");
            JsonNode claimedFailure = store.failClaimed(failureJobId, "worker-fail", failureClaim.path("claim").path("token").asText(), "claimed failure");
            String cancelJobId = store.launch("store-worker", "claimed cancel").path("job_id").asText();
            JsonNode cancelClaim = store.claim("worker-cancel");
            JsonNode claimedCancellation = store.cancelClaimed(cancelJobId, "worker-cancel", cancelClaim.path("claim").path("token").asText());
            String interruptedId = store.launch("store-worker", "recover me").path("job_id").asText();
            store.close();
            boolean storeCloseInterruptsJob;
            boolean invalidReconciliationRejected = false;
            JsonNode reconciled;
            try (var reopenedStore = new AsyncJobStore(ish, storeDatabase.toString())) {
              JsonNode interrupted = reopenedStore.get(interruptedId);
              storeCloseInterruptsJob = "interrupted".equals(interrupted.path("status").asText());
              try {
                reopenedStore.reconcile(interruptedId, "invalid", "test");
              } catch (RuntimeException expected) {
                invalidReconciliationRejected = true;
              }
              reconciled = reopenedStore.reconcile(interruptedId, "completed", "operator verified");
            }
            ((ObjectNode) asyncDelegationResults)
                .set(
                    "store_contract",
                    JSON.valueToTree(
                        Map.ofEntries(
                            Map.entry("launch_get_list_update", launchGetListUpdate),
                            Map.entry("claim_default", claimDefault),
                            Map.entry("renew_default", renewDefault),
                            Map.entry("release_reclaim", releaseReclaim),
                            Map.entry("stale_claim_rejected", staleClaimRejected),
                            Map.entry("claimed_completion", "completed".equals(completed.path("status").asText()) && "done".equals(completed.path("result").asText())),
                            Map.entry("unclaimed_completion", "completed".equals(unclaimedCompleted.path("status").asText()) && "plain done".equals(unclaimedCompleted.path("result").asText())),
                            Map.entry("unclaimed_failure", "failed".equals(unclaimedFailed.path("status").asText()) && "plain failure".equals(unclaimedFailed.path("error").asText())),
                            Map.entry("unclaimed_cancellation", "cancelled".equals(unclaimedCancelled.path("status").asText())),
                            Map.entry("callback_result_completion", callbackTransition.path("updated").asBoolean() && "completed".equals(callbackTransition.path("status").asText()) && "callback done".equals(callbackTransition.path("job").path("result").asText())),
                            Map.entry("callback_result_duplicate_ignored", !callbackDuplicate.path("updated").asBoolean() && "callback done".equals(callbackDuplicate.path("job").path("result").asText())),
                            Map.entry("callback_result_cancellation", callbackCancel.path("updated").asBoolean() && "cancelled".equals(callbackCancel.path("status").asText())),
                            Map.entry("claimed_prompt_update", claimedPromptUpdate),
                            Map.entry("claimed_failure", "failed".equals(claimedFailure.path("status").asText()) && "claimed failure".equals(claimedFailure.path("error").asText())),
                            Map.entry("claimed_cancellation", "cancelled".equals(claimedCancellation.path("status").asText())),
                            Map.entry("store_close_interrupts_job", storeCloseInterruptsJob),
                            Map.entry("reconciliation_completes_interrupted_job", "completed".equals(reconciled.path("status").asText()) && "operator verified".equals(reconciled.path("result").asText())),
                            Map.entry("invalid_reconciliation_rejected", invalidReconciliationRejected))));
          } finally {
            Files.deleteIfExists(storeDatabase);
          }
        } catch (Exception error) {
          failed = true;
          errorMessage = error.toString();
        } finally {
          asyncFleet.close();
        }
      } else if (kind.equals("fractional_model_options") || kind.equals("model_option_probes")) {
        // Probe results were collected through Rust agent.run above.
      } else if (kind.equals("provider_model_name_default") || kind.equals("provider_inference")) {
        // Raw Rust agent.run result was captured above.
      } else if (kind.equals("provider_streaming"))
        try {
          ArrayNode captured = JSON.createArrayNode();
          result =
              ish.streamAgent(
                  request,
                  event -> {
                    var normalized =
                        JSON.createObjectNode()
                            .put("event_type", event.path("event_type").asText());
                    if (event.has("data")) {
                      JsonNode data = event.get("data");
                      if ("done".equals(event.path("event_type").asText()) && data.isObject()) {
                        var stableData = JSON.createObjectNode();
                        for (String field :
                            List.of(
                                "content",
                                "prompt_tokens",
                                "completion_tokens",
                                "reasoning_tokens",
                                "total_tokens",
                                "total_cost_usd",
                                "cost_is_estimate",
                                "cost_estimate_complete",
                                "tool_calls_count",
                                "data",
                                "model_usages",
                                "verification"))
                          if (data.has(field)) stableData.set(field, data.get(field).deepCopy());
                        normalized.set("data", stableData);
                      } else normalized.set("data", data.deepCopy());
                    }
                    captured.add(normalized);
                  });
          streamSummary = captured;
        } catch (RuntimeException error) {
          failed = true;
          errorMessage = error.toString();
        }
      else if (testCase.path("agent_checkpoint_reconcile").asBoolean()
          && runnerCheckpointStore != null) {
        String runId = testCase.path("agent_options").path("checkpoint_run_id").asText();
        try {
          result = ish.runAgent(request);
          errorMessage = "provider failure was expected";
        } catch (RuntimeException error) {
          failed = true;
          errorMessage = error.toString();
        }
        JsonNode before = runnerCheckpointStore.get(runId);
        if (before == null) throw new IllegalStateException("provider failure did not persist a runner checkpoint");
        long beforeRevision = before.path("revision").asLong();
        long sequence = before.path("sequence").asLong() + 1;
        ObjectNode checkpointStateObject = JSON.createObjectNode()
            .put("checkpoint_version", 1)
            .put("sequence", sequence)
            .put("conformance", "verified");
        checkpointStateObject.set("details", JSON.createObjectNode().put("mode", "explicit-reconciliation"));
        JsonNode after = runnerCheckpointStore.reconcile(runId, beforeRevision, sequence, checkpointStateObject);
        runnerCheckpointStore.flush();
        JsonNode afterState = JSON.readTree(after.path("state_json").asText());
        checkpointResults = JSON.createObjectNode()
            .put("checkpoint_status_before", before.path("status").asText())
            .put("checkpoint_status_after", after.path("status").asText())
            .put("revision_incremented", after.path("revision").asLong() == beforeRevision + 1)
            .put("sequence_incremented", after.path("sequence").asLong() == sequence)
            .put("reconciled_state_preserved", jsonEquivalent(checkpointStateObject, afterState));
      }
      else if (kind.equals("agent_checkpoint") && runnerCheckpointStore != null) {
        try {
          JsonNode firstResult = ish.runAgent(request);
          request.resumeCheckpoint(true);
          result = ish.runAgent(request);
          String runId = testCase.path("agent_options").path("checkpoint_run_id").asText();
          JsonNode checkpoint = runnerCheckpointStore.get(runId);
          runnerCheckpointStore.flush();
          boolean missingGetIsNull = runnerCheckpointStore.get("missing-conformance-run") == null;
          String missingReconcileError = "";
          try {
            runnerCheckpointStore.reconcile("missing-conformance-run", 1, 0,
                JSON.createObjectNode().put("checkpoint_version", 1));
          } catch (RuntimeException error) { missingReconcileError = error.getMessage(); }
          checkpointResults = JSON.createObjectNode()
              .put("first_content", firstResult.path("content").asText())
              .put("resumed_content", result.path("content").asText())
              .put("checkpoint_status", checkpoint.path("status").asText())
              .put("checkpoint_present", checkpoint != null && !checkpoint.isNull())
              .put("store_flush_succeeded", true)
              .put("missing_get_is_null", missingGetIsNull)
              .put("missing_reconcile_rejected", !missingReconcileError.isEmpty())
              .put("missing_reconcile_error_contains", missingReconcileError.contains("does not exist") ? "does not exist" : "");
        } catch (RuntimeException error) {
          failed = true;
          errorMessage = error.toString();
        }
      } else if (kind.equals("literal_argument_sanitization")) {
        try (var literalSanitizerPolicy =
            new DataPlanePolicy(
                ish,
                callbackRequest -> {
                  if ("sanitize".equals(callbackRequest.path("action").asText()))
                    return Map.of(
                        "allowed", true,
                        "sanitized_payload",
                        callbackRequest
                            .path("payload")
                            .asText()
                            .replace("password=hunter2", "password=[REDACTED_PASSWORD]"));
                  return Map.of("allowed", true);
                })) {
          result = ish.runAgentWithPolicy(request, literalSanitizerPolicy);
        } catch (RuntimeException error) {
          failed = true;
          errorMessage = error.toString();
        }
      } else
        try {
          result = ish.runAgent(request);
        } catch (RuntimeException error) {
          failed = true;
          var messages = new StringBuilder();
          for (Throwable current = error; current != null; current = current.getCause()) {
            if (messages.length() > 0) messages.append(" <- ");
            messages.append(current.getClass().getName()).append(": ").append(current.getMessage());
          }
          errorMessage = messages.toString();
        }
      if (kind.equals("agent_trace_context") && agentPersistenceStore != null && result != null) {
        String traceId = testCase.path("trace_context").path("traceparent").asText().split("-")[1];
        JsonNode spans = agentPersistenceStore.listSpans(traceId);
        int roots = 0;
        int models = 0;
        String rootParent = null;
        for (JsonNode span : spans) {
          String entityType = span.path("entity_type").asText();
          if (entityType.equals("agent_run")) {
            roots++;
            if (!span.path("parent_span_id").isMissingNode() && !span.path("parent_span_id").isNull())
              rootParent = span.path("parent_span_id").asText();
          }
          if (entityType.equals("model")) models++;
        }
        ObjectNode traceResults = JSON.createObjectNode().put("trace_id", traceId)
            .put("root_parent_span_id", rootParent).put("root_span_count", roots).put("model_span_count", models);
        String sessionId = testCase.path("agent_options").path("session_id").asText(null);
        if (sessionId != null) {
          JsonNode messages = agentPersistenceStore.getSessionMessages(sessionId);
          ArrayNode roles = JSON.createArrayNode();
          String userContent = null;
          String assistantContent = null;
          for (JsonNode message : messages) {
            String role = message.path("role").asText();
            roles.add(role);
            if (role.equals("user")) userContent = message.path("content").asText(null);
            if (role.equals("assistant")) assistantContent = message.path("content").asText(null);
          }
          traceResults.set("session_message_roles", roles);
          traceResults.put("session_user_content", userContent);
          traceResults.put("session_assistant_content", assistantContent);
        }
        traceContextResults = traceResults;
        if (agentTraceConnector != null && sessionId != null) {
          var initialSnapshot = JSON.createObjectNode().put("value", 1);
          agentPersistenceStore.saveSnapshot("connector-cas", initialSnapshot, 1.0);
          boolean approvalClaimed = agentPersistenceStore.claimResume("connector-cas", 1, "connector-owner");
          var first = agentPersistenceStore.saveSnapshotClaimed("connector-cas", 1, "connector-owner",
              JSON.createObjectNode().put("value", 2), 2.0);
          var stale = agentPersistenceStore.saveSnapshotClaimed("connector-cas", 1, "stale-owner",
              JSON.createObjectNode().put("value", 3), 3.0);
          boolean approvalDuplicate = agentPersistenceStore.claimResume("connector-cas", 2, "approval-duplicate");
          boolean approvalFinished = agentPersistenceStore.finishResume("connector-cas", "connector-owner", "completed");
          int traceCount = agentPersistenceStore.listTraces().size();
          int sessionMessageCount = agentPersistenceStore.getSessionMessages(sessionId).size();
          String checkpointRunId = testCase.path("agent_options").path("checkpoint_run_id").asText();
          boolean checkpointPresent = agentTraceConnector.tamperRunnerCheckpointDigest(checkpointRunId);
          boolean checkpointDigestRejected = false;
          if (checkpointPresent) {
            try {
              ish.invoke("runner.checkpoint.get", JSON.createObjectNode()
                  .put("handle", agentPersistenceStore.handle()).put("run_id", checkpointRunId));
            } catch (RuntimeException ignored) { checkpointDigestRejected = true; }
          }
          agentPersistenceStore.close();
          boolean postCloseRejected = false;
          try { agentPersistenceStore.listTraces(); }
          catch (RuntimeException ignored) { postCloseRejected = true; }
          storageConnectorResults = JSON.createObjectNode()
              .put("trace_count", traceCount)
              .put("span_count", spans.size())
              .put("session_message_count", sessionMessageCount)
              .put("snapshot_first_claim_saved", first.saved())
              .put("snapshot_stale_claim_rejected", !stale.saved())
              .put("approval_resume_claimed", approvalClaimed)
              .put("approval_resume_duplicate_rejected", !approvalDuplicate)
              .put("approval_resume_finished", approvalFinished)
              .put("checkpoint_present", checkpointPresent)
              .put("checkpoint_digest_rejected", checkpointDigestRejected)
              .put("post_close_rejected", postCloseRejected);
        }
        agentPersistenceStore.close();
      }
      if (runnerCheckpointStore != null) runnerCheckpointStore.close();
      if (skillReferenceRoot != null) {
        Files.deleteIfExists(skillReferenceRoot.resolve("field-guide/references/trace.md"));
        Files.deleteIfExists(skillReferenceRoot.resolve("field-guide/references"));
        Files.deleteIfExists(skillReferenceRoot.resolve("field-guide/SKILL.md"));
        Files.deleteIfExists(skillReferenceRoot.resolve("field-guide"));
        Files.deleteIfExists(skillReferenceRoot);
      }
      if (planningPlan != null) {
        planResults = planResultHolder.get();
        if (planResults == null) {
          planResults =
              JSON.createObjectNode().set("steps", JSON.valueToTree(planningPlan.steps()));
          ((ObjectNode) planResults).put("markdown", planningPlan.toMarkdown());
        }
        planningPlan.close();
        planningCallbackClient.close();
      }
      if (kind.equals("skill_bundle_tool_activation") && agentSkillCatalog != null) {
        ObjectNode bundleResults = JSON.createObjectNode();
        bundleResults.set("active_skills", JSON.valueToTree(agentSkillCatalog.activeSkills()));
        skillBundleResults = bundleResults;
      }
      if (agentSkillCatalog != null) agentSkillCatalog.close();
      if (virtualizationBlobTable != null) virtualizationBlobTable.close();
      if (kind.equals("workflow_adapter")) {
        var rows = new java.util.HashMap<String, JsonNode>();
        WorkflowPersistenceAdapter adapter = new WorkflowPersistenceAdapter() {
          String key(JsonNode request) {
            return request.path("workflow_id").asText() + "/" + request.path("step_name").asText()
                + "/" + request.path("step_key").asText();
          }
          public JsonNode getStepResult(JsonNode request) { return rows.get(key(request)); }
          public boolean claimWorkflowStep(JsonNode request) {
            String id = key(request);
            if (rows.containsKey(id)) return false;
            var row = JSON.createObjectNode().put("snapshot_id", request.path("snapshot_id").asText())
                .put("status", "running");
            row.set("input", request.path("input_payload"));
            rows.put(id, row);
            return true;
          }
          public void saveStepResult(JsonNode request) {
            var row = JSON.createObjectNode().put("snapshot_id", request.path("snapshot_id").asText())
                .put("status", request.path("status").asText());
            row.set("input", request.path("input_payload"));
            row.set("output", request.path("output_payload"));
            rows.put(key(request), row);
          }
        };
        try (var store = PersistenceStore.fromWorkflowAdapter(ish, adapter);
            var workflow = new DurableWorkflow(ish, "adapter-workflow", store)) {
          var input = JSON.createObjectNode().put("value", 1);
          var options = new DurableWorkflow.HostStepOptions("fixed", false, 0, 0.0, 2.0);
          var callbackCount = new java.util.concurrent.atomic.AtomicInteger();
          var first = workflow.runHostStepSync("work", input, value -> {
            callbackCount.incrementAndGet(); return JSON.createObjectNode().put("answer", 42);
          }, options);
          var replay = workflow.runHostStepSync("work", input, value -> {
            callbackCount.incrementAndGet(); return JSON.createObjectNode().put("answer", -1);
          }, options);
          var adapterResult = JSON.createObjectNode();
          adapterResult.set("first", first);
          adapterResult.set("replay", replay);
          adapterResult.put("callback_count", callbackCount.get());
          workflowResults = adapterResult;
        }
      }
      if (kind.equals("workflow_callback_step_lifecycle")) {
        try (var workflow = new DurableWorkflow(ish, "conformance-callback-lifecycle")) {
          var input = JSON.createObjectNode().put("value", 1);
          var options = new DurableWorkflow.HostStepOptions(null, "callback-lifecycle-key", true, 1, 0.0, 2.0);
          var callbackCount = new java.util.concurrent.atomic.AtomicInteger();
          java.util.function.Function<JsonNode, JsonNode> execute = value -> {
            if (callbackCount.incrementAndGet() == 1) throw new IllegalStateException("retry once");
            return JSON.createObjectNode().put("answer", 42);
          };
          String snapshotId;
          try {
            workflow.runHostStepSync("callback_lifecycle", input, execute, options);
            throw new IllegalStateException("callback step did not pause for approval");
          } catch (java.util.concurrent.CompletionException error) {
            if (!(error.getCause() instanceof WorkflowStepApprovalRequiredException approval)) throw error;
            snapshotId = approval.snapshotId();
          }
          int pausedCount = callbackCount.get();
          workflow.approve(snapshotId);
          var resumed = workflow.runHostStepSync("callback_lifecycle", input, execute, options);
          var replay = workflow.runHostStepSync("callback_lifecycle", input, execute, options);
          var callbackResult = JSON.createObjectNode()
              .put("pending_status", "pending_approval")
              .put("callback_count_at_pause", pausedCount)
              .put("callback_count_after_replay", callbackCount.get())
              .put("final_status", "completed");
          callbackResult.set("resumed_output", resumed);
          callbackResult.set("replay_output", replay);
          workflowResults = callbackResult;
        }
      }
      if (kind.equals("approval_resume_rust_helpers")) {
        String handle = ish.invoke("persistence.create", JSON.createObjectNode()).path("handle").asText();
        try {
          var historyInput = JSON.createObjectNode();
          historyInput.set("history", JSON.createArrayNode().add(JSON.createObjectNode()
              .put("role", "assistant").put("content", "seed")));
          historyInput.put("warning", "[ENVIRONMENT DRIFT WARNING: 1 files modified.]");
          historyInput.set("actions", JSON.createArrayNode()
              .add(JSON.createObjectNode().put("id", "call_success").put("name", "write").set("arguments", JSON.createObjectNode()))
              .add(JSON.createObjectNode().put("id", "call_missing").put("name", "missing_tool").set("arguments", JSON.createObjectNode())));
          historyInput.set("action_results", JSON.createArrayNode()
              .add(JSON.createObjectNode().put("id", "call_success").put("content", "written")));
          var normalized = ish.invoke("approval.resume.history", historyInput).path("history");
          var claimTokens = new java.util.LinkedHashMap<String, String>();
          for (var entry : new String[][] {
              {"conformance-approval-completed", "call_complete", "completed"},
              {"conformance-approval-failed", "call_fail", "failed"}}) {
            var pendingActions = JSON.createArrayNode().add(JSON.createObjectNode()
                .put("id", entry[1]).put("name", "write").set("arguments", JSON.createObjectNode()));
            var snapshotPayload = JSON.createObjectNode().put("snapshot_id", entry[0])
                .put("status", "pending_approval").put("trace_id", "tr_conformance")
                .put("step_index", 0).put("history_json", "[]")
                .put("pending_actions_json", JSON.writeValueAsString(pendingActions));
            ish.invoke("persistence.snapshot.save", JSON.createObjectNode()
                .put("handle", handle).put("snapshot_id", entry[0]).put("updated_at", 1.0)
                .set("payload", snapshotPayload));
            var begun = ish.invoke("approval.resume.begin", JSON.createObjectNode()
                .put("handle", handle).put("snapshot_id", entry[0]).put("approved", true));
            var token = begun.path("claim_token").asText();
            claimTokens.put(entry[0], token);
            ish.invoke("approval.resume.settle", JSON.createObjectNode()
                .put("handle", handle).put("snapshot_id", entry[0]).put("claim_token", token).put("outcome", entry[2]));
          }
          boolean duplicateRejected = false;
          try {
            ish.invoke("approval.resume.settle", JSON.createObjectNode()
                .put("handle", handle).put("snapshot_id", "conformance-approval-failed")
                .put("claim_token", claimTokens.get("conformance-approval-failed")).put("outcome", "failed"));
          } catch (RuntimeException expected) { duplicateRejected = true; }
          var statuses = new java.util.LinkedHashMap<String, String>();
          for (var snapshotId : claimTokens.keySet()) {
            statuses.put(snapshotId, ish.invoke("persistence.snapshot.get_resume_claim", JSON.createObjectNode()
                .put("handle", handle).put("snapshot_id", snapshotId)).path("claim").path("status").asText());
          }
          String progressId = "conformance-approval-progress";
          var progressPayload = JSON.createObjectNode().put("snapshot_id", progressId)
              .put("status", "pending_approval").put("trace_id", "tr_conformance")
              .put("step_index", 0).put("history_json", "[]")
              .put("pending_actions_json", "[{\"id\":\"call-progress\",\"name\":\"write\",\"arguments\":{}}]");
          ish.invoke("persistence.snapshot.save", JSON.createObjectNode()
              .put("handle", handle).put("snapshot_id", progressId).put("updated_at", 1.0)
              .set("payload", progressPayload));
          var progressBegin = ish.invoke("approval.resume.begin", JSON.createObjectNode()
              .put("handle", handle).put("snapshot_id", progressId).put("approved", true));
          var progressSaved = ish.invoke("approval.resume.save_progress", JSON.createObjectNode()
              .put("handle", handle).put("snapshot_id", progressId)
              .put("expected_revision", progressBegin.path("revision").asLong())
              .put("claim_token", progressBegin.path("claim_token").asText()).put("approved", true)
              .set("history", normalized.deepCopy()));
          var progressPersisted = ish.invoke("persistence.snapshot.get", JSON.createObjectNode()
              .put("handle", handle).put("snapshot_id", progressId)).path("payload");
          var historyContents = JSON.createArrayNode();
          var historyToolIds = JSON.createArrayNode();
          normalized.forEach(item -> {
            historyContents.add(item.path("content").asText(""));
            historyToolIds.add(item.path("tool_call_id").asText(""));
          });
          var approvalHelperResult = JSON.createObjectNode();
          approvalHelperResult.set("history_contents", historyContents);
          approvalHelperResult.set("history_tool_ids", historyToolIds);
          approvalHelperResult.put("completed_settled", "completed".equals(statuses.get("conformance-approval-completed")));
          approvalHelperResult.put("failed_settled", "uncertain".equals(statuses.get("conformance-approval-failed")));
          approvalHelperResult.put("duplicate_settlement_rejected", duplicateRejected);
          approvalHelperResult.put("completed_claim_status", statuses.get("conformance-approval-completed"));
          approvalHelperResult.put("failed_claim_status", statuses.get("conformance-approval-failed"));
          approvalHelperResult.put("progress_snapshot_matches_persisted",
              progressSaved.path("snapshot").equals(progressPersisted));
          approvalHelperResult.put("progress_revision", progressSaved.path("revision").asLong());
          workflowResults = approvalHelperResult;
        } finally {
          ish.invoke("handle.close", JSON.createObjectNode().put("handle", handle));
        }
      }
      if (kind.equals("workflow_approval_resume")) {
        try (var workflow = new DurableWorkflow(ish, "conformance-approval-workflow")) {
          var input = JSON.createObjectNode().put("invoice", "INV-42");
          var callbackCount = new java.util.concurrent.atomic.AtomicInteger();
          var options =
              new DurableWorkflow.HostStepOptions(
                  null, "conformance-approval-step", true, 0, 0.5, 2.0);
          java.util.function.Function<JsonNode, JsonNode> execute =
              value -> {
                callbackCount.incrementAndGet();
                return JSON.createObjectNode()
                    .put("invoice", value.path("invoice").asText())
                    .put("decision", "approved");
              };
          String snapshotId;
          try {
            workflow.runHostStepSync("approve_invoice", input, execute, options);
            throw new IllegalStateException("workflow step did not pause for approval");
          } catch (java.util.concurrent.CompletionException error) {
            if (!(error.getCause() instanceof WorkflowStepApprovalRequiredException approval))
              throw error;
            snapshotId = approval.snapshotId();
          }
          String pendingStatus =
              workflow.steps().stream()
                  .filter(step -> snapshotId.equals(step.path("snapshot_id").asText()))
                  .findFirst()
                  .orElseThrow()
                  .path("status")
                  .asText();
          int pausedCount = callbackCount.get();
          workflow.approve(snapshotId);
          JsonNode resumed = workflow.runHostStepSync("approve_invoice", input, execute, options);
          JsonNode replayed = workflow.runHostStepSync("approve_invoice", input, execute, options);
          List<JsonNode> workflowSteps =
              workflow.steps().stream()
                  .filter(step -> "approve_invoice".equals(step.path("step_name").asText()))
                  .toList();
          String finalStatus = workflowSteps.getLast().path("status").asText();
          workflowResults =
              JSON.createObjectNode()
                  .put("pending_status", pendingStatus)
                  .put("callback_count_at_pause", pausedCount)
                  .put("callback_count_after_replay", callbackCount.get())
                  .put("final_status", finalStatus);
          ((ObjectNode) workflowResults).set("resumed_output", resumed.deepCopy());
          ((ObjectNode) workflowResults).set("replay_output", replayed.deepCopy());
        }
      }
      if (kind.equals("workflow_implicit_positions")) {
        try (var store = new PersistenceStore(ish)) {
          ObjectNode input = JSON.createObjectNode();
          input.putArray("args").addObject().put("value", "same");
          input.putObject("kwargs");
          var calls = new java.util.concurrent.atomic.AtomicInteger();
          java.util.function.Function<JsonNode, JsonNode> execute = value -> {
            calls.incrementAndGet();
            return value.path("args").get(0);
          };
          var implicit = new DurableWorkflow.HostStepOptions();
          var explicitKey = new DurableWorkflow.HostStepOptions("explicit-key", false, 0, 0.5, 2.0);
          for (int run = 0; run < 2; run++) {
            try (var workflow = new DurableWorkflow(ish, "implicit-position-workflow", store)) {
              workflow.runHostStepSync("repeat_same", input, execute, implicit);
              workflow.runHostStepSync("repeat_same", input, execute, explicitKey);
              workflow.runHostStepSync("repeat_same", input, execute, implicit);
              ObjectNode results = JSON.createObjectNode().put("callback_count", calls.get());
              var keys = results.putArray("step_keys");
              workflow.steps().stream().map(step -> step.path("step_key").asText()).distinct().sorted().forEach(keys::add);
              workflowResults = results;
            }
          }
        }
      }
      if (kind.equals("workflow_approval_reject")) {
        try (var workflow = new DurableWorkflow(ish, "conformance-reject-workflow")) {
          var input = JSON.createObjectNode().put("draft", "hello");
          var callbackCount = new java.util.concurrent.atomic.AtomicInteger();
          var options =
              new DurableWorkflow.HostStepOptions(
                  null, "conformance-reject-step", true, 0, 0.5, 2.0);
          java.util.function.Function<JsonNode, JsonNode> execute =
              value -> {
                callbackCount.incrementAndGet();
                return value.deepCopy();
              };
          String snapshotId;
          try {
            workflow.runHostStepSync("reject_publish", input, execute, options);
            throw new IllegalStateException("workflow step did not pause for approval");
          } catch (java.util.concurrent.CompletionException error) {
            if (!(error.getCause() instanceof WorkflowStepApprovalRequiredException approval))
              throw error;
            snapshotId = approval.snapshotId();
          }
          JsonNode pending =
              workflow.steps().stream()
                  .filter(step -> snapshotId.equals(step.path("snapshot_id").asText()))
                  .findFirst()
                  .orElseThrow();
          workflow.reject(snapshotId, "policy denied");
          JsonNode rejected =
              workflow.steps().stream()
                  .filter(step -> snapshotId.equals(step.path("snapshot_id").asText()))
                  .findFirst()
                  .orElseThrow();
          workflowResults =
              JSON.createObjectNode()
                  .put("pending_status", pending.path("status").asText())
                  .put("final_status", rejected.path("status").asText())
                  .put("feedback", rejected.path("error").asText())
                  .put("callback_count", callbackCount.get());
        }
      }
      if (kind.equals("workflow_subagent_portable_ops")) {
        java.util.function.BiFunction<String, Object, JsonNode> core =
            (operation, payload) -> {
              return ish.invoke(operation, JSON.valueToTree(payload));
            };
        JsonNode canonical =
            core.apply(
                "subagent.task.normalize",
                Map.of(
                    "arguments",
                    Map.of(
                        "subagent_name",
                        "reviewer",
                        "prompt",
                        "Review invoice_data",
                        "context",
                        "source note")));
        JsonNode aliased =
            core.apply(
                "subagent.task.normalize",
                Map.of(
                    "arguments",
                    Map.of(
                        "subagent_type",
                        "reviewer",
                        "description",
                        "Review invoice_data",
                        "context",
                        "source note")));
        JsonNode prepared =
            core.apply(
                "subagent.task.prepare",
                Map.of(
                    "prompt",
                    "Review invoice_data",
                    "source_data",
                    List.of(
                        Map.of("key", "invoice_data", "value", "Invoice total 42"),
                        Map.of("key", "private_notes", "value", "do not expose")),
                    "pass_by_reference",
                    true));
        JsonNode allowed =
            core.apply(
                "subagent.guard.check",
                Map.of("target_agent", "reviewer", "depth", 0, "chain", List.of(), "max_depth", 2));
        JsonNode depthBlocked =
            core.apply(
                "subagent.guard.check",
                Map.of(
                    "target_agent",
                    "auditor",
                    "depth",
                    2,
                    "chain",
                    List.of("reviewer", "verifier"),
                    "max_depth",
                    2));
        JsonNode defaultRetry =
            core.apply("workflow.retry_policy", Map.of("retries", 0, "failed_attempt", 1));
        JsonNode overrideRetry =
            core.apply(
                "workflow.retry_policy",
                Map.of(
                    "retries",
                    2,
                    "backoff_seconds",
                    1.25,
                    "backoff_factor",
                    3.0,
                    "failed_attempt",
                    1));
        String firstKey =
            core.apply(
                    "workflow.step_key",
                    Map.of("step_name", "charge", "position", 0, "input", Map.of("a", 1, "b", 2)))
                .path("step_key")
                .asText();
        String reorderedKey =
            core.apply(
                    "workflow.step_key",
                    Map.of("step_name", "charge", "position", 0, "input", Map.of("b", 2, "a", 1)))
                .path("step_key")
                .asText();
        String completedDecision =
            core.apply(
                    "workflow.step_decision",
                    Map.of(
                        "status",
                        "completed",
                        "stored_input",
                        Map.of("amount", 10),
                        "stored_output",
                        Map.of("receipt", "r1"),
                        "input",
                        Map.of("amount", 10)))
                .path("decision")
                .asText();
        String runningDecision =
            core.apply(
                    "workflow.step_decision",
                    Map.of("status", "running", "input", Map.of("amount", 10)))
                .path("decision")
                .asText();
        String approvalDecision =
            core.apply(
                    "workflow.step_decision",
                    Map.of("input", Map.of("amount", 10), "requires_approval", true))
                .path("decision")
                .asText();
        String defaultDecision =
            core.apply("workflow.step_decision", Map.of("input", Map.of("amount", 10)))
                .path("decision")
                .asText();
        ObjectNode decisions =
            JSON.createObjectNode()
                .put("completed_same_input", completedDecision)
                .put("running", runningDecision)
                .put("approval_required", approvalDecision)
                .put("default", defaultDecision);
        workflowResults =
            JSON.createObjectNode()
                .put(
                    "task_aliases_match",
                    List.of("subagent_name", "prompt", "context").stream()
                        .allMatch(key -> canonical.path(key).equals(aliased.path(key))))
                .set("prepared_context_keys", prepared.path("context_keys").deepCopy());
        ((ObjectNode) workflowResults)
            .put(
                "prepared_reference_marker",
                prepared.path("prompt").asText().contains("[Context Reference]"))
            .put("unrelated_source_excluded", !prepared.path("source_data").has("private_notes"))
            .put("recursion_allowed", allowed.path("allowed").asBoolean())
            .put("depth_guard_reason", depthBlocked.path("reason").asText())
            .put("retry_default_max_attempts", defaultRetry.path("max_attempts").asInt())
            .put(
                "retry_default_has_no_retry_delay",
                defaultRetry.path("delay_after_failure").isNull())
            .put("retry_override_max_attempts", overrideRetry.path("max_attempts").asInt())
            .put(
                "retry_override_first_delay_seconds",
                overrideRetry.path("delay_after_failure").asDouble())
            .put("replay_keys_canonical_json_equal", firstKey.equals(reorderedKey))
            .set("step_decisions", decisions);
      }
      if (kind.equals("subagent_config_validation")) {
        java.util.function.Function<Map<String, Object>, String> invalidAgentError =
            definition -> {
              var subagent = new java.util.LinkedHashMap<String, Object>();
              subagent.put("name", "reviewer");
              subagent.putAll(definition);
              try {
                ish.invoke(
                    "agent.run",
                    JSON.valueToTree(
                        Map.of(
                            "agent_name",
                            "validation-probe",
                            "model",
                            Map.of(
                                "provider",
                                "openai_chat",
                                "name",
                                "gpt-4.1",
                                "base_url",
                                System.getenv("ISH_CONFORMANCE_MOCK_URL"),
                                "api_key",
                                "conformance-test-key"),
                            "system_prompt",
                            "Validate subagent configuration.",
                            "user_prompt",
                            "Probe.",
                            "subagents",
                            List.of(subagent))));
                return "";
              } catch (Exception error) {
                return error.getMessage() == null ? "" : error.getMessage();
              }
            };
        var probes = new LinkedHashMap<String, Map.Entry<String, Map<String, Object>>>();
        probes.put(
            "max_turns_zero_rejected",
            Map.entry("max_turns must be a positive integer", Map.of("max_turns", 0)));
        probes.put(
            "max_depth_negative_rejected",
            Map.entry("max_depth must be a non-negative integer", Map.of("max_depth", -1)));
        probes.put(
            "pass_by_reference_type_rejected",
            Map.entry("pass_by_reference must be a boolean", Map.of("pass_by_reference", "yes")));
        probes.put(
            "return_direct_type_rejected",
            Map.entry("return_direct must be a boolean", Map.of("return_direct", 1)));
        probes.put(
            "unknown_tool_rejected",
            Map.entry("unknown tool 'missing'", Map.of("tools", List.of("missing"))));
        probes.put(
            "task_tool_rejected",
            Map.entry("cannot use 'task' as a regular tool", Map.of("tools", List.of("task"))));
        var results = JSON.createObjectNode();
        probes.forEach(
            (key, probe) ->
                results.put(
                    key, invalidAgentError.apply(probe.getValue()).contains(probe.getKey())));
        workflowResults = results;
      }
      if (kind.equals("evaluation_artifact")) {
        var good = JSON.createObjectNode().put("id", "good").put("input", "q1");
        good.set("tags", JSON.valueToTree(List.of("quality", "answer")));
        var goodObserved = JSON.createObjectNode().put("content", "Answer 42");
        goodObserved.set("history", JSON.createArrayNode());
        goodObserved.put("duration_ms", 2).put("total_tokens", 5).put("total_cost_usd", 0);
        good.set("observed", goodObserved);
        good.set("expected", JSON.createObjectNode().put("expected_output_contains", "42"));
        var bad = JSON.createObjectNode().put("id", "bad").put("input", "q2");
        bad.set("tags", JSON.valueToTree(List.of("quality")));
        var badObserved = JSON.createObjectNode().put("content", "No answer");
        badObserved.set("history", JSON.createArrayNode());
        badObserved.put("duration_ms", 3).put("total_tokens", 8).put("total_cost_usd", 0);
        bad.set("observed", badObserved);
        bad.set("expected", JSON.createObjectNode().put("expected_output_contains", "42"));
        var evaluation = new EvaluationClient(ish);
        JsonNode artifact = evaluation.buildArtifact(List.of(good, bad));
        JsonNode byTag = evaluation.aggregateByTag(artifact);
        JsonNode gate =
            evaluation.qualityGate(
                artifact,
                JSON.createObjectNode().put("min_pass_rate_pct", 50).put("max_total_tokens", 20));
        JsonNode replayed = evaluation.replayArtifact(artifact);
        List<EvaluationClient.EvalCase> parsedJsonl = evaluation.parseJsonl("# case\n{\"id\":\"jsonl\",\"input\":\"probe\"}\n");
        ObjectNode scoreboardSuite = JSON.createObjectNode().put("passed", 1).put("total", 1).put("accuracy_pct", 100).put("avg_duration_ms", 2.5).put("total_tokens", 5);
        var scoreboardRow = JSON.createObjectNode().put("case_id", "jsonl").put("passed", true).put("turns", 1).put("duration_ms", 2.5).put("tokens", 5);
        scoreboardRow.set("tools_called", JSON.createArrayNode()); scoreboardRow.set("failure_reasons", JSON.createArrayNode());
        scoreboardSuite.set("results", JSON.createArrayNode().add(scoreboardRow));
        String scoreboard = evaluation.formatScoreboard(scoreboardSuite);
        JsonNode diff = evaluation.diff(artifact, artifact);
        ObjectNode tamperedArtifact = ((ObjectNode) artifact.deepCopy());
        ((ObjectNode) tamperedArtifact.path("source_cases").path(0).path("observed")).put("content", "tampered after capture");
        boolean tamperedDiffRejected = false;
        try { evaluation.diff(artifact, tamperedArtifact); }
        catch (IshClient.IshException expected) { tamperedDiffRejected = true; }
        try (var evaluationPersistence = new PersistenceStore(ish)) {
          boolean tamperedRunSaveRejected = false;
          try { evaluation.saveRun(evaluationPersistence.handle(), "conformance-eval-tampered-run", tamperedArtifact); }
          catch (IshClient.IshException expected) { tamperedRunSaveRejected = true; }
          evaluation.saveRun(evaluationPersistence.handle(), "conformance-eval-run", artifact);
          JsonNode savedRun =
              evaluation.getRun(evaluationPersistence.handle(), "conformance-eval-run");
          List<JsonNode> savedRuns = evaluation.listRuns(evaluationPersistence.handle());
          ObjectNode firstObserved = JSON.createObjectNode().put("content", "1").put("duration_ms", 1);
          firstObserved.set("history", JSON.createArrayNode());
          ObjectNode secondObserved = JSON.createObjectNode().put("content", "2").put("duration_ms", 2);
          secondObserved.set("history", JSON.createArrayNode());
          ObjectNode secondCapture = JSON.createObjectNode().put("id", "second");
          secondCapture.set("observed", secondObserved);
          ObjectNode firstCapture = JSON.createObjectNode().put("id", "first");
          firstCapture.set("observed", firstObserved);
          JsonNode finalized = evaluation.finalizeRun(
              List.of(new EvaluationClient.EvalCase("one").id("first").expectedOutputContains("1"),
                  new EvaluationClient.EvalCase("two").id("second").expectedOutputContains("2")),
              List.of(secondCapture, firstCapture), true, false, null, null);
          List<String> tagNames = new ArrayList<>();
          byTag.path("groups").forEach(group -> tagNames.add(group.path("tag").asText()));
          tagNames.sort(String::compareTo);
          evaluationResults =
              JSON.createObjectNode()
                  .put("artifact_version", artifact.path("artifact_version").asInt())
                  .put("total", artifact.path("aggregate").path("total").asInt())
                  .put("passed", artifact.path("aggregate").path("passed").asInt())
                  .put("failed", artifact.path("aggregate").path("failed").asInt())
                  .put("accuracy_pct", artifact.path("aggregate").path("accuracy_pct").asDouble())
                  .put("total_tokens", artifact.path("aggregate").path("total_tokens").asInt())
                  .put("tag_count", byTag.path("tag_count").asInt())
                  .set("tag_names", JSON.valueToTree(tagNames));
          ((ObjectNode) evaluationResults)
              .put("quality_gate_passed", gate.path("passed").asBoolean())
              .set("quality_gate_failed_case_ids", gate.path("failed_case_ids").deepCopy());
          ((ObjectNode) evaluationResults)
              .put(
                  "replay_matches",
                  artifact
                          .path("input_sha256")
                          .asText()
                          .equals(replayed.path("input_sha256").asText())
                      && artifact
                          .path("report_sha256")
                          .asText()
                          .equals(replayed.path("report_sha256").asText()));
          ((ObjectNode) evaluationResults)
              .put("diff_unchanged", diff.path("unchanged").asInt())
              .put("diff_changed_count", diff.path("changed").size())
              .put("tampered_diff_rejected", tamperedDiffRejected)
              .put("tampered_run_save_rejected", tamperedRunSaveRejected)
              .put("jsonl_case_count", parsedJsonl.size())
              .put("scoreboard", scoreboard)
              .put(
                  "saved_run_matches",
                  savedRun != null
                      && savedRun
                          .path("input_sha256")
                          .asText()
                          .equals(artifact.path("input_sha256").asText())
                      && savedRun
                          .path("report_sha256")
                          .asText()
                          .equals(artifact.path("report_sha256").asText()))
              .put("saved_run_count", savedRuns.size());
          ((ObjectNode) evaluationResults).put("suite_finalization_order_matches",
              finalized.path("results").path(0).path("case_id").asText().equals("first")
                  && finalized.path("results").path(1).path("case_id").asText().equals("second")
                  && finalized.path("artifact").path("source_cases").path(0).path("id").asText().equals("first")
                  && finalized.path("artifact").path("source_cases").path(1).path("id").asText().equals("second"));
        }
      }
      if (testCase.path("persistence_claim").asBoolean()) {
        try (var persistence = new PersistenceStore(ish)) {
          var intent =
              new PersistenceStore.SideEffectIntent(
                  "conformance-irreversible-claim",
                  "step-51",
                  "conformance-key-51",
                  "charge_card",
                  "{\"amount\":51}",
                  PersistenceStore.SideEffectCapabilityTier.Neither,
                  PersistenceStore.SideEffectStatus.PendingIntent,
                  1.0,
                  1.0,
                  null,
                  null);
          var firstClaim = persistence.claimIrreversibleIntent(intent);
          String completedResult = "{\"receipt\":\"RCPT-51\"}";
          persistence.updateIntentStatus(
              intent.intentId(),
              PersistenceStore.SideEffectStatus.Completed,
              completedResult,
              null);
          var replay =
              persistence.claimIrreversibleIntent(
                  new PersistenceStore.SideEffectIntent(
                      intent.intentId(),
                      intent.stepId(),
                      intent.idempotencyKey(),
                      intent.toolName(),
                      intent.argumentsJson(),
                      intent.capabilityTier(),
                      PersistenceStore.SideEffectStatus.Completed,
                      intent.createdAt(),
                      2.0,
                      completedResult,
                      null));
          persistence.startTrace("default-trace");
          persistence.finishTrace("default-trace");
          JsonNode traceDefaults = persistence.listTraces().get(0);
          persistence.logSpan("child-span", "default-trace", "child", "tool", JSON.createObjectNode().put("ok", true), "parent-span", 1.0);
          String spanParentId = persistence.listSpans("default-trace").get(0).path("parent_span_id").asText();
          ObjectNode sharedSnapshot = JSON.createObjectNode();
          sharedSnapshot.set("value", JSON.createArrayNode().add(1).add(true));
          sharedSnapshot.set("nested", JSON.createObjectNode().put("format", "json"));
          persistence.saveSnapshot("shared-snapshot", sharedSnapshot, null);
          var restoredSnapshot = persistence.getSnapshot("shared-snapshot");
          boolean snapshotRoundTrip = restoredSnapshot != null && sharedSnapshot.equals(restoredSnapshot.payload());
          persistence.saveSessionMessage("shared-session", "assistant", "session-value", null, null, "session-agent", null);
          JsonNode restoredMessages = persistence.getSessionMessages("shared-session");
          JsonNode firstRestoredMessage = restoredMessages.get(0);
          boolean sessionRoundTrip = restoredMessages.size() == 1
              && "assistant".equals(firstRestoredMessage.path("role").asText())
              && "session-value".equals(firstRestoredMessage.path("content").asText())
              && "session-agent".equals(firstRestoredMessage.path("name").asText());
          ObjectNode stepInput = JSON.createObjectNode().put("source", "test");
          ObjectNode stepOutput = JSON.createObjectNode().put("ok", true);
          persistence.saveStep("shared-workflow", "persist", "shared-step", "key", "completed", stepInput, stepOutput, null, 7.0);
          JsonNode restoredStep = persistence.getStep("shared-step");
          boolean workflowStepRoundTrip = restoredStep != null
              && "shared-workflow".equals(restoredStep.path("workflow_id").asText())
              && "persist".equals(restoredStep.path("step_name").asText())
              && "key".equals(restoredStep.path("step_key").asText())
              && "test".equals(restoredStep.path("input").path("source").asText())
              && restoredStep.path("output").path("ok").asBoolean()
              && "completed".equals(restoredStep.path("status").asText());
          ObjectNode claimedSnapshotInitial = JSON.createObjectNode().put("snapshot_id", "claimed-snapshot").put("value", 1);
          persistence.saveSnapshot("claimed-snapshot", claimedSnapshotInitial, null);
          long claimedSnapshotRevision = persistence.getSnapshot("claimed-snapshot").revision();
          boolean claimedSnapshotOwned = persistence.claimResume("claimed-snapshot", claimedSnapshotRevision, "conformance-claim");
          if (!claimedSnapshotOwned) throw new IllegalStateException("could not claim snapshot for conformance write");
          var snapshotClaimSuccess = persistence.saveSnapshotClaimed(
              "claimed-snapshot", claimedSnapshotRevision, "conformance-claim",
              JSON.createObjectNode().put("snapshot_id", "claimed-snapshot").put("value", 2), 1700000001.0);
          var snapshotClaimConflict = persistence.saveSnapshotClaimed(
              "claimed-snapshot", claimedSnapshotRevision, "conformance-claim",
              JSON.createObjectNode().put("snapshot_id", "claimed-snapshot").put("value", 3), 1700000002.0);
          for (int index = 0; index < 25; index++)
            persistence.saveStep(
                "default-workflow-" + index,
                "step",
                null,
                null,
                "completed",
                JSON.createObjectNode(),
                JSON.createObjectNode(),
                null,
                0.0);
          JsonNode workflowDefaults = persistence.listWorkflows();
          List<String> workflowShapeKeys = new ArrayList<>();
          workflowDefaults.get(0).fieldNames().forEachRemaining(workflowShapeKeys::add);
          workflowShapeKeys.sort(String::compareTo);
          persistence.close();
          persistence.close();
          boolean closedRejectsOperations = false;
          try {
            persistence.listTraces();
          } catch (IllegalStateException expectedClosedState) {
            closedRejectsOperations = true;
          }
          ObjectNode firstJson = JSON.createObjectNode().put("claimed", firstClaim.claimed());
          if (firstClaim.completedResultJson() == null) firstJson.putNull("completed_result_json");
          else firstJson.put("completed_result_json", firstClaim.completedResultJson());
          ObjectNode replayJson = JSON.createObjectNode().put("claimed", replay.claimed());
          if (replay.completedResultJson() == null) replayJson.putNull("completed_result_json");
          else replayJson.put("completed_result_json", replay.completedResultJson());
          persistenceResults = JSON.createObjectNode().set("first_claim", firstJson);
          ((ObjectNode) persistenceResults).set("completed_replay", replayJson);
          ObjectNode traceDefaultJson =
              JSON.createObjectNode()
                  .put("agent_name", traceDefaults.path("agent_name").asText())
                  .put("input_prompt", traceDefaults.path("input_prompt").asText())
                  .put("status", traceDefaults.path("status").asText());
          ((ObjectNode) persistenceResults).set("trace_defaults", traceDefaultJson);
          ((ObjectNode) persistenceResults).put("workflow_default_count", workflowDefaults.size());
          ((ObjectNode) persistenceResults).put("span_parent_id", spanParentId);
          ((ObjectNode) persistenceResults).put("snapshot_round_trip", snapshotRoundTrip);
          ((ObjectNode) persistenceResults).put("session_round_trip", sessionRoundTrip);
          ((ObjectNode) persistenceResults).put("workflow_step_round_trip", workflowStepRoundTrip);
          ((ObjectNode) persistenceResults).set("snapshot_claim_success", JSON.valueToTree(snapshotClaimSuccess));
          ((ObjectNode) persistenceResults).set("snapshot_claim_conflict", JSON.valueToTree(snapshotClaimConflict));
          ((ObjectNode) persistenceResults)
              .set("workflow_default_shape_keys", JSON.valueToTree(workflowShapeKeys));
          ((ObjectNode) persistenceResults).put("closed_rejects_operations", closedRejectsOperations);
        }
      }
      if (testCase.path("persistence_limits").asBoolean()) {
        try (var defaultStore = new PersistenceStore(ish, null, "Memory", null, null);
            var zeroStore = new PersistenceStore(ish, null, "Memory", 0L, null)) {
          defaultStore.startTrace("limit-trace");
          defaultStore.finishTrace("limit-trace");
          defaultStore.saveStep(
              "limit-workflow",
              "step",
              "limit-snapshot",
              null,
              "completed",
              JSON.createObjectNode(),
              JSON.createObjectNode(),
              null,
              0.0);
          ObjectNode invalidErrors = JSON.createObjectNode();
          for (var entry : List.of(Map.entry("negative", -1.0), Map.entry("fractional", 1.5))) {
            String label = entry.getKey();
            double value = entry.getValue();
            ObjectNode create =
                JSON.createObjectNode().put("mode", "Memory").put("capacity", value);
            ObjectNode traces =
                JSON.createObjectNode().put("handle", defaultStore.handle()).put("limit", value);
            ObjectNode workflows =
                JSON.createObjectNode().put("handle", defaultStore.handle()).put("limit", value);
            invalidErrors.put(
                "capacity_" + label, captureIshError(ish, "persistence.create", create));
            invalidErrors.put(
                "trace_limit_" + label, captureIshError(ish, "persistence.trace.list", traces));
            invalidErrors.put(
                "workflow_limit_" + label,
                captureIshError(ish, "persistence.workflow.list", workflows));
          }
          ObjectNode telemetry;
          try (var telemetryStore = new PersistenceStore(ish)) {
            telemetryStore.setDiagnosticCapacity(2);
            for (int index = 1; index <= 3; index++) {
              telemetryStore.recordDiagnostic("write", "IOError", "failure-" + index, (double)index);
              telemetryStore.recordCommitLatency(index * 10);
            }
            var messages = JSON.createArrayNode();
            for (JsonNode row : telemetryStore.diagnostics()) messages.add(row.path("message").asText());
            var latency = telemetryStore.getCommitLatencyPercentiles();
            telemetryStore.clearDiagnostics();
            boolean cleared = telemetryStore.diagnostics().isEmpty();
            boolean rejected = false;
            try { telemetryStore.setDiagnosticCapacity(0); } catch (IshClient.IshException error) { rejected = true; }
            telemetry = JSON.createObjectNode().put("cleared", cleared).put("invalid_capacity_rejected", rejected);
            telemetry.set("fifo_messages", messages);
            telemetry.set("latency", latency);
          }
          persistenceLimitResults =
              JSON.createObjectNode()
                  .put("default_capacity", defaultStore.ringBufferStats().capacity())
                  .put("zero_capacity", zeroStore.ringBufferStats().capacity())
                  .put("default_trace_limit_count", defaultStore.listTraces().size())
                  .put("zero_trace_limit_count", defaultStore.listTraces(0).size())
                  .put("default_workflow_limit_count", defaultStore.listWorkflows().size())
                  .put("zero_workflow_limit_count", defaultStore.listWorkflows(0).size())
                  .set("invalid_errors", invalidErrors);
          ((ObjectNode)persistenceLimitResults).set("telemetry", telemetry);
        }
      }
      if (portableMemory != null) {
        String factoryDefaultScope;
        try (var factoryScopeProbe = new MemoryStore(ish)) {
          factoryScopeProbe.store("default-scope-probe", "Default scope is Rust-owned.");
          factoryDefaultScope =
              factoryScopeProbe.search("Default scope is Rust-owned.").entries().getFirst().scope();
        }
        String emptyDefaultScope;
        try (var emptyDefaultScopeProbe = new MemoryStore(ish, "")) {
          emptyDefaultScopeProbe.store("empty-default-scope-probe", "Empty default scope is Rust-owned.");
          emptyDefaultScope =
              emptyDefaultScopeProbe.search("Empty default scope is Rust-owned.").entries().getFirst().scope();
        }
        var search = portableMemory.search("quartz ledger invoice", "project");
        String defaultScope =
            portableMemory.search("Remember the shared API.").entries().getFirst().scope();
        String emptyScope =
            portableMemory.search("A deliberate empty scope.").entries().getFirst().scope();
        String promptBlock = portableMemory.systemPromptBlock();
        portableMemory.store("async-adapter-probe", "Stored through async API", "async");
        String asyncAdapterValue = portableMemory.get("async-adapter-probe", "async");
        var asyncAdapterMatches = portableMemory.search("Stored through async API", "async").entries();
        String recall = portableMemory.recallFormatted("quartz ledger invoice", "project");
        List<Map<String, String>> entries =
            search.entries().stream()
                .map(
                    entry ->
                        Map.of(
                            "scope", entry.scope(), "key", entry.key(), "content", entry.content()))
                .toList();
        List<String> toolNames = new ArrayList<>();
        request.toJson().path("tools").forEach(tool -> toolNames.add(tool.path("name").asText()));
        String defaultValue = portableMemory.get("default-note");
        String overrideValue = portableMemory.get("invoice", "project");
        String persistedValue = portableMemory.get("model-note");
        portableMemory.store("shared-config", "Alpha deployment target", "team");
        portableMemory.store("shared-config", "Beta deployment target", "project");
        portableMemory.store("shared-config", "Gamma deployment target", "team");
        String duplicateScopeProjectValue = portableMemory.get("shared-config", "project");
        String duplicateScopeUnscopedValue = portableMemory.get("shared-config");
        boolean oldTermsRemovedAfterOverwrite =
            portableMemory.search("Alpha deployment target").entries().isEmpty();
        var updatedSearch = portableMemory.search("Gamma deployment target").entries();
        boolean newTermsSearchableAfterOverwrite =
            updatedSearch.size() == 1
                && updatedSearch.getFirst().scope().equals("team")
                && updatedSearch.getFirst().key().equals("shared-config")
                && updatedSearch.getFirst().content().equals("Gamma deployment target");
        portableMemory.clear();
        String clearedValue = portableMemory.get("invoice", "project");
        String durableReopenedValue = null;
        int durableSearchCount = 0;
        boolean durableNamespaceIsolated = false;
        if (testCase.path("durable_memory").asBoolean()) {
          portableMemory.store("durable-pref", "reusable preference", "user");
          try (var reopened = new MemoryStore(ish, durableMemoryPersistence, "conformance-memory-user-a", "team");
              var isolated = new MemoryStore(ish, durableMemoryPersistence, "conformance-memory-user-b", "team")) {
            durableReopenedValue = reopened.get("durable-pref", "user");
            durableSearchCount = reopened.search("reusable preference", "user").entries().size();
            durableNamespaceIsolated = isolated.get("durable-pref", "user") == null;
          }
        }
        ObjectNode memoryJson =
            JSON.createObjectNode()
                .put("default_scope_value", defaultValue)
                .put("default_scope_name", defaultScope)
                .put("factory_default_scope_name", factoryDefaultScope)
                .put("empty_default_scope_name", emptyDefaultScope)
                .put("empty_scope_name", emptyScope)
                .put("override_scope_value", overrideValue)
                .set("search_entries", JSON.valueToTree(entries));
        memoryJson
            .put("recall_contains", recall)
            .put("prompt_contains", promptBlock)
            .set("tool_names", JSON.valueToTree(toolNames));
        if (persistedValue == null) memoryJson.putNull("persisted_value");
        else memoryJson.put("persisted_value", persistedValue);
        memoryJson
            .put("duplicate_scope_project_value", duplicateScopeProjectValue)
            .put("duplicate_scope_unscoped_value", duplicateScopeUnscopedValue)
            .put("store_get_search_roundtrip", "Stored through async API".equals(asyncAdapterValue)
                && asyncAdapterMatches.size() == 1
                && asyncAdapterMatches.getFirst().scope().equals("async")
                && asyncAdapterMatches.getFirst().key().equals("async-adapter-probe")
                && asyncAdapterMatches.getFirst().content().equals("Stored through async API"))
            .put("old_terms_removed_after_overwrite", oldTermsRemovedAfterOverwrite)
            .put("new_terms_searchable_after_overwrite", newTermsSearchableAfterOverwrite);
        if (clearedValue == null) memoryJson.putNull("cleared_value");
        else memoryJson.put("cleared_value", clearedValue);
        if (durableReopenedValue == null) memoryJson.putNull("durable_reopened_value");
        else memoryJson.put("durable_reopened_value", durableReopenedValue);
        memoryJson.put("durable_search_count", durableSearchCount)
            .put("durable_namespace_isolated", durableNamespaceIsolated);
        memoryResults = memoryJson;
        portableMemory.close();
      }
      if (durableMemoryPersistence != null) durableMemoryPersistence.close();
      if (durableMemoryRoot != null) {
        try (var paths = Files.walk(durableMemoryRoot)) {
          for (Path path : paths.sorted(java.util.Comparator.reverseOrder()).toList()) Files.deleteIfExists(path);
        }
      }
    }
    if (kind.equals("http_server_policy")) {
      try (var policyClient = new IshClient(Path.of(System.getenv("ISH_NATIVE_LIBRARY")))) {
        var policy = new HttpServerPolicy(policyClient);
        ObjectNode policyResult = JSON.createObjectNode();
        boolean bindDefaultAllowed = true;
        try { policy.validateBind(); } catch (RuntimeException error) { bindDefaultAllowed = false; }
        boolean bindRemoteWithAuthAllowed = true;
        try { policy.validateBind("0.0.0.0", true); } catch (RuntimeException error) { bindRemoteWithAuthAllowed = false; }
        boolean bindRemoteWithoutAuthRejected = false;
        try { policy.validateBind("0.0.0.0", false); } catch (RuntimeException error) { bindRemoteWithoutAuthRejected = true; }
        boolean invalidRouteBodyRejected = false;
        try { policy.planRoute("POST", "/run", "not-json", ""); } catch (RuntimeException error) { invalidRouteBodyRejected = true; }
        policyResult.put("bind_default_allowed", bindDefaultAllowed);
        policyResult.put("bind_remote_with_auth_allowed", bindRemoteWithAuthAllowed);
        policyResult.put("bind_remote_without_auth_rejected", bindRemoteWithoutAuthRejected);
        ObjectNode timeoutNormalization = JSON.createObjectNode();
        timeoutNormalization.put("default", policy.validateBindOptions("127.0.0.1", false, null));
        timeoutNormalization.put("negative", policy.validateBindOptions("127.0.0.1", false, -5.0));
        timeoutNormalization.put("below_minimum", policy.validateBindOptions("127.0.0.1", false, 0.05));
        timeoutNormalization.put("normal", policy.validateBindOptions("127.0.0.1", false, 1.25));
        policyResult.set("timeout_normalization", timeoutNormalization);
        policyResult.set("request_default", normalizedRequest(policy.validateRequest()));
        policyResult.set("request_authenticated", normalizedRequest(policy.validateRequest("Bearer token", "token", 10, 10)));
        policyResult.set("request_rejected_auth", normalizedRequest(policy.validateRequest("Bearer wrong", "token", 1, 10)));
        policyResult.set("request_rejected_size", normalizedRequest(policy.validateRequest("", null, 11, 10)));
        policyResult.set("request_rejected_framing", normalizedRequest(policy.validateRequest("", null, 0, 10, "gzip, chunked", false)));
        policyResult.set("request_chunked", normalizedRequest(policy.validateRequest("", null, 0, 10, "chunked", false)));
        policyResult.set("request_conflicting_framing", normalizedRequest(policy.validateRequest("", null, 0, 10, "chunked", true)));
        policyResult.set("route_health", normalizedRoute(policy.planRoute("GET", "/health")));
        policyResult.set("route_run", normalizedRoute(policy.planRoute("POST", "/run", "{\"prompt\":\"hello\"}", "")));
        policyResult.set("route_stream", normalizedRoute(policy.planRoute("GET", "/stream?prompt=hello+world&format=ndjson")));
        policyResult.set("route_events", normalizedRoute(policy.planRoute("GET", "/events?topic=agent%2Fdone")));
        policyResult.set("route_lookup", normalizedRoute(policy.planRoute("GET", "/v1/approvals/snap-1")));
        policyResult.set("route_resume", normalizedRoute(policy.planRoute("POST", "/resume/snap-2", "{\"approved\":false,\"feedback\":\"retry\"}", "")));
        policyResult.set("route_not_found", normalizedRoute(policy.planRoute("GET", "/missing")));
        policyResult.put("invalid_route_body_rejected", invalidRouteBodyRejected);
        var outcomes = new ArrayList<Map<String, Object>>();
        outcomes.add(Map.of("outcome", "ok", "data", Map.of("ok", true)));
        outcomes.add(Map.of("outcome", "approval_required", "snapshot_id", "s1", "reason", "review", "action", Map.of("tool", "write")));
        outcomes.add(Map.of("outcome", "unauthorized"));
        outcomes.add(Map.of("outcome", "bad_request", "error", "no"));
        outcomes.add(Map.of("outcome", "timeout"));
        outcomes.add(Map.of("outcome", "request_too_large"));
        outcomes.add(Map.of("outcome", "not_found", "path", "/missing"));
        outcomes.add(Map.of("outcome", "lookup_error", "error", "snapshot missing"));
        outcomes.add(Map.of("outcome", "not_configured", "error", "Not configured"));
        outcomes.add(Map.of("outcome", "server_error", "error", "failed"));
        outcomes.add(Map.of("outcome", "resume_error", "error", "failed"));
        ArrayNode outcomeStatuses = JSON.createArrayNode();
        for (var outcome : outcomes) outcomeStatuses.add(policyClient.invoke("server.response_plan", JSON.valueToTree(outcome)).path("status").asInt());
        policyResult.set("response_outcome_statuses", outcomeStatuses);
        policyResult.put("response_ok_body", policyClient.invoke("server.response_plan", JSON.valueToTree(Map.of("outcome", "ok", "data", Map.of("ok", true)))).path("body").asText());
        JsonNode responsePlanHeaders = policyClient.invoke("server.response_plan", JSON.valueToTree(Map.of("outcome", "ok", "data", Map.of("ok", true))));
        policyResult.set("response_plan_headers", JSON.createObjectNode().put("status", responsePlanHeaders.path("status").asInt()).put("reason_phrase", responsePlanHeaders.path("reason_phrase").asText()).put("content_type", responsePlanHeaders.path("content_type").asText()).put("connection", responsePlanHeaders.path("connection").asText()));
        policyResult.put("approval_response_body", policyClient.invoke("server.response_plan", JSON.valueToTree(outcomes.get(1))).path("body").asText());
        policyResult.put("stream_sse_agent", policyClient.invoke("server.stream_record", JSON.valueToTree(Map.of("format", "sse", "event_source", "agent", "data", Map.of("event_type", "delta", "text", "λ")))).path("record").asText());
        policyResult.put("stream_sse_bus", policyClient.invoke("server.stream_record", JSON.valueToTree(Map.of("format", "sse", "event_source", "bus", "data", Map.of("topic", "inventory.updated")))).path("record").asText());
        policyResult.set("stream_plan_sse", policyClient.invoke("server.stream_plan", JSON.valueToTree(Map.of("format", "sse"))));
        policyResult.set("stream_plan_ndjson", policyClient.invoke("server.stream_plan", JSON.valueToTree(Map.of("format", "ndjson"))));
        policyResult.put("not_found_status_path_body", policyClient.invoke("server.response_plan", JSON.valueToTree(Map.of("status", 404, "data", Map.of("path", "/missing")))).path("body").asText());
        policyResult.put("stream_ndjson", policyClient.invoke("server.stream_record", JSON.valueToTree(Map.of("format", "ndjson", "data", Map.of("text", "λ")))).path("record").asText());
        policyResult.put("stream_keepalive", policyClient.invoke("server.stream_record", JSON.valueToTree(Map.of("format", "sse", "data", JSON.nullNode(), "comment", "keepalive"))).path("record").asText());
        policyResult.put("stream_sse_error", policyClient.invoke("server.stream_record", JSON.valueToTree(Map.of("format", "sse", "event_source", "error", "data", Map.of("error", "failed")))).path("record").asText());
        policyResult.put("stream_ndjson_error", policyClient.invoke("server.stream_record", JSON.valueToTree(Map.of("format", "ndjson", "event_source", "error", "data", Map.of("error", "failed")))).path("record").asText());
        var statusInputs = new ArrayList<Map<String, Object>>();
        statusInputs.add(Map.of("status", 200, "data", Map.of("ok", true)));
        statusInputs.add(Map.of("status", 202, "data", Map.of("snapshot_id", "s1", "reason", "review", "action", Map.of("tool", "write"), "resume_url", "/resume/s1")));
        statusInputs.add(Map.of("status", 401, "data", Map.of("error", "ignored")));
        statusInputs.add(Map.of("status", 400, "data", Map.of("error", "bad")));
        statusInputs.add(Map.of("status", 408, "data", Map.of()));
        statusInputs.add(Map.of("status", 413, "data", Map.of()));
        statusInputs.add(Map.of("status", 404, "data", Map.of("error", "snapshot missing")));
        statusInputs.add(Map.of("status", 500, "data", Map.of("error", "failed")));
        statusInputs.add(Map.of("status", 501, "data", Map.of("error", "Not configured")));
        ArrayNode statusPathStatuses = JSON.createArrayNode();
        ArrayNode statusPathBodies = JSON.createArrayNode();
        for (var input : statusInputs) {
          JsonNode plan = policyClient.invoke("server.response_plan", JSON.valueToTree(input));
          statusPathStatuses.add(plan.path("status").asInt());
          statusPathBodies.add(plan.path("body").asText());
        }
        policyResult.set("response_status_path_statuses", statusPathStatuses);
        policyResult.set("response_status_path_bodies", statusPathBodies);
        httpServerPolicyResults = policyResult;
      }
    }
    ObjectNode output = JSON.createObjectNode();
    if (result == null) output.putNull("content");
    else output.put("content", result.path("content").asText());
    if (streamSummary == null) output.putNull("stream_summary");
    else output.set("stream_summary", streamSummary);
    output.put("error", failed);
    if (errorMessage == null) output.putNull("error_message");
    else output.put("error_message", errorMessage);
    output.set("model_config_errors", modelConfigErrors);
    output.set("host_model_results", kind.equals("host_model_callback") ? hostModelResults : JSON.nullNode());
    output.set("implicit_context_results", implicitContextResults);
    output.set("events", JSON.valueToTree(events));
    output.set(
        "tool_arguments",
        JSON.valueToTree(
            kind.equals("tool_metadata_batch")
                ? toolMetadataArguments.stream().sorted().toList()
                : toolArguments));
    output.put(
        "tool_calls",
        implicitContextToolCalls != null
            ? implicitContextToolCalls
            : result == null ? 0 : result.path("tool_calls_count").asInt());
    output.put("prompt_tokens", result == null ? 0 : result.path("prompt_tokens").asInt());
    output.put("completion_tokens", result == null ? 0 : result.path("completion_tokens").asInt());
    output.put("total_tokens", result == null ? 0 : result.path("total_tokens").asInt());
    output.put("total_cost_usd", result == null ? 0.0 : result.path("total_cost_usd").asDouble());
    output.set("abi", abi);
    output.set("state", state);
    output.set("durable_state_results", durableStateResults);
    output.set("context_result_publication", contextResultPublication);
    output.set("trace_context_results", traceContextResults);
    output.set("storage_connector_results", storageConnectorResults);
    output.set("checkpoint_results", checkpointResults);
    output.set("http_server_policy_results", httpServerPolicyResults);
    output.set("decision_results", decisionResults);
    output.set("otel_resolution", otelResolution);
    output.set("otel_wrapper_resolution", otelWrapperResolution);
    output.set("otel_lifecycle_spans", otelLifecycleSpans);
    output.set("otel_network_export", otelNetworkExport);
    output.set("otel_metrics_snapshot", otelMetricsSnapshot);
    output.set("otel_direct_metrics_snapshot", otelDirectMetricsSnapshot);
    output.put("otel_direct_metrics_closed_rejected", otelDirectMetricsClosedRejected);
    output.set("document_results", documentResults);
    output.set("sandbox_web_results", sandboxWebResults);
    output.set("sandbox_kernel_isolation_results", sandboxKernelIsolationResults);
    output.set("protocol_results", protocolResults);
    output.set("skill_results", skillResults);
    output.set("skill_bundle_results", skillBundleResults);
    output.set("skill_limit_results", skillLimitResults);
    output.set("prompt_results", promptResults);
    output.set("data_plane_results", dataPlaneResults);
    output.set("portable_helper_results", portableHelperResults);
    output.set("abi_validation_probe_results", abiValidationProbeResults);
    output.set("host_object_table_results", hostObjectTableResults);
    output.set("host_context_results", hostContextResults);
    output.set("security_results", securityResults);
    output.set("plan_results", planResults);
    output.set("memory_results", memoryResults);
    output.set("event_results", eventResults);
    output.set("event_callback_results", eventCallbackResults);
    output.set("mailbox_a2a_limit_results", mailboxA2ALimitResults);
    output.set("protocol_event_probes", protocolEventProbes);
    output.set("async_delegation_results", asyncDelegationResults);
    output.set("workflow_results", workflowResults);
    output.set("evaluation_results", evaluationResults);
    output.set("persistence_results", persistenceResults);
    output.set("persistence_limit_results", persistenceLimitResults);
    output.set(
        "tool_metadata_results",
        kind.equals("tool_metadata_batch")
            ? JSON.createObjectNode().put("max_active_calls", toolMetadataMaxActive.get())
            : null);
    output.set("verification", result == null ? null : result.get("verification"));
    System.out.print(JSON.writeValueAsString(output));
  }

  private static String captureIshError(IshClient client, String operation, JsonNode payload) {
    try {
      client.invoke(operation, payload);
      return "";
    } catch (RuntimeException error) {
      return error.getMessage();
    }
  }

  private static final class HostOnlyContextValue {
    public HostOnlyContextValue self;

    @Override
    public String toString() {
      return "host-value-preview";
    }
  }

  private static String errorText(Runnable operation) {
    try {
      operation.run();
      return null;
    } catch (RuntimeException error) {
      return error.getMessage();
    }
  }

  private static ObjectNode callbackErrorSummary(
      java.util.concurrent.CompletionStage<JsonNode> response) {
    try {
      JsonNode error = response.toCompletableFuture().join().path("error");
      ObjectNode summary = JSON.createObjectNode();
      if (error.has("code")) summary.put("code", error.path("code").asInt());
      else summary.putNull("code");
      if (error.has("message")) summary.put("message", error.path("message").asText());
      else summary.putNull("message");
      summary.put("exceptional", false);
      return summary;
    } catch (RuntimeException error) {
      return JSON.createObjectNode().putNull("code").putNull("message").put("exceptional", true);
    }
  }

  private static boolean probeRejected(IshClient client, String operation, Object payload) {
    try {
      client.invoke(operation, JSON.valueToTree(payload));
      return false;
    } catch (RuntimeException error) {
      return true;
    }
  }

  private static ObjectNode normalizedRequest(HttpServerPolicy.RequestValidation value) {
    ObjectNode result = JSON.createObjectNode();
    result.put("allowed", value.allowed());
    result.put("status", value.status());
    result.put("error", value.error());
    return result;
  }

  private static ObjectNode normalizedRoute(HttpServerPolicy.RoutePlan value) {
    ObjectNode result = JSON.createObjectNode();
    result.put("action", value.action());
    result.put("prompt", value.prompt());
    result.put("ndjson", value.ndjson());
    result.put("topic", value.topic());
    result.put("snapshot_id", value.snapshotId());
    result.put("approved", value.approved());
    if (value.feedback() == null) result.putNull("feedback");
    else result.set("feedback", value.feedback().deepCopy());
    result.put("path", value.path());
    return result;
  }

  private static JsonNode runProtocolEventProbes(IshClient client) throws Exception {
    String eventHandle =
        client.invoke("events.create", JSON.createObjectNode()).path("handle").asText();
    String subscription =
        client
            .invoke(
                "events.subscribe",
                JSON.valueToTree(Map.of("handle", eventHandle, "pattern", "task.*")))
            .path("subscription")
            .asText();
    ObjectNode batch =
        JSON.createObjectNode().put("handle", eventHandle).put("source", "conformance");
    batch.set(
        "events",
        JSON.valueToTree(
            List.of(
                Map.of("topic", "task.first", "payload", Map.of("mark", "first")),
                Map.of("topic", "other", "payload", Map.of("mark", "other")),
                Map.of("topic", "task.second", "payload", Map.of("mark", "second")))));
    client.invoke("events.publish_batch", batch);
    JsonNode polled =
        client.invoke(
            "events.poll", JSON.valueToTree(Map.of("subscription", subscription, "limit", 10)));
    boolean unsubscribed =
        client
            .invoke("events.unsubscribe", JSON.valueToTree(Map.of("subscription", subscription)))
            .path("unsubscribed")
            .asBoolean();
    client.invoke(
        "events.publish",
        JSON.valueToTree(
            Map.of("handle", eventHandle, "topic", "task.after", "payload", Map.of("n", 4))));

    String mailbox =
        client
            .invoke(
                "events.mailbox.create",
                JSON.valueToTree(
                    Map.of(
                        "max_queue_messages",
                        2,
                        "overflow_policy",
                        "DropOldest",
                        "tenant_id",
                        "conformance-probe")))
            .path("handle")
            .asText();
    for (String value : List.of("first", "second", "third"))
      client.invoke(
          "events.mailbox.send",
          JSON.valueToTree(
              Map.of("handle", mailbox, "topic", "probe", "payload", Map.of("value", value))));
    List<String> survivors = new ArrayList<>();
    for (int i = 0; i < 2; i++) {
      String payload =
          client
              .invoke("events.mailbox.pop", JSON.valueToTree(Map.of("handle", mailbox)))
              .path("message")
              .path("payload")
              .asText();
      survivors.add(JSON.readTree(payload).path("value").asText());
    }
    long gapSequence =
        client
            .invoke("events.mailbox.delivery_gaps", JSON.valueToTree(Map.of("handle", mailbox)))
            .path("delivery_gaps")
            .get(0)
            .path("first_missing_sequence")
            .asLong();

    JsonNode mcpDefault =
        client.invoke(
            "mcp.client.request",
            JSON.valueToTree(Map.of("id", 1, "method", "tools/list", "params", Map.of())));
    JsonNode mcpOverride =
        client.invoke(
            "mcp.client.request",
            JSON.valueToTree(
                Map.of(
                    "id",
                    "x",
                    "method",
                    "tools/list",
                    "params",
                    Map.of(),
                    "protocol_version",
                    "2026-07-28",
                    "client_name",
                    "case-client",
                    "client_version",
                    "2")));
    String acp = client.invoke("acp.create", JSON.createObjectNode()).path("handle").asText();
    String sid =
        client
            .invoke(
                "acp.handle_rpc",
                JSON.valueToTree(
                    Map.of(
                        "handle",
                        acp,
                        "request",
                        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session/create\"}")))
            .path("session_id")
            .asText();
    String ready =
        client
            .invoke(
                "acp.session_status", JSON.valueToTree(Map.of("handle", acp, "session_id", sid)))
            .path("status")
            .asText();
    ObjectNode cancel =
        JSON.createObjectNode().put("jsonrpc", "2.0").put("id", 2).put("method", "session/cancel");
    cancel.set("params", JSON.valueToTree(Map.of("sessionId", sid)));
    client.invoke(
        "acp.handle_rpc",
        JSON.valueToTree(Map.of("handle", acp, "request", JSON.writeValueAsString(cancel))));
    String cancelled =
        client
            .invoke(
                "acp.session_status", JSON.valueToTree(Map.of("handle", acp, "session_id", sid)))
            .path("status")
            .asText();
    int invalidAcpCode =
        client
            .invoke("acp.handle_rpc", JSON.valueToTree(Map.of("handle", acp, "request", "{}")))
            .path("response")
            .path("error")
            .path("code")
            .asInt();

    String a2a =
        client
            .invoke("a2a.create", JSON.valueToTree(Map.of("max_messages", 2)))
            .path("handle")
            .asText();
    for (String value : List.of("first", "second", "third")) {
      ObjectNode args =
          JSON.createObjectNode()
              .put("handle", a2a)
              .put("sender", "a")
              .put("recipient", "b")
              .put("action", "query")
              .put("correlation_id", "group");
      args.set("payload", JSON.valueToTree(Map.of("value", value)));
      JsonNode message = client.invoke("a2a.message.create", args).path("message");
      client.invoke(
          "a2a.message.append", JSON.valueToTree(Map.of("handle", a2a, "message", message)));
    }
    JsonNode a2aHistory =
        client
            .invoke(
                "a2a.history", JSON.valueToTree(Map.of("handle", a2a, "correlation_id", "group")))
            .path("messages");
    String sse =
        client
            .invoke(
                "agui.event.sse",
                JSON.valueToTree(
                    Map.of("event_type", "token", "data", Map.of("text", "λ"), "timestamp", 1.5)))
            .path("sse")
            .asText();
    double aguiDefaultTimestamp =
        new AGUIEvent(client, "token", JSON.getNodeFactory().textNode("default timestamp"))
            .timestamp();
    ObjectNode unicodeArgs = JSON.createObjectNode().put("id", 1).put("method", "tools/call");
    unicodeArgs.set(
        "params", JSON.valueToTree(Map.of("value", "λ/雪", "nested", Map.of("ok", true))));
    JsonNode unicodeRequest = client.invoke("mcp.client.request", unicodeArgs);

    ObjectNode result = JSON.createObjectNode();
    ArrayNode eventOrder = JSON.createArrayNode();
    boolean eventFilter = true;
    for (JsonNode entry : polled.path("messages")) {
      JsonNode event = JSON.readTree(entry.asText());
      eventOrder.add(event.path("mark").asText());
      eventFilter &= !event.path("mark").asText().equals("other");
    }
    result.set("event_order", eventOrder);
    result.put("event_filter_excludes_other_topic", eventFilter);
    result.put("event_unsubscribe", unsubscribed);
    result.put(
        "event_negative_limit_rejected",
        probeRejected(client, "events.poll", Map.of("subscription", subscription, "limit", -1)));
    result.set("mailbox_survivors", JSON.valueToTree(survivors));
    result.put("mailbox_gap_sequence", gapSequence);
    result.put(
        "mcp_default_version",
        mcpDefault
            .path("params")
            .path("_meta")
            .path("io.modelcontextprotocol/protocolVersion")
            .asText());
    result.put(
        "mcp_override_client",
        mcpOverride
            .path("params")
            .path("_meta")
            .path("io.modelcontextprotocol/clientInfo")
            .path("name")
            .asText());
    result.put(
        "mcp_id_mismatch_rejected",
        probeRejected(
            client,
            "mcp.client.result",
            Map.of(
                "response",
                Map.of("jsonrpc", "2.0", "id", 2, "result", Map.of()),
                "expected_id",
                1)));
    result.set("acp_statuses", JSON.valueToTree(List.of(ready, cancelled)));
    result.put("acp_invalid_request_code", invalidAcpCode);
    ArrayNode retained = JSON.createArrayNode();
    a2aHistory.forEach(item -> retained.add(item.path("payload").path("value").asText()));
    result.set("a2a_retained_payload_order", retained);
    result.put("a2a_correlation_count", a2aHistory.size());
    result.put(
        "a2a_fractional_limit_rejected",
        probeRejected(client, "a2a.history", Map.of("handle", a2a, "limit", 1.5)));
    result.put("agui_sse", sse);
    result.put("agui_default_timestamp_is_valid", Double.isFinite(aguiDefaultTimestamp) && aguiDefaultTimestamp > 0);
    result.put(
        "agui_invalid_event_rejected",
        probeRejected(
            client,
            "agui.event.validate",
            Map.of("event_type", "unsupported", "data", Map.of(), "timestamp", 1.5)));
    result.put("json_roundtrip_unicode", unicodeRequest.path("params").path("value").asText());
    result.put(
        "json_roundtrip_nested",
        unicodeRequest.path("params").path("nested").path("ok").asBoolean());
    return result;
  }

  private static final class ConformanceStorageConnector implements StorageConnector {
    private final Map<String, JsonNode> rows = new LinkedHashMap<>();
    private static String key(String collection, String recordKey) { return collection + "\u0000" + recordKey; }

    @Override public synchronized JsonNode get(String collection, String recordKey) {
      JsonNode value = rows.get(key(collection, recordKey));
      return value == null ? null : value.deepCopy();
    }

    @Override public synchronized void put(String collection, String recordKey, JsonNode record) {
      rows.put(key(collection, recordKey), record.deepCopy());
    }

    @Override public synchronized boolean putIf(String collection, String recordKey, JsonNode record, Long expectedRevision) {
      String id = key(collection, recordKey);
      JsonNode current = rows.get(id);
      if (expectedRevision == null ? current != null
          : current == null || current.path("revision").asLong(Long.MIN_VALUE) != expectedRevision) return false;
      rows.put(id, record.deepCopy());
      return true;
    }

    @Override public synchronized List<JsonNode> query(String collection, JsonNode filters, String orderBy,
        boolean descending, Integer limit) {
      List<JsonNode> result = new ArrayList<>();
      String prefix = collection + "\u0000";
      for (Map.Entry<String, JsonNode> entry : rows.entrySet()) {
        if (!entry.getKey().startsWith(prefix)) continue;
        boolean matches = true;
        if (filters != null && filters.isObject()) {
          var fields = filters.fields();
          while (fields.hasNext()) {
            var filter = fields.next();
            if (!entry.getValue().path(filter.getKey()).equals(filter.getValue())) { matches = false; break; }
          }
        }
        if (matches) result.add(entry.getValue().deepCopy());
      }
      if (orderBy != null) result.sort((a, b) -> {
        int compared = a.path(orderBy).asText().compareTo(b.path(orderBy).asText());
        return descending ? -compared : compared;
      });
      return limit == null ? result : new ArrayList<>(result.subList(0, Math.min(limit, result.size())));
    }

    @Override public synchronized boolean delete(String collection, String recordKey) {
      return rows.remove(key(collection, recordKey)) != null;
    }

    synchronized boolean tamperRunnerCheckpointDigest(String runId) {
      String id = key("runner_checkpoints", runId);
      JsonNode record = rows.get(id);
      if (record == null) return false;
      ObjectNode tampered = record.deepCopy();
      tampered.put("state_sha256", "0".repeat(64));
      rows.put(id, tampered);
      return true;
    }
  }
}
