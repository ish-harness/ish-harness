package io.github.ishharness.conformance;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.NullNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import io.github.ishharness.Cancellation;
import io.github.ishharness.StreamEvent;
import io.github.ishharness.errors.IshError;
import io.github.ishharness.internal.Errors;
import io.github.ishharness.internal.HostModelRequestCodec;
import io.github.ishharness.internal.Wire;
import io.github.ishharness.internal.Kernel;
import io.github.ishharness.internal.LifecycleRequestCodec;
import io.github.ishharness.internal.ModelResponseCodec;
import io.github.ishharness.internal.Native;
import io.github.ishharness.internal.StreamEventCodec;
import io.github.ishharness.types.HostModelRequest;
import io.github.ishharness.types.LifecycleRequest;
import io.github.ishharness.types.ModelResponse;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Optional;
import java.util.Set;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CompletionException;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ExecutionException;

/**
 * The runner's own completion kernel over the SDK's public native binding (`io.github.ishharness.internal.Native`): the public SDK has
 * no client and no handler wrappers, and the raw operations the cases drive by name (an agent run from a wire request with host
 * handlers by callback name, the handler-taking entry points, retained sessions) are not expressible through the public classes. This is
 * the Java counterpart of the Python runner's use of `ish._kernel`: a session per call serving Rust's host requests by callback name.
 */
final class Raw {
  private Raw() {}

  static final String RUN_ENTRY = "ish_ffi_agent_run_completion_v2";
  static final String CALL_WITH_HANDLERS = "ish_ffi_call_with_completion_handlers";
  static final String CALL = "ish_ffi_call";
  /** The bit of the handlers argument that marks a blocking call: Rust then serves the call's handlers one at a time. */
  static final int BLOCKING_CALL_MASK = 0x80000000;

  static Native lib() {
    return Kernel.load();
  }

  /** One plain operation: the data of Rust's answer, or its error. */
  static JsonNode nativeCall(String operation, JsonNode payload) {
    Native lib = lib();
    return Wire.readEnvelope(lib, lib.call(operation, Wire.text(payload)));
  }

  /** Rust's own error for a host state (`host.state.require`). */
  static IshError require(String subject, String state, String name) {
    ObjectNode payload = Wire.object();
    payload.put("subject", subject);
    payload.put("state", state);
    if (name != null) {
      payload.put("name", name);
    }
    try {
      nativeCall("host.state.require", payload);
    } catch (IshError error) {
      return error;
    }
    return new IshError(subject + " " + state, java.util.Optional.of("state_unexpected"), java.util.Map.of(), null);
  }

  static void closeHandle(String handle) {
    if (handle != null && !handle.isEmpty()) {
      ObjectNode payload = Wire.object();
      payload.put("handle", handle);
      nativeCall("handle.close", payload);
    }
  }

  /** Rust's layering of a request over fixed members (`agent.request.layer`). */
  static ObjectNode layered(JsonNode request, ObjectNode fixed) {
    ObjectNode payload = Wire.object();
    ArrayNode layers = payload.putArray("layers");
    layers.addNull();
    layers.add(request == null ? NullNode.getInstance() : request);
    layers.add(fixed == null ? NullNode.getInstance() : fixed);
    return (ObjectNode) nativeCall("agent.request.layer", payload).path("request");
  }

  /** The request with one member the call names itself. */
  static ObjectNode withMember(JsonNode request, String key, JsonNode value) {
    ObjectNode copy = request != null && request.isObject() ? ((ObjectNode) request).deepCopy() : Wire.object();
    copy.set(key, value);
    return copy;
  }

  // ---- routes and sessions --------------------------------------------------------------------------------------------

  /** What a route does with one request; an asynchronous route is refused in a blocking call before it runs. */
  interface Route {
    JsonNode serve(String name, JsonNode arguments, Cancellation cancel, long id) throws Exception;

    default boolean asynchronous() {
      return false;
    }
  }

  /** The handlers of one call (or of a retained session) by callback name, and the notices that end it. */
  static final class Session implements Native.Sink {
    final long key;
    final CompletableFuture<String> done = new CompletableFuture<>();
    private final Map<String, Route> routes;
    private final Route fallback;
    private final boolean allowAsync;
    private final Set<String> closed;
    private final Map<Long, Cancellation> pending = new ConcurrentHashMap<>();
    private final Set<Long> cancelledIds = ConcurrentHashMap.newKeySet();
    private final Map<Long, Throwable> failures = new ConcurrentHashMap<>();
    private volatile boolean released;

