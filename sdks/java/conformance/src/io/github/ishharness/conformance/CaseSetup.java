package io.github.ishharness.conformance;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import io.github.ishharness.IshException;
import io.github.ishharness.McpServer;
import io.github.ishharness.McpServerCreateRequest;
import io.github.ishharness.McpServerHandleRequest;
import io.github.ishharness.PersistenceOpenConnectorRequest;
import io.github.ishharness.PersistenceStore;
import java.io.IOException;
import java.net.URI;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.time.Duration;
import java.util.AbstractMap;
import java.util.ArrayList;
import java.util.Iterator;
import java.util.List;
import java.util.Map;
import java.util.Optional;
import java.util.Set;
import java.util.TreeMap;
import java.util.TreeSet;
import java.util.UUID;

/**
 * The first half of the Rust runner's run_case (main.rs): the preamble, the early-return kinds and the agent setup and
 * run, up to just before `let mut state_val = Value::Null;`. CaseProbes continues from the same Ctx.
 */
public final class CaseSetup {
  private CaseSetup() {}

  // ---- the preamble ----

  /** The case JSON, kind, mock URL and the owned-handle / temp-dir lists. */
  public static Ctx start() {
    Ctx c = new Ctx();
    String file = System.getenv("ISH_CONFORMANCE_CASE_FILE");
    if (file != null) {
      try {
        c.caseJson = Files.readString(Path.of(file), StandardCharsets.UTF_8);
      } catch (IOException error) {
        throw new IllegalStateException("failed to read conformance case file: " + error.getMessage(), error);
      }
    } else {
      c.caseJson = Probes.envStr("ISH_CONFORMANCE_CASE_JSON");
    }
    try {
      c.testCase = Host.MAPPER.readTree(c.caseJson);
    } catch (IOException error) {
      throw new IllegalStateException("invalid case json: " + error.getMessage(), error);
    }
    if (c.testCase == null) {
      throw new IllegalStateException("invalid case json: empty input");
    }
    c.kind = str(idx(c.testCase, "kind"));
    c.mockUrl = Probes.envStr("ISH_CONFORMANCE_MOCK_URL");
    c.ownedHandles = new ArrayList<>();
    c.tempGuards = new ArrayList<>();
    return c;
  }

  // ---- the early-return kinds ----

  /** The output of an early-return kind, or null when the case continues with run(c). */
  public static JsonNode early(Ctx c) {
    JsonNode testCase = c.testCase;
    String kind = c.kind;
    String mockUrl = c.mockUrl;

    if (kind.equals("duplicate_tool_names")) {
      ObjectNode req = obj(
          "agent_name", "agent",
          "model", obj(
              "provider", strOr(testCase.get("provider"), "openai_chat"),
              "name", strOr(testCase.get("root_model"), "gpt-4.1"),
              "base_url", mockUrl,
              "api_key", "conformance-test-key"),
          "tools", arr(
              obj("name", "duplicate_lookup", "description", "", "parameters", obj("type", "object", "properties", obj())),
              obj("name", "duplicate_lookup", "description", "", "parameters", obj("type", "object", "properties", obj()))),
          "user_prompt", "Probe duplicate tool names.");
      JsonNode temp = present(testCase.get("temperature"));
      if (temp != null) {
        ((ObjectNode) req.get("model")).set("temperature", temp.deepCopy());
      }
      Probes.AgentCallbackState st = newState(kind, Host.F.objectNode());
      String errMsg;
      try {
        callAgent(req, false, false, false, false, st);
        errMsg = null;
      } catch (Host.InvokeError err) {
        errMsg = err.message;
      }
      JsonNode abi = Host.invoke("abi.schema", obj());
      return obj(
          "content", null,
          "stream_summary", null,
          "error", errMsg != null,
          "error_message", errMsg,
          "events", arr(),
          "tool_arguments", arr(),
          "tool_calls", 0,
          "abi", abi);
    }

    if (kind.equals("http_server_socket")) {
      JsonNode results = Sockets.httpServerSocketResults(testCase);
      return obj(
          "content", null,
          "stream_summary", null,
          "error", false,
          "events", arr(),
          "tool_arguments", arr(),
          "tool_calls", 0,
          "http_socket_results", results,
          "abi", Host.invoke("abi.schema", obj()));
    }

    if (kind.equals("http_server_host_decisions")) {
      // Rust owns the HTTP server decisions hosts used to make: bind defaults and the stable
      // error codes. The socket facts are the http_server_socket case.
      JsonNode bind = Host.invoke("server.validate_bind", obj(
          "host", "0.0.0.0", "has_auth_token", true, "port", 0, "max_body_bytes", 0,
          "webhook_url", "", "public_base_url", "", "handler_timeout_ms", 1500));
      JsonNode bindDefaults = Host.invoke("server.validate_bind", obj());
      JsonNode negativeTimeout = Probes.invokeFailed("server.validate_bind", obj("handler_timeout_ms", -1));
      JsonNode missingTool = Probes.invokeFailed("agent.run",
          obj("user_prompt", "x", "tools", arr(obj("name", "lookup")), "registered_tools", arr()));
      ObjectNode mcpInfo;
      try {
        McpServer mcpServer = McpServer.create(Host.client(),
            Host.typed(McpServerCreateRequest.class, obj("server_name", "", "server_version", "")));
        Optional<Map<String, JsonNode>> response = mcpServer.handle(
            Host.typed(McpServerHandleRequest.class, obj("request", obj("jsonrpc", "2.0", "id", 1, "method", "initialize",
                "params", obj("protocolVersion", "2024-11-05")))),
            new TreeMap<>(),
            null).response();
        mcpInfo = obj("response", response.<JsonNode>map(CaseSetup::mapNode).orElse(null));
        mcpServer.close();
      } catch (IshException error) {
        throw Host.InvokeError.from(error);
      }
      ObjectNode results = obj(
          "bind_resolved", bind,
          "bind_defaults", bindDefaults,
          "bind_negative_handler_timeout_rejected", negativeTimeout != null,
          "missing_tool_code", missingTool,
          "mcp_default_identity", at(mcpInfo, "response", "result", "serverInfo", "name"));
      JsonNode abi = Host.invoke("abi.schema", obj());
      return obj(
          "content", null,
          "stream_summary", null,
          "error", false,
          "events", arr(),
          "tool_arguments", arr(),
          "tool_calls", 0,
          "http_server_policy_results", results,
          "abi", abi);
    }
    return null;
  }

  // ---- setup and the agent run ----

