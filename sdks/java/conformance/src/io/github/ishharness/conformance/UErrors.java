package io.github.ishharness.conformance;

import io.github.ishharness.*;
import io.github.ishharness.errors.*;
import io.github.ishharness.types.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.NullNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.io.IOException;
import java.math.BigInteger;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.*;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;

/** The Java runner's probes of the error, streaming and cancellation contract (u-errors): each returns the
 * `<kind>_results` value of its case kind. They drive Rust through the SDK's agent calls with a scripted host model and
 * host tool, so they need no mock server. Mirrors sdks/conformance/rust/src/uerrors.rs. */
public final class UErrors {
  private UErrors() {}

  private static final String CATALOGUE_PATH = "crates/ish-core/schemas/error-codes.json";
  private static JsonNode catalogue;

  /** The error catalogue of the repository (Rust bakes the same file into its runner). */
  private static synchronized JsonNode catalogue() {
    if (catalogue != null) {
      return catalogue;
    }
    List<Path> starts = new ArrayList<>();
    try {
      starts.add(Paths.get(UErrors.class.getProtectionDomain().getCodeSource().getLocation().toURI()).toAbsolutePath());
    } catch (Exception ignored) {
      // no code source: the working directory is searched instead
    }
    starts.add(Paths.get(System.getProperty("user.dir")).toAbsolutePath());
    for (Path start : starts) {
      for (Path dir = start; dir != null; dir = dir.getParent()) {
        Path file = dir.resolve(CATALOGUE_PATH);
        if (Files.isRegularFile(file)) {
          try {
            catalogue = Host.MAPPER.readTree(file.toFile());
            return catalogue;
          } catch (IOException error) {
            throw new IllegalStateException("error-codes.json: " + error.getMessage(), error);
          }
        }
      }
    }
    throw new IllegalStateException("error-codes.json not found above " + starts);
  }

  /** The catalogue type of an error code (the SDK error class without its suffix); `IshError` (the base error) for no
   * code or an uncatalogued one. */
  public static String errorType(String code) {
    if (code == null) {
      return "IshError";
    }
    JsonNode type = catalogue().path("codes").path(code).path("type");
    return type.isTextual() ? type.asText() : "IshError";
  }

  /** `value[k1][k2]...` with Rust's indexing: a missing member or a non-container is null. */
  static JsonNode at(JsonNode value, Object... path) {
    JsonNode node = value == null ? NullNode.getInstance() : value;
    for (Object key : path) {
      JsonNode next = key instanceof Integer index ? (node.isArray() ? node.get(index) : null) : (node.isObject() ? node.get((String) key) : null);
      node = next == null ? NullNode.getInstance() : next;
    }
    return node;
  }

  private static String envelopeCode(JsonNode envelope) {
    JsonNode code = envelope.get("code");
    return code != null && code.isTextual() ? code.asText() : null;
  }

  /** The host tool of a probe: its arguments and its own cancellation in, the answer or the host error out. */
  @FunctionalInterface
  interface ToolFn {
    String apply(JsonNode arguments, Cancellation cancel) throws Exception;
  }

  /** A scripted host model and one host tool. */
  static final class Probe {
    final Deque<JsonNode> script;
    final AtomicInteger modelCalls = new AtomicInteger();
    final ToolFn tool;

    Probe(List<JsonNode> script, ToolFn tool) {
      this.script = new ArrayDeque<>(script);
      this.tool = tool;
    }

    synchronized JsonNode next() {
      JsonNode response = script.pollFirst();
      return response != null ? response : Host.F.objectNode().put("content", "done");
    }
  }

  static List<JsonNode> toolCallScript(String tool) {
    ObjectNode first = Host.F.objectNode();
    ObjectNode call = first.putArray("tool_calls").addObject();
    call.put("id", "call_1").put("name", tool);
    call.putObject("arguments").put("value", "x");
    return List.of(first, Host.F.objectNode().put("content", "done"));
  }

  static ObjectNode toolRequest(String tool) {
    ObjectNode request = Host.F.objectNode().put("user_prompt", "go");
    ObjectNode descriptor = request.putArray("tools").addObject();
    descriptor.put("name", tool).put("description", "probe tool");
    ObjectNode parameters = descriptor.putObject("parameters").put("type", "object");
    parameters.putObject("properties").putObject("value").put("type", "string");
    return request;
  }

  /** The handlers of a probe's run (the request's host tools moved into them). */
  private static AgentHandlers probeHandlers(Probe probe, ObjectNode request) {
    return probeHandlers(probe, request, "", null);
  }