    Session(Map<String, Route> routes, Route fallback, boolean allowAsync, List<String> closed) {
      this.routes = routes == null ? Map.of() : routes;
      this.fallback = fallback;
      this.allowAsync = allowAsync;
      this.closed = Set.copyOf(closed == null ? List.of() : closed);
      this.key = lib().register(this);
    }

    int blockingMask() {
      return allowAsync ? 0 : BLOCKING_CALL_MASK;
    }

    synchronized void release() {
      if (!released) {
        released = true;
        lib().unregister(key);
      }
    }

    /** Cancels every request the session has outstanding (the call's cancellation fired). */
    void cancelAll() {
      pending.values().forEach(Cancellation::cancel);
    }

    IshError withCause(IshError error) {
      JsonNode id = error.getRawDetails().get("callback_id");
      if (id != null && id.isNumber() && error.getCause() == null) {
        Throwable failure = failures.remove(id.asLong());
        if (failure != null) {
          error.initCause(failure);
        }
      }
      return error;
    }

    @Override
    public void notify(long id, String name, String arguments) {
      if (id != 0) {
        Thread.ofPlatform().daemon().start(() -> serve(id, name, arguments));
        return;
      }
      switch (name) {
        case "__ish_cancel" -> {
          long rid = Wire.parse(arguments).path("id").asLong();
          Cancellation cancel = pending.get(rid);
          if (cancel == null) {
            cancelledIds.add(rid);
          } else {
            cancel.cancel();
          }
        }
        case "__ish_done" -> {
          release();
          done.complete(arguments);
        }
        default -> {
          if (closed.contains(name)) {
            release();
          }
        }
      }
    }

    private void serve(long id, String name, String arguments) {
      Cancellation cancel = new Cancellation();
      pending.put(id, cancel);
      if (cancelledIds.remove(id)) {
        cancel.cancel();
      }
      try {
        Route route = Optional.ofNullable(routes.get(name)).orElse(fallback);
        if (route == null) {
          throw require("handler", "not_registered", name);
        }
        if (route.asynchronous() && !allowAsync) {
          lib().callbackRejectAsync(id);
          return;
        }
        JsonNode result = route.serve(name, Wire.parse(arguments), cancel, id);
        lib().callbackComplete(id, Wire.text(result == null ? NullNode.getInstance() : result));
      } catch (Throwable error) {
        Throwable thrown = unwrap(error);
        failures.put(id, thrown);
        lib().callbackFail(id, Wire.text(Errors.report(thrown)));
      } finally {
        pending.remove(id);
      }
    }
  }

  static Throwable unwrap(Throwable error) {
    return (error instanceof ExecutionException || error instanceof CompletionException) && error.getCause() != null ? unwrap(error.getCause()) : error;
  }

  /** Starts a completion entry point under the cancellation (none: no token); its answer arrives with the `__ish_done` notice. */
  static void spawn(String entry, JsonNode payload, Session session, Cancellation cancel, int mask) {
    Native lib = lib();
    long token = 0;
    if (cancel != null) {
      long created = lib.tokenCreate();
      token = created;
      cancel.onCancel(() -> {
        lib.tokenCancel(created);
        session.cancelAll();
      });
      session.done.whenComplete((answer, error) -> lib.tokenRelease(created));
    }
    lib.spawn(entry, Wire.text(payload), session, session.key, token, 0, mask | session.blockingMask());
  }

  /** Runs a completion entry point to its end: its data, or its error (with the failed handler's error as the cause). */
  static JsonNode run(String entry, JsonNode payload, Map<String, Route> routes, Route fallback, Cancellation cancel, boolean allowAsync, int mask) {
    Session session = new Session(routes, fallback, allowAsync, List.of());
    try {
      spawn(entry, payload, session, cancel, mask);
      return Wire.readEnvelope(lib(), session.done.join());
    } catch (IshError error) {
      session.release();
      throw session.withCause(error);
    }
  }

