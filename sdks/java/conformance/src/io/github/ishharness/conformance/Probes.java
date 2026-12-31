package io.github.ishharness.conformance;

import io.github.ishharness.*;
import io.github.ishharness.errors.*;
import io.github.ishharness.types.*;

import static io.github.ishharness.conformance.Host.F;
import static io.github.ishharness.conformance.Host.MAPPER;
import static io.github.ishharness.conformance.Host.invoke;
import static io.github.ishharness.conformance.Host.toolHandler;

import com.fasterxml.jackson.databind.DeserializationFeature;
import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectReader;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import io.github.ishharness.conformance.Host.InvokeError;
import java.io.IOException;
import java.io.UncheckedIOException;
import java.math.BigDecimal;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.StandardOpenOption;
import java.time.Instant;
import java.util.*;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.atomic.AtomicReference;
import java.util.function.Function;
import java.util.function.Supplier;

/** The probes of the Java conformance runner: a port of sdks/conformance/rust/src/main.rs before fn run_case (probe
 * state, the facade/restored/observability case families, the agent callbacks and the operation sequence). */
public final class Probes {
  private Probes() {}

  // ---- JSON helpers (serde_json idioms) -------------------------------------------------------------------------

  private static final ObjectReader STRICT = MAPPER.reader().with(DeserializationFeature.FAIL_ON_TRAILING_TOKENS);

  /** A JSON value of a plain Java value (json! of a Rust value). */
  static JsonNode v(Object value) {
    if (value == null) {
      return F.nullNode();
    }
    if (value instanceof JsonNode node) {
      return node.isMissingNode() ? F.nullNode() : node;
    }
    if (value instanceof String text) {
      return F.textNode(text);
    }
    if (value instanceof Boolean flag) {
      return F.booleanNode(flag);
    }
    if (value instanceof Integer number) {
      return F.numberNode(number);
    }
    if (value instanceof Long number) {
      return F.numberNode(number);
    }
    if (value instanceof Double number) {
      return F.numberNode(number);
    }
    if (value instanceof Float number) {
      return F.numberNode(number.doubleValue());
    }
    if (value instanceof Optional<?> optional) {
      return v(optional.orElse(null));
    }
    if (value instanceof Map<?, ?> map) {
      ObjectNode out = F.objectNode();
      map.forEach((key, item) -> out.set(String.valueOf(key), v(item)));
      return out;
    }
    if (value instanceof Iterable<?> items) {
      ArrayNode out = F.arrayNode();
      items.forEach(item -> out.add(v(item)));
      return out;
    }
    if (value instanceof Object[] items) {
      return v(Arrays.asList(items));
    }
    return Host.toJson(value);
  }

  /** An object from alternating keys and values. */
  static ObjectNode obj(Object... pairs) {
    ObjectNode out = F.objectNode();
    for (int index = 0; index + 1 < pairs.length; index += 2) {
      out.set((String) pairs[index], v(pairs[index + 1]));
    }
    return out;
  }

  /** An array of the values given. */
  static ArrayNode arr(Object... items) {
    ArrayNode out = F.arrayNode();
    for (Object item : items) {
      out.add(v(item));
    }
    return out;
  }

  /** `value[a][b]...` with serde's Null for a missing member (strings index objects, integers index arrays). */
  static JsonNode g(JsonNode value, Object... path) {
    JsonNode found = value == null ? F.nullNode() : value;
    for (Object part : path) {
      JsonNode next = null;
      if (part instanceof Integer index && found.isArray()) {
        next = found.get(index);
      } else if (part instanceof String key && found.isObject()) {
        next = found.get(key);
      }
      found = next == null || next.isMissingNode() ? F.nullNode() : next;
    }
    return found;
  }

  /** `value.as_str().unwrap_or_default()`. */
  static String s(JsonNode value) {
    return value != null && value.isTextual() ? value.asText() : "";
  }

  /** `value.as_array().map_or(0, Vec::len)`. */
  static int len(JsonNode value) {
    return value != null && value.isArray() ? value.size() : 0;
  }

  /** `value.as_array().cloned().unwrap_or_default()`. */
  static List<JsonNode> items(JsonNode value) {
    List<JsonNode> out = new ArrayList<>();
    if (value != null && value.isArray()) {
      value.forEach(out::add);
    }
    return out;
  }

  /** `rows.iter().map(|r| r[field].clone()).collect()`. */
  static ArrayNode pluck(JsonNode rows, String field) {
    ArrayNode out = F.arrayNode();
    for (JsonNode row : items(rows)) {
      out.add(g(row, field));
    }
    return out;
  }

  /** serde_json Value equality (numbers by value). */
  static boolean same(JsonNode left, JsonNode right) {
    return v(left).equals((a, b) -> {
      if (a.isNumber() && b.isNumber()) {
        if (a.isIntegralNumber() != b.isIntegralNumber()) {
          return 1;
        }
        return new BigDecimal(a.asText()).compareTo(new BigDecimal(b.asText()));
      }
      return a.equals(b) ? 0 : 1;
    }, v(right));
  }

  /** A JSON literal. */
  static JsonNode parse(String text) {
    try {
      return MAPPER.readTree(text);
    } catch (IOException error) {
      throw new IllegalArgumentException(error);
    }
  }

  /** An SDK call whose SDK error becomes an InvokeError (Rust's `?` on an `Error`). */
  static <T> T sdk(Supplier<T> call) {
    try {
      return call.get();
    } catch (IshError error) {
      throw InvokeError.from(error);
    }
  }

  /** The error of a call, or null when it succeeds (`result.err()`). */
  static InvokeError failure(Supplier<JsonNode> call) {
    try {
      call.get();
      return null;
    } catch (InvokeError error) {
      return error;
    } catch (IshError error) {
      return InvokeError.from(error);
    }
  }

  /** The code of a failed call (`result.err().and_then(|e| e.code)`). */
  static String codeOf(Supplier<JsonNode> call) {
    InvokeError error = failure(call);
    return error == null ? null : error.code;
  }

  /** A host error without a code (`Error::new(None, message)`). */
  static IshError hostError(String message) {
    return new IshError(message, java.util.Optional.empty(), java.util.Map.of(), null);
  }

  // ---- workflow probes ------------------------------------------------------------------------------------------

  public static final class WorkflowGraphProbeState {
    public final Map<String, Long> calls = new ConcurrentHashMap<>();
  }

  public static final class WorkflowCallbackStepProbeState {
    public long calls;
  }

  /** Host step of the workflow_callback_step_lifecycle case: the first call fails, the second answers. */
  public static ToolHandler workflowCallbackStepProbe(WorkflowCallbackStepProbeState state) {
    return toolHandler((name, input) -> {
      if (!name.equals("callback_lifecycle")) {
        throw hostError("unexpected workflow callback name");
      }
      long calls;
      synchronized (state) {
        calls = ++state.calls;
      }
      if (calls == 1) {
        throw hostError("retry once");
      }
      return obj("answer", 42);
    });
  }

  /** Host steps of the graph workflow cases; every call is counted by step name. */
  public static ToolHandler workflowGraphProbeStep(WorkflowGraphProbeState state) {
    return toolHandler((name, input) -> {
      state.calls.merge(name, 1L, Long::sum);
      switch (name) {
        case "map_item":
          return g(input, "item");
        case "branch_a":
          return obj("ordered", arr("a"), "sum", 1);
        case "branch_b":
          return obj("ordered", arr("b"), "sum", 2);
        case "draft": {
          JsonNode score = g(input, "score");
          return obj("score", (score.isNumber() ? score.asDouble() : 0.0) + 0.4);
        }
        default:
          return obj();
      }
    });
  }

  /** One DurableWorkflow.run_graph of `request` (its handle member names the store) with the probe's host steps. */
  public static JsonNode graphRun(JsonNode request, WorkflowGraphProbeState probe) {
    String handle = handleText(request);
    sdk(() -> Host.typed(WorkflowGraphRunRequest.class, request));
    try {
      return Host.runGraphSteps(handle, request, workflowGraphProbeStep(probe), null);
    } catch (IshError error) {
      throw new InvokeError(error.getMessage());
    }
  }

  /** Host step of the facade-method cases: counts its calls and answers `output`, or fails with "boom" when unset. */
  public static final class FacadeStepProbe {
    public long calls;
    public JsonNode output;

    public FacadeStepProbe() {}

    public FacadeStepProbe(JsonNode output) {
      this.output = output;
    }
  }

  public static ToolHandler facadeStepProbe(FacadeStepProbe probe) {
    JsonNode output = probe.output;
    return toolHandler((name, input) -> {
      synchronized (probe) {
        probe.calls += 1;
      }
      if (output == null) {
        throw hostError("boom");
      }
      return output.deepCopy();
    });
  }

  public static String handleText(JsonNode request) {
    return s(g(request, "handle"));
  }

  /** Run a host-callback entry point (graph or callback step) through DurableWorkflow with `facadeStepProbe`; the
   * response data or the error. */
  public static JsonNode facadeEntry(boolean graph, JsonNode request, FacadeStepProbe probe) {
    String handle = handleText(request);
    ToolHandler handler = facadeStepProbe(probe);
    if (graph) {
      sdk(() -> Host.typed(WorkflowGraphRunRequest.class, request));
      try {
        return Host.runGraphSteps(handle, request, handler, null);
      } catch (IshError error) {
        throw new InvokeError(error.getMessage());
      }
    }
    sdk(() -> Host.typed(WorkflowCallbackStepRunRequest.class, request));
    try {
      return Host.runHostStep(handle, request, handler, null);
    } catch (IshError error) {
      throw new InvokeError(error.getMessage());
    }
  }

