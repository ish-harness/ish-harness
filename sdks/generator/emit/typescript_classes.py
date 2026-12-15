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
        expr = f"fill(request, {{ {', '.join(values)} }})" if values else "request"
        opts = [i for i in owner.get("constructor_fields", []) + owner.get("request_defaults", []) if self.has_key(request_type, i["key"])]
        if opts:
            expr = f"defaults({expr}, {{ {', '.join(f'{prop(i['key'])}: this.options.{camel(i['name'])}' for i in opts)} }})"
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
            fields = "".join(f"  {camel(i['name'])}?: {self.opt_ty(i['type'])};\n" for i in opt_items)
            out.append(f"/** Values the constructor of `{n}` carries and a request that leaves them unset gets. */\nexport interface {n}Options {{\n{fields}}}\n\n")
        creator = f["creator"]
        what = f["handle_kind"] or "uses the handle of " + str(f["owner_kind"])
        out.append(doc(f"The {n} class: {what}.") + f"export class {n} {{\n")
        stateless = not f["handle_kind"] and not f["uses_handle"] and not creator
        if stateless:
            assert not f["properties"], n
            out.append(f"  private readonly cell: HandleCell;\n" + ("  private engine: ToolHandler | undefined = undefined;\n" if f["host_engine"] else "") + "\n")
            out.append(f"  /** A {n} over the client: it has no handle of its own, so `close` releases nothing and `handleId` fails with Rust's `handle_closed` error. */\n"
                       f"  constructor(private readonly client: %%CLIENT%%{', private readonly options: ' + n + 'Options' if has_opts else ''}) {{\n"
                       f"    this.cell = new HandleCell(client.core, \"\", false, {lit(n)});\n  }}\n\n")
        else:
            out.append("  private constructor(\n    private readonly client: %%CLIENT%%,\n    private readonly cell: HandleCell,\n")
            out.append(f"    private readonly options: {n}Options,\n" if has_opts else "")
            out.append(f"    private readonly created: {creator['response']} | undefined,\n" if f["properties"] else "")
            out.append("    private engine: ToolHandler | undefined,\n" if f["host_engine"] else "")
            out.append("  ) {}\n\n")
        opts_param = f", options: {n}Options" if has_opts else ""
        ctor_args = lambda owned, created: (f"client, new HandleCell(client.core, {{h}}, {owned}, {lit(n)}), " + ("options, " if has_opts else "")
                                            + (created + ", " if f["properties"] else "") + ("undefined, " if f["host_engine"] else "")).rstrip(", ")
        if creator:
            rq, rs = creator["request"], creator["response"]
            hf = self.member(rs, "handle")
            optional = self.field_ty(self.T[rs], hf)[1]
            handle = "handleOf(response.handle)" if optional else "response.handle"
            made = f"new {n}({ctor_args('true', 'response').format(h=handle)})"
            default = ""
            out.append(f"  /** Creates the handle (`{creator['op']}`) and owns it. */\n  static create(client: %%CLIENT%%, request: {rq}{default}{opts_param}): {n} {{\n"
                       f"    const response = client.call({lit(creator['op'])}, request) as {rs};\n    return {made};\n  }}\n\n"
                       f"  /** The asynchronous counterpart of `create`. */\n  static async createAsync(client: %%CLIENT%%, request: {rq}{default}{opts_param}): Promise<{n}> {{\n"
                       f"    const response = (await client.callAsync({lit(creator['op'])}, request)) as {rs};\n    return {made};\n  }}\n\n")
        if f["handle_kind"]:
            out.append(f"  /** Wraps a handle the host already holds; `close` releases it. */\n  static attach(client: %%CLIENT%%, handle: string{opts_param}): {n} {{\n"
                       f"    return new {n}({ctor_args('true', 'undefined').format(h='handle')});\n  }}\n\n")
        if f["uses_handle"]:
            out.append(f"  /** Borrows a handle another class owns; `close` never releases it. */\n  static borrow(client: %%CLIENT%%, handle: string{opts_param}): {n} {{\n"
                       f"    return new {n}({ctor_args('false', 'undefined').format(h='handle')});\n  }}\n\n")
        out.append("  /** The handle this class is bound to. */\n  handleId(): string {\n    return this.cell.id();\n  }\n\n"
                   "  /** Releases the handle when this class owns it. Idempotent; later calls fail with Rust's `handle_closed` error. */\n  close(): void {\n    this.cell.close();\n  }\n\n"
                   "  /** The asynchronous counterpart of `close`. */\n  async closeAsync(): Promise<void> {\n    await this.cell.closeAsync();\n  }\n\n")
        if f["host_engine"]:
            out.append(f"  /** Installs the `{f['host_engine']}` handler the `*WithEngine` methods use when given none. */\n  withEngine(engine: ToolHandler): {n} {{\n    this.engine = engine;\n    return this;\n  }}\n\n")
        for p in f["properties"]:
            mf = self.member(creator["response"], p["field"])
            ty = self.tty(p["type"])
            read = self.access('this.created?', mf['key']) if prop(mf['key']) == mf['key'] else 'this.created?.[' + lit(mf['key']) + ']'
            shown = f"{ty} | undefined" if p["optional"] else ty
            out.append(f"  /** `{p['field']}` of the creator's answer. */\n  get {camel(p['name'])}(): {shown} {{\n"
                       f"    return {read + ' ?? undefined' if p['optional'] else f'{read} as {ty}'};\n  }}\n\n")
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
        if self.has_key(m["request"], "cancellation_token"):
            params = self.req_param(m["request"], True) + ", signal?: AbortSignal"
            return self.call_pair(m["name"], m["doc"], params, rt,
                                  f"    const response = this.client.cancellable({filled}, signal, (request) => this.client.call({lit(m['op'])}, request)) as {rs};\n",
                                  f"    const response = (await this.client.cancellableAsync({filled}, signal, (request) => this.client.callAsync({lit(m['op'])}, request))) as {rs};\n", ack, extract)
        return self.call_pair(m["name"], m["doc"], self.req_param(m["request"]), rt,
                              f"    const response = this.client.call({lit(m['op'])}, {filled}) as {rs};\n",
                              f"    const response = (await this.client.callAsync({lit(m['op'])}, {filled})) as {rs};\n", ack, extract)

    def handler_method(self, f, m, rt, extract, ack, rs, filled) -> str:
        names = [camel(h) for h in m["handlers"]]
        engine = f.get("host_engine")
        params = self.req_param(m["request"], True) + "".join(f", {camel(h)}?: ToolHandler" for h in m["handlers"]) + ", signal?: AbortSignal"
        table = ", ".join(f"{prop(h)}: {camel(h)}{' ?? this.engine' if engine == h else ''}" for h in m["handlers"])
        return self.call_pair(m["name"], m["doc"], params, rt,
                              f"    const response = this.client.withHandlers({lit(m['op'])}, {filled}, {{ {table} }}, signal) as {rs};\n",
                              f"    const response = (await this.client.withHandlersAsync({lit(m['op'])}, {filled}, {{ {table} }}, signal)) as {rs};\n", ack, extract)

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
        params = f"request: {rq}, handler: ToolHandler" + "".join(f", {camel(r)}?: ToolHandler" for r in reserved) + ", signal?: AbortSignal"
        routes = "{ " + ", ".join(f"{lit('__ish_' + r)}: {camel(r)}" for r in reserved) + " }" if reserved else "{}"
        prep = f"    const routes: Handlers = {routes};\n"
        payload = filled
        if reg_field and self.has_key(rq, reg_field):
            primary = f"request.{by}" if by and self.has_key(rq, by) else "undefined"
            payload = f"fill({filled}, {{ {prop(reg_field)}: registeredNames({primary}, routes) }})"
        completion = self.completion(c["entry"])
        return self.call_pair(c["name"], f"Runs the host callback entry point `{c['entry']}`: the request, the handler that serves every callback and the cancellation signal.", params, rt,
                              prep + f"    const response = this.client.entry({lit(completion)}, {payload}, routes, handler, signal) as {rs};\n",
                              prep + f"    const response = (await this.client.entryAsync({lit(completion)}, {payload}, routes, handler, signal)) as {rs};\n", ack, extract)

    def dynamic_method(self, f: dict, m: dict) -> str:
        rt, extract = self.result_type(m["response"], m["result"])
        ack = m["result"]["kind"] == "ack"
        rs = self.resp_ty(m["response"])
        filled = self.fills(m["request"], {}, f)
        params = f"request: {m['request']}, handlers: {{ [name: string]: ToolHandler }}, signal?: AbortSignal"
        return self.call_pair(m["name"], f"Runs `{m['op']}` with one host handler per registered name (the names `register` answered).", params, rt,
                              f"    const response = this.client.withHandlers({lit(m['op'])}, {filled}, handlers, signal) as {rs};\n",
                              f"    const response = (await this.client.withHandlersAsync({lit(m['op'])}, {filled}, handlers, signal)) as {rs};\n", ack, extract)

    def graph_methods(self, f: dict) -> str:
        g = f["graph"]
        rq, rs = g["run_request"], g["run_response"]
        vrq, vrs = g["validate_request"], g["validate_response"]
        filled = self.fills(rq, {}, f)
        vfilled = self.fills(vrq, {}, f)
        reg = self.member(rq, "registered_handlers")
        completion = self.completion(g["run_entry"])
        payload = f"fallback === undefined ? fill({filled}, {{ {prop(reg['key'])}: Object.keys(handlers) }}) : {filled}"
        return (call := self.call_pair("validate_graph", f"Validates a graph definition or a graph builder handle (`{g['validate_op']}`).", self.req_param(vrq), vrs,
                                       f"    return this.client.call({lit(g['validate_op'])}, {vfilled}) as {vrs};\n",
                                       f"    return (await this.client.callAsync({lit(g['validate_op'])}, {vfilled})) as {vrs};\n", True, "")) + \
            self.call_pair("run_graph", "Runs the graph with one step handler per node handler name, an optional fallback handler and the cancellation signal.",
                           f"request: {rq}, handlers: {{ [name: string]: ToolHandler }}, fallback?: ToolHandler, signal?: AbortSignal", rs,
                           f"    return this.client.entry({lit(completion)}, {payload}, handlers, fallback, signal) as {rs};\n",
                           f"    return (await this.client.entryAsync({lit(completion)}, {payload}, handlers, fallback, signal)) as {rs};\n", True, "")

    def facades_ts(self) -> str:
        body = "".join(self.facade_ts(f) for f in self.d["facades"].values())
        head = (BANNER + 'import type { %%CLIENT%% } from "./client.js";\nimport type { ToolHandler } from "./handlers.js";\n'
                'import { HandleCell, fill, defaults, handleOf, registeredNames, type Handlers } from "./runtime.js";\n' + self.type_imports(body) + "\n")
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
                                          f"    const response = this.client.call({lit(m['op'])}, {filled}) as {rs};\n",
                                          f"    const response = (await this.client.callAsync({lit(m['op'])}, {filled})) as {rs};\n", ack, extract))
        return (doc(c["doc"]) + f"export class {n} {{\n  /** @internal */\n  constructor(\n    private readonly client: %%CLIENT%%,\n    private readonly cell: HandleCell,\n    private readonly response: {c['response']},\n  ) {{}}\n\n  /** The typed open response, as Rust answered the open call. */\n  get opened(): {c['response']} {{\n    return this.response;\n  }}\n\n" +
                "  /** The handle of the opened object. */\n  handleId(): string {\n    return this.cell.id();\n  }\n\n"
                "  /** Releases the handle; Rust ends the host session with its closed notice. Idempotent. */\n  close(): void {\n    this.cell.close();\n  }\n\n"
                "  /** The asynchronous counterpart of `close`. */\n  async closeAsync(): Promise<void> {\n    await this.cell.closeAsync();\n  }\n\n" + "".join(methods).rstrip() + "\n}\n\n")

    def client_entry_open(self, c: dict) -> str:
        h = c["handlers"]
        names_field = self.member(c["request"], h["names_field"])
        fixed = f"    onlyNames(this.core, handlers, {json.dumps(h['fixed'])});\n" if h.get("fixed") else ""
        key = prop(names_field["key"])
        body = (f"    this.requireOpen();\n{fixed}"
                f"    const session = new Session(this.core, new Map(), tableRoute(handlers), [{lit(c['close_notice'])}]);\n"
                f"    const response = this.retain({lit(c['entry'])}, {{ ...request, {key}: namesOf(handlers, {json.dumps(h.get('unlisted', []))}) }}, session) as unknown as {c['response']};\n"
                f"    return new {c['name']}(this, new HandleCell(this.core, response.handle, true, {lit(c['name'])}), response);\n")
        n = camel(c["open"])
        return (f"  /** {c['doc']} The handlers' names are the request's `{h['names_field']}`. */\n  {n}(request: {c['request']}, handlers: {{ [name: string]: ToolHandler }}): {c['name']} {{\n{body}  }}\n\n"
                f"  /** The asynchronous counterpart of `{n}`. */\n  async {n}Async(request: {c['request']}, handlers: {{ [name: string]: ToolHandler }}): Promise<{c['name']}> {{\n    return this.{n}(request, handlers);\n  }}\n\n")

    def client_connector(self) -> str:
        c = self.d["connector"]
        n = camel(c["open"])
        return (f"  /** {c['doc']} */\n  {n}(request: {c['request']}, storage: StorageHandler, storageClose?: StorageCloseHandler): PersistenceStore {{\n"
                f"    this.requireOpen();\n    const session = new Session(this.core, new Map([[\"__ish_storage\", storage.route()]]), undefined, [{lit(c['close_notice'])}]);\n"
                f"    const response = this.retain({lit(c['entry'])}, request, session);\n"
                f"    session.onClosed = () => fireAndForget(this.core, storageClose);\n"
                f"    return PersistenceStore.attach(this, response.handle);\n  }}\n\n"
                f"  /** The asynchronous counterpart of `{n}`. */\n  async {n}Async(request: {c['request']}, storage: StorageHandler, storageClose?: StorageCloseHandler): Promise<PersistenceStore> {{\n"
                f"    return this.{n}(request, storage, storageClose);\n  }}\n\n")

    def client_agent_ts(self) -> str:
        entries = self.d["runtime"]["agent_handlers"]["entries"]
        return f'''
  /** Runs the agent (`agent.run`): the request, the handlers and the cancellation signal. */
  agentRun(request: AgentRunRequest, handlers: AgentHandlers, signal?: AbortSignal): AgentRunResponse {{
    this.requireOpen();
    const composed = composeAgent(this.call("agent.request.compose", composeInput(request, handlers)) as JsonObject, handlers);
    return this.core.runBlocking({{ ...makeCall(this.core, {lit(entries['run'])}, composed.request, composed.routes, undefined, composed.mask), routed: this.core.retainedFor(composed.request) }}, signal) as AgentRunResponse;
  }}

  /** The asynchronous counterpart of `agentRun`. */
  async agentRunAsync(request: AgentRunRequest, handlers: AgentHandlers, signal?: AbortSignal): Promise<AgentRunResponse> {{
    this.requireOpen();
    const composed = composeAgent((await this.callAsync("agent.request.compose", composeInput(request, handlers))) as JsonObject, handlers);
    return (await this.core.runAsync(makeCall(this.core, {lit(entries['run'])}, composed.request, composed.routes, undefined, composed.mask), signal)) as AgentRunResponse;
  }}

  /** Starts an agent stream (`agent.stream.open` and the run entry point); the run starts with the first pull. */
  agentStream(request: AgentRunRequest, handlers: AgentHandlers, signal?: AbortSignal): AgentStream {{
    this.requireOpen();
    const opened = this.call("agent.stream.open", {{}}) as AgentStreamOpenResponse;
    const composed = composeAgent(this.call("agent.request.compose", composeInput(request, handlers)) as JsonObject, handlers);
    return streamOf(this, opened.stream, composed, {lit(entries['run'])}, signal);
  }}

  /** The asynchronous counterpart of `agentStream`. */
  async agentStreamAsync(request: AgentRunRequest, handlers: AgentHandlers, signal?: AbortSignal): Promise<AgentStream> {{
    this.requireOpen();
    const opened = (await this.callAsync("agent.stream.open", {{}})) as AgentStreamOpenResponse;
    const composed = composeAgent((await this.callAsync("agent.request.compose", composeInput(request, handlers))) as JsonObject, handlers);
    return streamOf(this, opened.stream, composed, {lit(entries['run'])}, signal);
  }}

''' + "".join(self.client_entry_open(c) for c in self.d["entry_classes"]) + self.client_connector().rstrip() + "\n"

    def agent_ts(self) -> str:
        ah = self.d["runtime"]["agent_handlers"]
        masked = [f for f in ah["fields"] if f.get("mask")]
        table = ",\n".join(f"  [{lit(camel(f['name']))}, {lit(f['callback'])}, {f['mask']}]" for f in masked)
        classes = "".join(self.entry_class_ts(c) for c in self.d["entry_classes"])
        per = next(f for f in ah["fields"] if f["name"] == "host_persistence")
        lists = [f for f in ah["fields"] if f.get("list")]
        offsets, seen = {}, []
        for f in lists:
            offsets[f["name"]] = " + ".join(f"{camel(g['name'])}.length" for g in seen) or "0"
            seen.append(f)
        prims = ", ".join(f"...primitives({lit(f['fact'])}, handlers.{camel(f['name'])})" for f in lists)
        list_decls = "\n".join(f"  const {camel(f['name'])} = listOf(handlers.{camel(f['name'])});" for f in lists)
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
import {{ Core, HandleCell, NativeToken, decode, drain, fill, openEnvelope, selectedRoute, spawn, StreamPump, type Call, type Handlers, type JsonObject, type Routable, makeCall }} from "./runtime.js";

