"""Java emission of the bespoke calls: the host functions (Tool, Subagent and their async forms, the routes that serve them), the agent run and
stream, the calls that serve host functions (handlers, callback entry points, the graph run) and the retained entry points (Fleet, HttpServer,
the persistence connector). Generated from `classes` and `runtime` of the description; nothing here decides behaviour (Rust does)."""

from __future__ import annotations

from java_util import ALL_IMPORTS, FUNCTIONS, constructors, getter, head, ident, javadoc, lit, pascal, setter

AITER = """\
  /** Asynchronous iteration: a publisher whose subscriber pulls one event through `nextAsync` for every unit it requests. */
  public Flow.Publisher<EVT> aiter() {
    return subscriber -> subscriber.onSubscribe(new Pulls(subscriber));
  }

  /** One subscriber's pulls: each unit of demand is one `nextAsync`; the end of the stream completes the subscriber. */
  private final class Pulls implements Flow.Subscription {
    private final Flow.Subscriber<? super EVT> subscriber;
    private final AtomicLong demand = new AtomicLong();
    private final AtomicBoolean running = new AtomicBoolean();
    private volatile boolean stopped;

    Pulls(Flow.Subscriber<? super EVT> subscriber) {
      this.subscriber = subscriber;
    }

    @Override
    public void request(long n) {
      demand.addAndGet(n);
      drain();
    }

    @Override
    public void cancel() {
      boolean already = stopped;
      stopped = true;
      Optional.of(already).filter(done -> !done).ifPresent(first -> closeAsync());
    }

    private void drain() {
      Optional.of(running).filter(flag -> flag.compareAndSet(false, true)).ifPresent(flag -> nextAsync().whenComplete(this::deliver));
    }

    private void deliver(Optional<EVT> event, Throwable error) {
      Optional.ofNullable(error).ifPresentOrElse(this::fail, () -> event.ifPresentOrElse(this::emit, this::finish));
    }

    private void emit(EVT item) {
      Optional.of(this).filter(pulls -> !pulls.stopped).ifPresent(pulls -> subscriber.onNext(item));
      boolean more = !stopped && demand.decrementAndGet() > 0;
      running.set(false);
      Optional.of(more).filter(again -> again).ifPresent(again -> drain());
    }

    private void fail(Throwable error) {
      stopped = true;
      subscriber.onError(error);
    }

    private void finish() {
      stopped = true;
      subscriber.onComplete();
    }
  }
}
"""

ROUTE_KINDS = {
    # signature -> how the arguments of a request reach the function and how its result goes back
    "tool": "tool", "tool_stage": "tool", "event": "event", "lifecycle": "lifecycle", "model": "model", "policy": "policy", "storage": "storage", "storage_close": "storage_close",
}