  /** The facade-method conformance cases: PersistenceStore diagnostics, ApprovalResumeSession and DurableWorkflow. */
  public static JsonNode facadeMethodResults(String kind) {
    String store = s(g(invoke("persistence.create", obj()), "handle"));
    Function<ObjectNode, JsonNode> telemetry = extra -> {
      ObjectNode request = obj("handle", store);
      request.setAll(extra);
      return invoke("persistence.telemetry", request);
    };
    JsonNode result;
    switch (kind) {
      case "persistence_diagnostics": {
        telemetry.apply(obj("action", "configure", "diagnostic_capacity", 2));
        String[] operations = {"write", "flush", "close"};
        for (int index = 0; index < operations.length; index++) {
          String operation = operations[index];
          telemetry.apply(obj("action", "record_diagnostic", "operation", operation, "error_type", "IOError",
              "message", operation + " failed", "timestamp", (double) (index + 1)));
        }
        JsonNode diagnostics = g(telemetry.apply(obj("action", "diagnostics")), "diagnostics");
        telemetry.apply(obj("action", "clear_diagnostics"));
        int after = len(g(telemetry.apply(obj("action", "diagnostics")), "diagnostics"));
        for (double elapsed : new double[] {10.0, 20.0, 30.0, 40.0}) {
          telemetry.apply(obj("action", "record_latency", "elapsed_ms", elapsed));
        }
        JsonNode percentiles = telemetry.apply(obj("action", "latency_percentiles"));
        JsonNode samples = invoke("persistence.latency_samples", obj("handle", store));
        JsonNode walMode = invoke("persistence.info", obj("handle", store));
        result = obj(
            "diagnostic_operations", pluck(diagnostics, "operation"),
            "diagnostic_messages", pluck(diagnostics, "message"),
            "diagnostic_timestamps", pluck(diagnostics, "timestamp"),
            "diagnostics_after_clear", after,
            "latency_percentiles", percentiles,
            "latency_samples", g(samples, "samples"),
            "wal_mode", g(walMode, "wal_mode"));
        break;
      }
      case "approval_resume_session": {
        invoke("persistence.snapshot.save", obj("handle", store, "snapshot_id", "snap_session", "payload", obj(
            "snapshot_id", "snap_session", "trace_id", "tr_session", "status", "pending_approval", "step_index", 0,
            "history_json", "[]", "pending_actions_json", "[{\"id\":\"call_1\",\"name\":\"write\",\"arguments\":{}}]")));
        ObjectNode begin = obj("persistence_handle", store, "snapshot_id", "snap_session", "approved", true);
        String session = s(g(invoke("approval.resume.session.begin", begin.deepCopy()), "handle"));
        JsonNode first = invoke("approval.resume.session.state", obj("handle", session));
        boolean secondClaimRefused = failure(() -> invoke("approval.resume.session.begin", begin)) != null;
        JsonNode history = g(first, "plan", "history");
        List<JsonNode> saved = new ArrayList<>();
        for (int index = 0; index < 2; index++) {
          saved.add(g(invoke("approval.resume.session.save_progress", obj("handle", session, "history", history)), "revision"));
        }
        JsonNode now = invoke("approval.resume.session.state", obj("handle", session));
        JsonNode finished = g(invoke("approval.resume.session.finish", obj("handle", session, "status", "completed")), "finished");
        InvokeError secondFinish = failure(() -> invoke("approval.resume.session.finish", obj("handle", session)));
        boolean secondFinishRefused = secondFinish != null && secondFinish.message.contains("already finished");
        JsonNode claim = invoke("persistence.snapshot.get_resume_claim", obj("handle", store, "snapshot_id", "snap_session"));
        invoke("handle.close", obj("handle", session));
        InvokeError closed = failure(() -> invoke("approval.resume.session.state", obj("handle", session)));
        boolean closedSessionRefused = closed != null && closed.message.contains("Invalid approval session handle");
        JsonNode token = g(first, "claim_token");
        result = obj(
            "first_revision", g(first, "revision"),
            "claim_token_present", token.isTextual() && !token.asText().isEmpty(),
            "finished_initially", g(first, "finished"),
            "plan_status", g(first, "plan", "status"),
            "plan_action_ids", pluck(g(first, "plan", "actions"), "id"),
            "second_claim_refused", secondClaimRefused,
            "saved_revisions", saved,
            "state_revision", g(now, "revision"),
            "claim_token_stable", same(g(now, "claim_token"), token),
            "finished", finished,
            "second_finish_refused", secondFinishRefused,
            "claim_status", g(claim, "claim", "status"),
            "closed_session_refused", closedSessionRefused);
        break;
      }
      default: {
        String wf = "wf-methods";
        JsonNode stepKey = invoke("workflow.step_key", obj("step_name", "charge", "position", 0, "input", obj("amount", 7)));
        JsonNode retry = invoke("workflow.retry_policy",
            obj("retries", 2, "backoff_seconds", 0.5, "backoff_factor", 2.0, "failed_attempt", 1));
        JsonNode decision = invoke("workflow.step_decision",
            obj("status", "completed", "input", obj("a", 1), "stored_input", obj("a", 1), "stored_output", obj("ok", true)));
        JsonNode runStep = invoke("workflow.run_step", obj("handle", store, "workflow_id", wf, "operation", "crypto.sha256",
            "step_name", "hash", "input", obj("text", "hello")));
        ObjectNode charge = obj("handle", store, "workflow_id", wf, "step_name", "charge", "step_key", "charge-1",
            "input", obj("amount", 7));
        boolean hostStepFailed = failure(() -> facadeEntry(false, charge, new FacadeStepProbe())) != null;
        JsonNode reconcile = invoke("workflow.reconcile_claim", obj("handle", store, "workflow_id", wf, "step_name", "charge",
            "step_key", "charge-1", "resolution", "completed", "output", obj("receipt", "r-1"), "process_stopped", true,
            "safe_to_retry", false));
        JsonNode listed = invoke("persistence.workflow.steps", obj("handle", store, "workflow_id", wf));
        JsonNode claimStatus = F.nullNode();
        for (JsonNode claim : items(g(listed, "execution_claims"))) {
          if (same(g(claim, "step_key"), F.textNode("charge-1"))) {
            claimStatus = g(claim, "status");
            break;
          }
        }
        FacadeStepProbe replayProbe = new FacadeStepProbe(obj("x", 1));
        JsonNode replay = facadeEntry(false, charge, replayProbe);
        long replayCalls;
        synchronized (replayProbe) {
          replayCalls = replayProbe.calls;
        }
        JsonNode steps = invoke("persistence.workflow.steps", obj("handle", store, "workflow_id", wf));
        List<String> stepStatuses = new ArrayList<>();
        for (JsonNode step : items(g(steps, "steps"))) {
          stepStatuses.add(s(g(step, "step_name")) + ":" + s(g(step, "status")));
        }
        Collections.sort(stepStatuses);
        java.util.function.BiFunction<String, String, ObjectNode> graph = (node, workflowId) -> obj(
            "handle", store, "workflow_id", workflowId, "initial_state", obj(), "graph", obj(
                "entry", node,
                "nodes", arr(obj("id", node, "kind", "step", "handler", node, "requires_approval", true)),
                "edges", obj(node, arr("END")), "parallel_edges", obj(), "conditional_edges", obj(), "reducers", obj()));
        FacadeStepProbe deploy = new FacadeStepProbe(obj("deployed", true));
        JsonNode paused = facadeEntry(true, graph.apply("deploy", "wf-approve"), deploy);
        invoke("workflow.approve", obj("handle", store, "snapshot_id", g(paused, "snapshot_id")));
        JsonNode approved = facadeEntry(true, graph.apply("deploy", "wf-approve"), deploy);
        FacadeStepProbe publish = new FacadeStepProbe(obj("published", true));
        JsonNode pending = facadeEntry(true, graph.apply("publish", "wf-reject"), publish);
        invoke("workflow.reject", obj("handle", store, "snapshot_id", g(pending, "snapshot_id"), "feedback", "not now"));
        JsonNode rejected = facadeEntry(true, graph.apply("publish", "wf-reject"), publish);
        JsonNode gate = facadeEntry(true, graph.apply("gate", "wf-raise"), new FacadeStepProbe(obj()));
        long deployCalls;
        synchronized (deploy) {
          deployCalls = deploy.calls;
        }
        result = obj(
            "workflow_id", wf,
            "step_key", g(stepKey, "step_key"),
            "retry_policy", retry,
            "decision", g(decision, "decision"),
            "decision_output", g(decision, "output"),
            "run_step_status", g(runStep, "status"),
            "run_step_output", g(runStep, "output"),
            "host_step_failed", hostStepFailed,
            "reconcile_resolved", g(reconcile, "resolved"),
            "reconcile_resolution", g(reconcile, "resolution"),
            "claim_status", claimStatus,
            "replay_output", g(replay, "output"),
            "replay_callback_calls", replayCalls,
            "step_statuses", stepStatuses,
            "pending_status", g(paused, "status"),
            "pending_node", g(paused, "node_id"),
            "approved_status", g(approved, "status"),
            "approved_state", g(approved, "state"),
            "approved_callback_calls", deployCalls,
            "rejected_rerun_status", g(rejected, "status"),
            "raised_approval_required", same(g(gate, "status"), F.textNode("pending_approval")) && g(gate, "approval").isObject());
        break;
      }
    }
    invoke("handle.close", obj("handle", store));
    return result;
  }

  // ---- policy engine and side-effect probes ---------------------------------------------------------------------

  /** Host policy engine of the data_policy_engine case: records each request and answers with `answer`. */
  public static final class EngineProbe {
    public final List<JsonNode> seen = Collections.synchronizedList(new ArrayList<>());
    public final Function<JsonNode, JsonNode> answer;

    public EngineProbe(Function<JsonNode, JsonNode> answer) {
      this.answer = answer;
    }
  }

  /** Run a host-handler operation of the policy (check, sanitize, unmask) through DataPlanePolicy; `engine` (when
   * given) serves "policy_engine". */
  public static JsonNode invokeWithEngine(String policy, String op, JsonNode payload, EngineProbe engine) {
    ToolHandler handler = engine == null ? null : toolHandler((name, args) -> {
      JsonNode out = engine.answer.apply(args);
      engine.seen.add(args.deepCopy());
      return out;
    });
    return sdk(() -> {
      ObjectNode members = payload.deepCopy();
      JsonNode masker = members.remove("masker_handle");
      members.remove("handle");
      DataPolicy object = io.github.ishharness.Attach.dataPolicy(policy);
      java.util.function.Function<String, String> text = key -> members.path(key).asText("");
      java.util.function.BiFunction<ObjectNode, Cancellation, Object> function = handler == null ? null : (arguments, cancel) -> {
        try {
          return handler.invoke("engine", arguments, cancel, 0);
        } catch (RuntimeException error) {
          throw error;
        } catch (Exception error) {
          throw new RuntimeException(error);
        }
      };
      switch (op) {
        case "data_policy.engine.check": {
          DataPolicyEngineCheckRequest request = Host.typed(DataPolicyEngineCheckRequest.class, members);
          if (function != null) {
            request.withEngine(function);
          }
          return Host.toJson(object.check(text.apply("source_tool"), text.apply("target_tool"), request));
        }
        case "data_policy.engine.sanitize": {
          DataPolicyEngineSanitizeRequest request = Host.typed(DataPolicyEngineSanitizeRequest.class, members);
          if (function != null) {
            request.withEngine(function);
          }
          return obj("sanitized", object.sanitize(text.apply("payload"), request));
        }
        case "data_policy.engine.unmask": {
          DataPolicyEngineUnmaskRequest request = Host.typed(DataPolicyEngineUnmaskRequest.class, members);
          if (function != null) {
            request.withEngine(function);
          }
          SecretMasker kept = io.github.ishharness.Attach.secretMasker(masker == null ? "" : masker.asText());
          return obj("value", Host.toJson(object.unmask(kept, request)));
        }
        default:
          throw hostError("not a policy engine operation: " + op);
      }
    });
  }

  /** Host callback of the facade_surface_side_effect case: records each (name, input) and answers the tool with
   * `{"charged":"fresh"}` and the reserved status lookup with `lookup` (JSON null: a confirmed miss). */
  public static final class SideEffectProbe {
    public final List<Map.Entry<String, JsonNode>> calls = Collections.synchronizedList(new ArrayList<>());
    public final JsonNode lookup;

    public SideEffectProbe(JsonNode lookup) {
      this.lookup = lookup == null ? F.nullNode() : lookup;
    }
  }

  /** TransactionalSideEffect.execute with the probe; the response data or the coded error. */
  public static JsonNode sideEffectEntry(JsonNode request, SideEffectProbe probe) {
    JsonNode copy = request.deepCopy();
    JsonNode registered = copy.isObject() ? ((ObjectNode) copy).remove("registered_handlers") : null;
    boolean hasLookup = false;
    for (JsonNode name : items(registered)) {
      hasLookup |= name.isTextual() && name.asText().equals("__ish_status_lookup");
    }
    String effect = handleText(copy);
    ToolHandler tool = toolHandler((name, input) -> {
      probe.calls.add(Map.entry(name, input.deepCopy()));
      return obj("charged", "fresh");
    });
    ToolHandler statusLookup = !hasLookup ? null : toolHandler((name, input) -> {
      probe.calls.add(Map.entry(name, input.deepCopy()));
      return probe.lookup.deepCopy();
    });
    sdk(() -> Host.typed(TransactionalSideEffectRunRequest.class, copy));
    return sdk(() -> Host.sideEffectExecute(effect, copy, tool, statusLookup, null));
  }

  // ---- facade surface -------------------------------------------------------------------------------------------

  private static String handleOf(JsonNode value) {
    return s(g(value, "handle"));
  }

  private static JsonNode close(String handle) {
    return invoke("handle.close", obj("handle", handle));
  }

  private static List<String> toolNames(JsonNode tools) {
    List<String> names = new ArrayList<>();
    for (JsonNode tool : items(tools)) {
      JsonNode name = g(tool, "name");
      if (!name.isTextual()) {
        name = g(tool, "function", "name");
      }
      if (name.isTextual()) {
        names.add(name.asText());
      }
    }
    Collections.sort(names);
    return names;
  }

  /** The facade_surface_* cases: each generated facade method is one Rust operation (sdks/c/abi/facades.json). */
  public static JsonNode facadeSurfaceResults(String kind) {
    Path tmp = uniqueTempDir("ish-facade-surface");
    try (TempDirGuard tmpGuard = new TempDirGuard(tmp)) {
      return facadeSurface(kind, tmp);
    }
  }