  /** The setup and agent-run section of run_case (everything after the early kinds, before the probe sections). */
  public static void run(Ctx c) {
    JsonNode testCase = c.testCase;
    String kind = c.kind;
    String mockUrl = c.mockUrl;

    // Build history
    if (kind.equals("context_compaction") || kind.equals("context_compaction_boundary") || kind.equals("context_compaction_window")) {
      List<JsonNode> h = new ArrayList<>();
      h.add(obj("role", "system", "content", "System instruction anchor"));
      h.add(obj("role", "user", "content", "Turn 1: Root objective"));
      if (kind.equals("context_compaction") || kind.equals("context_compaction_window")) {
        long turns = u64Or(idx(testCase, "history_turns"), 0);
        for (long i = 0; i < turns; i++) {
          h.add(obj("role", "assistant", "content", "Step " + i + " completed"));
          h.add(obj("role", "tool", "name", "read_doc", "content", "Document snippet " + i));
        }
        h.add(obj("role", "user", "content", "Turn 22: What is the current summary?"));
      } else {
        h.add(obj("role", "assistant", "content", "Prior step"));
        h.add(obj("role", "tool", "name", "read_doc", "content", "Prior observation"));
      }
      c.history = h;
    } else {
      c.history = null;
    }
    if (kind.equals("observation_tombstone") || kind.equals("nano_preset")) {
      List<JsonNode> h = new ArrayList<>();
      h.add(obj("role", "tool", "name", "heavy_query", "content", "old-result:" + "x".repeat(120)));
      h.add(obj("role", "assistant", "content", "Next query"));
      h.add(obj("role", "tool", "name", "heavy_query", "content", "latest-result:" + "y".repeat(120)));
      c.history = h;
    }

    // Build model object
    c.isHostModel = kind.equals("host_model_callback");
    JsonNode providers = testCase.get("providers");
    if (c.isHostModel) {
      c.modelValue = obj("temperature", 0.25);
    } else if (kind.equals("model_providers_facade")) {
      // The run's model is what the ModelProviders facade builds: model.config's `config`, unchanged.
      c.modelValue = idx(Host.invoke("model.config", obj(
          "provider", "openai_chat", "model", "gpt-4.1", "base_url", mockUrl,
          "api_key", "conformance-test-key", "temperature", idx(testCase, "temperature"))), "config").deepCopy();
    } else if (asBool(testCase.get("model_by_name")) == Boolean.TRUE) {
      // A model given by name (the schema's string shorthand): Rust resolves the endpoint and key from the environment.
      c.modelValue = Host.F.textNode(strOr(testCase.get("root_model"), "gpt-4.1"));
    } else if (providers != null && providers.isArray()) {
      ArrayNode mapped = Host.F.arrayNode();
      for (JsonNode p : providers) {
        mapped.add(Probes.normalizeProviderEntry(p, mockUrl));
      }
      c.modelValue = obj("providers", mapped);
    } else {
      JsonNode options = testCase.get("model_options");
      ObjectNode m = options != null && options.isObject() ? ((ObjectNode) options).deepCopy() : Host.F.objectNode();
      m.put("provider", strOr(testCase.get("provider"), "openai_chat"));
      m.put("name", strOr(testCase.get("root_model"), "gpt-4.1"));
      m.put("base_url", mockUrl);
      m.put("api_key", "conformance-test-key");
      if (!kind.equals("model_decisions_api")) {
        JsonNode ra = present(testCase.get("retry_attempts"));
        if (ra != null) {
          m.set("retry_attempts", ra.deepCopy());
        }
      }
      JsonNode temp = present(testCase.get("temperature"));
      if (temp != null) {
        m.set("temperature", temp.deepCopy());
      }
      c.modelValue = m;
    }

    // ContextStore setup (shared or implicit)
    c.sharedContextHandle = null;
    if (kind.equals("portable_subagent_nested") || kind.equals("portable_subagent_depth")
        || kind.equals("context_result_publication") || kind.equals("implicit_context")) {
      String h = handleOf(Host.invoke("context.create", obj()));
      c.ownedHandles.add(h);
      if (!kind.equals("implicit_context")) {
        JsonNode initial = testCase.get("initial_source_data");
        if (initial != null && initial.isObject()) {
          for (Iterator<Map.Entry<String, JsonNode>> it = initial.fields(); it.hasNext();) {
            Map.Entry<String, JsonNode> e = it.next();
            Host.invoke("context.set", obj("handle", h, "key", e.getKey(), "value", e.getValue()));
          }
        }
      }
      c.sharedContextHandle = h;
    }

    // Trace store / Checkpoint store
    c.storageConnectorTest = boolOr(testCase.get("storage_connector_test"), false);
    c.agentTraceConnector = c.storageConnectorTest ? new Host.MemoryConnector() : null;
    // The store a host connector backs; it lives as long as the case so it is never closed early.
    c.connectorStores = new ArrayList<>();
    if (kind.equals("agent_trace_context")) {
      String h;
      if (c.agentTraceConnector != null) {
        try {
          PersistenceStore store = Host.client().openPersistenceConnector(
              Host.typed(PersistenceOpenConnectorRequest.class, obj("mode", "Memory", "capacity", 128, "overflow_policy", "Reject")),
              c.agentTraceConnector.handler(),
              null);
          h = store.handleId();
          c.connectorStores.add(store);
        } catch (IshException error) {
          throw Host.InvokeError.from(error);
        }
      } else {
        h = handleOf(Host.invoke("persistence.create", obj("mode", "Memory")));
      }
      c.ownedHandles.add(h);
      c.agentTraceHandle = h;
    } else {
      c.agentTraceHandle = null;
    }

    c.needsCheckpoint = kind.equals("agent_checkpoint") || kind.equals("agent_checkpoint_stream")
        || boolOr(testCase.get("agent_checkpoint_reconcile"), false);
    if (c.needsCheckpoint) {
      Path cpDir = Probes.uniqueTempDir("ish-conformance-checkpoint-store-");
      Path dbPath = cpDir.resolve("runner-checkpoint.sqlite");
      c.tempGuards.add(new Probes.TempDirGuard(cpDir));
      String h = handleOf(Host.invoke("persistence.create", obj("path", dbPath.toString(), "mode", "DiskSync")));
      c.ownedHandles.add(h);
      c.checkpointHandle = h;
    } else {
      c.checkpointHandle = null;
    }

    if (kind.equals("plan_agent_tool")) {
      String h = handleOf(Host.invoke("plan.create", obj()));
      c.ownedHandles.add(h);
      c.planningHandle = h;
    } else {
      c.planningHandle = null;
    }

    // Memory store
    if (boolOr(testCase.get("durable_memory"), false)) {
      Path directory = Path.of(System.getProperty("java.io.tmpdir")).resolve("ish-conformance-memory-db-" + UUID.randomUUID());
      try {
        Files.createDirectories(directory);
      } catch (IOException error) {
        throw new IllegalStateException("create durable memory database directory: " + error.getMessage(), error);
      }
      c.tempGuards.add(new Probes.TempDirGuard(directory));
      String handle = handleOf(Host.invoke("persistence.create",
          obj("path", directory.resolve("memory.sqlite3").toString(), "mode", "DiskSync")));
      c.ownedHandles.add(handle);
      c.durableMemoryPersistenceHandle = handle;
    } else {
      c.durableMemoryPersistenceHandle = null;
    }
    if (boolOr(testCase.get("memory_store"), false)) {
      ObjectNode memoryArgs = obj("default_scope", "team");
      if (c.durableMemoryPersistenceHandle != null) {
        memoryArgs.put("persistence_handle", c.durableMemoryPersistenceHandle);
        memoryArgs.put("namespace", "conformance-memory-user-a");
      }
      String h = handleOf(Host.invoke("memory.create", memoryArgs));
      c.ownedHandles.add(h);
      Host.invoke("memory.store", obj("handle", h, "key", "default-note", "content", "Remember the shared API."));
      Host.invoke("memory.store", obj("handle", h, "key", "invoice", "content", "Quartz ledger invoice INV-42.", "scope", "project"));
      Host.invoke("memory.store", obj("handle", h, "key", "empty-scope-note", "content", "A deliberate empty scope.", "scope", ""));
      c.portableMemoryHandle = h;
    } else {
      c.portableMemoryHandle = null;
    }

    // SkillCatalog
    if (kind.equals("skill_tool_activation") || kind.equals("skill_tool_roundtrip") || kind.equals("skill_bundle_tool_activation")) {
      String h = handleOf(Host.invoke("skills.create", obj()));
      c.ownedHandles.add(h);
      Host.invoke("skills.register", obj(
          "handle", h,
          "name", "incident-review",
          "description", "Review incident evidence",
          "content", "Use the timestamped source notes."));
      if (kind.equals("skill_tool_roundtrip")) {
        Path root = Probes.uniqueTempDir("ish-conformance-agent-skill-");
        Path skillDir = root.resolve("field-guide");
        Path refDir = skillDir.resolve("references");
        try {
          Files.createDirectories(refDir);
          Files.writeString(skillDir.resolve("SKILL.md"),
              "---\nname: field-guide\ndescription: Read trace detail\n---\n# Field Guide\nUse trace ids.\n", StandardCharsets.UTF_8);
          Files.writeString(refDir.resolve("trace.md"), "trace-id: span-7\n", StandardCharsets.UTF_8);
        } catch (IOException error) {
          throw new IllegalStateException("write skill files: " + error.getMessage(), error);
        }
        Host.invoke("skills.add_search_path", obj("handle", h, "path", root.toString()));
        c.tempGuards.add(new Probes.TempDirGuard(root));
      }
      c.skillCatalogHandle = h;
    } else {
      c.skillCatalogHandle = null;
    }

    // Security / ObjectTable / BlobTable handles attached to Agent
    if (kind.equals("secret_masker_attachment")) {
      String h = handleOf(Host.invoke("security.masker.create", obj("known_secrets", arr("private-token-456"))));
      c.ownedHandles.add(h);
      c.attachedSecretMaskerHandle = h;
    } else {
      c.attachedSecretMaskerHandle = null;
    }

    if (kind.equals("data_policy_handle_attachment")) {
      String h = handleOf(Host.invoke("data_policy.create", obj("mask_secrets", true, "mask_pii", true)));
      c.ownedHandles.add(h);
      c.attachedDataPolicyHandle = h;
    } else {
      c.attachedDataPolicyHandle = null;
    }

    if (kind.equals("object_table_handle_resolution") || kind.equals("object_table_binary_reference_resolution")) {
      String h = handleOf(Host.invoke("data.object.create", obj()));
      c.ownedHandles.add(h);
      ObjectNode storePayload = obj("handle", h);
      JsonNode bytes = present(testCase.get("object_table_payload_bytes"));
      if (bytes != null) {
        storePayload.set("bytes", bytes.deepCopy());
      } else {
        storePayload.set("text", idx(testCase, "object_table_payload").deepCopy());
      }
      String reference = str(idx(Host.invoke("data.object.store", storePayload), "reference"));
      JsonNode expected = idx(testCase, "object_table_reference");
      if (!expected.isTextual() || !expected.textValue().equals(reference)) {
        throw new Host.InvokeError("object table reference mismatch: " + reference);
      }
      c.attachedObjectTableHandle = h;
    } else {
      c.attachedObjectTableHandle = null;
    }

    c.blobTableHandle = null;
    if (kind.equals("blob_table_reference_resolution")) {
      JsonNode dir = testCase.has("storage_path") ? testCase.get("storage_path") : Host.F.nullNode();
      String h = handleOf(Host.invoke("data.blob.create", dir.isNull() ? obj() : obj("directory", dir)));
      c.ownedHandles.add(h);
      ObjectNode storePayload = obj("handle", h);
      JsonNode bytes = present(testCase.get("blob_payload_bytes"));
      if (bytes != null) {
        storePayload.set("bytes", bytes.deepCopy());
      } else {
        storePayload.set("text", idx(testCase, "blob_payload").deepCopy());
      }
      String reference = str(idx(Host.invoke("data.blob.store", storePayload), "reference"));
      JsonNode expected = idx(testCase, "blob_reference");
      if (!expected.isTextual() || !expected.textValue().equals(reference)) {
        throw new Host.InvokeError("blob table reference mismatch: " + reference);
      }
      c.blobTableHandle = h;
    } else if (kind.equals("auto_virtualize_large_tool_output")) {
      String h = handleOf(Host.invoke("data.blob.create", obj()));
      c.ownedHandles.add(h);
      c.blobTableHandle = h;
    }

    // Tools list
    List<JsonNode> configuredTools = new ArrayList<>();
    JsonNode flags = testCase.get("tool_flags");
    c.toolFlags = flags != null && flags.isObject() ? ((ObjectNode) flags).deepCopy() : Host.F.objectNode();

    if (kind.equals("skill_bundle_tool_activation")) {
      String scH = java.util.Objects.requireNonNull(c.skillCatalogHandle);
      configuredTools.add(obj(
          "name", "review_document",
          "description", "Review a case document.",
          "parameters", obj("type", "object", "properties", obj("case_id", obj("type", "string")), "required", arr("case_id")),
          "requires_skill", "incident-review",
          "skill_catalog_handle", scH));
    }
    if (kind.equals("host_model_callback")) {
      configuredTools.add(obj(
          "name", "lookup",
          "description", "Look up a host model callback fixture.",
          "parameters", obj("type", "object", "properties", obj("key", obj("type", "string")), "required", arr("key"))));
    }
    if (kind.equals("speculative_prefetch")) {
      configuredTools.add(obj(
          "name", "read_metrics",
          "description", "Read system metrics",
          "parameters", obj("type", "object", "properties", obj()),
          "read_only", true));
      configuredTools.add(obj(
          "name", "write_metrics",
          "description", "Write system metrics",
          "parameters", obj("type", "object", "properties", obj()),
          "read_only", false));
    }
    if (kind.equals("tool_metadata_batch")) {
      for (String name : new String[] {"metadata_a", "metadata_b"}) {
        ObjectNode def = obj(
            "name", name,
            "description", "Observe tool metadata scheduling.",
            "parameters", obj("type", "object", "properties", obj("value", obj("type", "string")), "required", arr("value")));
        for (Iterator<Map.Entry<String, JsonNode>> it = c.toolFlags.fields(); it.hasNext();) {
          Map.Entry<String, JsonNode> e = it.next();
          def.set(e.getKey(), e.getValue().deepCopy());
        }
        configuredTools.add(def);
      }
    }
    if (kind.equals("portable_subagent_tool_allowlist")) {
      configuredTools.add(obj(
          "name", "echo",
          "description", "Echo the supplied value",
          "parameters", obj("type", "object", "properties", obj("value", obj("type", "string")), "required", arr("value"))));
      configuredTools.add(obj(
          "name", "flaky_query",
          "description", "Look up a record.",
          "parameters", obj("type", "object", "properties", obj("query", obj("type", "string")), "required", arr("query"))));
    }
    if (kind.equals("auto_virtualize_large_tool_output") || kind.equals("context_offload_tool_output")) {
      configuredTools.add(obj(
          "name", "large_output",
          "description", "Return a long record body.",
          "parameters", obj("type", "object", "properties", obj("value", obj("type", "string")), "required", arr("value"))));
    }
    if (kind.equals("tool_array_strategies") || kind.equals("tool_array_zip_unequal") || kind.equals("tool_array_empty")) {
      String[] strategies = kind.equals("tool_array_strategies") ? new String[] {"zip", "cartesian_product"} : new String[] {"zip"};
      for (String strategy : strategies) {
        boolean zip = strategy.equals("zip");
        configuredTools.add(obj(
            "name", zip ? "zip_pairs" : "cartesian_pairs",
            "description", zip ? "Pair corresponding entries." : "Pair every left and right entry.",
            "parameters", obj(
                "type", "object",
                "properties", obj(
                    "left", obj("type", "array", "items", obj("type", "string")),
                    "right", obj("type", "array", "items", obj("type", "string"))),
                "required", arr("left", "right")),
            "unfoldable", true,
            "unfold_strategy", strategy));
      }
    }
    if (kind.equals("tool_array_invalid_strategy")) {
      configuredTools.add(obj(
          "name", "invalid_pairs",
          "description", "Pair arrays with an invalid strategy.",
          "parameters", obj(
              "type", "object",
              "properties", obj(
                  "left", obj("type", "array", "items", obj("type", "string")),
                  "right", obj("type", "array", "items", obj("type", "string"))),
              "required", arr("left", "right")),
          "unfoldable", true,
          "unfold_strategy", "invalid"));
    }
    if (kind.equals("tool_errors")) {
      configuredTools.add(obj(
          "name", "failing_lookup",
          "description", "Look up a record; this one always fails.",
          "parameters", obj("type", "object", "properties", obj("value", obj("type", "string")), "required", arr("value"))));
    }
    if (kind.equals("tool_array_fanout") || kind.equals("tool_array_fanout_limit")) {
      configuredTools.add(obj(
          "name", "batch_lookup",
          "description", "Look up each supplied record.",
          "parameters", obj(
              "type", "object",
              "properties", obj("items", obj("type", "array", "items", obj("type", "string"))),
              "required", arr("items")),
          "unfoldable", true));
    }
    if (kind.equals("circuit_breaker")) {
      configuredTools.add(obj(
          "name", "flaky_query",
          "description", "Look up a record.",
          "parameters", obj("type", "object", "properties", obj("query", obj("type", "string")), "required", arr("query"))));
    } else if (Set.of(
        "tool_lifecycle",
        "tool_input_guardrail",
        "tool_input_guardrail_denied_command",
        "tool_output_guardrail",
        "literal_argument_sanitization",
        "data_policy_handle_attachment",
        "object_table_handle_resolution",
        "object_table_binary_reference_resolution",
        "blob_table_reference_resolution",
        "known_secret_masking",
        "secret_masker_attachment",
        "sovereign_secret_masking",
        "provider_tool_call",
        "source_register_resolution",
        "context_result_publication",
        "approved_action_tool").contains(kind)) {
      ObjectNode props = obj("value", obj("type", "string"));
      if (kind.equals("source_register_resolution")) {
        props.set("worker_id", obj("type", "integer"));
      }
      configuredTools.add(obj(
          "name", "echo",
          "description", kind.equals("approved_action_tool") ? "Execute an approved action." : "Echo the supplied value",
          "parameters", obj("type", "object", "properties", props, "required", arr("value")),
          "raw_handles", kind.equals("source_register_resolution"),
          "requires_approval", kind.equals("approved_action_tool")));
    }

    if (c.portableMemoryHandle != null) {
      configuredTools.addAll(arrayOrEmpty(idx(Host.invoke("memory.agent_tools", obj("handle", c.portableMemoryHandle)), "tools")));
    }
    if (c.planningHandle != null) {
      configuredTools.addAll(arrayOrEmpty(idx(Host.invoke("plan.agent_tools", obj("handle", c.planningHandle)), "tools")));
    }
    if (c.skillCatalogHandle != null) {
      List<JsonNode> st = arrayOrEmpty(idx(Host.invoke("skills.agent_tools", obj("handle", c.skillCatalogHandle, "max_active", 1)), "tools"));
      if (kind.equals("host_subagent_callback")) {
        configuredTools.removeIf(t -> "task".equals(textOrNull(idx(t, "name"))));
      }
      // Prepend skills tools before configured_tools (matches TS line 1186)
      st.addAll(configuredTools);
      configuredTools = st;
    }
    if (kind.equals("host_subagent_callback")) {
      configuredTools.removeIf(t -> "task".equals(textOrNull(idx(t, "name"))));
      JsonNode params = idx(Host.invoke("subagent.task.schema",
          obj("subagents", obj("reviewer", "Review source evidence"))), "parameters").deepCopy();
      configuredTools.add(obj(
          "name", "task",
          "description", "Delegate a task to a specialized autonomous subagent ('reviewer'). Provide subagent_name and prompt.",
          "parameters", params,
          "return_direct", true));
    }

    c.agentName = strOr(testCase.get("agent_name"), "agent");

    if (c.sharedContextHandle != null) {
      List<JsonNode> ctxTools = arrayOrEmpty(idx(Host.invoke("context.agent_tools",
          obj("handle", c.sharedContextHandle, "agent_name", c.agentName)), "tools"));
      Set<String> ctxNames = new TreeSet<>();
      for (JsonNode t : ctxTools) {
        String n = textOrNull(idx(t, "name"));
        if (n != null) {
          ctxNames.add(n);
        }
      }
      configuredTools.removeIf(t -> {
        String n = textOrNull(idx(t, "name"));
        return n != null && ctxNames.contains(n);
      });
      configuredTools.addAll(ctxTools);
    }
    c.configuredTools = configuredTools;

    // Build instructions / system_prompt
    c.omitSys = boolOr(testCase.get("omit_system_prompt"), false);
    c.baseParts = new ArrayList<>();
    if (!c.omitSys) {
      c.baseParts.add("Follow the user instruction exactly.");
      if (c.portableMemoryHandle != null) {
        String block = str(idx(Host.invoke("memory.prompt", obj("handle", c.portableMemoryHandle)), "prompt_block"));
        if (!block.isEmpty()) {
          c.baseParts.add(block);
        }
      }
    }
    c.baseInstructions = c.omitSys ? "" : String.join("\n\n", c.baseParts);
    if (c.skillCatalogHandle != null) {
      String scPrompt = str(idx(Host.invoke("skills.prompt", obj("handle", c.skillCatalogHandle)), "prompt"));
      if (!scPrompt.isEmpty() && !c.baseInstructions.contains("### Available Skills (Progressive Disclosure)")) {
        if (c.baseInstructions.isEmpty()) {
          c.baseInstructions = scPrompt;
        } else {
          c.baseInstructions = c.baseInstructions + "\n\n" + scPrompt;
        }
      }
    }

    c.rustSubagents = Probes.buildSubagentsJson(testCase, mockUrl);
    c.promptSubagents = new ArrayList<>();
    for (JsonNode s : c.rustSubagents) {
      c.promptSubagents.add(new AbstractMap.SimpleEntry<>(str(idx(s, "name")), str(idx(s, "description"))));
    }
    if (kind.equals("host_subagent_callback")) {
      c.promptSubagents.add(new AbstractMap.SimpleEntry<>("reviewer", "Review source evidence"));
    }

    if (c.sharedContextHandle != null) {
      String cp = str(idx(Host.invoke("context.prompt", obj("handle", c.sharedContextHandle)), "prompt"));
      c.contextBlock = cp.isEmpty() ? null : cp;
    } else {
      c.contextBlock = null;
    }

    if (c.sharedContextHandle == null && c.promptSubagents.isEmpty()) {
      if (c.omitSys && c.skillCatalogHandle == null) {
        c.systemPrompt = null;
      } else {
        c.systemPrompt = c.baseInstructions;
      }
    } else {
      c.systemPrompt = Probes.assembleAgentPrompt(c.baseInstructions, c.promptSubagents, c.contextBlock);
    }

    // Build base agent request object
    ObjectNode agentReq = Host.F.objectNode();
    agentReq.put("agent_name", c.agentName);
    agentReq.set("model", c.modelValue);
    if (c.systemPrompt != null) {
      agentReq.put("system_prompt", c.systemPrompt);
    }
    agentReq.put("user_prompt", strOr(testCase.get("user_prompt"), "Return the expected response."));
    if (!configuredTools.isEmpty()) {
      agentReq.set("tools", arrOf(configuredTools));
    }
    if (c.history != null) {
      agentReq.set("history", arrOf(c.history));
    }
    if (kind.equals("speculative_prefetch")) {
      agentReq.set("speculative_draft_model", obj(
          "provider", "openai_chat",
          "name", "draft-model",
          "base_url", mockUrl,
          "api_key", "conformance-test-key",
          "retry_attempts", 0,
          "temperature", 0));
      agentReq.put("speculative_gate", "read_only");
    }
    if (c.attachedSecretMaskerHandle != null) {
      agentReq.put("secret_masker_handle", c.attachedSecretMaskerHandle);
    }
    if (c.attachedDataPolicyHandle != null) {
      agentReq.put("data_policy_handle", c.attachedDataPolicyHandle);
    }
    if (c.attachedObjectTableHandle != null) {
      agentReq.put("object_table_handle", c.attachedObjectTableHandle);
    }
    if (c.blobTableHandle != null) {
      agentReq.put("blob_table_handle", c.blobTableHandle);
    }
    if (c.sharedContextHandle != null) {
      agentReq.put("context_handle", c.sharedContextHandle);
    }
    if (c.skillCatalogHandle != null) {
      agentReq.put("skill_catalog_handle", c.skillCatalogHandle);
      agentReq.put("max_active_skills", 1);
    }
    String persistenceHandle = c.agentTraceHandle != null ? c.agentTraceHandle : c.checkpointHandle;
    if (persistenceHandle != null) {
      agentReq.put("persistence_handle", persistenceHandle);
    }
    if (!c.rustSubagents.isEmpty()) {
      agentReq.set("subagents", arrOf(c.rustSubagents));
    }
    if (kind.equals("artifact_barrier") || kind.equals("artifact_barrier_complete")) {
      agentReq.put("artifact_barrier", true);
      agentReq.set("expected_artifacts", arr(idx(testCase, "artifact_path")));
    }
    Probes.copyAgentFields(testCase, agentReq);
    if (kind.equals("host_subagent_normalized_arguments") || kind.equals("host_subagent_unknown_name")
        || kind.equals("host_subagent_nested_depth")) {
      agentReq.set("host_subagents", arr(obj(
          "name", "reviewer",
          "description", "Review source evidence",
          "return_direct", kind.equals("host_subagent_normalized_arguments"))));
      agentReq.set("registered_tools", arr());
    }
    if (kind.equals("host_tool_unregistered")) {
      // A descriptor with neither an operation nor a host function: Rust rejects it before any model call.
      agentReq.set("tools", arr(obj(
          "name", "lookup",
          "description", "Look up a record.",
          "parameters", obj("type", "object", "properties", obj()))));
      agentReq.set("registered_tools", arr());
    }
    c.agentReq = agentReq;

    c.hasPolicy = kind.equals("literal_argument_sanitization");
    c.hasLifecycle = kind.equals("model_lifecycle") || kind.equals("tool_lifecycle")
        || kind.equals("before_model_failure") || kind.equals("provider_failure");

    c.state = newState(kind, c.toolFlags);
    setNestedModel(c.state, agentReq.has("model") ? agentReq.get("model").deepCopy() : Host.F.nullNode());
    if (kind.equals("host_subagent_unknown_name")) {
      setHostSubagentResults(c.state, obj("host_invocations", 0));
    }
    if (kind.equals("host_subagent_nested_depth")) {
      setHostSubagentResults(c.state, obj("outer_invocations", 0));
    }

    c.result = null;
    c.failed = false;
    c.errorMessage = null;
    c.raisedError = false;
    c.raisedCallbackId = null;
    c.raisedCode = null;
    c.streamSummary = null;
    c.streamedContent = null;
    c.streamMetrics = null;
    c.modelConfigErrors = null;
    c.implicitContextResults = null;
    c.traceContextResults = null;
    c.storageConnectorResults = null;
    c.checkpointResults = null;
    c.contextResultPublication = null;
    c.decisionResults = null;
    c.otelResolution = null;
    c.otelWrapperResolution = null;
    c.otelLifecycleSpans = null;
    c.otelNetworkExport = null;
    c.otelMetricsSnapshot = null;
    c.otelDirectMetricsSnapshot = null;
    c.otelDirectMetricsClosedRejected = null;

    if (kind.equals("fractional_model_options") || kind.equals("model_option_probes")) {
      modelOptionProbes(c);
    } else if (kind.equals("provider_model_name_default") || kind.equals("provider_inference")) {
      ObjectNode mc;
      if (kind.equals("provider_model_name_default")) {
        mc = obj("provider", "openai_chat", "base_url", mockUrl, "api_key", "conformance-test-key");
      } else {
        JsonNode config = testCase.get("model_config");
        mc = config != null && config.isObject() ? ((ObjectNode) config).deepCopy() : Host.F.objectNode();
        mc.put("base_url", mockUrl);
      }
      try {
        JsonNode res = Host.invoke("agent.run", obj(
            "agent_name", "provider-default-probe",
            "model", mc,
            "system_prompt", "Follow the user instruction exactly.",
            "user_prompt", "Return the expected response.",
            "max_turns", 1));
        c.streamedContent = textOrNull(res.get("content"));
        c.result = res;
      } catch (Host.InvokeError err) {
        c.failed = true;
        c.errorMessage = err.message;
      }
    } else if (boolOr(testCase.get("agent_checkpoint_reconcile"), false)) {
      checkpointReconcile(c);
    } else if (kind.equals("agent_checkpoint") || kind.equals("agent_checkpoint_stream")) {
      agentCheckpoint(c);
    } else if (kind.equals("otel_exporter_preset_resolution")) {
      otelExporterPresetResolution(c);
    } else if (kind.equals("model_decisions_api")) {
      ObjectNode req = obj(
          "provider", idx(testCase, "provider"),
          "model", idx(testCase, "model"),
          "base_url", mockUrl,
          "api_key", "conformance-test-key",
          "input", idx(testCase, "input"),
          "questions", idx(testCase, "questions"));
      JsonNode t = present(testCase.get("timeout"));
      if (t != null) {
        req.set("timeout", t.deepCopy());
      }
      JsonNode ra = present(testCase.get("retry_attempts"));
      if (ra != null) {
        req.set("retry_attempts", ra.deepCopy());
      }
      try {
        JsonNode resp = Host.invoke("model.decide", req);
        c.decisionResults = obj(
            "model", idx(resp, "model"),
            "provider", idx(resp, "provider"),
            "answers", idx(resp, "answers"),
            "input_tokens", idx(resp, "input_tokens"),
            "output_tokens", idx(resp, "output_tokens"));
      } catch (Host.InvokeError err) {
        c.failed = true;
        c.errorMessage = err.message;
      }
    } else if (kind.equals("provider_streaming")) {
      try {
        callAgent(agentReq.deepCopy(), true, c.hasPolicy, c.hasLifecycle, c.isHostModel, c.state);
        c.streamSummary = new ArrayList<>(streamSummaryOf(c.state));
        c.streamedContent = takeStreamedContent(c.state);
        c.streamMetrics = takeStreamMetrics(c.state);
      } catch (Host.InvokeError err) {
        c.failed = true;
        c.errorMessage = err.message;
        List<JsonNode> ss = new ArrayList<>(streamSummaryOf(c.state));
        c.streamSummary = ss.isEmpty() ? null : ss;
      }
    } else if (kind.equals("implicit_context")) {
      ObjectNode req1 = agentReq.deepCopy();
      ObjectNode req2Map = agentReq.deepCopy();
      req2Map.put("user_prompt", strOr(testCase.get("second_prompt"), "Read the shared value."));
      try {
        JsonNode first = callAgent(req1, false, c.hasPolicy, c.hasLifecycle, c.isHostModel, c.state);
        if (c.sharedContextHandle != null) {
          String cp = str(idx(Host.invoke("context.prompt", obj("handle", c.sharedContextHandle)), "prompt"));
          String cb = cp.isEmpty() ? null : cp;
          String sp2 = Probes.assembleAgentPrompt(c.baseInstructions, c.promptSubagents, cb);
          req2Map.put("system_prompt", sp2);
        }
        JsonNode second = callAgent(req2Map, false, c.hasPolicy, c.hasLifecycle, c.isHostModel, c.state);
        c.implicitContextResults = obj(
            "first_content", idx(first, "content"),
            "second_content", idx(second, "content"),
            "first_tool_calls", idx(first, "tool_calls_count"),
            "second_tool_calls", idx(second, "tool_calls_count"));
        c.result = second;
      } catch (Host.InvokeError err) {
        c.failed = true;
        c.errorMessage = err.message;
      }
    } else {
      ObjectNode runReq = agentReq.deepCopy();
      if (kind.equals("agent_trace_context")) {
        runReq.set("trace_context", idx(testCase, "trace_context").deepCopy());
      }
      JsonNode res = null;
      Host.InvokeError runError = null;
      try {
        res = callAgent(runReq, false, c.hasPolicy, c.hasLifecycle, c.isHostModel, c.state);
      } catch (Host.InvokeError err) {
        runError = err;
      }
      if (runError == null) {
        if (kind.equals("agent_trace_context")) {
          agentTraceResults(c);
        }
        c.result = res;
      } else {
        c.failed = true;
        // The SDK keeps the host error that failed the run as the error's cause.
        c.raisedCallbackId = runError.cause != null ? Long.valueOf(1) : null;
        c.raisedError = true;
        c.raisedCode = runError.code;
        c.errorMessage = runError.message;
      }
    }

    if (kind.equals("context_result_publication") && !c.failed) {
      if (c.sharedContextHandle != null) {
        JsonNode entry = idx(Host.invoke("context.get", obj("handle", c.sharedContextHandle, "key", "echo")), "entry").deepCopy();
        c.contextResultPublication = obj(
            "value", idx(entry, "value"),
            "author", idx(entry, "author"));
      }
    }
  }

