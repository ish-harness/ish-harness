// The case kind `session_functions`: an agent's own functions in its sessions, through the public surface of the SDK (`Agent.startSession`,
// `loadSession`, `serveHttp`, `serveAcp`). The member `session` of a case says what the agent has, what its model answers and how the
// session is driven; every runner reports the same observation.
import { spawn } from "node:child_process";
import { existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { createInterface } from "node:readline";
import { setImmediate as nextRound } from "node:timers/promises";
import { setFlagsFromString } from "node:v8";
import { runInNewContext } from "node:vm";
import { Agent, AsyncTool, Persistence, Sandbox, SecretMasker, Subagent, Tool } from "../../typescript/dist/index.js";
import { IshError } from "../../typescript/dist/errors.js";

const WAIT = 30; // seconds: the longest any wait takes before the case fails
export const ACP_CHILD = "ISH_CONFORMANCE_ACP_CHILD";
const BEHAVIOURS = ["answer", "meet", "wait_for_cancel", "throw", "call_session"]; // what a function of the case does; `answer` when it names none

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
    this.session = undefined; // the session the function of `call_session` calls
    this.sessionCalls = [];
    this.token = ""; // what stands for the case's `secret` wherever the model can see it
    this.started = new Latch();
    this.cancelled = false;
    this.cancelSeen = new Latch();
    this.meeting = new Latch();
  }

  record(item, args) {
    const given = args.order ?? args.prompt;
    this.calls.push(`${item.name} ${given}`);
    return item.result ?? `${item.name} handled ${given}`;
  }

  /** A function that answers, throws or calls its own session, without waiting. */
  answer(item, args) {
    const answer = this.record(item, args);
    if (item.behaviour === "throw") throw new Error(`${item.name} failed on ${args.order ?? args.prompt}`);
    if (item.behaviour === "call_session") for (const call of item.session_calls) this.sessionCalls.push(callSession(this.session, call));
    return answer;
  }

  /** Returns only while the other session's call is in flight too. */
  async meet(item, args) {
    const answer = this.record(item, args);
    if (this.calls.length === 2) this.meeting.open();
    await this.meeting.reached("the other call");
    return answer;
  }

  async waitForCancel(item, args, cancellation) {
    const answer = this.record(item, args);
    this.started.open();
    this.cancelled = await cancellation.wait(WAIT);
    this.cancelSeen.open();
    return answer;
  }

  /** The first entry of `model` whose `match` (and `requires`, when it has one) is in the messages answers; an argument `$secret` is the token
   * of the case's secret. */
  model(request) {
    const text = JSON.stringify(request.messages);
    this.requests.push(request);
    const reply = this.spec.model.find((entry) => text.includes(entry.match) && text.includes(entry.requires ?? ""));
    if (reply.throw !== undefined) throw new Error(reply.throw);
    const given = (args) => Object.fromEntries(Object.entries(args).map(([name, value]) => [name, value === "$secret" ? this.token : value]));
    return { content: reply.content, tool_calls: (reply.tool_calls ?? []).map((call) => ({ ...call, arguments: given(call.arguments) })) };
  }

  decide(request) {
    this.policy.push({ action: request.action, target_tool: request.target_tool, payload: request.payload });
    if (this.spec.policy_throws !== undefined) throw new Error(this.spec.policy_throws);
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
      subagents: (spec.subagents ?? []).map((item) => this.subagent(item)),
      ...(spec.model !== undefined
        ? { model_handler: (request) => this.model(request) }
        : { model_config: { provider: "openai_chat", name: "gpt-4.1", base_url: process.env.ISH_CONFORMANCE_MOCK_URL, api_key: "conformance-test-key" } }),
      ...(spec.policy_denies !== undefined || spec.policy_throws !== undefined ? { policy_handler: (request) => this.decide(request), sanitize_literal_arguments: true } : {}),
      ...(spec.on_event !== undefined ? { on_event: (event) => this.event(event) } : {}),
      ...(spec.max_tool_result_chars !== undefined ? { max_tool_result_chars: spec.max_tool_result_chars } : {}),
      ...(spec.operation_tools !== undefined ? { context_tools: spec.operation_tools } : {}), // tools Rust runs itself, as descriptors
      ...(spec.persistence_hooks ? { persistence_hooks: { start_trace: () => null } } : {}),
    });
  }

  subagent(item) {
    if (![undefined, "answer", "throw", "call_session"].includes(item.behaviour)) throw new Error(`unknown behaviour '${item.behaviour}' of '${item.name}'`);
    return new Subagent(item.name, item.description, (args) => this.answer(item, args));
  }

  tool(item) {
    if (!BEHAVIOURS.includes(item.behaviour ?? "answer")) throw new Error(`unknown behaviour '${item.behaviour}' of '${item.name}'`);
    const given = ["read_only", "requires_approval", "mutates", "secret_inputs", "max_result_chars"].filter((name) => item[name] !== undefined);
    const options = Object.fromEntries(given.map((name) => [name, item[name]]));
    if (item.behaviour === "meet") {
      return new AsyncTool(item.name, item.description, "order: string", (args) => this.meet(item, args), options);
    }
    if (item.behaviour === "wait_for_cancel") {
      return new AsyncTool(item.name, item.description, "order: string", (args, cancellation) => this.waitForCancel(item, args, cancellation), options);
    }
    return new Tool(item.name, item.description, "order: string", (args) => this.answer(item, args), options);
  }

  /** The tool results of its own turn (after the last user message) each model request carried. */
  resultsRead() {
    return this.requests.map(({ messages }) => {
      const last = messages.findLastIndex((message) => message.role === "user");
      return messages.slice(last).filter((message) => message.role === "tool").map((message) => message.content);
    });
  }

  /** What the functions saw: the calls in order, the policy requests, the tools offered with the first model request, the tool results
   * the last one carried, and what the session answered a function that called it. */
  report() {
    const offered = (this.requests[0]?.tools ?? []).map((tool) => tool.function.name).sort();
    const messages = this.requests.at(-1)?.messages ?? [];
    const results = messages.filter((message) => message.role === "tool").map((message) => message.content.map((part) => part.text).join(""));
    return {
      calls: [...this.calls], policy: this.policy, offered, tool_results: results, event_types: this.events.map((event) => event.type),
      session_calls: this.sessionCalls,
    };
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

/** What the session answers one call of a function that runs in its turn: a value, or the code of the error. */
function callSession(session, call) {
  try {
    if (call.call === "config") return { config: session.config().map(({ key, value }) => ({ key, value })) };
    if (call.call === "set_mode") return { mode: session.setMode(call.mode) };
    if (call.call === "prompt") {
      session.prompt(call.text);
      return { prompt: "started" };
    }
  } catch (error) {
    if (error instanceof IshError) return { code: error.code };
    throw error;
  }
  throw new Error(`unknown session call '${call.call}'`);
}

/** Collects what nothing refers to, and lets the finalizers run. */
async function collectGarbage() {
  setFlagsFromString("--expose_gc");
  await nextRound();
  runInNewContext("gc")();
  await nextRound();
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

/** One turn read by asynchronous calls, so asynchronous functions run meanwhile; `stop` is called while its function runs. */
async function turnAsync(observed, session, prompt, stop) {
  const stream = await session.promptAsync(prompt);
  for await (const event of stream) {
    if (stop !== undefined && event.event_type === "tool_start") {
      await observed.started.reached("the function's start");
      await stop();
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

/** A session of a new agent of the case, of which the caller keeps no reference. */
function startSession(observed, store, spec) {
  return observed.agent(store).startSession(sessionOptions(spec));
}

/** Every prompt as a turn of one session. */
async function driveSession(spec, store) {
  const observed = new Observed(spec);
  const permissions = [];
  const answers = [...(spec.answers ?? [])];
  const session = startSession(observed, store, spec);
  observed.session = session;
  let turns;
  try {
    if (spec.drop_agent) await collectGarbage(); // the session alone keeps the agent's functions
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
      tool_results: same(run.resultsRead(), observed.resultsRead()),
    };
  }
  return out;
}

/** The first turn is stopped while its function runs, by a cancel or a close of the session (the drive's name); then the other prompts. */
async function driveStopped(spec, store) {
  const observed = new Observed(spec);
  const session = await observed.agent(store).startSessionAsync();
  const closes = spec.drive === "close";
  const stop = () => (closes ? session.closeAsync() : session.cancelAsync());
  const turns = [];
  for (const [index, prompt] of spec.prompts.entries()) {
    try {
      turns.push(await turnAsync(observed, session, prompt, index === 0 ? stop : undefined));
    } catch (error) {
      if (!(error instanceof IshError)) throw error;
      turns.push({ code: error.code });
    }
  }
  if (observed.calls.length > 0) await observed.cancelSeen.reached("the function's cancellation");
  if (!closes) await session.closeAsync();
  return { turns, permissions: [], function_cancelled: observed.cancelled, ...observed.report() };
}

/** One turn whose model gives the function the token of the case's `secret`: the calls the function got, and the places that show the secret
 * or its token: the events of the turn, its permission requests, the log of the session, the file of the store and the model's history. */
function driveSecret(spec, folder) {
  const observed = new Observed(spec);
  const [events, questions, log] = [[], [], []];
  const answers = [...(spec.answers ?? [])];
  const path = join(folder, "sessions.db");
  const store = new Persistence({ path });
  const masker = new SecretMasker();
  let answered;
  try {
    observed.token = masker.register(spec.secret);
    const agent = observed.agent(store);
    agent.secret_masker = masker;
    const session = agent.startSession(sessionOptions(spec));
    try {
      const stream = session.prompt(spec.prompts[0]);
      for (const event of stream) {
        const asked = event.event_type === "permission_requested";
        (asked ? questions : events).push(JSON.stringify(event.data));
        if (asked) session.answerPermission(event.data.request_id, answers.shift());
      }
      answered = outcome(() => stream.result());
      const stored = session.events();
      for (const entry of stored) {
        log.push(JSON.stringify(entry.payload));
        if (entry.kind === "turn_end") break;
      }
      stored.close();
    } finally {
      session.close();
    }
  } finally {
    masker.close();
    store.close();
  }
  const places = { events, file: [readFileSync(path, "latin1")], history: observed.requests.map(({ messages }) => JSON.stringify(messages)), log, questions };
  const shown = (text) => Object.keys(places).filter((place) => places[place].some((item) => item.includes(text)));
  return { turn: answered, calls: observed.calls, secret_in: shown(spec.secret), token_in: shown(observed.token) };
}

/** One agent, one session per prompt, both turns at once. */
async function driveTwoSessions(spec, store) {
  const observed = new Observed(spec);
  const agent = observed.agent(store);
  const sessions = [];
  for (const _prompt of spec.prompts) sessions.push(await agent.startSessionAsync());
  const turns = await Promise.all(sessions.map((session, index) => turnAsync(observed, session, spec.prompts[index])));
  for (const session of sessions) await session.closeAsync();
  return { turns, calls: observed.calls.sort() };
}

/** A session started by the first of `agents` (each a list of tools) and loaded by every later one, each with a store of its own
 * on the same file; one prompt per agent. */
function driveLoad(spec, path) {
  const [turns, permissions, answers, ids, reports] = [[], [], [...(spec.answers ?? [])], [], []];
  for (const [index, tools] of spec.agents.entries()) {
    const store = new Persistence({ path });
    const observed = new Observed(spec);
    const agent = observed.agent(store, tools);
    const session = index === 0 ? agent.startSession(sessionOptions(spec)) : agent.loadSession(ids[0]);
    ids.push(session.id());
    turns.push(turn(observed, session, spec.prompts[index], answers, permissions));
    session.close();
    store.close();
    reports.push(observed.report());
  }
  return {
    turns, permissions, same_session: new Set(ids).size === 1, calls: reports.map((report) => report.calls),
    offered: reports.map((report) => report.offered), tool_results: reports.at(-1).tool_results,
  };
}

/** The folder of the case's sandbox, with its `files`. */
function writeFiles(spec, folder) {
  const root = join(folder, "work");
  for (const [name, text] of Object.entries(spec.files)) {
    mkdirSync(dirname(join(root, name)), { recursive: true });
    writeFileSync(join(root, name), text);
  }
  return root;
}

/** The text of each of the case's `files` now, null for one that is gone. */
function readFiles(spec, root) {
  const read = (path) => (existsSync(path) ? readFileSync(path, "utf8") : null);
  return Object.fromEntries(Object.keys(spec.files).map((name) => [name, read(join(root, name))]));
}

/** A session started in the folder `cwd`, which is then removed; each of `loads` loads it, with a `cwd` or none, and prompts it or is refused. */
function driveMovedFolder(spec, folder) {
  const observed = new Observed(spec);
  const root = writeFiles(spec, folder);
  const store = new Persistence({ path: join(folder, "sessions.db") });
  const sandbox = new Sandbox({ root_dir: root });
  const loads = [];
  try {
    const agent = observed.agent(store);
    agent.sandbox = sandbox;
    const first = agent.startSession({ cwd: spec.cwd });
    const started = first.id();
    first.close();
    rmSync(join(root, spec.cwd), { recursive: true });
    for (const load of spec.loads) {
      let session;
      try {
        session = load.cwd === undefined ? agent.loadSession(started) : agent.loadSession(started, { cwd: load.cwd });
      } catch (error) {
        if (!(error instanceof IshError)) throw error;
        loads.push({ refused: error.code, says_why: error.message.startsWith(load.refusal) && error.message.endsWith(load.advice ?? "") });
        continue;
      }
      try {
        const answered = turn(observed, session, load.prompt, [], []);
        loads.push({ same_session: session.id() === started, turn: answered, files: readFiles(spec, root) });
      } finally {
        session.close();
      }
    }
  } finally {
    sandbox.close();
    store.close();
  }
  return { loads, folder_came_back: existsSync(join(root, spec.cwd)), model_requests: observed.requests.length };
}

/** An agent with a sandbox that holds `files`; for each of `cwds` a session with that folder and the prompt, or the refusal of its start. */
function driveFolders(spec, folder) {
  const observed = new Observed(spec);
  const root = writeFiles(spec, folder);
  const store = new Persistence({ path: join(folder, "sessions.db") });
  const sandbox = new Sandbox({ root_dir: root });
  const sessions = [];
  try {
    const agent = observed.agent(store);
    agent.sandbox = sandbox;
    for (const cwd of spec.cwds) {
      let session;
      try {
        session = agent.startSession({ cwd });
      } catch (error) {
        if (!(error instanceof IshError)) throw error;
        sessions.push({ refused: error.code, names_the_cwd: error.message.startsWith(`cwd '${cwd}' `) });
        continue;
      }
      try {
        sessions.push(turn(observed, session, spec.prompts[0], [], []));
      } finally {
        session.close();
      }
    }
  } finally {
    sandbox.close();
    store.close();
  }
  return { sessions, files: readFiles(spec, root), model_requests: observed.requests.length, tool_results: observed.report().tool_results };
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

const DRIVES = { session: driveSession, cancel: driveStopped, close: driveStopped, two_sessions: driveTwoSessions, http: driveHttp };

async function drive(spec, folder) {
  const path = join(folder, "sessions.db");
  if (spec.drive === "acp") return driveAcp(spec, folder);
  if (spec.drive === "load") return driveLoad(spec, path);
  if (spec.drive === "folders") return driveFolders(spec, folder);
  if (spec.drive === "secret") return driveSecret(spec, folder);
  if (spec.drive === "moved_folder") return driveMovedFolder(spec, folder);
  if (!Object.hasOwn(DRIVES, spec.drive)) throw new Error(`unknown drive '${spec.drive}'`);
  const store = new Persistence({ path });
  try {
    return await DRIVES[spec.drive](spec, store);
  } finally {
    store.close();
  }
}

/** The observation of a `session_functions` case; an agent the SDK or Rust refuses gives the refusal's code and whether its message begins
 * with the name of the case's `refused_member`. */
export async function sessionFunctions(testCase) {
  const spec = testCase.session;
  mkdirSync(testCase.storage_path, { recursive: true });
  try {
    return await drive(spec, testCase.storage_path);
  } catch (error) {
    if (!(error instanceof IshError)) throw error;
    return { refused: error.code, names_the_member: spec.refused_member !== undefined && error.message.startsWith(`${spec.refused_member}: `) };
  }
}