  private static JsonNode facadeSurface(String kind, Path tmp) {
    switch (kind) {
      case "facade_surface_guardrail_cycle": {
        String guard = handleOf(invoke("guardrail.create", obj("denied_commands", arr("rm -rf"), "blocked_keywords", arr("forbidden"))));
        String detector = handleOf(invoke("cycle_detector.create", obj("max_repeated_calls", 2, "window_size", 4)));
        List<JsonNode> recorded = new ArrayList<>();
        for (int index = 0; index < 3; index++) {
          recorded.add(g(invoke("cycle_detector.record", obj("handle", detector, "tool_name", "search", "payload", obj("a", 1))), "cycle"));
        }
        JsonNode history = g(invoke("cycle_detector.history", obj("handle", detector)), "cycles");
        JsonNode first = g(invoke("guardrail.check", obj("handle", guard, "payload", "please run rm -rf /")), "violation");
        JsonNode both = g(invoke("guardrail.check_all", obj("handles", arr(guard), "stage", "tool_input", "command", "a forbidden word")), "violation");
        JsonNode clean = g(invoke("guardrail.check", obj("handle", guard, "payload", "hello")), "violation");
        close(guard);
        close(detector);
        return obj(
            "clean_violation", clean,
            "record_cycles", recorded,
            "denied_violation_type", g(first, "type"),
            "check_all_stage", g(both, "stage"),
            "check_all_violation_type", g(both, "violation_type"),
            "cycle_tools", pluck(history, "tool_name"),
            "cycle_counts", pluck(history, "count"));
      }
      case "facade_surface_tables": {
        String objects = handleOf(invoke("data.object.create", obj()));
        String blobs = handleOf(invoke("data.blob.create", obj("directory", tmp.resolve("blobs").toString())));
        JsonNode reference = g(invoke("data.object.store", obj("handle", objects, "text", "object payload")), "reference");
        JsonNode blob = invoke("data.blob.store", obj("handle", blobs, "text", "blob payload", "mime_type", "text/plain", "filename", "b.txt"));
        JsonNode blobRef = g(blob, "reference");
        JsonNode objectText = g(invoke("data.object.get_str", obj("handle", objects, "reference", reference)), "text");
        JsonNode objectLen = g(invoke("data.object.len", obj("handle", objects)), "count");
        JsonNode objectContains = g(invoke("data.object.contains", obj("handle", objects, "reference", reference)), "contains");
        JsonNode objectDeleted = g(invoke("data.object.delete", obj("handle", objects, "reference", reference)), "deleted");
        JsonNode objectLenAfter = g(invoke("data.object.len", obj("handle", objects)), "count");
        JsonNode metadata = g(invoke("data.blob.metadata", obj("handle", blobs, "reference", blobRef)), "metadata");
        JsonNode blobLen = invoke("data.blob.len", obj("handle", blobs));
        JsonNode blobContains = g(invoke("data.blob.contains", obj("handle", blobs, "reference", blobRef)), "contains");
        String path = s(g(invoke("data.blob.path", obj("handle", blobs, "reference", blobRef)), "path"));
        boolean pathExisted = !path.isEmpty() && Files.exists(Path.of(path));
        invoke("data.blob.clear", obj("handle", blobs));
        JsonNode afterClear = g(invoke("data.blob.len", obj("handle", blobs)), "len");
        close(objects);
        close(blobs);
        return obj(
            "object_text", objectText,
            "object_len", objectLen,
            "object_contains", objectContains,
            "object_deleted", objectDeleted,
            "object_len_after_delete", objectLenAfter,
            "blob_mime_type", g(metadata, "mime_type"),
            "blob_len", g(blobLen, "len"),
            "blob_contains", blobContains,
            "blob_path_exists", pathExisted,
            "blob_len_after_clear", afterClear);
      }
      case "facade_surface_scratchpad": {
        String pad = handleOf(invoke("scratchpad.create", obj("node_id", "node-a")));
        invoke("scratchpad.set", obj("handle", pad, "key", "k", "value", "local", "timestamp", 1.0));
        JsonNode merged = invoke("scratchpad.merge", obj("handle", pad, "entries", obj(
            "k", obj("value", "remote", "timestamp", 2.0), "j", obj("value", "new", "timestamp", 1.0))));
        JsonNode exported = invoke("scratchpad.export", obj("handle", pad));
        JsonNode k = g(invoke("scratchpad.get", obj("handle", pad, "key", "k")), "value");
        JsonNode j = g(invoke("scratchpad.get", obj("handle", pad, "key", "j")), "value");
        close(pad);
        return obj("merged", g(merged, "merged"), "k", k, "j", j, "j_node_id", g(exported, "j", "node_id"));
      }
      case "facade_surface_security": {
        String masker = handleOf(invoke("security.masker.create", obj("known_secrets", arr("sk-live-12345"), "session_id", "s1",
            "tenant_id", "t1", "default_ttl_secs", 60.0)));
        String masked = s(g(invoke("security.masker.mask", obj("handle", masker, "text", "key sk-live-12345")), "text"));
        String resolveCode = codeOf(() -> invoke("security.masker.resolve", obj("handle", masker, "token", "[SECRET:forged]",
            "principal", "p", "target_tool", "t", "argument_path", "$.k")));
        JsonNode info = invoke("security.masker.info", obj("handle", masker));
        JsonNode sanitized = g(invoke("security.sanitize", obj("payload", "email bob@example.com key AKIAIOSFODNN7EXAMPLE")), "sanitized");
        Function<String, JsonNode> domain = url -> g(invoke("security.check_domain",
            obj("url", url, "allowed_domains", arr("api.example.com"))), "allowed");
        JsonNode allowed = domain.apply("https://api.example.com/x");
        JsonNode refused = domain.apply("https://evil.test/x");
        close(masker);
        return obj(
            "masked_hides_secret", masked.startsWith("key [SECRET:") && !masked.contains("sk-live-12345"),
            "session_id", g(info, "session_id"),
            "tenant_id", g(info, "tenant_id"),
            "resolve_refusal_code", resolveCode,
            "sanitized", sanitized,
            "domain_allowed", allowed,
            "domain_refused", refused);
      }
      case "facade_surface_event_bus": {
        JsonNode created = invoke("events.create", obj("grammar", "mqtt", "diagnostic_capacity", 2));
        String bus = handleOf(created);
        JsonNode sub = g(invoke("events.subscribe", obj("handle", bus, "pattern", "tasks.+")), "subscription");
        JsonNode empty = invoke("events.poll", obj("handle", bus, "subscription", sub, "limit", 10, "wait_ms", 20));
        invoke("events.publish", obj("handle", bus, "topic", "tasks.ready", "payload", obj("n", 1), "source", "conformance"));
        invoke("events.publish", obj("handle", bus, "topic", "other.ready", "payload", obj("n", 2), "source", "conformance"));
        JsonNode polled = invoke("events.poll", obj("handle", bus, "subscription", sub, "limit", 10, "wait_ms", 1000));
        JsonNode matches = g(invoke("events.matches_topic", obj("handle", bus, "topic", "tasks.ready.now", "pattern", "tasks.#")), "matches");
        JsonNode history = g(invoke("events.history", obj("handle", bus)), "events");
        JsonNode tools = g(invoke("events.agent_tools", obj("handle", bus, "agent_name", "a1")), "tools");
        close(bus);
        return obj(
            "topic_grammar", g(created, "grammar"),
            "empty_poll_count", len(g(empty, "messages")),
            "polled_messages", g(polled, "messages"),
            "polled_lagged", g(polled, "lagged"),
            "matches_mqtt_wildcard", matches,
            "history_topics", pluck(history, "topic"),
            "agent_tool_names", toolNames(tools));
      }
      case "facade_surface_durable_mailbox": {
        String mailbox = handleOf(invoke("events.mailbox.create",
            obj("path", tmp.resolve("mailbox.sqlite").toString(), "max_queue_messages", 5)));
        Function<String, JsonNode> stats = h -> invoke("events.mailbox.stats", obj("handle", h));
        JsonNode empty = g(stats.apply(mailbox), "is_empty");
        invoke("events.mailbox.send", obj("handle", mailbox, "topic", "jobs", "payload", obj("n", 1)));
        JsonNode after = stats.apply(mailbox);
        close(mailbox);
        return obj(
            "empty_before_send", empty,
            "len", g(after, "len"),
            "stats_is_empty", g(after, "is_empty"),
            "stats_len", g(after, "len"),
            "quota_max_queue_messages", g(after, "quota", "max_queue_messages"));
      }
      case "facade_surface_agui": {
        ObjectNode event = obj("event_type", "token", "data", obj("delta", "hi"), "timestamp", 1.5);
        JsonNode validated = invoke("agui.event.validate", event.deepCopy());
        JsonNode sse = g(invoke("agui.event.sse", event), "sse");
        String stream = handleOf(invoke("agui.stream.create", obj()));
        invoke("agui.stream.emit", obj("handle", stream, "event_type", "status", "data", obj("run_id", "r1"), "timestamp", 2.0));
        JsonNode received = invoke("agui.stream.receive", obj("handle", stream, "timeout_ms", 1000));
        invoke("agui.stream.close", obj("handle", stream));
        JsonNode after = invoke("agui.stream.receive", obj("handle", stream, "timeout_ms", 50));
        close(stream);
        return obj(
            "validated", validated,
            "sse", sse,
            "received_status", g(received, "status"),
            "received_event", g(received, "event"),
            "after_close_status", g(after, "status"));
      }
      case "facade_surface_search_plan": {
        String index = handleOf(invoke("bm25.create", obj("k1", 1.2, "b", 0.75)));
        String plan = handleOf(invoke("plan.create", obj()));
        invoke("bm25.add", obj("handle", index, "text", "rust ownership and borrowing"));
        invoke("bm25.add", obj("handle", index, "text", "python asyncio event loop"));
        JsonNode hits = g(invoke("bm25.search", obj("handle", index, "query", "rust borrowing", "top_k", 1)), "results");
        invoke("plan.update", obj("handle", plan, "steps", arr(obj("id", "1", "title", "Inspect", "status", "completed"))));
        ObjectNode result = obj();
        result.set("num_docs", g(invoke("bm25.num_docs", obj("handle", index)), "num_docs"));
        result.set("top_hit_doc_id", g(hits, 0, "doc_id"));
        result.set("tokens", g(invoke("bm25.tokenize", obj("handle", index, "text", "Rust Ownership")), "tokens"));
        result.set("plan_markdown", g(invoke("plan.markdown", obj("handle", plan)), "markdown"));
        result.set("plan_tool_names", v(toolNames(g(invoke("plan.agent_tools", obj("handle", plan)), "tools"))));
        close(index);
        close(plan);
        return result;
      }
      case "facade_surface_prompt_context_subagent": {
        List<JsonNode> messages = new ArrayList<>();
        for (int i = 0; i < 6; i++) {
          messages.add(obj("role", "user", "content", arr(obj("type", "text", "text", "m" + i))));
        }
        JsonNode compacted = invoke("context.compact_messages",
            obj("messages", messages, "max_messages", 3, "keep_first", 1, "keep_last", 2));
        if (compacted.isObject() && compacted.has("messages")) {
          compacted = compacted.get("messages");
        }
        ObjectNode result = obj();
        result.set("compacted_contents", pluck(compacted, "content"));
        result.set("prompt", g(invoke("prompt.assemble", obj("base_instructions", "Be brief.")), "prompt"));
        result.set("depth_check", invoke("subagent.guard.check",
            obj("target_agent", "child", "depth", 3, "chain", arr("root", "a", "b"), "max_depth", 2)));
        result.set("cycle_check", invoke("subagent.guard.check",
            obj("target_agent", "a", "depth", 1, "chain", arr("root", "a"), "max_depth", 5)));
        result.set("normalized_task", invoke("subagent.task.normalize", obj("arguments", obj("task", "do x"), "standalone", true)));
        return result;
      }
      case "facade_surface_async_jobs": {
        String path = tmp.resolve("jobs.sqlite").toString();
        String store = handleOf(invoke("async_jobs.create", obj("db_path", path)));
        JsonNode job = g(invoke("async_jobs.launch", obj("handle", store, "subagent_name", "worker", "prompt", "p")), "job");
        JsonNode jobId = g(job, "job_id");
        JsonNode claimed = g(invoke("async_jobs.claim", obj("handle", store, "worker_id", "w1", "lease_seconds", 30.0)), "job");
        JsonNode released = g(invoke("async_jobs.release", obj("handle", store, "job_id", jobId, "worker_id", "w1",
            "claim_token", g(claimed, "claim", "token"))), "released");
        close(store);
        String reopened = handleOf(invoke("async_jobs.create", obj("db_path", path)));
        JsonNode interrupted = g(invoke("async_jobs.get", obj("handle", reopened, "job_id", jobId)), "job");
        JsonNode reconciled = g(invoke("async_jobs.reconcile", obj("handle", reopened, "job_id", jobId, "outcome", "completed",
            "detail", "settled out of band")), "job");
        close(reopened);
        return obj(
            "launched_status", g(job, "status"),
            "claimed_job_matches", same(g(claimed, "job_id"), jobId),
            "released", released,
            "reopened_status", g(interrupted, "status"),
            "reconciled_status", g(reconciled, "status"),
            "reconciled_is_job", same(g(reconciled, "job_id"), jobId));
      }
      case "facade_surface_web_code_tools": {
        ObjectNode result = obj();
        result.set("web_tool_names", v(toolNames(g(invoke("web.tools", obj()), "tools"))));
        result.set("code_tool_names", v(toolNames(g(invoke("sandbox.tools", obj("tool", "eval_code")), "tools"))));
        result.set("eval_output", g(invoke("sandbox.eval_expression", obj("code", "1 + 2 * 3")), "output"));
        return result;
      }
      case "facade_surface_side_effect": {
        String store = handleOf(invoke("persistence.create", obj()));
        List<JsonNode> executed = new ArrayList<>();
        List<JsonNode> lookedUp = new ArrayList<>();
        // lookup: null = no status lookup registered; a JSON null node = a registered lookup answering null.
        interface Run {
          JsonNode run(String intentId, String key, String tier, JsonNode lookup);
        }
        Run run = (intentId, key, tier, lookup) -> {
          List<String> registered = new ArrayList<>(List.of("charge"));
          if (lookup != null) {
            registered.add("__ish_status_lookup");
          }
          SideEffectProbe probe = new SideEffectProbe(lookup == null ? F.nullNode() : lookup);
          ObjectNode request = obj("handle", store, "intent_id", intentId, "step_id", "s1", "idempotency_key", key,
              "tool_name", "charge", "capability_tier", tier, "arguments", obj("amount", 5), "registered_handlers", registered);
          JsonNode result;
          try {
            result = sideEffectEntry(request, probe);
          } catch (InvokeError error) {
            result = obj("error_code", error.code);
          }
          List<Map.Entry<String, JsonNode>> calls;
          synchronized (probe.calls) {
            calls = new ArrayList<>(probe.calls);
            probe.calls.clear();
          }
          for (Map.Entry<String, JsonNode> call : calls) {
            if (call.getKey().equals("__ish_status_lookup")) {
              lookedUp.add(call.getValue());
            } else {
              executed.add(call.getValue());
            }
          }
          return result;
        };
        java.util.function.BiConsumer<String, String> pending = (intentId, key) -> invoke("persistence.intent.save", obj(
            "handle", store, "intent", obj("intent_id", intentId, "step_id", "s1", "idempotency_key", key,
                "tool_name", "charge", "arguments", obj("amount", 5), "capability_tier", "status_lookup",
                "status", "pending_intent", "created_at", 1, "updated_at", 1)));
        JsonNode first = run.run("i1", "k1", "stable_idempotency", null);
        JsonNode replay = run.run("i1", "k1", "stable_idempotency", null);
        pending.accept("i2", "k2");
        JsonNode found = run.run("i2-retry", "k2", "status_lookup", obj("charged", "found"));
        pending.accept("i3", "k3");
        JsonNode missed = run.run("i3-retry", "k3", "status_lookup", F.nullNode());
        pending.accept("i4", "k4");
        JsonNode unregistered = run.run("i4-retry", "k4", "status_lookup", null);
        close(store);
        close(store); // the SideEffect over the store (Rust drops it after the runner closed the store) releases the handle too
        return obj("first", first, "replay", replay, "lookup_found", found, "lookup_missed", missed,
            "lookup_unregistered", unregistered, "execute_inputs", executed, "lookup_inputs", lookedUp);
      }
      case "facade_surface_graph_builder": {
        JsonNode graph = obj(
            "entry", "fetch", "max_steps", 5,
            "nodes", arr(
                obj("id", "fetch", "handler", "fetch", "kind", "step", "output_key", "page"),
                obj("id", "summarize", "handler", "summarize", "kind", "step", "requires_approval", true)),
            "edges", obj("fetch", arr("summarize"), "summarize", arr("END")));
        String built = sdk(() -> Host.buildGraph(graph));
        JsonNode validated = invoke("workflow.graph.validate", obj("handle", built, "registered_handlers", arr("fetch", "summarize")));
        invoke("handle.close", obj("handle", built));
        return obj("graph", graph, "valid", g(validated, "valid"), "node_count", g(validated, "node_count"));
      }
      default:
        throw new InvokeError("not a facade-surface case kind: " + kind);
    }
  }

