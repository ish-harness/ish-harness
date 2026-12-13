// RestoredCases.java is TEST-HARNESS GLUE: the restored-surface conformance cases (u-surface B1) run through the generated
// facades. It decides nothing.
package io.github.ishharness.conformance;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import io.github.ishharness.*;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Comparator;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.function.Function;

final class RestoredCases {
  static final Set<String> KINDS = Set.of("persistence_write_diagnostics", "snapshot_payload_validation", "persistence_db_path",
      "tool_openai_tool", "mailbox_stats_fields", "approval_resume_session_settle", "skills_bind_tool", "data_policy_engine",
      "policy_rule_json");

  private RestoredCases() {}

  private static <T> T req(Class<T> type, String json) {
    try {
      return J.JSON.readValue(json, type);
    } catch (Exception error) {
      throw new IllegalArgumentException("bad request literal " + json, error);
    }
  }

  private static String code(Runnable action) {
    try {
      action.run();
      return null;
    } catch (IshException error) {
      return error.code();
    }
  }

  private static HostHandler engine(List<JsonNode> seen, Function<Map<String, Object>, Object> answer) {
    return args -> {
      seen.add(J.node(args));
      return answer.apply(args);
    };
  }

  private static ArrayNode column(JsonNode rows, String field) {
    ArrayNode out = J.JSON.createArrayNode();
    rows.forEach(row -> out.add(row.get(field)));
    return out;
  }

  static JsonNode run(IshClient client, String kind) throws Exception {
    IshClient ops = client;
    return switch (kind) {
      case "persistence_write_diagnostics" -> writeDiagnostics(ops);
      case "snapshot_payload_validation" -> snapshotPayload(ops);
      case "persistence_db_path" -> dbPath(ops);
      case "tool_openai_tool" -> openAiTool(ops);
      case "mailbox_stats_fields" -> mailbox(ops);
      case "approval_resume_session_settle" -> settle(ops);
      case "skills_bind_tool" -> bindTool(ops);
      case "data_policy_engine" -> policyEngine(ops);
      case "policy_rule_json" -> ruleJson(ops);
      default -> throw new IllegalArgumentException("not a restored-surface case kind: " + kind);
    };
  }

  private static JsonNode writeDiagnostics(IshClient ops) {
    try (var store = new io.github.ishharness.PersistenceStore(ops)) {
      String failed = code(() -> store.logSpan(req(PersistenceSpanLogRequest.class,
          "{\"handle\":\"\",\"span_id\":\"s1\",\"trace_id\":\"t1\",\"name\":\"n\",\"output\":{\"a\":1},\"output_text\":\"x\"}")));
      JsonNode rows = J.node(store.diagnostics()).path("diagnostics");
      store.startTrace(J.req(PersistenceTraceStartRequest.class, "trace_id", "t1"));
      ObjectNode out = J.JSON.createObjectNode();
      out.put("failed_write_code", failed);
      out.set("diagnostic_operations", column(rows, "operation"));
      out.set("diagnostic_error_types", column(rows, "error_type"));
      out.set("diagnostic_messages", column(rows, "message"));
      out.put("diagnostics_after_successful_write", J.node(store.diagnostics()).path("diagnostics").size());
      return out;
    }
  }

  private static JsonNode snapshotPayload(IshClient ops) {
    try (var store = new io.github.ishharness.PersistenceStore(ops)) {
      List<String> codes = new ArrayList<>();
      for (Object payload : new Object[] {"text", List.of(1)}) {
        codes.add(code(() -> store.saveSnapshot(J.req(PersistenceSnapshotSaveRequest.class, "snapshot_id", "bad", "payload", payload))));
      }
      store.saveSnapshot(J.req(PersistenceSnapshotSaveRequest.class, "snapshot_id", "good", "payload", Map.of("status", "running")));
      ObjectNode out = J.JSON.createObjectNode();
      out.put("string_payload_code", codes.get(0));
      out.put("array_payload_code", codes.get(1));
      out.set("object_payload", J.node(store.getSnapshot(J.req(PersistenceSnapshotGetRequest.class, "snapshot_id", "good"))).get("payload"));
      return out;
    }
  }