  /** The async form of `run`: on a worker thread, its handlers allowed to run concurrently and asynchronously. */
  static CompletableFuture<JsonNode> runAsync(String entry, JsonNode payload, Map<String, Route> routes, Route fallback, Cancellation cancel, int mask) {
    Cancellation token = cancel == null ? new Cancellation() : cancel;
    CompletableFuture<JsonNode> work = CompletableFuture.supplyAsync(() -> run(entry, payload, routes, fallback, token, true, mask));
    return new CompletableFuture<>() {
      {
        work.whenComplete((value, error) -> {
          if (error != null) {
            completeExceptionally(unwrap(error));
          } else {
            complete(value);
          }
        });
      }

      @Override
      public boolean cancel(boolean mayInterruptIfRunning) {
        token.cancel();
        return super.cancel(mayInterruptIfRunning);
      }
    };
  }

  /** A retained session opened by an entry point: the opened object's data and the session that serves its handlers. */
  record Opened(JsonNode data, Session session) {}

  static Opened open(String entry, JsonNode payload, Map<String, Route> routes, Route fallback, List<String> closed) {
    Session session = new Session(routes, fallback, true, closed);
    try {
      Native lib = lib();
      return new Opened(Wire.readEnvelope(lib, lib.open(entry, Wire.text(payload), session.key, 0)), session);
    } catch (IshError error) {
      session.release();
      throw error;
    }
  }

  /** The routes of the handlers given (null entries left out). */
  static Map<String, Route> routesOf(Map<String, ? extends Handler> handlers) {
    Map<String, Route> routes = new LinkedHashMap<>();
    handlers.forEach((name, handler) -> {
      if (handler != null) {
        routes.put(name, handler.route());
      }
    });
    return routes;
  }

  /** The names of the handlers given (null entries left out). */
  static ArrayNode registered(String primary, Map<String, ? extends Handler> handlers) {
    ArrayNode names = Wire.object().arrayNode();
    if (primary != null) {
      names.add(primary);
    }
    handlers.forEach((name, handler) -> {
      if (handler != null) {
        names.add(name);
      }
    });
    return names;
  }

  /** An operation through the handler-taking entry point: `registered_handlers` names the handlers given. */
  static JsonNode runHandlers(String operation, JsonNode request, Map<String, ? extends Handler> handlers, Cancellation cancel) {
    ObjectNode body = Wire.object();
    body.put("operation", operation);
    body.set("payload", withMember(request, "registered_handlers", registered(null, handlers)));
    return run(CALL_WITH_HANDLERS, body, routesOf(handlers), null, cancel, false, 0);
  }

  /** A route serving every callback name from a table (a name not in the table is not registered). */
  static Route tableRoute(Map<String, ? extends Handler> table) {
    return (name, arguments, cancel, id) -> {
      Handler handler = table.get(name);
      if (handler == null) {
        throw require("handler", "not_registered", name);
      }
      return handler.route().serve(name, arguments, cancel, id);
    };
  }

  /** A route for one reserved callback name whose requests pick the handler by the member `field` of their arguments. */
  static Route selectedRoute(Map<String, ? extends Handler> table, String field, String subject) {
    return (name, arguments, cancel, id) -> {
      // Rust picks the name, or says that none is registered, as in Python's runner.
      ObjectNode asked = Wire.object().put("field", field).put("subject", subject);
      table.keySet().forEach(asked.putArray("names")::add);
      asked.set("arguments", arguments);
      String chosen = Wire.readEnvelope(Kernel.load().unionVariant("HostSelected", Wire.text(asked))).get("name").asText();
      return table.get(chosen).route().serve(chosen, arguments, cancel, id);
    };
  }

  // ---- the raw agent run --------------------------------------------------------------------------------------------

  private static ObjectNode primitive(String kind, HostPrimitive item) {
    ObjectNode out = Wire.object();
    out.put("kind", kind);
    if (item.descriptor != null && item.descriptor.hasNonNull("name")) {
      out.set("name", item.descriptor.get("name"));
    }
    out.put("has_executor", item.handler != null);
    if (item.descriptor != null && !item.descriptor.isNull()) {
      out.set("descriptor", item.descriptor);
    }
    return out;
  }

  record Composed(JsonNode request, Map<String, Route> routes, int mask) {}

  /** One host member of a layer of a raw run, with the facts it carries. */
  private static ObjectNode member(String name) {
    return Wire.object().put("member", name);
  }