  // ---- observability and MCP facades ----------------------------------------------------------------------------

  /** The observability and MCP facade cases (MetricsInterceptor, OTelInterceptor, McpClient, McpToolSet) through
   * the Rust operations the generated facades call. */
  public static JsonNode observabilityMcpFacadeResults(JsonNode testCase) {
    String kind = s(g(testCase, "kind"));
    List<JsonNode> requests = items(g(testCase, "lifecycle_requests"));
    Supplier<JsonNode> mcpCommand = () -> {
      String text = System.getenv().getOrDefault("ISH_CONFORMANCE_MCP_SERVER_COMMAND", "");
      try {
        JsonNode parsed = STRICT.readTree(text);
        if (parsed == null || parsed.isMissingNode()) {
          throw new InvokeError("EOF while parsing a value at line 1 column 0");
        }
        // mcp.transport.start takes the server command line as one string (split into words as a shell would).
        StringBuilder line = new StringBuilder();
        for (JsonNode word : parsed) {
          if (line.length() > 0) {
            line.append(' ');
          }
          line.append(shellQuote(word.asText()));
        }
        return F.textNode(line.toString());
      } catch (IOException error) {
        throw new InvokeError(error.getMessage());
      }
    };
    switch (kind) {
      case "metrics_interceptor_facade": {
        String metrics = handleOf(invoke("metrics.create", obj()));
        for (JsonNode request : requests) {
          invoke("metrics.on_lifecycle", obj("handle", metrics, "request", request));
        }
        invoke("metrics.record_call", obj("handle", metrics, "entity_type", "model", "duration_ms", 2.5));
        invoke("metrics.record_error", obj("handle", metrics));
        JsonNode snapshot = invoke("metrics.snapshot", obj("handle", metrics));
        JsonNode observer = g(invoke("metrics.observer", obj("handle", metrics, "events", arr("after_model"),
            "entity_types", arr("model"))), "observer");
        JsonNode unfiltered = g(invoke("metrics.observer", obj("handle", metrics)), "observer");
        List<String> keys = new ArrayList<>();
        if (unfiltered.isObject()) {
          unfiltered.fieldNames().forEachRemaining(keys::add);
        }
        Collections.sort(keys);
        invoke("handle.close", obj("handle", metrics));
        return obj(
            "snapshot", snapshot, "metrics", snapshot, "call_counts", g(snapshot, "calls"),
            "errors_count", g(snapshot, "errors"), "total_duration_ms", g(snapshot, "total_duration_ms"),
            "observer_kind", g(observer, "kind"), "observer_events", g(observer, "events"),
            "observer_entity_types", g(observer, "entity_types"),
            "observer_handle_matches", same(g(observer, "handle"), F.textNode(metrics)),
            "unfiltered_observer_keys", keys,
            "closed_rejected", failure(() -> invoke("metrics.snapshot", obj("handle", metrics))) != null);
      }
      case "otel_interceptor_facade": {
        JsonNode created = invoke("otel.exporter.create", obj("service_name", "conformance-otel-facade",
            "headers", obj("x-facade", "kept"), "trace_export_data", "full", "export_to_memory", true, "genai", true));
        JsonNode preset = invoke("otel.exporter.create", obj("preset", "langtrace", "api_key", "trace-token", "export_to_memory", true));
        String exporter = handleOf(created);
        for (JsonNode request : requests) {
          invoke("otel.exporter.on_lifecycle", obj("handle", exporter, "request", request));
        }
        JsonNode described = invoke("otel.exporter.describe", obj("handle", exporter));
        JsonNode spans = g(invoke("otel.exporter.spans", obj("handle", exporter)), "spans");
        JsonNode observer = g(invoke("otel.exporter.observer", obj("handle", exporter, "entity_types", arr("model"))), "observer");
        JsonNode presetHeaders = g(invoke("otel.exporter.describe", obj("handle", g(preset, "handle"))), "headers");
        for (JsonNode opened : List.of(created, preset)) {
          invoke("handle.close", obj("handle", g(opened, "handle")));
        }
        return obj(
            "endpoint", g(created, "endpoint"), "service_name", g(created, "service_name"),
            "trace_export_data", g(created, "trace_export_data"), "export_to_memory", g(created, "export_to_memory"),
            "disabled", g(created, "disabled"), "genai", g(created, "genai"), "preset", g(created, "preset"),
            "headers", g(described, "headers"),
            "describe_service_name", g(described, "service_name"), "describe_genai", g(described, "genai"),
            "describe_headers", g(described, "headers"),
            "exported_span_count", len(spans),
            "observer_kind", g(observer, "kind"), "observer_entity_types", g(observer, "entity_types"),
            "observer_handle_matches", same(g(observer, "handle"), F.textNode(exporter)),
            "preset_name", g(preset, "preset"), "preset_endpoint", g(preset, "endpoint"), "preset_headers", presetHeaders);
      }
      case "otel_exporter_memory_limit": {
        // More tool spans than an exporter keeps in memory: the oldest are dropped and counted.
        String opened = handleOf(invoke("otel.exporter.create",
            obj("service_name", "conformance-otel-limit", "export_to_memory", true)));
        int count = g(testCase, "span_count").asInt();
        for (int number = 0; number < count; number++) {
          ObjectNode context = obj("trace_id", "0123456789abcdef0123456789abcdef", "span_id", "0123456789abcdef",
              "entity_type", "tool", "entity_name", "tool-" + number, "duration_ms", 1);
          invoke("otel.exporter.on_lifecycle",
              obj("handle", opened, "request", obj("event", "after_tool", "context", context)));
        }
        JsonNode answer = invoke("otel.exporter.spans", obj("handle", opened));
        invoke("handle.close", obj("handle", opened));
        JsonNode spans = g(answer, "spans");
        return obj("kept", spans.size(), "dropped", g(answer, "dropped"),
            "first_name", g(spans.get(0), "name"), "last_name", g(spans.get(spans.size() - 1), "name"));
      }
      case "otel_exporter_telemetry": {
        // Model and tool success/error spans, in the standard and the GenAI convention, kept in memory; and one span
        // exported over HTTP to the mock collector (its requests are read through the mock's barrier).
        Function<Boolean, JsonNode> memorySpans = genai -> {
          ObjectNode exporterOptions = obj("service_name", "conformance-otel",
              "trace_export_data", "full", "export_to_memory", true, "genai", genai);
          if (!genai) {
            exporterOptions.remove("genai");
          }
          String opened = handleOf(invoke("otel.exporter.create", exporterOptions));
          for (JsonNode request : requests) {
            invoke("otel.exporter.on_lifecycle", obj("handle", opened, "request", request));
          }
          JsonNode spans = g(invoke("otel.exporter.spans", obj("handle", opened)), "spans");
          invoke("handle.close", obj("handle", opened));
          return spans;
        };
        JsonNode standardSpans = memorySpans.apply(false);
        JsonNode genaiSpans = memorySpans.apply(true);
        String mockUrl = System.getenv().getOrDefault("ISH_CONFORMANCE_MOCK_URL", "");
        String network = handleOf(invoke("otel.exporter.create", obj("endpoint", mockUrl + "/traces",
            "headers", obj("x-conformance-export", "kept"), "service_name", "conformance-otel-network",
            "trace_export_data", "digest")));
        invoke("otel.exporter.on_lifecycle", obj("handle", network, "request", requests.get(0)));
        JsonNode collectorRequests;
        try {
          java.net.http.HttpResponse<String> barrier = java.net.http.HttpClient.newHttpClient().send(
              java.net.http.HttpRequest.newBuilder(java.net.URI.create(mockUrl + "/__wait_for_otel"))
                  .timeout(java.time.Duration.ofSeconds(15)).GET().build(),
              java.net.http.HttpResponse.BodyHandlers.ofString());
          collectorRequests = g(STRICT.readTree(barrier.body()), "requests");
        } catch (IOException | InterruptedException error) {
          throw new InvokeError("otel barrier failed: " + error.getMessage());
        }
        invoke("handle.close", obj("handle", network));
        return obj("standard_spans", standardSpans, "genai_spans", genaiSpans, "collector_requests", collectorRequests);
      }
      case "mcp_client_facade": {
        JsonNode command = mcpCommand.get();
        String url = System.getenv().getOrDefault("ISH_CONFORMANCE_MOCK_URL", "") + "/mcp";
        Function<JsonNode, JsonNode> refusal = request -> {
          JsonNode started;
          try {
            started = invoke("mcp.transport.start", request);
          } catch (InvokeError error) {
            return v(error.code);
          }
          try {
            invoke("handle.close", obj("handle", g(started, "handle")));
          } catch (InvokeError ignored) {
            // the refusal probe only reads whether the start failed
          }
          return F.nullNode();
        };
        JsonNode missing = refusal.apply(obj());
        JsonNode both = refusal.apply(obj("command", command, "url", url));
        JsonNode started = invoke("mcp.transport.start", obj("command", command, "timeout", 5));
        String mcp = handleOf(started);
        java.util.function.BiFunction<String, ObjectNode, JsonNode> call = (op, extra) -> {
          extra.put("handle", mcp);
          return invoke(op, extra);
        };
        JsonNode prompt = call.apply("mcp.transport.get_prompt", obj("name", "greet", "arguments", obj("who", "ada")));
        ObjectNode results = obj();
        results.set("transport", g(started, "transport"));
        results.set("tool_names", pluck(g(call.apply("mcp.transport.list_tools", obj()), "tools"), "name"));
        results.set("tool_result", g(call.apply("mcp.transport.call_tool", obj("name", "echo", "arguments", obj("value", 3))), "text"));
        results.set("resource_uris", pluck(g(call.apply("mcp.transport.list_resources", obj()), "resources"), "uri"));
        results.set("resource_text", g(call.apply("mcp.transport.read_resource", obj("uri", "memo://greeting")),
            "resource", "contents", 0, "text"));
        results.set("prompt_names", pluck(g(call.apply("mcp.transport.list_prompts", obj()), "prompts"), "name"));
        results.set("prompt_text", g(prompt, "prompt", "messages", 0, "content", "text"));
        results.put("request_pong", same(g(call.apply("mcp.transport.request", obj("method", "ping")), "result", "pong"), F.booleanNode(true)));
        results.set("agent_tool_names", pluck(g(call.apply("mcp.transport.agent_tools", obj()), "tools"), "name"));
        results.set("missing_transport_code", missing);
        results.set("both_transports_code", both);
        call.apply("mcp.transport.notify", obj("method", "notifications/progress", "params", obj("token", "facade")));
        invoke("handle.close", obj("handle", mcp));
        results.put("closed_rejected", failure(() -> call.apply("mcp.transport.list_tools", obj())) != null);
        return results;
      }
      case "model_providers_facade": {
        Function<JsonNode, JsonNode> config = request -> g(invoke("model.config", request), "config");
        Function<JsonNode, String> code = request -> codeOf(() -> invoke("model.config", request));
        ObjectNode result = obj();
        result.set("anthropic", config.apply(obj("provider", "anthropic", "model", "claude-sonnet-4-5", "max_output_tokens", 256)));
        result.set("gemini", config.apply(obj("provider", "gemini", "model", "gemini-2.5-flash", "temperature", 0.5)));
        result.set("openai_chat", config.apply(obj("provider", "openai_chat", "model", "gpt-4.1-mini", "retry_attempts", 2)));
        result.set("openai_responses", config.apply(obj("provider", "openai_responses", "model", "gpt-4.1", "store", false)));
        result.set("openai_compatible", config.apply(obj("provider", "openai_compatible", "model", "llama3",
            "base_url", "http://localhost:11434/v1")));
        result.set("resolved_anthropic", config.apply(obj("model", "claude-3-5-haiku")));
        result.set("resolved_gemini", config.apply(obj("model", "gemini-2.0-flash")));
        result.set("missing_base_url_code", v(code.apply(obj("provider", "openai_compatible", "model", "llama3"))));
        result.set("missing_model_code", v(code.apply(obj())));
        return result;
      }
      case "mcp_tool_set_facade": {
        JsonNode command = mcpCommand.get();
        String owned = handleOf(invoke("mcp.transport.start", obj("command", command, "timeout", 5)));
        JsonNode ownedTools = g(invoke("mcp.transport.agent_tools", obj("handle", owned)), "tools");
        invoke("handle.close", obj("handle", owned));
        String mcp = handleOf(invoke("mcp.transport.start", obj("command", command, "timeout", 5)));
        JsonNode borrowedTools = g(invoke("mcp.transport.agent_tools", obj("handle", mcp)), "tools");
        boolean pong = same(g(invoke("mcp.transport.request", obj("handle", mcp, "method", "ping")), "result", "pong"), F.booleanNode(true));
        invoke("handle.close", obj("handle", mcp));
        return obj(
            "owned_tool_names", pluck(ownedTools, "name"),
            "owned_required", g(ownedTools, 0, "schema", "required"),
            "borrowed_tool_names", pluck(borrowedTools, "name"),
            "owner_usable_after_borrowed_close", pong);
      }
      default:
        return F.nullNode();
    }
  }

