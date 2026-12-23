// The case kind `session_functions`: an agent's own functions in its sessions, through the public surface of the SDK (`Agent.startSession`,
// `loadSession`, `serveHttp`, `serveAcp`). The member `session` of a case says what the agent has, what its model answers and how the
// session is driven; every runner reports the same observation.
import { spawn } from "node:child_process";
import { mkdirSync } from "node:fs";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { Agent, AsyncTool, Persistence, Subagent, Tool } from "../../typescript/dist/index.js";
import { IshError } from "../../typescript/dist/errors.js";

const WAIT = 30; // seconds: the longest any wait takes before the case fails
export const ACP_CHILD = "ISH_CONFORMANCE_ACP_CHILD";

/** A promise that is resolved from outside; `reached` waits for it, 30 seconds at most. */
class Latch {
  constructor() {
    this.promise = new Promise((resolve) => { this.open = resolve; });
  }

  async reached(what) {
    let timer;
    const late = new Promise((_, reject) => { timer = setTimeout(() => reject(new Error(`${what} never came`)), WAIT * 1000); });
    try {
      await Promise.race([this.promise, late]);
    } finally {
      clearTimeout(timer);
    }
  }
}

/** The functions of one agent and what they saw. */
class Observed {
  constructor(spec) {
    this.spec = spec;
    this.calls = [];
    this.events = [];
    this.policy = [];
    this.requests = [];
    this.started = new Latch();
    this.cancelled = false;
    this.cancelSeen = new Latch();
    this.meeting = new Latch();
  }

  record(name, args) {
    const given = args.order ?? args.prompt;
    this.calls.push(`${name} ${given}`);
    return `${name} handled ${given}`;
  }

  /** Returns only while the other session's call is in flight too. */
  async meet(name, args) {
    const answer = this.record(name, args);
    if (this.calls.length === 2) this.meeting.open();
    await this.meeting.reached("the other call");
    return answer;
  }

  async waitForCancel(name, args, cancellation) {
    const answer = this.record(name, args);
    this.started.open();
    this.cancelled = await cancellation.wait(WAIT);
    this.cancelSeen.open();
    return answer;
  }

  /** The first entry of `model` whose `match` (and `requires`, when it has one) is in the messages answers. */
  model(request) {
    const text = JSON.stringify(request.messages);
    this.requests.push(request);
    const reply = this.spec.model.find((entry) => text.includes(entry.match) && text.includes(entry.requires ?? ""));
    return { content: reply.content, tool_calls: reply.tool_calls ?? [] };
  }

  decide(request) {
    this.policy.push({ action: request.action, target_tool: request.target_tool, payload: request.payload });
    return { allowed: !this.spec.policy_denies.includes(request.payload), reason: "denied by the policy" };
  }

  event(event) {
    const data = event.data;
    const members = data !== null && typeof data === "object" ? Object.keys(data).sort() : null;
    this.events.push({ type: event.event_type, members });
    if (this.spec.on_event === "fail") throw new Error("the event function failed");
  }

  /** The agent of the case, built from public values only; `tools` replaces the case's own. */
  agent(store, tools = this.spec.tools ?? []) {
    const spec = this.spec;
    return new Agent({
      name: "clerk",
      instructions: "Answer briefly.",
      persistence: store,
      tools: tools.map((tool) => this.tool(tool)),
      workflows: (spec.workflows ?? []).map((tool) => this.tool(tool)),
      subagents: (spec.subagents ?? []).map((item) => new Subagent(item.name, item.description, (args) => this.record(item.name, args))),
      ...(spec.model !== undefined
        ? { model_handler: (request) => this.model(request) }
        : { model_config: { provider: "openai_chat", name: "gpt-4.1", base_url: process.env.ISH_CONFORMANCE_MOCK_URL, api_key: "conformance-test-key" } }),
      ...(spec.policy_denies !== undefined ? { policy_handler: (request) => this.decide(request), sanitize_literal_arguments: true } : {}),
      ...(spec.on_event !== undefined ? { on_event: (event) => this.event(event) } : {}),
      ...(spec.persistence_hooks ? { persistence_hooks: { start_trace: () => null } } : {}),
    });
  }

  tool(item) {
    const options = {
      ...(item.read_only !== undefined ? { read_only: item.read_only } : {}),
      ...(item.requires_approval !== undefined ? { requires_approval: item.requires_approval } : {}),
    };
    if (item.behaviour === "meet") {
      return new AsyncTool(item.name, item.description, "order: string", (args) => this.meet(item.name, args), options);
    }
    if (item.behaviour === "wait_for_cancel") {
      return new AsyncTool(item.name, item.description, "order: string", (args, cancellation) => this.waitForCancel(item.name, args, cancellation), options);
    }
    return new Tool(item.name, item.description, "order: string", (args) => this.record(item.name, args), options);
  }