  /** The handlers of a probe's run: the probe's model, with the handler named by `via` ("model", "lifecycle" or "stream") replaced by `failing`; "policy" adds a failing policy, asked about the tool call's literal argument. */
  static AgentHandlers probeHandlers(Probe probe, ObjectNode request, String via, java.util.function.Supplier<RuntimeException> failing) {
    ToolHandler tool = ToolHandler.blocking((name, arguments, cancel) -> Host.F.textNode(probe.tool.apply(arguments, cancel)));
    ModelHandler model = "model".equals(via) ? Host.modelHandler(ignored -> {
      throw failing.get();
    }) : Host.modelHandler(ignored -> {
      probe.modelCalls.incrementAndGet();
      return probe.next();
    });
    LifecycleHandler lifecycle = "lifecycle".equals(via) ? Host.lifecycleHandler(ignored -> {
      throw failing.get();
    }) : null;
    StreamHandler stream = "stream".equals(via) ? StreamHandler.blocking((event, cancel) -> {
      throw failing.get();
    }) : null;
    PolicyDecisionHandler policy = "policy".equals(via) ? Host.policyHandler(ignored -> {
      throw failing.get();
    }) : null;
    if (policy != null) {
      request.put("sanitize_literal_arguments", true);
    }
    return Host.hostPrimitives(request, Host.handlers(stream, lifecycle, model, policy), new ArrayList<>(), new ArrayList<>(), tool, tool);
  }

  /** Run `request` with the probe's model and tool; the SDK error of a failed run is raised. */
  private static JsonNode runRaw(Probe probe, JsonNode request, Cancellation cancel) {
    ObjectNode copy = (ObjectNode) request.deepCopy();
    AgentHandlers handlers = probeHandlers(probe, copy);
    return Host.runAgent(copy, handlers, cancel);
  }

  /** The error envelope or `{"ok": true, ...}` of a run. */
  private static ObjectNode run(Probe probe, JsonNode request, Cancellation cancel) {
    return Host.envelope(() -> runRaw(probe, request, cancel));
  }

  private static ObjectNode call(String op, JsonNode payload) {
    return Host.callEnvelope(op, payload);
  }

  private static ObjectNode obj() {
    return Host.F.objectNode();
  }

  /** The typed details of a raised ApprovalRequired error as the probes compare them across SDKs. */
  private static JsonNode approvalDetails(IshError error) {
    return java.util.Optional.ofNullable(error).filter(ApprovalRequiredError.class::isInstance).map(ApprovalRequiredError.class::cast)
        .map(ApprovalRequiredError::getDetails)
        .<JsonNode>map(details -> {
          ObjectNode out = obj();
          out.put("reason", details.getReason());
          out.put("snapshot_id_present", details.getSnapshotId() != null && !details.getSnapshotId().isEmpty());
          out.set("action", Optional.ofNullable(details.getAction()).<JsonNode>map(action -> {
            ObjectNode shown = obj();
            shown.put("name", action.getName());
            shown.set("id", Optional.ofNullable(action.getId()).<JsonNode>map(Host.F::textNode).orElse(Host.F.nullNode()));
            shown.set("arguments", action.getArguments());
            return shown;
          }).orElse(Host.F.nullNode()));
          out.set("spent", Optional.ofNullable(details.getSpent()).<JsonNode>map(spent -> {
            ObjectNode shown = obj();
            shown.put("turns", spent.getTurns());
            shown.put("tool_calls", spent.getToolCalls());
            return shown;
          }).orElse(Host.F.nullNode()));
          return out;
        }).orElse(Host.F.nullNode());
  }