  /** Reports the handlers' facts to Rust's request composition and builds the table of handlers Rust's answer names. The host's callbacks are the
   * agent's own layer; its tools, workflows, subagents and persistence hooks are the run's own layer (what Rust's runner gives `agent_of`). */
  static Composed compose(JsonNode request, AgentHandlers handlers) {
    List<List<HostPrimitive>> lists = List.of(handlers.tools, handlers.workflows, handlers.hostSubagents);
    String[] names = {"tools", "workflows", "subagents"};
    String[] kinds = {"tool", "workflow", "host_subagent"};
    // member, handler, callback, bit, the model member the function supplies (null: none)
    Object[][] functions = {{"on_event", handlers.stream, "__ish_event", 32, null}, {"on_lifecycle", handlers.lifecycle, "__ish_lifecycle", 2, null},
        {"model_handler", handlers.model, "__ish_model", 4, "model_provider"}, {"draft_model_handler", handlers.draftModel, "__ish_draft_model", 16, "draft_model_provider"},
        {"policy_handler", handlers.policyDecision, "__ish_policy_decision", 1, null}, {"on_tool_stage", handlers.toolStages, "__ish_tool_stage", 8, null}};
    ArrayNode agentMembers = Wire.object().arrayNode();
    for (Object[] row : functions) {
      if (row[1] != null) {
        ObjectNode carried = member((String) row[0]);
        if (row[4] != null) {
          carried.put("host_model", true);
        }
        agentMembers.add(carried);
      }
    }
    ArrayNode runMembers = Wire.object().arrayNode();
    for (int list = 0; list < lists.size(); list++) {
      if (!lists.get(list).isEmpty()) {
        ObjectNode listed = member(names[list]);
        ArrayNode primitives = listed.putArray("primitives");
        for (HostPrimitive item : lists.get(list)) {
          primitives.add(primitive(kinds[list], item));
        }
        runMembers.add(listed);
      }
    }
    if (!handlers.hostPersistence.isEmpty()) {
      ObjectNode persistence = member("persistence_hooks");
      ArrayNode hooks = persistence.putArray("persistence_hooks");
      handlers.hostPersistence.keySet().forEach(hooks::add);
      runMembers.add(persistence);
    }
    ObjectNode host = Wire.object();
    ArrayNode layers = host.putArray("layers");
    layers.addObject().set("members", agentMembers);
    layers.addObject().set("members", runMembers);
    ObjectNode payload = Wire.object();
    payload.set("request", request);
    payload.set("host", host);
    JsonNode composed = nativeCall("agent.request.compose", payload);
    Map<String, Route> routes = new LinkedHashMap<>();
    Map<String, Handler> subagents = new LinkedHashMap<>();
    for (JsonNode chosen : composed.path("host_primitives")) {
      int list = java.util.Arrays.asList(names).indexOf(chosen.path("member").asText());
      Handler handler = lists.get(list).get(chosen.path("index").asInt()).handler;
      if (list < 2) {
        if (handler != null) {
          routes.put(chosen.path("name").asText(), handler.route());
        }
      } else {
        subagents.put(chosen.path("name").asText(), handler);
      }
    }
    routes.put("__ish_host_subagent", selectedRoute(subagents, "subagent_name", "subagent"));
    routes.put("__ish_host_persistence", selectedRoute(handlers.hostPersistence, "hook", "host_persistence"));
    java.util.Set<String> chosenMembers = new java.util.HashSet<>();
    composed.path("host_members").forEach(chosen -> chosenMembers.add(chosen.path("member").asText()));
    int mask = 0;
    for (Object[] row : functions) {
      if (chosenMembers.contains((String) row[0])) {
        routes.put((String) row[2], ((Handler) row[1]).route());
        mask += (Integer) row[3];
      }
    }
    return new Composed(composed.path("request"), routes, mask);
  }

  /** The request layered by Rust (`agent.request.layer`) as the public Agent does it: the request, then its prompt. */
  static JsonNode layerOf(JsonNode request) {
    ObjectNode rest = request.deepCopy();
    JsonNode prompt = rest.remove("user_prompt");
    return layered(rest, Wire.object().set("user_prompt", prompt == null ? Wire.object().textNode("") : prompt));
  }

  /** Rust's reading of a run's payload that is no object as the request's members, which it refuses, as Python's runner reads it. */
  static JsonNode refusedAsRequest(JsonNode payload) {
    ObjectNode input = Wire.object();
    input.putObject("type").put("k", "map").putObject("of").put("k", "json");
    input.set("value", payload);
    return Wire.readEnvelope(Kernel.load().unionVariant("WireDecode", Wire.text(input)));
  }