  /** What the functions saw: the calls in order, the policy requests, the tools offered with the first model request and the tool results
   * the last one carried. */
  report() {
    const offered = (this.requests[0]?.tools ?? []).map((tool) => tool.function.name).sort();
    const messages = this.requests.at(-1)?.messages ?? [];
    const results = messages.filter((message) => message.role === "tool").map((message) => message.content.map((part) => part.text).join(""));
    return { calls: [...this.calls], policy: this.policy, offered, tool_results: results, event_types: this.events.map((event) => event.type) };
  }
}

/** The answer of a run or a turn, or the code of the error it ended with. */
function outcome(call) {
  try {
    const answer = call();
    return { content: answer.content, stop_reason: answer.stop_reason };
  } catch (error) {
    if (error instanceof IshError) return { code: error.code };
    throw error;
  }
}

/** One turn of a session read to its end by blocking calls; each permission request is recorded and gets the next of `answers`. */
function turn(observed, session, prompt, answers, permissions) {
  const stream = session.prompt(prompt);
  for (const event of stream) {
    if (event.event_type !== "permission_requested") continue;
    permissions.push({
      tool: event.data.tool, arguments: event.data.arguments, calls_before: [...observed.calls],
      options: event.data.options.map((option) => option.option_id),
    });
    session.answerPermission(event.data.request_id, answers.shift());
  }
  return outcome(() => stream.result());
}

/** One turn read by asynchronous calls, so asynchronous functions run meanwhile; `cancel`: it is cancelled while its function runs. */
async function turnAsync(observed, session, prompt, cancel) {
  const stream = await session.promptAsync(prompt);
  for await (const event of stream) {
    if (cancel && event.event_type === "tool_start") {
      await observed.started.reached("the function's start");
      await session.cancelAsync();
    }
  }
  return outcome(() => stream.result());
}

/** The options of the case's session: the ones it gives, none by default. */
function sessionOptions(spec) {
  return {
    ...(spec.mode !== undefined ? { mode: spec.mode } : {}),
    ...(spec.interactive !== undefined ? { interactive: spec.interactive } : {}),
  };
}

/** Every prompt as a turn of one session. */
function driveSession(spec, store) {
  const observed = new Observed(spec);
  const permissions = [];
  const answers = [...(spec.answers ?? [])];
  const session = observed.agent(store).startSession(sessionOptions(spec));
  let turns;
  try {
    turns = spec.prompts.map((prompt) => turn(observed, session, prompt, answers, permissions));
  } finally {
    session.close();
  }
  const out = { turns, permissions, function_cancelled: false, ...observed.report() };
  if (spec.as_in_run) { // the same agent and prompts through `run`: the same outcome, functions, policy requests and events
    const run = new Observed(spec);
    const agent = run.agent(undefined);
    const same = (left, right) => JSON.stringify(left) === JSON.stringify(right);
    out.as_in_run = {
      turns: same(spec.prompts.map((prompt) => outcome(() => agent.run(prompt))), turns),
      calls: same(run.calls, observed.calls), policy: same(run.policy, observed.policy), events: same(run.events, observed.events),
    };
  }
  return out;
}

/** The first prompt is cancelled while its function runs; the session then answers the others. */
async function driveCancel(spec, store) {
  const observed = new Observed(spec);
  const session = await observed.agent(store).startSessionAsync();
  const turns = [];
  try {
    for (const [index, prompt] of spec.prompts.entries()) turns.push(await turnAsync(observed, session, prompt, index === 0));
    if (observed.calls.length > 0) await observed.cancelSeen.reached("the function's cancellation");
  } finally {
    await session.closeAsync();
  }
  // Whether the abandoned call's late result or Rust's note about it is in the history is a race the case does not decide.
  const { tool_results: _results, ...report } = observed.report();
  return { turns, permissions: [], function_cancelled: observed.cancelled, ...report };
}

/** One agent, one session per prompt, both turns at once. */
async function driveTwoSessions(spec, store) {
  const observed = new Observed(spec);
  const agent = observed.agent(store);
  const sessions = [];
  for (const _prompt of spec.prompts) sessions.push(await agent.startSessionAsync());
  const turns = await Promise.all(sessions.map((session, index) => turnAsync(observed, session, spec.prompts[index], false)));
  for (const session of sessions) await session.closeAsync();
  return { turns, calls: observed.calls.sort() };
}

/** A session started by the first of `agents` (each a list of tools) and loaded by every later one from the store reopened on the same file;
 * one prompt per agent. */
function driveLoad(spec, store, path) {
  const [turns, permissions, answers, ids, reports] = [[], [], [...(spec.answers ?? [])], [], []];
  for (const [index, tools] of spec.agents.entries()) {
    const opened = index === 0 ? store : new Persistence({ path });
    const observed = new Observed(spec);
    const agent = observed.agent(opened, tools);
    const session = index === 0 ? agent.startSession(sessionOptions(spec)) : agent.loadSession(ids[0]);
    ids.push(session.id());
    turns.push(turn(observed, session, spec.prompts[index], answers, permissions));
    session.close();
    opened.close();
    reports.push(observed.report());
  }
  return {
    turns, permissions, same_session: new Set(ids).size === 1, calls: reports.map((report) => report.calls),
    offered: reports.map((report) => report.offered), tool_results: reports.at(-1).tool_results,
  };
}

