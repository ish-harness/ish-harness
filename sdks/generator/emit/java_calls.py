"""Java emission of the bespoke calls: the host functions (Tool, Subagent and their async forms, the routes that serve them), the agent run and
stream, the calls that serve host functions (handlers, callback entry points, the graph run) and the retained entry points (Fleet, HttpServer,
the persistence connector). Generated from `classes` and `runtime` of the description; nothing here decides behaviour (Rust does)."""

from __future__ import annotations

from java_util import ALL_IMPORTS, FUNCTIONS, getter, head, ident, javadoc, lit, method_ident

AITER = """\
  /** Asynchronous iteration: a publisher whose subscriber pulls one event through `nextAsync` for every unit it requests; cancelling the subscription closes the stream. */
  public Flow.Publisher<EVT> aiter() {
    return subscriber -> subscriber.onSubscribe(new Pulls(subscriber));
  }

  /** One subscriber's pulls: Rust counts its demand and says when to pull one event through `nextAsync`; the end of the stream completes the subscriber. */
  private final class Pulls implements Flow.Subscription {
    private final Flow.Subscriber<? super EVT> subscriber;
    private final long id;

    Pulls(Flow.Subscriber<? super EVT> subscriber) {
      this.subscriber = subscriber;
      this.id = stream.subscription();
    }

    @Override
    public void request(long n) {
      try {
        obey(act("demand").put("n", n));
      } catch (IshError refused) {
        cancel();
        subscriber.onError(refused);
      }
    }

    @Override
    public void cancel() {
      flow(act("unsubscribe"));
      Optional.of(stream).filter(HandleCell::cancel).ifPresent(first -> Thread.ofPlatform().daemon().start(
          () -> io.github.ishharness.internal.Errors.unheard(() -> close()))); // nobody waits for this close
    }

    private ObjectNode act(String action) {
      return Wire.object().put("action", action).put("subscription", id);
    }

    private JsonNode flow(ObjectNode command) {
      return Wire.readEnvelope(Ish.library().unionVariant("HostStream", Wire.text(command)));
    }

    private void obey(ObjectNode command) {
      switch (flow(command).path("next").textValue()) {
        case "pull" -> pulls.nextAsync(null, true).whenComplete(this::deliver);
        case "complete" -> finish();
        default -> {}
      }
    }

    private void deliver(Optional<EVT> event, Throwable error) {
      Optional.ofNullable(error).ifPresentOrElse(this::fail, () -> event.ifPresentOrElse(this::emit, this::finish));
    }

    private void emit(EVT item) {
      Optional.of(flow(act("arrived")).path("next").textValue()).filter("emit"::equals).ifPresent(emit -> subscriber.onNext(item));
      obey(act("delivered"));
    }

    /** A pull failed: Rust has closed the stream (an agent's run ends; a session's turn goes on); the subscriber is told. */
    private void fail(Throwable error) {
      flow(act("unsubscribe"));
      subscriber.onError(error);
    }

    private void finish() {
      flow(act("unsubscribe"));
      subscriber.onComplete();
    }
  }
}
"""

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
            "    return function == null ? null : (name, arguments, cancel, id) -> Session.work(id, () -> Session.plain(id, function.apply(Wire.asObjectNode(arguments), cancel)), false);\n  }\n\n"
            "  /** The route of an asynchronous function over a JSON arguments object. */\n"
            "  static Session.Route asyncFunction(BiFunction<ObjectNode, Cancellation, CompletableFuture<Object>> function) {\n"
            "    return function == null ? null : (name, arguments, cancel, id) -> Session.work(id, () -> function.apply(Wire.asObjectNode(arguments), cancel).thenApply(Wire::fromPlain), true);\n  }\n\n"
            "  /** The route of a tool, blocking or asynchronous. */\n  static Session.Route tool(Tool tool) {\n"
            "    return tool.isAsync() ? asyncFunction(tool.asyncFunction()) : function(tool.getFunction());\n  }\n\n"
            "  /** The route of a subagent, blocking or asynchronous. */\n  static Session.Route subagent(Subagent subagent) {\n"
            "    return subagent.isAsync() ? asyncFunction(subagent.asyncFunction()) : function(subagent.getFunction());\n  }\n\n"
            "  /** The route of `Agent.on_event`. */\n  static Session.Route event(Consumer<StreamEvent> function) {\n"
            "    return (name, arguments, cancel, id) -> Session.work(id, () -> {\n      function.accept(" + self.dec_call({"k": "type", "name": "StreamEvent"}, "arguments") + ");\n      return CompletableFuture.completedFuture(NullNode.getInstance());\n    }, false);\n  }\n\n"
            "  /** The route of `Agent.on_lifecycle`. */\n  static Session.Route lifecycle(Function<LifecycleRequest, Object> function) {\n"
            "    return (name, arguments, cancel, id) -> Session.work(id, () -> Session.plain(id, function.apply(" + self.dec_call({"k": "type", "name": "LifecycleRequest"}, "arguments") + ")), false);\n  }\n\n"
            "  /** The route of `Agent.policy_handler`. */\n  static Session.Route policy(Function<Object, Object> function) {\n"
            "    return (name, arguments, cancel, id) -> Session.work(id, () -> Session.plain(id, function.apply(Wire.toPlain(arguments))), false);\n  }\n\n"
            "  /** The route of a host model: blocking. */\n  static Session.Route model(BiFunction<HostModelRequest, ModelChunks, ModelResponse> function) {\n"
            "    return (name, arguments, cancel, id) -> Session.work(id, () -> CompletableFuture.completedFuture(" + self.encode_call({"k": "type", "name": "ModelResponse"}, "function.apply(" + self.dec_call({"k": "type", "name": "HostModelRequest"}, "arguments") + ", new ModelChunks(Ish.library(), id))") + "), false);\n  }\n\n"
            "  /** The route of a host model: asynchronous. */\n  static Session.Route asyncModel(BiFunction<HostModelRequest, ModelChunks, CompletableFuture<ModelResponse>> function) {\n"
            "    return (name, arguments, cancel, id) -> Session.work(id, () -> function.apply(" + self.dec_call({"k": "type", "name": "HostModelRequest"}, "arguments") + ", new ModelChunks(Ish.library(), id)).thenApply(response -> " + self.encode_call({"k": "type", "name": "ModelResponse"}, "response") + "), true);\n  }\n\n"
            "  /** The route of a storage connector. */\n  static Session.Route storage(Function<StorageRequest, Object> function) {\n"
            "    return (name, arguments, cancel, id) -> Session.work(id, () -> Session.plain(id, function.apply(" + storage + ")), false);\n  }\n\n"
            "  /** The route of a function whose request and answer have types of their own (a sandbox backend's). */\n"
            "  static <A, R> Session.Route typed(Function<A, R> function, Function<JsonNode, A> read, Function<R, JsonNode> write) {\n"
            "    return (name, arguments, cancel, id) -> Session.work(id, () -> {\n      R answer = function.apply(read.apply(arguments));\n"
            "      return CompletableFuture.completedFuture(answer == null ? NullNode.getInstance() : write.apply(answer));\n    }, false);\n  }\n\n"
            "  /** Serves a function of an object of named functions under its name, when it was given. */\n"
            "  static void named(Map<String, Session.Route> routes, List<String> names, String name, Object function, Session.Route route) {\n"
            "    var facts = Wire.object().arrayNode().add(Wire.object().put(\"name\", name).put(\"given\", function != null));\n"
            "    Wire.readEnvelope(Ish.library().unionVariant(\"HostBindings\", Wire.text(facts))).path(\"names\").forEach(bound -> {\n      routes.put(name, route);\n      names.add(name);\n    });\n  }\n\n"
            "  /** The connector names chosen by Rust. */\n  static JsonNode storagePlan() {\n    return Wire.readEnvelope(Ish.library().unionVariant(\"HostStorage\", \"{}\"));\n  }\n\n"
            "  /** The route of a connector's close function. */\n"
            "  static Session.Route storageClose(Runnable function) {\n"
            "    return (name, arguments, cancel, id) -> Session.work(id, () -> {\n      function.run();\n"
            "      return CompletableFuture.completedFuture(NullNode.getInstance());\n    }, false);\n  }\n\n"
            "  /** The route that serves every callback name from a table (a name not in the table is not registered). */\n  static Session.Route table(Map<String, Session.Route> routes) {\n"
            "    return (name, arguments, cancel, id) -> pick(routes, \"name\", \"handler\", Wire.object().put(\"name\", name)).getValue().serve(name, arguments, cancel, id);\n  }\n\n"
            "  /** The route of one reserved callback name whose requests pick the function by the member `field` of their arguments. */\n"
            "  static Session.Route selected(Map<String, Session.Route> routes, String field, String subject) {\n"
            "    return (name, arguments, cancel, id) -> {\n      var chosen = pick(routes, field, subject, arguments);\n"
            "      return chosen.getValue().serve(chosen.getKey(), arguments, cancel, id);\n    };\n  }\n\n"
            "  /** The function Rust picks from the table, or its not-registered error. */\n"
            "  private static Map.Entry<String, Session.Route> pick(Map<String, Session.Route> routes, String field, String subject, JsonNode arguments) {\n"
            "    var asked = Wire.object().put(\"field\", field).put(\"subject\", subject);\n    routes.keySet().forEach(asked.putArray(\"names\")::add);\n    asked.set(\"arguments\", arguments);\n"
            "    String name = Wire.readEnvelope(Kernel.load().unionVariant(\"HostSelected\", Wire.text(asked))).path(\"name\").textValue();\n"
            "    return Map.entry(name, routes.get(name));\n  }\n}\n")
        return {"Routes.java": routes}

    # ---- the agent stream ----
    def pulls_java(self, evt: str, request: str, op: str) -> str:
        """The queue of a stream's pulls and the four forms of `next` over it, the same in every stream class."""
        doc_ = "Takes the next event; empty at the end (`" + op + "`)."
        ignored = ", ".join(f"`{f['key']}`" for f in self.T[request]["fields"] if f["key"])
        cancel = f"Cancelling the call (`cancellation`) ends only the wait. The stream fills the other members ({ignored}): what is given there is ignored."
        later = ("Cancelling the future (`cancel`, `orTimeout`) cancels the call, and the next pull takes the event, so none is lost. A stage derived from it (`thenApply(...).orTimeout(...)`) does "
                 "not reach the pull: that one goes on and owns its event.")
        ty = f"Optional<{evt}>"
        return (f"  /** {doc_} */\n  public {ty} next() {{\n    return next(null);\n  }}\n\n"
                f"  /** {doc_} {cancel} */\n  public {ty} next({request} options) {{\n    return pulls.next(options == null ? null : options.getCancellation(), false);\n  }}\n\n"
                f"  /** The async counterpart of `next`: the asynchronous iteration. {later} */\n  public CompletableFuture<{ty}> nextAsync() {{\n    return nextAsync(null);\n  }}\n\n"
                f"  /** The async counterpart of `next`. {cancel} {later} */\n  public CompletableFuture<{ty}> nextAsync({request} options) {{\n    return pulls.nextAsync(options == null ? null : options.getCancellation(), false);\n  }}\n\n")

    def pull_stream_java(self, c: dict) -> str:
        """A pull-only stream class of the description (`kind` stream with a `next` method): iteration over the events of one advance operation and `close`; it has no result."""
        n = c["name"]
        nxt = next(m for m in c["methods"] if m["name"] == "next")
        op, field = nxt["call"]["op"], nxt["call"]["handle_field"]
        res = nxt["result"]
        evt = self.jty(res["type"])
        decode_event = self.dec_call(res["type"], "node")
        return (head(self.package_of(n)) + ALL_IMPORTS + "import java.util.Iterator;\nimport java.util.Spliterators;\nimport java.util.concurrent.Flow;\n\n"
                + javadoc(c["doc"] + " Synchronous iteration (a for loop), asynchronous iteration (`nextAsync`, `aiter`) and `close`; `close()` stops it early. Open it in a try-with-resources statement, `try (var stream = ...)`: a loop left early (`break`, an exception) does not tell the stream, which then stays open until it is garbage-collected.")
                + f"public final class {n} implements Iterable<{evt}>, AutoCloseable {{\n"
                f"  private final HandleCell stream;\n  private final PullQueue<Optional<{evt}>> pulls;\n\n"
                f"  private {n}(HandleCell stream) {{\n    this.stream = stream;\n    this.pulls = new PullQueue<>({lit(op)}, stream, data -> Wire.field(data, {lit(nxt['result']['field'])}).map(node -> {decode_event}), outcome -> {{}});\n  }}\n\n"
                f"  /** The class over a handle Rust already made (the answer of the call that returns it). */\n  static {n} attach(String handle) {{\n    return new {n}(HandleCell.of(handle, {lit(n)}, \"stream\"));\n  }}\n\n"
                + self.pulls_java(evt, nxt["request"], op)
                + "  /** Stops the stream and releases it (`handle.close`). Idempotent. */\n  @Override\n  public void close() {\n    stream.close();\n  }\n\n"
                "  /** The async counterpart of `close`. */\n  public CompletableFuture<Void> closeAsync() {\n    return Ish.async(() -> {\n      close();\n      return null;\n    });\n  }\n\n"
                f"  /** Synchronous iteration: calls `next` until the end. An error from a pull closes the stream. Java does not tell the stream that a loop was left early: use try-with-resources or `close()` to stop it. */\n  @Override\n  public Iterator<{evt}> iterator() {{\n    return Spliterators.iterator(new StreamLoop<>(() -> pulls.next(null, true)));\n  }}\n\n"
                + AITER.replace("EVT", evt))

    def stream_java(self) -> str:
        evt = "StreamEvent"
        decode_event = self.dec_call({"k": "type", "name": evt}, "node")
        demand = "AgentStreamDemandResponse"
        demand_call = 'Ish.call("agent.stream.demand", body)'
        if demand not in self.T:
            raise SystemExit("the description has no AgentStreamDemandResponse type")
        return (head() + ALL_IMPORTS + "import java.util.Iterator;\nimport java.util.Spliterators;\nimport java.util.concurrent.Flow;\n\n"
                + javadoc("One Rust pull stream of an agent run: synchronous iteration (a for loop), asynchronous iteration (`nextAsync`, `aiter`), `result` and `close`. The run starts with the first pull; `close()` stops it early. Open it in a try-with-resources statement, `try (var stream = ...)`: a loop left early (`break`, an exception) does not tell the stream, which then stays open until it is garbage-collected.")
                + f"public final class AgentStream implements Iterable<{evt}>, AutoCloseable {{\n"
                f"  private final HandleCell stream;\n  private final Session session;\n  private final PullQueue<Optional<{evt}>> pulls;\n\n"
                f"  AgentStream(HandleCell stream, Session session) {{\n    this.stream = stream;\n    this.session = session;\n    this.pulls = new PullQueue<>(\"agent.stream.advance\", stream, data -> Wire.field(data, \"event\").map(node -> {decode_event}), this::follow);\n  }}\n\n" "  /** Does what Rust says follows an outcome of the stream; the pull side of a session turn has no call of its own here. */\n  private void follow(String outcome) {\n    Optional.ofNullable(session).ifPresent(calls -> calls.follow(outcome));\n  }\n\n"
                "  /** The stream of a session turn: Rust runs it already, so this is the pull side only (no routes serve host functions). */\n  static AgentStream attach(String handle) {\n    return new AgentStream(HandleCell.of(handle, \"AgentStream\", \"stream\"), null);\n  }\n\n"
                "  private ObjectNode request() {\n    ObjectNode body = Wire.object();\n    body.put(\"stream\", stream.id());\n    return body;\n  }\n\n"
                + self.pulls_java(evt, self.d["operations"]["agent.stream.advance"]["request"], "agent.stream.advance")
                + f"  /** Adds `n` to the outstanding demand (`agent.stream.demand`). */\n  public {demand} demand(long n) {{\n    ObjectNode body = request();\n    body.put(\"n\", n);\n    return {self.dec_call({'k': 'type', 'name': demand}, demand_call)};\n  }}\n\n"
                f"  /** The async counterpart of `demand`. */\n  public CompletableFuture<{demand}> demandAsync(long n) {{\n    return Ish.async(() -> demand(n));\n  }}\n\n"
                "  /** Waits for the run and returns its response; Rust refuses it (`stream_not_finished`) before the stream ended (`agent.stream.result`). */\n  public AgentRunResponse result() {\n"
                "    try {\n      JsonNode data = Ish.call(\"agent.stream.result\", request());\n"
                f"      var response = {self.dec_call({'k': 'type', 'name': 'AgentRunResponse'}, 'data')};\n      follow(\"result\");\n      return response;\n"
                "    } catch (IshError error) {\n      // A session turn has no host requests (no session): its error has no host cause.\n      Optional.ofNullable(session).ifPresent(calls -> calls.withCause(error));\n      throw error;\n    }\n  }\n\n"
                "  /** The async counterpart of `result`. */\n  public CompletableFuture<AgentRunResponse> resultAsync() {\n    return Ish.async(this::result);\n  }\n\n"
                "  /** Stops the stream early and releases it (`agent.stream.close`, `handle.close`). Idempotent. */\n  @Override\n  public void close() {\n"
                "    try {\n      stream.close();\n    } catch (Throwable error) {\n      Errors.unheard(() -> follow(\"close\")); // a warning: the close's failure is the caller's\n      throw error;\n    }\n    follow(\"close\");\n  }\n\n"
                "  /** The async counterpart of `close`. */\n  public CompletableFuture<Void> closeAsync() {\n    return Ish.async(() -> {\n      close();\n      return null;\n    });\n  }\n\n"
                f"  /** Synchronous iteration: calls `next` until the end. An error from a pull closes the stream. Java does not tell the stream that a loop was left early: use try-with-resources or `close()` to stop it. */\n  @Override\n  public Iterator<{evt}> iterator() {{\n    return Spliterators.iterator(new StreamLoop<>(() -> pulls.next(null, true)));\n  }}\n\n"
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
        rows = []
        for m in members:
            n = ident(m["name"])
            name = lit(m["name"])
            if m["kind"] in ("tools", "subagents"):
                item = m["item"]
                route = "Routes::tool" if item == "Tool" else "Routes::subagent"
                callback = lit(m["callback"]) if m["kind"] == "subagents" else "null"
                rows.append(f"      new Member({name}, {callback}, true, host -> host.{n}(), host -> listFacts({name}, {lit(m['fact'])}, host.{n}(), {item}::getName, {item}::wire, {route}), host -> host.{n}().stream().map({route}).toList())")
            elif m["kind"] == "functions_by_name":
                rows.append(f"      new Member({name}, {lit(m['callback'])}, false, host -> host.{n}(), host -> hookFacts({name}, {lit(m['fact_field'])}, host.{n}()),\n"
                            f"          host -> List.of(Routes.selected(routesOf(host.{n}(), Routes::function), {lit(m['select'])}, \"host_persistence\")))")
            elif m["kind"] == "function":
                model = str(m["signature"] == "model").lower()
                rows.append(f"      new Member({name}, {lit(m['callback'])}, false, host -> host.{n}(), host -> functionFacts({name}, {model}), host -> List.of({self.route_expr(m, f'host.{n}()')}))")
        return (head() + ALL_IMPORTS + "import java.util.stream.Stream;\n\n" + javadoc("Reports the host's facts to `agent.request.compose` and builds the table of functions Rust's answer names.")
                + "final class Agents {\n"
                "  /** The functions one layer of a run carries: the agent's own, or the run's own (a member the layer does not carry is null). */\n"
                f"  record Host({fields}) {{}}\n\n"
                "  /** The composed request, the routes by callback name and the callback mask. */\n  record Composed(JsonNode request, Map<String, Session.Route> routes, int mask) {}\n\n"
                "  /** One host member: its name, the reserved callback that serves it (null for a tool or workflow, served under its own name), the bit that names it to Rust,\n"
                "   * whether it is a list of primitives, how a layer carries it and what Rust is told of it, and the routes that serve what the layer carries. */\n"
                "  private record Member(String name, String callback, boolean list, Function<Host, Object> value, Function<Host, ObjectNode> facts, Function<Host, List<Session.Route>> routes) {}\n\n"
                "  private static final List<Member> MEMBERS = List.of(\n" + ",\n".join(rows) + ");\n\n"
                "  private Agents() {}\n\n"
                "  private static <T> ObjectNode listFacts(String member, String kind, List<T> items, Function<T, String> name, Function<T, JsonNode> descriptor, Function<T, Session.Route> route) {\n"
                "    ObjectNode facts = Wire.object();\n    facts.put(\"member\", member);\n    ArrayNode primitives = facts.putArray(\"primitives\");\n"
                "    items.forEach(item -> {\n      ObjectNode primitive = primitives.addObject();\n      primitive.put(\"kind\", kind);\n      primitive.put(\"name\", name.apply(item));\n"
                "      primitive.put(\"has_executor\", route.apply(item) != null);\n      primitive.set(\"descriptor\", descriptor.apply(item));\n    });\n    return facts;\n  }\n\n"
                "  private static <F> Map<String, Session.Route> routesOf(Map<String, F> functions, Function<F, Session.Route> route) {\n"
                "    Map<String, Session.Route> routes = new HashMap<>();\n    functions.forEach((name, function) -> routes.put(name, route.apply(function)));\n    return routes;\n  }\n\n"
                "  private static ObjectNode hookFacts(String member, String fact, Map<String, ?> hooks) {\n"
                "    ObjectNode facts = Wire.object();\n    facts.put(\"member\", member);\n    facts.set(fact, Wire.listOf(Wire::str).apply(List.copyOf(hooks.keySet())));\n    return facts;\n  }\n\n"
                "  private static ObjectNode functionFacts(String member, boolean model) {\n"
                "    ObjectNode facts = Wire.object();\n    facts.put(\"member\", member);\n"
                "    if (model) facts.put(\"host_model\", true);\n    return facts;\n  }\n\n"
                "  /** Adds the route of each function or hook member Rust chose (from the layer Rust chose) under its callback name, and returns the bit mask of those members. */\n"
                "  private static void serveMembers(Map<String, Member> byName, List<Host> layers, JsonNode chosenMembers, Map<String, Session.Route> routes) {\n"
                "    for (JsonNode chosen : chosenMembers) {\n      Member member = byName.get(chosen.path(\"member\").asText());\n"
                "      if (member.list()) {\n        continue;\n      }\n"
                "      routes.put(member.callback(), member.routes().apply(layers.get(chosen.path(\"layer\").asInt())).get(0));\n    }\n  }\n\n"
                "  /** Asks Rust to compose the request (`agent.request.compose`) from what the layers carry (the agent's own, then for a run the run's own), and serves the members Rust chose. */\n"
                "  static Composed compose(JsonNode request, List<Host> layers) {\n"
                "    ObjectNode payload = Wire.object();\n    payload.set(\"request\", request);\n    ArrayNode described = payload.putObject(\"host\").putArray(\"layers\");\n"
                "    layers.forEach(layer -> {\n      ArrayNode carried = described.addObject().putArray(\"members\");\n"
                "      MEMBERS.stream().filter(member -> member.value().apply(layer) != null).forEach(member -> carried.add(member.facts().apply(layer)));\n    });\n"
                "    JsonNode composed = Ish.call(\"agent.request.compose\", payload);\n"
                "    Map<String, Member> byName = new HashMap<>();\n    MEMBERS.forEach(member -> byName.put(member.name(), member));\n"
                "    Map<String, Session.Route> routes = new HashMap<>();\n    Map<String, Session.Route> hosted = new HashMap<>();\n"
                "    Map.of(\"host_primitives\", routes, \"host_subagents\", hosted).forEach((field, target) -> {\n"
                "      for (JsonNode chosen : composed.path(field)) {\n        Member member = byName.get(chosen.path(\"member\").asText());\n"
                "        target.put(chosen.path(\"name\").asText(), member.routes().apply(layers.get(chosen.path(\"layer\").asInt())).get(chosen.path(\"index\").asInt()));\n      }\n    });\n"
                "    JsonNode subagent = composed.path(\"host_subagent_route\");\n"
                "    if (subagent.path(\"active\").asBoolean()) routes.put(subagent.path(\"callback\").asText(), Routes.selected(hosted, subagent.path(\"selector\").asText(), subagent.path(\"subject\").asText()));\n"
                "    serveMembers(byName, layers, composed.path(\"host_members\"), routes);\n"
                "    return new Composed(composed.path(\"request\"), routes, composed.path(\"handler_mask\").asInt());\n  }\n}\n")

    def agent_methods(self, c: dict, m: dict) -> str:
        name, call = m["name"], m["call"]
        members = self.agent_members()
        own = ", ".join(ident(x["name"]) for x in members)
        run_given = ", ".join(f"given.{getter(ident(x['name']))}()" for x in members)
        prompt_key = call.get("prompt_key") or "user_prompt"
        entry = call["entry"]
        sessions = self.d["runtime"]["agent"]["sessions"]
        out = []
        if name == "run":
            out.append(
                "  private Agents.Composed compose(String prompt, AgentRunRequest options) {\n"
                "    ObjectNode fixed = Wire.object();\n"
                f"    fixed.put({lit(prompt_key)}, prompt);\n"
                f"    AgentRunRequest given = java.util.Objects.requireNonNullElseGet(options, AgentRunRequest::new);\n"
                f"    JsonNode request = Ish.layer(wire(), {self.encode_call({'k': 'type', 'name': 'AgentRunRequest'}, 'given')}, fixed);\n"
                f"    return Agents.compose(request, List.of(new Agents.Host({own}), new Agents.Host({run_given})));\n  }}\n\n"
                "  /** The agent composed as for a run, without a prompt or run options. */\n  private Agents.Composed composeOwn() {\n"
                f"    return Agents.compose(Ish.layer(wire()), List.of(new Agents.Host({own})));\n  }}\n\n"
                f"  /** Opens the functions of the composed agent (`{sessions['entry']}`) for the sessions of one call, which closes the handle; the session holds the routes until Rust's closed notice. */\n"
                "  private static String openHost(Agents.Composed composed, ObjectNode body) {\n    ObjectNode opening = Wire.object();\n    opening.put(\"handlers\", composed.mask());\n    Wire.readEnvelope(Ish.library().unionVariant(\"HostPreflight\", Wire.text(body)));\n"
                f"    Session session = new Session(composed.routes(), null, true, List.of({lit(sessions['closed_notice'])}));\n"
                f"    JsonNode opened = Calls.open({lit(sessions['entry'])}, opening, session);\n"
                "    return Wire.handleOf(Wire.get(opened, \"handle\", Wire::asString));\n  }\n\n"
                f"  private AgentRunResponse runWith(String prompt, AgentRunRequest options, Cancellation cancel, boolean allowAsync) {{\n"
                "    Agents.Composed composed = compose(prompt, options);\n    Session session = new Session(composed.routes(), null, allowAsync, List.of());\n"
                f"    return {self.dec_call({'k': 'type', 'name': 'AgentRunResponse'}, f'Calls.run({lit(entry)}, composed.request(), session, cancel, composed.mask())')};\n  }}\n\n"
                "  /** Runs the agent on a prompt and returns its response (`agent.run`). */\n  public AgentRunResponse run(String prompt) {\n    return runWith(prompt, null, null, false);\n  }\n\n"
                "  /** Runs the agent on a prompt with per-run options (any member of this agent can be overridden for the run; `cancellation` stops it). */\n  public AgentRunResponse run(String prompt, AgentRunRequest options) {\n"
                "    return runWith(prompt, options, options == null ? null : options.getCancellation(), false);\n  }\n\n"
                "  /** The async counterpart of `run`. */\n  public CompletableFuture<AgentRunResponse> runAsync(String prompt) {\n    return Ish.async(null, c -> runWith(prompt, null, c, true));\n  }\n\n"
                "  /** The async counterpart of `run`: cancelling the future cancels the run. */\n  public CompletableFuture<AgentRunResponse> runAsync(String prompt, AgentRunRequest options) {\n"
                "    return Ish.async(options == null ? null : options.getCancellation(), c -> runWith(prompt, options, c, true));\n  }\n\n")
        elif name == "stream":
            out.append(
                f"  private AgentStream streamWith(String prompt, AgentRunRequest options, Cancellation cancel, boolean allowAsync) {{\n"
                "    Agents.Composed composed = compose(prompt, options);\n" "    ObjectNode start = Wire.object();\n    start.put(\"action\", \"start\");\n    start.set(\"request\", composed.request());\n"
                "    JsonNode opened = Wire.readEnvelope(Ish.library().unionVariant(\"HostStream\", Wire.text(start)));\n" "    String id = Wire.get(opened, \"stream\", Wire::asString);\n"
                "    HandleCell stream = HandleCell.of(id, null, \"stream\");\n    try {\n"
                "      ObjectNode body = (ObjectNode) opened.get(\"request\");\n"
                "      Session session = new Session(composed.routes(), null, allowAsync, List.of());\n"
                f"      Calls.start({lit(entry)}, Wire.text(body), session, cancel, composed.mask());\n"
                "      return new AgentStream(stream, session);\n"
                "    } catch (Throwable error) {\n      // Anything that fails after the stream was opened releases the opened handle.\n"
                "      io.github.ishharness.internal.Errors.unheard(() -> stream.close());\n      throw error;\n    }\n  }\n\n"
                "  /** Starts an agent stream on a prompt (`agent.stream.open`, then the stream entry point with the stream's handle); the run starts with the first pull. */\n  public AgentStream stream(String prompt) {\n    return streamWith(prompt, null, null, false);\n  }\n\n"
                "  /** Starts an agent stream with per-run options. */\n  public AgentStream stream(String prompt, AgentRunRequest options) {\n"
                "    return streamWith(prompt, options, options == null ? null : options.getCancellation(), false);\n  }\n\n"
                "  /** The async counterpart of `stream`. */\n  public CompletableFuture<AgentStream> streamAsync(String prompt) {\n    return Ish.async(() -> streamWith(prompt, null, null, true));\n  }\n\n"
                "  /** The async counterpart of `stream`: the run is under the options' Cancellation (when given) for as long as the stream is open; closing the stream cancels the run. */\n  public CompletableFuture<AgentStream> streamAsync(String prompt, AgentRunRequest options) {\n"
                "    return Ish.async(() -> streamWith(prompt, options, options == null ? null : options.getCancellation(), true));\n  }\n\n")
        else:
            out.append(self.agent_validate(c, m))
        return "".join(out)

    def agent_validate(self, c: dict, m: dict) -> str:
        op = m["call"]["op"]
        key = m["call"].get("members_key")
        return ("  /** Checks this agent definition without running it (`" + op + "`). */\n  public void validate() {\n"
                + (f"    ObjectNode body = Wire.object();\n    body.set({lit(key)}, Ish.layer(wire()));\n    Ish.call({lit(op)}, body);\n" if key else f"    Ish.call({lit(op)}, wire());\n")
                + "  }\n\n  /** The async counterpart of `validate`. */\n  public CompletableFuture<Void> validateAsync() {\n    return Ish.async(() -> {\n      validate();\n      return null;\n    });\n  }\n\n")

    # ---- bespoke methods ----
    def bespoke_method(self, c: dict, m: dict) -> str:
        kind = m["call"]["kind"]
        if c["name"] == "Agent" and kind in ("agent_run", "agent_stream"):
            return self.agent_methods(c, m)
        raise SystemExit(f"{c['name']}.{m['name']}: call kind {kind!r} is not emitted yet")

    def create_entry(self, c: dict, creator: dict) -> str:
        """The creator of a class whose handle a retained entry point opens: the host functions of its members serve the session until its closed notice."""
        sess = creator["session"]
        handlers = sess["handlers"]
        lines = ["    ObjectNode body = wire();\n    Map<String, Session.Route> routes = new HashMap<>();\n    List<String> names = new ArrayList<>();\n"]
        for mem in c["members"]:
            h = mem.get("host")
            if h and h.get("route"):  # a named function, under its own name
                sig, var = self.d["runtime"]["functions"]["kinds"][h["signature"]], ident(mem["name"])
                read = self.dec(sig["params"][0]["type"])
                if sig["returns"]:
                    route = f"Routes.typed({var}, {read}, {self.enc(sig['returns'])})"
                else:
                    route = f"java.util.Optional.ofNullable({var}).map(held -> Routes.typed(request -> {{\n        held.accept(request);\n        return null;\n      }}, {read}, Wire::fromPlain)).orElse(null)"  # not the field: the session would keep the object alive
                lines.append(f"    Routes.named(routes, names, {lit(h['route'])}, {var}, {route});\n")
                continue
            if not h or h["kind"] not in ("tools", "subagents"):
                continue
            var, item = ident(mem["name"]), h["item"]
            route = "Routes.tool(item)" if h["kind"] == "tools" else "Routes.subagent(item)"
            lines.append(f"    if ({var} != null) Session.bind({var}, {item}::getName, item -> {route}, routes, names);\n")
        lines.append(f"    body = Session.registered(body, {lit(handlers['names_field'])}, names, null, false, false);\n")
        lines.append(f"    Session session = new Session(routes, null, true, List.of({lit(creator['close_notice'])}));\n"
                     f"    JsonNode data = Calls.open({lit(creator['session']['entry'])}, body, session);\n"
                     f"    return HandleCell.answered(Wire.handleOf(Wire.get(data, {lit(creator['handle_response_field'])}, Wire::asString)), {lit(c['name'])}, data);\n")
        return "  private HandleCell create() {\n" + "".join(lines) + "  }\n\n"