  /** A request the public classes cannot express (tools Rust runs itself, which no host function serves): Rust's layering of it without
   * those tools, then the composition, whose primitives name them as Rust's own typed tools do (no executor). */
  static Composed composeRaw(JsonNode request, AgentHandlers handlers) {
    ObjectNode rest = request.deepCopy();
    JsonNode tools = rest.remove("tools");
    JsonNode workflows = rest.remove("workflows");
    AgentHandlers all = new AgentHandlers().withHostSubagents(handlers.hostSubagents).withHostPersistence(handlers.hostPersistence)
        .withStream(handlers.stream).withLifecycle(handlers.lifecycle).withModel(handlers.model).withDraftModel(handlers.draftModel)
        .withPolicyDecision(handlers.policyDecision).withToolStages(handlers.toolStages);
    List<HostPrimitive> ownTools = new ArrayList<>();
    AsRun.descriptors(tools).forEach(descriptor -> ownTools.add(descriptorOnly(descriptor)));
    ownTools.addAll(handlers.tools);
    List<HostPrimitive> ownWorkflows = new ArrayList<>();
    AsRun.descriptors(workflows).forEach(descriptor -> ownWorkflows.add(descriptorOnly(descriptor)));
    ownWorkflows.addAll(handlers.workflows);
    return compose(layerOf(rest), all.withTools(ownTools).withWorkflows(ownWorkflows));
  }

  private static HostPrimitive descriptorOnly(JsonNode descriptor) {
    HostPrimitive item = new HostPrimitive();
    item.descriptor = descriptor;
    return item;
  }

  static JsonNode runAgent(JsonNode request, AgentHandlers handlers, Cancellation cancel) {
    return AgentRun.supported(request, handlers) ? Host.toJson(AgentRun.run(request, handlers, cancel)) : runAgentRaw(request, handlers, cancel);
  }

  static CompletableFuture<JsonNode> runAgentAsync(JsonNode request, AgentHandlers handlers, Cancellation cancel) {
    return AgentRun.supported(request, handlers) ? AgentRun.runAsync(request, handlers, cancel).thenApply(Host::toJson) : runAgentAsyncRaw(request, handlers, cancel);
  }

  /** Opens one streamed agent run (the first pull starts it). */
  static RunnerStream openStream(JsonNode request, AgentHandlers handlers, Cancellation cancel) {
    return AgentRun.supported(request, handlers) ? new RunnerStream(AgentRun.stream(request, handlers, cancel), null) : new RunnerStream(null, openStreamRaw(request, handlers, cancel));
  }

  /** The runner's pull stream over the SDK's `AgentStream`: `result()` answers empty after an early stop. */
  static final class RunnerStream implements AutoCloseable {
    private final io.github.ishharness.AgentStream stream;
    private final RawStream raw;

    RunnerStream(io.github.ishharness.AgentStream stream, RawStream raw) {
      this.stream = stream;
      this.raw = raw;
    }

    String handleId() {
      return raw != null ? raw.handleId() : io.github.ishharness.Attach.streamHandle(stream);
    }

    Optional<StreamEvent> next() {
      return raw != null ? raw.next() : stream.next();
    }

    /** The events a for loop over the stream yields. */
    int loop() {
      int count = 0;
      if (raw != null) {
        while (raw.next().isPresent()) {
          count++;
        }
        return count;
      }
      for (StreamEvent ignored : stream) {
        count++;
      }
      return count;
    }

    Optional<io.github.ishharness.AgentRunResponse> result() {
      if (raw != null) {
        return raw.result();
      }
      try {
        io.github.ishharness.AgentRunResponse response = stream.result();
        JsonNode value = Host.toJson(response);
        return value == null || value.isNull() || value.isEmpty() ? Optional.empty() : Optional.of(response);
      } catch (IshError error) {
        throw error;
      }
    }

    @Override
    public void close() {
      if (raw != null) {
        raw.close();
      } else {
        stream.close();
      }
    }
  }

  static JsonNode runAgentRaw(JsonNode request, AgentHandlers handlers, Cancellation cancel) {
    Composed composed = composeRaw(request, handlers);
    return run(RUN_ENTRY, composed.request(), composed.routes(), null, cancel, false, composed.mask());
  }

