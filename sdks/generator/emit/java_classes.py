"""Java emission of the classes: the client, the facades, the entry classes, the agent entry points and the stream."""

from __future__ import annotations

from java_util import BANNER, PKG, SCALARS, constructors, ident, javadoc, lit, pascal

HEAD = BANNER + f"package {PKG};\n\n"
IMPORTS = ("import com.fasterxml.jackson.databind.JsonNode;\nimport com.fasterxml.jackson.databind.node.ArrayNode;\nimport com.fasterxml.jackson.databind.node.NullNode;\n"
           "import com.fasterxml.jackson.databind.node.ObjectNode;\nimport java.util.*;\nimport java.util.concurrent.CompletableFuture;\n\n")
CANCEL = "Cancellation cancel"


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
      stopped = true;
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


class ClassesMixin:
    # ---- shared pieces ----
    def has_key(self, struct: str | None, key: str) -> bool:
        return bool(struct) and any(f["key"] == key for f in self.T[struct]["fields"])

    def member(self, struct: str, key: str) -> dict:
        return next(f for f in self.T[struct]["fields"] if f["key"] == key)

    def literal(self, struct: str, key: str, value) -> str:
        t = self.member(struct, key)["type"]
        if t["k"] == "boolean":
            return "true" if value else "false"
        if t["k"] == "type":
            return f"new {t['name']}({lit(value)})"
        if t["k"] == "string":
            return lit(value)
        raise SystemExit(f"fixed value for {struct}.{key} of type {t}")

    def opt_ty(self, t: dict) -> str:
        """Type a facade options record keeps a value in: an enum is kept as its text (any string is valid)."""
        if t["k"] == "type" and self.T[t["name"]]["kind"] == "enum":
            return "String"
        return self.jty(t)

    def resp_ty(self, name: str | None) -> str:
        return name or "JsonNode"

    def req_ty(self, name: str | None) -> str:
        return name or "JsonNode"

    def encode_expr(self, name: str | None, var: str) -> str:
        return f"Json.enc({var}, {name}::encode)" if name else f"Json.enc({var}, Json::same)"

    def decode_ref(self, name: str | None) -> str:
        return f"{name}::decode" if name else "Json::same"

    def result_type(self, resp: str | None, result: dict) -> tuple[str, str]:
        """(Java return type, expression turning `response` into it; empty for a call that returns nothing)."""
        if result["kind"] == "ack":
            return "void", ""
        if result["kind"] == "whole":
            return self.resp_ty(resp), "response"
        f = self.member(resp, result["field"])
        ty = self.comp_type(self.T[resp], f)
        return ty, f"response.{ident(f['name'])}()"

    def default_request(self, request_type: str) -> str:
        """The expression of a request that was not given: the value with no member set (a request with a required member is used as given)."""
        t = self.T[request_type]
        required = [f for f in t["fields"] if not self.is_optional(t, f)]
        return f"Optional.ofNullable(request).orElseGet(() -> new {request_type}())" if not required else "request"

    def copy_with(self, struct: str, var: str, changes: dict[str, str]) -> str:
        """`new T(...)` with the members of `var` and the given members replaced (key -> Java expression of the member's component type)."""
        t = self.T[struct]
        args = []
        for f in t["fields"]:
            args.append(changes.get(f["key"], f"{var}.{ident(f['name'])}()"))
        if t["open"] and not t.get("union_member"):
            args.append(f"{var}.extra()")
        return f"new {struct}({', '.join(args)})"

    def make(self, struct: str, values: dict[str, str]) -> str:
        """`new T(...)` holding the given members (key -> Java expression of the member's base type) and every other member empty."""
        t = self.T[struct]
        if not values:
            required = [f["key"] for f in t["fields"] if not self.is_optional(t, f)]
            if required:
                raise SystemExit(f"{struct} has required members {required}")
            return f"new {struct}()"
        args = []
        for f in t["fields"]:
            if f["key"] in values:
                args.append(self.member_value(struct, f["key"], values[f["key"]]))
            elif self.is_optional(t, f):
                args.append("Optional.empty()")
            else:
                raise SystemExit(f"{struct}.{f['key']} is required and not given")
        if t["open"] and not t.get("union_member"):
            args.append("Map.of()")
        return f"new {struct}({', '.join(args)})"

    def member_value(self, struct: str, key: str, expr: str) -> str:
        """`expr` (a value of the member's base type, possibly null) as the member's component."""
        t = self.T[struct]
        f = self.member(struct, key)
        return f"Optional.ofNullable({expr})" if self.is_optional(t, f) else expr

    def prepared(self, request_type: str | None, fixed: dict, owner: dict, options: bool) -> str:
        """The request with the handle, the fixed members and the constructor values filled in: the statement that makes `prepared`."""
        if request_type is None:
            return ""
        changes = {}
        if owner.get("handle_field") and self.has_key(request_type, owner["handle_field"]):
            changes[owner["handle_field"]] = self.member_value(request_type, owner["handle_field"], "handle.id()")
        for key, value in fixed.items():
            changes[key] = self.member_value(request_type, key, self.literal(request_type, key, value))
        if options:
            for item in owner.get("constructor_fields", []) + owner.get("request_defaults", []):
                if self.has_key(request_type, item["key"]):
                    m = self.member(request_type, item["key"])
                    n = ident(m["name"])
                    conv = f".map({m['type']['name']}::new)" if self.opt_ty(item["type"]) == "String" and m["type"]["k"] != "string" else ""
                    if not self.is_optional(self.T[request_type], m):
                        raise SystemExit(f"{request_type}.{m['key']} takes a constructor default but is a required member")
                    changes[item["key"]] = f"request.{n}().or(() -> options.{ident(item['name'])}(){conv})"
        if not changes:
            return ""
        return (f"    {request_type} given = {self.default_request(request_type)};\n"
                f"    {request_type} prepared = {self.copy_with(request_type, 'given', changes)};\n")

    def opt_record(self, name: str, items: list[dict], doc: str) -> str:
        """A record of optional members with plain constructors, no codec (facade and client options)."""
        comps = [(ident(i["name"]), self.opt_ty(i["type"]), i.get("doc", "")) for i in items]
        header = ", ".join(f"Optional<{t}> {n}" for n, t, _ in comps)
        return (HEAD + "import com.fasterxml.jackson.databind.JsonNode;\nimport java.util.*;\n\n" + javadoc(doc) + f"public record {name}({header}) {{\n"
                + constructors(name, [(f"Optional<{t}>", n, d, "Optional.empty()") for n, t, d in comps]) + "}\n")

    # ---- facades ----
    def facade_java(self, f: dict) -> str:
        n = f["name"]
        has_opts = bool(f["constructor_fields"] or f["request_defaults"])
        opt_items = f["constructor_fields"] + f["request_defaults"]
        creator = f["creator"]
        files_extra = {}
        if has_opts:
            files_extra[f"{n}Options.java"] = self.opt_record(f"{n}Options", opt_items, f"Values the constructor of `{n}` carries and a request that leaves them unset gets.")
        fields = ["  private final %%CLIENT%% client;\n", "  private final HandleCell handle;\n"]
        ctor_params = ["%%CLIENT%% client", "HandleCell handle"]
        ctor_body = ["    this.client = client;\n", "    this.handle = handle;\n"]
        if has_opts:
            fields.append(f"  private final {n}Options options;\n")
            ctor_params.append(f"{n}Options options")
            ctor_body.append(f"    this.options = Optional.ofNullable(options).orElseGet(() -> new {n}Options());\n")
        if f["properties"]:
            fields.append(f"  private final {creator['response']} created;\n")
            ctor_params.append(f"{creator['response']} created")
            ctor_body.append("    this.created = created;\n")
        if f["host_engine"]:
            fields.append("  private volatile ToolHandler engine;\n")
        opts_param = f", {n}Options options" if has_opts else ""
        opts_arg = ", options" if has_opts else ""
        created_arg = ", null" if f["properties"] else ""
        body = [f"  private {n}({', '.join(ctor_params)}) {{\n{''.join(ctor_body)}  }}\n\n"]
        if creator:
            rq, rs = creator["request"], creator["response"]
            hf = self.member(rs, "handle")
            handle_expr = ("response.handle().orElseThrow(() -> IshException.library(\"the creator answered no handle\"))" if self.is_optional(self.T[rs], hf) else "response.handle()")
            created_arg_create = ", response" if f["properties"] else ""
            body.append(f"  /** Creates the handle (`{creator['op']}`) and owns it. */\n  public static {n} create(%%CLIENT%% client, {rq} request{opts_param}) {{\n"
                        f"    {rs} response = client.call({lit(creator['op'])}, {self.encode_expr(rq, 'request')}, {rs}::decode);\n"
                        f"    return new {n}(client, new HandleCell(client, {handle_expr}, true, {lit(n)}){opts_arg}{created_arg_create});\n  }}\n\n"
                        f"  /** The async counterpart of `create`. */\n  public static CompletableFuture<{n}> createAsync(%%CLIENT%% client, {rq} request{opts_param}) {{\n"
                        f"    return client.async(() -> create(client, request{opts_arg}));\n  }}\n\n")
        if f["handle_kind"]:
            body.append(f"  /** Wraps a handle the host already holds; `close` releases it. */\n  public static {n} attach(%%CLIENT%% client, String handle{opts_param}) {{\n"
                        f"    return new {n}(client, new HandleCell(client, handle, true, {lit(n)}){opts_arg}{created_arg});\n  }}\n\n")
        if f["uses_handle"]:
            body.append(f"  /** Borrows a handle another class owns; `close` never releases it. */\n  public static {n} borrow(%%CLIENT%% client, String handle{opts_param}) {{\n"
                        f"    return new {n}(client, new HandleCell(client, handle, false, {lit(n)}){opts_arg}{created_arg});\n  }}\n\n")
        if not f["handle_kind"] and not f["uses_handle"] and not creator:
            body.append(f"  /** A {n} over the client: it has no handle of its own, so `close` releases nothing. */\n  public {n}(%%CLIENT%% client{opts_param}) {{\n"
                        f"    this(client, new HandleCell(client, \"\", false, {lit(n)}){opts_arg});\n  }}\n\n")
        body.append("  /** The handle this class is bound to. */\n  public String handleId() {\n    return handle.id();\n  }\n\n"
                    "  /** Releases the handle when this class owns it. Idempotent; later calls fail with Rust's `handle_closed` error. */\n  @Override\n  public void close() {\n    handle.close();\n  }\n\n"
                    "  /** The async counterpart of `close`. */\n  public CompletableFuture<Void> closeAsync() {\n    return client.async(() -> {\n      close();\n      return null;\n    });\n  }\n\n")
        if f["host_engine"]:
            body.append(f"  /** Installs the `{f['host_engine']}` handler the `*WithEngine` methods use when given none. */\n  public {n} withEngine(ToolHandler engine) {{\n    this.engine = engine;\n    return this;\n  }}\n\n")
        for p in f["properties"]:
            mf = self.member(creator["response"], p["field"])
            optional = self.is_optional(self.T[creator["response"]], mf)
            base = self.jty(mf["type"])
            acc = f"created.{ident(mf['name'])}()"
            expr = f"Optional.ofNullable(created).flatMap(created -> {acc})" if optional else f"Optional.ofNullable(created).map(created -> {acc})"
            if p["optional"]:
                body.append(f"  /** `{p['field']}` of the creator's answer (absent for an attached or borrowed handle). */\n  public Optional<{base}> {ident(p['name'])}() {{\n    return {expr};\n  }}\n\n")
            else:
                body.append(f"  /** `{p['field']}` of the creator's answer (known only to the class that created the handle). */\n  public {base} {ident(p['name'])}() {{\n"
                            f"    return {expr}.orElseThrow(() -> IshException.library(\"{p['name']} is known only to the class that created the handle\"));\n  }}\n\n")
        for m in f["methods"]:
            body.append(self.facade_method(f, m, has_opts))
        for c in f["callback_methods"]:
            body.append(self.callback_method(f, c, has_opts))
        for m in f["dynamic_handler_methods"]:
            body.append(self.dynamic_method(f, m, has_opts))
        if f["graph"]:
            body.append(self.graph_methods(f, has_opts))
        text = (HEAD + IMPORTS + javadoc(f"The {n} class: {f['handle_kind'] or ('uses the handle of ' + str(f['owner_kind']) if f['owner_kind'] else 'has no handle of its own')}.") +
                f"public final class {n} implements AutoCloseable {{\n{''.join(fields)}\n{''.join(body).rstrip()}\n}}\n")
        return {f"{n}.java": text, **files_extra}

    def facade_method(self, f: dict, m: dict, has_opts: bool) -> str:
        name, rq = ident(m["name"]), self.req_ty(m["request"])
        rt, extract = self.result_type(m["response"], m["result"])
        prepared = self.prepared(m["request"], m["fixed"], f, has_opts)
        var = "prepared" if prepared else "request"
        if m["handlers"]:
            return self.handler_method(f, m, name, rq, rt, extract, prepared, var)
        call = f"client.call({lit(m['op'])}, {self.encode_expr(m['request'], var)}, {self.decode_ref(m['response'])})"
        if rt == "void":
            sync = f"{prepared}    {call};\n"
            lam = f"client.async(() -> {{\n      {name}(request);\n      return null;\n    }})"
            future = "CompletableFuture<Void>"
        else:
            sync = f"{prepared}    {self.resp_ty(m['response'])} response = {call};\n    return {extract};\n"
            lam = f"client.async(() -> {name}(request))"
            future = f"CompletableFuture<{self.boxed(rt)}>"
        return (javadoc(m["doc"], "  ") + f"  public {rt} {name}({rq} request) {{\n{sync}  }}\n\n"
                f"  /** The async counterpart of `{m['name']}`. */\n  public {future} {name}Async({rq} request) {{\n    return {lam};\n  }}\n\n")

    def boxed(self, ty: str) -> str:
        return ty

    def prefix_overloads(self, name: str, rt: str, future: str, request: str, fixed: list[tuple[str, str]], optional: list[tuple[str, str]], doc: str) -> str:
        """Java has no default arguments: one overload per shorter prefix of the optional trailing parameters (each passed as null), blocking and async."""
        out = []
        for count in range(len(optional)):
            given = optional[:count]
            params = ", ".join([f"{request} request", *[f"{t} {n}" for t, n in fixed], *[f"{t} {n}" for t, n in given], "Cancellation cancel"])
            args = ", ".join(["request", *[n for _, n in fixed], *[n for _, n in given], *["null"] * (len(optional) - count), "cancel"])
            out.append(f"  /** {doc} */\n  public {rt} {name}({params}) {{\n    {'' if rt == 'void' else 'return '}{name}({args});\n  }}\n\n"
                       f"  /** The async counterpart of `{name}`. */\n  public {future} {name}Async({params}) {{\n    return {name}Async({args});\n  }}\n\n")
        return "".join(out)

    def handler_method(self, f, m, name, rq, rt, extract, prepared, var) -> str:
        params = "".join(f", ToolHandler {ident(h)}" for h in m["handlers"])
        use = "".join(f", {ident(h)}" for h in m["handlers"])
        engine = f.get("host_engine")
        puts = "".join(
            f"    %%CLIENT%%.put(handlers, {lit(h)}, " + (f"Optional.ofNullable({ident(h)}).or(() -> Optional.ofNullable(engine)).orElse(null)" if engine == h else ident(h)) + ");\n"
            for h in m["handlers"])
        call = f"client.runHandlers({lit(m['op'])}, {self.encode_expr(m['request'], var)}, handlers, cancel, allowAsync)"
        decode = f"{self.resp_ty(m['response'])}.decode({call})" if m["response"] else call
        if rt == "void":
            sync, future, lam = f"    {decode};\n", "CompletableFuture<Void>", f"client.async(() -> {{\n      {name}Impl(request{use}, cancel, true);\n      return null;\n    }})"
        else:
            sync, future, lam = f"    {self.resp_ty(m['response'])} response = {decode};\n    return {extract};\n", f"CompletableFuture<{rt}>", f"client.async(() -> {name}Impl(request{use}, cancel, true))"
        return (f"  private {rt} {name}Impl({rq} request{params}, {CANCEL}, boolean allowAsync) {{\n{prepared}    Map<String, ToolHandler> handlers = new LinkedHashMap<>();\n{puts}{sync}  }}\n\n"
                f"  /** `{m['name']}` with the handlers it names (each optional) and the cancellation primitive. */\n  public {rt} {name}({rq} request{params}, {CANCEL}) {{\n"
                f"    {'' if rt == 'void' else 'return '}{name}Impl(request{use}, cancel, false);\n  }}\n\n"
                f"  /** The async counterpart of `{m['name']}`. */\n  public {future} {name}Async({rq} request{params}, {CANCEL}) {{\n    return {lam};\n  }}\n\n"
                + self.prefix_overloads(name, rt, future, rq, [], [("ToolHandler", ident(h)) for h in m["handlers"]], f"`{m['name']}` with only the first handlers given."))

    def completion_of(self, entry: str) -> tuple[dict, str]:
        e = self.d["entries"][entry.removeprefix("ish_ffi_")]
        return e, e["completion_entry"] or entry + "_completion"

    def callback_method(self, f: dict, c: dict, has_opts: bool) -> str:
        name, rq = ident(c["name"]), c["request"]
        rt, extract = self.result_type(c["response"], c["result"])
        prepared = self.prepared(rq, {}, f, has_opts)
        var = "prepared" if prepared else "request"
        entry, completion = self.completion_of(c["entry"])
        by = (entry["dispatch"] or {}).get("by")
        reg_field = (entry["dispatch"] or {}).get("registered_field")
        reserved = [r.removeprefix("__ish_") for r in c["reserved"]]
        params = "".join(f", ToolHandler {ident(r)}" for r in reserved)
        use = "".join(f", {ident(r)}" for r in reserved)
        routes = "".join(f"    %%CLIENT%%.put(routes, \"__ish_{r}\", {ident(r)}, client);\n" for r in reserved)
        payload = f"{self.encode_expr(rq, var)}"
        if reg_field and self.has_key(rq, reg_field):
            primary = f"{var}.{ident(self.member(rq, by)['name'])}()" if by and self.has_key(rq, by) else "Optional.empty()"
            given = ", ".join(f"{ident(r)} == null ? null : \"__ish_{r}\"" for r in reserved)
            payload = f"%%CLIENT%%.withNames({payload}, {lit(reg_field)}, %%CLIENT%%.names({primary}{', ' + given if given else ''}))"
        call = f"Calls.run(client, {lit(completion)}, {payload}, new Session(client, routes, handler.route(client), allowAsync, List.of()), cancel, 0)"
        decode = f"{c['response']}.decode({call})" if c["response"] else call
        if rt == "void":
            sync, future, lam = f"    {decode};\n", "CompletableFuture<Void>", f"client.async(() -> {{\n      {name}Impl(request, handler{use}, cancel, true);\n      return null;\n    }})"
        else:
            sync, future, lam = f"    {self.resp_ty(c['response'])} response = {decode};\n    return {extract};\n", f"CompletableFuture<{rt}>", f"client.async(() -> {name}Impl(request, handler{use}, cancel, true))"
        return (f"  private {rt} {name}Impl({rq} request, ToolHandler handler{params}, {CANCEL}, boolean allowAsync) {{\n{prepared}    Map<String, Session.Route> routes = new HashMap<>();\n{routes}{sync}  }}\n\n"
                f"  /** `{c['name']}`: the request, the host handler that serves every callback and the cancellation primitive. */\n  public {rt} {name}({rq} request, ToolHandler handler{params}, {CANCEL}) {{\n"
                f"    {'' if rt == 'void' else 'return '}{name}Impl(request, handler{use}, cancel, false);\n  }}\n\n"
                f"  /** The async counterpart of `{c['name']}`. */\n  public {future} {name}Async({rq} request, ToolHandler handler{params}, {CANCEL}) {{\n    return {lam};\n  }}\n\n"
                + self.prefix_overloads(name, rt, future, rq, [("ToolHandler", "handler")], [("ToolHandler", ident(r)) for r in reserved], f"`{c['name']}` with only the first reserved handlers given."))

    def dynamic_method(self, f: dict, m: dict, has_opts: bool) -> str:
        name, rq = ident(m["name"]), m["request"]
        rt, extract = self.result_type(m["response"], m["result"])
        prepared = self.prepared(rq, {}, f, has_opts)
        var = "prepared" if prepared else "request"
        call = f"client.runHandlers({lit(m['op'])}, {self.encode_expr(rq, var)}, handlers, cancel, allowAsync)"
        sync = f"{prepared}    {self.resp_ty(m['response'])} response = {self.resp_ty(m['response'])}.decode({call});\n    return {extract};\n"
        return (f"  private {rt} {name}Impl({rq} request, Map<String, ToolHandler> handlers, {CANCEL}, boolean allowAsync) {{\n{sync}  }}\n\n"
                f"  /** `{m['name']}`: the request, the handlers by registered name and the cancellation primitive. */\n  public {rt} {name}({rq} request, Map<String, ToolHandler> handlers, {CANCEL}) {{\n    return {name}Impl(request, handlers, cancel, false);\n  }}\n\n"
                f"  /** The async counterpart of `{m['name']}`. */\n  public CompletableFuture<{rt}> {name}Async({rq} request, Map<String, ToolHandler> handlers, {CANCEL}) {{\n    return client.async(() -> {name}Impl(request, handlers, cancel, true));\n  }}\n\n")

    def graph_methods(self, f: dict, has_opts: bool) -> str:
        g = f["graph"]
        rq, rs = g["run_request"], g["run_response"]
        vrq, vrs = g["validate_request"], g["validate_response"]
        prepared = self.prepared(rq, {}, f, has_opts)
        var = "prepared" if prepared else "request"
        vprepared = self.prepared(vrq, {}, f, has_opts).replace("prepared", "validated")
        vvar = "validated" if vprepared else "request"
        reg = self.member(rq, "registered_handlers")
        _, completion = self.completion_of(g["run_entry"])
        return (f"  /** Validates a graph definition or a graph builder handle (`{g['validate_op']}`). */\n  public {vrs} validateGraph({vrq} request) {{\n{vprepared}"
                f"    return client.call({lit(g['validate_op'])}, {self.encode_expr(vrq, vvar)}, {vrs}::decode);\n  }}\n\n"
                f"  /** The async counterpart of `validateGraph`. */\n  public CompletableFuture<{vrs}> validateGraphAsync({vrq} request) {{\n    return client.async(() -> validateGraph(request));\n  }}\n\n"
                f"  private {rs} runGraphImpl({rq} request, Map<String, ToolHandler> handlers, ToolHandler fallback, {CANCEL}, boolean allowAsync) {{\n{prepared}"
                f"    JsonNode payload = %%CLIENT%%.graphPayload({self.encode_expr(rq, var)}, {lit(reg['key'])}, handlers, fallback);\n"
                f"    return {rs}.decode(Calls.run(client, {lit(completion)}, payload, new Session(client, %%CLIENT%%.routes(client, handlers), %%CLIENT%%.fallback(client, fallback), allowAsync, List.of()), cancel, 0));\n  }}\n\n"
                f"  /** Runs the graph with one step handler per node handler name, an optional fallback handler and the cancellation primitive. */\n"
                f"  public {rs} runGraph({rq} request, Map<String, ToolHandler> handlers, ToolHandler fallback, {CANCEL}) {{\n    return runGraphImpl(request, handlers, fallback, cancel, false);\n  }}\n\n"
                f"  /** The async counterpart of `runGraph`. */\n  public CompletableFuture<{rs}> runGraphAsync({rq} request, Map<String, ToolHandler> handlers, ToolHandler fallback, {CANCEL}) {{\n"
                f"    return client.async(() -> runGraphImpl(request, handlers, fallback, cancel, true));\n  }}\n\n"
                + self.prefix_overloads("runGraph", rs, f"CompletableFuture<{rs}>", rq, [("Map<String, ToolHandler>", "handlers")], [("ToolHandler", "fallback")], "Runs the graph without a fallback handler."))

    def facade_files(self) -> dict[str, str]:
        out = {}
        for f in self.d["facades"].values():
            out.update(self.facade_java(f))
        return out

    # ---- entry classes ----
    def entry_class_java(self, c: dict) -> str:
        n = c["name"]
        owner = {"handle_field": "handle", "constructor_fields": [], "request_defaults": []}
        methods = []
        for m in c["methods"]:
            rq = self.req_ty(m["request"])
            rt, extract = self.result_type(m["response"], m["result"])
            prepared = self.prepared(m["request"], {}, owner, False)
            var = "prepared" if prepared else "request"
            name = ident(m["name"])
            call = f"client.call({lit(m['op'])}, {self.encode_expr(m['request'], var)}, {self.decode_ref(m['response'])})"
            if rt == "void":
                sync, future, lam = f"{prepared}    {call};\n", "CompletableFuture<Void>", f"client.async(() -> {{\n      {name}(request);\n      return null;\n    }})"
            else:
                sync, future, lam = f"{prepared}    {self.resp_ty(m['response'])} response = {call};\n    return {extract};\n", f"CompletableFuture<{rt}>", f"client.async(() -> {name}(request))"
            methods.append(javadoc(m["doc"], "  ") + f"  public {rt} {name}({rq} request) {{\n{sync}  }}\n\n"
                           f"  /** The async counterpart of `{m['name']}`. */\n  public {future} {name}Async({rq} request) {{\n    return {lam};\n  }}\n\n")
        return (HEAD + IMPORTS + javadoc(c["doc"]) + f"public final class {n} implements AutoCloseable {{\n  private final %%CLIENT%% client;\n  private final HandleCell handle;\n  private final {c['response']} opened;\n\n"
                f"  {n}(%%CLIENT%% client, HandleCell handle, {c['response']} opened) {{\n    this.client = client;\n    this.handle = handle;\n    this.opened = opened;\n  }}\n\n"
                f"  /** The open call's answer, as Rust gave it. */\n  public {c['response']} opened() {{\n    return opened;\n  }}\n\n"
                f"  /** The handle of the opened object. */\n  public String handleId() {{\n    return handle.id();\n  }}\n\n"
                f"  /** Releases the handle; Rust ends the host session with its closed notice. Idempotent. */\n  @Override\n  public void close() {{\n    handle.close();\n  }}\n\n"
                f"  /** The async counterpart of `close`. */\n  public CompletableFuture<Void> closeAsync() {{\n    return client.async(() -> {{\n      close();\n      return null;\n    }});\n  }}\n\n"
                + "".join(methods).rstrip() + "\n}\n")

    def entry_open_methods(self) -> str:
        out = []
        for c in self.d["entry_classes"]:
            n, h = c["name"], c["handlers"]
            names_field = self.member(c["request"], h["names_field"])
            names_ty = names_field["type"]["of"]
            wrap = "" if names_ty["k"] == "string" else f".map({names_ty['name']}::new)"
            creator_resp = c["response"]
            hf = self.member(creator_resp, "handle")
            handle_expr = ("response.handle().orElseThrow(() -> IshException.library(\"the open call answered no handle\"))" if self.is_optional(self.T[creator_resp], hf) else "response.handle()")
            fixed = ""
            if h.get("fixed"):
                fixed = f"    %%CLIENT%%.only(this, handlers, List.of({', '.join(lit(x) for x in h['fixed'])}));\n"
            names_expr = f"handlers.keySet().stream().filter(name -> !List.of({', '.join(lit(x) for x in h.get('unlisted', []))}).contains(name)){wrap}.toList()"
            out.append(
                f"  /** {c['doc']} The handlers' names are the request's `{h['names_field']}`. */\n  public {n} {self.camel_open(c['open'])}({c['request']} request, Map<String, ToolHandler> handlers) {{\n    requireOpen();\n{fixed}"
                f"    {c['request']} given = {self.default_request(c['request'])};\n"
                f"    {c['request']} named = {self.copy_with(c['request'], 'given', {h['names_field']: self.member_value(c['request'], h['names_field'], names_expr)})};\n"
                f"    Session session = new Session(this, Map.of(), ToolHandler.table(this, handlers), true, List.of({lit(c['close_notice'])}));\n"
                f"    {creator_resp} response = {creator_resp}.decode(Calls.open(this, {lit(c['entry'])}, {self.encode_expr(c['request'], 'named')}, session));\n"
                f"    return new {n}(this, new HandleCell(this, {handle_expr}, true, {lit(n)}), response);\n  }}\n\n"
                f"  /** The async counterpart of `{self.camel_open(c['open'])}`. */\n  public CompletableFuture<{n}> {self.camel_open(c['open'])}Async({c['request']} request, Map<String, ToolHandler> handlers) {{\n"
                f"    return async(() -> {self.camel_open(c['open'])}(request, handlers));\n  }}\n\n")
        return "".join(out)

    @staticmethod
    def camel_open(name: str) -> str:
        return ident(name)

    def connector_java(self) -> str:
        c = self.d["connector"]
        rq = c["request"]
        resp = self.d["entries"][c["spec_entry"].removeprefix("ish_ffi_")]["response"]
        hf = self.member(resp, "handle")
        handle_expr = ("response.handle().orElseThrow(() -> IshException.library(\"the open call answered no handle\"))" if self.is_optional(self.T[resp], hf) else "response.handle()")
        name = ident(c["open"])
        return (f"  /** {c['doc']} */\n  public PersistenceStore {name}({rq} request, StorageHandler storage, StorageCloseHandler storageClose) {{\n    requireOpen();\n"
                f"    Session session = new Session(this, Map.of(\"__ish_storage\", storage.route(this)), null, true, List.of({lit(c['close_notice'])}));\n"
                f"    Optional.ofNullable(storageClose).ifPresent(close -> session.onClosed(() -> %%CLIENT%%.closeStorage(this, close)));\n"
                f"    {resp} response = {resp}.decode(Calls.open(this, {lit(c['entry'])}, {self.encode_expr(rq, 'request')}, session));\n"
                f"    return PersistenceStore.attach(this, {handle_expr});\n  }}\n\n"
                f"  /** `{name}` without a storage close handler. */\n  public PersistenceStore {name}({rq} request, StorageHandler storage) {{\n    return {name}(request, storage, null);\n  }}\n\n"
                f"  /** The async counterpart of `{name}`. */\n  public CompletableFuture<PersistenceStore> {name}Async({rq} request, StorageHandler storage, StorageCloseHandler storageClose) {{\n"
                f"    return async(() -> {name}(request, storage, storageClose));\n  }}\n\n"
                f"  /** The async counterpart of `{name}`, without a storage close handler. */\n  public CompletableFuture<PersistenceStore> {name}Async({rq} request, StorageHandler storage) {{\n    return {name}Async(request, storage, null);\n  }}\n\n")

    # ---- the agent entry points ----
    def agent_files(self) -> dict[str, str]:
        ah = self.d["runtime"]["agent_handlers"]
        comps, cdefs = [], []
        for f in ah["fields"]:
            kn = pascal(f["kind"]) + "Handler"
            if f.get("list"):
                ty, empty = f"List<{f['list']}>", "List.of()"
            elif f.get("map"):
                ty, empty = f"Map<String, {kn}>", "Map.of()"
            else:
                ty, empty = f"Optional<{kn}>", "Optional.empty()"
            n = ident(f["name"])
            comps.append(f"{ty} {n}")
            cdefs.append((ty, n, f["doc"], empty))
        files = {
            "AgentHandlers.java": (HEAD + "import java.util.*;\n\n" + javadoc(ah["description"]) + f"public record AgentHandlers({', '.join(comps)}) {{\n"
                                   + constructors("AgentHandlers", cdefs) + "}\n"),
        }
        for f in ah["fields"]:
            if f.get("list"):
                files[f"{f['list']}.java"] = HEAD + javadoc(f["doc"]) + f"public record {f['list']}({f['descriptor']} descriptor, ToolHandler handler) {{}}\n"
        files["Agents.java"] = self.agents_java()
        files["AgentStream.java"] = self.stream_java()
        return files

    def agents_java(self) -> str:
        ah = self.d["runtime"]["agent_handlers"]
        lists = [f for f in ah["fields"] if f.get("list")]
        mask_rows = "".join(
            f"    handlers.{ident(f['name'])}().ifPresent(handler -> routes.put({lit(f['callback'])}, handler.route(client)));\n" for f in ah["fields"] if f.get("mask"))
        mask_expr = " | ".join(f"%%CLIENT%%.bit(handlers.{ident(f['name'])}(), {f['mask']})" for f in ah["fields"] if f.get("mask"))
        return (HEAD + IMPORTS + "/** Reports the handlers' facts to `agent.request.compose` and builds the table of handlers Rust's answer names. */\nfinal class Agents {\n"
                "  /** The composed request, the routes by callback name and the handler mask. */\n  record Composed(JsonNode request, Map<String, Session.Route> routes, int mask) {}\n\n"
                "  private Agents() {}\n\n"
                "  private static ObjectNode primitive(String kind, JsonNode descriptor, Optional<String> name) {\n"
                "    ObjectNode primitive = Json.object();\n    primitive.put(\"kind\", kind);\n    primitive.set(\"name\", name.<JsonNode>map(Json::str).orElse(NullNode.getInstance()));\n"
                "    primitive.put(\"has_executor\", true);\n    primitive.set(\"descriptor\", descriptor);\n    return primitive;\n  }\n\n"
                "  private static List<ObjectNode> primitives(AgentHandlers handlers) {\n    List<ObjectNode> primitives = new ArrayList<>();\n"
                + "".join(f"    handlers.{ident(f['name'])}().forEach(item -> primitives.add(primitive({lit(f['fact'])}, {f['descriptor']}.encode(item.descriptor()), item.descriptor().name())));\n" for f in lists) +
                "    return primitives;\n  }\n\n"
                "  private static JsonNode host(AgentRun run) {\n    ObjectNode host = Json.object();\n    ArrayNode list = host.putArray(\"primitives\");\n    primitives(run.handlers()).forEach(list::add);\n"
                "    Optional.of(run.handlers().hostPersistence().keySet()).filter(names -> !names.isEmpty()).ifPresent(names -> host.set(\"persistence_hooks\", Json.listOf(Json::str).apply(names.stream().sorted().toList())));\n"
                "    Optional.of(models(run)).filter(models -> !models.isEmpty()).ifPresent(models -> {\n      host.set(\"model_arguments\", Json.listOf(Json::same).apply(models));\n"
                "      host.set(\"model_provider_options\", run.request().model().<JsonNode>map(ModelConfig::encode).orElse(NullNode.getInstance()));\n    });\n    return host;\n  }\n\n"
                "  private static ObjectNode provider(String field, boolean config) {\n    ObjectNode argument = Json.object();\n    argument.put(\"field\", field);\n    argument.put(\"host_provider\", true);\n    argument.put(\"config\", config);\n    return argument;\n  }\n\n"
                "  private static List<JsonNode> models(AgentRun run) {\n    List<JsonNode> models = new ArrayList<>();\n    boolean config = run.request().model().isPresent();\n"
                "    run.handlers().model().ifPresent(model -> models.add(provider(\"model_provider\", config)));\n"
                "    run.handlers().draftModel().ifPresent(model -> models.add(provider(\"draft_model_provider\", config)));\n    return models;\n  }\n\n"
                "  /** One agent run's request and handlers. */\n  record AgentRun(AgentRunRequest request, AgentHandlers handlers) {}\n\n"
                "  static Composed compose(%%CLIENT%% client, AgentRunRequest request, AgentHandlers handlers) {\n"
                "    AgentRun run = new AgentRun(request, handlers);\n    ObjectNode payload = Json.object();\n    payload.set(\"request\", AgentRunRequest.encode(request));\n    payload.set(\"host\", host(run));\n"
                "    JsonNode composed = client.callValue(\"agent.request.compose\", payload);\n"
                "    List<String> order = Json.readList(Json::asString).apply(composed.path(\"primitive_order\"));\n"
                "    Map<String, Session.Route> routes = new HashMap<>();\n    Map<String, ToolHandler> subagents = new TreeMap<>();\n"
                "    List<ToolHandler> table = new ArrayList<>();\n    List<Boolean> served = new ArrayList<>();\n"
                + "".join(f"    handlers.{ident(f['name'])}().forEach(item -> {{\n      table.add(item.handler());\n      served.add({'false' if f['fact'] == 'host_subagent' else 'true'});\n    }});\n" for f in lists) +
                "    for (int index = 0; index < Math.min(order.size(), table.size()); index++) {\n      assign(client, routes, subagents, order.get(index), table.get(index), served.get(index));\n    }\n"
                "    %%CLIENT%%.putIfAny(routes, \"__ish_host_subagent\", subagents, \"subagent_name\", \"subagent\", client);\n"
                "    %%CLIENT%%.putIfAny(routes, \"__ish_host_persistence\", handlers.hostPersistence(), \"hook\", \"host_persistence\", client);\n"
                f"{mask_rows}"
                f"    return new Composed(composed.path(\"request\"), routes, {mask_expr});\n  }}\n\n"
                "  private static void assign(%%CLIENT%% client, Map<String, Session.Route> routes, Map<String, ToolHandler> subagents, String name, ToolHandler handler, boolean tool) {\n"
                "    if (tool) {\n      routes.put(name, handler.route(client));\n      return;\n    }\n    subagents.put(name, handler);\n  }\n}\n")

    def stream_java(self) -> str:
        ev = self.member("AgentStreamAdvanceResponse", "event")
        evt = self.jty(ev["type"])
        return (HEAD + IMPORTS + "import java.util.Iterator;\nimport java.util.concurrent.Flow;\nimport java.util.concurrent.atomic.AtomicBoolean;\nimport java.util.concurrent.atomic.AtomicLong;\nimport java.util.stream.Stream;\n\n" +
                javadoc("One Rust pull stream of an agent run: synchronous iteration (iterator), asynchronous iteration (nextAsync), result and close.") +
                f"public final class AgentStream implements Iterable<{evt}>, AutoCloseable {{\n"
                "  private final %%CLIENT%% client;\n  private final HandleCell stream;\n  private final Session session;\n  private final NativeToken token;\n  private volatile boolean ended;\n\n"
                "  AgentStream(%%CLIENT%% client, HandleCell stream, Session session, NativeToken token) {\n    this.client = client;\n    this.stream = stream;\n    this.session = session;\n    this.token = token;\n  }\n\n"
                f"  /** Takes the next event; empty at the end (`agent.stream.advance`). The first call starts the run. */\n  public Optional<{evt}> next() {{\n"
                "    AgentStreamAdvanceResponse response = client.agentStreamAdvance("+self.make('AgentStreamAdvanceRequest', {'stream': 'stream.id()'})+");\n"
                "    ended = response.event().isEmpty();\n    return response.event();\n  }\n\n"
                f"  /** The async counterpart of `next`: the asynchronous iteration. */\n  public CompletableFuture<Optional<{evt}>> nextAsync() {{\n    return client.async(this::next);\n  }}\n\n"
                "  /** Adds `n` to the outstanding demand (`agent.stream.demand`). */\n  public AgentStreamDemandResponse request(long n) {\n"
                "    return client.agentStreamDemand("+self.make('AgentStreamDemandRequest', {'stream': 'stream.id()', 'n': 'n'})+");\n  }\n\n"
                "  /** The async counterpart of `request`. */\n  public CompletableFuture<AgentStreamDemandResponse> requestAsync(long n) {\n    return client.async(() -> request(n));\n  }\n\n"
                "  /** Waits for the run and returns its response; empty after an early stop (`agent.stream.result`). */\n  public Optional<AgentRunResponse> result() {\n"
                "    JsonNode response = client.callValue(\"agent.stream.result\", AgentStreamResultRequest.encode("+self.make('AgentStreamResultRequest', {'stream': 'stream.id()'})+"));\n"
                "    return Json.field(response, \"result\").map(AgentRunResponse::decode);\n  }\n\n"
                "  /** The async counterpart of `result`. */\n  public CompletableFuture<Optional<AgentRunResponse>> resultAsync() {\n    return client.async(this::result);\n  }\n\n"
                "  /** Stops the stream early and releases it (`agent.stream.close`, `handle.close`). Idempotent. */\n  @Override\n  public void close() {\n"
                "    if (!stream.isClosed()) {\n      client.agentStreamClose("+self.make('AgentStreamCloseRequest', {'stream': 'stream.id()'})+");\n    }\n    stream.close();\n  }\n\n"
                "  /** The async counterpart of `close`. */\n  public CompletableFuture<Void> closeAsync() {\n    return client.async(() -> {\n      close();\n      return null;\n    });\n  }\n\n"
                f"  /** Synchronous iteration: calls `next` until the end. */\n  @Override\n  public Iterator<{evt}> iterator() {{\n    return Stream.generate(this::next).takeWhile(Optional::isPresent).map(Optional::get).iterator();\n  }}\n\n"
                + AITER.replace("EVT", evt))

    def client_java(self) -> str:
        cl = self.d["runtime"]["client"]
        methods = []
        for m in self.d["client_methods"]:
            name, rq, rs = ident(m["name"]), self.req_ty(m["request"]), self.resp_ty(m["response"])
            methods.append(javadoc(m["doc"], "  ") +
                           f"  public {rs} {name}({rq} request) {{\n    return call({lit(m['op'])}, {self.encode_expr(m['request'], 'request')}, {self.decode_ref(m['response'])});\n  }}\n\n"
                           f"  /** The async counterpart of `{m['name']}`. */\n  public CompletableFuture<{rs}> {name}Async({rq} request) {{\n    return async(() -> {name}(request));\n  }}\n\n")
        entry = '"ish_ffi_agent_run_completion_v2"'
        return (HEAD + IMPORTS + "import java.util.concurrent.ExecutorService;\nimport java.util.concurrent.Executors;\nimport java.util.concurrent.atomic.AtomicBoolean;\nimport java.util.function.Function;\nimport java.util.function.Supplier;\n\n" +
                javadoc("The explicit client every class and call belongs to. `close` ends it: every later call fails with Rust's `client_closed` error.") +
                "public final class %%CLIENT%% implements AutoCloseable {\n"
                "  private static final ExecutorService WORKERS = Executors.newCachedThreadPool(Thread.ofPlatform().daemon().factory());\n\n"
                "  private final Native lib;\n  private final AtomicBoolean closed = new AtomicBoolean();\n\n"
                "  private %%CLIENT%%(Native lib) {\n    this.lib = lib;\n  }\n\n"
                "  /** Opens a client: loads the native library (the process's one library) and checks its ABI version. */\n  public static %%CLIENT%% open(ClientOptions options) {\n"
                "    return new %%CLIENT%%(Kernel.load(Optional.ofNullable(options).flatMap(ClientOptions::nativeLibrary).orElse(null)));\n  }\n\n"
                "  /** The async counterpart of `open`. */\n  public static CompletableFuture<%%CLIENT%%> openAsync(ClientOptions options) {\n    return CompletableFuture.supplyAsync(() -> open(options), WORKERS);\n  }\n\n"
                "  /** Closes the client; every later call fails with Rust's `client_closed` error. Idempotent. */\n  @Override\n  public void close() {\n    closed.set(true);\n  }\n\n"
                "  /** The async counterpart of `close`. */\n  public CompletableFuture<Void> closeAsync() {\n    close();\n    return CompletableFuture.completedFuture(null);\n  }\n\n"
                "  /** Whether `close` was called. */\n  public boolean isClosed() {\n    return closed.get();\n  }\n\n"
                "  /** The ABI version of the native core. */\n  public AbiVersion abiVersion() {\n    requireOpen();\n    long encoded = lib.abiVersion();\n    return new AbiVersion(encoded >> 16, encoded & 0xffff);\n  }\n\n"
                "  /** The async counterpart of `abiVersion`. */\n  public CompletableFuture<AbiVersion> abiVersionAsync() {\n    return async(this::abiVersion);\n  }\n\n"
                "  Native library() {\n    return lib;\n  }\n\n"
                "  <R> CompletableFuture<R> async(Supplier<R> work) {\n    return CompletableFuture.supplyAsync(work, WORKERS);\n  }\n\n"
                "  void requireOpen() {\n    if (closed.get()) {\n      throw require(\"client\", \"closed\", null);\n    }\n  }\n\n"
                "  /** Rust's own error for a state the host found (client closed, handler not registered, ...), built by `host.state.require`. */\n"
                "  IshException require(String subject, String state, String name) {\n    ObjectNode payload = Json.object();\n    payload.put(\"subject\", subject);\n    payload.put(\"state\", state);\n"
                "    Optional.ofNullable(name).ifPresent(given -> payload.put(\"name\", given));\n    try {\n      Json.open(lib.call(\"host.state.require\", Json.text(payload)));\n    } catch (IshException error) {\n      return error;\n    }\n"
                "    return IshException.library(subject + \" is \" + state);\n  }\n\n"
                "  /** Releases a handle (`handle.close`). */\n  void closeHandle(String id) {\n    ObjectNode payload = Json.object();\n    payload.put(\"handle\", id);\n    Json.open(lib.call(\"handle.close\", Json.text(payload)));\n  }\n\n"
                "  <R> R call(String operation, JsonNode request, Function<JsonNode, R> decoder) {\n    return decoder.apply(callValue(operation, request));\n  }\n\n"
                "  JsonNode callValue(String operation, JsonNode request) {\n    requireOpen();\n    return Json.open(lib.call(operation, Json.text(request)));\n  }\n\n"
                "  /** Runs an operation through the completion call with the named handlers. */\n  JsonNode runHandlers(String operation, JsonNode request, Map<String, ToolHandler> handlers, Cancellation cancel, boolean allowAsync) {\n"
                "    requireOpen();\n    ObjectNode payload = Json.object();\n    payload.put(\"operation\", operation);\n    payload.set(\"payload\", withNames(request, \"registered_handlers\", List.copyOf(handlers.keySet())));\n"
                "    return Calls.run(this, \"ish_ffi_call_with_completion_handlers\", payload, new Session(this, routes(this, handlers), null, allowAsync, List.of()), cancel, 0);\n  }\n\n"
                "  static JsonNode withNames(JsonNode request, String field, List<String> names) {\n    ObjectNode payload = request.deepCopy();\n    payload.set(field, Json.listOf(Json::str).apply(names));\n    return payload;\n  }\n\n"
                "  static List<String> names(Optional<String> primary, String... reserved) {\n    List<String> names = new ArrayList<>(primary.stream().toList());\n    Arrays.stream(reserved).filter(Objects::nonNull).forEach(names::add);\n    return names;\n  }\n\n"
                "  static Map<String, Session.Route> routes(%%CLIENT%% client, Map<String, ToolHandler> handlers) {\n    Map<String, Session.Route> routes = new HashMap<>();\n    handlers.forEach((name, handler) -> routes.put(name, handler.route(client)));\n    return routes;\n  }\n\n"
                "  static Session.Route fallback(%%CLIENT%% client, ToolHandler fallback) {\n    return Optional.ofNullable(fallback).map(handler -> handler.route(client)).orElse(null);\n  }\n\n"
                "  static JsonNode graphPayload(JsonNode request, String field, Map<String, ToolHandler> handlers, ToolHandler fallback) {\n"
                "    return fallback == null ? withNames(request, field, List.copyOf(handlers.keySet())) : request;\n  }\n\n"
                "  static void put(Map<String, ToolHandler> handlers, String name, ToolHandler handler) {\n    Optional.ofNullable(handler).ifPresent(given -> handlers.put(name, given));\n  }\n\n"
                "  static void put(Map<String, Session.Route> routes, String name, ToolHandler handler, %%CLIENT%% client) {\n    Optional.ofNullable(handler).ifPresent(given -> routes.put(name, given.route(client)));\n  }\n\n"
                "  static int bit(Optional<?> handler, int mask) {\n    return handler.isPresent() ? mask : 0;\n  }\n\n"
                "  static void putIfAny(Map<String, Session.Route> routes, String callback, Map<String, ToolHandler> handlers, String field, String subject, %%CLIENT%% client) {\n"
                "    Optional.of(handlers).filter(given -> !given.isEmpty()).ifPresent(given -> routes.put(callback, ToolHandler.selected(client, given, field, subject)));\n  }\n\n"
                "  static void only(%%CLIENT%% client, Map<String, ToolHandler> handlers, List<String> fixed) {\n    handlers.keySet().stream().filter(name -> !fixed.contains(name)).findFirst().ifPresent(name -> {\n      throw client.require(\"handler\", \"not_registered\", name);\n    });\n  }\n\n"
                "  static void closeStorage(%%CLIENT%% client, StorageCloseHandler close) {\n    try {\n      close.route(client).serve(\"\", NullNode.getInstance(), new Cancellation(), 0).join();\n    } catch (Exception ignored) {\n      // a storage close hook never raises\n    }\n  }\n\n"
                + self.agent_client_methods(entry) + self.entry_open_methods() + self.connector_java() + "".join(methods).rstrip() + "\n}\n")

    def agent_client_methods(self, entry: str) -> str:
        return (
            "  private AgentRunResponse agentRunImpl(AgentRunRequest request, AgentHandlers handlers, Cancellation cancel, boolean allowAsync) {\n"
            "    requireOpen();\n    Agents.Composed composed = Agents.compose(this, request, handlers);\n"
            "    Session session = new Session(this, composed.routes(), null, allowAsync, List.of());\n"
            f"    return AgentRunResponse.decode(Calls.run(this, {entry}, composed.request(), session, cancel, composed.mask()));\n  }}\n\n"
            "  /** Runs the agent (`agent.run`): the request, the handlers and the cancellation primitive. */\n  public AgentRunResponse agentRun(AgentRunRequest request, AgentHandlers handlers, Cancellation cancel) {\n    return agentRunImpl(request, handlers, cancel, false);\n  }\n\n"
            "  /** The async counterpart of `agentRun`. */\n  public CompletableFuture<AgentRunResponse> agentRunAsync(AgentRunRequest request, AgentHandlers handlers, Cancellation cancel) {\n    return async(() -> agentRunImpl(request, handlers, cancel, true));\n  }\n\n"
            "  private AgentStream agentStreamImpl(AgentRunRequest request, AgentHandlers handlers, Cancellation cancel, boolean allowAsync) {\n"
            "    requireOpen();\n    AgentStreamOpenResponse opened = agentStreamOpen(new AgentStreamOpenRequest());\n    String id = opened.stream();\n"
            "    Agents.Composed composed = Agents.compose(this, request, handlers);\n    ObjectNode payload = composed.request().deepCopy();\n    payload.put(\"stream_handle\", id);\n"
            "    Session session = new Session(this, composed.routes(), null, allowAsync, List.of());\n"
            f"    NativeToken token = Calls.start(this, {entry}, payload, session, cancel, composed.mask());\n"
            "    return new AgentStream(this, new HandleCell(this, id, true, null, \"stream\"), session, token);\n  }\n\n"
            "  /** Starts an agent stream (`agent.stream.open` and the run entry point); the run starts with the first pull. */\n  public AgentStream agentStream(AgentRunRequest request, AgentHandlers handlers, Cancellation cancel) {\n    return agentStreamImpl(request, handlers, cancel, false);\n  }\n\n"
            "  /** The async counterpart of `agentStream`. */\n  public CompletableFuture<AgentStream> agentStreamAsync(AgentRunRequest request, AgentHandlers handlers, Cancellation cancel) {\n    return async(() -> agentStreamImpl(request, handlers, cancel, true));\n  }\n\n")

    def class_files(self) -> dict[str, str]:
        files = {}
        files["ClientOptions.java"] = self.opt_record("ClientOptions", [{"name": i["name"], "type": i["type"], "doc": i["doc"]} for i in self.d["runtime"]["client"]["options"]], "Options of `%%CLIENT%%.open`.")
        files["%%CLIENT%%.java"] = self.client_java()
        files.update(self.agent_files())
        files.update(self.facade_files())
        for c in self.d["entry_classes"]:
            files[f"{c['name']}.java"] = self.entry_class_java(c)
        return files