  /** One word quoted as Python's shlex.quote does. */
  static String shellQuote(String word) {
    if (!word.isEmpty() && word.matches("[\\w@%+=:,./-]+")) {
      return word;
    }
    return "'" + word.replace("'", "'\"'\"'") + "'";
  }

  // ---- restored surface -----------------------------------------------------------------------------------------

  /** The restored-surface cases (u-surface B1): every behaviour is one Rust operation (or a field of one). */
  public static JsonNode restoredSurfaceResults(String kind) {
    switch (kind) {
      case "persistence_write_diagnostics": {
        String store = handleOf(invoke("persistence.create", obj()));
        String failed = codeOf(() -> invoke("persistence.span.log", obj("handle", store, "span_id", "s1", "trace_id", "t1",
            "name", "n", "output", obj("a", 1), "output_text", "x")));
        ObjectNode telemetry = obj("handle", store, "action", "diagnostics");
        JsonNode rows = g(invoke("persistence.telemetry", telemetry.deepCopy()), "diagnostics");
        invoke("persistence.trace.start", obj("handle", store, "trace_id", "t1"));
        int after = len(g(invoke("persistence.telemetry", telemetry), "diagnostics"));
        invoke("handle.close", obj("handle", store));
        return obj(
            "failed_write_code", failed,
            "diagnostic_operations", pluck(rows, "operation"),
            "diagnostic_error_types", pluck(rows, "error_type"),
            "diagnostic_messages", pluck(rows, "message"),
            "diagnostics_after_successful_write", after);
      }
      case "snapshot_payload_validation": {
        String store = handleOf(invoke("persistence.create", obj()));
        Function<JsonNode, Supplier<JsonNode>> save = payload -> () -> invoke("persistence.snapshot.save",
            obj("handle", store, "snapshot_id", "bad", "payload", payload));
        String stringCode = codeOf(save.apply(F.textNode("text")));
        String arrayCode = codeOf(save.apply(arr(1)));
        invoke("persistence.snapshot.save", obj("handle", store, "snapshot_id", "good", "payload", obj("status", "running")));
        JsonNode saved = invoke("persistence.snapshot.get", obj("handle", store, "snapshot_id", "good"));
        invoke("handle.close", obj("handle", store));
        return obj("string_payload_code", stringCode, "array_payload_code", arrayCode, "object_payload", g(saved, "payload"));
      }
      case "persistence_db_path": {
        Path directory = tempRoot().resolve("ish-db-path-" + UUID.randomUUID());
        try {
          Files.createDirectories(directory);
        } catch (IOException error) {
          throw new InvokeError(error.toString());
        }
        String path = directory.resolve("store.db").toString();
        JsonNode onDisk = invoke("persistence.create", obj("path", path));
        JsonNode inMemory = invoke("persistence.create", obj());
        for (JsonNode opened : List.of(onDisk, inMemory)) {
          invoke("handle.close", obj("handle", g(opened, "handle")));
        }
        removeTree(directory);
        return obj("file_db_path_matches", same(g(onDisk, "db_path"), F.textNode(path)), "memory_db_path", g(inMemory, "db_path"));
      }
      case "tool_openai_tool": {
        Function<JsonNode, JsonNode> tool = request -> invoke("tool.openai_tool", request);
        ObjectNode result = obj();
        result.set("tool", g(tool.apply(obj("name", "lookup", "description", "Find a record", "parameters_schema", obj(
            "type", "object", "properties", obj("query", obj("type", "string", "description", "What to find")),
            "required", arr("query")))), "tool"));
        result.set("name_only_tool", g(tool.apply(obj("name", "ping")), "tool"));
        result.set("empty_name_code", v(codeOf(() -> tool.apply(obj("name", "")))));
        return result;
      }
      case "mailbox_stats_fields": {
        String mailbox = handleOf(invoke("events.mailbox.create", obj("max_queue_messages", 2, "overflow_policy", "drop_oldest")));
        Supplier<JsonNode> stats = () -> invoke("events.mailbox.stats", obj("handle", mailbox));
        JsonNode empty = stats.get();
        for (int index = 0; index < 3; index++) {
          invoke("events.mailbox.send", obj("handle", mailbox, "topic", "t", "payload", obj("n", index)));
        }
        JsonNode full = stats.get();
        invoke("handle.close", obj("handle", mailbox));
        return obj(
            "empty_len", g(empty, "len"), "empty_is_empty", g(empty, "is_empty"), "empty_current_bytes", g(empty, "current_bytes"),
            "len", g(full, "len"), "is_empty", g(full, "is_empty"), "current_bytes", g(full, "current_bytes"),
            "quota", g(full, "quota"), "overflow_policy", g(full, "overflow_policy"));
      }
      case "approval_resume_session_settle": {
        String store = handleOf(invoke("persistence.create", obj()));
        invoke("persistence.snapshot.save", obj("handle", store, "snapshot_id", "snap_settle", "payload", obj(
            "snapshot_id", "snap_settle", "trace_id", "tr_settle", "status", "pending_approval", "step_index", 0,
            "history_json", "[]", "pending_actions_json", "[{\"id\":\"call_1\",\"name\":\"write\",\"arguments\":{}}]")));
        String session = handleOf(invoke("approval.resume.session.begin", obj("persistence_handle", store, "snapshot_id", "snap_settle", "approved", true)));
        JsonNode inspected = invoke("approval.resume.session.inspect", obj("handle", session, "verify_environment", false));
        JsonNode history = g(invoke("approval.resume.history", obj(
            "history", arr(obj("role", "user", "content", arr(obj("type", "text", "text", "go")))),
            "actions", arr(obj("id", "call_1", "name", "write", "arguments", obj())),
            "action_results", arr(obj("id", "call_1", "content", "done")))), "history");
        JsonNode settled = invoke("approval.resume.session.settle", obj("handle", session, "outcome", "completed", "history", history));
        InvokeError second = failure(() -> invoke("approval.resume.session.settle", obj("handle", session, "outcome", "completed")));
        JsonNode finished = g(invoke("approval.resume.session.state", obj("handle", session)), "finished");
        invoke("handle.close", obj("handle", session));
        JsonNode claim = invoke("persistence.snapshot.get_resume_claim", obj("handle", store, "snapshot_id", "snap_settle"));
        invoke("handle.close", obj("handle", store));
        return obj(
            "inspect_blocked", g(inspected, "blocked"), "inspect_revision", g(inspected, "revision"),
            "inspect_snapshot_status", g(inspected, "snapshot", "status"), "history", history,
            "settled", g(settled, "settled"), "settle_status", g(settled, "status"),
            "second_settle_refused", second != null && second.message.contains("already finished"),
            "claim_status", g(claim, "claim", "status"), "finished", finished);
      }
      case "skills_bind_tool": {
        String catalog = handleOf(invoke("skills.create", obj()));
        invoke("skills.register", obj("handle", catalog, "name", "demo", "description", "Demo", "content", "Body"));
        JsonNode bound = g(invoke("skills.bind_tool", obj("handle", catalog, "tool", obj("name", "lookup", "description", "Find"),
            "skill_name", "demo")), "tool");
        String empty = codeOf(() -> invoke("skills.bind_tool", obj("handle", catalog, "tool", obj("name", "lookup"), "skill_name", "")));
        invoke("handle.close", obj("handle", catalog));
        return obj(
            "tool_name", g(bound, "name"), "tool_description", g(bound, "description"), "requires_skill", g(bound, "requires_skill"),
            "catalog_handle_matches", same(g(bound, "skill_catalog_handle"), F.textNode(catalog)), "empty_skill_name_code", empty);
      }
      case "data_policy_engine": {
        String policy = handleOf(invoke("data_policy.create", obj(
            "rules", arr(obj("agent_pattern", "worker", "source_tool_pattern", "fetch", "target_tool_pattern", "summarize", "mode", "deny")),
            "default_mode", "allow", "mask_secrets", true)));
        String masker = handleOf(invoke("security.masker.create", obj()));
        String policyFacade = policy;
        ObjectNode check = obj("handle", policy, "agent_name", "worker", "source_tool", "fetch", "target_tool", "summarize", "payload", "hello");
        JsonNode without = invokeWithEngine(policyFacade, "data_policy.engine.check", check.deepCopy(), null);
        EngineProbe allow = new EngineProbe(args -> obj("allowed", true));
        JsonNode withEngine = invokeWithEngine(policyFacade, "data_policy.engine.check", check, allow);
        JsonNode plain = invokeWithEngine(policyFacade, "data_policy.engine.sanitize",
            obj("handle", policy, "payload", "api_key=sk-abcdef1234567890abcdef"), null);
        EngineProbe rewrite = new EngineProbe(args -> obj("allowed", true, "sanitized_payload", "engine:" + s(g(args, "payload"))));
        JsonNode engined = invokeWithEngine(policyFacade, "data_policy.engine.sanitize",
            obj("handle", policy, "payload", "hello", "agent_name", "worker", "source_tool", "db"), rewrite);
        EngineProbe deny = new EngineProbe(args -> obj("allowed", false, "reason", "blocked by engine"));
        InvokeError denial = failure(() -> invokeWithEngine(policyFacade, "data_policy.engine.sanitize",
            obj("handle", policy, "payload", "hello"), deny));
        JsonNode reference = g(invoke("security.masker.register", obj("handle", masker, "secret", "hunter2-secret")), "reference");
        JsonNode unmasked = invokeWithEngine(policyFacade, "data_policy.engine.unmask",
            obj("handle", policy, "masker_handle", masker, "value", obj("a", reference, "b", arr(reference))), null);
        EngineProbe replace = new EngineProbe(args -> obj("allowed", true, "sanitized_payload", "[engine]"));
        JsonNode unmaskedEngine = invokeWithEngine(policyFacade, "data_policy.engine.unmask",
            obj("handle", policy, "masker_handle", masker, "value", obj("a", reference)), replace);
        JsonNode unmaskedOpaque = invokeWithEngine(policyFacade, "data_policy.engine.unmask",
            obj("handle", policy, "masker_handle", masker, "value", obj("token", "[SECRET:forged]"),
                "fail_closed", true, "opaque_paths", List.of(List.of("token"))), null);
        for (String handle : List.of(masker, policy)) {
          invoke("handle.close", obj("handle", handle));
        }
        // the policy class Rust's runner holds over the handle releases it when it is dropped, after the runner's own close
        invoke("handle.close", obj("handle", policy));
        Function<EngineProbe, JsonNode> first = probe -> {
          synchronized (probe.seen) {
            return probe.seen.isEmpty() ? F.nullNode() : probe.seen.get(0);
          }
        };
        ArrayNode unmaskPayloads = F.arrayNode();
        synchronized (replace.seen) {
          replace.seen.forEach(args -> unmaskPayloads.add(g(args, "payload")));
        }
        return obj(
            "check_without_engine", g(without, "allowed"), "check_with_engine", g(withEngine, "allowed"),
            "engine_check_request", first.apply(allow),
            "sanitized_without_engine", g(plain, "sanitized"), "sanitized_with_engine", g(engined, "sanitized"),
            "engine_sanitize_request", first.apply(rewrite),
            "engine_denial_code", denial == null ? null : denial.code,
            "engine_denial_message", denial == null ? null : denial.message,
            "unmasked_without_engine", g(unmasked, "value"), "unmasked_with_engine", g(unmaskedEngine, "value"),
            "unmask_engine_payloads", unmaskPayloads, "unmasked_opaque", g(unmaskedOpaque, "value"));
      }
      case "policy_rule_json": {
        String permissions = handleOf(invoke("permissions.create", obj("default_mode", "deny",
            "rules", arr(obj("paths", arr("/vault/**"), "operations", arr("read"), "mode", "allow")))));
        String policy = handleOf(invoke("data_policy.create", obj(
            "rules", arr(
                obj("agent_pattern", "worker", "source_tool_pattern", "fetch", "target_tool_pattern", "summarize", "mode", "deny"),
                obj("agent_pattern", "*", "source_tool_pattern", "db", "mode", "allow")),
            "default_mode", "allow", "mask_secrets", true, "custom_patterns", arr(arr("SECRET-[0-9]+", "[secret]")))));
        JsonNode described = invoke("permissions.describe", obj("handle", permissions));
        JsonNode policyDescribed = invoke("data_policy.describe", obj("handle", policy));
        String again = handleOf(invoke("permissions.create", described.deepCopy()));
        String policyAgain = handleOf(invoke("data_policy.create", policyDescribed.deepCopy()));
        boolean roundTrip = same(invoke("permissions.describe", obj("handle", again)), described);
        boolean policyRoundTrip = same(invoke("data_policy.describe", obj("handle", policyAgain)), policyDescribed);
        for (String handle : List.of(permissions, policy, again, policyAgain)) {
          invoke("handle.close", obj("handle", handle));
        }
        return obj(
            "permissions", described, "permissions_round_trip", roundTrip,
            "data_policy", policyDescribed, "data_policy_round_trip", policyRoundTrip);
      }
      default:
        throw new InvokeError("not a restored-surface case kind: " + kind);
    }
  }