  private static JsonNode dbPath(IshClient ops) throws Exception {
    Path directory = Files.createTempDirectory("ish-db-path-");
    try {
      String path = directory.resolve("store.db").toString();
      try (var onDisk = new io.github.ishharness.PersistenceStore(ops, J.req(PersistenceCreateRequest.class, "path", path));
           var inMemory = new io.github.ishharness.PersistenceStore(ops)) {
        ObjectNode out = J.JSON.createObjectNode();
        out.put("file_db_path_matches", path.equals(onDisk.dbPath()));
        out.put("memory_db_path", inMemory.dbPath());
        return out;
      }
    } finally {
      try (var walk = Files.walk(directory)) {
        walk.sorted(Comparator.reverseOrder()).forEach(p -> p.toFile().delete());
      }
    }
  }

  private static JsonNode openAiTool(IshClient ops) {
    var definitions = new io.github.ishharness.ToolDefinitions(ops);
    ObjectNode out = J.JSON.createObjectNode();
    out.set("tool", J.node(definitions.toOpenaiTool(req(ToolOpenaiToolRequest.class,
        "{\"name\":\"lookup\",\"description\":\"Find a record\",\"parameters_schema\":{\"type\":\"object\",\"properties\":{\"query\":{\"type\":\"string\",\"description\":\"What to find\"}},\"required\":[\"query\"]}}"))));
    out.set("name_only_tool", J.node(definitions.toOpenaiTool(J.req(ToolOpenaiToolRequest.class, "name", "ping"))));
    out.put("empty_name_code", code(() -> definitions.toOpenaiTool(J.req(ToolOpenaiToolRequest.class, "name", ""))));
    return out;
  }

  private static JsonNode mailbox(IshClient ops) {
    try (var mailbox = new io.github.ishharness.BoundedMailbox(ops, req(EventsMailboxCreateRequest.class, "{\"max_queue_messages\":2,\"overflow_policy\":\"DropOldest\"}"))) {
      ObjectNode out = J.JSON.createObjectNode();
      out.put("empty_len", mailbox.len());
      out.put("empty_is_empty", mailbox.isEmpty());
      out.put("empty_current_bytes", mailbox.currentBytes());
      for (int i = 0; i < 3; i++) mailbox.send(J.req(EventsMailboxSendRequest.class, "topic", "t", "payload", Map.of("n", i)));
      out.put("len", mailbox.len());
      out.put("is_empty", mailbox.isEmpty());
      out.put("current_bytes", mailbox.currentBytes());
      out.set("quota", J.node(mailbox.quota()));
      out.set("overflow_policy", J.node(mailbox.overflowPolicy()));
      return out;
    }
  }