  // ---- the branches of the run, in source order ----

  private static void modelOptionProbes(Ctx c) {
    String kind = c.kind;
    ObjectNode defaultProbes = obj("retry_attempts", arr(1.5), "max_output_tokens", arr(1.5));
    JsonNode given = c.testCase.get("model_option_probes");
    JsonNode probes = given != null && given.isObject() ? given : defaultProbes;
    ObjectNode errorsMap = Host.F.objectNode();
    for (Iterator<Map.Entry<String, JsonNode>> it = probes.fields(); it.hasNext();) {
      Map.Entry<String, JsonNode> entry = it.next();
      String field = entry.getKey();
      List<JsonNode> errs = new ArrayList<>();
      for (JsonNode val : arrayOrEmpty(entry.getValue())) {
        ObjectNode m = obj(
            "provider", "openai_chat",
            "model", "gpt-4.1",
            "base_url", c.mockUrl,
            "api_key", "conformance-test-key");
        m.set(field, val.deepCopy());
        ObjectNode probeReq = obj(
            "agent_name", "model-option-probes",
            "model", m,
            "system_prompt", "Follow the user instruction exactly.",
            "user_prompt", "Return the expected response.");
        try {
          Host.invoke("agent.run", probeReq);
          errs.add(Host.F.nullNode());
        } catch (Host.InvokeError err) {
          errs.add(Host.F.textNode(err.message));
        }
      }
      if (kind.equals("fractional_model_options")) {
        errorsMap.set(field, errs.isEmpty() ? Host.F.nullNode() : errs.get(0));
      } else {
        errorsMap.set(field, arrOf(errs));
      }
    }
    c.modelConfigErrors = errorsMap;
  }