  // ---- small utilities ------------------------------------------------------------------------------------------

  /** The error of a failed call as {"error", "code"}, or null when the call succeeds. */
  public static JsonNode invokeFailed(String op, JsonNode payload) {
    InvokeError error = failure(() -> invoke(op, payload));
    return error == null ? null : obj("error", error.message, "code", error.code);
  }

  /** The value with every object's keys sorted. */
  public static JsonNode canonicalJson(JsonNode value) {
    if (value == null || value.isMissingNode()) {
      return F.nullNode();
    }
    if (value.isArray()) {
      ArrayNode out = F.arrayNode();
      value.forEach(item -> out.add(canonicalJson(item)));
      return out;
    }
    if (value.isObject()) {
      List<String> keys = new ArrayList<>();
      value.fieldNames().forEachRemaining(keys::add);
      Collections.sort(keys);
      ObjectNode out = F.objectNode();
      for (String key : keys) {
        out.set(key, canonicalJson(value.get(key)));
      }
      return out;
    }
    return value.deepCopy();
  }

  public static String envStr(String key) {
    String value = System.getenv(key);
    return value == null ? "" : value;
  }

  public static double nowSecs() {
    Instant now = Instant.now();
    return now.getEpochSecond() + now.getNano() / 1e9;
  }

  public static long nowNs() {
    Instant now = Instant.now();
    return now.getEpochSecond() * 1_000_000_000L + now.getNano();
  }

  private static Path tempRoot() {
    return Path.of(System.getProperty("java.io.tmpdir"));
  }

  public static Path uniqueTempDir(String prefix) {
    Path dir = tempRoot().resolve(prefix + UUID.randomUUID().toString().replace("-", ""));
    try {
      Files.createDirectories(dir);
    } catch (IOException error) {
      throw new IllegalStateException("create temp dir", error);
    }
    return dir;
  }

  static void removeTree(Path root) {
    if (!Files.exists(root)) {
      return;
    }
    try (var paths = Files.walk(root)) {
      paths.sorted(Comparator.reverseOrder()).forEach(path -> {
        try {
          Files.deleteIfExists(path);
        } catch (IOException ignored) {
          // best effort, like fs::remove_dir_all whose result is ignored
        }
      });
    } catch (IOException ignored) {
      // best effort
    }
  }

  /** Removes its directory when closed (Rust's Drop). */
  public static final class TempDirGuard implements AutoCloseable {
    public final Path path;

    public TempDirGuard(Path path) {
      this.path = path;
    }

    @Override
    public void close() {
      removeTree(path);
    }
  }

  // ---- agent callbacks ------------------------------------------------------------------------------------------

  public static final class AgentCallbackState {
    public final String kind;
    public final ObjectNode toolFlags;
    public final List<String> events = Collections.synchronizedList(new ArrayList<>());
    public final List<JsonNode> toolArguments = Collections.synchronizedList(new ArrayList<>());
    /** Guarded by the state itself (synchronized (state)). */
    public long toolMetadataActive;
    /** Guarded by the state itself (synchronized (state)). */
    public long toolMetadataMaxActive;
    public final List<String> toolMetadataArguments = Collections.synchronizedList(new ArrayList<>());
    public final List<JsonNode> hostModelRequests = Collections.synchronizedList(new ArrayList<>());
    /** Guarded by hostSubagentLock; null = none. */
    public volatile ObjectNode hostSubagentResults;
    public final Object hostSubagentLock = new Object();
    public volatile JsonNode nestedModel = F.nullNode();
    public final List<JsonNode> streamSummary = Collections.synchronizedList(new ArrayList<>());
    public volatile String streamedContent;
    public volatile JsonNode streamMetrics;
    public volatile String callbackFailure;
    public volatile Long toolFailureId;

    public AgentCallbackState(String kind, ObjectNode toolFlags) {
      this.kind = kind;
      this.toolFlags = toolFlags == null ? F.objectNode() : toolFlags;
    }

    /** `AgentCallbackState::new`. */
    public static AgentCallbackState create(String kind, ObjectNode toolFlags) {
      return new AgentCallbackState(kind, toolFlags);
    }

    /** Takes the streamed content (Option::take). */
    public synchronized String takeStreamedContent() {
      String out = streamedContent;
      streamedContent = null;
      return out;
    }

    /** Takes the stream metrics (Option::take). */
    public synchronized JsonNode takeStreamMetrics() {
      JsonNode out = streamMetrics;
      streamMetrics = null;
      return out;
    }

    /** Takes the callback failure (Option::take). */
    public synchronized String takeCallbackFailure() {
      String out = callbackFailure;
      callbackFailure = null;
      return out;
    }
  }