/** The session API of `serveHttp`, driven by a plain HTTP client. */
async function driveHttp(spec, store) {
  const observed = new Observed(spec);
  const server = observed.agent(store).serveHttp({ port: 0, auth_token: "conformance" });
  const address = server.address();
  const post = async (path, body) => {
    const response = await fetch(`http://${address.host}:${address.port}${path}`, {
      method: "POST", body: JSON.stringify(body), signal: AbortSignal.timeout(WAIT * 1000),
      headers: { "Content-Type": "application/json", Authorization: "Bearer conformance" },
    });
    return { status: response.status, text: await response.text() };
  };
  let created, prompted;
  try {
    created = await post("/api/sessions", {});
    prompted = await post(`/api/sessions/${JSON.parse(created.text).session_id}/prompt`, { text: spec.prompts[0] });
  } finally {
    await server.closeAsync();
  }
  const events = sseEvents(prompted.text);
  const of = (kind) => events.filter((event) => event.kind === kind).map((event) => event.payload);
  return {
    status: [created.status, prompted.status], calls: observed.calls,
    tool_results: of("tool_end").map(({ name, status, result }) => ({ name, status, result })),
    text: of("token").map((payload) => payload.text).join(""), stop_reason: of("turn_end").map((payload) => payload.stop_reason),
  };
}

/** Every event of a Server-Sent Events reply. */
function sseEvents(text) {
  return text.split("\n").filter((line) => line.startsWith("data: ")).map((line) => JSON.parse(line.slice("data: ".length)));
}

/** A client of the Agent Client Protocol over a child process's standard input and output, one JSON-RPC message per line. */
class AcpClient {
  constructor() {
    this.child = spawn(process.execPath, process.argv.slice(1), {
      stdio: ["pipe", "pipe", "inherit"], env: { ...process.env, [ACP_CHILD]: "1" },
    });
    this.exited = new Promise((resolve) => this.child.on("exit", resolve));
    this.watchdog = setTimeout(() => this.child.kill("SIGKILL"), 2 * WAIT * 1000); // a child that never answers ends the reads below
    this.lines = createInterface({ input: this.child.stdout })[Symbol.asyncIterator]();
    this.nextId = 0;
    this.updates = [];
  }

  async request(method, params) {
    this.nextId += 1;
    this.child.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", id: this.nextId, method, params })}\n`);
    for (;;) {
      const { value: line, done } = await this.lines.next();
      if (done) throw new Error(`the ACP server ended before it answered ${method}`);
      const message = JSON.parse(line);
      if (message.method === "session/update") this.updates.push(message.params.update);
      else if (message.id === this.nextId && message.method === undefined) return message;
    }
  }

  async close() {
    this.child.stdin.end();
    const code = await this.exited;
    clearTimeout(this.watchdog);
    return code;
  }
}

/** The child process of `driveAcp`: the agent of the case, served on standard input and output until the client closes them. */
export function acpChild(spec) {
  new Observed(spec).agent(undefined).serveAcp();
}

async function driveAcp(spec, folder) {
  const client = new AcpClient();
  const initialized = await client.request("initialize", { protocolVersion: 1, clientCapabilities: {} });
  const created = await client.request("session/new", { cwd: folder, mcpServers: [] });
  const answered = await client.request("session/prompt", { sessionId: created.result.sessionId, prompt: [{ type: "text", text: spec.prompts[0] }] });
  const exitCode = await client.close();
  const of = (kind) => client.updates.filter((update) => update.sessionUpdate === kind);
  return {
    protocol_version: initialized.result.protocolVersion,
    tool_results: of("tool_call_update").map((update) => ({ status: update.status, result: update.rawOutput })),
    text: of("agent_message_chunk").map((update) => update.content.text).join(""),
    stop_reason: answered.result?.stopReason ?? null, error: answered.error?.message ?? null, exit_code: exitCode,
  };
}

/** The observation of a `session_functions` case; an agent the SDK or Rust refuses gives the refusal's code and whether it names the member. */
export async function sessionFunctions(testCase) {
  const spec = testCase.session;
  const folder = testCase.storage_path;
  mkdirSync(folder, { recursive: true });
  const path = join(folder, "sessions.db");
  if (spec.drive === "acp") return driveAcp(spec, folder);
  const store = new Persistence({ path });
  try {
    if (spec.drive === "two_sessions") return await driveTwoSessions(spec, store);
    if (spec.drive === "load") return driveLoad(spec, store, path);
    if (spec.drive === "http") return await driveHttp(spec, store);
    if (spec.drive === "cancel") return await driveCancel(spec, store);
    return driveSession(spec, store);
  } catch (error) {
    if (!(error instanceof IshError)) throw error;
    return { refused: error.code, names_the_member: ["persistence_hooks", "host_persistence"].some((name) => error.message.includes(name)) };
  } finally {
    store.close();
  }
}