/** One primitive the host reports to `agent.request.compose`. */
interface Primitive {{ kind: string; name: string | undefined; has_executor: boolean; descriptor: unknown }}

const listOf = <T>(list: T[] = []): T[] => list;
const orNothing = <T>(list: T[]): T[] | undefined => (list.length > 0 ? list : undefined);

function primitives(kind: string, list: {{ descriptor: {{ name?: string | null }} }}[] = []): Primitive[] {{
  return list.map((item): Primitive => ({{ kind, name: item.descriptor.name ?? undefined, has_executor: true, descriptor: item.descriptor }}));
}}

function hostModels(request: AgentRunRequest, handlers: AgentHandlers): JsonObject[] {{
  const given = [["model_provider", handlers.model], ["draft_model_provider", handlers.draftModel]].filter(([, handler]) => handler !== undefined);
  return given.map(([field]) => ({{ field, host_provider: true, config: request.model !== undefined }}));
}}

/** @internal The request `agent.request.compose` is given: the request and the host facts (the primitives, the persistence hooks, the host models). */
export function composeInput(request: AgentRunRequest, handlers: AgentHandlers): JsonObject {{
  const models = hostModels(request, handlers);
  const host = {{
    primitives: [@@PRIMS@@],
    persistence_hooks: orNothing(Object.keys(handlers.{camel(per['name'])} ?? {{}})),
    model_arguments: orNothing(models),
    model_provider_options: orNothing(models) && request.model,
  }};
  return {{ request, host }};
}}