  /** The bytes every runner serves through the MCP stdio loop (cases.json mcp_acp_a2a_agui_portable_adapters):
   * CRLF framing, a blank line, a malformed line, a notification and a final line without a newline. */
  public static final String PROTOCOL_STDIO_INPUT = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\r\n\n{bad\n{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"dup\",\"arguments\":{}}}";

  /** Rust's `str::lines`: split on \n, strip one trailing \r per line, no final empty line. */
  static List<String> lines(String text) {
    List<String> out = new ArrayList<>(Arrays.asList(text.split("\n", -1)));
    if (!out.isEmpty() && out.get(out.size() - 1).isEmpty()) {
      out.remove(out.size() - 1);
    }
    out.replaceAll(line -> line.endsWith("\r") ? line.substring(0, line.length() - 1) : line);
    return out;
  }

  /** The protocol probes every SDK runs through its McpServer and A2ARouter. The SDK has no A2A router
   * host method, so only the MCP probes run here (a2a_send_response is a generator gap). */
  public static ObjectNode protocolHostProbes() {
    return sdk(() -> {
      ObjectNode out = F.objectNode();
      JsonNode dupTools = arr(
          obj("name", "dup", "description", "first", "inputSchema", obj("type", "object")),
          obj("name", "dup", "description", "second", "inputSchema", obj("type", "object")));
      String server = s(g(invoke("mcp.server.create", obj()), "handle"));
      TreeSet<String> names = new TreeSet<>();
      for (JsonNode descriptor : items(dupTools)) {
        JsonNode registered = invoke("mcp.server.register", obj("handle", server, "kind", "tool", "descriptor", descriptor, "has_handler", true));
        names.add(s(g(registered, "handler")));
      }
      // first registration wins: the host table holds the first handler for tool:dup
      Supplier<Map<String, ToolHandler>> tool = () -> {
        Map<String, ToolHandler> handlers = new TreeMap<>();
        for (String name : names) {
          handlers.put(name, toolHandler((called, args) -> {
            if (called.equals("tool:dup")) {
              return F.textNode("first");
            }
            throw hostError("unexpected handler " + called);
          }));
        }
        return handlers;
      };
      JsonNode listed = Host.entryCall("mcp.server.handle",
          obj("handle", server, "request", obj("jsonrpc", "2.0", "id", 1, "method", "tools/list")), tool.get(), null);
      JsonNode called = Host.entryCall("mcp.server.handle",
          obj("handle", server, "request", obj("jsonrpc", "2.0", "id", 2, "method", "tools/call", "params", obj("name", "dup", "arguments", obj()))),
          tool.get(), null);
      out.set("mcp_duplicate_tools", obj(
          "listed", pluck(g(listed, "response", "result", "tools"), "description"),
          "called", g(called, "response", "result", "content", 0, "text")));
      AtomicReference<String> input = new AtomicReference<>(
          Base64.getEncoder().encodeToString(PROTOCOL_STDIO_INPUT.getBytes(StandardCharsets.UTF_8)));
      StringBuilder written = new StringBuilder();
      Map<String, ToolHandler> stdioHandlers = tool.get();
      stdioHandlers.put("__ish_stdio_read", toolHandler((name, args) -> {
        String taken = input.getAndSet(null);
        return F.textNode(taken == null ? "" : taken);
      }));
      stdioHandlers.put("__ish_stdio_write", toolHandler((name, args) -> {
        synchronized (written) {
          written.append(s(g(args, "data")));
        }
        return F.nullNode();
      }));
      JsonNode served = g(Host.entryCall("mcp.server.serve_stdio", obj("handle", server), stdioHandlers, null), "messages");
      ArrayNode responses = F.arrayNode();
      String text;
      synchronized (written) {
        text = written.toString();
      }
      for (String line : lines(text)) {
        JsonNode parsed;
        try {
          parsed = STRICT.readTree(line);
        } catch (IOException error) {
          parsed = null;
        }
        responses.add(parsed == null || parsed.isMissingNode() ? F.nullNode() : parsed);
      }
      ObjectNode stdioResult = obj("handled", served, "responses", responses);
      out.set("mcp_stdio_async", stdioResult.deepCopy());
      out.set("mcp_stdio", stdioResult);
      invoke("handle.close", obj("handle", server));
      return out;
    });
  }

  /** Summarizes one stream event the way every runner reports it (the done event keeps its listed members only). */
  public static void onStreamEvent(AgentCallbackState state, JsonNode event) {
    String eventType = s(g(event, "event_type"));
    JsonNode rawData = g(event, "data");
    JsonNode data = rawData;
    if (eventType.equals("done") && rawData.isObject()) {
      ObjectNode filtered = F.objectNode();
      for (String key : new String[] {"content", "prompt_tokens", "completion_tokens", "reasoning_tokens", "total_tokens",
          "total_cost_usd", "cost_is_estimate", "cost_estimate_complete", "tool_calls_count", "data", "model_usages",
          "verification"}) {
        filtered.set(key, g(rawData, key));
      }
      synchronized (state) {
        JsonNode content = rawData.get("content");
        state.streamedContent = content != null && content.isTextual() ? content.asText() : null;
        state.streamMetrics = rawData.deepCopy();
      }
      data = filtered;
    }
    state.streamSummary.add(obj("event_type", eventType, "data", data));
  }

  /** The host policy decision of the policy cases: sanitize rewrites one ticket, everything else is allowed. */
  public static JsonNode onPolicyDecision(JsonNode req) {
    if (s(g(req, "action")).equals("sanitize")) {
      String payload = s(g(req, "payload"));
      String sanitized = payload.replace("ticket=ISH-7731", "ticket=[KEPT_ENGINE]");
      return obj("allowed", true, "sanitized_payload", sanitized);
    }
    return obj("allowed", true);
  }

  /** The host lifecycle hook: records the event and, per case kind, answers a changed context (null: no change). */
  public static JsonNode onLifecycle(AgentCallbackState state, JsonNode req) {
    String event = s(g(req, "event"));
    state.events.add(event);
    JsonNode ctx = g(req, "context").deepCopy();
    if (state.kind.equals("model_lifecycle") && event.equals("before_model") && (!req.has("chunk") || req.get("chunk").isNull())) {
      JsonNode input = ctx.isObject() ? ctx.get("input_payload") : null;
      if (input != null && input.isArray()) {
        ((ArrayNode) input).add(obj("role", "system", "content", arr(obj("type", "text", "text", "conformance-before-model"))));
      }
      return ctx;
    }
    if (state.kind.equals("model_lifecycle") && event.equals("after_model")) {
      JsonNode output = ctx.isObject() ? ctx.get("output_payload") : null;
      if (output != null && output.isObject()) {
        ((ObjectNode) output).put("content", "conformance-after-model");
      }
      return ctx;
    }
    if (state.kind.equals("tool_lifecycle") && event.equals("before_tool")) {
      JsonNode input = ctx.isObject() ? ctx.get("input_payload") : null;
      if (input != null && input.isObject()) {
        ((ObjectNode) input).put("value", "conformance-mutated");
      }
      return ctx;
    }
    if (state.kind.equals("tool_lifecycle") && event.equals("after_tool")) {
      if (ctx.isObject()) {
        ((ObjectNode) ctx).put("output_payload", "conformance-after-tool");
      }
      return ctx;
    }
    if (state.kind.equals("before_model_failure") && event.equals("before_model")) {
      state.callbackFailure = "conformance lifecycle failure";
      throw hostError("conformance lifecycle failure");
    }
    return F.nullNode();
  }

  /** The host model of the host-model cases: the first call asks for a tool, the next one answers. */
  public static JsonNode onModelCall(AgentCallbackState state, JsonNode req) {
    int callIndex;
    synchronized (state.hostModelRequests) {
      state.hostModelRequests.add(req.deepCopy());
      callIndex = state.hostModelRequests.size();
    }
    if (callIndex == 1) {
      return obj(
          "content", null,
          "tool_calls", arr(obj("id", "host-call-1", "name", "lookup", "arguments", obj("key", "parity"))),
          "prompt_tokens", 2,
          "completion_tokens", 1);
    }
    return obj(
        "content", "{\"answer\":\"host provider worked\"}",
        "tool_calls", arr(),
        "prompt_tokens", 3,
        "completion_tokens", 2);
  }

  /** Rust-owned host-subagent dispatch: Rust has already normalised the arguments, routed by name, and guarded
   * delegation; the host only runs the child it declared. A failure (Rust's `Err(String)`) is thrown as an
   * IshError without a code carrying the text. */
  public static String hostSubagentInvocation(AgentCallbackState state, JsonNode args) {
    synchronized (state.hostSubagentLock) {
      if (state.hostSubagentResults == null) {
        state.hostSubagentResults = F.objectNode();
      }
      ObjectNode results = state.hostSubagentResults;
      switch (state.kind) {
        case "host_subagent_normalized_arguments": {
          state.toolArguments.add(F.textNode(s(g(args, "prompt"))));
          results.set("subagent_name", g(args, "subagent_name"));
          results.set("prompt", g(args, "prompt"));
          results.set("context", g(args, "context"));
          results.set("delegation_depth", g(args, "delegation", "depth"));
          results.set("delegation_chain", g(args, "delegation", "chain"));
          return "host-child-result";
        }
        case "host_subagent_unknown_name": {
          JsonNode previous = g(results, "host_invocations");
          long count = (previous.canConvertToLong() && previous.isIntegralNumber() ? previous.asLong() : 0) + 1;
          results.put("host_invocations", count);
          return "host-child-result";
        }
        case "host_subagent_nested_depth": {
          JsonNode previous = g(results, "outer_invocations");
          long count = (previous.canConvertToLong() && previous.isIntegralNumber() ? previous.asLong() : 0) + 1;
          results.put("outer_invocations", count);
          ObjectNode nested = obj(
              "agent_name", "reviewer",
              "model", state.nestedModel == null ? null : state.nestedModel.deepCopy(),
              "system_prompt", "Follow the user instruction exactly.",
              "user_prompt", "nested",
              "delegation", g(args, "delegation").deepCopy());
          AgentCallbackState nestedState = new AgentCallbackState("nested", F.objectNode());
          try {
            callAgent(nested, false, false, false, false, nestedState);
          } catch (InvokeError error) {
            results.put("nested_error", error.message);
            results.set("nested_error_code", v(error.code));
          }
          return "nested run refused";
        }
        default:
          throw hostError("unexpected host subagent invocation for kind " + state.kind);
      }
    }
  }

  /** The text `args[key].as_str().unwrap_or_default()`. */
  private static String arg(JsonNode args, String key) {
    return s(g(args, key));
  }

  /** The host tools of the agent cases, answered by name. A failure (Rust's `Err(String)`) is thrown as an
   * IshError without a code carrying the text. */
  public static String toolCall(AgentCallbackState state, String name, JsonNode args) {
    switch (name) {
      case "__ish_host_subagent":
        return hostSubagentInvocation(state, args);
      case "review_document":
        state.toolArguments.add(F.textNode(arg(args, "case_id")));
        return "bundle-tool-result";
      case "lookup": {
        String key = arg(args, "key");
        state.toolArguments.add(F.textNode(key));
        return "value:" + key;
      }
      case "read_metrics":
        state.toolArguments.add(F.textNode("read_metrics"));
        return "CPU: 42%";
      case "write_metrics":
        state.toolArguments.add(F.textNode("write_metrics"));
        return "written";
      case "metadata_a":
      case "metadata_b": {
        String value = arg(args, "value");
        synchronized (state) {
          state.toolMetadataActive += 1;
          if (state.toolMetadataActive > state.toolMetadataMaxActive) {
            state.toolMetadataMaxActive = state.toolMetadataActive;
          }
        }
        state.toolMetadataArguments.add(value);
        try {
          Thread.sleep(100);
        } catch (InterruptedException error) {
          Thread.currentThread().interrupt();
        }
        synchronized (state) {
          state.toolMetadataActive = Math.max(0, state.toolMetadataActive - 1);
        }
        return "metadata:" + value;
      }
      case "flaky_query":
        state.toolArguments.add(F.textNode(arg(args, "query")));
        return "Not found";
      case "zip_pairs":
      case "cartesian_pairs":
      case "invalid_pairs": {
        String pair = arg(args, "left") + "/" + arg(args, "right");
        state.toolArguments.add(F.textNode(pair));
        return "pair:" + pair;
      }
      case "failing_lookup":
        state.toolArguments.add(F.textNode(arg(args, "value")));
        state.toolFailureId = 1L;
        throw hostError("conformance tool failure");
      case "batch_lookup": {
        String items = arg(args, "items");
        state.toolArguments.add(F.textNode(items));
        return "lookup:" + items;
      }
      case "echo": {
        if (state.kind.equals("tool_number_kinds")) {
          state.toolArguments.add(numberKinds(args));
          return "numbers observed";
        }
        JsonNode value = g(args, "value");
        // serde_json renders objects with sorted keys
        String rendered = value.isTextual() ? value.asText() : canonicalJson(value).toString();
        state.toolArguments.add(F.textNode(rendered));
        if (state.kind.equals("sovereign_secret_masking")) {
          return "password=\"" + rendered + "\"";
        }
        return "received:" + rendered;
      }
      default:
        if (name.equals("task") && state.kind.equals("host_subagent_callback")) {
          JsonNode norm;
          try {
            norm = invoke("subagent.task.normalize", obj("arguments", args));
          } catch (InvokeError error) {
            throw hostError(error.message);
          }
          String subagentName = s(g(norm, "subagent_name"));
          String prompt = s(g(norm, "prompt"));
          if (!subagentName.equals("reviewer")) {
            return "Error: Unknown subagent '" + subagentName + "'. Available: reviewer";
          }
          state.toolArguments.add(F.textNode(prompt));
          return "host-child-result";
        }
        throw hostError("Unknown host tool '" + name + "'");
    }
  }

  /** Runs one agent request through the SDK: the host tools and host subagents the request lists become handlers
   * (the SDK composes the registered tools), the hooks given become the lifecycle, model and policy handlers. */
  public static JsonNode callAgent(JsonNode request, boolean stream, boolean hasPolicy, boolean hasLifecycle, boolean hasHostModel,
      AgentCallbackState state) {
    // A tool descriptor with no callable at all cannot be built from the typed `HostTool`, which always pairs
    // one with its handler; this probe sends the request as it is and Rust refuses it.
    if (state.kind.equals("host_tool_unregistered")) {
      return Host.runAgent(Host.definition(request), new AgentHandlers(), null);
    }
    JsonNode copy = Host.definition(request);
    ToolHandler tool = toolHandler((name, args) -> F.textNode(toolCall(state, name, args)));
    ToolHandler subagent = toolHandler((name, args) -> F.textNode(hostSubagentInvocation(state, args)));
    AgentHandlers given = Host.handlers(null,
        hasLifecycle ? Host.lifecycleHandler(req -> onLifecycle(state, req)) : null,
        hasHostModel ? Host.modelHandler(req -> onModelCall(state, req)) : null,
        hasPolicy ? Host.policyHandler(Probes::onPolicyDecision) : null);
    AgentHandlers handlers = copy instanceof ObjectNode object
        ? sdk(() -> Host.hostPrimitives(object, given, new ArrayList<>(), new ArrayList<>(), tool, subagent))
        : given;
    try {
      if (stream) {
        return Host.streamAgent(copy, handlers, null, event -> onStreamEvent(state, event));
      }
      return state.kind.equals("tool_metadata_batch") ? Host.runAgentAsync(copy, handlers, new Cancellation()) : Host.runAgent(copy, handlers, null);
    } catch (IshError error) {
      InvokeError failure = InvokeError.from(error);
      String message = state.takeCallbackFailure();
      if (message != null) {
        return rethrow(new InvokeError(message, failure.code, failure.details, failure.cause));
      }
      throw failure;
    }
  }

  private static <T> T rethrow(InvokeError error) {
    throw error;
  }

  public static String assembleAgentPrompt(String baseInstructions, List<Map.Entry<String, String>> subagents, String contextBlock) {
    ArrayNode sa = F.arrayNode();
    for (Map.Entry<String, String> entry : subagents) {
      sa.add(obj("name", entry.getKey(), "description", entry.getValue()));
    }
    ObjectNode request = obj(
        "base_instructions", baseInstructions,
        "subagents", sa,
        "context_projections", arr());
    if (contextBlock != null) {
      request.put("context_block", contextBlock);
    }
    JsonNode res = invoke("prompt.assemble", request);
    return s(g(res, "prompt"));
  }

  public static void copyAgentFields(JsonNode testCase, ObjectNode req) {
    for (String key : new String[] {
        "max_turns", "timeout", "context_window_tokens", "max_unfolded_calls", "tool_errors", "max_depth",
        "pass_by_reference", "initial_source_data",
        "inherited_source_data", "max_total_tokens", "max_cost_usd", "guardrails", "on_budget_exceeded",
        "structured_output_schema", "structured_output_retries", "max_artifact_retries",
        "enable_circuit_breaker",
        "resolve_source_data_in_rust", "skip_rust_deref", "preset", "prompt_cost_per_million_tokens",
        "completion_cost_per_million_tokens", "cost_rate_provenance", "cached_prompt_cost_per_million_tokens",
        "cache_write_cost_per_million_tokens", "sanitize_literal_arguments", "known_secrets", "sovereign"}) {
      JsonNode value = testCase.get(key);
      // Rust's typed request omits these two members when they are false.
      boolean falseFlag = key.equals("skip_rust_deref") && value != null && value.isBoolean() && !value.asBoolean();
      if (value != null && !value.isNull() && !falseFlag) {
        req.set(key, value.deepCopy());
      }
    }
    JsonNode options = testCase.get("agent_options");
    if (options != null && options.isObject()) {
      options.fields().forEachRemaining(entry -> {
        if (!entry.getValue().isNull()) {
          req.set(entry.getKey(), entry.getValue().deepCopy());
        }
      });
    }
  }

  public static ObjectNode normalizeProviderEntry(JsonNode provider, String mockUrl) {
    ObjectNode obj = provider != null && provider.isObject() ? ((ObjectNode) provider).deepCopy() : F.objectNode();
    JsonNode name = obj.remove("name");
    if (name != null && !obj.has("model")) {
      obj.set("model", name);
    }
    obj.put("base_url", mockUrl);
    obj.put("api_key", "conformance-test-key");
    return obj;
  }

  private static SubagentDefinition subagentDefinitionOf(JsonNode item) {
    SubagentDefinition def = new SubagentDefinition();
    if (item.hasNonNull("name")) {
      def.withName(item.get("name").asText());
    }
    if (item.hasNonNull("description")) {
      def.withDescription(item.get("description").asText());
    }
    if (item.hasNonNull("instructions")) {
      def.withInstructions(item.get("instructions").asText());
    }
    if (item.hasNonNull("model")) {
      def.withModel(Host.typed(ModelConfig.class, item.get("model")));
    }
    if (item.hasNonNull("tools")) {
      List<String> tools = new ArrayList<>();
      item.get("tools").forEach(t -> tools.add(t.asText()));
      def.withTools(tools);
    }
    if (item.hasNonNull("max_turns")) {
      def.withMaxTurns(item.get("max_turns").asLong());
    }
    if (item.hasNonNull("max_depth")) {
      def.withMaxDepth(item.get("max_depth").asLong());
    }
    if (item.hasNonNull("pass_by_reference")) {
      def.withPassByReference(item.get("pass_by_reference").asBoolean());
    }
    if (item.hasNonNull("return_direct")) {
      def.withReturnDirect(item.get("return_direct").asBoolean());
    }
    if (item.hasNonNull("subagents")) {
      List<Object> children = new ArrayList<>();
      item.get("subagents").forEach(child -> children.add(subagentDefinitionOf(child)));
      def.withSubagents(children);
    }
    return def;
  }

  /** The case's `subagent_definitions` (the one source of the children Rust runs itself), with the mock model's address filled in. */
  public static List<SubagentDefinition> buildSubagents(JsonNode testCase, String mockUrl) {
    JsonNode definitions = testCase.get("subagent_definitions");
    List<SubagentDefinition> out = new ArrayList<>();
    if (definitions == null || !definitions.isArray()) {
      return out;
    }
    try {
      JsonNode filled = new com.fasterxml.jackson.databind.ObjectMapper().readTree(definitions.toString().replace("$env:ISH_CONFORMANCE_MOCK_URL", mockUrl));
      filled.forEach(item -> out.add(subagentDefinitionOf(item)));
    } catch (java.io.IOException error) {
      throw new IllegalStateException(error);
    }
    return out;
  }

  // ---- operation sequence ---------------------------------------------------------------------------------------

  private static JsonNode step(JsonNode found, String part) {
    if (found.isArray()) {
      try {
        int index = Integer.parseInt(part);
        JsonNode item = index >= 0 ? found.get(index) : null;
        return item == null ? F.nullNode() : item;
      } catch (NumberFormatException error) {
        return F.nullNode();
      }
    }
    JsonNode item = found.isObject() ? found.get(part) : null;
    return item == null ? F.nullNode() : item;
  }

  /** Resolves operation_sequence placeholders: "$ref:key.path" is an earlier step's answer, "$case:field/suffix" a
   * case field and "$env:NAME/suffix" an environment variable. */
  public static JsonNode sequenceRef(JsonNode value, ObjectNode results, JsonNode testCase) {
    if (value == null) {
      return F.nullNode();
    }
    if (value.isTextual()) {
      String text = value.asText();
      if (text.startsWith("$ref:")) {
        String[] parts = text.substring(5).split("\\.", -1);
        JsonNode found = results.get(parts[0]);
        found = found == null ? F.nullNode() : found.deepCopy();
        for (int index = 1; index < parts.length; index++) {
          found = step(found, parts[index]);
        }
        return found;
      }
      if (text.startsWith("$case:") || text.startsWith("$env:")) {
        String rest = text.substring(text.indexOf(':') + 1);
        int slash = rest.indexOf('/');
        String name = slash < 0 ? rest : rest.substring(0, slash);
        String suffix = slash < 0 ? "" : rest.substring(slash);
        String base = text.startsWith("$case:") ? s(g(testCase, name)) : envStr(name);
        return F.textNode(base + suffix);
      }
      return value.deepCopy();
    }
    if (value.isArray()) {
      ArrayNode out = F.arrayNode();
      value.forEach(item -> out.add(sequenceRef(item, results, testCase)));
      return out;
    }
    if (value.isObject()) {
      ObjectNode out = F.objectNode();
      value.fields().forEachRemaining(entry -> out.set(entry.getKey(), sequenceRef(entry.getValue(), results, testCase)));
      return out;
    }
    return value.deepCopy();
  }

  public static JsonNode sequenceField(JsonNode value, String path) {
    JsonNode found = value == null ? F.nullNode() : value.deepCopy();
    for (String part : path.split("\\.", -1)) {
      if (!found.isArray() && !found.isObject()) {
        return F.nullNode();
      }
      found = step(found, part);
    }
    return found;
  }

  /** An `open_async_fleet` step: opens an async delegation fleet whose host subagents answer `echo` ("done: <prompt>")
   * or fail (`fail`); the later steps address it by its handle. */
  private static Over openSequenceFleet(JsonNode spec) {
    Map<String, ToolHandler> handlers = new TreeMap<>();
    JsonNode named = spec.get("handlers");
    if (named != null && named.isObject()) {
      named.fields().forEachRemaining(entry -> handlers.put(
          entry.getKey(),
          "echo".equals(entry.getValue().asText())
              ? toolHandler((name, args) -> F.textNode("done: " + s(g(args, "prompt"))))
              : toolHandler((name, args) -> {
                throw new IllegalStateException("subagent failed");
              })));
    }
    return Host.openAsyncFleet(Host.toJson(Host.typed(AsyncJobsOpenFleetRequest.class, obj())), handlers);
  }

  /** A note in Rust's ABI trace around the tries of a `poll_seconds` step: how many there are depends on the machine's speed
   * (operation_exercise.py counts them as one call). */
  private static void markPoll(String mark, ObjectNode note) {
    String path = System.getenv("ISH_ABI_TRACE_FILE");
    if (path == null) {
      return;
    }
    try {
      Files.writeString(Path.of(path), mark + "\t" + note + "\n", StandardOpenOption.CREATE, StandardOpenOption.APPEND);
    } catch (IOException error) {
      throw new UncheckedIOException(error);
    }
  }

  /** Sends a payload the typed request cannot hold as Python's runner sends it: a run is layered by Rust, composed with the
   * descriptors it holds and run through the completion entry point. */
  private static JsonNode asWritten(String operation, JsonNode payload) {
    if (!operation.equals("agent.run")) {
      return Host.invokeRaw(operation, payload);
    }
    try {
      if (!(payload instanceof ObjectNode)) {
        return Raw.refusedAsRequest(payload);
      }
      return Raw.runAgentRaw(AsRun.expressible(payload) ? AsRun.members(payload) : payload, new AgentHandlers(), null);
    } catch (io.github.ishharness.errors.IshError error) {
      throw Host.InvokeError.from(error);
    }
  }

  /** Calls each operation_sequence step through the ABI and records its answer. `expect_error` true records the error
   * message; a string records `error_contains` when the message contains it. `fields` records only those dotted
   * paths; `record: false` keeps a step for later `$ref`s. An `open_async_fleet` step opens a fleet over host
   * subagents (see openSequenceFleet) and answers its handle. */
  public static JsonNode runOperationSequence(JsonNode testCase) {
    JsonNode steps = testCase.get("operation_sequence");
    if (steps == null || !steps.isArray()) {
      return F.nullNode();
    }
    ObjectNode results = F.objectNode();
    ObjectNode recorded = F.objectNode();
    List<Over> opened = new ArrayList<>();
    try {
    for (JsonNode step : steps) {
      String key = s(g(step, "key"));
      if (step.get("open_async_fleet") != null) {
        Over fleet = openSequenceFleet(step.get("open_async_fleet"));
        opened.add(fleet);
        ObjectNode answer = obj("handle", fleet.handleId());
        results.set(key, answer);
        JsonNode fleetRecord = step.get("record");
        if (!(fleetRecord != null && fleetRecord.isBoolean() && !fleetRecord.asBoolean())) {
          recorded.set(key, answer.deepCopy());
        }
        continue;
      }
      JsonNode custom;
      try {
        custom = HandlerSteps.run(step);
      } catch (RuntimeException failed) {
        throw failed;
      } catch (Exception failed) {
        throw new IllegalStateException(failed);
      }
      if (custom != null) {
        JsonNode customRecord = step.get("record");
        if (!(customRecord != null && customRecord.isBoolean() && !customRecord.asBoolean())) {
          ObjectNode shown = F.objectNode();
          JsonNode picks = step.get("fields");
          if (picks != null && picks.isArray()) {
            picks.forEach(field -> shown.set(field.asText(), custom.get(field.asText())));
            recorded.set(key, shown);
          } else {
            recorded.set(key, custom.deepCopy());
          }
        }
        results.set(key, custom);
        continue;
      }
      if (step.get("mock_signal") != null) {
        // `mock_signal`: tells the mock that this point was reached (a scripted answer with `wait_for_signal` waits for it).
        Coverage021.signal(step.get("mock_signal").asText());
        results.set(key, obj());
        continue;
      }
      if (step.get("socket_exchange") != null) {
        // `socket_exchange`: {port, request, held}: `held` idle connections are opened first, then the raw request is sent on a
        // new one and the answer read until the server closes it. A `request` that is a list is its parts joined (so a part can
        // be a `$ref`); a `body`, a list of parts too, follows it after its Content-Length and the empty line. With `contains`, the answer is which of those texts the response holds.
        JsonNode exchange = sequenceRef(step.get("socket_exchange"), results, testCase);
        long exchangePort = exchange.path("port").asLong(0);
        java.util.List<java.net.Socket> held = Sockets.heldConnections(exchangePort, exchange.get("held"));
        ObjectNode answer;
        try {
          StringBuilder named = new StringBuilder(exchange.path("request").asText(""));
          if (exchange.path("request").isArray()) {
            exchange.path("request").forEach(part -> named.append(part.asText("")));
          }
          // `fill`: what an earlier step answered (a session id), put where the request names it.
          String filled = named.toString();
          for (var fills = exchange.path("fill").fields(); fills.hasNext(); ) {
            var fill = fills.next();
            filled = filled.replace(fill.getKey(), fill.getValue().asText(""));
          }
          StringBuilder request = new StringBuilder(filled);
          if (exchange.path("body").isArray()) {
            StringBuilder body = new StringBuilder();
            exchange.path("body").forEach(part -> body.append(part.asText("")));
            request.append("Content-Length: ").append(Sockets.latin1(body.toString()).length).append("\r\n\r\n").append(body);
          }
          String response = Sockets.socketExchange(exchangePort, Sockets.latin1(request.toString()));
          if (exchange.path("contains").isArray()) {
            answer = obj();
            var found = answer.putArray("contains");
            for (JsonNode text : exchange.path("contains")) {
              if (response.contains(text.asText())) {
                found.add(text);
              }
            }
          } else {
            answer = obj("response", response);
          }
        } finally {
          Sockets.closeAll(held);
        }
        results.set(key, answer);
        JsonNode exchangeRecord = step.get("record");
        if (!(exchangeRecord != null && exchangeRecord.isBoolean() && !exchangeRecord.asBoolean())) {
          recorded.set(key, answer.deepCopy());
        }
        continue;
      }
      String operation = s(g(step, "operation"));
      JsonNode payload = sequenceRef(step.has("payload") ? step.get("payload") : obj(), results, testCase);
      JsonNode expect = step.get("expect_error");
      if (expect != null && (expect.isNull() || (expect.isBoolean() && !expect.asBoolean()))) {
        expect = null;
      }
      // A run the typed request does not surely hold goes as written, as in Python's runner.
      boolean isRun = operation.equals("agent.run") && !step.path("raw").asBoolean(false);
      boolean untyped = isRun && !AsRun.held(payload);
      JsonNode typed = isRun && payload.isObject() ? AsRun.members(payload) : payload;
      JsonNode value;
      InvokeError error = null;
      JsonNode answer = null;
      // `poll_seconds`: an outcome that does not match the step's expectation yet is tried again every 20 ms until that many seconds have passed.
      long deadline = System.nanoTime() + (long) (step.path("poll_seconds").asDouble(0) * 1e9);
      boolean polls = step.path("poll_seconds").asDouble(0) > 0;
      if (polls) {
        markPoll("~poll", obj("step", key));
      }
      while (true) {
        error = null;
        answer = null;
        try {
          answer = untyped ? asWritten(operation, payload)
              : step.path("raw").asBoolean(false) ? Host.invokeRaw(operation, payload) : Host.invoke(operation, typed, expect != null);
        } catch (InvokeError failed) {
          error = failed;
        }
        // The typed request cannot hold a value a case is about: Rust is asked with the payload as written.
        if ((isRun || expect != null || step.has("as_written_if_unholdable")) && error != null && error.unholdable) {
          try {
            error = null;
            answer = asWritten(operation, payload);
          } catch (InvokeError failed) {
            error = failed;
          }
        }
        if ((error == null) == (expect == null) || System.nanoTime() >= deadline) {
          break;
        }
        try {
          Thread.sleep(20);
        } catch (InterruptedException interrupted) {
          Thread.currentThread().interrupt();
          break;
        }
      }
      if (polls) {
        ObjectNode note = obj("step", key);
        note.put("answered", (error == null) == (expect == null));
        markPoll("~polled", note);
      }
      if (error == null) {
        if (expect != null) {
          throw new InvokeError(key + ": " + operation + " succeeded but an error was expected");
        }
        value = answer;
      } else {
        if (expect == null) {
          throw error;
        }
        ObjectNode shown = expect.isTextual() && error.message.contains(expect.asText())
            ? obj("error_contains", expect.asText())
            : obj("error", error.message);
        shown.set("code", v(error.code));
        shown.put("error_type", UErrors.errorType(error.code));
        // `fields` of a failed step names members of the error's details, as `details.<path>`.
        for (JsonNode field : step.path("fields")) {
          JsonNode found = sequenceField(obj("details", error.details), field.asText());
          if (found != null && !found.isNull()) {
            shown.set(field.asText(), found);
          }
        }
        value = shown;
      }
      JsonNode record = step.get("record");
      if (!(record != null && record.isBoolean() && !record.asBoolean())) {
        JsonNode fields = step.get("fields");
        if (fields != null && fields.isArray() && expect == null) {
          ObjectNode shown = F.objectNode();
          for (JsonNode field : fields) {
            if (field.isTextual()) {
              JsonNode found = sequenceField(value, field.asText());
              if (found != null && !found.isNull()) {
                shown.set(field.asText(), found);
              }
            }
          }
          recorded.set(key, shown);
        } else {
          recorded.set(key, value.deepCopy());
        }
      }
      results.set(key, value);
    }
    } finally {
      for (Over fleet : opened) {
        fleet.close();
      }
    }
    return recorded;
  }

  /** Each number of a tool's arguments as the kind the SDK gave the host: "integer" or "float". */
  static JsonNode numberKinds(JsonNode value) {
    if (value.isObject()) {
      ObjectNode kinds = F.objectNode();
      value.fields().forEachRemaining(entry -> kinds.set(entry.getKey(), numberKinds(entry.getValue())));
      return kinds;
    }
    if (value.isArray()) {
      com.fasterxml.jackson.databind.node.ArrayNode kinds = F.arrayNode();
      value.forEach(item -> kinds.add(numberKinds(item)));
      return kinds;
    }
    if (value.isNumber()) {
      return F.textNode(value.isFloatingPointNumber() ? "float" : "integer:" + value.bigIntegerValue());
    }
    return value;
  }
}