  /** `host_tool_approval`: a host tool raises the SDK's ApprovalRequired error with details `{reason: "needs sign-off"}`; the typed
   * details of that error and of the error of a run paused by Rust's own approval gate decode alike. */
  public static JsonNode hostToolApproval() {
    ToolFn ship = (arguments, cancel) -> {
      throw new ApprovalRequiredError("Approval required: needs sign-off", new ApprovalRequiredDetails().withReason("needs sign-off"));
    };
    Probe probe = new Probe(toolCallScript("ship"), ship);
    IshError[] failure = {null};
    ObjectNode envelope = Host.envelope(() -> {
      try {
        return runRaw(probe, toolRequest("ship"), null);
      } catch (IshError error) {
        failure[0] = error;
        throw error;
      }
    });
    boolean caused = failure[0] != null && failure[0].getCause() != null;
    ObjectNode pausedRequest = toolRequest("ship");
    ((ObjectNode) pausedRequest.get("tools").get(0)).put("requires_approval", true);
    IshError[] paused = {null};
    Host.envelope(() -> {
      try {
        return runRaw(new Probe(toolCallScript("ship"), ship), pausedRequest, null);
      } catch (IshError error) {
        paused[0] = error;
        throw error;
      }
    });
    ToolFn unreadable = (arguments, cancel) -> {
      RunSpent spent = new RunSpent().withTurns(1L).withToolCalls(1L).withPromptTokens(0L).withCompletionTokens(0L)
          .withReasoningTokens(0L).withCostUsd(-1.0).withCostEstimateComplete(true).withDurationMs(0.0);
      throw new ApprovalRequiredError("Approval required: needs sign-off", new ApprovalRequiredDetails().withReason("needs sign-off").withSpent(spent));
    };
    // a resume claim settled as `failed` ends `uncertain`. The claim is of an earlier pause, held while this
    // run is made: Rust does not tie the two, so this shows the outcome a host may give, not one Rust chose
    JsonNode store = at(at(call("persistence.create", obj().put("mode", "memory")), "data"), "handle");
    ObjectNode snapshot = obj().put("snapshot_id", "snap_unreadable").put("trace_id", "tr_unreadable").put("status", "pending_approval")
        .put("step_index", 0).put("history_json", "[]").put("pending_actions_json", "[{\"id\":\"call_1\",\"name\":\"ship\",\"arguments\":{}}]");
    ObjectNode save = obj().<ObjectNode>set("handle", store).put("snapshot_id", "snap_unreadable");
    save.set("payload", snapshot);
    call("persistence.snapshot.save", save);
    ObjectNode begin = obj().<ObjectNode>set("persistence_handle", store).put("snapshot_id", "snap_unreadable").put("approved", true);
    JsonNode session = at(at(call("approval.resume.session.begin", begin), "data"), "handle");
    Probe refusing = new Probe(toolCallScript("ship"), unreadable);
    ObjectNode refused = Host.envelope(() -> runRaw(refusing, toolRequest("ship"), null));
    ObjectNode out = obj();
    JsonNode settled = call("approval.resume.session.settle", obj().<ObjectNode>set("handle", session).put("outcome", "failed"));
    JsonNode claim = call("persistence.snapshot.get_resume_claim", obj().<ObjectNode>set("handle", store).put("snapshot_id", "snap_unreadable"));
    call("handle.close", obj().set("handle", session));
    call("handle.close", obj().set("handle", store));
    out.put("error_type", errorType(envelopeCode(envelope)));
    out.set("code", at(envelope, "code"));
    out.set("message", at(envelope, "error"));
    out.put("cause_is_original", caused);
    out.set("unreadable_spent", obj().<ObjectNode>set("code", at(refused, "code")).put("names_member", String.valueOf(at(refused, "error")).contains("`spent`")).put("model_calls", refusing.modelCalls.get())
        .<ObjectNode>set("settled_status", at(at(settled, "data"), "status")).set("claim_status", at(at(at(claim, "data"), "claim"), "status")));
    ObjectNode typed = obj();
    typed.set("host_raised", approvalDetails(failure[0]));
    typed.set("runner_paused", approvalDetails(paused[0]));
    out.set("typed_details", typed);
    return out;
  }

  /** `tool_errors` raise mode: `{raised, original: false, cause_is_original, error_type}` from the run's error
   * (`original` is false in every SDK: the caller gets the typed error, whose cause is the host error). */
  public static JsonNode toolErrorResults(boolean raised, Long named, Long raisedCallbackId, String code) {
    ObjectNode out = obj();
    if (!raised) {
      out.put("raised", false).put("original", false).put("cause_is_original", false).putNull("error_type");
      return out;
    }
    out.put("raised", true).put("original", false).put("cause_is_original", named != null && named.equals(raisedCallbackId));
    out.put("error_type", errorType(code));
    return out;
  }

  private static Raw.RunnerStream streamRequest(Probe probe) {
    return streamRequest(probe, "", null);
  }

  /** An agent stream over the probe; `via` "model" makes the host model fail with `failing`. */
  static Raw.RunnerStream streamRequest(Probe probe, String via, java.util.function.Supplier<RuntimeException> failing) {
    ObjectNode request = toolRequest("lookup");
    AgentHandlers handlers = probeHandlers(probe, request, via, failing);
    return Host.openStream(request, handlers, null);
  }

  static void sleep(long millis) {
    try {
      Thread.sleep(millis);
    } catch (InterruptedException interrupted) {
      Thread.currentThread().interrupt();
    }
  }

