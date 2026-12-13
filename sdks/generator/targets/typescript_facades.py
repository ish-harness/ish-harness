"""TypeScript facade emitter: the facade classes of `sdks/typescript/src/index.ts`, from the Rust-owned facade spec
`sdks/c/abi/facades.json` (placed where a `{"facades": true}` item of targets/typescript_spec/ stands).

The same semantics as the Go, C#, Java and Python facade emitters (see the spec's `rules` and targets/python_facades.py),
in TypeScript idiom:

  * a method takes its operation's request as one object (top-level fields camelCase; their values are wire JSON); an
    unset (undefined) field is never sent; the handle field, `fixed` fields and fields the constructor carries are
    filled by the facade; it returns the `result` field, the whole response ('*', undefined when every member is null
    and all are nullable) or nothing (null);
  * an owned handle kind: the constructor calls the kind's creator, `fromHandle` wraps a handle the host holds, `close()`
    releases it once; `uses_handle`: `with<Owner>` borrows (never released), `fromHandle` and the creating constructor
    own it;
  * `constructor_fields` are constructor arguments (getters) filled into every request that leaves them unset;
    `request_defaults` are set once through the constructor's `defaults` (a <Facade>Defaults);
  * `callback_methods` and the graph `run` are async and take `{ signal }`: aborting it (AbortSignal, the TypeScript
    cancellation primitive) cancels Rust's token;
  * `graph`: the facade is also the graph builder; `validate()` and `run()` (raiseOnPendingApproval sets Rust's
    raise_on_pending_approval: Rust fails a paused run with approval_required).

Generic marshalling only: no feature logic, no default values. New facades.json classes need no change here.
"""

from __future__ import annotations

import json

import typescript_client
from python_facades import Model
from spec import camel, pascal

# host-callback entry point -> the native binding member that runs it with one tool-shaped callback (generated/native.ts)
ENTRY_MEMBER = {"ish_ffi_workflow_graph_run": "runWorkflowGraphJson",
                "ish_ffi_workflow_callback_step_run": "runWorkflowCallbackStepJson",
                "ish_ffi_transactional_side_effect_run": "runTransactionalSideEffectJson"}
# The blocking form of each (a Rust pump serves its callbacks on the calling thread).
ENTRY_SYNC = {"ish_ffi_workflow_graph_run": "runWorkflowGraphSync",
              "ish_ffi_workflow_callback_step_run": "runWorkflowCallbackStepSync",
              "ish_ffi_transactional_side_effect_run": "runTransactionalSideEffectSync"}
# A callback method's two forms: (name suffix, cancellation parameter, its type, the native member of an entry, the
# result expression over the native call, the cancellation sentence).
ROUTE = ", connectorRoute(this.client, this.handle)"  # a blocking run serves the facade's host storage connector too
FORMS = (("", "token", "bigint", ENTRY_SYNC, "{}",
          "Callbacks run on this thread (one returning a pending promise ends the call with AsyncHandlerInSyncCallError); "
          "token (IshClient.createCancellationToken) cancels it."),
         ("Async", "signal", "AbortSignal", ENTRY_MEMBER, "await {}",
          "Callbacks may return promises; aborting signal reaches Rust's cancellation token."))


def reserved_param(name: str) -> str:
    """The parameter serving a reserved callback name: the name without its __ish_ prefix (facades.json `reserved`)."""
    return name.removeprefix("__ish_")


def op_const(op: str) -> str:
    import re

    return "Op." + "".join(part[:1].upper() + part[1:] for part in re.split(r"[._]", op) if part)


def ts_type(schema) -> str:
    if not isinstance(schema, dict):
        return "JsonValue"
    if "$ref" in schema:  # a shared $defs object is its generated interface (sdks/typescript/src/generated/ops.ts)
        name = pascal(schema["$ref"].removeprefix("#/$defs/"))
        return f"ops.{name}" if name in typescript_client.SHARED else "JsonValue"
    if "enum" in schema and all(isinstance(v, str) for v in schema["enum"]):
        return " | ".join(json.dumps(v) for v in schema["enum"])
    t = schema.get("type")
    types = t if isinstance(t, list) else [t]
    nullable = "null" in types
    types = [x for x in types if x != "null"]
    if len(types) != 1:
        return "JsonValue"
    base = {"string": "string", "integer": "number", "number": "number", "boolean": "boolean",
            "object": "JsonObject"}.get(types[0])
    if types[0] == "array":
        inner = ts_type(schema.get("items"))
        base = f"({inner})[]" if "|" in inner else f"{inner}[]"
    if base is None:
        return "JsonValue"
    return f"{base} | null" if nullable else base


def key(name: str) -> str:
    return camel(name)


