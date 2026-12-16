"""TypeScript emission of the classes: facades, entry classes, the agent entry points and the stream."""

from __future__ import annotations

import json

from typescript_util import BANNER, camel, doc, lit, param, pascal, prop


class ClassesMixin:
    # ---- shared pieces ----
    def has_key(self, struct: str | None, key: str) -> bool:
        return bool(struct) and any(f["key"] == key for f in self.T[struct]["fields"])

    def member(self, struct: str, key: str) -> dict:
        return next(f for f in self.T[struct]["fields"] if f["key"] == key)

    def access(self, expr: str, key: str) -> str:
        return f"{expr}.{key}" if prop(key) == key else f"{expr}[{lit(key)}]"

    def result_type(self, resp: str | None, result: dict) -> tuple[str, str]:
        """(TypeScript return type, expression turning `response` into it); the expression is empty for an acknowledgement."""
        if result["kind"] == "ack":
            return "void", ""
        if result["kind"] == "whole":
            return self.resp_ty(resp), "response"
        f = self.member(resp, result["field"])
        ty, optional = self.field_ty(self.T[resp], f)
        return (f"{ty} | undefined" if optional else ty), self.access("response", f["key"])

    def opt_ty(self, t: dict) -> str:
        """Type a facade options member keeps a value in: an enum is kept as its text (any string is valid)."""
        if t["k"] == "type" and self.T[t["name"]]["kind"] == "enum":
            return "string"
        return self.tty(t)

    def fills(self, request_type: str | None, fixed: dict, owner: dict) -> str:
        """The expression of the request with its handle, the fixed members and the constructor values filled in."""
        if request_type is None:
            return "request"
        values = []
        if owner.get("handle_field") and self.has_key(request_type, owner["handle_field"]):
            values.append(f"{prop(self.member(request_type, owner['handle_field'])['key'])}: this.cell.id()")
        for key, value in fixed.items():
            self.member(request_type, key)
            values.append(f"{prop(key)}: {lit(value)}")
        opts = [i for i in owner.get("constructor_fields", []) + owner.get("request_defaults", []) if self.has_key(request_type, i["key"])]
        if not values and not opts:
            return "request"
        base = f"{{ {', '.join(f'{prop(i['key'])}: this.options.{prop(i['name'])}' for i in opts)} }}" if opts else "null"
        pinned = f"{{ {', '.join(values)} }}" if values else "null"
        expr = f"layer(request, {base}, {pinned})"
        return expr

    def req_param(self, rq: str | None, later_required: bool = False) -> str:
        default = ""
        return f"request: {rq or 'unknown'}{default}"

    # ---- facades ----
    def facade_ts(self, f: dict) -> str:
        n = f["name"]
        has_opts = bool(f["constructor_fields"] or f["request_defaults"])
        opt_items = f["constructor_fields"] + f["request_defaults"]
        out = []
        if has_opts:
            fields = "".join(f"  {prop(i['name'])}?: {self.opt_ty(i['type'])};\n" for i in opt_items)
            out.append(f"/** Values the constructor of `{n}` carries and a request that leaves them unset gets. */\nexport interface {n}Options {{\n{fields}}}\n\n")
        creator = f["creator"]
        what = f["handle_kind"] or "uses the handle of " + str(f["owner_kind"])
        out.append(doc(f"The {n} class: {what}.") + f"export class {n} {{\n")
        stateless = not f["handle_kind"] and not f["uses_handle"] and not creator
        if stateless:
            assert not f["properties"], n
            out.append(f"  private readonly cell: HandleCell;\n" + ("  private engine: ToolHandler | undefined = undefined;\n" if f["host_engine"] else "") + "\n")
            out.append(f"  /** A {n} over the client: it has no handle of its own, so `close` releases nothing and `handleId` fails with Rust's `handle_closed` error after `close`. */\n"
                       f"  constructor(private readonly client: %%CLIENT%%{', private readonly options: ' + n + 'Options' if has_opts else ''}) {{\n"
                       f"    this.cell = new HandleCell(coreOf(client), \"\", false, {lit(n)});\n  }}\n\n")
        else:
            out.append("  private constructor(\n    private readonly client: %%CLIENT%%,\n    private readonly cell: HandleCell,\n")
            out.append(f"    private readonly options: {n}Options,\n" if has_opts else "")
            out.append(f"    private readonly created: {creator['response']} | undefined,\n" if f["properties"] else "")
            out.append("    private engine: ToolHandler | undefined,\n" if f["host_engine"] else "")
            out.append("  ) {}\n\n")
        opts_param = f", options: {n}Options" if has_opts else ""
        ctor_args = lambda owned, created: (f"client, new HandleCell(coreOf(client), {{h}}, {owned}, {lit(n)}), " + ("options, " if has_opts else "")
                                            + (created + ", " if f["properties"] else "") + ("undefined, " if f["host_engine"] else "")).rstrip(", ")
        if creator:
            rq, rs = creator["request"], creator["response"]
            hf = self.member(rs, "handle")
            optional = self.field_ty(self.T[rs], hf)[1]
            handle = "handleOf(response.handle)" if optional else "response.handle"
            made = f"new {n}({ctor_args('true', 'response').format(h=handle)})"
            default = ""
            out.append(f"  /** Creates the handle (`{creator['op']}`) and owns it. */\n  static create(client: %%CLIENT%%, request: {rq}{default}{opts_param}): {n} {{\n"
                       f"    const response = clientCall(client, {lit(creator['op'])}, request) as {rs};\n    return {made};\n  }}\n\n"
                       f"  /** The asynchronous counterpart of `create`. */\n  static async createAsync(client: %%CLIENT%%, request: {rq}{default}{opts_param}): Promise<{n}> {{\n"
                       f"    const response = (await clientCallAsync(client, {lit(creator['op'])}, request)) as {rs};\n    return {made};\n  }}\n\n")
        if f["handle_kind"]:
            out.append(f"  /** Wraps a handle the host already holds; `close` releases it. */\n  static attach(client: %%CLIENT%%, handle: string{opts_param}): {n} {{\n"
                       f"    return new {n}({ctor_args('true', 'undefined').format(h='handle')});\n  }}\n\n")
        if f["uses_handle"]:
            out.append(f"  /** Borrows a handle another class owns; `close` never releases it. */\n  static borrow(client: %%CLIENT%%, handle: string{opts_param}): {n} {{\n"
                       f"    return new {n}({ctor_args('false', 'undefined').format(h='handle')});\n  }}\n\n")
        out.append("  /** The handle this class is bound to. */\n  handleId(): string {\n    return this.cell.id();\n  }\n\n"
                   "  /** Releases the handle when this class owns it. Idempotent; later calls fail with Rust's `handle_closed` error. */\n  close(): void {\n    this.cell.close();\n  }\n\n"
                   "  /** The asynchronous counterpart of `close`. */\n  async closeAsync(): Promise<void> {\n    await this.cell.closeAsync();\n  }\n\n"
                   "  /** Disposes the handle synchronously. */\n  [Symbol.dispose](): void {\n    this.close();\n  }\n\n"
                   "  /** Disposes the handle asynchronously. */\n  async [Symbol.asyncDispose](): Promise<void> {\n    await this.closeAsync();\n  }\n\n")
        if f["host_engine"]:
            out.append(f"  /** Installs the `{f['host_engine']}` handler the `*WithEngine` methods use when given none. */\n  withEngine(engine: ToolHandler): {n} {{\n    this.engine = engine;\n    return this;\n  }}\n\n")
        for p in f["properties"]:
            mf = self.member(creator["response"], p["field"])
            ty = self.tty(p["type"])
            read = self.access('this.created', mf['key']) if prop(mf['key']) == mf['key'] else 'this.created[' + lit(mf['key']) + ']'
            shown = f"{ty} | undefined"  # every property is optional in every SDK: the creator's answer has only optional members
            body_p = f"    return this.created === undefined ? undefined : ({read} ?? undefined);\n"
            out.append(f"  /** `{p['field']}` of the creator's answer. */\n  {camel(p['name'])}(): {shown} {{\n{body_p}  }}\n\n")
        for m in f["methods"]:
            out.append(self.facade_method(f, m))
        for c in f["callback_methods"]:
            out.append(self.callback_method(f, c))
        for m in f["dynamic_handler_methods"]:
            out.append(self.dynamic_method(f, m))
        if f["graph"]:
            out.append(self.graph_methods(f))
        out[-1] = out[-1].rstrip() + "\n}\n\n"
        return "".join(out)

    def tail(self, ack: bool, extract: str) -> str:
        return "" if ack else f"    return {extract};\n"

    def call_pair(self, name: str, doc_text: str, params: str, rt: str, body_sync: str, body_async: str, ack: bool, extract: str) -> str:
        n = camel(name)
        ret = "" if ack else f"    return {extract};\n"
        return (doc(doc_text, "  ") + f"  {n}({params}): {rt} {{\n{body_sync}{ret}  }}\n\n"
                + f"  /** The asynchronous counterpart of `{n}`. */\n  async {n}Async({params}): Promise<{rt}> {{\n{body_async}{ret}  }}\n\n")

    def facade_method(self, f: dict, m: dict) -> str:
        rt, extract = self.result_type(m["response"], m["result"])
        ack = m["result"]["kind"] == "ack"
        rs = self.resp_ty(m["response"])
        filled = self.fills(m["request"], m["fixed"], f)
        if m["handlers"]:
            return self.handler_method(f, m, rt, extract, ack, rs, filled)
        param, arg = (", cancellation?: Cancellation", ", cancellation") if m["cancellable"] else ("", "")
        return self.call_pair(m["name"], m["doc"], self.req_param(m["request"]) + param, rt,
                              f"    const response = clientCall(this.client, {lit(m['op'])}, {filled}{arg}) as {rs};\n",
                              f"    const response = (await clientCallAsync(this.client, {lit(m['op'])}, {filled}{arg})) as {rs};\n", ack, extract)

    def handler_method(self, f, m, rt, extract, ack, rs, filled) -> str:
        names = [camel(h) for h in m["handlers"]]
        engine = f.get("host_engine")
        params = self.req_param(m["request"], True) + "".join(f", {camel(h)}?: ToolHandler" for h in m["handlers"]) + ", cancellation?: Cancellation"
        table = ", ".join(f"{prop(h)}: {camel(h)}{' ?? this.engine' if engine == h else ''}" for h in m["handlers"])
        return self.call_pair(m["name"], m["doc"], params, rt,
                              f"    const response = clientWithHandlers(this.client, {lit(m['op'])}, {filled}, {{ {table} }}, cancellation) as {rs};\n",
                              f"    const response = (await clientWithHandlersAsync(this.client, {lit(m['op'])}, {filled}, {{ {table} }}, cancellation)) as {rs};\n", ack, extract)

    def completion(self, entry_name: str) -> str:
        entry = self.d["entries"][entry_name.removeprefix("ish_ffi_")]
        return entry["completion_entry"] or entry_name + "_completion"

    def callback_method(self, f: dict, c: dict) -> str:
        rq = c["request"]
        rt, extract = self.result_type(c["response"], c["result"])
        ack = c["result"]["kind"] == "ack"
        rs = self.resp_ty(c["response"])
        filled = self.fills(rq, {}, f)
        entry = self.d["entries"][c["entry"].removeprefix("ish_ffi_")]
        by = (entry["dispatch"] or {}).get("by")
        reg_field = (entry["dispatch"] or {}).get("registered_field")
        reserved = [r.removeprefix("__ish_") for r in c["reserved"]]
        params = f"request: {rq}, handler: ToolHandler" + "".join(f", {camel(r)}?: ToolHandler" for r in reserved) + ", cancellation?: Cancellation"
        routes = "{ " + ", ".join(f"{lit('__ish_' + r)}: {camel(r)}" for r in reserved) + " }" if reserved else "{}"
        prep = f"    const routes: Handlers = {routes};\n"
        payload = filled
        if reg_field and self.has_key(rq, reg_field):
            primary = f"request.{by}" if by and self.has_key(rq, by) else "undefined"
            payload = f"withMember({filled}, {json.dumps(reg_field)}, registeredNames({primary}, routes))"
        completion = self.completion(c["entry"])
        return self.call_pair(c["name"], f"Runs the host callback entry point `{c['entry']}`: the request, the handler that serves every callback and the cancellation token.", params, rt,
                              prep + f"    const response = clientEntry(this.client, {lit(completion)}, {payload}, routes, handler, cancellation) as {rs};\n",
                              prep + f"    const response = (await clientEntryAsync(this.client, {lit(completion)}, {payload}, routes, handler, cancellation)) as {rs};\n", ack, extract)

    def dynamic_method(self, f: dict, m: dict) -> str:
        rt, extract = self.result_type(m["response"], m["result"])
        ack = m["result"]["kind"] == "ack"
        rs = self.resp_ty(m["response"])
        filled = self.fills(m["request"], {}, f)
        params = f"request: {m['request']}, handlers: {{ [name: string]: ToolHandler }}, cancellation?: Cancellation"
        return self.call_pair(m["name"], f"Runs `{m['op']}` with one host handler per registered name (the names `register` answered).", params, rt,
                              f"    const response = clientWithHandlers(this.client, {lit(m['op'])}, {filled}, handlers, cancellation) as {rs};\n",
                              f"    const response = (await clientWithHandlersAsync(this.client, {lit(m['op'])}, {filled}, handlers, cancellation)) as {rs};\n", ack, extract)

    def graph_methods(self, f: dict) -> str:
        g = f["graph"]
        rq, rs = g["run_request"], g["run_response"]
        vrq, vrs = g["validate_request"], g["validate_response"]
        filled = self.fills(rq, {}, f)
        vfilled = self.fills(vrq, {}, f)
        reg = self.member(rq, "registered_handlers")
        completion = self.completion(g["run_entry"])
        payload = f"fallback === undefined ? withMember({filled}, {json.dumps(reg['key'])}, Object.keys(handlers)) : {filled}"
        return (call := self.call_pair("validate_graph", f"Validates a graph definition or a graph builder handle (`{g['validate_op']}`).", self.req_param(vrq), vrs,
                                       f"    return clientCall(this.client, {lit(g['validate_op'])}, {vfilled}) as {vrs};\n",
                                       f"    return (await clientCallAsync(this.client, {lit(g['validate_op'])}, {vfilled})) as {vrs};\n", True, "")) + \
            self.call_pair("run_graph", "Runs the graph with one step handler per node handler name, an optional fallback handler and the cancellation token.",
                           f"request: {rq}, handlers: {{ [name: string]: ToolHandler }}, fallback?: ToolHandler, cancellation?: Cancellation", rs,
                           f"    return clientEntry(this.client, {lit(completion)}, {payload}, handlers, fallback, cancellation) as {rs};\n",
                           f"    return (await clientEntryAsync(this.client, {lit(completion)}, {payload}, handlers, fallback, cancellation)) as {rs};\n", True, "")

    def facades_ts(self) -> str:
        body = "".join(self.facade_ts(f) for f in self.d["facades"].values())
        head = (BANNER + 'import type { %%CLIENT%% } from "./client.js";\nimport type { ToolHandler } from "./handlers.js";\n'
                'import { Cancellation, HandleCell, coreOf, requireState, clientCall, clientCallAsync, clientWithHandlers, clientWithHandlersAsync, clientEntry, clientEntryAsync, layer, withMember, handleOf, registeredNames, type Handlers } from "./runtime.js";\n' + self.type_imports(body) + "\n")
        return head + body

    def type_imports(self, text: str) -> str:
        """`import type { ... } from "./types.js"` of exactly the schema types a module's text names (outside strings and comments)."""
        import re
        code = re.sub(r"/\*.*?\*/|//[^\n]*", "", text, flags=re.S)
        code = re.sub(r'"(?:[^"\\\n]|\\.)*"|`(?:[^`\\]|\\.)*`', '""', code)
        used = sorted({w for w in re.findall(r"(?<![\w.])[A-Z][A-Za-z0-9]*", code) if w in self.T})
        return "import type { " + ", ".join(used) + ' } from "./types.js";\n' if used else ""

    # ---- entry classes (fleet, HTTP server), the persistence connector and the agent entry points ----
    def entry_class_ts(self, c: dict) -> str:
        n = c["name"]
        owner = {"handle_field": "handle", "constructor_fields": [], "request_defaults": []}
        methods = []
        for m in c["methods"]:
            rt, extract = self.result_type(m["response"], m["result"])
            ack = m["result"]["kind"] == "ack"
            rs = self.resp_ty(m["response"])
            filled = self.fills(m["request"], {}, owner)
            methods.append(self.call_pair(m["name"], m["doc"], self.req_param(m["request"]), rt,
                                          f"    const response = clientCall(this.client, {lit(m['op'])}, {filled}) as {rs};\n",
                                          f"    const response = (await clientCallAsync(this.client, {lit(m['op'])}, {filled})) as {rs};\n", ack, extract))
        return (doc(c["doc"]) + f"export class {n} {{\n  private constructor(\n    private readonly client: %%CLIENT%%,\n    private readonly cell: HandleCell,\n    private readonly response: {c['response']},\n  ) {{}}\n\n  /** The typed open response, as Rust answered the open call. */\n  opened(): {c['response']} {{\n    return this.response;\n  }}\n\n" +
                "  /** The handle of the opened object. */\n  handleId(): string {\n    return this.cell.id();\n  }\n\n"
                "  /** Releases the handle; Rust ends the host session with its closed notice. Idempotent. */\n  close(): void {\n    this.cell.close();\n  }\n\n"
                "  /** The asynchronous counterpart of `close`. */\n  async closeAsync(): Promise<void> {\n    await this.cell.closeAsync();\n  }\n\n"
                "  /** Disposes the handle synchronously. */\n  [Symbol.dispose](): void {\n    this.close();\n  }\n\n"
                "  /** Disposes the handle asynchronously. */\n  async [Symbol.asyncDispose](): Promise<void> {\n    await this.closeAsync();\n  }\n\n" + "".join(methods).rstrip() + "\n}\n\n")

    def client_entry_open(self, c: dict) -> str:
        h = c["handlers"]
        names_field = self.member(c["request"], h["names_field"])
        key = prop(names_field["key"])
        body = (f"    coreOf(this).requireOpen();\n"
                f"    const session = new Session(coreOf(this), new Map(), tableRoute(handlers), [{lit(c['close_notice'])}]);\n"
                f"    const response = clientRetain(this, {lit(c['entry'])}, withMember(request, {json.dumps(key)}, namesOf(handlers)), session) as unknown as {c['response']};\n"
                f"    return construct<{c['name']}>({c['name']}, this, new HandleCell(coreOf(this), handleOf(response.handle), true, {lit(c['name'])}), response);\n")
        n = camel(c["open"])
        return (f"  /** {c['doc']} The handlers' names are the request's `{h['names_field']}`. */\n  {n}(request: {c['request']}, handlers: {{ [name: string]: ToolHandler }}): {c['name']} {{\n{body}  }}\n\n"
                f"  /** The asynchronous counterpart of `{n}`. */\n  async {n}Async(request: {c['request']}, handlers: {{ [name: string]: ToolHandler }}): Promise<{c['name']}> {{\n    return offload(() => this.{n}(request, handlers));\n  }}\n\n")

    def client_connector(self) -> str:
        c = self.d["connector"]
        n = camel(c["open"])
        return (f"  /** {c['doc']} */\n  {n}(request: {c['request']}, storage: StorageHandler, storageClose?: StorageCloseHandler): PersistenceStore {{\n"
                f"    const core = coreOf(this);\n    core.requireOpen();\n"
                f"    const session = new Session(core, new Map([[\"__ish_storage\", routeOf(storage)]]), undefined, [{lit(c['close_notice'])}]);\n"
                f"    const response = clientRetain(this, {lit(c['entry'])}, request, session);\n"
                f"    const onClosed = session.onClosed;\n"
                f"    session.onClosed = () => {{\n      onClosed?.();\n      fireAndForget(core, storageClose);\n    }};\n"
                f"    return PersistenceStore.attach(this, handleOf(response.handle));\n  }}\n\n"
                f"  /** The asynchronous counterpart of `{n}`. */\n  async {n}Async(request: {c['request']}, storage: StorageHandler, storageClose?: StorageCloseHandler): Promise<PersistenceStore> {{\n"
                f"    return offload(() => this.{n}(request, storage, storageClose));\n  }}\n\n")

    def client_agent_ts(self) -> str:
        entries = self.d["runtime"]["agent_handlers"]["entries"]
        return f'''
  /** Runs the agent (`agent.run`): the request, the handlers and the cancellation token. */
  agentRun(request: AgentRunRequest, handlers: AgentHandlers, cancellation?: Cancellation): AgentRunResponse {{
    const core = coreOf(this);
    core.requireOpen();
    const composed = composeAgent(clientCall(this, "agent.request.compose", composeInput(request, handlers)) as JsonObject, handlers);
    return decodeShape(core.runBlocking(makeCall(core, {lit(entries['run'])}, composed.request, composed.routes, undefined, composed.mask, false), cancellation), ["s", "AgentRunResponse"]) as AgentRunResponse;
  }}

  /** The asynchronous counterpart of `agentRun`. */
  async agentRunAsync(request: AgentRunRequest, handlers: AgentHandlers, cancellation?: Cancellation): Promise<AgentRunResponse> {{
    const core = coreOf(this);
    core.requireOpen();
    const composed = composeAgent((await clientCallAsync(this, "agent.request.compose", composeInput(request, handlers))) as JsonObject, handlers);
    return decodeShape(await core.runAsync(makeCall(core, {lit(entries['run'])}, composed.request, composed.routes, undefined, composed.mask, false), cancellation), ["s", "AgentRunResponse"]) as AgentRunResponse;
  }}

  /** Starts an agent stream (`agent.stream.open` and the run entry point); Rust holds the model call until the first pull. */
  agentStream(request: AgentRunRequest, handlers: AgentHandlers, cancellation?: Cancellation): AgentStream {{
    coreOf(this).requireOpen();
    const opened = clientCall(this, "agent.stream.open", {{}}) as AgentStreamOpenResponse;
    const composed = composeAgent(clientCall(this, "agent.request.compose", composeInput(request, handlers)) as JsonObject, handlers);
    return streamOf(this, handleOf(opened.stream), composed, {lit(entries['run'])}, cancellation);
  }}

  /** The asynchronous counterpart of `agentStream`. */
  async agentStreamAsync(request: AgentRunRequest, handlers: AgentHandlers, cancellation?: Cancellation): Promise<AgentStream> {{
    coreOf(this).requireOpen();
    const opened = (await clientCallAsync(this, "agent.stream.open", {{}})) as AgentStreamOpenResponse;
    const composed = composeAgent((await clientCallAsync(this, "agent.request.compose", composeInput(request, handlers))) as JsonObject, handlers);
    return streamOfAsync(this, handleOf(opened.stream), composed, {lit(entries['run'])}, cancellation);
  }}

''' + "".join(self.client_entry_open(c) for c in self.d["entry_classes"]) + self.client_connector().rstrip() + "\n"

    def agent_ts(self) -> str:
        ah = self.d["runtime"]["agent_handlers"]
        masked = [f for f in ah["fields"] if f.get("mask")]
        table = ",\n".join(f"  [{lit(f['name'])}, {lit(f['callback'])}, {f['mask']}]" for f in masked)
        classes = "".join(self.entry_class_ts(c) for c in self.d["entry_classes"])
        per = next(f for f in ah["fields"] if f["name"] == "host_persistence")
        lists = [f for f in ah["fields"] if f.get("list")]
        offsets, seen = {}, []
        for f in lists:
            offsets[f["name"]] = " + ".join(f"{camel(g['name'])}.length" for g in seen) or "0"
            seen.append(f)
        prims = ", ".join(f"...primitives({lit(f['fact'])}, listOf(handlers.{f['name']}))" for f in lists)
        list_decls = "\n".join(f"  const {camel(f['name'])} = listOf(handlers.{f['name']});" for f in lists)
        route_lines = []
        for f in lists:
            by = f"byName(order, {camel(f['name'])}, {offsets[f['name']]})"
            if f.get("callback"):
                route_lines.append(f"    ...reserved({lit(f['callback'])}, {by}, {lit(f['select'])}, {lit(f['select'].removesuffix('_name'))}),")
            else:
                route_lines.append(f"    ...{by},")
        routes_text = "\n".join(route_lines)
        stream_event = self.tty(self.member("AgentStreamAdvanceResponse", "event")["type"])
        text = BANNER + f'''import type {{ %%CLIENT%% }} from "./client.js";
import type {{ AgentHandlers, ToolHandler }} from "./handlers.js";
import {{ Cancellation, HandleCell, tokenIdOf, construct, coreOf, listOf, tableOf, clientCall, clientCallAsync, decode, drain, layer, withMember, openEnvelope, selectedRoute, routed, spawn, StreamPump, type Id, type Call, type Handlers, type JsonObject, type Routable, makeCall }} from "./runtime.js";

/** One primitive the host reports to `agent.request.compose`. */
interface Primitive {{ kind: string; name: string | undefined; has_executor: boolean; descriptor: unknown }}

function primitives(kind: string, list: {{ descriptor?: {{ name?: string | null }}; handler?: ToolHandler }}[]): Primitive[] {{
  return list.map((item): Primitive => ({{ kind, name: item.descriptor?.name ?? undefined, has_executor: item.handler !== undefined, descriptor: item.descriptor }}));
}}

function hostModels(handlers: AgentHandlers): JsonObject[] {{
  const given = [["model_provider", handlers.model], ["draft_model_provider", handlers.draft_model]].filter(([, handler]) => handler !== undefined);
  return given.map(([field]) => ({{ field, host_provider: true }}));
}}

/** The request `agent.request.compose` is given: the request and the host facts (the primitives, the persistence hooks, the host models). */
export function composeInput(request: AgentRunRequest, handlers: AgentHandlers): JsonObject {{
  const models = hostModels(handlers);
  const host = {{
    primitives: [@@PRIMS@@],
    persistence_hooks: Object.keys(tableOf(handlers.{per['name']})),
    model_arguments: models,
    model_provider_options: request.model,
  }};
  return {{ request, host }};
}}

/** The handlers of a composed run: Rust's answer names the order of the primitives; the table is built by zipping it with what was sent. */
export interface Composed {{ request: JsonObject; routes: Handlers; mask: number }}

const CALLBACKS: [string, string, number][] = [
{table},
];

function byName(order: string[], handlers: {{ handler?: ToolHandler }}[], offset: number): Handlers {{
  return Object.fromEntries(handlers.flatMap((h, index) => (order[offset + index] === undefined ? [] : [[order[offset + index], h.handler]])));
}}

/** The one reserved callback name that serves the handlers `routes` hold. */
function reserved(name: string, routes: Handlers, field: string, subject: string): Handlers {{
  return {{ [name]: routed(selectedRoute(routes, field, subject)) }};
}}

/** The call Rust's composed request describes: its request, the handlers it serves by callback name and the callback kinds it announces. */
export function composeAgent(composed: JsonObject, handlers: AgentHandlers): Composed {{
  const order = (composed["primitive_order"] as unknown[]).map(String);
@@LISTS@@
  const given = CALLBACKS.filter(([field]) => (handlers as unknown as Record<string, unknown>)[field] !== undefined);
  const routes: Handlers = {{
@@ROUTES@@
    ...reserved({lit(per['callback'])}, tableOf(handlers.{per['name']}), {lit(per['select'])}, "host_persistence"),
    ...Object.fromEntries(given.map(([field, callback]) => [callback, (handlers as unknown as Record<string, Routable>)[field]])),
  }};
  return {{ request: composed["request"] as JsonObject, routes, mask: given.reduce((mask, [, , bit]) => mask | bit, 0) }};
}}

/** One Rust pull stream of an agent run: synchronous iteration, asynchronous iteration, `result` and `close`. */
export class AgentStream {{
  private readonly cell: HandleCell;
  private ended = false;

  private constructor(
    private readonly client: %%CLIENT%%,
    id: string,
    private readonly call: Call,
    private pumped: StreamPump | undefined,
    private run: Promise<string> | undefined,
  ) {{
    this.cell = new HandleCell(coreOf(client), id, true, "", "stream");
  }}

  private finish(envelope: string): undefined {{
    this.ended = true;
    openEnvelope(envelope, this.call.session);
    return undefined;
  }}

  private finishPumped(pumped: StreamPump): undefined {{
    this.pumped = undefined;
    try {{
      return this.finish(pumped.finish());
    }} finally {{
      pumped.release();
    }}
  }}

  private finishAsync(): undefined {{
    this.ended = true;
    return undefined;
  }}

  private pullPumped(): unknown {{
    const response = this.pumped!.take("agent.stream.advance", {{ stream: this.cell.id() }}, "event") as {{ event?: unknown }};
    return response.event ?? this.finishPumped(this.pumped!);
  }}

  private pullDirect(): unknown {{
    const response = clientCall(this.client, "agent.stream.advance", {{ stream: this.cell.id() }}, undefined, this.call.session) as {{ event?: unknown }};
    return response.event ?? this.finishAsync();
  }}

  private pull(): unknown {{
    this.cell.id();
    return this.pumped !== undefined ? this.pullPumped() : this.pullDirect();
  }}

  private async pullAsync(): Promise<unknown> {{
    this.cell.id();
    if (this.pumped !== undefined) return this.pull();
    const response = (await clientCallAsync(this.client, "agent.stream.advance", {{ stream: this.cell.id() }}, undefined, this.call.session)) as {{ event?: unknown }};
    return response.event ?? (await this.settled());
  }}

  private async settled(): Promise<undefined> {{
    this.ended = true;
    if (this.run !== undefined) {{
      const done = this.run;
      this.run = undefined;
      openEnvelope(await done, this.call.session);
    }}
    return undefined;
  }}

  /** Takes the next event (`agent.stream.advance`); undefined at the end. */
  next(): {stream_event} | undefined {{
    return this.pull() as {stream_event} | undefined;
  }}

  /** The asynchronous counterpart of `next`. */
  async nextAsync(): Promise<{stream_event} | undefined> {{
    return (await this.pullAsync()) as {stream_event} | undefined;
  }}

  /** Adds `n` to the stream's outstanding demand (`agent.stream.demand`). */
  request(n: number): AgentStreamDemandResponse {{
    return clientCall(this.client, "agent.stream.demand", {{ stream: this.cell.id(), n }}) as AgentStreamDemandResponse;
  }}

  /** The asynchronous counterpart of `request`. */
  async requestAsync(n: number): Promise<AgentStreamDemandResponse> {{
    return (await clientCallAsync(this.client, "agent.stream.demand", {{ stream: this.cell.id(), n }})) as AgentStreamDemandResponse;
  }}

  /** The events of the run, until its end. */
  *[Symbol.iterator](): Generator<{stream_event}, void> {{
    for (let event = this.pull(); event !== undefined; event = this.pull()) yield event as {stream_event};
  }}

  /** The events of the run, until its end, without blocking the event loop. */
  async *[Symbol.asyncIterator](): AsyncGenerator<{stream_event}, void> {{
    for (let event = await this.pullAsync(); event !== undefined; event = await this.pullAsync()) yield event as {stream_event};
  }}

  /** Waits for the run and returns its response; undefined after an early stop (`agent.stream.result`). */
  result(): AgentRunResponse | undefined {{
    return this.pumped !== undefined ? this.resultPumped(this.pumped) : this.resultDirect();
  }}

  private resultPumped(pumped: StreamPump): AgentRunResponse | undefined {{
    const answered = this.takeResult(pumped).result ?? undefined;
    return answered === undefined ? undefined : this.finishedWith(pumped, answered);
  }}

  private takeResult(pumped: StreamPump): {{ result?: AgentRunResponse | null }} {{
    try {{
      return pumped.take("agent.stream.result", {{ stream: this.cell.id() }}, "result") as {{ result?: AgentRunResponse | null }};
    }} catch (error) {{
      this.pumped = undefined;
      pumped.release();
      throw error;
    }}
  }}

  private finishedWith(pumped: StreamPump, response: AgentRunResponse): AgentRunResponse {{
    this.finishPumped(pumped);
    return response;
  }}

  private resultDirect(): AgentRunResponse | undefined {{
    const response = clientCall(this.client, "agent.stream.result", {{ stream: this.cell.id() }}, undefined, this.call.session) as {{ result?: AgentRunResponse | null }};
    return response.result ?? undefined;
  }}

  /** The asynchronous counterpart of `result`. */
  async resultAsync(): Promise<AgentRunResponse | undefined> {{
    if (this.pumped !== undefined) return this.result();
    const response = (await clientCallAsync(this.client, "agent.stream.result", {{ stream: this.cell.id() }}, undefined, this.call.session)) as {{ result?: AgentRunResponse | null }};
    if (this.run !== undefined) {{
      const done = this.run;
      this.run = undefined;
      openEnvelope(await done, this.call.session);
    }}
    return response.result ?? undefined;
  }}

  /** Stops the stream early and releases it (`agent.stream.close`, `handle.close`). Idempotent. */
  close(): void {{
    try {{
      this.cell.closed() || clientCall(this.client, "agent.stream.close", {{ stream: this.cell.id() }}, undefined, this.call.session);
    }} finally {{
      this.abandon();
      this.cell.close();
    }}
  }}

  /** The asynchronous counterpart of `close`. */
  async closeAsync(): Promise<void> {{
    try {{
      this.cell.closed() || (await clientCallAsync(this.client, "agent.stream.close", {{ stream: this.cell.id() }}, undefined, this.call.session));
    }} finally {{
      this.abandon();
      await this.cell.closeAsync();
    }}
  }}

  private abandon(): void {{
    this.pumped?.release();
    this.pumped = undefined;
    this.ended = true;
  }}

  /** Disposes the stream synchronously. */
  [Symbol.dispose](): void {{
    this.close();
  }}

  /** Disposes the stream asynchronously. */
  async [Symbol.asyncDispose](): Promise<void> {{
    await this.closeAsync();
  }}
}}

/** A stream over the composed run: the run entry spawns immediately on open and Rust holds the model call until the first pull. */
export function streamOf(client: %%CLIENT%%, id: string, composed: Composed, entry: string, cancellation: Cancellation | undefined): AgentStream {{
  const core = coreOf(client);
  const call = makeCall(core, entry, withMember(composed.request, "stream_handle", id), composed.routes, undefined, composed.mask, true);
  const token = tokenIdOf(cancellation);
  call.session.callToken = token;
  return construct<AgentStream>(AgentStream, client, id, call, new StreamPump(core, call, token), undefined);
}}

/** The asynchronous stream: spawns the run on open so callbacks run on the event loop. */
export function streamOfAsync(client: %%CLIENT%%, id: string, composed: Composed, entry: string, cancellation: Cancellation | undefined): AgentStream {{
  const core = coreOf(client);
  const call = makeCall(core, entry, withMember(composed.request, "stream_handle", id), composed.routes, undefined, composed.mask, true);
  const token = tokenIdOf(cancellation);
  call.session.callToken = token;
  const run = spawn(core, call, token);
  run.catch(() => undefined);
  return construct<AgentStream>(AgentStream, client, id, call, undefined, run);
}}

{classes.rstrip()}
'''
        text = text.replace("@@PRIMS@@", prims).replace("@@LISTS@@", list_decls).replace("@@ROUTES@@", routes_text)
        return text.replace("\n/** One primitive", "\n" + self.type_imports(text) + "\n/** One primitive", 1)