  /** `stream_pull`: a streamed run with one tool call starts at the first pull; an early stop closes the stream and the
   * run ends without an error raised. */
  public static JsonNode streamPull() {
    Probe probe = new Probe(toolCallScript("lookup"), (arguments, cancel) -> "found");
    Raw.RunnerStream stream = streamRequest(probe);
    sleep(100);
    int modelCallsBeforeFirstPull = probe.modelCalls.get();
    ArrayNode eventTypes = Host.F.arrayNode();
    while (true) {
      Optional<StreamEvent> event;
      try {
        event = stream.next();
      } catch (IshError error) {
        break;
      }
      if (event.isEmpty()) {
        break;
      }
      eventTypes.add(event.get().getEventType());
    }
    int eventsAfterEnd = stream.loop(); // a loop over an ended stream has nothing left
    try {
      stream.result();
    } catch (IshError ignored) {
      // the outcome is not read
    }
    try {
      stream.close();
    } catch (IshError ignored) {
      // closing only releases the handle
    }

    // Early stop after the first event: later calls on a closed stream fail with Rust's `stream_closed`.
    Probe slow = new Probe(toolCallScript("lookup"), (arguments, cancel) -> {
      Thread.sleep(200);
      return "slow";
    });
    Raw.RunnerStream early = streamRequest(slow);
    int eventsSeen;
    try {
      eventsSeen = early.next().isPresent() ? 1 : 0;
    } catch (IshError error) {
      eventsSeen = 0;
    }
    boolean closed;
    try {
      early.close();
      closed = true;
    } catch (IshError failure) {
      closed = false;
    }
    String nextAfterClose = null;
    try {
      early.next();
    } catch (IshError failure) {
      nextAfterClose = failure.getCode();
    }
    String resultAfterClose = null;
    try {
      early.result();
    } catch (IshError failure) {
      resultAfterClose = failure.getCode();
    }
    String loopAfterClose = null;
    try {
      early.loop();
    } catch (IshError failure) {
      loopAfterClose = failure.getCode();
    }
    // Opening does not start the run: a close before any pull never does; a result() before any pull never does; the first pull does.
    Probe lazyProbe = new Probe(toolCallScript("lookup"), (arguments, cancel) -> "found");
    Raw.RunnerStream lazy = streamRequest(lazyProbe);
    lazy.close();
    sleep(200);
    int modelCallsAfterCloseBeforePull = lazyProbe.modelCalls.get();
    lazyProbe = new Probe(toolCallScript("lookup"), (arguments, cancel) -> "found");
    lazy = streamRequest(lazyProbe);
    sleep(100);
    int modelCallsBeforeResult = lazyProbe.modelCalls.get();
    // result() before the end fails with stream_not_finished (it never returns an empty value); the observation is that it
    // answers no result and does not start the run.
    String resultBeforePull;
    try {
      lazy.result();
      resultBeforePull = "unexpected";
    } catch (IshError error) {
      if (!"stream_not_finished".equals(error.getCode())) {
        throw error;
      }
      resultBeforePull = error.getCode();
    }
    sleep(200);
    int modelCallsAfterResultBeforePull = lazyProbe.modelCalls.get();
    lazy.next();
    boolean runStartedByPull = lazyProbe.modelCalls.get() > 0;
    lazy.close();
    ObjectNode out = obj();
    out.put("model_calls_before_first_pull", modelCallsBeforeFirstPull);
    ObjectNode lazyStart = out.putObject("lazy_start");
    lazyStart.put("model_calls_after_close_before_pull", modelCallsAfterCloseBeforePull);
    lazyStart.put("model_calls_before_result", modelCallsBeforeResult);
    lazyStart.put("result_before_pull", resultBeforePull);
    lazyStart.put("model_calls_after_result_before_pull", modelCallsAfterResultBeforePull);
    lazyStart.put("run_started_by_pull", runStartedByPull);
    out.set("event_types", eventTypes);
    out.put("events_after_end", eventsAfterEnd);
    ObjectNode earlyStop = out.putObject("early_stop");
    earlyStop.put("events_seen", eventsSeen);
    earlyStop.put("closed", closed);
    earlyStop.put("next_after_close", nextAfterClose);
    earlyStop.put("result_after_close", resultAfterClose);
    earlyStop.put("loop_after_close", loopAfterClose);
    return out;
  }

  /** `queued_tool_after_cancel`: a blocking run is cancelled while the first of two calls that change something runs; the second never starts. */
  public static JsonNode queuedToolAfterCancel() {
    ObjectNode out = obj();
    ArrayNode started = Host.F.arrayNode();
    Cancellation token = new Cancellation();
    ObjectNode first = obj();
    ArrayNode calls = first.putArray("tool_calls");
    for (String path : List.of("a", "b")) {
      calls.addObject().put("id", "call_" + path).put("name", "write").putObject("arguments").put("path", path);
    }
    ObjectNode request = obj().put("user_prompt", "go");
    // Declared parallel, so Rust asks for both calls at once.
    ObjectNode tool = request.putArray("tools").addObject().put("name", "write").put("description", "Write a file.").put("parallel_safe", true);
    tool.putObject("parameters").put("type", "object").putObject("properties").putObject("path").put("type", "string");
    ObjectNode envelope = run(new Probe(List.of(first, obj().put("content", "done")), (arguments, cancel) -> {
      synchronized (started) {
        started.add(arguments.path("path").asText());
      }
      Thread.sleep(300); // the second call is asked for meanwhile
      token.cancel();
      return "written";
    }), request, token);
    out.put("started", started.size());
    out.set("stop_reason", at(envelope, "data", "stop_reason"));
    out.set("tool_calls_count", at(envelope, "data", "tool_calls_count"));
    return out;
  }

