"""TypeScript emission of the Agent value and of AgentStream (part of src/classes.ts).

An `Agent` is a value: its members are the definition of a run. A run sends the agent's members, laid under the per-run options by
Rust (`agent.request.layer`), and the facts about the host's tools, subagents and callbacks to `agent.request.compose`; Rust decides
the rest (the order of the primitives, every refusal). `AgentStream` pulls events with `agent.stream.advance` and reads the result
with `agent.stream.result` (rule 6.10, 6.11)."""

from __future__ import annotations

from typescript_util import camel, doc, lit, pascal, prop


class AgentMixin:
    def agent_members(self) -> list[dict]:
        return self.d["runtime"]["agent"]["members"]

    # ---- the wire request ----
    def wire_function(self, c: dict, is_async: bool) -> str:
        """`agentWire`: the agent's members laid under the per-run options, by Rust; host members stay on the host."""
        suffix = "Async" if is_async else ""
        aw = "await " if is_async else ""
        members = [m for m in c["members"] if not m.get("host")]
        plain = ", ".join(f"[{lit(m['name'])}, {lit(m['key'])}]" for m in members if not m.get("handle"))
        handles = ", ".join(f"[{lit(m['name'])}, {lit(m['key'])}, {'true' if m['handle'].get('list') else 'false'}]" for m in members if m.get("handle"))
        # The per-run options (run and stream options beside the agent's own members), from the description.
        own_names = {m["name"] for m in c["members"]}
        per_run: dict[str, str] = {}
        for method in c.get("methods", []):
            if method["call"]["kind"] in ("agent_run", "agent_stream"):
                for m in method["options"]["members"]:
                    if m["name"] not in own_names and not m.get("host") and not m.get("handle"):
                        per_run[m["name"]] = m["key"]
        run_only = ", ".join(f"[{lit(n)}, {lit(k)}]" for n, k in per_run.items())
        over_plain = f"{plain}, {run_only}" if run_only else plain
        allowed = ", ".join(lit(n) for n in [m["name"] for m in c["members"]] + list(per_run) + ["cancellation"])
        lines = [f"  rejectUnknown(options, [{allowed}]);\n", f"  setGiven(own, agent, [{plain}]);\n", f"  setGiven(over, options, [{over_plain}]);\n",
                 f"  {aw}setHandles{suffix}(own, agent, [{handles}]);\n", f"  {aw}setHandles{suffix}(over, options, [{handles}]);\n"]
        prompt_key = (self.agent_run_call(c) or {}).get("prompt_key", "user_prompt")
        head = (f"async function agentWireAsync(agent: Agent, prompt: string | undefined, options: AgentRunOptions | undefined): Promise<JsonObject> {{\n" if is_async
                else f"function agentWire(agent: Agent, prompt: string | undefined, options: AgentRunOptions | undefined): JsonObject {{\n")
        return (head + "  const own: JsonObject = {};\n  const over: JsonObject = {};\n" + "".join(lines)
                + f"  return layer(over, own, prompt === undefined ? null : {{ {prop(prompt_key)}: prompt }});\n}}\n\n")

    def agent_run_call(self, c: dict) -> dict | None:
        for m in c.get("methods", []):
            if m["call"]["kind"] == "self_request":
                return m["call"]
        return None

    # ---- the host facts and the routes ----
    def agent_support_ts(self, c: dict) -> str:
        ra = self.d["runtime"]["agent"]
        lists = [f for f in ra["members"] if f["kind"] in ("tools", "subagents")]
        funcs = [f for f in ra["members"] if f["kind"] == "function"]
        hooks = next(f for f in ra["members"] if f["kind"] == "functions_by_name")
        offsets, seen = {}, []
        for f in lists:
            offsets[f["name"]] = " + ".join(f"{camel(g['name'])}.length" for g in seen) or "0"
            seen.append(f)
        decls = "\n".join(f"  const {camel(f['name'])} = itemsOf(pick(options, agent, {lit(f['name'])}) as {'Tool' if f['kind'] == 'tools' else 'Subagent'}[] | undefined);" for f in lists)
        prims = ", ".join(f"...primitives({lit(f['fact'])}, {camel(f['name'])})" for f in lists)
        route_lines = []
        for f in lists:
            by = f"byName(order, {camel(f['name'])}, {offsets[f['name']]})"
            if f.get("callback"):
                route_lines.append(f"    ...reserved({lit(f['callback'])}, {by}, {lit(f['select'])}, {lit(f['select'].removesuffix('_name'))}),")
            else:
                route_lines.append(f"    ...{by},")
        call_lines = []
        for f in funcs:
            sig = self.d["runtime"]["functions"]["kinds"][f["signature"]]
            is_async = bool(f.get("async_function"))
            wrapped = self.wrap_function({"signature": f["signature"], "async_function": is_async}, "fn", False)
            call_lines.append(f"    [{lit(f['name'])}, {lit(f['callback'])}, {f['mask']}, (fn: {self.fn_ty(f['signature'], is_async)}) => {wrapped}],")
        host_models = [f["name"] for f in funcs if f["signature"] == "model"]
        field_of = {"model_handler": "model_provider", "async_model_handler": "model_provider", "draft_model_handler": "draft_model_provider"}
        models_rows = ", ".join(f"[{lit(n)}, {lit(field_of[n])}]" for n in host_models)
        return f'''/** One primitive the host reports to `agent.request.compose`. */
interface Primitive {{ kind: string; name: string | undefined; has_executor: boolean; descriptor: unknown }}

function primitives(kind: string, list: {{ [DESCRIPTOR](): JsonObject }}[]): Primitive[] {{
  return list.map((item): Primitive => {{
    const descriptor = item[DESCRIPTOR]();
    return {{ kind, name: (descriptor as JsonObject | undefined)?.name as string | undefined, has_executor: true, descriptor }};
  }});
}}

/** What one run serves: the facts for `agent.request.compose`, and the handlers by the order Rust decides. */
interface Served {{
  facts: JsonObject;
  lists: {{ [HANDLER](): Routable }}[][];
  hooks: {{ [name: string]: (args: JsonObject, cancellation: Cancellation) => unknown }} | undefined;
  given: [string, string, number, Routable][];
}}

/** The host functions of one run, by the callback each serves: the run's own function when it names one, the agent's otherwise. */
function givenFunctions(agent: Agent, options: AgentRunOptions | undefined): Served["given"] {{
  const given: Served["given"] = [];
  for (const [name, callback, mask, wrap] of [
{chr(10).join(call_lines)}
  ] as [string, string, number, (fn: never) => Routable][]) {{
    const fn = pick(options, agent, name);
    if (fn !== undefined) given.push([name, callback, mask, wrap(fn as never)]);
  }}
  return given;
}}

/** The model facts of the host model functions given. */
function modelFacts(given: Served["given"]): JsonObject[] {{
  return [{models_rows}].filter(([name]) => given.some(([n]) => n === name)).map(([, field]) => ({{ field, host_provider: true }}));
}}

function served(agent: Agent, options: AgentRunOptions | undefined): Served {{
{decls}
  const hooks = pick(options, agent, {lit(hooks['name'])}) as Served["hooks"];
  const given = givenFunctions(agent, options);
  const facts: JsonObject = {{
    primitives: [{prims}],
    persistence_hooks: Object.keys(Object(hooks)),
    model_arguments: modelFacts(given),
    model_provider_options: pick(options, agent, "model_config"),
  }};
  return {{ facts, lists: [{", ".join(camel(f["name"]) for f in lists)}], hooks, given }};
}}

function byName(order: string[], handlers: {{ [HANDLER](): Routable }}[], offset: number): Handlers {{
  return Object.fromEntries(handlers.map((h, index) => [order[offset + index]!, h[HANDLER]()]));
}}

/** The one reserved callback name that serves the handlers `routes` hold. */
function reserved(name: string, routes: Handlers, field: string, subject: string): Handlers {{
  return {{ [name]: routed(selectedRoute(routes, field, subject)) }};
}}

/** The call Rust's composed request describes: its request, the handlers it serves by callback name and the callback kinds it announces. */
function composeAgent(composed: JsonObject, served: Served): {{ request: JsonObject; routes: Handlers; mask: number }} {{
  const order = (composed["primitive_order"] as unknown[]).map(String);
  const [{", ".join(camel(f["name"]) for f in lists)}] = served.lists;
  const hookHandlers: Handlers = Object.fromEntries(Object.entries(Object(served.hooks) as NonNullable<Served["hooks"]>).map(([name, fn]) => [name, ToolHandler.blocking((_n: string, args: unknown, cancellation: Cancellation) => fn(args as JsonObject, cancellation))]));
  const routes: Handlers = {{
{chr(10).join(route_lines)}
    ...reserved({lit(hooks['callback'])}, hookHandlers, {lit(hooks['select'])}, "host_persistence"),
    ...Object.fromEntries(served.given.map(([, callback, , handler]) => [callback, handler])),
  }};
  return {{ request: composed["request"] as JsonObject, routes, mask: served.given.reduce((mask, [, , bit]) => mask | bit, 0) }};
}}

'''

    def raw_agent_ts(self, c: dict) -> str:
        """The internal layer under run and stream: a wire request with the host functions given as handlers (what runners and kernels drive)."""
        ra = self.d["runtime"]["agent"]
        lists = [f for f in ra["members"] if f["kind"] in ("tools", "subagents")]
        names = ", ".join(camel(f["name"]) for f in lists)
        facts = ", ".join(f"...primitives({lit(f['fact'])}, {camel(f['name'])}.map(listed))" for f in lists)
        run_entry = ra["run"]["entry"]
        stream_entry = ra["stream"]["entry"] if "stream" in ra else run_entry
        return f'''/** One host function or descriptor of a raw run: the descriptor Rust sees and the handler that serves it. */
export interface RawListed {{ descriptor: JsonObject; handler: Routable }}

/** The host side of a raw run: the lists in member order ({", ".join(f["name"] for f in lists)}) and the handlers by callback name. */
export interface RawHost {{
  lists: RawListed[][];
  given?: [callback: string, mask: number, handler: Routable][];
  hooks?: {{ [name: string]: (args: JsonObject, cancellation: Cancellation) => unknown }};
  model_provider_options?: unknown;
}}

const listed = (item: RawListed) => ({{ [DESCRIPTOR]: () => item.descriptor, [HANDLER]: () => item.handler }});

function servedRaw(host: RawHost, wire: JsonObject): Served {{
  const [{names}] = host.lists.map((list) => list.map(listed));
  const given: [string, string, number, Routable][] = itemsOf(host.given).map(([callback, mask, handler]) => [callback, callback, mask, handler]);
  const models: JsonObject[] = [];
  if (given.some(([, callback]) => callback === "__ish_model")) models.push({{ field: "model_provider", host_provider: true }});
  if (given.some(([, callback]) => callback === "__ish_draft_model")) models.push({{ field: "draft_model_provider", host_provider: true }});
  const hooks = host.hooks;
  const facts: JsonObject = {{ primitives: [{facts.replace(".map(listed)", "")}], persistence_hooks: Object.keys(Object(hooks)), model_arguments: models, model_provider_options: host.model_provider_options ?? wire["model_config"] }};
  return {{ facts, lists: [{names}], hooks, given }};
}}

export function runWire(wire: JsonObject, host: RawHost, cancellation?: Cancellation): AgentRunResponse {{
  const served_ = servedRaw(host, wire);
  const composed = composeAgent(callOp("agent.request.compose", {{ request: wire, host: served_.facts }}) as JsonObject, served_);
  const core_ = core();
  return decodeShape(core_.runBlocking(makeCall(core_, {lit(run_entry)}, composed.request, composed.routes, undefined, composed.mask, false), cancellation), ["s", "AgentRunResponse"]) as AgentRunResponse;
}}

export async function runWireAsync(wire: JsonObject, host: RawHost, cancellation?: Cancellation): Promise<AgentRunResponse> {{
  const served_ = servedRaw(host, wire);
  const composed = composeAgent(await callOpAsync("agent.request.compose", {{ request: wire, host: served_.facts }}) as JsonObject, served_);
  const core_ = core();
  return decodeShape(await core_.runAsync(makeCall(core_, {lit(run_entry)}, composed.request, composed.routes, undefined, composed.mask, false), cancellation), ["s", "AgentRunResponse"]) as AgentRunResponse;
}}

export function streamWire(wire: JsonObject, host: RawHost, cancellation?: Cancellation): AgentStream {{
  const served_ = servedRaw(host, wire);
  const composed = composeAgent(callOp("agent.request.compose", {{ request: wire, host: served_.facts }}) as JsonObject, served_);
  const opened = callOp("agent.stream.open", {{}}) as AgentStreamOpenResponse;
  return streamOf(handleOf(opened.stream), composed, {lit(stream_entry)}, cancellation);
}}

'''

    # ---- Agent ----
    def agent_class_ts(self, c: dict) -> str:
        n = c["name"]
        members = c["members"]
        iface = (f"export interface {self.init_name(n)} {{\n" + "".join(doc(m.get("doc", ""), "  ") + f"  {prop(m['name'])}?: {self.member_ty(m)};\n" for m in members) + "}\n\n")
        fields = "".join(self.field_decl(m, True) for m in members)
        assigns = "".join(f"    this.{prop(m['name'])} = options?.{prop(m['name'])};\n" for m in members)
        ifaces, methods = [], []
        for m in c.get("methods", []):
            i, t = self.method_ts(c, m)
            ifaces.append(i)
            methods.append(t)
        wire = self.wire_function(c, False) + self.wire_function(c, True)
        return (self.agent_support_ts(c) + self.raw_agent_ts(c) + wire + iface + "".join(ifaces) + doc(c.get("doc", "")) + f"export class {n} {{\n" + fields + "\n"
                + f"  constructor(options?: {self.init_name(n)}) {{\n{assigns}  }}\n\n" + "".join(methods).rstrip() + "\n}\n\n")

    def agent_method_body(self, c: dict, m: dict, is_async: bool) -> str:
        """`run`, `stream` and `validate`: the wire request, Rust's composition, the entry point."""
        aw = "await " if is_async else ""
        suffix = "Async" if is_async else ""
        ra = self.d["runtime"]["agent"]
        name = m["name"]
        wire = f"{aw}agentWire{suffix}(this, {'prompt' if name != 'validate' else 'undefined'}, {'options' if name != 'validate' else '{}'})"
        compose = (f"    const wire = {wire};\n"
                   f"    const served_ = served(this, {'options' if name != 'validate' else '{}'});\n"
                   f"    const composed = composeAgent({aw}callOp{suffix}(\"agent.request.compose\", {{ request: wire, host: served_.facts }}) as JsonObject, served_);\n")
        if name == "validate":
            return (f"    const wire = {wire};\n    {aw}callOp{suffix}({lit(self.validate_op(c, m))}, {{ {prop(m['call'].get('members_key') or 'options')}: wire }});\n")
        if name == "run":
            entry = ra["run"]["entry"]
            if is_async:
                return (compose + f"    const core_ = core();\n"
                        f"    return decodeShape(await core_.runAsync(makeCall(core_, {lit(entry)}, composed.request, composed.routes, undefined, composed.mask, false), options?.cancellation), [\"s\", \"AgentRunResponse\"]) as AgentRunResponse;\n")
            return (compose + f"    const core_ = core();\n"
                    f"    return decodeShape(core_.runBlocking(makeCall(core_, {lit(entry)}, composed.request, composed.routes, undefined, composed.mask, false), options?.cancellation), [\"s\", \"AgentRunResponse\"]) as AgentRunResponse;\n")
        entry = ra["run"]["entry"] if "stream" not in ra else ra["stream"]["entry"]
        opened = f"    const opened = {aw}callOp{suffix}(\"agent.stream.open\", {{}}) as AgentStreamOpenResponse;\n"
        return (compose + opened + f"    return streamOf{suffix}(handleOf(opened.stream), composed, {lit(entry)}, options?.cancellation);\n")

    def validate_op(self, c: dict, m: dict) -> str:
        return m["call"].get("op") or "agent.options.validate"

    # ---- AgentStream ----
    def stream_class_ts(self, c: dict) -> str:
        stream_event = "StreamEvent"
        return f'''/** One Rust pull stream of an agent run: synchronous iteration, asynchronous iteration, `result` and `close`. */
export class AgentStream implements Iterable<{stream_event}>, AsyncIterable<{stream_event}> {{
    private readonly cell: HandleCell;
  private ended = false;

  private constructor(
    id: string,
    private readonly call: Call,
    private pumped: StreamPump | undefined,
    private run: Promise<string> | undefined,
  ) {{
    this.cell = HandleCell.of("", id, "stream");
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
    const response = callOp("agent.stream.advance", {{ stream: this.cell.id() }}, undefined, this.call.session) as {{ event?: unknown }};
    return response.event ?? this.finishAsync();
  }}

  private pull(): unknown {{
    this.cell.id();
    return this.pumped !== undefined ? this.pullPumped() : this.pullDirect();
  }}

  private async pullAsync(): Promise<unknown> {{
    this.cell.id();
    if (this.pumped !== undefined) return this.pull();
    const response = (await callOpAsync("agent.stream.advance", {{ stream: this.cell.id() }}, undefined, this.call.session)) as {{ event?: unknown }};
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
  demand(n: number): AgentStreamDemandResponse {{
    return callOp("agent.stream.demand", {{ stream: this.cell.id(), n }}) as AgentStreamDemandResponse;
  }}

  /** The asynchronous counterpart of `demand`. */
  async demandAsync(n: number): Promise<AgentStreamDemandResponse> {{
    return (await callOpAsync("agent.stream.demand", {{ stream: this.cell.id(), n }})) as AgentStreamDemandResponse;
  }}

  /** The events of the run, until its end. */
  *[Symbol.iterator](): Generator<{stream_event}, void> {{
    for (let event = this.pull(); event !== undefined; event = this.pull()) yield event as {stream_event};
  }}

  /** The events of the run, until its end, without blocking the event loop. */
  async *[Symbol.asyncIterator](): AsyncGenerator<{stream_event}, void> {{
    for (let event = await this.pullAsync(); event !== undefined; event = await this.pullAsync()) yield event as {stream_event};
  }}

  /** The response of the run; Rust fails with `stream_not_finished` before the end of the stream (`agent.stream.result`). */
  result(): AgentRunResponse {{
    return this.pumped !== undefined ? this.resultPumped(this.pumped) : this.resultDirect();
  }}

  private resultPumped(pumped: StreamPump): AgentRunResponse {{
    const answered = this.takeResult(pumped);
    this.finishPumped(pumped);
    return answered;
  }}

  private takeResult(pumped: StreamPump): AgentRunResponse {{
    try {{
      return pumped.take("agent.stream.result", {{ stream: this.cell.id() }}, "trace_id") as AgentRunResponse;
    }} catch (error) {{
      throw error;
    }}
  }}

  private resultDirect(): AgentRunResponse {{
    const response = callOp("agent.stream.result", {{ stream: this.cell.id() }}, undefined, this.call.session) as AgentRunResponse;
    return response;
  }}

  /** The asynchronous counterpart of `result`. */
  async resultAsync(): Promise<AgentRunResponse> {{
    if (this.pumped !== undefined) return this.result();
    const response = (await callOpAsync("agent.stream.result", {{ stream: this.cell.id() }}, undefined, this.call.session)) as AgentRunResponse;
    if (this.run !== undefined) {{
      const done = this.run;
      this.run = undefined;
      openEnvelope(await done, this.call.session);
    }}
    return response;
  }}

  /** Stops the stream early and releases it (`agent.stream.close`, `handle.close`). Idempotent. */
  close(): void {{
    try {{
      this.cell.closed() || callOp("agent.stream.close", {{ stream: this.cell.id() }}, undefined, this.call.session);
    }} finally {{
      this.abandon();
      this.cell.close();
    }}
  }}

  /** The asynchronous counterpart of `close`. */
  async closeAsync(): Promise<void> {{
    try {{
      this.cell.closed() || (await callOpAsync("agent.stream.close", {{ stream: this.cell.id() }}, undefined, this.call.session));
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
function streamOf(id: string, composed: {{ request: JsonObject; routes: Handlers; mask: number }}, entry: string, cancellation: Cancellation | undefined): AgentStream {{
  const core_ = core();
  const call = makeCall(core_, entry, withMember(composed.request, "stream_handle", id), composed.routes, undefined, composed.mask, true);
  const token = tokenIdOf(cancellation);
  call.session.callToken = token;
  return construct<AgentStream>(AgentStream, id, call, new StreamPump(core_, call, token), undefined);
}}

/** The asynchronous stream: spawns the run on open so callbacks run on the event loop. */
function streamOfAsync(id: string, composed: {{ request: JsonObject; routes: Handlers; mask: number }}, entry: string, cancellation: Cancellation | undefined): AgentStream {{
  const core_ = core();
  const call = makeCall(core_, entry, withMember(composed.request, "stream_handle", id), composed.routes, undefined, composed.mask, true);
  const token = tokenIdOf(cancellation);
  call.session.callToken = token;
  const run = spawn(core_, call, token);
  run.catch(() => undefined);
  return construct<AgentStream>(AgentStream, id, call, undefined, run);
}}

'''