  private static void checkpointReconcile(Ctx c) {
    String cpH = java.util.Objects.requireNonNull(c.checkpointHandle);
    String runId = str(at(c.testCase, "agent_options", "checkpoint_run_id"));
    try {
      JsonNode res = callAgent(c.agentReq.deepCopy(), false, c.hasPolicy, c.hasLifecycle, c.isHostModel, c.state);
      c.result = res;
      c.failed = false;
      c.errorMessage = "provider failure was expected";
    } catch (Host.InvokeError err) {
      c.failed = true;
      c.errorMessage = err.message;
    }
    JsonNode before = idx(Host.invoke("runner.checkpoint.get", obj("handle", cpH, "run_id", runId)), "checkpoint").deepCopy();
    if (before.isNull()) {
      throw new Host.InvokeError("provider failure did not persist a runner checkpoint");
    }
    long seq = u64Or(idx(before, "sequence"), 0) + 1;
    long rev = u64Or(idx(before, "revision"), 0);
    ObjectNode cpState = obj(
        "checkpoint_version", 1,
        "sequence", seq,
        "conformance", "verified",
        "details", obj("mode", "explicit-reconciliation"));
    JsonNode after = idx(Host.invoke("runner.checkpoint.reconcile", obj(
        "handle", cpH,
        "run_id", runId,
        "expected_revision", rev,
        "sequence", seq,
        "state", cpState)), "checkpoint").deepCopy();
    Host.invoke("persistence.flush", obj("handle", cpH));
    JsonNode stateJson = idx(after, "state_json");
    JsonNode parsedState;
    try {
      parsedState = Host.MAPPER.readTree(stateJson.isTextual() ? stateJson.textValue() : "null");
      if (parsedState == null) {
        parsedState = Host.F.nullNode();
      }
    } catch (IOException error) {
      parsedState = Host.F.nullNode();
    }
    Long afterRevision = asU64(idx(after, "revision"));
    Long afterSequence = asU64(idx(after, "sequence"));
    c.checkpointResults = obj(
        "checkpoint_status_before", idx(before, "status"),
        "checkpoint_status_after", idx(after, "status"),
        "revision_incremented", afterRevision != null && afterRevision == rev + 1,
        "sequence_incremented", afterSequence != null && afterSequence == seq,
        "reconciled_state_preserved", jsonEquals(Probes.canonicalJson(parsedState), Probes.canonicalJson(cpState)));
  }