class Emitter:
    def __init__(self, spec):
        self.m = Model(spec)
        self.lines: list[str] = []

    def emit(self, *lines, depth=1):
        self.lines += [("  " * depth + ln) if ln else "" for ln in lines]

    @staticmethod
    def open_schema(schema):
        """True when a request schema keeps members it does not name (every SDK's request type has `extra` then)."""
        return schema.get("additionalProperties", True) is not False

    def req_type(self, schema, required, optional):
        props = schema.get("properties", {})
        parts = [f"{key(p)}: {ts_type(props[p])}" for p in required] + [f"{key(p)}?: {ts_type(props[p])}" for p in optional]
        if self.open_schema(schema):
            parts.append("extra?: JsonObject")  # members Rust keeps without naming them, sent as given (every SDK's Extra)
        return "{ " + "; ".join(parts) + " }" if parts else "Record<string, never>"

    def payload_x(self, fields, schema, has_req=True):
        """The request payload; an open schema's req.extra members are sent too (under their own names)."""
        text = self.payload(fields)
        if not self.open_schema(schema) or not has_req:
            return text
        return "{ ...req?.extra" + (", " + text[2:] if fields else " }")

    def free(self, schema, hf, fixed, cf):
        req, opt = Model.params(schema, {hf, *fixed})
        # a `fixed` field stays a member of the request type in every SDK: it is accepted and the method's fixed value is sent;
        # a method with no other free field takes no request at all (Go, C# and Java), so its fixed field is no parameter either
        free = [p for p in req if p not in cf] + [p for p in req if p in cf] + opt
        return [p for p in req if p not in cf], [p for p in req if p in cf] + opt + (
            [p for p in fixed if p in schema.get("properties", {})] if free else [])

    def req_param(self, schema, req, opt):
        if not req and not opt:
            return None
        t = self.req_type(schema, req, opt)
        return f"req: {t}" + (" = {}" if not req else "")

    @staticmethod
    def payload(fields):
        return "{ " + ", ".join(f"{p}: {v}" for p, v in fields) + " }"

    def request_fields(self, props, hf, fixed, cf, defaults, has_req):
        out = []
        for p in props:
            r = f"req.{key(p)}"
            if p == hf:
                out.append((p, "this.handle"))
            elif p in fixed:
                out.append((p, json.dumps(fixed[p])))
            elif not has_req:
                continue
            elif p in cf:
                out.append((p, f"{r} ?? this.cf_{p}"))
            elif p in defaults:
                out.append((p, f"{r} ?? this.defaults.{key(p)}"))
            else:
                out.append((p, r))
        return out

    def cls(self, cls, f):
        m = self.m
        k, uk, hk = m.handle_kind(f)
        cfields = m.ctor_fields(f)
        cf = {p for p, _ in cfields}
        defaults = f.get("request_defaults", [])
        graph = f.get("graph")
        out = f.get("constructor_response_properties", {})
        # the type of a constructor field: the first carrier's
        ctypes = {}
        for p, _ in cfields:
            for meth in m.methods(f):
                props = m.request(meth["op"]).get("properties", {})
                if p in props:
                    ctypes[p] = ts_type(props[p])
                    break
            else:
                ctypes[p] = "JsonValue"
        doc = "Generated from sdks/c/abi/facades.json: each method forwards one Rust operation."
        if k:
            doc += f" It owns a Rust {f['handle_kind']} handle, filled into every request; close() releases it."
        if uk:
            kind = f["uses_handle"]["kind"]
            doc += (f" It carries a Rust {kind} handle, filled into every request that takes one; a {cls} borrowing a "
                    f"{m.owner[kind]}'s handle never releases it, one that created or was given its handle releases it on close().")
        if defaults:
            self.lines += ["", f"/** Request fields a {cls} fills in when a request leaves them unset. */",
                           f"export interface {cls}Defaults {{"] + [f"  {key(d)}?: JsonValue;" for d in defaults] + ["}"]
        self.lines += ["", f"/** {doc} */", f"export class {cls} {{"]
        self.emit("private client!: IshClient;")
        if k or uk:
            self.emit("/** The Rust handle the facade fills into every request. */", "handle!: string;",
                      "private owned!: boolean;", "private closed!: boolean;")
        for p, r in cfields:
            self.emit(f"private cf_{p}!: {ctypes[p]}{'' if r else ' | undefined'};")
        # a response property's type: the creator response field's
        otypes = {prop: ts_type(m.response(k["creator"]).get("properties", {}).get(field, {"type": "string"}))
                  for prop, field in out.items()} if k else {}
        for prop in out:
            self.emit(f"/** The {out[prop]!r} field of the creator's response; undefined when Rust returned none. */",
                      f"{key(prop)}!: {otypes[prop]} | undefined;")
        if defaults:
            self.emit(f"private defaults!: {{ {'; '.join(f'{key(d)}?: JsonValue' for d in defaults)} }};")
        if graph:
            self.emit("private graphDefinition!: JsonObject & { nodes: JsonObject[]; edges: Record<string, string[]>; "
                      "parallel_edges: Record<string, string[]>; conditional_edges: Record<string, JsonObject>; reducers: Record<string, string> };",
                      "private stepHandlers!: Map<string, (input: JsonObject) => unknown | Promise<unknown>>;",
                      "private raisesOnPendingApproval!: boolean | undefined;")
        cparams = [f"{key(p)}: {ctypes[p]}" if r else f"{key(p)}?: {ctypes[p]}" for p, r in cfields]
        cnames = [key(p) for p, _ in cfields]
        setup_args = ["client: IshClient"] + (["handle: string", "owned: boolean"] if (k or uk) else []) + \
            [f"{key(p)}: {ctypes[p]}{'' if r else ' | undefined'}" for p, r in cfields]
        body = ["this.client = client;"] + (["this.handle = handle;", "this.owned = owned;", "this.closed = false;"] if (k or uk) else []) + \
            [f"this.cf_{p} = {key(p)};" for p, _ in cfields] + (["this.defaults = {};"] if defaults else []) + \
            ([f"this.{key(prop)} = undefined;" for prop in out]) + \
            (["this.graphDefinition = { nodes: [], edges: {}, parallel_edges: {}, conditional_edges: {}, reducers: {} };",
              "this.stepHandlers = new Map();", "this.raisesOnPendingApproval = undefined;"] if graph else [])
        self.emit(f"private setup({', '.join(setup_args)}): this {{", *["  " + b for b in body], "  return this;", "}")
        ctail = "".join(", " + n for n in cnames)
        adopt = lambda handle, owned: f"Object.create({cls}.prototype) as {cls}).setup(client, {handle}, {owned}{ctail}"  # noqa: E731
        if k:
            op = k["creator"]
            schema = m.request(op)
            hfields = f.get("constructor_handle_fields", {})
            # the request's handle field (a string) stays in req; the owner facade argument, when given, fills it
            req, opt = Model.params(schema, set())
            req, opt = [p for p in req if p not in hfields], [p for p in req if p in hfields] + opt
            rp = self.req_param(schema, req, opt)
            owners = [f"{kd}?: {m.owner[kd]}" for kd in hfields.values()]
            fields = [(p, f"{hfields[p]}?.handle ?? req?.{key(p)}" if p in hfields else f"req.{key(p)}") for p in schema.get("properties", {})
                      if p in hfields or rp]
            self.emit(f"/** Calls Rust operation {op} and owns the returned handle. */",
                      f"constructor({', '.join(['client: IshClient', *cparams] + ([rp] if rp else []) + owners)}) {{",
                      f"  const data = client.invoke<JsonObject>({op_const(op)}, {self.payload_x(fields, schema, bool(rp))});",
                      f"  this.setup(client, data.handle as string, true{ctail});")
            for prop, field in out.items():
                self.emit(f"  this.{key(prop)} = (data.{field} ?? undefined) as {otypes[prop]} | undefined;")
            self.emit("}")
            self.emit(f"/** Wraps a Rust {f['handle_kind']} handle the host already holds; close() releases it. */",
                      f"static fromHandle({', '.join(['client: IshClient', 'handle: string', *cparams])}): {cls} {{",
                      f"  return ({adopt('handle', 'true')});", "}")
            self.emit(f"/** Releases the Rust handle (operation {k['close']}) once. */", "close(): void {",
                      "  if (!this.owned || this.closed) return;", "  this.closed = true;",
                      f"  this.client.invoke({op_const(k['close'])}, {{ {k['request_field']}: this.handle }});", "}")
            if f.get("host_engine"):
                et = "(args: JsonObject, signal?: AbortSignal) => unknown | Promise<unknown>"
                self.emit(f"/** Installs the host {f['host_engine']} engine: Rust keeps it on this handle (ish_ffi_host_callback_open) and the",
                          " * *WithEngine methods ask it when given no handler. Returns this facade. */",
                          f"withEngine(engine: {et}): this {{", f"  keepHostHandler(this.handle, \"{f['host_engine']}\", engine);", "  return this;", "}")
        elif uk:
            kind = f["uses_handle"]["kind"]
            oc = m.owner[kind]
            if f["uses_handle"]["create"]:
                op = uk["creator"]
                schema = m.request(op)
                req, opt = Model.params(schema, set())
                rt = self.req_type(schema, req, opt)
                member = f"{key(kind)}?: {oc}"
                rt = "{ " + member + " }" if rt.startswith("Record") else rt[:-2] + "; " + member + " }"
                rp = f"req: {rt}" + (" = {}" if not req else "")
                fields = [(p, f"req.{key(p)}") for p in schema.get("properties", {})]
                self.emit(f"/** Calls Rust operation {op} for a new {kind} handle the facade owns (close() releases it), or, with `{key(kind)}`, borrows that {oc}'s handle (close() leaves it open). */",
                          f"constructor({', '.join(['client: IshClient', *cparams] + [rp])}) {{",
                          f"  if (req.{key(kind)}) {{ this.setup((req.{key(kind)} as unknown as {{ client: IshClient }}).client, req.{key(kind)}.handle, false{ctail}); return; }}",
                          f"  const data = client.invoke<JsonObject>({op_const(op)}, {self.payload(fields)});",
                          f"  this.setup(client, data.handle as string, true{ctail});", "}")
            else:
                self.emit(f"/** Borrows the {oc}'s handle; close() leaves it open (the {oc} owns it). */",
                          f"constructor({', '.join([f'{key(kind)}: {oc}', *cparams])}) {{",
                          f"  this.setup(({key(kind)} as unknown as {{ client: IshClient }}).client, {key(kind)}.handle, false{ctail});", "}")
            self.emit(f"/** Wraps a Rust {kind} handle the host already holds; close() releases it. */",
                      f"static fromHandle({', '.join(['client: IshClient', 'handle: string', *cparams])}): {cls} {{",
                      f"  return ({adopt('handle', 'true')});", "}")
            self.emit(f"/** Releases an owned handle (operation {uk['close']}) once; a borrowed handle is left open. */",
                      "close(): void {", "  if (!this.owned || this.closed) return;", "  this.closed = true;",
                      f"  this.client.invoke({op_const(uk['close'])}, {{ {uk['request_field']}: this.handle }});", "}")
        else:
            if defaults:
                self.emit(f"/** The facade; it holds no Rust handle. `defaults` are request fields it fills in when a request leaves them unset. */",
                          f"constructor({', '.join(['client: IshClient', *cparams, f'defaults?: {cls}Defaults'])}) {{",
                          f"  this.setup(client{ctail});", "  if (defaults) this.defaults = { ...defaults };", "}")
            else:
                self.emit("/** The facade; it holds no Rust handle. */",
                          f"constructor({', '.join(['client: IshClient', *cparams])}) {{",
                          f"  this.setup(client{ctail});", "}")
        for p, r in cfields:
            self.emit(f"/** The {p!r} request field given to the constructor. */",
                      f"get {key(p)}(): {ctypes[p]}{'' if r else ' | undefined'} {{ return this.cf_{p}; }}")
        for meth in m.methods(f):
            self.method(f, meth, cf, defaults)
        for cm in f.get("callback_methods", []):
            self.callback(f, cm, cf)
        if graph:
            self.graph(cls, f, cf)
        self.lines.append("}")

    def method(self, f, meth, cf, defaults):
        op, res = meth["op"], meth["result"]
        schema = self.m.request(op)
        props = schema.get("properties", {})
        hf = self.m.handle_field(f, op, props)
        fixed = meth.get("fixed", {})
        req, opt = self.free(schema, hf, fixed, cf)
        handlers = meth.get("handlers", [])
        if handlers:
            self.host_method(meth, schema, props, hf, fixed, cf, defaults,
                             [p for p in req if p != "registered_handlers"], [p for p in opt if p != "registered_handlers"],
                             bool(f.get("host_engine")))
            return
        rp = self.req_param(schema, req, opt)
        call = f"this.client.invoke<JsonObject>({op_const(op)}, {self.payload_x(self.request_fields(props, hf, fixed, cf, defaults, bool(rp)), schema, bool(rp))})"
        name = camel(meth["name"])
        if res is None:
            ret, body, what = "void", [call + ";"], "returns nothing"
        elif res == "*":
            absent = Model.absent_when_null(self.m.response(op))
            whole = "JsonObject" if self.m.response(op).get("type") == "object" else ts_type(self.m.response(op))
            call = call.replace("invoke<JsonObject>", f"invoke<{whole}>", 1)
            ret = f"{whole} | undefined" if absent else whole
            body = [f"return absentWhenNull({call});" if absent else f"return {call};"]
            what = "returns the response" + (" (undefined when Rust finds no record)" if absent else "")
        elif res == "tools":
            # A 'tools' result is a list of Rust tool specs: each operation-backed spec gets the generic
            # execute that runs it through Rust (tool.operation_request -> operation -> tool.operation_result).
            ret = "Tool[]"
            body = [f"return bindRustOperationTools(this.client, {call}.tools as unknown as Tool[]);"]
            what = "returns its 'tools' field, each operation tool bound to run through Rust"
        else:
            rprops = self.m.response(op).get("properties", {})
            ret = ts_type(rprops.get(res)) if res in rprops else "JsonValue"
            body, what = [f"return {call}.{res} as {'unknown as ' if ret.startswith('ops.') else ''}{ret};"], f"returns its {res!r} field"
        self.emit(f"/** Calls Rust operation {op}; {what}. */", f"{name}({rp or ''}): {ret} {{", *["  " + b for b in body], "}")
        if "cancellation_token" in props and res != "tools":
            # the operation waits on a token Rust can cancel: an async form maps an AbortSignal to it
            arp = self.req_param(schema, [p for p in req if p != "cancellation_token"], [p for p in opt if p != "cancellation_token"])
            fields = [(p, v) for p, v in self.request_fields(props, hf, fixed, cf, defaults, bool(arp)) if p != "cancellation_token"]
            payload = "{ " + ", ".join([f"{p}: {v}" for p, v in fields] + ["cancellation_token: token"]) + " }"
            whole = "JsonObject" if self.m.response(op).get("type") == "object" else ts_type(self.m.response(op))
            pick = "" if res in (None, "*") else f".{res}"
            aret = "void" if res is None else ret
            self.emit(f"/** Calls Rust operation {op} off the event loop; {what}. Aborting signal cancels the wait (Rust ends it",
                      " * with stream_cancelled). */",
                      f"async {name}Async({(arp + ', ') if arp else ''}signal?: AbortSignal): Promise<{aret}> {{",
                      f"  const data = await loadNativeAgentAddon().withCancellation(signal, (token) => invokeRustOperationAsync<{whole}>({op_const(op)}, {payload}));",
                      "  return;" if res is None else f"  return data{pick} as {ret};", "}")

    def host_method(self, meth, schema, props, hf, fixed, cf, defaults, req, opt, engine=False):
        """facades.json `handlers`: the operation runs through ish_ffi_call_with_handlers; each named host handler is an
        optional options member (absent: not registered, Rust decides), and options.signal reaches Rust's cancellation."""
        op, res, handlers = meth["op"], meth["result"], meth["handlers"]
        rp = self.req_param(schema, req, opt)
        fields = [(p, v) for p, v in self.request_fields(props, hf, fixed, cf, defaults, bool(rp)) if p != "registered_handlers"]
        htype = "(args: JsonObject, signal?: AbortSignal) => unknown | Promise<unknown>"
        if res == "*":
            ret, tail = "JsonObject", ""
        else:
            rprops = self.m.response(op).get("properties", {})
            ret, tail = (ts_type(rprops.get(res)) if res in rprops else "JsonValue"), f".{res}"
        given = ", ".join(f'["{h}", options.{camel(h)}]' for h in handlers)
        table = f"new HostHandlers([{given}].filter((entry): entry is [string, HostHandler] => entry[1] !== undefined))"
        served = ", ".join(f"options.{camel(h)}" for h in handlers)
        what = "the response" if res == "*" else f"its {res!r} field"
        for suffix, cancel, ctype, call, doc in (
                ("", "token", "bigint", "callHostOperationSync",
                 "blocking: the handlers run on this thread (one returning a pending promise ends the call with "
                 "AsyncHandlerInSyncCallError); options.token (IshClient.createCancellationToken) cancels it"),
                ("Async", "signal", "AbortSignal", "await callHostOperation",
                 "asynchronously (handlers may return promises); aborting signal reaches Rust's cancellation token")):
            otype = "{ " + "; ".join([f"{camel(h)}?: {htype}" for h in handlers] + [f"{cancel}?: {ctype}"]) + " }"
            self.emit(f"/** Runs Rust operation {op} through ish_ffi_call_with_handlers and returns {what}, {doc}.",
                      f" * {served} (absent: not registered, Rust decides) serve the host handlers of the same names. */",
                      f"{'async ' if suffix else ''}{camel(meth['name'])}{suffix}({', '.join(([rp] if rp else []) + [f'options: {otype} = {{}}'])}): "
                      f"{f'Promise<{ret}>' if suffix else ret} {{",
                      f"  const raw = {call}({op_const(op)}, {self.payload(fields)} as JsonObject, {table}, options.{cancel}{', this.handle' if engine and not suffix else ''});",
                      f"  return (parseJson(raw) as JsonObject){tail} as {ret};", "}")

    def callback(self, f, cm, cf):
        entry = self.m.entries[cm["entry"]]
        schema = entry["request_schema"]
        props = schema.get("properties", {})
        k, uk, hk = self.m.handle_kind(f)
        hf = hk["request_field"] if hk and hk["request_field"] in props else None
        req, opt = self.free(schema, hf, {}, cf)
        reserved = cm.get("reserved", [])
        if reserved:
            # facades.json `reserved`: the registered field names what the method serves (see the spec's rules)
            reg = entry["dispatch"]["registered_field"]
        rp = self.req_param(schema, req, opt)
        fields = self.request_fields(props, hf, {}, cf, [], bool(rp))
        ret = "" if cm["result"] == "*" else f".{cm['result']}"
        execute = "execute: (input: JsonValue, signal?: AbortSignal) => unknown | Promise<unknown>"
        step = "execute as (input: JsonValue, signal?: AbortSignal) => JsonValue | Promise<JsonValue>"
        for suffix, cancel, ctype, members, wrap, doc in FORMS:
            member, signal = members[cm["entry"]], "signal" if suffix else "undefined"
            head = f"{'async ' if suffix else ''}{camel(cm['name'])}{suffix}("
            out = "Promise<JsonObject>" if suffix else "JsonObject"
            if reserved:
                by = entry["dispatch"]["by"]
                sent = [(p, v) for p, v in fields if p != reg]
                given_reg = f"req.{key(reg)} ?? [req.{key(by)}, ...reserved.keys()]"
                htype = "(args: JsonObject, signal?: AbortSignal) => unknown | Promise<unknown>"
                otype = "{ " + "; ".join([f"{camel(reserved_param(r))}?: {htype}" for r in reserved]) + " }"
                given = ", ".join(f'["{r}", options.{camel(reserved_param(r))}]' for r in reserved)
                self.emit(f"/** Runs {cm['entry']} with the facade's handle; execute(input) serves the callback, "
                          + ", ".join(f"options.{camel(reserved_param(r))}" for r in reserved) + " (absent: not registered, Rust decides)",
                          f" * serves the reserved callback of the same name; a failure of a callback is rethrown. {doc} */",
                          f"{head}{', '.join(([rp] if rp else []) + [execute, f'options: {otype} = {{}}', f'{cancel}?: {ctype}'])}): {out} {{",
                          f"  const reserved = new Map([{given}].filter((entry): entry is [string, {htype}] => entry[1] !== undefined));",
                          f"  const payload = {{ ...{self.payload(sent)}, {reg}: {given_reg} }};",
                          "  const raw = " + wrap.format(f"loadNativeAgentAddon().{member}(stringifyJson(payload),\n"
                          f"    hostStepCallback({step}, {signal},\n"
                          f"      reserved as Map<string, (input: JsonValue, signal?: AbortSignal) => JsonValue | Promise<JsonValue>>), {cancel}{ROUTE if not suffix else ''})") + ";",
                          f"  return (parseJson(raw) as JsonObject){ret} as JsonObject;", "}")
                continue
            self.emit(f"/** Runs {cm['entry']} with the facade's handle; execute(input) serves the step (its failure fails the step",
                      f" * and is rethrown). {doc} */",
                      f"{head}{', '.join(([rp] if rp else []) + [execute, f'{cancel}?: {ctype}'])}): {out} {{",
                      "  const raw = " + wrap.format(f"loadNativeAgentAddon().{member}(stringifyJson({self.payload(fields)}),\n"
                      f"    hostStepCallback({step}, {signal}), {cancel}{ROUTE if not suffix else ''})") + ";",
                      f"  return (parseJson(raw) as JsonObject){ret} as JsonObject;", "}")

    def graph(self, cls, f, cf):
        g = f["graph"]
        state = self.m.graph_state_field(f)
        schema = self.m.entries[g["run"]]["request_schema"]
        props = schema.get("properties", {})
        H = "(input: JsonObject) => unknown | Promise<unknown>"
        O = "options?: WorkflowStepOptions"
        self.emit(
            "/** Rust's raise_on_pending_approval of run(): true makes Rust fail a run paused for approval with code",
            " * approval_required (ApprovalRequiredError); false returns the paused response. Unset: not sent (Rust's default). */",
            "raiseOnPendingApproval(enabled: boolean): this { this.raisesOnPendingApproval = enabled; return this; }",
            f"private node(id: string, kind: string, handler: {H}, options: WorkflowStepOptions | undefined, fields: JsonObject): this {{",
            "  if (typeof handler !== \"function\") throw new TypeError(\"handler must be a function of the step input\");",
            "  this.stepHandlers.set(id, handler);",
            "  const { maxVisits, requiresApproval, compensate, outputKey } = options ?? {};",
            "  // JSON drops the options left undefined: an unset option is not sent (Rust's default).",
            "  const node = parseJson(stringifyJson({ max_visits: maxVisits, requires_approval: requiresApproval, compensate, output_key: outputKey } as JsonObject)) as JsonObject;",
            "  this.graphDefinition.nodes.push({ ...node, ...fields, id, kind, handler: id });",
            "  return this;", "}",
            "/** Sets the entry node. */", "entry(stepId: string): this { this.graphDefinition.entry = stepId; return this; }",
            "/** Appends a step node served by handler(input) (may return a Promise), registered under the node id. */",
            f"addStep(id: string, handler: {H}, {O}): this {{ return this.node(id, \"step\", handler, options, {{}}); }}",
            "/** Appends a join step node: Rust runs it once every incoming parallel branch has finished. */",
            f"addJoinStep(id: string, handler: {H}, {O}): this {{ return this.node(id, \"step\", handler, options, {{ join: true }}); }}",
            "/** Appends a map_fan_out node over the list at itemsPath, collecting results under outputKey. */",
            f"addMapStep(id: string, handler: {H}, itemsPath: string, outputKey: string, maxConcurrency?: number, {O}): this {{",
            "  return this.node(id, \"map_fan_out\", handler, options,",
            "    { items_path: itemsPath, output_key: outputKey, ...(maxConcurrency === undefined ? {} : { max_concurrency: maxConcurrency }) });",
            "}",
            "/** Adds an edge from -> to. */",
            "addEdge(from: string, to: string): this { (this.graphDefinition.edges[from] ??= []).push(to); return this; }",
            "/** Adds parallel edges from -> targets. */",
            "addParallel(from: string, ...targets: string[]): this { this.graphDefinition.parallel_edges[from] = [...targets]; return this; }",
            "/** Routes from the first branch whose condition holds (evaluated by Rust), else defaultTo. */",
            "addConditional(from: string, branches: JsonValue[], defaultTo: string): this {",
            "  this.graphDefinition.conditional_edges[from] = { branches, default: defaultTo }; return this;", "}",
            "/** Sets how Rust merges a state field written by several steps. */",
            "setReducer(field: string, reducer: string): this { this.graphDefinition.reducers[field] = reducer; return this; }",
            "/** Caps the number of steps Rust runs. */", "maxSteps(value: number): this { this.graphDefinition.max_steps = value; return this; }",
            "/** Asks Rust to run the compensation handlers of completed steps when the run fails. */",
            "compensateOnFailure(enabled: boolean): this { this.graphDefinition.compensate_on_failure = enabled; return this; }",
            "/** The assembled graph definition. */", "graph(): JsonObject { return { ...this.graphDefinition }; }",
            f"/** Calls Rust operation {g['validate']} on the assembled graph. */",
            f"validate(): JsonObject {{ return this.client.invoke<JsonObject>({op_const(g['validate'])}, {{ graph: this.graph() }}); }}")
        fields = []
        for p in props:
            if p == "graph":
                fields.append((p, "this.graph()"))
            elif p == "handle":
                fields.append((p, "this.handle"))
            elif p == state:
                fields.append((p, key(state)))
            elif p in cf:
                fields.append((p, f"this.cf_{p}"))
            elif p == "raise_on_pending_approval":
                fields.append((p, "this.raisesOnPendingApproval"))
            elif p == "registered_handlers":
                fields.append((p, "[...this.stepHandlers.keys()]"))
        for suffix, cancel, ctype, members, wrap, doc in FORMS:
            self.emit(
                f"/** Runs the graph through {g['run']} with the facade's handle: each node's callback serves it.",
                " * A run paused for approval returns its response unless raiseOnPendingApproval(true) is set; then Rust fails it",
                f" * with ApprovalRequiredError. {doc} */",
                f"{'async ' if suffix else ''}run{suffix}({key(state)}: JsonValue,",
                f"  {cancel}?: {ctype}): {'Promise<JsonObject>' if suffix else 'JsonObject'} {{",
                "  const raw = " + wrap.format(f"loadNativeAgentAddon().{members[g['run']]}(stringifyJson({self.payload(fields)}),\n"
                f"    graphStepCallback(this.stepHandlers, undefined), {cancel}{ROUTE if not suffix else ''})") + ";",
                "  return parseJson(raw) as JsonObject;", "}")

    def render(self) -> str:
        self.lines = ["", "/** Options of a workflow step node (Rust's WorkflowStepOptions); an option left undefined is not sent. */",
                      "export interface WorkflowStepOptions {", "  maxVisits?: number;", "  requiresApproval?: boolean;",
                      "  compensate?: string;", "  outputKey?: string;", "}",
                      "", "/** A '*' facade result whose members are all null names no record. */",
                      "function absentWhenNull(data: JsonObject): JsonObject | undefined {",
                      "  return Object.values(data).every((value) => value === null) ? undefined : data;", "}"]
        for cls, f in self.m.classes():
            self.cls(cls, f)
        self.graph_builder()
        self.unions()
        return "\n".join(self.lines) + "\n"

    def unions(self):
        """An opaque class per `oneOf` definition of the entry point schemas, with one static constructor per closed
        variant (as in every SDK): the constructors are the only way to build a value; Rust validates and evaluates it."""
        seen = {}
        for entry in self.m.entries.values():
            for name, definition in entry.get("request_schema", {}).get("$defs", {}).items():
                if "oneOf" in definition and name not in seen:
                    seen[name] = (definition, entry["request_schema"]["$defs"])
        for name, (definition, defs) in sorted(seen.items()):
            cname = pascal(name)
            L = ["", f"/** One of the closed variants of the Rust schema definition {json.dumps(name)}. Build it with the static constructors;",
                 " * Rust validates and evaluates it. */", f"export class {cname} {{",
                 f"  private constructor(private readonly json: JsonObject) {{}}", "",
                 "  /** The JSON value of the predicate. */", "  get value(): JsonObject {", "    return this.json;", "  }", "",
                 "  /** The JSON value, for JSON.stringify. */", "  toJSON(): JsonObject {", "    return this.json;", "  }"]
            for branch in definition["oneOf"]:
                ref = branch["$ref"].removeprefix("#/$defs/")
                variant = defs[ref]
                props, required = variant["properties"], variant.get("required", [])
                disc = next((p for p in props if p in required and isinstance(props[p].get("enum"), list)), None)
                if disc:
                    names = [(camel(v), {disc: v}) for v in props[disc]["enum"]]
                    params = [p for p in props if p != disc]
                else:
                    if len(required) != 1:
                        raise SystemExit(f"{ref}: a union variant without a discriminator needs exactly one required member")
                    names = [(camel(required[0]), {})]
                    params = list(props)
                sig, body, optional = [], [], []
                for p in params:
                    ps = props[p]
                    if ps.get("type") == "array":
                        sig.append(f"...items: {cname}[]")
                        body.append((p, "items"))
                    elif "$ref" in ps:
                        sig.append(f"{camel(p)}: {cname}")
                        body.append((p, camel(p)))
                    elif p in required:
                        sig.append(f"{camel(p)}: string")
                        body.append((p, camel(p)))
                    else:
                        sig.append(f"{camel(p)}?: JsonValue")
                        optional.append(p)
                sig.sort(key=lambda d: d.startswith("..."))
                for vname, fixed in names:
                    pairs = [(k, json.dumps(v)) for k, v in fixed.items()] + [(k, f"{v} as unknown as JsonValue") for k, v in body]
                    L += ["", f"  /** Builds the {ref} variant" + (f" ({disc}={json.dumps(next(iter(fixed.values())))})" if fixed else "") + ". */",
                          f"  static {vname}({', '.join(sig)}): {cname} {{",
                          "    const members: JsonObject = { " + ", ".join(f"{json.dumps(k)}: {v}" for k, v in pairs) + " };"]
                    L += [f"    if ({camel(p)} !== undefined) members[{json.dumps(p)}] = {camel(p)};" for p in optional]
                    L += [f"    return new {cname}(members);", "  }"]
            self.lines += L + ["}"]

    def graph_builder(self):
        """The public graph builder (Model.graph_builder): every method only records data; Rust validates and runs."""
        gb = self.m.graph_builder()
        if gb is None:
            return
        name, members, kinds, optional, required = gb
        L = ["", f"/** Assembles a workflow graph definition (the run request's graph). Every method only records data; Rust validates,",
             " * routes and runs the graph. */", f"export class {name} {{", "  private readonly graph: JsonObject = {};", "",
             "  /** An empty graph definition. */", "  constructor() {}", "",
             "  /** The assembled graph definition (a deep copy). */", "  build(): JsonObject {", "    return structuredClone(this.graph);", "  }"]
        for kind, prop, member in members:
            m = camel(member)
            if kind == "add":
                L += ["", f"  /** Appends to {prop}. */", f"  add{pascal(member)}({m}: JsonObject): this {{",
                      f"    ((this.graph[{json.dumps(prop)}] ??= []) as JsonValue[]).push({m});", "    return this;", "  }"]
            elif kind == "append":
                L += ["", f"  /** Appends values to {prop}[key]. */", f"  add{pascal(member)}(key: string, ...values: string[]): this {{",
                      f"    const map = (this.graph[{json.dumps(prop)}] ??= {{}}) as Record<string, JsonValue[]>;",
                      "    (map[key] ??= []).push(...values);", "    return this;", "  }"]
            elif kind == "set":
                L += ["", f"  /** Sets {prop}[key]. */", f"  set{pascal(member)}(key: string, value: JsonValue): this {{",
                      f"    ((this.graph[{json.dumps(prop)}] ??= {{}}) as JsonObject)[key] = value;", "    return this;", "  }"]
            else:
                L += ["", f"  /** Sets {prop}. */", f"  {m}(value: JsonValue): this {{", f"    this.graph[{json.dumps(prop)}] = value;", "    return this;", "  }"]
        for kprop, value in kinds:
            params = ", ".join(f"{camel(r)}: string" for r in required)
            fields = ", ".join([f"{json.dumps(r)}: {camel(r)}" for r in required] + [f"{json.dumps(kprop)}: {json.dumps(value)}"])
            L += ["", f"  /** Appends a {value} node (addNode sets its optional members). */",
                  f"  add{pascal(value)}({params}): this {{", f"    return this.addNode({{ {fields} }});", "  }"]
        self.lines += L + ["}"]


def render(spec) -> str:
    typescript_client.render_types(spec)  # collects the shared $defs interfaces that facade results name
    return Emitter(spec).render()