  static CompletableFuture<JsonNode> runAgentAsyncRaw(JsonNode request, AgentHandlers handlers, Cancellation cancel) {
    Composed composed = composeRaw(request, handlers);
    return runAsync(RUN_ENTRY, composed.request(), composed.routes(), null, cancel, composed.mask());
  }

  /** Opens one streamed raw agent run (the first pull starts it). */
  static RawStream openStreamRaw(JsonNode request, AgentHandlers handlers, Cancellation cancel) {
    String id = nativeCall("agent.stream.open", Wire.object()).path("stream").asText();
    Composed composed = composeRaw(request, handlers);
    ObjectNode body = ((ObjectNode) composed.request()).deepCopy();
    body.put("stream_handle", id);
    Session session = new Session(composed.routes(), null, false, List.of());
    spawn(RUN_ENTRY, body, session, cancel, composed.mask());
    return new RawStream(id, session);
  }

  /** The runner's pull stream over a raw run: `result()` answers empty after an early stop. */
  static final class RawStream implements AutoCloseable {
    private final String id;
    private final Session session;
    private boolean closed;

    RawStream(String id, Session session) {
      this.id = id;
      this.session = session;
    }

    /** The number of the event answered last, which the next pull names. */
    private long answered;

    String handleId() {
      return id;
    }

    private ObjectNode body() {
      ObjectNode body = Wire.object();
      body.put("stream", id);
      return body;
    }

    Optional<StreamEvent> next() {
      try {
        JsonNode data = nativeCall("agent.stream.advance", body().put("after", answered));
        answered = data.path("sequence").asLong();
        JsonNode event = data.get("event");
        return event == null || event.isNull() ? Optional.empty() : Optional.of(StreamEventCodec.decode(event));
      } catch (IshError error) {
        throw session.withCause(error);
      }
    }

    Optional<io.github.ishharness.AgentRunResponse> result() {
      try {
        JsonNode value = nativeCall("agent.stream.result", body());
        return value == null || value.isNull() || value.isEmpty() ? Optional.empty() : Optional.of(Host.typed(io.github.ishharness.AgentRunResponse.class, value));
      } catch (IshError error) {
        throw session.withCause(error);
      }
    }

    @Override
    public void close() {
      if (closed) {
        return;
      }
      closed = true;
      try {
        nativeCall("agent.stream.close", body());
      } catch (RuntimeException error) {
        try {
          closeHandle(id);
        } catch (RuntimeException second) {
          error.addSuppressed(second);
        }
        throw error;
      }
      closeHandle(id);
    }
  }

  // ---- handlers ---------------------------------------------------------------------------------------------------

  /** A host handler over a plain function, blocking or asynchronous. */
  abstract static class Handler {
    final boolean asynchronous;

    Handler(boolean asynchronous) {
      this.asynchronous = asynchronous;
    }

    abstract Object invoke(String name, JsonNode arguments, Cancellation cancel, long id) throws Exception;

    Route route() {
      boolean async = asynchronous;
      return new Route() {
        @Override
        public JsonNode serve(String name, JsonNode arguments, Cancellation cancel, long id) throws Exception {
          Object value = invoke(name, arguments, cancel, id);
          if (value instanceof CompletableFuture<?> future) {
            value = future.get();
          }
          return value instanceof JsonNode node ? node : Wire.fromPlain(value);
        }

        @Override
        public boolean asynchronous() {
          return async;
        }
      };
    }
  }

  /** A host primitive: its wire descriptor and the handler that runs it. */
  static class HostPrimitive {
    JsonNode descriptor;
    Handler handler;
  }
}

/** Tool, workflow step, subagent, MCP handler, ...: `(name, arguments, cancel)`. */
final class ToolHandler extends Raw.Handler {
  @FunctionalInterface
  interface Blocking {
    Object apply(String name, JsonNode arguments, Cancellation cancel) throws Exception;
  }

  @FunctionalInterface
  interface Async {
    CompletableFuture<?> apply(String name, JsonNode arguments, Cancellation cancel) throws Exception;
  }

  private final Blocking blocking;
  private final Async async;

  private ToolHandler(Blocking blocking, Async async) {
    super(async != null);
    this.blocking = blocking;
    this.async = async;
  }