  /** `tool_timeout_code`: a tool misses the deadline of its request (the case has the core give it one): the run that raises tool errors ends
   * with `handler_timeout`, the model of the other one reads the error and goes on. */
  public static JsonNode toolTimeoutCode() {
    ObjectNode out = obj();
    for (String toolErrors : List.of("raise", "report")) {
      ObjectNode envelope = run(new Probe(toolCallScript("slow"), (arguments, cancel) -> {
        Thread.sleep(3000);
        return "late";
      }), toolRequest("slow").put("tool_errors", toolErrors), null);
      String code = envelope.path("code").asText(null);
      ObjectNode outcome = out.putObject(toolErrors).put("code", code).put("error_type", code == null ? null : errorType(code));
      outcome.set("content", at(envelope, "data", "content"));
    }
    return out;
  }

  /** `cancel_code`: a host tool blocks until its own cancellation fires; the caller cancels mid-run. */
  public static JsonNode cancelCode() {
    AtomicBoolean sawCancel = new AtomicBoolean(false);
    AtomicBoolean started = new AtomicBoolean(false);
    Probe probe = new Probe(toolCallScript("wait_for_cancel"), (arguments, cancel) -> {
      started.set(true);
      for (int i = 0; i < 1000; i++) {
        if (cancel != null && cancel.isCancelled()) {
          sawCancel.set(true);
          throw new IshError("operation cancelled", java.util.Optional.of("stream_cancelled"), java.util.Map.of(), null);
        }
        Thread.sleep(10);
      }
      return "never cancelled";
    });
    Cancellation token = new Cancellation();
    Thread canceller = new Thread(() -> {
      for (int i = 0; i < 1000; i++) {
        if (started.get()) {
          break;
        }
        sleep(5);
      }
      token.cancel();
    });
    canceller.start();
    ObjectNode envelope = run(probe, toolRequest("wait_for_cancel"), token);
    try {
      canceller.join();
    } catch (InterruptedException interrupted) {
      Thread.currentThread().interrupt();
    }
    // The tool's thread may still be finishing after the run returned.
    for (int i = 0; i < 200; i++) {
      if (sawCancel.get()) {
        break;
      }
      sleep(10);
    }
    // A token already cancelled when the call starts.
    ObjectNode precancelled = run(new Probe(toolCallScript("x"), (arguments, cancel) -> "x"), obj().put("user_prompt", "go"), token);
    ObjectNode out = obj();
    out.set("stop_reason", at(envelope, "data", "stop_reason"));
    out.put("tool_saw_cancel", sawCancel.get());
    out.set("precancelled_stop_reason", at(precancelled, "data", "stop_reason"));
    return out;
  }

  /** `host_failure_codes`: one host callback fails and the run ends with the catalogue code Rust decides from the failure:
   * a coded error of a fatal tool code, a code the host reports from its model, a failing lifecycle hook or stream
   * handler, and the failure texts Rust itself classifies (`HandlerTimeout:`, a missing status lookup). */
  public static JsonNode hostFailureCodes() {
    // {result key, failing callback, code the host reports, failure message}
    String[][] scenarios = {
      {"ambiguity", "tool", "ambiguity", "host refused"},
      {"source_register_policy_error", "tool", "source_register_policy_error", "host refused"},
      {"trace_error", "model", "trace_error", "host refused"},
      {"lifecycle_hook_failed", "lifecycle", "", "host refused"},
      {"stream_handler_failed", "stream", "", "host refused"},
      {"handler_timeout", "lifecycle", "", "HandlerTimeout: host callback 'hook' did not complete within 5 ms"},
      {"status_lookup_not_provided", "lifecycle", "", "Status lookup required but not provided"},
      {"policy_callback", "policy", "ambiguity", "host refused"},
    };
    ObjectNode results = obj();
    for (String[] scenario : scenarios) {
      String via = scenario[1];
      String code = scenario[2];
      String message = scenario[3];
      Probe probe = new Probe(toolCallScript("lookup"), (arguments, cancel) -> {
        throw new IshError(message, java.util.Optional.of(code), java.util.Map.of(), null);
      });
      ObjectNode request = (ObjectNode) toolRequest("lookup").deepCopy();
      AgentHandlers handlers = probeHandlers(probe, request, via, () -> new IshError(message, java.util.Optional.of(code), java.util.Map.of(), null));
      ObjectNode envelope = Host.envelope(() -> Host.runAgent(request, handlers, null));
      ObjectNode result = obj();
      result.set("code", at(envelope, "code"));
      result.put("error_type", errorType(envelopeCode(envelope)));
      results.set(scenario[0], result);
    }
    // the host's model reports a code with details: the run's error is the SDK's class of that code, with typed details
    ObjectNode auth = obj();
    auth.putArray("variables").add("OPENAI_API_KEY").add("AZURE_AI_KEY");
    Map<String, ObjectNode> typed = new LinkedHashMap<>();
    typed.put("auth_required", auth);
    typed.put("interrupted", obj().put("stop_reason", "interrupted"));
    typed.put("job_not_ended", obj().put("job_id", "job-7"));
    for (Map.Entry<String, ObjectNode> entry : typed.entrySet()) {
      Map<String, JsonNode> details = new LinkedHashMap<>();
      entry.getValue().fields().forEachRemaining(member -> details.put(member.getKey(), member.getValue()));
      IshError[] raised = {null};
      Probe probe = new Probe(toolCallScript("lookup"), (arguments, cancel) -> {
        throw new IshError("host refused", Optional.of(entry.getKey()), details, null);
      });
      ObjectNode request = (ObjectNode) toolRequest("lookup").deepCopy();
      AgentHandlers handlers = probeHandlers(probe, request, "model", () -> new IshError("host refused", Optional.of(entry.getKey()), details, null));
      ObjectNode envelope = Host.envelope(() -> {
        try {
          return Host.runAgent(request, handlers, null);
        } catch (IshError error) {
          raised[0] = error;
          throw error;
        }
      });
      ObjectNode result = obj();
      result.set("code", at(envelope, "code"));
      result.put("error_type", errorType(envelopeCode(envelope)));
      result.set("typed_details", typedFailureDetails(raised[0]));
      results.set(entry.getKey(), result);
    }
    return results;
  }