  private static JsonNode settle(IshClient ops) {
    try (var store = new io.github.ishharness.PersistenceStore(ops)) {
      store.saveSnapshot(J.req(PersistenceSnapshotSaveRequest.class, "snapshot_id", "snap_settle", "payload", Map.of(
          "snapshot_id", "snap_settle", "trace_id", "tr_settle", "status", "pending_approval", "step_index", 0,
          "history_json", "[]", "pending_actions_json", "[{\"id\":\"call_1\",\"name\":\"write\",\"arguments\":{}}]")));
      var session = new io.github.ishharness.ApprovalResumeSession(ops, J.req(ApprovalResumeSessionBeginRequest.class, "snapshot_id", "snap_settle"), store);
      JsonNode inspected = J.node(session.inspect(J.req(ApprovalResumeSessionInspectRequest.class, "verify_environment", false)));
      List<Object> history = session.history(req(ApprovalResumeHistoryRequest.class,
          "{\"history\":[{\"role\":\"user\",\"content\":\"go\"}],\"actions\":[{\"id\":\"call_1\",\"name\":\"write\",\"arguments\":{}}],\"action_results\":[{\"id\":\"call_1\",\"content\":\"done\"}]}"));
      JsonNode settled = J.node(session.settle(J.req(ApprovalResumeSessionSettleRequest.class, "outcome", "completed", "history", history)));
      boolean secondRefused;
      try {
        session.settle(J.req(ApprovalResumeSessionSettleRequest.class, "outcome", "completed"));
        secondRefused = false;
      } catch (IshException error) {
        secondRefused = String.valueOf(error.getMessage()).contains("already finished");
      }
      boolean finished = Boolean.TRUE.equals(session.state().finished());
      session.close();
      ObjectNode out = J.JSON.createObjectNode();
      out.set("inspect_blocked", inspected.get("blocked"));
      out.set("inspect_revision", inspected.get("revision"));
      out.set("inspect_snapshot_status", inspected.path("snapshot").get("status"));
      out.set("history", J.node(history));
      out.set("settled", settled.get("settled"));
      out.set("settle_status", settled.get("status"));
      out.put("second_settle_refused", secondRefused);
      out.set("claim_status", J.node(store.getResumeClaim(J.req(PersistenceSnapshotGetResumeClaimRequest.class, "snapshot_id", "snap_settle"))).get("status"));
      out.put("finished", finished);
      return out;
    }
  }

  private static JsonNode bindTool(IshClient ops) {
    try (var catalog = new io.github.ishharness.SkillCatalog(ops)) {
      catalog.register(J.req(SkillsRegisterRequest.class, "name", "demo", "description", "Demo", "content", "Body"));
      JsonNode bound = J.node(catalog.bindTool(J.req(SkillsBindToolRequest.class, "tool", Map.of("name", "lookup", "description", "Find"), "skill_name", "demo")));
      ObjectNode out = J.JSON.createObjectNode();
      out.set("tool_name", bound.get("name"));
      out.set("tool_description", bound.get("description"));
      out.set("requires_skill", bound.get("requires_skill"));
      out.put("catalog_handle_matches", catalog.handle().equals(bound.path("skill_catalog_handle").asText()));
      out.put("empty_skill_name_code", code(() -> catalog.bindTool(J.req(SkillsBindToolRequest.class, "tool", Map.of("name", "lookup"), "skill_name", ""))));
      return out;
    }
  }