  static ToolHandler blocking(Blocking run) {
    return new ToolHandler(run, null);
  }

  static ToolHandler asynchronous(Async run) {
    return new ToolHandler(null, run);
  }

  @Override
  Object invoke(String name, JsonNode arguments, Cancellation cancel, long id) throws Exception {
    return async != null ? async.apply(name, arguments, cancel) : blocking.apply(name, arguments, cancel);
  }
}

/** Stream events: `(event, cancel)`, the event typed. */
final class StreamHandler extends Raw.Handler {
  @FunctionalInterface
  interface Blocking {
    void apply(StreamEvent event, Cancellation cancel) throws Exception;
  }

  private final Blocking run;

  private StreamHandler(Blocking run) {
    super(false);
    this.run = run;
  }

  static StreamHandler blocking(Blocking run) {
    return new StreamHandler(run);
  }

  void call(StreamEvent event) throws Exception {
    run.apply(event, new Cancellation());
  }

  @Override
  Object invoke(String name, JsonNode arguments, Cancellation cancel, long id) throws Exception {
    run.apply(StreamEventCodec.decode(arguments), cancel);
    return null;
  }
}

/** Lifecycle hook: `(LifecycleRequest, cancel)`. */
final class LifecycleHandler extends Raw.Handler {
  @FunctionalInterface
  interface Blocking {
    Object apply(LifecycleRequest request, Cancellation cancel) throws Exception;
  }

  private final Blocking run;

  private LifecycleHandler(Blocking run) {
    super(false);
    this.run = run;
  }

  static LifecycleHandler blocking(Blocking run) {
    return new LifecycleHandler(run);
  }

  Object call(LifecycleRequest request) throws Exception {
    return run.apply(request, new Cancellation());
  }

  @Override
  Object invoke(String name, JsonNode arguments, Cancellation cancel, long id) throws Exception {
    return run.apply(LifecycleRequestCodec.decode(arguments), cancel);
  }
}

/** The chunk sink of a host model: partial text streamed to Rust before the handler returns. */
final class ModelChunks {
  private final long id;
  private final io.github.ishharness.ModelChunks sdk;

  ModelChunks(long id) {
    this.id = id;
    this.sdk = null;
  }

  ModelChunks(io.github.ishharness.ModelChunks sdk) {
    this.id = 0;
    this.sdk = sdk;
  }

  void send(String text) {
    if (sdk != null) {
      sdk.send(text);
    } else {
      Raw.lib().callbackChunk(id, text);
    }
  }
}

/** Host model: `(HostModelRequest, chunks, cancel)`. */
final class ModelHandler extends Raw.Handler {
  @FunctionalInterface
  interface Blocking {
    ModelResponse apply(HostModelRequest request, ModelChunks chunks, Cancellation cancel) throws Exception;
  }

  private final Blocking run;

  private ModelHandler(Blocking run) {
    super(false);
    this.run = run;
  }

  static ModelHandler blocking(Blocking run) {
    return new ModelHandler(run);
  }

  ModelResponse call(HostModelRequest request, io.github.ishharness.ModelChunks chunks) throws Exception {
    return run.apply(request, new ModelChunks(chunks), new Cancellation());
  }

  @Override
  Object invoke(String name, JsonNode arguments, Cancellation cancel, long id) throws Exception {
    return ModelResponseCodec.encode(run.apply(HostModelRequestCodec.decode(arguments), new ModelChunks(id), cancel));
  }
}

/** Host policy decision: `(request JSON, cancel)`. */
final class PolicyDecisionHandler extends Raw.Handler {
  @FunctionalInterface
  interface Blocking {
    Object apply(JsonNode request, Cancellation cancel) throws Exception;
  }

  private final Blocking run;

  private PolicyDecisionHandler(Blocking run) {
    super(false);
    this.run = run;
  }

  static PolicyDecisionHandler blocking(Blocking run) {
    return new PolicyDecisionHandler(run);
  }

  Object call(JsonNode request) throws Exception {
    return run.apply(request, new Cancellation());
  }

  @Override
  Object invoke(String name, JsonNode arguments, Cancellation cancel, long id) throws Exception {
    return run.apply(arguments, cancel);
  }
}

/** Host storage connector: `(request JSON, cancel)`. */
final class StorageHandler extends Raw.Handler {
  @FunctionalInterface
  interface Blocking {
    Object apply(JsonNode request, Cancellation cancel) throws Exception;
  }