  private static void agentCheckpoint(Ctx c) {
    String cpH = java.util.Objects.requireNonNull(c.checkpointHandle);
    String runId = str(at(c.testCase, "agent_options", "checkpoint_run_id"));
    ObjectNode req1 = c.agentReq.deepCopy();
    ObjectNode req2 = c.agentReq.deepCopy();
    req2.put("resume_checkpoint", true);
    String firstContent;
    String resumedContent;
    JsonNode resVal;
    if (c.kind.equals("agent_checkpoint_stream")) {
      callAgent(req1, true, c.hasPolicy, c.hasLifecycle, c.isHostModel, c.state);
      firstContent = takeStreamedContent(c.state);
      clearStreamSummary(c.state);
      takeStreamMetrics(c.state);
      JsonNode secondRes = callAgent(req2, true, c.hasPolicy, c.hasLifecycle, c.isHostModel, c.state);
      resumedContent = takeStreamedContent(c.state);
      JsonNode sm = takeStreamMetrics(c.state);
      resVal = sm != null ? sm : secondRes;
    } else {
      JsonNode r1 = callAgent(req1, false, c.hasPolicy, c.hasLifecycle, c.isHostModel, c.state);
      JsonNode r2 = callAgent(req2, false, c.hasPolicy, c.hasLifecycle, c.isHostModel, c.state);
      firstContent = textOrNull(idx(r1, "content"));
      resumedContent = textOrNull(idx(r2, "content"));
      resVal = r2;
    }
    c.result = resVal;
    JsonNode cp = idx(Host.invoke("runner.checkpoint.get", obj("handle", cpH, "run_id", runId)), "checkpoint").deepCopy();
    Host.invoke("persistence.flush", obj("handle", cpH));
    boolean missingIsNull = idx(Host.invoke("runner.checkpoint.get",
        obj("handle", cpH, "run_id", "missing-conformance-run")), "checkpoint").isNull();
    String missingRecErr;
    try {
      Host.invoke("runner.checkpoint.reconcile", obj(
          "handle", cpH,
          "run_id", "missing-conformance-run",
          "expected_revision", 1,
          "sequence", 0,
          "state", obj("checkpoint_version", 1)));
      missingRecErr = "";
    } catch (Host.InvokeError err) {
      missingRecErr = err.message == null ? "" : err.message;
    }
    c.checkpointResults = obj(
        "first_content", firstContent,
        "resumed_content", resumedContent,
        "checkpoint_status", idx(cp, "status"),
        "checkpoint_present", !cp.isNull(),
        "store_flush_succeeded", true,
        "missing_get_is_null", missingIsNull,
        "missing_reconcile_rejected", !missingRecErr.isEmpty(),
        "missing_reconcile_error_contains", missingRecErr.contains("does not exist") ? "does not exist" : "");
  }