  /** The documented member of an auth_required, interrupted or job_not_ended error, read from the typed details of its own class;
   * null for any other error. */
  private static JsonNode typedFailureDetails(IshError error) {
    ObjectNode out = obj();
    if (error instanceof AuthRequiredError) {
      ArrayNode variables = out.putArray("variables");
      List<JsonNode> names = ((AuthRequiredError) error).getDetails().getVariables();
      if (names != null) {
        variables.addAll(names);
      }
      return out;
    }
    if (error instanceof InterruptedError) {
      return out.put("stop_reason", ((InterruptedError) error).getDetails().getStopReason());
    }
    if (error instanceof JobNotEndedError) {
      return out.put("job_id", ((JobNotEndedError) error).getDetails().getJobId());
    }
    return NullNode.getInstance();
  }

  /** `workflow_pending_raise`: a durable step needing approval, by default and with `raise_on_pending_approval`. */
  public static JsonNode workflowPendingRaise() {
    ObjectNode created = call("persistence.create", obj().put("mode", "memory"));
    JsonNode handleNode = at(created, "data", "handle");
    String handle = handleNode.isTextual() ? handleNode.asText() : "";
    java.util.function.BiFunction<String, Boolean, ObjectNode> runSequence = (workflowId, raise) -> {
      ObjectNode request = obj().put("workflow_id", workflowId);
      request.putObject("initial_state").put("n", 0);
      ObjectNode graph = request.putObject("graph").put("entry", "gate");
      graph.putArray("nodes").addObject().put("id", "gate").put("kind", "step").put("handler", "gate").put("requires_approval", true);
      graph.putObject("edges").putArray("gate").add("END");
      request.put("raise_on_pending_approval", raise);
      return Host.envelope(() -> {
        Host.typed(WorkflowGraphRunRequest.class, request);
        return Host.runGraphSteps(handle, request, Host.toolHandler((name, input) -> input), null);
      });
    };
    ObjectNode byDefault = runSequence.apply("u_errors_pending_default", false);
    ObjectNode raised = runSequence.apply("u_errors_pending_raise", true);
    call("handle.close", obj().put("handle", handle));
    ObjectNode out = obj();
    out.set("default_status", at(byDefault, "data", "status"));
    ObjectNode raise = out.putObject("raise");
    raise.set("code", at(raised, "code"));
    raise.put("error_type", errorType(envelopeCode(raised)));
    raise.set("message", at(raised, "error"));
    return out;
  }

  /** `event_bus_wait`: a poll waiting on an empty subscription, cancelled mid-wait through the `Cancellation` the typed poll takes. */
  public static JsonNode eventBusWait() {
    JsonNode bus = at(call("events.create", obj()), "data", "handle");
    ObjectNode subscribe = obj().put("pattern", "n");
    subscribe.set("handle", bus);
    JsonNode subscription = at(call("events.subscribe", subscribe), "data", "subscription");
    Cancellation cancellation = new Cancellation();
    Thread canceller = Thread.ofPlatform().start(() -> {
      try {
        Thread.sleep(100);
      } catch (InterruptedException interrupted) {
        Thread.currentThread().interrupt();
      }
      cancellation.cancel();
    });
    ObjectNode polled = Host.envelope(() -> {
      io.github.ishharness.EventBus attached = io.github.ishharness.Attach.eventBusOwned(bus.asText());
      try {
        return Host.toJson(attached.poll(subscription.asText(), new EventsPollRequest().withWaitMs(10_000L).withCancellation(cancellation)));
      } finally {
        attached.close();
      }
    });
    try {
      canceller.join();
    } catch (InterruptedException interrupted) {
      Thread.currentThread().interrupt();
    }
    ObjectNode close = obj();
    close.set("handle", bus);
    call("handle.close", close);
    ObjectNode out = obj();
    out.set("code", at(polled, "code"));
    return out;
  }

