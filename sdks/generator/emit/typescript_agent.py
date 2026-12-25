"""TypeScript emission of the Agent value and of AgentStream (part of src/classes.ts).

An `Agent` is a value: its members are the definition of a run. A run sends the agent's members, laid under the per-run options by
Rust (`agent.request.layer`), and the facts about the host's tools, subagents and callbacks to `agent.request.compose`; Rust decides
the rest (the order of the primitives, every refusal). `AgentStream` pulls events with `agent.stream.advance` and reads the result
with `agent.stream.result` (rule 6.10, 6.11)."""

from __future__ import annotations

from typescript_util import doc, lit, prop


class AgentMixin:
    def agent_members(self) -> list[dict]:
        return self.d["runtime"]["agent"]["members"]

    # ---- the wire request ----
    def wire_function(self, c: dict, is_async: bool) -> str:
        """`agentWire`: the agent's members laid under the per-run options, by Rust; host members stay on the host."""
        suffix = "Async" if is_async else ""
        aw = "await " if is_async else ""
        members = [m for m in c["members"] if not m.get("host")]
        own_rows = [(m["name"], m["key"], None, m) for m in members if not m.get("handle")]
        handles = ", ".join(f"[{lit(m['name'])}, {lit(m['key'])}, {'true' if m['handle'].get('list') else 'false'}]" for m in members if m.get("handle"))
        # The per-run options (run and stream options beside the agent's own members), from the description.
        own_names = {m["name"] for m in c["members"]}
        per_run: dict[str, dict] = {}
        for method in c.get("methods", []):
            if method["call"]["kind"] in ("agent_run", "agent_stream"):
                for m in method["options"]["members"]:
                    if m["name"] not in own_names and not m.get("host") and not m.get("handle"):
                        per_run[m["name"]] = m
        over_rows = own_rows + [(n, m["key"], None, m) for n, m in per_run.items()]
        allowed = ", ".join(lit(n) for n in [m["name"] for m in c["members"]] + list(per_run) + ["cancellation"])
        # a member that is not set is in neither layer: one in the options would replace the agent's own (`setGivenText`: plain text left empty)
        lines = [f"  rejectUnknown(options, [{allowed}]);\n", f"  const own = {aw}agentOwn{suffix}(agent);\n", self.set_given("over", "options", over_rows, "  "),
                 f"  {aw}setHandles{suffix}(over, options, [{handles}]);\n"]
        prompt_key = (self.agent_run_call(c) or {}).get("prompt_key", "user_prompt")
        head = (f"async function agentWireAsync(agent: Agent, prompt: string | undefined, options: AgentRunOptions | undefined): Promise<JsonObject> {{\n" if is_async
                else f"function agentWire(agent: Agent, prompt: string | undefined, options: AgentRunOptions | undefined): JsonObject {{\n")
        own_head = (f"async function agentOwnAsync(agent: Agent): Promise<JsonObject> {{\n" if is_async else f"function agentOwn(agent: Agent): JsonObject {{\n")
        own = (f"/** The agent's own members as Rust's request takes them: the lower layer of a run, the only one of a session. */\n" + own_head
               + "  const own: JsonObject = {};\n" + self.set_given("own", "agent", own_rows, "  ") + f"  {aw}setHandles{suffix}(own, agent, [{handles}]);\n  return own;\n}}\n\n")
        return (own + head + "  const over: JsonObject = {};\n" + "".join(lines)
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
        subagents = next(f for f in lists if f["kind"] == "subagents")
        list_rows = "\n".join(f"  [{lit(f['name'])}, {lit(f['fact'])}]," for f in lists)
        call_lines = []
        for f in funcs:
            is_async = bool(f.get("async_function"))
            wrapped = self.wrap_function({"signature": f["signature"], "async_function": is_async}, "fn", False)
            call_lines.append(f"  [{lit(f['name'])}, {lit(f['callback'])}, {f['mask']}, (fn: {self.fn_ty(f['signature'], is_async)}) => {wrapped}],")
        field_of = {"model_handler": "model_provider", "async_model_handler": "model_provider", "draft_model_handler": "draft_model_provider"}
        host_models = [f["name"] for f in funcs if f["signature"] == "model"]
        providers = ", ".join(f"{lit(n)}: {lit(field_of[n])}" for n in host_models)
        return f"""/** One primitive the host reports to `agent.request.compose`. */
interface Primitive {{ kind: string; name: string | undefined; has_executor: boolean; descriptor: unknown }}

function primitives(kind: string, list: {{ [DESCRIPTOR](): JsonObject; [HANDLER](): unknown }}[]): Primitive[] {{
  return list.map((item): Primitive => {{
    const descriptor = item[DESCRIPTOR]();
    return {{ kind, name: (descriptor as JsonObject | undefined)?.name as string | undefined, has_executor: item[HANDLER]() !== undefined, descriptor }};
  }});
}}

/** A host member one layer (the agent's own, or the run's own) carries: the facts reported to Rust, and what serves it. */
interface Carried {{
  facts: JsonObject;
  handlers?: Routable[];
  handler?: Routable;
  callback?: string;
  bit: number;
}}

/** The host members of one layer by name; a member the layer does not carry is not in it. Rust chooses the layer that serves each member. */
type Layer = Map<string, Carried>;

/** The host lists (tools, workflows, subagents) by member name, with the kind of primitive each is. */
const LISTS: [name: string, fact: string][] = [
{list_rows}
];

/** The host functions by member name: the reserved callback each is served under, the bit that names it to Rust and the wrapper of the user's function. */
const FUNCTIONS: [name: string, callback: string, mask: number, wrap: (fn: never) => Routable][] = [
{chr(10).join(call_lines)}
] as [string, string, number, (fn: never) => Routable][];

/** The model argument each host model function provides. */
const PROVIDERS: {{ [member: string]: string }} = {{ {providers} }};

/** The host members of each layer of a request: the agent's own, then for a run those its options carry. */
function hostLayers(...sources: (Agent | AgentRunOptions | undefined)[]): Layer[] {{
  return sources.map((source) => {{
    const given = (name: string): unknown => (source as JsonObject | undefined)?.[name];
    return new Map([listEntries(given), hookEntries(given), functionEntries(given)].flat());
  }});
}}

function listMember(name: string, fact: string, items: {{ [DESCRIPTOR](): JsonObject; [HANDLER](): Routable }}[]): Carried {{
  return {{ facts: {{ member: name, primitives: primitives(fact, items) }}, handlers: items.map((item) => item[HANDLER]()), bit: 0 }};
}}

function listEntries(given: (name: string) => unknown): [string, Carried][] {{
  return LISTS.filter(([name]) => given(name) != null).map(([name, fact]) => [name, listMember(name, fact, itemsOf(given(name) as {{ [DESCRIPTOR](): JsonObject; [HANDLER](): Routable }}[]))]);
}}

/** The persistence hooks member: served under one reserved callback that picks the hook by the name Rust sends. */
function hookMember(hooks: {{ [name: string]: (args: JsonObject, cancellation: Cancellation) => unknown }}): Carried {{
  const routes: Handlers = Object.fromEntries(Object.entries(hooks).map(([name, fn]) => [name, ToolHandler.blocking((_n: string, args: unknown, cancellation: Cancellation) => fn(args as JsonObject, cancellation))]));
  return {{ facts: {{ member: {lit(hooks['name'])}, {lit(hooks['fact_field'])}: Object.keys(hooks) }}, handler: routed(selectedRoute(routes, {lit(hooks['select'])}, "host_persistence")), callback: {lit(hooks['callback'])}, bit: 0 }};
}}

function hookEntries(given: (name: string) => unknown): [string, Carried][] {{
  const hooks = given({lit(hooks['name'])}) as {{ [name: string]: (args: JsonObject, cancellation: Cancellation) => unknown }} | undefined;
  return hooks == null ? [] : [[{lit(hooks['name'])}, hookMember(hooks)]];
}}

function functionEntries(given: (name: string) => unknown): [string, Carried][] {{
  return FUNCTIONS.filter(([name]) => given(name) != null).map(([name, callback, mask, wrap]) => [name, functionMember(name, callback, mask, wrap(given(name) as never))]);
}}

function functionMember(name: string, callback: string, bit: number, handler: Routable): Carried {{
  const facts: JsonObject = {{ member: name }};
  if (name in PROVIDERS) facts["model_arguments"] = [{{ field: PROVIDERS[name], host_provider: true }}];
  return {{ facts, handler, callback, bit }};
}}

/** The host facts of `agent.request.compose`: what each layer carries, never which layer serves it. */
function hostFacts(layers: Layer[]): JsonObject {{
  return {{ layers: layers.map((layer) => ({{ members: [...layer.values()].map((carried) => carried.facts) }})) }};
}}

/** The handlers of the primitives Rust named (the host subagents, or all the others), each from the layer, member and position Rust gave. */
function primitiveRoutes(composed: JsonObject, layers: Layer[], hosted: boolean): Handlers {{
  const chosen = composed["host_primitives"] as {{ name: string; member: string; layer: number; index: number }}[];
  return Object.fromEntries(chosen.filter((item) => (item.member === {lit(subagents['name'])}) === hosted).map((item) => [item.name, layers[item.layer]!.get(item.member)!.handlers![item.index]!]));
}}

/** The call Rust's composed request describes: its request, the handlers it serves by callback name (each from the layer Rust chose) and the callback kinds it announces. */
function composeAgent(composed: JsonObject, layers: Layer[]): {{ request: JsonObject; routes: Handlers; mask: number }} {{
  const routes = primitiveRoutes(composed, layers, false);
  const carried = (composed["host_members"] as {{ member: string; layer: number }}[]).map((chosen) => layers[chosen.layer]!.get(chosen.member)!);
  for (const member of carried) {{
    if (member.callback !== undefined) routes[member.callback] = member.handler!;
  }}
  const hosted = primitiveRoutes(composed, layers, true);
  const subagent = routed(selectedRoute(hosted, {lit(subagents['select'])}, {lit(subagents['select'].removesuffix('_name'))}));
  // Rust asks for each of them through the one callback that names it; an agent without one has no such route.
  const [anyHosted] = Object.keys(hosted);
  if (anyHosted !== undefined) routes[{lit(subagents['callback'])}] = subagent;
  return {{ request: composed["request"] as JsonObject, routes, mask: carried.reduce((mask, member) => mask | member.bit, 0) }};
}}

"""

    def raw_agent_ts(self, c: dict) -> str:
        """The internal layer under run and stream: a wire request with the host functions given as handlers (what runners and kernels drive)."""
        ra = self.d["runtime"]["agent"]
        lists = [f for f in ra["members"] if f["kind"] in ("tools", "subagents")]
        names = ", ".join(lit(f["name"]) for f in lists)
        hooks = next(f for f in ra["members"] if f["kind"] == "functions_by_name")
        run_entry = ra["run"]["entry"]
        stream_entry = ra["stream"]["entry"] if "stream" in ra else run_entry
        return f"""/** One host function or descriptor of a raw run: the descriptor Rust sees and the handler that serves it. */
export interface RawListed {{ descriptor: JsonObject; handler: Routable }}

/** The host side of a raw run, one layer: the lists in member order ({", ".join(f["name"] for f in lists)}) and the handlers by callback name. */
export interface RawHost {{
  lists: (RawListed[] | undefined)[];
  given?: [callback: string, mask: number, handler: Routable][];
  hooks?: {{ [name: string]: (args: JsonObject, cancellation: Cancellation) => unknown }};
}}

const listed = (item: RawListed) => ({{ [DESCRIPTOR]: () => item.descriptor, [HANDLER]: () => item.handler }});

/** The two layers of a raw run: the callbacks the host gave (the agent's own), then the lists and hooks it gave that carry something (the run's own). */
function rawLayers(host: RawHost): Layer[] {{
  const lists: [string, Carried][] = LISTS.filter((_, index) => host.lists[index] !== undefined).map(([name, fact]) => [name, listMember(name, fact, host.lists[LISTS.findIndex(([known]) => known === name)]!.map(listed))]);
  const hooks: [string, Carried][] = host.hooks === undefined ? [] : [[{lit(hooks['name'])}, hookMember(host.hooks)]];
  const given = itemsOf(host.given);
  const first = (callback: string, index: number) => FUNCTIONS.findIndex(([, known]) => known === callback) === index;
  const functions: [string, Carried][] = FUNCTIONS.filter(([, callback], index) => first(callback, index) && given.some(([known]) => known === callback))
    .map(([name, callback, mask]) => [name, functionMember(name, callback, mask, given.find(([known]) => known === callback)![2])]);
  return [new Map(functions), new Map([lists, hooks].flat())];
}}

export function runWire(wire: JsonObject, host: RawHost, cancellation?: Cancellation): AgentRunResponse {{
  const layers = rawLayers(host);
  const composed = composeAgent(callOp("agent.request.compose", {{ request: wire, host: hostFacts(layers) }}) as JsonObject, layers);
  const core_ = core();
  return decodeShape(core_.runBlocking(makeCall(core_, {lit(run_entry)}, composed.request, composed.routes, undefined, composed.mask, false), cancellation), ["s", "AgentRunResponse"]) as AgentRunResponse;
}}

export async function runWireAsync(wire: JsonObject, host: RawHost, cancellation?: Cancellation): Promise<AgentRunResponse> {{
  const layers = rawLayers(host);
  const composed = composeAgent(await callOpAsync("agent.request.compose", {{ request: wire, host: hostFacts(layers) }}) as JsonObject, layers);
  const core_ = core();
  return decodeShape(await core_.runAsync(makeCall(core_, {lit(run_entry)}, composed.request, composed.routes, undefined, composed.mask, false), cancellation), ["s", "AgentRunResponse"]) as AgentRunResponse;
}}

export function streamWire(wire: JsonObject, host: RawHost, cancellation?: Cancellation): AgentStream {{
  const layers = rawLayers(host);
  const composed = composeAgent(callOp("agent.request.compose", {{ request: wire, host: hostFacts(layers) }}) as JsonObject, layers);
  const opened = callOp("agent.stream.open", {{}}) as AgentStreamOpenResponse;
  return streamOf(handleOf(opened.stream), composed, {lit(stream_entry)}, cancellation);
}}

"""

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
        if name not in ("run", "stream", "validate"):
            return self.session_method_body(c, m, is_async)
        if name == "validate":
            return (f"    const wire = layerAlone({aw}agentOwn{suffix}(this));\n    {aw}callOp{suffix}({lit(self.validate_op(c, m))}, {{ {prop(m['call'].get('members_key') or 'options')}: wire }});\n")
        compose = self.compose_lines("prompt", "options", is_async)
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

    def compose_lines(self, prompt: str, options: str, is_async: bool) -> str:
        """The statements that build `composed`: the agent's request (`agent.request.layer`) composed by Rust from the host facts."""
        aw = "await " if is_async else ""
        suffix = "Async" if is_async else ""
        # a session, a server: the agent's own members are the one layer, as in every SDK
        wire = f"layerAlone({aw}agentOwn{suffix}(this))" if options == "{}" else f"{aw}agentWire{suffix}(this, {prompt}, {options})"
        return (f"    const wire = {wire};\n"
                f"    const layers = hostLayers({'this' if options == '{}' else f'this, {options}'});\n"
                f"    const composed = composeAgent({aw}callOp{suffix}(\"agent.request.compose\", {{ request: wire, host: hostFacts(layers) }}) as JsonObject, layers);\n")

    def session_method_body(self, c: dict, m: dict, is_async: bool) -> str:
        """`start_session`, `load_session`, `serve_acp`, `serve_http`: the agent composed as a run composes it (no per-run options, no prompt) under
        the call's `members_key` and the handle of its functions under `host_key`, with the method's own parameters and options. Rust releases
        the handle when the operation ends (the sessions keep the functions); a handle answer is adopted into its class."""
        aw = "await " if is_async else ""
        suffix = "Async" if is_async else ""
        call = m["call"]
        opts = m.get("options") or {}
        allowed = [o["name"] for o in opts.get("host", [])] + [o["name"] for o in opts.get("members", [])]
        sessions = self.d["runtime"]["agent"]["sessions"]
        out = self.compose_lines("undefined", "{}", is_async) + "    const request: JsonObject = {};\n"
        for p in m["params"]:
            if p["kind"] == "member":
                out += self.assign_member(p, self.ident(p["name"]), is_async, True)
        if allowed:
            out += f"    rejectUnknown(options, [{', '.join(lit(n) for n in allowed)}]);\n"
        out += self.assign_group(opts.get("members", []), "options", is_async)
        out += f"    request[{lit(call['members_key'])}] = composed.request;\n"
        out += f"    const host = openAgentHost({lit(sessions['entry'])}, {lit(sessions['closed_notice'])}, composed.routes, composed.mask, {lit(call['op'])}, request);\n"
        out += f"    request[{lit(call['host_key'])}] = host;\n"
        answer = f"callOp{suffix}({lit(call['op'])}, request)"
        if m["result"]["kind"] == "ack":
            return out + f"    {aw}{answer};\n"
        return out + f"    const response = {aw}{answer};\n  {self.result_tail(m)}"

    def validate_op(self, c: dict, m: dict) -> str:
        return m["call"].get("op") or "agent.options.validate"

    # ---- streams ----
    def stream_adopt(self, name: str) -> str:
        """The function that builds a stream class from the handle id an operation answered (a stream is never built by `adopted`)."""
        return {"AgentStream": "sessionTurnOf", "SessionEventStream": "sessionEventsOf"}[name]

    def stream_class_ts(self, c: dict) -> str:
        if c["name"] == "SessionEventStream":
            return self.session_events_ts(c)
        stream_event = "StreamEvent"
        return f'''export interface AgentStreamNextOptions {{
  cancellation?: Cancellation;
}}

/** One Rust pull stream of an agent run: synchronous iteration, asynchronous iteration, `result` and `close`. */
export class AgentStream implements Iterable<{stream_event}>, AsyncIterable<{stream_event}> {{
    private readonly cell: HandleCell;
  private ended = false;
  private readonly pulls = new Pulls("agent.stream.advance", () => this.cell.id());

  private constructor(
    cell: HandleCell,
    private readonly call: Call | undefined,
    private pumped: StreamPump | undefined,
    private run: Promise<string> | undefined,
  ) {{
    this.cell = cell;
  }}

  /** The end of the stream; a failed run ends it too (`result()` reports the failure), so the run's envelope is not opened here. */
  private finish(): undefined {{
    this.ended = true;
    this.call?.session.retire();
    return undefined;
  }}

  private finishPumped(pumped: StreamPump): undefined {{
    this.pumped = undefined;
    try {{
      pumped.finish();
      return this.finish();
    }} finally {{
      pumped.release();
    }}
  }}

  private finishAsync(): undefined {{
    this.ended = true;
    this.call?.session.retire();
    return undefined;
  }}

  private pullPumped(pumped: StreamPump, cancellation?: Cancellation): unknown {{
    return this.pulls.hand(pumped.take("agent.stream.advance", this.pulls.request(), cancellation)) ?? this.finishPumped(pumped);
  }}

  private pull(cancellation?: Cancellation): unknown {{
    this.cell.id();
    return this.pumped !== undefined ? this.pullPumped(this.pumped, cancellation) : (this.pulls.next(cancellation) ?? this.finishAsync());
  }}

  private async pullAsync(cancellation?: Cancellation): Promise<unknown> {{
    this.cell.id();
    const pumped = this.pumped;
    const event = await this.pulls.nextAsync(cancellation, pumped);
    if (event !== undefined) return event;
    return pumped !== undefined ? await this.finishPumpedAsync(pumped) : await this.settled();
  }}

  private async finishPumpedAsync(pumped: StreamPump): Promise<undefined> {{
    this.pumped = undefined;
    try {{
      await pumped.finishAsync();
      return this.finish();
    }} finally {{
      pumped.release();
    }}
  }}

  private async settled(): Promise<undefined> {{
    this.ended = true;
    if (this.run !== undefined) {{
      const done = this.run;
      this.run = undefined;
      try {{
        await done;
      }} finally {{
        this.call?.session.retire();
      }}
    }}
    return undefined;
  }}

  /** Takes the next event (`agent.stream.advance`); undefined at the end. Cancelling the call ends only the wait. */
  next(options?: AgentStreamNextOptions): {stream_event} | undefined {{
    rejectUnknown(options, ["cancellation"]);
    return this.pull(options?.cancellation) as {stream_event} | undefined;
  }}

  /** The asynchronous counterpart of `next`. Calls run one at a time, in the order they are made, and each gets an event of its own: a promise that is
   * only no longer waited for (`Promise.race`) still gets its event, so wait for that promise again, or cancel the call (`cancellation`). */
  async nextAsync(options?: AgentStreamNextOptions): Promise<{stream_event} | undefined> {{
    rejectUnknown(options, ["cancellation"]);
    return (await this.pullAsync(options?.cancellation)) as {stream_event} | undefined;
  }}

  /** Adds `n` to the stream's outstanding demand (`agent.stream.demand`). */
  demand(n: number): AgentStreamDemandResponse {{
    return callOp("agent.stream.demand", {{ stream: this.cell.id(), n }}) as AgentStreamDemandResponse;
  }}

  /** The asynchronous counterpart of `demand`. */
  async demandAsync(n: number): Promise<AgentStreamDemandResponse> {{
    try {{
      return (await callOpAsync("agent.stream.demand", {{ stream: this.cell.id(), n }})) as AgentStreamDemandResponse;
    }} finally {{
      keepAlive(this);
    }}
  }}

  /** The events of the run, until its end; leaving the loop before the end closes the stream (which cancels an agent's run; a session's turn goes on). */
  *[Symbol.iterator](): Generator<{stream_event}, void> {{
    try {{
      for (let event = this.pull(); event !== undefined; event = this.pull()) yield event as {stream_event};
    }} finally {{
      this.ended || this.close();
    }}
  }}

  /** The events of the run, until its end, without blocking the event loop; leaving the loop before the end closes the stream (which cancels an agent's run; a session's turn goes on). */
  async *[Symbol.asyncIterator](): AsyncGenerator<{stream_event}, void> {{
    try {{
      for (let event = await this.pullAsync(); event !== undefined; event = await this.pullAsync()) yield event as {stream_event};
    }} finally {{
      this.ended || (await this.closeAsync());
    }}
  }}

  /** The response of the run; Rust fails with `stream_not_finished` before the end of the stream (`agent.stream.result`). */
  result(): AgentRunResponse {{
    return this.pumped !== undefined ? this.resultPumped(this.pumped) : this.resultDirect();
  }}

  private resultPumped(pumped: StreamPump): AgentRunResponse {{
    const answered = pumped.take("agent.stream.result", {{ stream: this.cell.id() }});
    this.finishPumped(pumped);
    return decodeShape(answered, ["s", "AgentStreamResultResponse"]) as AgentRunResponse;
  }}

  private async resultPumpedAsync(pumped: StreamPump): Promise<AgentRunResponse> {{
    const answered = await pumped.takeAsync("agent.stream.result", {{ stream: this.cell.id() }});
    await this.finishPumpedAsync(pumped);
    return decodeShape(answered, ["s", "AgentStreamResultResponse"]) as AgentRunResponse;
  }}

  private resultDirect(): AgentRunResponse {{
    const response = callOp("agent.stream.result", {{ stream: this.cell.id() }}, undefined, this.call?.session) as AgentRunResponse;
    return response;
  }}

  /** The asynchronous counterpart of `result`. */
  async resultAsync(): Promise<AgentRunResponse> {{
    if (this.pumped !== undefined) return this.resultPumpedAsync(this.pumped);
    const response = (await callOpAsync("agent.stream.result", {{ stream: this.cell.id() }}, undefined, this.call?.session)) as AgentRunResponse;
    await this.settled();
    return response;
  }}

  /** Stops the stream early and releases it (`agent.stream.close`, `handle.close`). Idempotent. */
  close(): void {{
    try {{
      this.cell.closed() || callOp("agent.stream.close", {{ stream: this.cell.id() }}, undefined, this.call?.session);
    }} finally {{
      this.abandon();
      this.cell.close();
    }}
  }}

  /** The asynchronous counterpart of `close`. */
  async closeAsync(): Promise<void> {{
    try {{
      this.cell.closed() || (await callOpAsync("agent.stream.close", {{ stream: this.cell.id() }}, undefined, this.call?.session));
    }} finally {{
      this.abandon();
      await this.cell.closeAsync();
    }}
  }}

  private abandon(): void {{
    this.pumped?.release();
    this.pumped = undefined;
    this.ended = true;
    this.call?.session.forget();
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
  const cell = HandleCell.of("", id, "stream");
  try {{
    const core_ = core();
    const call = makeCall(core_, entry, withMember(composed.request, "stream_handle", id), composed.routes, undefined, composed.mask, true);
    const token = tokenIdOf(cancellation);
    call.session.callToken = token;
    return construct<AgentStream>(AgentStream, cell, call, new StreamPump(core_, call, token), undefined);
  }} catch (error) {{
    releaseOpened(cell);
    throw error;
  }}
}}

/** The asynchronous stream: spawns the run on open so callbacks run on the event loop. */
function streamOfAsync(id: string, composed: {{ request: JsonObject; routes: Handlers; mask: number }}, entry: string, cancellation: Cancellation | undefined): AgentStream {{
  const cell = HandleCell.of("", id, "stream");
  try {{
    const core_ = core();
    const call = makeCall(core_, entry, withMember(composed.request, "stream_handle", id), composed.routes, undefined, composed.mask, true);
    const token = tokenIdOf(cancellation);
    call.session.callToken = token;
    return construct<AgentStream>(AgentStream, cell, call, undefined, spawn(core_, call, token));
  }} catch (error) {{
    releaseOpened(cell);
    throw error;
  }}
}}

/** The stream of one session turn (`AgentSession.prompt`): the turn already runs in Rust, so there is only the pull side. */
function sessionTurnOf(id: string): AgentStream {{
  return construct<AgentStream>(AgentStream, HandleCell.of("", id, "stream"), undefined, undefined, undefined);
}}

/** Anything that fails after the stream was opened releases the opened handle; the failure that is raised is the original one. */
function releaseOpened(cell: HandleCell): void {{
  try {{
    cell.close();
  }} catch {{
    // The error being raised is the failure of the open, not of its cleanup.
  }}
}}

'''

    def session_events_ts(self, c: dict) -> str:
        """A pull stream over a session's event log: `session.events.advance` until Rust answers no event; it has no result."""
        item = self.tty(next(m for m in c["methods"] if m["name"] == "next")["result"]["type"])
        return f'''export interface SessionEventStreamNextOptions {{
  cancellation?: Cancellation;
}}

{doc(c.get("doc", ""))}export class SessionEventStream implements Iterable<{item}>, AsyncIterable<{item}> {{
  private readonly cell: HandleCell;
  private ended = false;
  private readonly pulls = new Pulls("session.events.advance", () => this.cell.id());

  private constructor(cell: HandleCell) {{
    this.cell = cell;
  }}

  /** An event as it is handed out; the end is remembered. */
  private read(event: unknown): {item} | undefined {{
    this.ended ||= event === undefined;
    return event as {item} | undefined;
  }}

  /** Takes the next event (`session.events.advance`); undefined once the session is closed. Cancelling the call ends only the wait. */
  next(options?: SessionEventStreamNextOptions): {item} | undefined {{
    rejectUnknown(options, ["cancellation"]);
    this.cell.id();
    return this.ended ? undefined : this.read(this.pulls.next(options?.cancellation));
  }}

  /** The asynchronous counterpart of `next`. Calls run one at a time, in the order they are made, and each gets an event of its own: a promise that is
   * only no longer waited for (`Promise.race`) still gets its event, so wait for that promise again, or cancel the call (`cancellation`). */
  async nextAsync(options?: SessionEventStreamNextOptions): Promise<{item} | undefined> {{
    rejectUnknown(options, ["cancellation"]);
    this.cell.id();
    return this.ended ? undefined : this.read(await this.pulls.nextAsync(options?.cancellation));
  }}

  /** The events of the session, until it closes; leaving the loop before the end closes the stream. */
  *[Symbol.iterator](): Generator<{item}, void> {{
    try {{
      for (let event = this.next(); event !== undefined; event = this.next()) yield event;
    }} finally {{
      this.ended || this.close();
    }}
  }}

  /** The events of the session, until it closes, without blocking the event loop; leaving the loop before the end closes the stream. */
  async *[Symbol.asyncIterator](): AsyncGenerator<{item}, void> {{
    try {{
      for (let event = await this.nextAsync(); event !== undefined; event = await this.nextAsync()) yield event;
    }} finally {{
      this.ended || (await this.closeAsync());
    }}
  }}

  /** Releases the stream (`handle.close`). Idempotent. */
  close(): void {{
    this.ended = true;
    this.cell.close();
  }}

  /** The asynchronous counterpart of `close`. */
  async closeAsync(): Promise<void> {{
    this.ended = true;
    await this.cell.closeAsync();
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

/** The event stream of a session, built from the handle id `session.events` answered. */
function sessionEventsOf(id: string): SessionEventStream {{
  return construct<SessionEventStream>(SessionEventStream, HandleCell.of("", id, "stream"));
}}

'''