/** @internal The handlers of a composed run: Rust's answer names the order of the primitives; the table is built by zipping it with what was sent. */
export interface Composed {{ request: JsonObject; routes: Handlers; mask: number }}

const CALLBACKS: [string, string, number][] = [
{table},
];

function byName(order: string[], handlers: {{ handler: ToolHandler }}[], offset: number): Handlers {{
  return Object.fromEntries(handlers.flatMap((h, index) => (order[offset + index] === undefined ? [] : [[order[offset + index], h.handler]])));
}}

function reserved(name: string, routes: Handlers | undefined, field: string, subject: string): Handlers {{
  return routes === undefined || Object.keys(routes).length === 0 ? {{}} : {{ [name]: {{ route: () => selectedRoute(routes, field, subject) }} }};
}}

/** @internal The call Rust's composed request describes: its request, the handlers it serves by callback name and the callback kinds it announces. */
export function composeAgent(composed: JsonObject, handlers: AgentHandlers): Composed {{
  const order = listOf(composed["primitive_order"] as unknown[]).map(String);
@@LISTS@@
  const given = CALLBACKS.filter(([field]) => (handlers as unknown as Record<string, unknown>)[field] !== undefined);
  const routes: Handlers = {{
@@ROUTES@@
    ...reserved({lit(per['callback'])}, handlers.{camel(per['name'])}, {lit(per['select'])}, "host_persistence"),
    ...Object.fromEntries(given.map(([field, callback]) => [callback, (handlers as unknown as Record<string, Routable>)[field]])),
  }};
  return {{ request: composed["request"] as JsonObject, routes, mask: given.reduce((mask, [, , bit]) => mask | bit, 0) }};
}}