  /**
   * `cancellation_wait`: `Cancellation.await(timeout)` for each timeout of the case. Rust decides how long a wait lasts (a negative or non-finite
   * timeout is its invalid_argument error, a huge one waits the longest wait); a timeout with `cancel_after` is cancelled that many seconds in, so a
   * wait that would last days ends at once.
   */
  public static JsonNode cancellationWait(JsonNode testCase) {
    ObjectNode results = obj();
    for (JsonNode item : at(testCase, "timeouts")) {
      JsonNode seconds = item.get("seconds");
      Double timeout = seconds.isNull() ? null : seconds.isTextual() ? Double.NaN : seconds.doubleValue();
      Cancellation cancellation = new Cancellation();
      java.util.Timer timer = new java.util.Timer(true);
      if (item.has("cancel_after")) {
        timer.schedule(new java.util.TimerTask() {
          @Override
          public void run() {
            cancellation.cancel();
          }
        }, (long) (item.get("cancel_after").doubleValue() * 1000));
      }
      ObjectNode outcome = obj();
      try {
        boolean cancelled = cancellation.await(timeout);
        outcome.put("cancelled", cancelled);
        outcome.put("waited", io.github.ishharness.internal.Wire.readEnvelope(io.github.ishharness.internal.Kernel.load().unionVariant("WaitTimeout",
            io.github.ishharness.internal.Wire.text(io.github.ishharness.internal.Wire.real(timeout)))).path("milliseconds").longValue() > 0);
        outcome.putNull("code");
        outcome.putNull("message");
      } catch (IshError error) {
        outcome.putNull("cancelled");
        outcome.putNull("waited");
        outcome.put("code", error.getCode());
        outcome.put("message", error.getMessage());
      }
      timer.cancel();
      results.set(item.get("label").textValue(), outcome);
    }
    return results;
  }

  /** `json_numbers`: the case's numbers (integers of any size, a fraction) through untyped members, to Rust and back: as an
   * event payload, and merged by Rust (`agent.request.layer`) into the request the typed response hands back; and a payload
   * with a NaN (the SDK's non-finite marker, which it sends as a bare NaN). */
  public static JsonNode jsonNumbers(JsonNode testCase) {
    JsonNode numbers = at(testCase, "numbers");
    JsonNode integers = at(numbers, "integers");
    java.util.function.Supplier<ObjectNode> members = () -> {
      ObjectNode made = obj();
      integers.fields().forEachRemaining(entry -> made.put(entry.getKey(), new BigInteger(entry.getValue().asText())));
      made.set("fraction", at(numbers, "fraction"));
      return made;
    };
    JsonNode bus = at(call("events.create", obj()), "data", "handle");
    ObjectNode subscribe = obj().put("pattern", "n");
    subscribe.set("handle", bus);
    JsonNode subscription = at(call("events.subscribe", subscribe), "data", "subscription");
    ObjectNode publish = obj().put("topic", "n");
    publish.set("handle", bus);
    publish.set("payload", members.get());
    call("events.publish", publish);
    ObjectNode poll = obj();
    poll.set("subscription", subscription);
    ObjectNode polled = call("events.poll", poll);
    JsonNode message = at(polled, "data", "messages", 0);
    String text = message.isTextual() ? message.asText() : "";
    boolean[] exact = {true};
    integers.fields().forEachRemaining(entry -> exact[0] &= text.contains(entry.getValue().asText()));
    ObjectNode layers = obj();
    layers.putArray("layers").add(obj().set("numbers", members.get())).add(obj().put("other", true));
    ObjectNode layered = call("agent.request.layer", layers);
    ObjectNode roundTrip = obj();
    at(layered, "data", "request", "numbers").fields().forEachRemaining(entry -> {
      JsonNode value = entry.getValue();
      roundTrip.set(entry.getKey(), value.isIntegralNumber() ? Host.F.textNode(value.bigIntegerValue().toString()) : value);
    });
    ObjectNode typedRoundTrip = obj();
    at(numbers, "typed_integers").fields().forEachRemaining(entry -> {
      RunnerOptionsValidateResponse resp = Host.typed(RunnerOptionsValidateResponse.class, Host.call("runner.options.validate",
          Host.toJson(new RunnerOptionsValidateRequest().withWorkerId(Long.parseLong(entry.getValue().asText())))));
      typedRoundTrip.put(entry.getKey(), resp.getWorkerId() == null ? null : Long.toString(resp.getWorkerId()));
    });
    ObjectNode nanPublish = obj().put("topic", "n");
    nanPublish.set("handle", bus);
    nanPublish.putObject("payload").put("n", Double.NaN);
    // as JSON: the typed request's conversion here would refuse NaN before the operation is asked
    ObjectNode nan = Host.envelope(() -> Raw.nativeCall("events.publish", nanPublish));
    ObjectNode close = obj();
    close.set("handle", bus);
    call("handle.close", close);
    ObjectNode out = obj();
    out.put("big_integer_exact", exact[0]);
    out.set("round_trip", roundTrip);
    out.set("typed_round_trip", typedRoundTrip);
    ObjectNode nanOut = out.putObject("nan");
    nanOut.set("code", at(nan, "code"));
    nanOut.set("message", at(nan, "error"));
    return out;
  }