  private static void otelExporterPresetResolution(Ctx c) {
    JsonNode testCase = c.testCase;
    String mockUrl = c.mockUrl;
    List<JsonNode> reqs = arrayOrEmpty(idx(testCase, "otel_requests"));
    ArrayNode resolutions = Host.F.arrayNode();
    for (JsonNode r : reqs) {
      resolutions.add(Host.invoke("otel.resolve_exporter", r));
    }
    c.otelResolution = resolutions;

    JsonNode wrapperResolved = Host.invoke("otel.resolve_exporter", obj(
        "preset", "langtrace",
        "api_key", "trace-token",
        "headers", obj("x-custom", "kept")));
    ObjectNode wrapperHeaders = Host.F.objectNode();
    JsonNode hmap = idx(wrapperResolved, "headers");
    if (hmap.isObject()) {
      for (Iterator<Map.Entry<String, JsonNode>> it = hmap.fields(); it.hasNext();) {
        Map.Entry<String, JsonNode> e = it.next();
        if (!e.getKey().toLowerCase(java.util.Locale.ROOT).equals("content-type")) {
          wrapperHeaders.set(e.getKey(), e.getValue().deepCopy());
        }
      }
    }
    c.otelWrapperResolution = obj(
        "endpoint", idx(wrapperResolved, "endpoint"),
        "headers", wrapperHeaders);

    List<JsonNode> contexts = arrayOrEmpty(idx(testCase, "otel_lifecycle_contexts"));
    JsonNode firstCtx = idx(contexts.get(0), "context").deepCopy();
    ArrayNode standardSpans = Host.F.arrayNode();
    ArrayNode genaiSpans = Host.F.arrayNode();
    for (JsonNode entry : contexts) {
      String ev = str(idx(entry, "event"));
      if (ev.equals("after_model") || ev.equals("after_tool") || ev.equals("model_error") || ev.equals("tool_error")) {
        standardSpans.add(Host.invoke("otel.lifecycle_span", obj(
            "service_name", "conformance-otel",
            "mode", "full",
            "context", idx(entry, "context"),
            "genai", false,
            "now_ns", Probes.nowNs())));
        genaiSpans.add(Host.invoke("otel.lifecycle_span", obj(
            "service_name", "conformance-otel",
            "mode", "full",
            "context", idx(entry, "context"),
            "genai", true,
            "now_ns", Probes.nowNs())));
      }
    }
    c.otelLifecycleSpans = obj(
        "standard", standardSpans,
        "genai", genaiSpans);

    JsonNode span = Host.invoke("otel.lifecycle_span", obj(
        "service_name", "conformance-otel-network",
        "mode", "digest",
        "context", firstCtx,
        "genai", false,
        "now_ns", Probes.nowNs()));
    JsonNode exportPayload = Host.invoke("otel.export_payload", obj(
        "service_name", "conformance-otel-network",
        "spans", arr(span)));
    HttpClient http = HttpClient.newBuilder().connectTimeout(Duration.ofSeconds(5)).build();
    try {
      http.send(HttpRequest.newBuilder(URI.create(mockUrl + "/traces"))
              .timeout(Duration.ofSeconds(5))
              .header("Content-Type", "application/json")
              .header("x-conformance-export", "kept")
              .POST(HttpRequest.BodyPublishers.ofString(exportPayload.toString(), StandardCharsets.UTF_8))
              .build(),
          HttpResponse.BodyHandlers.discarding());
    } catch (IOException | IllegalArgumentException error) {
      // the export result is not read; the barrier below reports what the collector saw
    } catch (InterruptedException error) {
      Thread.currentThread().interrupt();
    }
    String barrierBody;
    try {
      barrierBody = http.send(HttpRequest.newBuilder(URI.create(mockUrl + "/__wait_for_otel"))
              .timeout(Duration.ofSeconds(5))
              .GET()
              .build(),
          HttpResponse.BodyHandlers.ofString(StandardCharsets.UTF_8)).body();
    } catch (IOException | IllegalArgumentException error) {
      throw new Host.InvokeError("otel barrier failed: " + error.getMessage());
    } catch (InterruptedException error) {
      Thread.currentThread().interrupt();
      throw new Host.InvokeError("otel barrier failed: " + error.getMessage());
    }
    JsonNode barrier;
    try {
      barrier = Host.MAPPER.readTree(barrierBody);
      if (barrier == null) {
        throw new IOException("empty body");
      }
    } catch (IOException error) {
      throw new Host.InvokeError("otel barrier json failed: " + error.getMessage());
    }
    JsonNode cap = idx(idx(barrier, "requests"), 0);
    JsonNode payload = idx(cap, "body");
    List<JsonNode> resourceSpans = arrayOrEmpty(idx(payload, "resourceSpans"));
    JsonNode firstRs = resourceSpans.isEmpty() ? Host.F.nullNode() : resourceSpans.get(0);
    List<JsonNode> scopeSpans = arrayOrEmpty(idx(firstRs, "scopeSpans"));
    List<JsonNode> spans = scopeSpans.isEmpty() ? new ArrayList<>() : arrayOrEmpty(idx(scopeSpans.get(0), "spans"));
    List<JsonNode> resAttrs = arrayOrEmpty(at(firstRs, "resource", "attributes"));
    String svcName = null;
    for (JsonNode a : resAttrs) {
      if ("service.name".equals(textOrNull(idx(a, "key")))) {
        svcName = textOrNull(at(a, "value", "stringValue"));
        break;
      }
    }
    String ctype = str(at(cap, "headers", "content-type")).split(";", -1)[0];
    JsonNode requests = idx(barrier, "requests");
    c.otelNetworkExport = obj(
        "request_count", requests.isArray() ? requests.size() : 0,
        "content_type", ctype,
        "custom_header", at(cap, "headers", "x-conformance-export"),
        "service_name", svcName,
        "span_count", spans.size(),
        "span_name", spans.isEmpty() ? null : textOrNull(idx(spans.get(0), "name")));

    String metricsH = handleOf(Host.invoke("metrics.create", obj()));
    for (JsonNode entry : contexts) {
      Host.invoke("metrics.on_lifecycle", obj(
          "handle", metricsH,
          "request", obj(
              "phase", idx(entry, "metrics_phase"),
              "context", idx(entry, "context"))));
    }
    c.otelMetricsSnapshot = Host.invoke("metrics.snapshot", obj("handle", metricsH));
    Host.invoke("handle.close", obj("handle", metricsH));

    String directH = handleOf(Host.invoke("metrics.create", obj()));
    Host.invoke("metrics.record_call", obj("handle", directH, "entity_type", "model", "duration_ms", 125));
    Host.invoke("metrics.record_call", obj("handle", directH, "entity_type", "tool", "duration_ms", 21));
    Host.invoke("metrics.record_error", obj("handle", directH));
    c.otelDirectMetricsSnapshot = Host.invoke("metrics.snapshot", obj("handle", directH));
    Host.invoke("handle.close", obj("handle", directH));
    boolean closedRejected;
    try {
      Host.invoke("metrics.snapshot", obj("handle", directH));
      closedRejected = false;
    } catch (Host.InvokeError err) {
      closedRejected = true;
    }
    c.otelDirectMetricsClosedRejected = closedRejected;
  }