/** One Rust pull stream of an agent run: synchronous iteration, asynchronous iteration, `result` and `close`. */
export class AgentStream {{
  private readonly cell: HandleCell;
  private token: NativeToken | undefined;
  private pumped: StreamPump | undefined;
  private run: Promise<string> | undefined;
  private ended = false;

  /** @internal */
  constructor(private readonly client: %%CLIENT%%, id: string, private readonly call: Call, private readonly signal: AbortSignal | undefined) {{
    this.cell = new HandleCell(client.core, id, true, "", "stream");
  }}

  private start(): bigint {{
    this.token ??= new NativeToken(this.client.core.native, this.signal);
    return this.token.id;
  }}

  private finish(envelope: string): undefined {{
    this.ended = true;
    this.token?.release();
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

  private advance(response: {{ event?: unknown }}): unknown {{
    return response.event ?? this.finishAsync();
  }}

  private finishAsync(): undefined {{
    this.ended = true;
    return undefined;
  }}

  private pull(): unknown {{
    this.cell.id();
    if (this.ended) return undefined;
    return this.run === undefined ? this.pullPumped() : this.advance(this.client.call("agent.stream.advance", {{ stream: this.cell.id() }}) as {{ event?: unknown }});
  }}

  private pullPumped(): unknown {{
    this.client.requireOpen();
    const pumped = (this.pumped ??= new StreamPump(this.client.core, this.call, this.start()));
    const response = pumped.take("agent.stream.advance", {{ stream: this.cell.id() }}, "event") as {{ event?: unknown }};
    return response.event ?? this.finishPumped(pumped);
  }}

  private direct(): boolean {{
    return this.ended || this.pumped !== undefined;
  }}

  private launch(): void {{
    this.run ??= spawn(this.client.core, this.call, this.start());
    this.run.catch(() => undefined);
  }}

  private async pullAsync(): Promise<unknown> {{
    this.cell.id();
    if (this.direct()) return this.pull();
    this.launch();
    const response = (await this.client.callAsync("agent.stream.advance", {{ stream: this.cell.id() }})) as {{ event?: unknown }};
    return response.event ?? (await this.settled());
  }}

  private async settled(): Promise<undefined> {{
    this.ended = true;
    this.token?.release();
    openEnvelope((await this.run) as string, this.call.session);
    return undefined;
  }}

  /** Takes the next event (`agent.stream.advance`); the first call starts the run. undefined at the end. */
  next(): {stream_event} | undefined {{
    return this.pull() as {stream_event} | undefined;
  }}

  /** The asynchronous counterpart of `next`. */
  async nextAsync(): Promise<{stream_event} | undefined> {{
    return (await this.pullAsync()) as {stream_event} | undefined;
  }}

  /** Adds `n` to the stream's outstanding demand (`agent.stream.demand`). */
  request(n: number): AgentStreamDemandResponse {{
    return this.client.call("agent.stream.demand", {{ stream: this.cell.id(), n }}) as AgentStreamDemandResponse;
  }}

  /** The asynchronous counterpart of `request`. */
  async requestAsync(n: number): Promise<AgentStreamDemandResponse> {{
    return (await this.client.callAsync("agent.stream.demand", {{ stream: this.cell.id(), n }})) as AgentStreamDemandResponse;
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
    const response = this.client.call("agent.stream.result", {{ stream: this.cell.id() }}) as {{ result?: AgentRunResponse | null }};
    return response.result ?? undefined;
  }}

  /** The asynchronous counterpart of `result`. */
  async resultAsync(): Promise<AgentRunResponse | undefined> {{
    const response = (await this.client.callAsync("agent.stream.result", {{ stream: this.cell.id() }})) as {{ result?: AgentRunResponse | null }};
    return response.result ?? undefined;
  }}

  /** Stops the stream early and releases it (`agent.stream.close`, `handle.close`). Idempotent. */
  close(): void {{
    this.cell.closed() || this.client.call("agent.stream.close", {{ stream: this.cell.id() }});
    this.pumped?.release();
    this.pumped = undefined;
    this.ended = true;
    this.token?.release();
    this.cell.close();
  }}

  /** The asynchronous counterpart of `close`. */
  async closeAsync(): Promise<void> {{
    this.cell.closed() || (await this.client.callAsync("agent.stream.close", {{ stream: this.cell.id() }}));
    this.pumped?.release();
    this.pumped = undefined;
    this.token?.release();
    await this.cell.closeAsync();
  }}
}}

/** @internal A stream over the composed run: it starts with the first pull. */
export function streamOf(client: %%CLIENT%%, id: string, composed: Composed, entry: string, signal: AbortSignal | undefined): AgentStream {{
  const call = {{ ...makeCall(client.core, entry, {{ ...composed.request, stream_handle: id }}, composed.routes, undefined, composed.mask, true), routed: client.core.retainedFor(composed.request) }};
  return new AgentStream(client, id, call, signal);
}}

{classes.rstrip()}
'''
        text = text.replace("@@PRIMS@@", prims).replace("@@LISTS@@", list_decls).replace("@@ROUTES@@", routes_text)
        return text.replace("\n/** One primitive", "\n" + self.type_imports(text) + "\n/** One primitive", 1)