class CallsMixin:
    # ---- Tool and Subagent: the asynchronous form is a subclass over the same members ----
    def class_extras(self, c: dict) -> str:
        if any((p.get("stored") or p.get("stored_as")) for m in c.get("methods", []) for p in m["params"]):
            return ("  private final Map<String, Session.Route> nodes = new java.util.concurrent.ConcurrentHashMap<>();\n\n"
                    "  /** The functions of the nodes added so far, by the handler name Rust calls. */\n  Map<String, Session.Route> nodes() {\n    return nodes;\n  }\n\n")
        if c["name"] not in ("Tool", "Subagent"):
            return ""
        n = c["name"]
        fn = "BiFunction<ObjectNode, Cancellation, CompletableFuture<Object>>"
        return (f"  private {fn} asyncFunction;\n\n"
                f"  /** The asynchronous function of an {n}-kind value made by the async class (null for a blocking {n}). */\n  void asyncFunction({fn} function) {{\n    this.asyncFunction = function;\n  }}\n\n"
                f"  /** The asynchronous function, or null for a blocking {n}. */\n  {fn} asyncFunction() {{\n    return asyncFunction;\n  }}\n\n"
                f"  /** Whether the function is asynchronous (it does not hold a run thread). */\n  public boolean isAsync() {{\n    return asyncFunction != null;\n  }}\n\n")

    def subclass_java(self, c: dict) -> str:
        n, base = c["name"], c["extends"]
        parent = self.classes[base]
        positional = [m for m in parent["members"] if m.get("positional")]
        fn = "BiFunction<ObjectNode, Cancellation, CompletableFuture<Object>>"
        params = ", ".join((f"{fn} function" if m["name"] == "function" else f"{self.member_ty(m)} {ident(m['name'])}") for m in positional)
        sync = "BiFunction<ObjectNode, Cancellation, Object>"
        supers = ", ".join((f"({sync}) null" if m["name"] == "function" else ident(m["name"])) for m in positional)
        return (head() + ALL_IMPORTS + javadoc(c["doc"] or f"A {base} whose function is asynchronous: it answers with a future and does not hold a run thread.")
                + f"public final class {n} extends {base} {{\n  /** An {n} with its required members. */\n  public {n}({params}) {{\n    super({supers});\n    asyncFunction(function);\n  }}\n}}\n")

    # ---- Routes: functions to the routes Rust's requests are served by ----
    def routes_files(self) -> dict[str, str]:
        t = self.T
        for needed in ("StreamEvent", "LifecycleRequest", "HostModelRequest", "ModelResponse", "StorageRequest"):
            if needed not in t:
                raise SystemExit(f"the description has no type {needed} (runtime.functions)")
        storage = self.dec_call({"k": "type", "name": "StorageRequest"}, "arguments")
        routes = (
            head() + ALL_IMPORTS + javadoc("Serves Rust's requests with the functions the host gave: each factory turns one public function into the route of one callback.")
            + "final class Routes {\n  private Routes() {}\n\n"
            "  /** The route of a function over a JSON arguments object (a tool, subagent, graph node, side effect, engine, fallback or status lookup). */\n"
            "  static Session.Route function(BiFunction<ObjectNode, Cancellation, Object> function) {\n"
            "    return (name, arguments, cancel, id) -> Session.work(cancel, () -> CompletableFuture.completedFuture(Wire.fromPlain(function.apply(Wire.asObjectNode(arguments), cancel))), false);\n  }\n\n"
            "  /** The route of an asynchronous function over a JSON arguments object. */\n"
            "  static Session.Route asyncFunction(BiFunction<ObjectNode, Cancellation, CompletableFuture<Object>> function) {\n"
            "    return (name, arguments, cancel, id) -> Session.work(cancel, () -> function.apply(Wire.asObjectNode(arguments), cancel).thenApply(Wire::fromPlain), true);\n  }\n\n"
            "  /** The route of a tool, blocking or asynchronous. */\n  static Session.Route tool(Tool tool) {\n"
            "    return tool.isAsync() ? asyncFunction(tool.asyncFunction()) : function(tool.getFunction());\n  }\n\n"
            "  /** The route of a subagent, blocking or asynchronous. */\n  static Session.Route subagent(Subagent subagent) {\n"
            "    return subagent.isAsync() ? asyncFunction(subagent.asyncFunction()) : function(subagent.getFunction());\n  }\n\n"
            "  /** The route of `Agent.on_event`. */\n  static Session.Route event(Consumer<StreamEvent> function) {\n"
            "    return (name, arguments, cancel, id) -> Session.work(cancel, () -> {\n      function.accept(" + self.dec_call({"k": "type", "name": "StreamEvent"}, "arguments") + ");\n      return CompletableFuture.completedFuture(NullNode.getInstance());\n    }, false);\n  }\n\n"
            "  /** The route of `Agent.on_lifecycle`. */\n  static Session.Route lifecycle(Function<LifecycleRequest, Object> function) {\n"
            "    return (name, arguments, cancel, id) -> Session.work(cancel, () -> CompletableFuture.completedFuture(Wire.fromPlain(function.apply(" + self.dec_call({"k": "type", "name": "LifecycleRequest"}, "arguments") + "))), false);\n  }\n\n"
            "  /** The route of `Agent.policy_handler`. */\n  static Session.Route policy(Function<Object, Object> function) {\n"
            "    return (name, arguments, cancel, id) -> Session.work(cancel, () -> CompletableFuture.completedFuture(Wire.fromPlain(function.apply(Wire.toPlain(arguments)))), false);\n  }\n\n"
            "  /** The route of a host model: blocking. */\n  static Session.Route model(BiFunction<HostModelRequest, ModelChunks, ModelResponse> function) {\n"
            "    return (name, arguments, cancel, id) -> Session.work(cancel, () -> CompletableFuture.completedFuture(" + self.encode_call({"k": "type", "name": "ModelResponse"}, "function.apply(" + self.dec_call({"k": "type", "name": "HostModelRequest"}, "arguments") + ", new ModelChunks(Ish.library(), id))") + "), false);\n  }\n\n"
            "  /** The route of a host model: asynchronous. */\n  static Session.Route asyncModel(BiFunction<HostModelRequest, ModelChunks, CompletableFuture<ModelResponse>> function) {\n"
            "    return (name, arguments, cancel, id) -> Session.work(cancel, () -> function.apply(" + self.dec_call({"k": "type", "name": "HostModelRequest"}, "arguments") + ", new ModelChunks(Ish.library(), id)).thenApply(response -> " + self.encode_call({"k": "type", "name": "ModelResponse"}, "response") + "), true);\n  }\n\n"
            "  /** The route of a storage connector. */\n  static Session.Route storage(Function<StorageRequest, Object> function) {\n"
            "    return (name, arguments, cancel, id) -> Session.work(cancel, () -> CompletableFuture.completedFuture(Wire.fromPlain(function.apply(" + storage + "))), false);\n  }\n\n"
            "  /** The route of the connector's close notice. */\n  static Session.Route storageClose(Runnable function) {\n"
            "    return (name, arguments, cancel, id) -> Session.work(cancel, () -> {\n      function.run();\n      return CompletableFuture.completedFuture(NullNode.getInstance());\n    }, false);\n  }\n\n"
            "  /** The route that serves every callback name from a table (a name not in the table is not registered). */\n  static Session.Route table(Map<String, Session.Route> routes) {\n"
            "    return (name, arguments, cancel, id) -> Optional.ofNullable(routes.get(name)).orElseThrow(() -> Ish.require(\"handler\", \"not_registered\", name)).serve(name, arguments, cancel, id);\n  }\n\n"
            "  /** The route of one reserved callback name whose requests pick the function by the member `field` of their arguments. */\n"
            "  static Session.Route selected(Map<String, Session.Route> routes, String field, String subject) {\n"
            "    return (name, arguments, cancel, id) -> {\n      String key = Wire.field(arguments, field).map(Wire::asString).orElse(null);\n"
            "      return Optional.ofNullable(key).map(routes::get).orElseThrow(() -> Ish.require(subject, \"not_registered\", key)).serve(key, arguments, cancel, id);\n    };\n  }\n}\n")
        return {"Routes.java": routes}

    # ---- the agent stream ----
    def stream_java(self) -> str:
        evt = "StreamEvent"
        decode_event = self.dec_call({"k": "type", "name": evt}, "node")
        demand = "AgentStreamDemandResponse"
        if demand not in self.T:
            raise SystemExit("the description has no AgentStreamDemandResponse type")
        return (head() + ALL_IMPORTS + "import java.util.Iterator;\nimport java.util.concurrent.Flow;\nimport java.util.concurrent.atomic.AtomicBoolean;\nimport java.util.concurrent.atomic.AtomicLong;\nimport java.util.stream.Stream;\n\n"
                + javadoc("One Rust pull stream of an agent run: synchronous iteration (a for loop), asynchronous iteration (`nextAsync`, `aiter`), `result` and `close`. The run starts with the first pull.")
                + f"public final class AgentStream implements Iterable<{evt}>, AutoCloseable {{\n"
                "  private final HandleCell stream;\n  private final Session session;\n\n"
                "  AgentStream(HandleCell stream, Session session) {\n    this.stream = stream;\n    this.session = session;\n  }\n\n"
                "  private ObjectNode request() {\n    ObjectNode body = Wire.object();\n    body.put(\"stream\", stream.id());\n    return body;\n  }\n\n"
                f"  /** Takes the next event; empty at the end (`agent.stream.advance`). */\n  public Optional<{evt}> next() {{\n"
                "    try {\n      JsonNode data = Ish.call(\"agent.stream.advance\", request());\n"
                f"      return Wire.field(data, \"event\").map(node -> {decode_event});\n"
                "    } catch (IshError error) {\n      session.withCause(error);\n      throw error;\n    }\n  }\n\n"
                f"  /** The async counterpart of `next`: the asynchronous iteration. */\n  public CompletableFuture<Optional<{evt}>> nextAsync() {{\n    return Ish.async(this::next);\n  }}\n\n"
                f"  /** Adds `n` to the outstanding demand (`agent.stream.demand`). */\n  public {demand} demand(long n) {{\n    ObjectNode body = request();\n    body.put(\"n\", n);\n    return {self.dec_call({'k': 'type', 'name': demand}, 'Ish.call(\"agent.stream.demand\", body)')};\n  }}\n\n"
                f"  /** The async counterpart of `demand`. */\n  public CompletableFuture<{demand}> demandAsync(long n) {{\n    return Ish.async(() -> demand(n));\n  }}\n\n"
                "  /** Waits for the run and returns its response; Rust refuses it (`stream_not_finished`) before the stream ended (`agent.stream.result`). */\n  public AgentRunResponse result() {\n"
                "    try {\n      JsonNode data = Ish.call(\"agent.stream.result\", request());\n"
                f"      return {self.dec_call({'k': 'type', 'name': 'AgentRunResponse'}, 'data')};\n"
                "    } catch (IshError error) {\n      session.withCause(error);\n      throw error;\n    }\n  }\n\n"
                "  /** The async counterpart of `result`. */\n  public CompletableFuture<AgentRunResponse> resultAsync() {\n    return Ish.async(this::result);\n  }\n\n"
                "  /** Stops the stream early and releases it (`agent.stream.close`, `handle.close`). Idempotent. */\n  @Override\n  public void close() {\n"
                "    if (!stream.isClosed()) {\n      try {\n        Ish.call(\"agent.stream.close\", request());\n      } catch (RuntimeException error) {\n        releaseAfter(error);\n        throw error;\n      }\n    }\n    stream.close();\n  }\n\n"
                "  /** Rust's close failed: the local handle is released all the same and Rust's error is the one raised. */\n  private void releaseAfter(RuntimeException error) {\n    try {\n      stream.close();\n    } catch (RuntimeException second) {\n      error.addSuppressed(second);\n    }\n  }\n\n"
                "  /** The async counterpart of `close`. */\n  public CompletableFuture<Void> closeAsync() {\n    return Ish.async(() -> {\n      close();\n      return null;\n    });\n  }\n\n"
                f"  /** Synchronous iteration: calls `next` until the end. */\n  @Override\n  public Iterator<{evt}> iterator() {{\n    return Stream.generate(this::next).takeWhile(Optional::isPresent).map(Optional::get).iterator();\n  }}\n\n"
                + AITER.replace("EVT", evt))

    # ---- the agent: Host (what serves a run) and compose ----
    def agent_members(self) -> list[dict]:
        return self.d["runtime"]["agent"]["members"]

    def agent_member_ty(self, m: dict) -> str:
        """The Java type of an agent host member (also the type of the same member of the per-run options)."""
        kind = m["kind"]
        if kind == "tools":
            return "List<Tool>"
        if kind == "subagents":
            return "List<Subagent>"
        sig = m["signature"]
        blocking, asynchronous = FUNCTIONS[sig]
        ty = asynchronous if m.get("async_function") else blocking
        return f"Map<String, {blocking}>" if kind == "functions_by_name" else ty

    def route_expr(self, m: dict, var: str) -> str:
        sig = m["signature"]
        if sig in ("tool", "tool_stage"):
            return f"Routes.function({var})"
        if sig == "model":
            return f"Routes.asyncModel({var})" if m.get("async_function") else f"Routes.model({var})"
        return f"Routes.{sig}({var})"

    def agents_java(self) -> str:
        members = self.agent_members()
        fields = ", ".join(f"{self.agent_member_ty(m)} {ident(m['name'])}" for m in members)
        lists = [m for m in members if m["kind"] in ("tools", "subagents")]
        listed = []
        for m in lists:
            n = ident(m["name"])
            item = m["item"]
            route = "Routes.tool(item)" if item == "Tool" else "Routes.subagent(item)"
            served = "true" if m["fact"] != "host_subagent" else "false"
            listed.append(f"      host -> Optional.ofNullable(host.{n}()).stream().flatMap(List::stream).map(item -> new Listed({lit(m['fact'])}, item.getName(), item.wire(), {route}, {served}))")
        slots = []
        for m in members:
            if m["kind"] != "function":
                continue
            n = ident(m["name"])
            field = ("draft_model_provider" if m["name"].startswith("draft") else "model_provider") if m["signature"] == "model" else None
            slots.append(f"      new Slot({lit(m['callback'])}, {m['mask']}, {lit(field) if field else 'null'}, Host::{n}, host -> {self.route_expr(m, f'host.{n}()')})")
        hooks = next(m for m in members if m["kind"] == "functions_by_name")
        hooks_n = ident(hooks["name"])
        sub = next(m for m in members if m["kind"] == "subagents")
        return (head() + ALL_IMPORTS + "import java.util.stream.IntStream;\nimport java.util.stream.Stream;\n\n" + javadoc("Reports the host's facts to `agent.request.compose` and builds the table of functions Rust's answer names.")
                + "final class Agents {\n"
                f"  /** The functions that serve one run: the agent's own, replaced member by member by those the run's options set. */\n  record Host({fields}) {{}}\n\n"
                "  /** The composed request, the routes by callback name and the callback mask. */\n  record Composed(JsonNode request, Map<String, Session.Route> routes, int mask) {}\n\n"
                "  /** One tool, workflow or subagent the host serves: what Rust is told and the route that serves it. */\n  private record Listed(String kind, String name, JsonNode descriptor, Session.Route route, boolean served) {}\n\n"
                "  /** One host function member: its callback name, mask bit, the provider field it announces (a model) and how to read and serve it. */\n"
                "  private record Slot(String callback, int mask, String provider, Function<Host, Object> value, Function<Host, Session.Route> route) {}\n\n"
                "  private static final List<Function<Host, Stream<Listed>>> LISTS = List.of(\n" + ",\n".join(listed) + ");\n\n"
                "  private static final List<Slot> SLOTS = List.of(\n" + ",\n".join(slots) + ");\n\n"
                "  private Agents() {}\n\n"
                "  private static ObjectNode primitive(Listed item) {\n    ObjectNode primitive = Wire.object();\n    primitive.put(\"kind\", item.kind());\n"
                "    primitive.put(\"name\", item.name());\n    primitive.put(\"has_executor\", true);\n    primitive.set(\"descriptor\", item.descriptor());\n    return primitive;\n  }\n\n"
                "  private static ObjectNode provider(String field, JsonNode config) {\n    ObjectNode argument = Wire.object();\n    argument.put(\"field\", field);\n    argument.put(\"host_provider\", true);\n"
                "    Optional.ofNullable(config).ifPresent(given -> argument.set(\"config\", given));\n    return argument;\n  }\n\n"
                "  /** Asks Rust to compose the request (`agent.request.compose`) from what the host serves, and serves exactly what Rust's answer names. */\n"
                "  static Composed compose(JsonNode request, Host host, JsonNode config) {\n"
                "    ObjectNode payload = Wire.object();\n    payload.set(\"request\", request);\n    ObjectNode facts = payload.putObject(\"host\");\n"
                "    ArrayNode primitives = facts.putArray(\"primitives\");\n    ArrayNode models = facts.putArray(\"model_arguments\");\n"
                "    List<Listed> items = LISTS.stream().flatMap(list -> list.apply(host)).toList();\n"
                "    items.forEach(item -> primitives.add(primitive(item)));\n"
                f"    facts.set(\"persistence_hooks\", Wire.listOf(Wire::str).apply(Wire.namesOf(host.{hooks_n}())));\n"
                "    SLOTS.stream().filter(slot -> slot.provider() != null && slot.value().apply(host) != null).forEach(slot -> models.add(provider(slot.provider(), config)));\n"
                "    JsonNode composed = Ish.call(\"agent.request.compose\", payload);\n"
                "    List<String> order = Wire.readList(Wire::asString).apply(composed.path(\"primitive_order\"));\n"
                "    Map<String, Session.Route> routes = new HashMap<>();\n    Map<String, Session.Route> subagents = new HashMap<>();\n"
                "    IntStream.range(0, Math.min(order.size(), items.size())).forEach(index -> (items.get(index).served() ? routes : subagents).put(order.get(index), items.get(index).route()));\n"
                f"    routes.put({lit(sub['callback'])}, Routes.selected(subagents, {lit(sub['select'])}, \"subagent\"));\n"
                f"    Map<String, Session.Route> hooks = new HashMap<>();\n    Optional.ofNullable(host.{hooks_n}()).ifPresent(given -> given.forEach((name, function) -> hooks.put(name, Routes.function(function))));\n"
                f"    routes.put({lit(hooks['callback'])}, Routes.selected(hooks, {lit(hooks['select'])}, \"host_persistence\"));\n"
                "    List<Slot> served = SLOTS.stream().filter(slot -> slot.value().apply(host) != null).toList();\n"
                "    served.forEach(slot -> routes.put(slot.callback(), slot.route().apply(host)));\n"
                "    return new Composed(composed.path(\"request\"), routes, served.stream().mapToInt(Slot::mask).reduce(0, (left, right) -> left | right));\n  }\n}\n")

    def agent_methods(self, c: dict, m: dict) -> str:
        name, call = m["name"], m["call"]
        members = self.agent_members()
        picks = ",\n        ".join(f"pick(given.{getter(ident(x['name']))}(), {ident(x['name'])})" for x in members)
        has_config = any(x["name"] == "model_config" for x in c["members"])
        config = ("pick(given.getModelConfig(), modelConfig)" if has_config else "null")
        prompt_key = call.get("prompt_key") or "user_prompt"
        entry = call["entry"]
        out = []
        if name == "run":
            out.append(
                "  private static <T> T pick(T given, T own) {\n    return given != null ? given : own;\n  }\n\n"
                "  private Agents.Composed compose(String prompt, AgentRunRequest options) {\n"
                "    ObjectNode fixed = Wire.object();\n"
                f"    fixed.put({lit(prompt_key)}, prompt);\n"
                f"    AgentRunRequest given = Wire.orNew(options, AgentRunRequest::new);\n"
                f"    JsonNode request = Ish.layer(wire(), {self.encode_call({'k': 'type', 'name': 'AgentRunRequest'}, 'given')}, fixed);\n"
                "    Agents.Host host = new Agents.Host(\n        " + picks + ");\n"
                f"    Object config = {config};\n"
                "    return Agents.compose(request, host, Optional.ofNullable(config).map(Wire::fromPlain).orElse(null));\n  }\n\n"
                f"  private AgentRunResponse runWith(String prompt, AgentRunRequest options, Cancellation cancel, boolean allowAsync) {{\n"
                "    Agents.Composed composed = compose(prompt, options);\n    Session session = new Session(composed.routes(), null, allowAsync, List.of());\n"
                f"    return {self.dec_call({'k': 'type', 'name': 'AgentRunResponse'}, f'Calls.run({lit(entry)}, composed.request(), session, cancel, composed.mask())')};\n  }}\n\n"
                "  /** Runs the agent on a prompt and returns its response (`agent.run`). */\n  public AgentRunResponse run(String prompt) {\n    return runWith(prompt, null, null, false);\n  }\n\n"
                "  /** Runs the agent on a prompt with per-run options (any member of this agent can be overridden for the run; `cancellation` stops it). */\n  public AgentRunResponse run(String prompt, AgentRunRequest options) {\n"
                "    return runWith(prompt, options, options == null ? null : options.getCancellation(), false);\n  }\n\n"
                "  /** The async counterpart of `run`. */\n  public CompletableFuture<AgentRunResponse> runAsync(String prompt) {\n    return Ish.async(new Cancellation(), c -> runWith(prompt, null, c, true));\n  }\n\n"
                "  /** The async counterpart of `run`: cancelling the future cancels the run. */\n  public CompletableFuture<AgentRunResponse> runAsync(String prompt, AgentRunRequest options) {\n"
                "    return Ish.async(options == null ? null : options.getCancellation(), c -> runWith(prompt, options, c, true));\n  }\n\n")
        elif name == "stream":
            out.append(
                f"  private AgentStream streamWith(String prompt, AgentRunRequest options, Cancellation cancel, boolean allowAsync) {{\n"
                "    JsonNode opened = Ish.call(\"agent.stream.open\", Wire.object());\n    String id = Wire.get(opened, \"stream\", Wire::asString);\n"
                "    Agents.Composed composed = compose(prompt, options);\n    ObjectNode body = ((ObjectNode) composed.request()).deepCopy();\n    body.put(\"stream_handle\", id);\n"
                "    Session session = new Session(composed.routes(), null, allowAsync, List.of());\n"
                f"    Calls.start({lit(entry)}, body, session, cancel, composed.mask());\n"
                "    return new AgentStream(HandleCell.of(id, null, \"stream\"), session);\n  }\n\n"
                "  /** Starts an agent stream on a prompt (`agent.stream.open`, then the stream entry point with the stream's handle); the run starts with the first pull. */\n  public AgentStream stream(String prompt) {\n    return streamWith(prompt, null, null, false);\n  }\n\n"
                "  /** Starts an agent stream with per-run options. */\n  public AgentStream stream(String prompt, AgentRunRequest options) {\n"
                "    return streamWith(prompt, options, options == null ? null : options.getCancellation(), false);\n  }\n\n"
                "  /** The async counterpart of `stream`. */\n  public CompletableFuture<AgentStream> streamAsync(String prompt) {\n    return Ish.async(new Cancellation(), c -> streamWith(prompt, null, c, true));\n  }\n\n"
                "  /** The async counterpart of `stream`. */\n  public CompletableFuture<AgentStream> streamAsync(String prompt, AgentRunRequest options) {\n"
                "    return Ish.async(options == null ? null : options.getCancellation(), c -> streamWith(prompt, options, c, true));\n  }\n\n")
        else:
            out.append(self.agent_validate(c, m))
        return "".join(out)

    def agent_validate(self, c: dict, m: dict) -> str:
        op = m["call"]["op"]
        key = m["call"].get("members_key")
        return ("  /** Checks this agent definition without running it (`" + op + "`). */\n  public void validate() {\n"
                + (f"    ObjectNode body = Wire.object();\n    body.set({lit(key)}, wire());\n    Ish.call({lit(op)}, body);\n" if key else f"    Ish.call({lit(op)}, wire());\n")
                + "  }\n\n  /** The async counterpart of `validate`. */\n  public CompletableFuture<Void> validateAsync() {\n    return Ish.async(() -> {\n      validate();\n      return null;\n    });\n  }\n\n")

    # ---- bespoke methods ----
    def bespoke_method(self, c: dict, m: dict) -> str:
        kind = m["call"]["kind"]
        if c["name"] == "Agent" and kind in ("agent_run", "agent_stream", "self_request"):
            return self.agent_methods(c, m)
        if kind == "connector":
            return self.connector_method(c, m)
        raise SystemExit(f"{c['name']}.{m['name']}: call kind {kind!r} is not emitted yet")

    def create_entry(self, c: dict, creator: dict) -> str:
        """The creator of a class whose handle a retained entry point opens: the host functions of its members serve the session until its closed notice."""
        sess = creator["session"]
        handlers = sess["handlers"]
        lines = ["    ObjectNode body = wire();\n    Map<String, Session.Route> routes = new HashMap<>();\n    List<String> names = new ArrayList<>();\n"]
        for mem in c["members"]:
            h = mem.get("host")
            if not h or h["kind"] not in ("tools", "subagents"):
                continue
            var, item = ident(mem["name"]), h["item"]
            route = "Routes.tool(item)" if h["kind"] == "tools" else "Routes.subagent(item)"
            lines.append(f"    if ({var} != null) {{\n      for ({item} item : {var}) {{\n        routes.put(item.getName(), {route});\n        names.add(item.getName());\n      }}\n    }}\n")
        lines.append(f"    body.set({lit(handlers['names_field'])}, Wire.listOf(Wire::str).apply(names));\n")
        lines.append(f"    Session session = new Session(routes, null, true, List.of({lit(creator['close_notice'])}));\n"
                     f"    JsonNode data = Calls.open({lit(creator['session']['entry'])}, body, session);\n    created = data;\n"
                     f"    return Wire.handleOf(Wire.get(data, {lit(creator['handle_response_field'])}, Wire::asString));\n")
        return "  private String create() {\n" + "".join(lines) + "  }\n\n"

    def connector_method(self, c: dict, m: dict) -> str:
        con = self.d["runtime"]["connector"]
        req = m["request"]
        name = ident(m["name"])
        fn = next(p for p in m["params"] if p["kind"] == "function")
        fvar = ident(fn["name"])
        ty = self.param_ty(fn)
        has_options = bool(m["options"]["host"] or m["options"]["members"])
        close = next((p for p in m["options"]["host"] if p["kind"] == "function"), None)
        cls = m["result"]["class"]
        impl = (f"  private static {cls} {name}With({ty} {fvar}" + (f", {req} options" if has_options else "") + ") {\n"
                + (f"    ObjectNode body = options == null ? Wire.object() : Wire.body({self.encode_call({'k': 'type', 'name': req}, 'options')});\n" if has_options else "    ObjectNode body = Wire.object();\n")
                + f"    Map<String, Session.Route> routes = new HashMap<>();\n    routes.put(\"__ish_storage\", Routes.{fn['signature']}({fvar}));\n"
                + f"    Session session = new Session(routes, null, true, List.of({lit(con['close_notice'])}));\n"
                + (f"    {self.param_ty(close)} {ident(close['name'])} = options == null ? null : options.{getter(ident(close['name']))}();\n"
                   f"    if ({ident(close['name'])} != null) {{\n      session.onClosed({ident(close['name'])});\n    }}\n" if close else "")
                + f"    JsonNode data = Calls.open({lit(con['entry'])}, body, session);\n    return {cls}.attach(Wire.get(data, \"handle\", Wire::asString));\n  }}\n\n")
        doc = javadoc(m["doc"] or con["doc"], "  ")
        out = impl + doc + f"  public static {cls} {name}({ty} {fvar}) {{\n    return {name}With({fvar}" + (", null" if has_options else "") + ");\n  }\n\n"
        out += f"  /** The async counterpart of `{m['name']}`. */\n  public static CompletableFuture<{cls}> {name}Async({ty} {fvar}) {{\n    return Ish.async(() -> {name}With({fvar}" + (", null" if has_options else "") + "));\n  }\n\n"
        if has_options:
            out += doc + f"  public static {cls} {name}({ty} {fvar}, {req} options) {{\n    return {name}With({fvar}, options);\n  }}\n\n"
            out += f"  /** The async counterpart of `{m['name']}`. */\n  public static CompletableFuture<{cls}> {name}Async({ty} {fvar}, {req} options) {{\n    return Ish.async(() -> {name}With({fvar}, options));\n  }}\n\n"
        return out

