package io.github.ishharness.conformance;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.NullNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import io.github.ishharness.*;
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

  private static List<JsonNode> toolCallScript(String tool) {
    ObjectNode first = Host.F.objectNode();
    ObjectNode call = first.putArray("tool_calls").addObject();
    call.put("id", "call_1").put("name", tool);
    call.putObject("arguments").put("value", "x");
    return List.of(first, Host.F.objectNode().put("content", "done"));
  }

  private static ObjectNode toolRequest(String tool) {
    ObjectNode request = Host.F.objectNode().put("user_prompt", "go");
    ObjectNode descriptor = request.putArray("tools").addObject();
    descriptor.put("name", tool).put("description", "probe tool");
    ObjectNode parameters = descriptor.putObject("parameters").put("type", "object");
    parameters.putObject("properties").putObject("value").put("type", "string");
    return request;
  }

  /** The handlers of a probe's run (the request's host tools moved into them). */
  private static AgentHandlers probeHandlers(Probe probe, ObjectNode request) {
    return probeHandlers(probe, request, builder -> {});
  }

  /** The handlers of a probe's run, `extra` replacing or adding handlers on the builder. */
  private static AgentHandlers probeHandlers(Probe probe, ObjectNode request, java.util.function.Consumer<AgentHandlers.Builder> extra) {
    ToolHandler tool = ToolHandler.blocking((name, arguments, cancel) -> Host.F.textNode(probe.tool.apply(arguments, cancel)));
    AgentHandlers.Builder builder = AgentHandlers.builder().model(Host.modelHandler(ignored -> {
      probe.modelCalls.incrementAndGet();
      return probe.next();
    }));
    extra.accept(builder);
    return Host.hostPrimitives(request, builder, new ArrayList<>(), new ArrayList<>(), tool, tool);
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

  /** `host_tool_approval`: a host tool raises the SDK's ApprovalRequired error with details `{reason: "needs sign-off"}`. */
  public static JsonNode hostToolApproval() {
    Probe probe = new Probe(toolCallScript("ship"), (arguments, cancel) -> {
      throw new IshException("Approval required: needs sign-off", "approval_required", java.util.Map.of("reason", Host.F.textNode("needs sign-off")));
    });
    IshException[] failure = {null};
    ObjectNode envelope = Host.envelope(() -> {
      try {
        return runRaw(probe, toolRequest("ship"), null);
      } catch (IshException error) {
        failure[0] = error;
        throw error;
      }
    });
    boolean caused = failure[0] != null && failure[0].getCause() != null;
    ObjectNode out = obj();
    out.put("error_type", errorType(envelopeCode(envelope)));
    out.set("code", at(envelope, "code"));
    out.set("message", at(envelope, "error"));
    out.put("cause_is_original", caused);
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

  private static AgentStream streamRequest(Probe probe) {
    ObjectNode request = toolRequest("lookup");
    AgentHandlers handlers = probeHandlers(probe, request);
    return Host.client().agentStream(Host.agentRequest(request), handlers, null);
  }

  private static void sleep(long millis) {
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
    AgentStream stream = streamRequest(probe);
    sleep(100);
    int modelCallsBeforeFirstPull = probe.modelCalls.get();
    ArrayNode eventTypes = Host.F.arrayNode();
    while (true) {
      Optional<Map<String, JsonNode>> event;
      try {
        event = stream.next();
      } catch (IshException error) {
        break;
      }
      if (event.isEmpty()) {
        break;
      }
      JsonNode type = event.get().get("event_type");
      eventTypes.add(type == null ? NullNode.getInstance() : type);
    }
    try {
      stream.result();
    } catch (IshException ignored) {
      // the outcome is not read
    }
    try {
      stream.close();
    } catch (IshException ignored) {
      // closing only releases the handle
    }

    // Early stop after the first event: later calls on a closed stream fail with Rust's `stream_closed`.
    Probe slow = new Probe(toolCallScript("lookup"), (arguments, cancel) -> {
      Thread.sleep(200);
      return "slow";
    });
    AgentStream early = streamRequest(slow);
    int eventsSeen;
    try {
      eventsSeen = early.next().isPresent() ? 1 : 0;
    } catch (IshException error) {
      eventsSeen = 0;
    }
    boolean closed;
    try {
      early.close();
      closed = true;
    } catch (IshException failure) {
      closed = false;
    }
    String nextAfterClose = null;
    try {
      early.next();
    } catch (IshException failure) {
      nextAfterClose = Host.emptyToNull(failure.code);
    }
    String resultAfterClose = null;
    try {
      early.result();
    } catch (IshException failure) {
      resultAfterClose = Host.emptyToNull(failure.code);
    }
    ObjectNode out = obj();
    out.put("model_calls_before_first_pull", modelCallsBeforeFirstPull);
    out.set("event_types", eventTypes);
    ObjectNode earlyStop = out.putObject("early_stop");
    earlyStop.put("events_seen", eventsSeen);
    earlyStop.put("closed", closed);
    earlyStop.put("next_after_close", nextAfterClose);
    earlyStop.put("result_after_close", resultAfterClose);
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
          throw new IshException("operation cancelled", "stream_cancelled", java.util.Map.of());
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
    out.set("code", at(envelope, "code"));
    out.put("error_type", errorType(envelopeCode(envelope)));
    out.put("tool_saw_cancel", sawCancel.get());
    out.set("precancelled_code", at(precancelled, "code"));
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
    };
    ObjectNode results = obj();
    for (String[] scenario : scenarios) {
      String via = scenario[1];
      String code = scenario[2];
      String message = scenario[3];
      Probe probe = new Probe(toolCallScript("lookup"), (arguments, cancel) -> {
        throw new IshException(message, code);
      });
      ObjectNode request = (ObjectNode) toolRequest("lookup").deepCopy();
      AgentHandlers handlers = probeHandlers(probe, request, builder -> {
        switch (via) {
          case "model" -> builder.model(Host.modelHandler(ignored -> {
            throw new IshException(message, code);
          }));
          case "lifecycle" -> builder.lifecycle(Host.lifecycleHandler(ignored -> {
            throw new IshException(message, code);
          }));
          case "stream" -> builder.stream(StreamHandler.blocking((event, cancel) -> {
            throw new IshException(message, code);
          }));
          default -> {}
        }
      });
      ObjectNode envelope = Host.envelope(() -> Host.runAgent(request, handlers, null));
      ObjectNode result = obj();
      result.set("code", at(envelope, "code"));
      result.put("error_type", errorType(envelopeCode(envelope)));
      results.set(scenario[0], result);
    }
    return results;
  }

  /** `workflow_pending_raise`: a durable step needing approval, by default and with `raise_on_pending_approval`. */
  public static JsonNode workflowPendingRaise() {
    ObjectNode created = call("persistence.create", obj().put("mode", "Memory"));
    JsonNode handleNode = at(created, "data", "handle");
    String handle = handleNode.isTextual() ? handleNode.asText() : "";
    DurableWorkflow workflow = DurableWorkflow.borrow(Host.client(), handle, DurableWorkflowOptions.builder().build());
    java.util.function.BiFunction<String, Boolean, ObjectNode> runSequence = (workflowId, raise) -> {
      ObjectNode request = obj().put("workflow_id", workflowId);
      request.putObject("initial_state").put("n", 0);
      ObjectNode graph = request.putObject("graph").put("entry", "gate");
      graph.putArray("nodes").addObject().put("id", "gate").put("kind", "step").put("handler", "gate").put("requires_approval", true);
      graph.putObject("edges").putArray("gate").add("END");
      request.put("raise_on_pending_approval", raise);
      return Host.envelope(() -> Host.toJson(workflow.runGraph(
          Host.typed(WorkflowGraphRunRequest.class, request), new TreeMap<>(), Host.toolHandler((name, input) -> input), null)));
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

  /** `event_bus_wait`: a poll waiting on an empty subscription, cancelled mid-wait through the native cancellation
   * token its `cancellation_token` member names (the typed request carries the raw token id). */
  public static JsonNode eventBusWait() {
    JsonNode bus = at(call("events.create", obj()), "data", "handle");
    ObjectNode subscribe = obj();
    subscribe.set("handle", bus);
    JsonNode subscription = at(call("events.subscribe", subscribe), "data", "subscription");
    long token = NativeTokens.create();
    Thread canceller = Thread.ofPlatform().start(() -> {
      try {
        Thread.sleep(100);
      } catch (InterruptedException interrupted) {
        Thread.currentThread().interrupt();
      }
      NativeTokens.cancel(token);
    });
    ObjectNode poll = obj();
    poll.set("subscription", subscription);
    poll.put("wait_ms", 10_000);
    poll.put("cancellation_token", token);
    ObjectNode polled = call("events.poll", poll);
    try {
      canceller.join();
    } catch (InterruptedException interrupted) {
      Thread.currentThread().interrupt();
    }
    NativeTokens.release(token);
    ObjectNode close = obj();
    close.set("handle", bus);
    call("handle.close", close);
    ObjectNode out = obj();
    out.set("code", at(polled, "code"));
    return out;
  }

  /** `json_numbers`: an integer beyond 2^53 through an untyped field (an event payload), and a payload with a NaN (the
   * SDK's non-finite marker, which it sends as a bare NaN). */
  public static JsonNode jsonNumbers() {
    JsonNode bus = at(call("events.create", obj()), "data", "handle");
    ObjectNode subscribe = obj();
    subscribe.set("handle", bus);
    JsonNode subscription = at(call("events.subscribe", subscribe), "data", "subscription");
    ObjectNode publish = obj().put("topic", "n");
    publish.set("handle", bus);
    publish.putObject("payload").put("n", new BigInteger("9007199254740993"));
    call("events.publish", publish);
    ObjectNode poll = obj();
    poll.set("subscription", subscription);
    ObjectNode polled = call("events.poll", poll);
    JsonNode message = at(polled, "data", "messages", 0);
    boolean exact = (message.isTextual() ? message.asText() : "").contains("9007199254740993");
    ObjectNode nanPublish = obj().put("topic", "n");
    nanPublish.set("handle", bus);
    nanPublish.putObject("payload").put("n", Double.NaN);
    ObjectNode nan = call("events.publish", nanPublish);
    ObjectNode close = obj();
    close.set("handle", bus);
    call("handle.close", close);
    ObjectNode out = obj();
    out.put("big_integer_exact", exact);
    ObjectNode nanOut = out.putObject("nan");
    nanOut.set("code", at(nan, "code"));
    nanOut.set("message", at(nan, "error"));
    return out;
  }
}