  /** `wire_contract`: an A2A message the history could not decode is refused by Rust (every SDK then decodes the history the
   * same), and an error prints as Rust's message, the same text in every SDK. */
  public static JsonNode wireContract() {
    java.util.function.BiFunction<String, JsonNode, JsonNode[]> attempt = (operation, payload) -> {
      try {
        return new JsonNode[] {Host.call(operation, payload), null};
      } catch (IshError error) {
        ObjectNode refusal = obj().put("refused", true);
        refusal.set("code", error.getCode() == null ? NullNode.getInstance() : Host.F.textNode(error.getCode()));
        refusal.put("message", error.getMessage());
        refusal.put("printed", String.valueOf(error));
        return new JsonNode[] {null, refusal};
      }
    };
    java.util.function.Function<JsonNode, JsonNode> orNotRefused = refusal -> {
      if (refusal != null) {
        return refusal;
      }
      ObjectNode none = obj().put("refused", false);
      none.set("code", NullNode.getInstance());
      none.set("message", NullNode.getInstance());
      none.set("printed", NullNode.getInstance());
      return none;
    };
    JsonNode handle = at(attempt.apply("a2a.create", obj())[0], "handle");
    ObjectNode create = obj().put("sender", "a").put("recipient", "b").put("action", "query");
    create.set("handle", handle);
    create.putObject("payload").put("x", 1);
    JsonNode message = at(attempt.apply("a2a.message.create", create)[0], "message");
    ObjectNode append = obj();
    append.set("handle", handle);
    append.set("message", message.deepCopy());
    JsonNode appended = attempt.apply("a2a.message.append", append)[0];
    JsonNode[] outcomes = new JsonNode[4];
    String[] members = {"message_id", "timestamp", "sender", "recipient"};
    for (int index = 0; index < 4; index++) {
      ObjectNode without = message.deepCopy();
      without.remove(members[index]);
      ObjectNode request = obj();
      request.set("handle", handle);
      request.set("message", without);
      outcomes[index] = attempt.apply("a2a.message.append", request)[1];
    }
    ObjectNode historyRequest = obj();
    historyRequest.set("handle", handle);
    JsonNode history = attempt.apply("a2a.history", historyRequest)[0];
    JsonNode unknown = attempt.apply("a2a.history", obj().put("handle", "no-such-handle"))[1];
    attempt.apply("handle.close", historyRequest);
    JsonNode entries = at(history, "messages");
    boolean idsAreText = true;
    for (JsonNode entry : entries) {
      idsAreText &= entry.path("message_id").isTextual() && !entry.path("message_id").asText().isEmpty();
    }
    ObjectNode out = obj();
    AgentRunResponse run = Host.typed(AgentRunResponse.class, Host.runAgent(obj().put("user_prompt", "go"), Host.handlers(null, null, Host.modelHandler(ignored -> obj().put("content", "done").put("prompt_tokens", 5).put("completion_tokens", 2).put("reasoning_tokens", 3)), null), null));
    ObjectNode typedRun = out.putObject("typed_run");
    typedRun.put("reasoning_tokens", run.getReasoningTokens());
    typedRun.put("cost_estimate_complete", run.getCostEstimateComplete());
    typedRun.put("verification_status", run.getVerification().getStatus().value());
    ToolInvocation paused = new ToolInvocation().withName("ship").withArguments(obj().put("x", 1)).withId("c1");
    ToolInvocation action = new ApprovalRequiredError("Approval required: sign-off", new ApprovalRequiredDetails().withReason("sign-off").withAction(paused)).getDetails().getAction();
    ObjectNode approval = out.putObject("approval_action");
    approval.put("name", action.getName());
    approval.put("id", action.getId());
    approval.set("arguments", action.getArguments());
    approval.put("approves", Host.typed(ApprovalActionsValidateResponse.class, Host.call("approval.actions.validate",
        Host.toJson(new ApprovalActionsValidateRequest().withApprovedActions(List.of(action))))).getValid());
    out.set("appended", at(appended, "appended"));
    ObjectNode refused = out.putObject("refused");
    refused.set("without_sender", orNotRefused.apply(outcomes[2]));
    refused.set("without_recipient", orNotRefused.apply(outcomes[3]));
    ObjectNode filled = out.putObject("filled");
    filled.put("without_message_id", outcomes[0] == null);
    filled.put("without_timestamp", outcomes[1] == null);
    out.put("history_count", entries.size());
    out.put("history_ids_are_text", idsAreText);
    out.set("unknown_handle", orNotRefused.apply(unknown));
    return out;
  }
}