  /** The agent_trace_context reads after a successful run (errors here end the case, as `?` does in Rust). */
  private static void agentTraceResults(Ctx c) {
    JsonNode testCase = c.testCase;
    String th = java.util.Objects.requireNonNull(c.agentTraceHandle);
    String tp = str(at(testCase, "trace_context", "traceparent"));
    String[] parts = tp.split("-", -1);
    String traceId = parts.length > 1 ? parts[1] : "";
    List<JsonNode> spans = arrayOrEmpty(idx(Host.invoke("persistence.span.list", obj("handle", th, "trace_id", traceId)), "spans"));
    List<JsonNode> roots = new ArrayList<>();
    long modelSpans = 0;
    for (JsonNode s : spans) {
      String entityType = textOrNull(idx(s, "entity_type"));
      if ("agent_run".equals(entityType)) {
        roots.add(s);
      }
      if ("model".equals(entityType)) {
        modelSpans++;
      }
    }
    ObjectNode tr = obj(
        "trace_id", traceId,
        "root_parent_span_id", roots.isEmpty() ? null : idx(roots.get(0), "parent_span_id"),
        "root_span_count", roots.size(),
        "model_span_count", modelSpans);
    JsonNode options = testCase.get("agent_options");
    String sid = options == null ? null : textOrNull(options.get("session_id"));
    if (sid != null) {
      List<JsonNode> msgs = arrayOrEmpty(idx(Host.invoke("persistence.session.get_messages",
          obj("handle", th, "session_id", sid)), "messages"));
      ArrayNode roles = Host.F.arrayNode();
      for (JsonNode m : msgs) {
        roles.add(idx(m, "role").deepCopy());
      }
      tr.set("session_message_roles", roles);
      tr.set("session_user_content", firstContentOfRole(msgs, "user"));
      tr.set("session_assistant_content", firstContentOfRole(msgs, "assistant"));
    }
    c.traceContextResults = tr;
    if (c.storageConnectorTest) {
      Host.invoke("persistence.snapshot.save", obj(
          "handle", th, "snapshot_id", "connector-cas", "payload", obj("value", 1), "updated_at", 1));
      JsonNode approval = Host.invoke("persistence.snapshot.claim_resume", obj(
          "handle", th, "snapshot_id", "connector-cas", "expected_revision", 1, "claim_token", "connector-owner"));
      JsonNode first = Host.invoke("persistence.snapshot.save_claimed", obj(
          "handle", th, "snapshot_id", "connector-cas", "expected_revision", 1,
          "claim_token", "connector-owner", "payload", obj("value", 2), "updated_at", 2));
      JsonNode stale = Host.invoke("persistence.snapshot.save_claimed", obj(
          "handle", th, "snapshot_id", "connector-cas", "expected_revision", 1,
          "claim_token", "stale-owner", "payload", obj("value", 3), "updated_at", 3));
      JsonNode duplicate = Host.invoke("persistence.snapshot.claim_resume", obj(
          "handle", th, "snapshot_id", "connector-cas", "expected_revision", 2, "claim_token", "approval-duplicate"));
      JsonNode finished = Host.invoke("persistence.snapshot.finish_resume", obj(
          "handle", th, "snapshot_id", "connector-cas", "claim_token", "connector-owner", "status", "completed"));
      JsonNode traceRows = Host.invoke("persistence.trace.list", obj("handle", th, "limit", 100));
      JsonNode spanRows = Host.invoke("persistence.span.list", obj("handle", th, "trace_id", traceId));
      String sessionId = str(at(testCase, "agent_options", "session_id"));
      JsonNode messages = Host.invoke("persistence.session.get_messages", obj("handle", th, "session_id", sessionId));
      ObjectNode results = obj(
          "trace_count", arrayLen(idx(traceRows, "traces")),
          "span_count", arrayLen(idx(spanRows, "spans")),
          "session_message_count", arrayLen(idx(messages, "messages")),
          "snapshot_first_claim_saved", idx(first, "saved"),
          "snapshot_stale_claim_rejected", !boolOr(idx(stale, "saved"), true),
          "approval_resume_claimed", idx(approval, "claimed"),
          "approval_resume_duplicate_rejected", !boolOr(idx(duplicate, "claimed"), true),
          "approval_resume_finished", idx(finished, "finished"));
      c.storageConnectorResults = results;
      boolean checkpointPresent = false;
      boolean checkpointDigestRejected = false;
      if (c.agentTraceConnector != null) {
        String runId = str(at(testCase, "agent_options", "checkpoint_run_id"));
        JsonNode checkpointRecord = c.agentTraceConnector.get("runner_checkpoints", runId);
        checkpointPresent = checkpointRecord != null;
        if (checkpointRecord != null) {
          JsonNode row = checkpointRecord.deepCopy();
          ((ObjectNode) row).put("state_sha256", "0".repeat(64));
          c.agentTraceConnector.put("runner_checkpoints", runId, row);
          try {
            Host.invoke("runner.checkpoint.get", obj("handle", th, "run_id", runId));
            checkpointDigestRejected = false;
          } catch (Host.InvokeError err) {
            checkpointDigestRejected = true;
          }
        } else {
          checkpointDigestRejected = false;
        }
      }
      try {
        Host.invoke("handle.close", obj("handle", th));
      } catch (Host.InvokeError ignored) {
        // `let _ =` in Rust: the close result is not read
      }
      boolean postCloseRejected;
      try {
        Host.invoke("persistence.trace.list", obj("handle", th, "limit", 10));
        postCloseRejected = false;
      } catch (Host.InvokeError err) {
        postCloseRejected = true;
      }
      results.put("checkpoint_present", checkpointPresent);
      results.put("checkpoint_digest_rejected", checkpointDigestRejected);
      results.put("post_close_rejected", postCloseRejected);
    }
  }

