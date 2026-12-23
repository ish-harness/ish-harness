"""TypeScript emission of the classes (src/classes.ts): handle classes (created eagerly), static classes, value classes
(Agent, Tool, Subagent, Model, ...) and the agent stream, all from the `classes` of the SDK description.

A constructible handle class runs its creator in the constructor (it throws Rust's error at construction) and keeps the handle id and
the creator's response; no method creates anything. Required members are positional parameters, optional ones are the trailing
options object (rules 4, 16, 23); a single-member response is returned bare (rule 5)."""

from __future__ import annotations

import json

from typescript_agent import AgentMixin
from typescript_util import BANNER, camel, doc, lit, param, pascal, prop


class ClassesMixin(AgentMixin):
    # ---- shared pieces ----
    def has_key(self, struct: str | None, key: str) -> bool:
        return bool(struct) and any(f["key"] == key for f in self.T[struct]["fields"])

    def member(self, struct: str, key: str) -> dict:
        return next(f for f in self.T[struct]["fields"] if f["key"] == key)

    def has_member(self, struct: str | None, key: str) -> bool:
        return self.has_key(struct, key)

    def field_of(self, struct: str | None, key: str) -> dict | None:
        return next((f for f in self.T[struct]["fields"] if f["key"] == key), None) if struct else None

    # ---- request building ----
    def src(self, c: dict, m: dict) -> str:
        """Where a class keeps the value of one of its members: handle classes in `m`, value classes as public fields."""
        return f"this.m.{prop(m['name'])}" if c["kind"] == "handle" else f"this.{prop(m['name'])}"

    def ident(self, name: str) -> str:
        n = param(name)
        return n + "_" if n in self.LOCALS else n

    def set_request(self, key: str, value: str) -> str:
        return f"request[{lit(key)}] = {value};"

    def convert(self, m: dict, src: str, is_async: bool) -> str:
        """The wire value of a member's public value `src`: the handle id of an object member (created first when it has none)."""
        h = m.get("handle")
        if not h:
            return src
        if h.get("list"):
            if is_async:
                return f"await Promise.all({src}.map((item) => item[HANDLE_ASYNC]()))"
            return f"{src}.map((item) => item[HANDLE]())"
        return f"await {src}[HANDLE_ASYNC]()" if is_async else f"{src}[HANDLE]()"

    def assign_member(self, m: dict, src: str, is_async: bool, required: bool, indent: str = "    ") -> str:
        """One member's assignment into `request`: required ones always, optional ones when given."""
        value = self.convert(m, src, is_async)
        if m.get("null_sent"):
            value = f"{value} ?? null"  # a required any-JSON member: undefined, like null, is sent as JSON null (runtime.json json_codec)
        parent = m.get("wire_parent")
        line = (f"((request[{lit(parent)}] ??= {{}}) as JsonObject)[{lit(m['key'])}] = {value}; // disjoint: nested-parents" if parent
                else self.set_request(m["key"], value))
        return f"{indent}{line}\n" if required else f"{indent}if ({src} !== undefined) {line}\n"

    def assign_group(self, members: list[dict], root: str, is_async: bool) -> str:
        """The optional members of `root` that need no conversion, set in one call (`setGiven`: the members that are given, by name and
        wire key); the others one by one."""
        plain = [o for o in members if not o.get("handle")]
        out = self.set_given("request", root, [(o["name"], o["key"], o.get("wire_parent"), o) for o in plain], "    ")
        return out + "".join(self.assign_member(o, f"{root}?.{prop(o['name'])}" if root == "options" else f"{root}.{prop(o['name'])}", is_async, False)
                             for o in members if o.get("handle"))

    @staticmethod
    def set_given(target: str, root: str, rows: list[tuple], indent: str) -> str:
        """The members of `root` that are set, set in `target` under their wire key (rows of name, key, wire parent, member): `setGiven`
        for the members that are given, `setGivenText` for the plain text ones, where the empty string is not set either (`empty_unset`)."""
        out = ""
        for function, chosen in (("setGiven", [r for r in rows if not r[3].get("empty_unset")]), ("setGivenText", [r for r in rows if r[3].get("empty_unset")])):
            text = ", ".join(f"[{lit(name)}, {lit(key)}" + (f", {lit(parent)}" if parent else "") + "]" for name, key, parent, _ in chosen)
            out += f"{indent}{function}({target}, {root}, [{text}]);\n" if chosen else ""
        return out

    def host_param_ty(self, p: dict) -> str:
        kind = p["kind"]
        if kind == "cancellation":
            return "Cancellation"
        if kind == "tools":
            return "Tool[]"
        if kind == "subagents":
            return "Subagent[]"
        return self.fn_ty(p["signature"], str(p.get("name", "")).startswith("async_"))

    def param_ty(self, p: dict) -> str:
        if p["kind"] == "member":
            return self.member_ty(p)
        return self.host_param_ty(p)

    # ---- the value of a method result ----
    def owners_of(self, method: dict, has_opts: bool) -> str:
        """What the asynchronous form of a method keeps reachable until its call settles: the receiver, every parameter and the options."""
        return ", ".join(([] if method.get("static") else ["this"]) + [self.ident(p["name"]) for p in method["params"] if p["kind"] == "member"] + (["options"] if has_opts else []))

    def result_of(self, method: dict) -> tuple[str, str, bool]:
        """(TypeScript return type, expression turning `response` into it, whether it is an acknowledgement)."""
        r = method["result"]
        resp = method["response"]
        rs = self.resp_ty(resp)
        if r["kind"] == "ack":
            return "void", "", True
        if r["kind"] == "whole":
            return self.tty(r["type"]), f"response as {rs}", False
        if r["kind"] == "object":
            cls = self.d["classes"][r["class"]]
            field = lit(r.get("handle_field") or "handle")
            opts = method.get("options") or {}
            if cls["kind"] == "stream":
                return r["class"], f"{self.stream_adopt(r['class'])}(handleOf(filled(response, {field})))", False
            kept = ", response" if cls.get("properties") else ""
            return r["class"], f"adopted<{r['class']}>({r['class']}, filled(response, {field}) as string{kept})", False
        f = self.field_of(resp, r["field"])
        optional = r.get("nullable") or (f is not None and not f.get("required")) or (f is not None and f.get("nullable"))
        ty = self.member_ty(f) if f is not None else self.tty(r["type"])
        access = f"(response as {rs}).{prop(r['field'])}" if prop(r["field"]) == r["field"] else f"(response as {rs})[{lit(r['field'])}]"
        if optional:
            return f"{ty} | undefined", f"{access} ?? undefined", False
        return ty, f"{access} as {ty}", False

    # ---- option interfaces ----
    def init_name(self, cls: str) -> str:
        """The interface of a class's constructor options (never the name of a schema type)."""
        name = f"{cls}Options"
        return name + "Init" if name in self.T else name

    def options_name(self, cls: str, method: str) -> str:
        name = f"{pascal(cls)}{pascal(method)}Options"
        return name + "Init" if name in self.T else name

    def options_ts(self, name: str, host: list[dict], members: list[dict]) -> str:
        lines = []
        for p in host:
            lines.append(doc(p.get("doc", ""), "  ") + f"  {prop(p['name'])}?: {self.host_param_ty(p)};\n")
        for m in members:
            lines.append(doc(m.get("doc", ""), "  ") + f"  {prop(m['name'])}?: {self.member_ty(m)};\n")
        return f"export interface {name} {{\n" + "".join(lines) + "}\n\n"

    # ---- function wrapping ----
    LOCALS = {"request", "response", "options", "handlers", "routes", "fallback", "session", "storage", "wire", "own", "over", "fn", "prepared", "composed"}

    def wrap_function(self, p: dict, expr: str, is_async: bool) -> str:
        """The internal handler of a public plain function: the handler kind of its signature, blocking or asynchronous."""
        kind = self.d["runtime"]["functions"]["kinds"][p["signature"]]["handler_kind"]
        deferred = is_async or p.get("async_function")
        return f"{pascal(kind)}Handler.{'asynchronous' if deferred else 'blocking'}({self.adapter(p['signature'], expr, bool(deferred))})"

    def adapter(self, signature: str, fn: str, deferred: bool = False) -> str:
        """The arrow function that gives the internal handler's parameters to the public function (the callback name is dropped)."""
        fn = f"({fn}){'!' if fn.startswith('options?.') else ''}"
        a = "async " if deferred else ""
        sig = self.d["runtime"]["functions"]["kinds"][signature]
        if sig.get("typed"):
            asked, answered = (json.dumps(self.shape_ref(t)) if t else "undefined" for t in (sig["params"][0]["type"], sig["returns"]))
            return f"typedFunction({fn}, {asked}, {answered})"
        return {
            "tool": f"{a}(_name: string, args: unknown, cancellation: Cancellation) => {fn}(args as JsonObject, cancellation)",
            "tool_stage": f"{a}(_name: string, args: unknown, cancellation: Cancellation) => {fn}(args as JsonObject, cancellation)",
            "event": f"{a}(event: {{ [key: string]: unknown }}) => {fn}(event as unknown as StreamEvent)",
            "lifecycle": f"{a}(request: LifecycleRequest) => {fn}(request)",
            "model": f"{a}(request: HostModelRequest, chunks: ModelChunks) => {fn}(request, chunks)",
            "policy": f"{a}(request: unknown) => {fn}(request)",
            "storage": f"{a}(request: StorageRequest) => {fn}(request)",
            "storage_close": f"{a}() => {fn}()",
        }[signature]

    # ---- class members ----
    def class_members(self, c: dict) -> tuple[list[dict], list[dict]]:
        """(positional members, the other members) of a class, in the description's order."""
        ms = [m for m in c.get("members", []) if not m.get("host")]
        return [m for m in ms if m.get("positional")], [m for m in ms if not m.get("positional")]

    def ctor_params(self, c: dict, with_host: list[dict]) -> tuple[str, str]:
        """(parameter list, the options interface text) of a class constructor: positional members, positional host members
        (functions, tools), then the trailing options object."""
        pos, rest = self.class_members(c)
        host_pos = [m for m in c.get("members", []) if m.get("host") and m.get("positional")]
        host_opt = [m for m in c.get("members", []) if m.get("host") and not m.get("positional")]
        ordered = sorted(pos + host_pos, key=lambda m: c["members"].index(m))
        params = ", ".join(f"{self.ident(m['name'])}: {self.member_ty(m)}" for m in ordered)
        opts = rest + host_opt
        return params, ""

    # ---- classes ----
    def classes_ts(self) -> str:
        names = [n for n, c in self.d["classes"].items() if not c["internal"]]
        body = "".join(self.class_ts(self.d["classes"][n]) for n in self._ordered(names))
        head = (BANNER + "import {\n  CELL, Cancellation, DESCRIPTOR, HANDLE, HANDLERS, HANDLER, HANDLE_ASYNC, INSPECT, shown, HandleCell, ModelChunks, Pulls, Session, StreamPump, adopted, keepAlive, callEntry, callEntryAsync, callOp, callOpAsync,\n"
                "  callWithHandlers, callWithHandlersAsync, serveGiven, typedFunction, construct, core, decodeShape, fireAndForget, filled, handleOf, itemsOf, layer, layerAlone, rejectUnknown, setGiven, setGivenText, setHandles, setHandlesAsync, makeCall, namesOf, offload, openAgentHost, openEnvelope, retain,\n"
                "  registeredHandler, routed, routeOf, selectedRoute, spawn, tableRoute, tokenIdOf, withHandle, withHandleAsync, withMember,\n"
                '  type Call, type Handlers, type JsonObject, type Routable,\n} from "./runtime.js";\n'
                'import { ToolHandler, StreamHandler, LifecycleHandler, ModelHandler, PolicyDecisionHandler, StorageHandler, StorageCloseHandler } from "./handlers.js";\n'
                + self.type_imports(body) + "\n")
        return head + body

    def _ordered(self, names: list[str]) -> list[str]:
        base = [n for n in names if not self.d["classes"][n].get("extends")]
        return base + [n for n in names if self.d["classes"][n].get("extends")]

    def class_ts(self, c: dict) -> str:
        kind = c["kind"]
        if kind == "static":
            return self.static_class_ts(c)
        if kind == "value":
            return self.inspected_class_ts(c, self.checked_class_ts(c, self.value_class_ts(c)))
        if kind == "stream":
            return self.stream_class_ts(c)
        return self.inspected_class_ts(c, self.checked_class_ts(c, self.handle_class_ts(c)))

    def inspected_class_ts(self, c: dict, text: str) -> str:
        """A class with secret members gives `util.inspect` their names and never their values (runtime.json debug_text)."""
        secret = [m["name"] for m in c.get("members", []) if m.get("secret")]
        if not secret:
            return text
        head, tail = text.rsplit("\n}\n", 1)
        return (f"{head}\n\n  /** What `util.inspect` shows: a secret member by its names only. */\n"
                # the creator's answer is not shown: it can echo a secret member (a webhook URL) and need not redact itself
                f"  [INSPECT](): object {{\n    return shown(this, {json.dumps(secret)}, [\"created\"]);\n  }}\n}}\n{tail}")

    def checked_class_ts(self, c: dict, text: str) -> str:
        """An object made over handles keeps each handle member in its own field for its whole life: the description decides it, and a class
        whose emitted text lacks the field of a handle member fails the generation."""
        for member in c.get("members", []):
            if member.get("handle") and f"{prop(member['name'])}" not in text.split("constructor(", 1)[-1].split("\n  }\n", 1)[0]:
                raise SystemExit(f"typescript emitter: {c['name']} does not hold its handle member {member['name']} in a field")
        return text

    # ---- methods ----
    def normalized(self, m: dict) -> dict:
        """The method with an object parameter where the description gives the handle of one (`graph`: the Graph, not its handle)."""
        g = m.get("graph")
        if not g or not any(p.get("key") == "graph_handle" for p in m["params"]):
            return m
        params = [({**p, "name": g["member"], "type": {"k": "class", "name": g["class"]}, "handle": {"kind": "workflow_graph", "class": g["class"], "list": False}}
                    if p.get("key") == "graph_handle" else p) for p in m["params"]]
        return {**m, "params": params}

    def method_ts(self, c: dict, m: dict) -> tuple[str, str]:
        """(the options interface text, the method text with its asynchronous form) of one public method."""
        m = self.normalized(m)
        n = c["name"]
        opts = m.get("options") or {"host": [], "members": []}
        optname = self.options_name(n, m["name"])
        has_opts = bool(opts["host"] or opts["members"])
        iface = self.options_ts(optname, opts["host"], opts["members"]) if has_opts else ""
        plist = ", ".join(f"{self.ident(p['name'])}: {self.param_ty(p)}" for p in m["params"]) + (f"{', ' if m['params'] else ''}options?: {optname}" if has_opts else "")
        rt, extract, ack = self.result_of(m)
        name = camel(m["name"])
        static = "static " if m.get("static") else ""
        text = ""
        for is_async in (False, True):
            body = self.method_body(c, m, is_async)
            if is_async:
                # call-duration glue: the receiver and the objects given stay reachable until the call settles (a handle id sent to Rust is not a reference)
                owners = self.owners_of(m, has_opts)
                guarded = "".join(("  " + line if line.strip() else line) for line in body.splitlines(True))
                text += (f"  /** The asynchronous counterpart of `{name}`. */\n  {static}async {name}Async({plist}): Promise<{rt}> {{\n    try {{\n{guarded}    }} finally {{\n      keepAlive({owners});\n    }}\n  }}\n\n")
            else:
                text += doc(m.get("doc", ""), "  ") + f"  {static}{name}({plist}): {rt} {{\n{body}  }}\n\n"
        return iface, text

    def result_tail(self, m: dict) -> str:
        rt, extract, ack = self.result_of(m)
        return "" if ack else f"    return {extract};\n"

    def self_handle(self, c: dict, is_async: bool) -> str:
        cr = c.get("creator") or {}
        if cr.get("kind") == "borrowed":
            member = this = f"this.{prop(cr['member'])}" if c["kind"] != "handle" else f"this.m.{prop(cr['member'])}"
            return f"await {member}[HANDLE_ASYNC]()" if is_async else f"{member}[HANDLE]()"
        return "await this[CELL].idAsync()" if is_async else "this[CELL].id()"

    def request_lines(self, c: dict, m: dict, is_async: bool) -> str:
        """The statements that build `request`: the parameters and options, then the handle, the fixed members and the carried members laid
        over it by Rust (`agent.request.layer`: a member of the later layer wins), as in every SDK."""
        call = m["call"]
        out = ["    let request: JsonObject = {};\n"]
        if call["kind"] == "self_request":
            out.append(self.assign_group([cm for cm in c.get("members", []) if not cm.get("host") and cm.get("key") and cm["name"] != call.get("prompt_key")],
                                         "this.m" if c["kind"] == "handle" else "this", is_async))
        for p in m["params"]:
            if p["kind"] == "member":
                out.append(self.assign_member(p, self.ident(p["name"]), is_async, True))
        opts = m.get("options") or {}
        allowed = [o["name"] for o in opts.get("host", [])] + [o["name"] for o in opts.get("members", [])]
        if allowed:
            out.append(f"    rejectUnknown(options, [{', '.join(lit(n) for n in allowed)}]);\n")
        out.append(self.assign_group(opts.get("members", []), "options", is_async))
        pinned = []
        if call.get("handle_field") and not m.get("static"):
            pinned.append(f"    request[{lit(call['handle_field'])}] = {self.self_handle(c, is_async)};\n")
        for key, value in (call.get("fixed") or {}).items():
            pinned.append(f"    request[{lit(key)}] = {lit(value)};\n")
        pinned.append(self.carried_lines(c, m, is_async))
        text = "".join(pinned)
        if text.strip():
            text = text.replace("request[", "pinned[").replace("setGiven(request,", "setGiven(pinned,").replace("setGivenText(request,", "setGivenText(pinned,")
            out.append("    const pinned: JsonObject = {};\n" + text + "    request = layer(request, null, pinned);\n")
        return "".join(out)

    def carried_lines(self, c: dict, m: dict, is_async: bool) -> str:
        """The members the class holds and the method does not take (the description's per-method `carried`): sent as the class has them."""
        held = {cm["name"]: cm for cm in c.get("members", [])}
        carried = [(held[x["member"]], x["key"]) for x in m.get("carried", [])]
        root = "this.m" if c["kind"] == "handle" else "this"
        out = []
        plain = [(cm, key) for cm, key in carried if not cm.get("handle")]
        out.append(self.set_given("request", root, [(cm["name"], key, None, cm) for cm, key in plain], "    "))
        for cm, key in carried:
            if cm.get("handle"):
                src = self.src(c, cm)
                out.append(f"    if ({src} !== undefined) {self.set_request(key, self.convert(cm, src, is_async))}\n")
        return "".join(out)

    def cancellation_arg(self, m: dict) -> str:
        return "options?.cancellation" if any(p["kind"] == "cancellation" for p in (m.get("options") or {}).get("host", [])) else "undefined"

    def function_table(self, m: dict, is_async: bool) -> str:
        """The handler table of a call that serves functions: each function under the registered handler name its parameter names."""
        entries = []
        for p in m["params"] + (m.get("options") or {}).get("host", []):
            if p["kind"] == "function":
                src = self.ident(p["name"]) if p in m["params"] else f"options?.{prop(p['name'])}"
                key = p.get("handler") or p.get("callback") or p["name"]
                wrapped = self.wrap_function(p, src, is_async)
                entries.append(f"...({src} === undefined ? [] : [[{lit(key)}, {wrapped}]])" if p not in m["params"] else f"[{lit(key)}, {wrapped}]")
            elif p["kind"] == "tools":
                src = self.ident(p["name"])
                entries.append(f"...{src}.map((tool): [string, ToolHandler] => [tool.name, tool[HANDLER]()])")
        return "Object.fromEntries([" + ", ".join(entries) + "])"

    def method_body(self, c: dict, m: dict, is_async: bool) -> str:
        m = self.normalized(m)
        call = m["call"]
        kind = call["kind"]
        aw = "await " if is_async else ""
        suffix = "Async" if is_async else ""
        if kind in ("agent_run", "agent_stream") or (kind == "self_request" and c["name"] == "Agent"):
            return self.agent_method_body(c, m, is_async)
        head = self.request_lines(c, m, is_async)
        cancel = self.cancellation_arg(m)
        ack = m["result"]["kind"] == "ack"
        bind = "" if ack else "const response = "
        stored = next((p for p in m["params"] if p["kind"] == "function" and p.get("stored")), None)
        if kind == "operation" and stored is not None:
            # Rust names the handler (the node id, or the one given): the function is kept under the name it answers.
            under = stored["stored_under_response_member"]
            return (head + f"    const response = {aw}callOp{suffix}({lit(call['op'])}, request, {cancel}) as {{ {prop(under)}: string }};\n"
                    f"    this.functions.set(response.{prop(under)}, {self.ident(stored['name'])});\n" + self.result_tail(m))
        if kind == "operation" and m.get("stored_functions"):
            handlers = f"this[HANDLERS]({'true' if is_async else 'false'}) as Handlers"
            return head + f"    {bind}{aw}callWithHandlers{suffix}({lit(call['op'])}, request, {handlers}, {cancel});\n" + self.result_tail(m)
        if kind in ("operation", "self_request"):
            return head + f"    {bind}{aw}callOp{suffix}({lit(call['op'])}, request, {cancel});\n" + self.result_tail(m)
        if kind == "handlers":
            return self.handlers_body(c, m, is_async, head, cancel, bind)
        if kind == "callback":
            return self.callback_body(c, m, is_async, head, cancel, bind)
        if kind == "graph_run":
            return self.graph_run_body(c, m, is_async, head, cancel, bind)
        if kind == "connector":
            return self.connector_body(c, m, is_async, head, cancel)
        raise ValueError(f"{c['name']}.{m['name']}: call kind {kind}")

    def host_params(self, m: dict) -> list[tuple[dict, str]]:
        """Every function, tools or subagents parameter of a method with the expression that reads it."""
        out = [(p, self.ident(p["name"])) for p in m["params"] if p["kind"] != "member"]
        out += [(p, f"options?.{prop(p['name'])}") for p in (m.get("options") or {}).get("host", []) if p["kind"] not in ("cancellation",)]
        return out

    def handlers_body(self, c, m, is_async, head, cancel, bind) -> str:
        """`op` through the call that serves host functions: the tools, and the functions under the handler names Rust fixed."""
        aw = "await " if is_async else ""
        suffix = "Async" if is_async else ""
        call = m["call"]
        entries, stores, prelude = [], [], ""
        for p, src in self.host_params(m):
            if p["kind"] == "tools" and p.get("registers"):
                # Rust keeps the server's catalog: each tool is registered first and served under the handler name Rust answers (the server keeps the handler of the registration Rust says was added).
                reg = p["registers"]
                prelude += (f"    const registered: [string, ToolHandler][] = [];\n    for (const tool of {src}) {{\n"
                            f"      const entry = {aw}callOp{suffix}({lit(reg['op'])}, {{ handle: request[\"handle\"], kind: {lit(reg['kind'])}, descriptor: tool[DESCRIPTOR](), has_handler: true }}, undefined) as {{ handler: string; added: boolean }};\n"
                            f"      registered.push(registeredHandler(this.served, entry, () => tool[HANDLER]()));\n    }}\n")
                entries.append("...registered")
            elif p["kind"] == "tools":
                entries.append(f"...{src}.map((tool): [string, ToolHandler] => [tool.name, tool[HANDLER]()])")
            elif p["kind"] == "function" and p.get("stored"):
                stores.append((p, src))
            elif p["kind"] == "function":
                key = p.get("handler") or p["name"]
                wrapped = self.wrap_function(p, src, is_async)
                entries.append(f"[{lit(key)}, {wrapped}]" if p.get("required") else f"...({src} === undefined ? [] : [[{lit(key)}, {wrapped}]])")
        if stores:
            p, src = stores[0]
            under = p["stored_under_response_member"]
            return (head + f"    const response = {aw}callOp{suffix}({lit(call['op'])}, request, {cancel}) as {{ {prop(under)}: string }};\n"
                    f"    this.functions.set(response.{prop(under)}, {src});\n" + self.result_tail(m))
        table = "Object.fromEntries([" + ", ".join(entries) + "] as [string, ToolHandler | StorageHandler][])"
        return (head + prelude + f"    const handlers = {table} as Handlers;\n"
                f"    {bind}{aw}callWithHandlers{suffix}({lit(call['op'])}, request, handlers, {cancel});\n" + self.result_tail(m))

    def completion(self, entry_name: str) -> str:
        entry = self.d["entries"][entry_name.removeprefix("ish_ffi_")]
        return entry["completion_entry"] or entry_name + "_completion"

    def callback_body(self, c, m, is_async, head, cancel, bind) -> str:
        """A host callback entry point: one function serves every callback name; reserved names have their own functions."""
        aw = "await " if is_async else ""
        suffix = "Async" if is_async else ""
        call = m["call"]
        entry = self.d["entries"][call["entry"].removeprefix("ish_ffi_")]
        by = (entry["dispatch"] or {}).get("by")
        primary = next(p for p, _ in self.host_params(m) if p["kind"] == "function" and not p.get("reserved"))
        reserved = [(p, src) for p, src in self.host_params(m) if p["kind"] == "function" and p.get("reserved")]
        routes = ", ".join(f"[{lit(p['reserved'])}, routed({self.wrap_function(p, src, is_async)} as unknown as Routable)]" if False else
                           f"{lit(p['reserved'])}: {src} === undefined ? undefined : {self.wrap_function(p, src, is_async)}" for p, src in reserved)
        register = next((p.get("register_field") for p, _ in self.host_params(m) if p.get("register_field")), None)
        prep = f"    const routes: Handlers = {{ {routes} }};\n"
        if register:
            primary_name = f"String(request[{lit(by)}])" if by else "undefined"
            prep += f"    request[{lit(register)}] = [{primary_name}, ...namesOf(routes)];\n"
        fn = self.wrap_function(primary, self.ident(primary["name"]), is_async)
        return (head + prep + f"    {bind}{aw}callEntry{suffix}({lit(self.completion(call['entry']))}, request, routes, {fn}, {cancel});\n" + self.result_tail(m))

    def graph_run_body(self, c, m, is_async, head, cancel, bind) -> str:
        aw = "await " if is_async else ""
        suffix = "Async" if is_async else ""
        call = m["call"]
        g = m["graph"]
        fallback = next((src for p, src in self.host_params(m) if p["kind"] == "function"), None)
        fb_p = next((p for p, src in self.host_params(m) if p["kind"] == "function"), None)
        register = (fb_p or {}).get("register_field", "registered_handlers")
        gname = g["member"]
        prep = f"    const handlers = {self.ident(gname)}[HANDLERS]({'true' if is_async else 'false'}) as Handlers;\n"
        if fallback and fb_p.get("register_omitted_when_given"):
            # the description's flag: with the function given, the names are not sent (Rust serves the unnamed calls with it)
            prep += f"    const fallback = {fallback} === undefined ? undefined : {self.wrap_function(fb_p, fallback, is_async)};\n"
            prep += f"    if (fallback === undefined) request[{lit(register)}] = namesOf(handlers);\n"
        elif fallback:
            prep += f"    const fallback = {fallback} === undefined ? undefined : {self.wrap_function(fb_p, fallback, is_async)};\n"
            prep += f"    request[{lit(register)}] = namesOf(handlers);\n"
        else:
            prep += f"    const fallback = undefined;\n    request[{lit(register)}] = namesOf(handlers);\n"
        return (head + prep + f"    {bind}{aw}callEntry{suffix}({lit(self.completion(call['entry']))}, request, handlers, fallback, {cancel});\n" + self.result_tail(m))

    def connector_body(self, c, m, is_async, head, cancel) -> str:
        call = m["call"]
        rc = self.d["runtime"]["connector"]
        storage = next(p for p in m["params"] if p["kind"] == "function")
        close = next((p for p in (m.get("options") or {}).get("host", []) if p["kind"] == "function"), None)
        storage_h = self.wrap_function(storage, self.ident(storage["name"]), is_async)
        close_h = self.wrap_function(close, f"options?.{prop(close['name'])}", is_async) if close else None
        out = head + (f"    const storage = {storage_h};\n")
        out += f"    const session = new Session(core(), new Map([[\"__ish_storage\", routeOf(storage)]]), undefined, [{lit(rc['close_notice'])}]);\n"
        out += f"    const response = retain({lit(rc['entry'])}, request, session);\n"
        if close_h:
            out += (f"    const onClosed = session.onClosed;\n    session.onClosed = () => {{\n      onClosed?.();\n"
                    f"      fireAndForget(core(), options?.{prop(close['name'])} === undefined ? undefined : {close_h});\n    }};\n")
        out += f"    return adopted<{c['name']}>({c['name']}, handleOf(filled(response, \"handle\")));\n"
        return out if not is_async else out  # the open answers at once: it never blocks the event loop

    def entry_create(self, c: dict) -> str:
        cr = c["creator"]
        sess = cr["session"]
        h = sess["handlers"]
        host = next((m for m in c["members"] if m.get("host") and m["host"]["kind"] in ("tools", "subagents")), None)
        names_field = h["names_field"]
        body = self.creator_request(c, False)
        if host:
            table = f"    const handlers = Object.fromEntries(this.m.{prop(host['name'])}.map((item): [string, ToolHandler] => [item.name, item[HANDLER]()])) as Handlers;\n"
        else:  # named functions, each under its own name
            table = "    const handlers: Handlers = {};\n"
            for m in (m for m in c["members"] if m.get("host")):
                given = f"this.m.{prop(m['name'])}"
                handler = lambda run: self.wrap_function({'signature': m['host']['signature']}, run, False)
                table += (f"    handlers[{lit(m['host']['route'])}] = {handler(given)};\n" if m["positional"]
                          else f"    serveGiven(handlers, {lit(m['host']['route'])}, {given}, (run) => {handler('run')});\n")
        body += (table +
                 f"    request[{lit(names_field)}] = namesOf(handlers);\n"
                 f"    const session = new Session(core(), new Map(), tableRoute(handlers), [{lit(cr['close_notice'])}]);\n"
                 f"    const response = retain({lit(cr['completion_entry'])}, request, session) as unknown as {cr['response']};\n"
                 f"    this.created = response;\n    return handleOf(filled(response, {lit(cr['handle_response_field'])}));\n")
        return f"  private create(): string {{\n{body}  }}\n\n"

    # ---- handle classes ----
    def close_methods(self) -> str:
        return ("  /** Releases the handle. Idempotent; later calls fail with Rust's `handle_closed` error. */\n  close(): void {\n    this[CELL].close();\n  }\n\n"
                "  /** The asynchronous counterpart of `close`. */\n  async closeAsync(): Promise<void> {\n    await this[CELL].closeAsync();\n  }\n\n"
                "  /** Disposes the object synchronously. */\n  [Symbol.dispose](): void {\n    this.close();\n  }\n\n"
                "  /** Disposes the object asynchronously. */\n  async [Symbol.asyncDispose](): Promise<void> {\n    await this.closeAsync();\n  }\n\n")

    def constructor_parts(self, c: dict) -> tuple[str, str, str]:
        """(options interface text, constructor parameter list, the expression of the stored members)."""
        n = c["name"]
        members = c.get("members", [])
        pos = [m for m in members if m.get("positional")]
        rest = [m for m in members if not m.get("positional")]
        iface = ""
        plist = ", ".join(f"{self.ident(m['name'])}: {self.member_ty(m)}" for m in pos)
        stored = ", ".join(f"{prop(m['name'])}: {self.ident(m['name'])}" for m in pos)
        if rest:
            iface = (f"export interface {self.init_name(n)} {{\n" + "".join(doc(m.get("doc", ""), "  ") + f"  {prop(m['name'])}{'' if m['required'] else '?'}: {self.member_ty(m)};\n" for m in rest) + "}\n\n")
            # A class with required named members cannot be written without its options.
            plist += f"{', ' if pos else ''}options{'' if any(m['required'] for m in rest) else '?'}: {self.init_name(n)}"
            stored = ", ".join([x for x in [stored] if x] + [f"{prop(m['name'])}: options?.[{lit(m['name'])}]" for m in rest])
        return iface, plist, "{ " + stored + " }" if stored else "{}"

    def members_type(self, c: dict) -> str:
        fields = "".join(f"{prop(m['name'])}{'' if m.get('positional') else '?'}: {self.member_ty(m)}; " for m in c.get("members", []))
        return "{ " + fields + "}"

    def creator_request(self, c: dict, is_async: bool) -> str:
        lines = ["    const request: JsonObject = {};\n"]
        lines.append(self.assign_group([m for m in c.get("members", []) if not (m.get("host") or m.get("carried_only"))], "this.m", is_async))
        return "".join(lines)

    def create_methods(self, c: dict) -> str:
        cr = c["creator"]
        n = c["name"]
        if cr["kind"] == "entry":
            return self.entry_create(c)
        out = []
        for is_async in (False,):
            aw = ""
            suffix = ""
            alts = cr.get("alternatives") or []
            body = self.creator_request(c, is_async)
            for alt in alts:
                fns = {m["host"]["signature"]: m for m in c["members"] if m.get("host") and m["host"].get("alternative") == alt["when_member"]}
                main = fns[alt["when_member"]]
                head = f"    if (this.m.{prop(main['name'])} !== undefined) {{\n"
                handler = self.wrap_function({"signature": main["host"]["signature"]}, f"this.m.{prop(main['name'])}!", is_async)
                head += f"      const storage = {handler};\n"
                head += f"      const session = new Session(core(), new Map([[\"__ish_storage\", routeOf(storage)]]), undefined, [{lit(alt['close_notice'])}]);\n"
                head += f"      const opened = retain({lit(alt['completion_entry'])}, request, session) as unknown as {alt['response']};\n"
                close = next((m for sig, m in fns.items() if sig != alt["when_member"]), None)
                if close:
                    ch = self.wrap_function({"signature": close["host"]["signature"]}, f"this.m.{prop(close['name'])}!", is_async)
                    head += (f"      const onClosed = session.onClosed;\n      session.onClosed = () => {{\n        onClosed?.();\n"
                             f"        if (this.m.{prop(close['name'])} !== undefined) fireAndForget(core(), {ch});\n      }};\n")
                head += f"      return handleOf(filled(opened, {lit(alt['handle_response_field'])}));\n    }}\n"
                body += head
            resp = cr["response"]
            body += f"    const response = {aw}callOp{suffix}({lit(cr['op'])}, request) as {resp};\n    this.created = response;\n    return handleOf(filled(response, {lit(cr.get('handle_response_field') or 'handle')}));\n"
            out.append(f"  private create(): string {{\n{body}  }}\n\n")
        return "".join(out)

    def handle_class_ts(self, c: dict) -> str:
        n = c["name"]
        cr = c["creator"] or {"kind": "none"}
        iface, plist, stored = self.constructor_parts(c)
        borrowed = cr["kind"] == "borrowed"
        props = c.get("properties", []) + c.get("shadowed_properties", [])  # a shadowed member is read only from the creator's answer (issues-checkers.md section 24)
        out = [iface]
        out.append(doc(c.get("doc", "")) + f"export class {n} {{\n")
        out.append("  \n  readonly [CELL]: HandleCell;\n")
        out.append(f"  private readonly m: {self.members_type(c)};\n")
        if cr["kind"] in ("operation", "entry") and (c.get("constructible", True) or props):
            out.append(f"  private created: {cr['response']} | undefined = undefined;\n")
        if any(p.get("registers") for m in c["methods"] for p in m["params"]):
            out.append("  private readonly served = new Map<string, ToolHandler>();\n")
        out.append("\n")
        if c.get("constructible", True):
            known = ", ".join(lit(m["name"]) for m in c.get("members", []) if not m.get("positional"))
            refuse = f"    rejectUnknown(options, [{known}]);\n" if known else ""
            if borrowed:
                out.append(f"  constructor({plist}) {{\n{refuse}    this.m = {stored};\n    this[CELL] = new HandleCell({lit(n)}, \"handle\");\n  }}\n\n")
            else:
                out.append(f"  /** Creates the object now (Rust's creator runs here and its error is thrown here). */\n  constructor({plist}) {{\n{refuse}    this.m = {stored};\n    this[CELL] = HandleCell.of({lit(n)}, this.create(), \"handle\");\n  }}\n\n")
        else:
            out.append(f"  private constructor() {{\n    this.m = {{}};\n    this[CELL] = new HandleCell({lit(n)}, \"handle\");\n  }}\n\n")
        if borrowed:
            member = cr["member"]
            out.append(f"  \n  [HANDLE](): string {{\n    return this.m.{prop(member)}[HANDLE]();\n  }}\n\n"
                       f"  \n  [HANDLE_ASYNC](): Promise<string> {{\n    return this.m.{prop(member)}[HANDLE_ASYNC]();\n  }}\n\n")
        else:
            out.append("  \n  [HANDLE](): string {\n    return this[CELL].id();\n  }\n\n"
                       "  \n  [HANDLE_ASYNC](): Promise<string> {\n    return this[CELL].idAsync();\n  }\n\n")
            if cr["kind"] in ("operation", "entry") and c.get("constructible", True):
                out.append(self.create_methods(c))
        stored = [p for m in c.get("methods", []) for p in m["params"] if p["kind"] == "function" and p.get("stored")]
        if stored:
            sig = stored[0]["signature"]
            kind = self.d["runtime"]["functions"]["kinds"][sig]["handler_kind"]
            out.append(f"  private readonly functions = new Map<string, {self.fn_ty(sig)}>();\n\n"
                       f"  /** The functions of the nodes, by name, as the handlers that serve them. */\n  [HANDLERS](deferred: boolean): {{ [name: string]: {pascal(kind)}Handler }} {{\n"
                       f"    return Object.fromEntries([...this.functions].map(([name, fn]) => [name, deferred ? {pascal(kind)}Handler.asynchronous({self.adapter(sig, 'fn', True)}) : {pascal(kind)}Handler.blocking({self.adapter(sig, 'fn')})]));\n  }}\n\n")
        if c.get("close"):
            out.append(self.close_methods())
        for p in props:
            out.append(self.property_ts(c, p))
        for p in c.get("close_properties", []):
            out.append(self.close_property_ts(p))
        ifaces = []
        methods = []
        for m in c.get("methods", []):
            i, t = self.method_ts(c, m)
            ifaces.append(i)
            methods.append(t)
        out.append("".join(methods).rstrip() + "\n}\n\n")
        return "".join(ifaces) + "".join(out)

    def property_ts(self, c: dict, p: dict) -> str:
        cr = c["creator"]
        ty = self.tty(p["type"])
        name = prop(p["name"])  # a property: the wire name, like every member
        read = f"this.created?.{prop(p['field'])}" if prop(p["field"]) == p["field"] else f"this.created?.[{lit(p['field'])}]"
        return (f"  /** `{p['field']}` of the creator's answer, or undefined when it holds none. */\n  {name}(): {ty} | undefined {{\n    this[CELL].id();\n    return ({read}) ?? undefined;\n  }}\n\n")

    def close_property_ts(self, p: dict) -> str:
        answer = f"(this[CELL].closeAnswer as {self.resp_ty(p['response'])} | undefined)"
        return (f"  /** `{p['field']}` of Rust's answer to `close`; undefined before it, and when it holds none. */\n  {prop(p['name'])}(): {self.tty(p['type'])} | undefined {{\n"
                f"    return {answer}?.{prop(p['field'])};\n  }}\n\n")

    # ---- static classes ----
    def static_class_ts(self, c: dict) -> str:
        n = c["name"]
        ifaces, methods = [], []
        for m in c.get("methods", []):
            i, t = self.method_ts(c, m)
            ifaces.append(i)
            methods.append(t)
        return "".join(ifaces) + doc(c.get("doc", "")) + f"export class {n} {{\n  private constructor() {{}}\n\n" + "".join(methods).rstrip() + "\n}\n\n"

    # ---- value classes ----
    def field_decl(self, m: dict, optional: bool) -> str:
        return doc(m.get("doc", ""), "  ") + f"  {prop(m['name'])}{'?' if optional else ''}: {self.member_ty(m)};\n"

    def value_class_ts(self, c: dict) -> str:
        if c["name"] == "Agent":
            return self.agent_class_ts(c)
        n = c["name"]
        base = c.get("extends")
        members = [m for m in (self.d["classes"][base]["members"] if base else c.get("members", [])) if m["name"] != "is_async"]
        pos = [m for m in members if m.get("positional")]
        rest = [m for m in members if not m.get("positional")]
        has_function = any(m.get("host") and m["host"]["kind"] == "function" for m in members)
        iface = ""
        mty = lambda m: (self.fn_ty(m["host"]["signature"], True) if c.get("is_async") and m.get("host") and m["host"]["kind"] == "function" else self.member_ty(m))
        plist = ", ".join(f"{self.ident(m['name'])}: {mty(m)}" for m in pos)
        if rest:
            iface = (f"export interface {self.init_name(n)} {{\n" + "".join(doc(m.get("doc", ""), "  ") + f"  {prop(m['name'])}?: {self.member_ty(m)};\n" for m in rest) + "}\n\n")
            plist += f"{', ' if pos else ''}options?: {self.init_name(n)}"
        out = [iface, doc(c.get("doc", "")) + f"export class {n}{' extends ' + base if base else ''} {{\n"]
        if not base:
            out.extend(self.field_decl(m, not m.get("positional")) for m in members)
        if has_function:
            out.append(f"  /** Whether the function is asynchronous: it holds no run thread while it waits. */\n  {'override ' if base else ''}readonly is_async: boolean;\n")
        out.append("\n")
        if base:
            args = ", ".join([self.ident(m["name"]) for m in pos] + (["options"] if rest else []))
            out.append(f"  constructor({plist}) {{\n    super({args});\n{('    this.is_async = ' + ('true' if c.get('is_async') else 'false') + ';' + chr(10)) if has_function else ''}  }}\n\n")
        else:
            assigns = "".join(f"    this.{prop(m['name'])} = {self.ident(m['name'])};\n" for m in pos)
            assigns += "".join(f"    this.{prop(m['name'])} = options?.{prop(m['name'])};\n" for m in rest)
            if has_function:
                assigns += f"    this.is_async = {'true' if c.get('is_async') else 'false'};\n"
            out.append(f"  constructor({plist}) {{\n{assigns}  }}\n\n")
        if has_function and not base:
            out.append(self.function_value_internals(c, members))
        if c.get("close"):
            out.append(self.noop_close())
        ifaces, methods = [], []
        for m in c.get("methods", []):
            i, t = self.method_ts(c, m)
            ifaces.append(i)
            methods.append(t)
        out.append("".join(methods).rstrip() + "\n}\n\n")
        return "".join(ifaces) + "".join(out)

    def noop_close(self) -> str:
        return ("  /** Nothing to release: the object holds no handle. Idempotent. */\n  close(): void {}\n\n"
                "  /** The asynchronous counterpart of `close`. */\n  async closeAsync(): Promise<void> {}\n\n"
                "  /** Disposes the object synchronously. */\n  [Symbol.dispose](): void {}\n\n"
                "  /** Disposes the object asynchronously. */\n  async [Symbol.asyncDispose](): Promise<void> {}\n\n")

    def function_value_internals(self, c: dict, members: list[dict]) -> str:
        """Tool and Subagent: the descriptor Rust is given and the handler that serves the function."""
        fn = next(m for m in members if m.get("host") and m["host"]["kind"] == "function")
        data = [m for m in members if not m.get("host")]
        kind = self.d["runtime"]["functions"]["kinds"][fn["host"]["signature"]]["handler_kind"]
        return (f"  /** The descriptor Rust is given: every member that is set. */\n  [DESCRIPTOR](): JsonObject {{\n    const descriptor: JsonObject = {{}};\n"
                + self.set_given("descriptor", "this", [(m["name"], m["key"], None, m) for m in data], "    ")
                + f"    return descriptor;\n  }}\n\n"
                f"  /** The handler that serves the function: asynchronous when the function is. */\n  [HANDLER](): {pascal(kind)}Handler {{\n"
                f"    const fn = this.{prop(fn['name'])};\n"
                f"    return this.is_async ? {pascal(kind)}Handler.asynchronous({self.adapter(fn['host']['signature'], 'fn', True)}) : {pascal(kind)}Handler.blocking({self.adapter(fn['host']['signature'], 'fn')});\n  }}\n\n")
