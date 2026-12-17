"""Java emission of the classes: the client, the facades, the entry classes, the agent entry points and the stream."""

from __future__ import annotations

from java_util import BANNER, PKG, SCALARS, constructors, getter, ident, javadoc, lit, pascal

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
        return self.jty(f["type"]), f"response.{getter(ident(f['name']))}()"

    def make(self, struct: str, values: dict[str, str]) -> str:
        """`new T(...)` holding the given members (key -> Java expression of the member's type) and every other member unset."""
        t = self.T[struct]
        args = []
        for f in t["fields"]:
            if f["key"] in values:
                args.append(values[f["key"]])
            elif self.is_optional(t, f):
                args.append("null")
            else:
                raise SystemExit(f"{struct}.{f['key']} is required and not given")
        if t["open"] and not t.get("union_member"):
            args.append("null")
        return f"new {struct}({', '.join(args)})"

    def json_literal(self, struct: str, key: str, value) -> str:
        """The JSON expression of a fixed member value."""
        t = self.member(struct, key)["type"]
        if t["k"] == "boolean":
            return f"Json.bool({'true' if value else 'false'})"
        if t["k"] in ("string", "type"):
            return f"Json.str({lit(value)})"
        raise SystemExit(f"fixed value for {struct}.{key} of type {t}")

    def prepared(self, request_type: str | None, fixed: dict, owner: dict, options: bool, var: str = "body") -> str:
        """The statements that make the request body `var`: Rust layers the facade options' values, the request and the members
        the SDK fixes (the handle, fixed values) with `agent.request.layer`; empty when the request goes as it is."""
        if request_type is None:
            return ""
        fixes, defaults = [], []
        if owner.get("handle_field") and self.has_key(request_type, owner["handle_field"]):
            fixes.append(f"    {var}Fixed.set({lit(owner['handle_field'])}, Json.str(handle.id()));\n")
        for key, value in fixed.items():
            fixes.append(f"    {var}Fixed.set({lit(key)}, {self.json_literal(request_type, key, value)});\n")
        if options:
            for item in owner.get("constructor_fields", []) + owner.get("request_defaults", []):
                if self.has_key(request_type, item["key"]):
                    enc = "Json::str" if self.opt_ty(item["type"]) == "String" else self.enc(item["type"])
                    defaults.append(f"    Json.putFrom({var}Defaults, {lit(item['key'])}, options, {owner['name']}Options::{getter(ident(item['name']))}, {enc});\n")
        if not fixes and not defaults:
            return ""
        below = f"    ObjectNode {var}Defaults = Json.object();\n" + "".join(defaults) if defaults else ""
        above = f"    ObjectNode {var}Fixed = Json.object();\n" + "".join(fixes) if fixes else ""
        return (below + above
                + f"    JsonNode {var} = client.layer({var + 'Defaults' if defaults else 'null'}, {self.encode_expr(request_type, 'request')}, {var + 'Fixed' if fixes else 'null'});\n")

    def payload(self, request_type: str | None, prepared: str, var: str = "body") -> str:
        return var if prepared else self.encode_expr(request_type, "request")

    def opt_record(self, name: str, items: list[dict], doc: str) -> str:
        """A record of optional members with plain constructors, no codec (facade and client options)."""
        comps = [(ident(i["name"]), self.opt_ty(i["type"]), i.get("doc", "")) for i in items]
        return (HEAD + "import com.fasterxml.jackson.databind.JsonNode;\nimport java.util.*;\n\n" + javadoc(doc) + f"public final class {name} {{\n"
                + constructors(name, [(t, n, d, "null") for n, t, d in comps]) + "}\n")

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
            ctor_body.append("    this.options = options;\n")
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
            handle_expr = "Json.handleOf(response.getHandle())"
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
            base = self.jty(mf["type"])
            acc = f"created.{getter(ident(mf['name']))}()"
            known = "absent for an attached or borrowed handle" if p["optional"] else "known only to the class that created the handle"
            body.append(f"  /** `{p['field']}` of the creator's answer ({known}); null when this class did not create the handle. */\n  public {base} {getter(ident(p['name']))}() {{\n    return created == null ? null : {acc};\n  }}\n\n")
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
        var = self.payload(m["request"], prepared)
        if m["handlers"]:
            return self.handler_method(f, m, name, rq, rt, extract, prepared, var)
        cancellable = bool(m.get("cancellable"))
        extra, use = (", Cancellation cancel", ", cancel") if cancellable else ("", "")
        call = f"client.call({lit(m['op'])}, {var}, {self.decode_ref(m['response'])}{use})"
        if rt == "void":
            sync = f"{prepared}    {call};\n"
            lam = (f"client.async(cancel, c -> {{\n      {name}(request, c);\n      return null;\n    }})" if cancellable
                   else f"client.async(() -> {{\n      {name}(request);\n      return null;\n    }})")
            future = "CompletableFuture<Void>"
        else:
            sync = f"{prepared}    {self.resp_ty(m['response'])} response = {call};\n    return {extract};\n"
            lam = f"client.async(cancel, c -> {name}(request, c))" if cancellable else f"client.async(() -> {name}(request))"
            future = f"CompletableFuture<{self.boxed(rt)}>"
        text = (javadoc(m["doc"], "  ") + f"  public {rt} {name}({rq} request{extra}) {{\n{sync}  }}\n\n"
                f"  /** The async counterpart of `{m['name']}`. */\n  public {future} {name}Async({rq} request{extra}) {{\n    return {lam};\n  }}\n\n")
        if cancellable:
            text += (f"  /** `{m['name']}` without a cancellation. */\n  public {rt} {name}({rq} request) {{\n    {'' if rt == 'void' else 'return '}{name}(request, null);\n  }}\n\n"
                     f"  /** The async counterpart of `{m['name']}`, without a cancellation. */\n  public {future} {name}Async({rq} request) {{\n    return {name}Async(request, new Cancellation());\n  }}\n\n")
        return text

    def boxed(self, ty: str) -> str:
        return ty

    def prefix_overloads(self, name: str, rt: str, future: str, request: str, fixed: list[tuple[str, str]], optional: list[tuple[str, str]], doc: str) -> str:
        """Java has no default arguments: one overload per shorter prefix of the optional trailing parameters (each passed as null), plus overloads omitting Cancellation, blocking and async."""
        out = []
        for count in range(len(optional) + 1):
            given = optional[:count]
            prefix_params = [f"{request} request", *[f"{t} {n}" for t, n in fixed], *[f"{t} {n}" for t, n in given]]
            prefix_args = ["request", *[n for _, n in fixed], *[n for _, n in given]]
            if count < len(optional):
                params = ", ".join([*prefix_params, "Cancellation cancel"])
                args = ", ".join([*prefix_args, *["null"] * (len(optional) - count), "cancel"])
                out.append(f"  /** {doc} */\n  public {rt} {name}({params}) {{\n    {'' if rt == 'void' else 'return '}{name}({args});\n  }}\n\n"
                           f"  /** The async counterpart of `{name}`. */\n  public {future} {name}Async({params}) {{\n    return {name}Async({args});\n  }}\n\n")
            no_cancel_params = ", ".join(prefix_params)
            no_cancel_args = ", ".join([*prefix_args, *["null"] * (len(optional) - count), "null"])
            async_args = ", ".join([*prefix_args, *["null"] * (len(optional) - count), "new Cancellation()"])
            out.append(f"  /** {doc} */\n  public {rt} {name}({no_cancel_params}) {{\n    {'' if rt == 'void' else 'return '}{name}({no_cancel_args});\n  }}\n\n"
                       f"  /** The async counterpart of `{name}`. */\n  public {future} {name}Async({no_cancel_params}) {{\n    return {name}Async({async_args});\n  }}\n\n")
        return "".join(out)

    def handler_method(self, f, m, name, rq, rt, extract, prepared, var) -> str:
        params = "".join(f", ToolHandler {ident(h)}" for h in m["handlers"])
        use = "".join(f", {ident(h)}" for h in m["handlers"])
        engine = f.get("host_engine")
        puts = "".join(
            f"    %%CLIENT%%.put(handlers, {lit(h)}, " + (f"{ident(h)} == null ? engine : {ident(h)}" if engine == h else ident(h)) + ");\n"
            for h in m["handlers"])
        call = f"client.runHandlers({lit(m['op'])}, {var}, handlers, cancel, allowAsync)"
        decode = f"{self.resp_ty(m['response'])}.decode({call})" if m["response"] else call
        if rt == "void":
            sync, future, lam = f"    {decode};\n", "CompletableFuture<Void>", f"client.async(cancel, c -> {{\n      {name}Impl(request{use}, c, true);\n      return null;\n    }})"
        else:
            sync, future, lam = f"    {self.resp_ty(m['response'])} response = {decode};\n    return {extract};\n", f"CompletableFuture<{rt}>", f"client.async(cancel, c -> {name}Impl(request{use}, c, true))"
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
        if not prepared:
            prepared = f"    JsonNode body = {self.encode_expr(rq, 'request')};\n"
        var = "body"
        entry, completion = self.completion_of(c["entry"])
        by = (entry["dispatch"] or {}).get("by")
        reg_field = (entry["dispatch"] or {}).get("registered_field")
        reserved = [r.removeprefix("__ish_") for r in c["reserved"]]
        params = "".join(f", ToolHandler {ident(r)}" for r in reserved)
        use = "".join(f", {ident(r)}" for r in reserved)
        routes = "".join(f"    %%CLIENT%%.put(routes, \"__ish_{r}\", {ident(r)}, client);\n" for r in reserved)
        payload = var
        if reg_field and self.has_key(rq, reg_field):
            primary = f"Json.get({var}, {lit(by)}, Json::asString)" if by and self.has_key(rq, by) else "null"
            given = ", ".join(f"{ident(r)} == null ? null : \"__ish_{r}\"" for r in reserved)
            payload = f"client.withNames({payload}, {lit(reg_field)}, %%CLIENT%%.names({primary}{', ' + given if given else ''}))"
        call = f"Calls.run(client, {lit(completion)}, {payload}, new Session(client, routes, handler.route(client), allowAsync, List.of()), cancel, 0)"
        decode = f"{c['response']}.decode({call})" if c["response"] else call
        if rt == "void":
            sync, future, lam = f"    {decode};\n", "CompletableFuture<Void>", f"client.async(cancel, c -> {{\n      {name}Impl(request, handler{use}, c, true);\n      return null;\n    }})"
        else:
            sync, future, lam = f"    {self.resp_ty(c['response'])} response = {decode};\n    return {extract};\n", f"CompletableFuture<{rt}>", f"client.async(cancel, c -> {name}Impl(request, handler{use}, c, true))"
        return (f"  private {rt} {name}Impl({rq} request, ToolHandler handler{params}, {CANCEL}, boolean allowAsync) {{\n{prepared}    Map<String, Session.Route> routes = new HashMap<>();\n{routes}{sync}  }}\n\n"
                f"  /** `{c['name']}`: the request, the host handler that serves every callback and the cancellation primitive. */\n  public {rt} {name}({rq} request, ToolHandler handler{params}, {CANCEL}) {{\n"
                f"    {'' if rt == 'void' else 'return '}{name}Impl(request, handler{use}, cancel, false);\n  }}\n\n"
                f"  /** The async counterpart of `{c['name']}`. */\n  public {future} {name}Async({rq} request, ToolHandler handler{params}, {CANCEL}) {{\n    return {lam};\n  }}\n\n"
                + self.prefix_overloads(name, rt, future, rq, [("ToolHandler", "handler")], [("ToolHandler", ident(r)) for r in reserved], f"`{c['name']}` with only the first reserved handlers given."))

    def dynamic_method(self, f: dict, m: dict, has_opts: bool) -> str:
        name, rq = ident(m["name"]), m["request"]
        rt, extract = self.result_type(m["response"], m["result"])
        prepared = self.prepared(rq, {}, f, has_opts)
        var = self.payload(rq, prepared)
        call = f"client.runHandlers({lit(m['op'])}, {var}, handlers, cancel, allowAsync)"
        sync = f"{prepared}    {self.resp_ty(m['response'])} response = {self.resp_ty(m['response'])}.decode({call});\n    return {extract};\n"
        return (f"  private {rt} {name}Impl({rq} request, Map<String, ToolHandler> handlers, {CANCEL}, boolean allowAsync) {{\n{sync}  }}\n\n"
                f"  /** `{m['name']}`: the request, the handlers by registered name and the cancellation primitive. */\n  public {rt} {name}({rq} request, Map<String, ToolHandler> handlers, {CANCEL}) {{\n    return {name}Impl(request, handlers, cancel, false);\n  }}\n\n"
                f"  /** `{m['name']}`: the request and the handlers by registered name. */\n  public {rt} {name}({rq} request, Map<String, ToolHandler> handlers) {{\n    return {name}Impl(request, handlers, null, false);\n  }}\n\n"
                f"  /** The async counterpart of `{m['name']}`. */\n  public CompletableFuture<{rt}> {name}Async({rq} request, Map<String, ToolHandler> handlers, {CANCEL}) {{\n    return client.async(cancel, c -> {name}Impl(request, handlers, c, true));\n  }}\n\n"
                f"  /** The async counterpart of `{m['name']}`. */\n  public CompletableFuture<{rt}> {name}Async({rq} request, Map<String, ToolHandler> handlers) {{\n    return client.async(new Cancellation(), c -> {name}Impl(request, handlers, c, true));\n  }}\n\n")

    def graph_methods(self, f: dict, has_opts: bool) -> str:
        g = f["graph"]
        rq, rs = g["run_request"], g["run_response"]
        vrq, vrs = g["validate_request"], g["validate_response"]
        prepared = self.prepared(rq, {}, f, has_opts)
        var = self.payload(rq, prepared)
        vprepared = self.prepared(vrq, {}, f, has_opts, "validated")
        vvar = self.payload(vrq, vprepared, "validated")
        reg = self.member(rq, "registered_handlers")
        _, completion = self.completion_of(g["run_entry"])
        return (f"  /** Validates a graph definition or a graph builder handle (`{g['validate_op']}`). */\n  public {vrs} validateGraph({vrq} request) {{\n{vprepared}"
                f"    return client.call({lit(g['validate_op'])}, {vvar}, {vrs}::decode);\n  }}\n\n"
                f"  /** The async counterpart of `validateGraph`. */\n  public CompletableFuture<{vrs}> validateGraphAsync({vrq} request) {{\n    return client.async(() -> validateGraph(request));\n  }}\n\n"
                f"  private {rs} runGraphImpl({rq} request, Map<String, ToolHandler> handlers, ToolHandler fallback, {CANCEL}, boolean allowAsync) {{\n{prepared}"
                f"    JsonNode payload = client.graphPayload({var}, {lit(reg['key'])}, handlers, fallback);\n"
                f"    return {rs}.decode(Calls.run(client, {lit(completion)}, payload, new Session(client, %%CLIENT%%.routes(client, handlers), %%CLIENT%%.fallback(client, fallback), allowAsync, List.of()), cancel, 0));\n  }}\n\n"
                f"  /** Runs the graph with one step handler per node handler name, an optional fallback handler and the cancellation primitive. */\n"
                f"  public {rs} runGraph({rq} request, Map<String, ToolHandler> handlers, ToolHandler fallback, {CANCEL}) {{\n    return runGraphImpl(request, handlers, fallback, cancel, false);\n  }}\n\n"
                f"  /** The async counterpart of `runGraph`. */\n  public CompletableFuture<{rs}> runGraphAsync({rq} request, Map<String, ToolHandler> handlers, ToolHandler fallback, {CANCEL}) {{\n"
                f"    return client.async(cancel, c -> runGraphImpl(request, handlers, fallback, c, true));\n  }}\n\n"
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
            var = self.payload(m["request"], prepared)
            name = ident(m["name"])
            call = f"client.call({lit(m['op'])}, {var}, {self.decode_ref(m['response'])})"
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
            creator_resp = c["response"]
            handle_expr = "Json.handleOf(response.getHandle())"
            out.append(
                f"  /** {c['doc']} The handlers' names are the request's `{h['names_field']}`. */\n  public {n} {self.camel_open(c['open'])}({c['request']} request, Map<String, ToolHandler> handlers) {{\n    requireOpen();\n"
                f"    JsonNode named = withNames({self.encode_expr(c['request'], 'request')}, {lit(h['names_field'])}, List.copyOf(handlers.keySet()));\n"
                f"    Session session = new Session(this, Map.of(), ToolHandler.table(this, handlers), true, List.of({lit(c['close_notice'])}));\n"
                f"    {creator_resp} response = {creator_resp}.decode(Calls.open(this, {lit(c['entry'])}, named, session));\n"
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
        handle_expr = "Json.handleOf(response.getHandle())"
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
                ty, empty = f"List<{f['list']}>", "new ArrayList<>()"
            elif f.get("map"):
                ty, empty = f"Map<String, {kn}>", "new LinkedHashMap<>()"
            else:
                ty, empty = kn, "null"
            n = ident(f["name"])
            comps.append(f"{ty} {n}")
            cdefs.append((ty, n, f["doc"], empty))
        files = {
            "AgentHandlers.java": (HEAD + "import java.util.*;\n\n" + javadoc(ah["description"]) + f"public final class AgentHandlers {{\n"
                                   + constructors("AgentHandlers", cdefs) + "}\n"),
        }
        for f in ah["fields"]:
            if f.get("list"):
                files[f"{f['list']}.java"] = (HEAD + "import java.util.*;\n\n" + javadoc(f["doc"]) + f"public final class {f['list']} {{\n"
                                              + constructors(f["list"], [(f["descriptor"], "descriptor", "The tool's descriptor.", "null"), ("ToolHandler", "handler", "The handler that runs the tool.", "null")]) + "}\n")
        files["Agents.java"] = self.agents_java()
        files["AgentStream.java"] = self.stream_java()
        return files

    def agents_java(self) -> str:
        ah = self.d["runtime"]["agent_handlers"]
        lists = [f for f in ah["fields"] if f.get("list")]
        mask_rows = "".join(
            f"    addRoute(routes, {lit(f['callback'])}, handlers.{getter(ident(f['name']))}(), handler -> handler.route(client));\n" for f in ah["fields"] if f.get("mask"))
        mask_expr = " | ".join(f"%%CLIENT%%.bit(handlers.{getter(ident(f['name']))}(), {f['mask']})" for f in ah["fields"] if f.get("mask"))
        return (HEAD + IMPORTS + "/** Reports the handlers' facts to `agent.request.compose` and builds the table of handlers Rust's answer names. */\nfinal class Agents {\n"
                "  /** The composed request, the routes by callback name and the handler mask. */\n  record Composed(JsonNode request, Map<String, Session.Route> routes, int mask) {}\n\n"
                "  private Agents() {}\n\n"
                "  private static ObjectNode primitive(String kind, JsonNode descriptor, String name, boolean hasHandler) {\n"
                "    ObjectNode primitive = Json.object();\n    primitive.put(\"kind\", kind);\n    Optional.ofNullable(name).ifPresent(given -> primitive.put(\"name\", given));\n"
                "    primitive.put(\"has_executor\", hasHandler);\n    Optional.ofNullable(descriptor).ifPresent(given -> primitive.set(\"descriptor\", given));\n    return primitive;\n  }\n\n"
                "  private static List<ObjectNode> primitives(AgentHandlers handlers) {\n    List<ObjectNode> primitives = new ArrayList<>();\n"
                + "".join(f"    handlers.{getter(ident(f['name']))}().forEach(item -> primitives.add(primitive({lit(f['fact'])}, Json.enc(item.getDescriptor(), {f['descriptor']}::encode), Optional.ofNullable(item.getDescriptor()).map({f['descriptor']}::getName).orElse(null), item.getHandler() != null)));\n" for f in lists) +
                "    return primitives;\n  }\n\n"
                "  private static JsonNode host(AgentRun run) {\n    ObjectNode host = Json.object();\n    ArrayNode list = host.putArray(\"primitives\");\n    primitives(run.handlers()).forEach(list::add);\n"
                "    host.set(\"persistence_hooks\", Json.listOf(Json::str).apply(List.copyOf(run.handlers().getHostPersistence().keySet())));\n"
                "    host.set(\"model_arguments\", Json.listOf(Json::same).apply(models(run)));\n"
                "    Optional.ofNullable(Json.enc(run.request().getModel(), ModelConfig::encode)).ifPresent(options -> host.set(\"model_provider_options\", options));\n    return host;\n  }\n\n"
                "  private static ObjectNode provider(String field) {\n    ObjectNode argument = Json.object();\n    argument.put(\"field\", field);\n    argument.put(\"host_provider\", true);\n    return argument;\n  }\n\n"
                "  private static List<JsonNode> models(AgentRun run) {\n    List<JsonNode> models = new ArrayList<>();\n"
                "    if (run.handlers().getModel() != null) {\n      models.add(provider(\"model_provider\"));\n    }\n"
                "    if (run.handlers().getDraftModel() != null) {\n      models.add(provider(\"draft_model_provider\"));\n    }\n    return models;\n  }\n\n"
                "  /** One agent run's request and handlers. */\n  record AgentRun(AgentRunRequest request, AgentHandlers handlers) {}\n\n"
                "  static Composed compose(%%CLIENT%% client, AgentRunRequest request, AgentHandlers handlers) {\n"
                "    AgentRun run = new AgentRun(request, handlers);\n    ObjectNode payload = Json.object();\n    payload.set(\"request\", AgentRunRequest.encode(request));\n    payload.set(\"host\", host(run));\n"
                "    JsonNode composed = client.callValue(\"agent.request.compose\", payload);\n"
                "    List<String> order = Json.readList(Json::asString).apply(composed.path(\"primitive_order\"));\n"
                "    Map<String, Session.Route> routes = new HashMap<>();\n    Map<String, ToolHandler> subagents = new HashMap<>();\n"
                "    List<ToolHandler> table = new ArrayList<>();\n    List<Boolean> served = new ArrayList<>();\n"
                + "".join(f"    handlers.{getter(ident(f['name']))}().forEach(item -> {{\n      table.add(item.getHandler());\n      served.add({'false' if f['fact'] == 'host_subagent' else 'true'});\n    }});\n" for f in lists) +
                "    for (int index = 0; index < Math.min(order.size(), table.size()); index++) {\n      assign(client, routes, subagents, order.get(index), table.get(index), served.get(index));\n    }\n"
                "    %%CLIENT%%.putSelected(routes, \"__ish_host_subagent\", subagents, \"subagent_name\", \"subagent\", client);\n"
                "    %%CLIENT%%.putSelected(routes, \"__ish_host_persistence\", handlers.getHostPersistence(), \"hook\", \"host_persistence\", client);\n"
                f"{mask_rows}"
                f"    return new Composed(composed.path(\"request\"), routes, {mask_expr});\n  }}\n\n"
                "  private static <H> void addRoute(Map<String, Session.Route> routes, String callback, H handler, java.util.function.Function<H, Session.Route> route) {\n"
                "    Optional.ofNullable(handler).ifPresent(given -> routes.put(callback, route.apply(given)));\n  }\n\n"
                "  private static void assign(%%CLIENT%% client, Map<String, Session.Route> routes, Map<String, ToolHandler> subagents, String name, ToolHandler handler, boolean tool) {\n"
                "    if (handler == null) {\n      return;\n    }\n    if (tool) {\n      routes.put(name, handler.route(client));\n      return;\n    }\n    subagents.put(name, handler);\n  }\n}\n")

    def stream_java(self) -> str:
        ev = self.member("AgentStreamAdvanceResponse", "event")
        evt = self.jty(ev["type"])
        return (HEAD + IMPORTS + "import java.util.Iterator;\nimport java.util.concurrent.Flow;\nimport java.util.concurrent.atomic.AtomicBoolean;\nimport java.util.concurrent.atomic.AtomicLong;\nimport java.util.stream.Stream;\n\n" +
                javadoc("One Rust pull stream of an agent run: synchronous iteration (iterator), asynchronous iteration (nextAsync), result and close.") +
                f"public final class AgentStream implements Iterable<{evt}>, AutoCloseable {{\n"
                "  private final %%CLIENT%% client;\n  private final HandleCell stream;\n  private final Session session;\n\n"
                "  AgentStream(%%CLIENT%% client, HandleCell stream, Session session) {\n    this.client = client;\n    this.stream = stream;\n    this.session = session;\n  }\n\n"
                f"  /** Takes the next event; empty at the end (`agent.stream.advance`). */\n  public Optional<{evt}> next() {{\n"
                "    try {\n"
                "      AgentStreamAdvanceResponse response = client.agentStreamAdvance("+self.make('AgentStreamAdvanceRequest', {'stream': 'stream.id()'})+");\n"
                "      return Optional.ofNullable(response.getEvent());\n"
                "    } catch (IshException error) {\n      session.withCause(error);\n      throw error;\n    }\n  }\n\n"
                f"  /** The async counterpart of `next`: the asynchronous iteration. */\n  public CompletableFuture<Optional<{evt}>> nextAsync() {{\n    return client.async(this::next);\n  }}\n\n"
                "  /** Adds `n` to the outstanding demand (`agent.stream.demand`). */\n  public AgentStreamDemandResponse request(long n) {\n"
                "    return client.agentStreamDemand("+self.make('AgentStreamDemandRequest', {'stream': 'stream.id()', 'n': 'n'})+");\n  }\n\n"
                "  /** The async counterpart of `request`. */\n  public CompletableFuture<AgentStreamDemandResponse> requestAsync(long n) {\n    return client.async(() -> request(n));\n  }\n\n"
                "  /** Waits for the run and returns its response; empty after an early stop (`agent.stream.result`). */\n  public Optional<AgentRunResponse> result() {\n"
                "    try {\n"
                "      JsonNode response = client.callValue(\"agent.stream.result\", AgentStreamResultRequest.encode("+self.make('AgentStreamResultRequest', {'stream': 'stream.id()'})+"));\n"
                "      return Json.field(response, \"result\").map(AgentRunResponse::decode);\n"
                "    } catch (IshException error) {\n      session.withCause(error);\n      throw error;\n    }\n  }\n\n"
                "  /** The async counterpart of `result`. */\n  public CompletableFuture<Optional<AgentRunResponse>> resultAsync() {\n    return client.async(this::result);\n  }\n\n"
                "  /** Stops the stream early and releases it (`agent.stream.close`, `handle.close`). Idempotent. */\n  @Override\n  public void close() {\n"
                "    if (!stream.isClosed()) {\n      try {\n        client.agentStreamClose("+self.make('AgentStreamCloseRequest', {'stream': 'stream.id()'})+");\n      } catch (RuntimeException error) {\n        releaseAfter(error);\n        throw error;\n      }\n    }\n    stream.close();\n  }\n\n"
                "  /** Rust's close failed: the local handle is released all the same and Rust's error is the one raised. */\n  private void releaseAfter(RuntimeException error) {\n    try {\n      stream.close();\n    } catch (RuntimeException second) {\n      error.addSuppressed(second);\n    }\n  }\n\n"
                "  /** The async counterpart of `close`. */\n  public CompletableFuture<Void> closeAsync() {\n    return client.async(() -> {\n      close();\n      return null;\n    });\n  }\n\n"
                f"  /** Synchronous iteration: calls `next` until the end. */\n  @Override\n  public Iterator<{evt}> iterator() {{\n    return Stream.generate(this::next).takeWhile(Optional::isPresent).map(Optional::get).iterator();\n  }}\n\n"
                + AITER.replace("EVT", evt))

    def client_java(self) -> str:
        cl = self.d["runtime"]["client"]
        methods = []
        for m in self.d["client_methods"]:
            name, rq, rs = ident(m["name"]), self.req_ty(m["request"]), self.resp_ty(m["response"])
            cancellable = bool(m.get("cancellable"))
            extra, use = (", Cancellation cancel", ", cancel") if cancellable else ("", "")
            methods.append(javadoc(m["doc"], "  ") +
                           f"  public {rs} {name}({rq} request{extra}) {{\n    return call({lit(m['op'])}, {self.encode_expr(m['request'], 'request')}, {self.decode_ref(m['response'])}{use});\n  }}\n\n"
                           f"  /** The async counterpart of `{m['name']}`. */\n  public CompletableFuture<{rs}> {name}Async({rq} request{extra}) {{\n    return async(() -> {name}(request{use}));\n  }}\n\n"
                           + (f"  /** `{m['name']}` without a cancellation. */\n  public {rs} {name}({rq} request) {{\n    return {name}(request, null);\n  }}\n\n"
                              f"  /** The async counterpart of `{m['name']}`, without a cancellation. */\n  public CompletableFuture<{rs}> {name}Async({rq} request) {{\n    return {name}Async(request, new Cancellation());\n  }}\n\n" if cancellable else ""))
        entry = '"ish_ffi_agent_run_completion_v2"'
        return (HEAD + IMPORTS + "import java.util.concurrent.CompletionException;\nimport java.util.concurrent.ExecutorService;\nimport java.util.concurrent.Executors;\nimport java.util.function.Function;\nimport java.util.function.Supplier;\n\n" +
                javadoc("The explicit client every class and call belongs to. `close` ends it: every later call fails with Rust's `client_closed` error.") +
                "public final class %%CLIENT%% implements AutoCloseable {\n"
                "  private static final ExecutorService WORKERS = Executors.newCachedThreadPool(Thread.ofPlatform().daemon().factory());\n\n"
                "  private final Native lib;\n  private final long clientId;\n\n"
                "  private %%CLIENT%%(Native lib) {\n    this.lib = lib;\n    this.clientId = lib.clientOpen();\n  }\n\n"
                "  /** Opens a client: loads the native library (the process's one library) and checks its ABI version. */\n  public static %%CLIENT%% open(ClientOptions options) {\n"
                "    return new %%CLIENT%%(Kernel.load(options == null ? null : options.getNativeLibrary()));\n  }\n\n"
                "  /** The async counterpart of `open`. */\n  public static CompletableFuture<%%CLIENT%%> openAsync(ClientOptions options) {\n    return async(() -> open(options));\n  }\n\n"
                "  /** Closes the client; every later call fails with Rust's `client_closed` error. Idempotent. */\n  @Override\n  public void close() {\n    Json.readEnvelope(lib.clientClose(clientId));\n  }\n\n"
                "  /** The async counterpart of `close`. */\n  public CompletableFuture<Void> closeAsync() {\n    return async(() -> {\n      close();\n      return null;\n    });\n  }\n\n"
                "  /** Whether `close` was called. */\n  public boolean isClosed() {\n    return lib.clientIsClosed(clientId);\n  }\n\n"
                "  /** The ABI version of the native core. */\n  public AbiVersion abiVersion() {\n    requireOpen();\n    long encoded = lib.abiVersion();\n    return new AbiVersion(encoded >> 16, encoded & 0xffff);\n  }\n\n"
                "  /** The async counterpart of `abiVersion`. */\n  public CompletableFuture<AbiVersion> abiVersionAsync() {\n    return async(this::abiVersion);\n  }\n\n"
                "  Native library() {\n    return lib;\n  }\n\n"
                "  static <R> CompletableFuture<R> async(Supplier<R> work) {\n    return CompletableFuture.supplyAsync(work, WORKERS);\n  }\n\n"
                "  /** An asynchronous call under a cancellation (one made here when the caller gave none): cancelling the returned future cancels it, exactly as `Cancellation.cancel()` does. */\n"
                "  static <R> CompletableFuture<R> async(Cancellation cancel, Function<Cancellation, R> work) {\n"
                "    Cancellation token = cancel == null ? new Cancellation() : cancel;\n"
                "    BridgedFuture<R> bridged = new BridgedFuture<>(token);\n"
                "    CompletableFuture.supplyAsync(() -> work.apply(token), WORKERS).whenComplete(bridged::finish);\n    return bridged;\n  }\n\n"
                "  /** The future of an asynchronous call: cancelling it cancels the call's Cancellation. */\n"
                "  private static final class BridgedFuture<R> extends CompletableFuture<R> {\n    private final Cancellation cancellation;\n\n    BridgedFuture(Cancellation cancellation) {\n      this.cancellation = cancellation;\n    }\n\n"
                "    void finish(R value, Throwable error) {\n      Optional.ofNullable(error).ifPresentOrElse(this::completeExceptionally, () -> complete(value));\n    }\n\n"
                "    @Override\n    public boolean cancel(boolean mayInterruptIfRunning) {\n      cancellation.cancel();\n      return super.cancel(mayInterruptIfRunning);\n    }\n  }\n\n"
                "  void requireOpen() {\n    Json.readEnvelope(lib.clientRequireOpen(clientId));\n  }\n\n"
                "  /** Rust's own error for a state the host found (client closed, handler not registered, ...), built by `host.state.require`. */\n"
                "  IshException require(String subject, String state, String name) {\n    ObjectNode payload = Json.object();\n    payload.put(\"subject\", subject);\n    payload.put(\"state\", state);\n"
                "    Optional.ofNullable(name).ifPresent(given -> payload.put(\"name\", given));\n    try {\n      Json.readEnvelope(lib.call(\"host.state.require\", Json.text(payload)));\n    } catch (IshException error) {\n      return error;\n    }\n"
                "    Map<String, JsonNode> found = Map.of(\"subject\", Json.str(subject), \"state\", Json.str(state));\n    return IshException.hostError(\"state_unexpected\", found, null);\n  }\n\n"
                "  /** Releases a handle (`handle.close`). */\n  void closeHandle(String id) {\n    ObjectNode payload = Json.object();\n    payload.put(\"handle\", id);\n    Json.readEnvelope(lib.call(\"handle.close\", Json.text(payload)));\n  }\n\n"
                "  <R> R call(String operation, JsonNode request, Function<JsonNode, R> decoder) {\n    return decoder.apply(callValue(operation, request));\n  }\n\n"
                "  <R> R call(String operation, JsonNode request, Function<JsonNode, R> decoder, Cancellation cancel) {\n    return decoder.apply(callValue(operation, request, cancel));\n  }\n\n"
                "  /** A cancellable operation: through `ish_ffi_call` as a completion entry, so that the cancellation's native token reaches Rust. */\n"
                "  JsonNode callValue(String operation, JsonNode request, Cancellation cancel) {\n    requireOpen();\n    ObjectNode payload = Json.object();\n    payload.put(\"operation\", operation);\n    payload.set(\"payload\", Json.body(request));\n"
                "    return Calls.run(this, \"ish_ffi_call\", payload, new Session(this, Map.of(), null, false, List.of()), cancel, 0);\n  }\n\n"
                "  JsonNode callValue(String operation, JsonNode request) {\n    requireOpen();\n    return Json.readEnvelope(lib.call(operation, Json.text(request)));\n  }\n\n"
                "  /** Runs an operation through the completion call with the named handlers. */\n  JsonNode runHandlers(String operation, JsonNode request, Map<String, ToolHandler> handlers, Cancellation cancel, boolean allowAsync) {\n"
                "    requireOpen();\n    ObjectNode payload = Json.object();\n    payload.put(\"operation\", operation);\n    payload.set(\"payload\", withNames(request, \"registered_handlers\", List.copyOf(handlers.keySet())));\n"
                "    return Calls.run(this, \"ish_ffi_call_with_completion_handlers\", payload, new Session(this, routes(this, handlers), null, allowAsync, List.of()), cancel, 0);\n  }\n\n"
                "  /** Rust's layering of requests (`agent.request.layer`): later layers override members present in them; a null layer is empty. */\n  JsonNode layer(JsonNode... layers) {\n    ObjectNode payload = Json.object();\n    ArrayNode list = payload.putArray(\"layers\");\n    for (JsonNode layer : layers) {\n      list.add(layer == null ? NullNode.getInstance() : layer);\n    }\n    return callValue(\"agent.request.layer\", payload).path(\"request\");\n  }\n\n"
                "  JsonNode withNames(JsonNode request, String field, List<String> names) {\n    ObjectNode named = ((ObjectNode) request).deepCopy();\n    named.set(field, Json.listOf(Json::str).apply(names));\n    return named;\n  }\n\n"
                "  static List<String> names(String primary, String... reserved) {\n    List<String> names = new ArrayList<>();\n    if (primary != null) {\n      names.add(primary);\n    }\n    Arrays.stream(reserved).filter(Objects::nonNull).forEach(names::add);\n    return names;\n  }\n\n"
                "  static Map<String, Session.Route> routes(%%CLIENT%% client, Map<String, ToolHandler> handlers) {\n    Map<String, Session.Route> routes = new HashMap<>();\n    handlers.forEach((name, handler) -> routes.put(name, handler.route(client)));\n    return routes;\n  }\n\n"
                "  static Session.Route fallback(%%CLIENT%% client, ToolHandler fallback) {\n    return fallback == null ? null : fallback.route(client);\n  }\n\n"
                "  JsonNode graphPayload(JsonNode request, String field, Map<String, ToolHandler> handlers, ToolHandler fallback) {\n"
                "    return fallback == null ? withNames(request, field, List.copyOf(handlers.keySet())) : request;\n  }\n\n"
                "  static void put(Map<String, ToolHandler> handlers, String name, ToolHandler handler) {\n    Optional.ofNullable(handler).ifPresent(given -> handlers.put(name, given));\n  }\n\n"
                "  static void put(Map<String, Session.Route> routes, String name, ToolHandler handler, %%CLIENT%% client) {\n    Optional.ofNullable(handler).ifPresent(given -> routes.put(name, given.route(client)));\n  }\n\n"
                "  static int bit(Object handler, int mask) {\n    return handler == null ? 0 : mask;\n  }\n\n"
                "  static void putSelected(Map<String, Session.Route> routes, String callback, Map<String, ToolHandler> handlers, String field, String subject, %%CLIENT%% client) {\n"
                "    routes.put(callback, ToolHandler.selected(client, handlers, field, subject));\n  }\n\n"
                "  static void closeStorage(%%CLIENT%% client, StorageCloseHandler close) {\n    try {\n      close.route(client).serve(\"\", NullNode.getInstance(), new Cancellation(), 0).join();\n    } catch (Exception ignored) {\n      // a storage close hook never raises\n    }\n  }\n\n"
                + self.agent_client_methods(entry) + self.entry_open_methods() + self.connector_java() + "".join(methods).rstrip() + "\n}\n")

    def agent_client_methods(self, entry: str) -> str:
        return (
            "  private AgentRunResponse agentRunImpl(AgentRunRequest request, AgentHandlers handlers, Cancellation cancel, boolean allowAsync) {\n"
            "    requireOpen();\n    Agents.Composed composed = Agents.compose(this, request, handlers);\n"
            "    Session session = new Session(this, composed.routes(), null, allowAsync, List.of());\n"
            f"    return AgentRunResponse.decode(Calls.run(this, {entry}, composed.request(), session, cancel, composed.mask()));\n  }}\n\n"
            "  /** Runs the agent (`agent.run`): the request, the handlers and the cancellation primitive. */\n  public AgentRunResponse agentRun(AgentRunRequest request, AgentHandlers handlers, Cancellation cancel) {\n    return agentRunImpl(request, handlers, cancel, false);\n  }\n\n"
            "  /** Runs the agent (`agent.run`): the request and the handlers. */\n  public AgentRunResponse agentRun(AgentRunRequest request, AgentHandlers handlers) {\n    return agentRunImpl(request, handlers, null, false);\n  }\n\n"
            "  /** The async counterpart of `agentRun`. */\n  public CompletableFuture<AgentRunResponse> agentRunAsync(AgentRunRequest request, AgentHandlers handlers, Cancellation cancel) {\n    return async(cancel, c -> agentRunImpl(request, handlers, c, true));\n  }\n\n"
            "  /** The async counterpart of `agentRun`. */\n  public CompletableFuture<AgentRunResponse> agentRunAsync(AgentRunRequest request, AgentHandlers handlers) {\n    return async(new Cancellation(), c -> agentRunImpl(request, handlers, c, true));\n  }\n\n"
            "  private AgentStream agentStreamImpl(AgentRunRequest request, AgentHandlers handlers, Cancellation cancel, boolean allowAsync) {\n"
            "    requireOpen();\n    AgentStreamOpenResponse opened = agentStreamOpen(new AgentStreamOpenRequest());\n    String id = opened.getStream();\n"
            "    Agents.Composed composed = Agents.compose(this, request, handlers);\n    ObjectNode stream = ((ObjectNode) composed.request()).deepCopy();\n    stream.put(\"stream_handle\", id);\n    JsonNode payload = stream;\n"
            "    Session session = new Session(this, composed.routes(), null, allowAsync, List.of());\n"
            f"    Calls.start(this, {entry}, payload, session, cancel, composed.mask());\n"
            "    return new AgentStream(this, new HandleCell(this, id, true, null, \"stream\"), session);\n  }\n\n"
            "  /** Starts an agent stream (`agent.stream.open` and the run entry point); the run starts with the first pull. */\n  public AgentStream agentStream(AgentRunRequest request, AgentHandlers handlers, Cancellation cancel) {\n    return agentStreamImpl(request, handlers, cancel, false);\n  }\n\n"
            "  /** Starts an agent stream (`agent.stream.open` and the run entry point); the run starts with the first pull. */\n  public AgentStream agentStream(AgentRunRequest request, AgentHandlers handlers) {\n    return agentStreamImpl(request, handlers, null, false);\n  }\n\n"
            "  /** The async counterpart of `agentStream`. */\n  public CompletableFuture<AgentStream> agentStreamAsync(AgentRunRequest request, AgentHandlers handlers, Cancellation cancel) {\n    return async(cancel, c -> agentStreamImpl(request, handlers, c, true));\n  }\n\n"
            "  /** The async counterpart of `agentStream`. */\n  public CompletableFuture<AgentStream> agentStreamAsync(AgentRunRequest request, AgentHandlers handlers) {\n    return async(new Cancellation(), c -> agentStreamImpl(request, handlers, c, true));\n  }\n\n")

    def class_files(self) -> dict[str, str]:
        files = {}
        files["ClientOptions.java"] = self.opt_record("ClientOptions", [{"name": i["name"], "type": i["type"], "doc": i["doc"]} for i in self.d["runtime"]["client"]["options"]], "Options of `%%CLIENT%%.open`.")
        files["%%CLIENT%%.java"] = self.client_java()
        files.update(self.agent_files())
        files.update(self.facade_files())
        for c in self.d["entry_classes"]:
            files[f"{c['name']}.java"] = self.entry_class_java(c)
        return files