  private static JsonNode firstContentOfRole(List<JsonNode> msgs, String role) {
    for (JsonNode m : msgs) {
      if (role.equals(textOrNull(idx(m, "role")))) {
        return idx(m, "content").deepCopy();
      }
    }
    return Host.F.nullNode();
  }

  // ---- the AgentCallbackState and call_agent seams (Probes owns both) ----

  private static Probes.AgentCallbackState newState(String kind, ObjectNode toolFlags) {
    return new Probes.AgentCallbackState(kind, toolFlags);
  }

  /** call_agent; an SDK error that escapes Probes still reaches the caller as the InvokeError Rust's Result carries. */
  private static JsonNode callAgent(JsonNode request, boolean stream, boolean hasPolicy, boolean hasLifecycle,
      boolean hasHostModel, Probes.AgentCallbackState state) {
    try {
      return Probes.callAgent(request, stream, hasPolicy, hasLifecycle, hasHostModel, state);
    } catch (IshException error) {
      throw Host.InvokeError.from(error);
    }
  }

  private static void setNestedModel(Probes.AgentCallbackState state, JsonNode model) {
    synchronized (state) {
      state.nestedModel = model;
    }
  }

  private static void setHostSubagentResults(Probes.AgentCallbackState state, ObjectNode initial) {
    synchronized (state) {
      state.hostSubagentResults = initial;
    }
  }

  private static List<JsonNode> streamSummaryOf(Probes.AgentCallbackState state) {
    synchronized (state.streamSummary) {
      return new ArrayList<>(state.streamSummary);
    }
  }

  private static void clearStreamSummary(Probes.AgentCallbackState state) {
    synchronized (state.streamSummary) {
      state.streamSummary.clear();
    }
  }

  private static String takeStreamedContent(Probes.AgentCallbackState state) {
    synchronized (state) {
      String value = state.streamedContent;
      state.streamedContent = null;
      return value;
    }
  }

  private static JsonNode takeStreamMetrics(Probes.AgentCallbackState state) {
    synchronized (state) {
      JsonNode value = state.streamMetrics;
      state.streamMetrics = null;
      return value;
    }
  }

  // ---- JSON helpers (serde_json semantics) ----

  /** `value[key]`: the member, or null for a missing member or a non-object. */
  static JsonNode idx(JsonNode value, String key) {
    if (value != null && value.isObject()) {
      JsonNode member = value.get(key);
      if (member != null) {
        return member;
      }
    }
    return Host.F.nullNode();
  }

  /** `value[i]`: the element, or null. */
  static JsonNode idx(JsonNode value, int i) {
    if (value != null && value.isArray() && i < value.size()) {
      return value.get(i);
    }
    return Host.F.nullNode();
  }

  /** `value["a"]["b"]...`. */
  static JsonNode at(JsonNode value, String... keys) {
    JsonNode cur = value;
    for (String key : keys) {
      cur = idx(cur, key);
    }
    return cur;
  }

  /** `as_str().unwrap_or_default()`. */
  static String str(JsonNode value) {
    return value != null && value.isTextual() ? value.textValue() : "";
  }

  /** `as_str()`. */
  static String textOrNull(JsonNode value) {
    return value != null && value.isTextual() ? value.textValue() : null;
  }

  /** `.and_then(Value::as_str).unwrap_or(fallback)` over `get`. */
  static String strOr(JsonNode value, String fallback) {
    return value != null && value.isTextual() ? value.textValue() : fallback;
  }

  static Boolean asBool(JsonNode value) {
    return value != null && value.isBoolean() ? value.booleanValue() : null;
  }

  static boolean boolOr(JsonNode value, boolean fallback) {
    Boolean b = asBool(value);
    return b == null ? fallback : b;
  }

  /** `as_u64()`. */
  static Long asU64(JsonNode value) {
    if (value != null && value.isIntegralNumber() && value.canConvertToLong() && value.longValue() >= 0) {
      return value.longValue();
    }
    return null;
  }

  static long u64Or(JsonNode value, long fallback) {
    Long v = asU64(value);
    return v == null ? fallback : v;
  }

  /** `.get(key).filter(|v| !v.is_null())`. */
  static JsonNode present(JsonNode value) {
    return value == null || value.isNull() || value.isMissingNode() ? null : value;
  }

  /** `.as_array().cloned().unwrap_or_default()`. */
  static List<JsonNode> arrayOrEmpty(JsonNode value) {
    List<JsonNode> out = new ArrayList<>();
    if (value != null && value.isArray()) {
      for (JsonNode item : value) {
        out.add(item.deepCopy());
      }
    }
    return out;
  }

  static int arrayLen(JsonNode value) {
    return value != null && value.isArray() ? value.size() : 0;
  }

  /** The `"handle"` string of a create answer. */
  static String handleOf(JsonNode response) {
    return str(idx(response, "handle"));
  }

  static ObjectNode mapNode(Map<String, JsonNode> map) {
    ObjectNode out = Host.F.objectNode();
    map.forEach(out::set);
    return out;
  }

  /** serde_json equality: numbers compare by value whatever their Jackson width. */
  static boolean jsonEquals(JsonNode a, JsonNode b) {
    return a.equals((x, y) -> {
      if (x.isNumber() && y.isNumber()) {
        return x.decimalValue().compareTo(y.decimalValue());
      }
      return x.equals(y) ? 0 : 1;
    }, b);
  }

  /** A JSON value from a Java value, as json! does. */
  static JsonNode node(Object value) {
    if (value == null) {
      return Host.F.nullNode();
    }
    if (value instanceof JsonNode n) {
      return n.isMissingNode() ? Host.F.nullNode() : n;
    }
    if (value instanceof String s) {
      return Host.F.textNode(s);
    }
    if (value instanceof Boolean b) {
      return Host.F.booleanNode(b);
    }
    if (value instanceof Integer i) {
      return Host.F.numberNode(i);
    }
    if (value instanceof Long l) {
      return Host.F.numberNode(l);
    }
    if (value instanceof Double d) {
      return Host.F.numberNode(d);
    }
    if (value instanceof List<?> list) {
      ArrayNode out = Host.F.arrayNode();
      for (Object item : list) {
        out.add(node(item));
      }
      return out;
    }
    throw new IllegalArgumentException("no JSON form for " + value.getClass());
  }

  /** json!({k: v, ...}) from alternating keys and values. */
  static ObjectNode obj(Object... kv) {
    ObjectNode out = Host.F.objectNode();
    for (int i = 0; i < kv.length; i += 2) {
      out.set((String) kv[i], node(kv[i + 1]));
    }
    return out;
  }

  /** json!([...]). */
  static ArrayNode arr(Object... items) {
    ArrayNode out = Host.F.arrayNode();
    for (Object item : items) {
      out.add(node(item));
    }
    return out;
  }

  static ArrayNode arrOf(List<JsonNode> items) {
    ArrayNode out = Host.F.arrayNode();
    out.addAll(items);
    return out;
  }
}