  private static JsonNode policyEngine(IshClient ops) {
    try (var policy = new io.github.ishharness.DataPlanePolicy(ops, req(DataPolicyCreateRequest.class,
             "{\"rules\":[{\"agent_pattern\":\"worker\",\"source_tool_pattern\":\"fetch\",\"target_tool_pattern\":\"summarize\",\"mode\":\"deny\"}],\"default_mode\":\"allow\",\"mask_secrets\":true}"));
         var masker = new io.github.ishharness.SecretMasker(ops, J.req(SecurityMaskerCreateRequest.class))) {
      List<JsonNode> seenCheck = new ArrayList<>(), seenSanitize = new ArrayList<>(), seenUnmask = new ArrayList<>(), ignored = new ArrayList<>();
      var check = J.req(DataPolicyEngineCheckRequest.class, "agent_name", "worker", "source_tool", "fetch", "target_tool", "summarize", "payload", "hello");
      var without = policy.checkWithEngine(check, null);
      var withEngine = policy.checkWithEngine(check, engine(seenCheck, args -> Map.of("allowed", true)));
      String plain = policy.sanitizeWithEngine(J.req(DataPolicyEngineSanitizeRequest.class, "payload", "api_key=sk-abcdef1234567890abcdef"), null);
      String engined = policy.sanitizeWithEngine(J.req(DataPolicyEngineSanitizeRequest.class, "payload", "hello", "agent_name", "worker", "source_tool", "db"),
          engine(seenSanitize, args -> Map.of("allowed", true, "sanitized_payload", "engine:" + args.get("payload"))));
      String denialCode = null, denialMessage = null;
      try {
        policy.sanitizeWithEngine(J.req(DataPolicyEngineSanitizeRequest.class, "payload", "hello"),
            engine(ignored, args -> Map.of("allowed", false, "reason", "blocked by engine")));
      } catch (IshException error) {
        denialCode = error.code();
        denialMessage = error.getMessage();
      }
      String reference = masker.register(J.req(SecurityMaskerRegisterRequest.class, "secret", "hunter2-secret"));
      Object unmasked = policy.unmaskWithEngine(J.req(DataPolicyEngineUnmaskRequest.class, "masker_handle", masker.handle(),
          "value", Map.of("a", reference, "b", List.of(reference))), null);
      Object unmaskedEngine = policy.unmaskWithEngine(J.req(DataPolicyEngineUnmaskRequest.class, "masker_handle", masker.handle(), "value", Map.of("a", reference)),
          engine(seenUnmask, args -> Map.of("allowed", true, "sanitized_payload", "[engine]")));
      ObjectNode out = J.JSON.createObjectNode();
      out.set("check_without_engine", J.node(without.allowed()));
      out.set("check_with_engine", J.node(withEngine.allowed()));
      out.set("engine_check_request", seenCheck.isEmpty() ? null : seenCheck.get(0));
      out.put("sanitized_without_engine", plain);
      out.put("sanitized_with_engine", engined);
      out.set("engine_sanitize_request", seenSanitize.isEmpty() ? null : seenSanitize.get(0));
      out.put("engine_denial_code", denialCode);
      out.put("engine_denial_message", denialMessage);
      out.set("unmasked_without_engine", J.node(unmasked));
      out.set("unmasked_with_engine", J.node(unmaskedEngine));
      ArrayNode payloads = J.JSON.createArrayNode();
      seenUnmask.forEach(args -> payloads.add(args.get("payload")));
      out.set("unmask_engine_payloads", payloads);
      return out;
    }
  }

  private static JsonNode ruleJson(IshClient ops) throws Exception {
    try (var permissions = new io.github.ishharness.PermissionsManager(ops, req(PermissionsCreateRequest.class,
             "{\"default_mode\":\"deny\",\"rules\":[{\"paths\":[\"/vault/**\"],\"operations\":[\"read\"],\"mode\":\"allow\"}]}"));
         var policy = new io.github.ishharness.DataPlanePolicy(ops, req(DataPolicyCreateRequest.class,
             "{\"rules\":[{\"agent_pattern\":\"worker\",\"source_tool_pattern\":\"fetch\",\"target_tool_pattern\":\"summarize\",\"mode\":\"deny\"},{\"agent_pattern\":\"*\",\"source_tool_pattern\":\"db\",\"mode\":\"allow\"}],\"default_mode\":\"allow\",\"mask_secrets\":true,\"custom_patterns\":[[\"SECRET-[0-9]+\",\"[secret]\"]]}"))) {
      String described = J.JSON.writeValueAsString(permissions.describe());
      String policyDescribed = J.JSON.writeValueAsString(policy.describe());
      try (var again = new io.github.ishharness.PermissionsManager(ops, req(PermissionsCreateRequest.class, described));
           var policyAgain = new io.github.ishharness.DataPlanePolicy(ops, req(DataPolicyCreateRequest.class, policyDescribed))) {
        ObjectNode out = J.JSON.createObjectNode();
        out.set("permissions", J.node(permissions.describe()));
        out.put("permissions_round_trip", J.JSON.writeValueAsString(again.describe()).equals(described));
        out.set("data_policy", J.node(policy.describe()));
        out.put("data_policy_round_trip", J.JSON.writeValueAsString(policyAgain.describe()).equals(policyDescribed));
        return out;
      }
    }
  }
}