  private final Blocking run;

  private StorageHandler(Blocking run) {
    super(false);
    this.run = run;
  }

  static StorageHandler blocking(Blocking run) {
    return new StorageHandler(run);
  }

  @Override
  Object invoke(String name, JsonNode arguments, Cancellation cancel, long id) throws Exception {
    return run.apply(arguments, cancel);
  }
}

/** A host tool: its wire descriptor and its handler. */
final class HostTool extends Raw.HostPrimitive {
  HostTool withDescriptor(JsonNode value) {
    descriptor = value;
    return this;
  }

  HostTool withHandler(Raw.Handler value) {
    handler = value;
    return this;
  }
}

/** A host workflow: its wire descriptor and its handler. */
final class HostWorkflow extends Raw.HostPrimitive {
  HostWorkflow withDescriptor(JsonNode value) {
    descriptor = value;
    return this;
  }

  HostWorkflow withHandler(Raw.Handler value) {
    handler = value;
    return this;
  }
}

/** A host subagent: its wire descriptor and its handler. */
final class HostSubagent extends Raw.HostPrimitive {
  HostSubagent withDescriptor(JsonNode value) {
    descriptor = value;
    return this;
  }

  HostSubagent withHandler(Raw.Handler value) {
    handler = value;
    return this;
  }
}

/** The host handlers of one raw agent run, by role. */
final class AgentHandlers {
  List<Raw.HostPrimitive> tools = new ArrayList<>();
  List<Raw.HostPrimitive> workflows = new ArrayList<>();
  List<Raw.HostPrimitive> hostSubagents = new ArrayList<>();
  Map<String, ToolHandler> hostPersistence = new LinkedHashMap<>();
  StreamHandler stream;
  LifecycleHandler lifecycle;
  ModelHandler model;
  ModelHandler draftModel;
  PolicyDecisionHandler policyDecision;
  ToolHandler toolStages;

  AgentHandlers withTools(List<? extends Raw.HostPrimitive> value) {
    tools = new ArrayList<>(value);
    return this;
  }

  AgentHandlers withWorkflows(List<? extends Raw.HostPrimitive> value) {
    workflows = new ArrayList<>(value);
    return this;
  }

  AgentHandlers withHostSubagents(List<? extends Raw.HostPrimitive> value) {
    hostSubagents = new ArrayList<>(value);
    return this;
  }

  AgentHandlers withHostPersistence(Map<String, ToolHandler> value) {
    hostPersistence = new LinkedHashMap<>(value);
    return this;
  }

  AgentHandlers withStream(StreamHandler value) {
    stream = value;
    return this;
  }

  AgentHandlers withLifecycle(LifecycleHandler value) {
    lifecycle = value;
    return this;
  }

  AgentHandlers withModel(ModelHandler value) {
    model = value;
    return this;
  }

  AgentHandlers withDraftModel(ModelHandler value) {
    draftModel = value;
    return this;
  }

  AgentHandlers withPolicyDecision(PolicyDecisionHandler value) {
    policyDecision = value;
    return this;
  }

  AgentHandlers withToolStages(ToolHandler value) {
    toolStages = value;
    return this;
  }
}

/** A Rust handle and its operations: `call(method, request)` calls `<prefix>.<method>` with the handle; `close()` releases it once. */
final class Over implements AutoCloseable {
  private final String handle;
  private final String prefix;
  private final JsonNode created;
  final Raw.Session session;
  private boolean closed;

  Over(String handle, String prefix, JsonNode created, Raw.Session session) {
    this.handle = handle;
    this.prefix = prefix;
    this.created = created;
    this.session = session;
  }

  /** A handle the runner does not own (closing it is a no-op). */
  static Over borrow(String handle, String prefix) {
    Over over = new Over(handle, prefix, null, null);
    over.closed = true;
    return over;
  }

  JsonNode opened() {
    return created;
  }

  String handleId() {
    return handle;
  }

  JsonNode call(String method, JsonNode request) {
    ObjectNode fixed = Wire.object();
    fixed.put("handle", handle);
    return Host.call(prefix + "." + method, Raw.layered(request == null ? Wire.object() : request, fixed));
  }

  @Override
  public void close() {
    if (!closed) {
      closed = true;
      Raw.closeHandle(handle);
    }
  }
}
