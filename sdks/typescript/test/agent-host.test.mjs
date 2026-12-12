// Host-subagent delegation, host request cancellation, host persistence, MCP agent tools, persistence.resolve and the
// AG-UI receive timeout: the behaviour is Rust's; these tests check the TypeScript SDK forwards it.
import assert from "node:assert/strict";
import { fileURLToPath } from "node:url";
import test from "node:test";
import { AGUIStream, Agent, AsyncHandlerInSyncCallError, HostSubagent, IshClient, McpClient, MetricsInterceptor, OTelInterceptor, PersistenceStore, resolvePersistence } from "../dist/index.js";
import { nativeAddon } from "../dist/generated/native.js";

const reply = (content, calls = []) => ({ content, tool_calls: calls, prompt_tokens: 1, completion_tokens: 1 });
const call = (name, args = {}, id = "c1") => ({ id, name, arguments: args });
const hasTool = (request) => request.messages.some((message) => message.role === "tool");
/** A host model that calls `name` once, then answers with the last tool result. */
const callsOnce = (name, args) => ({
  options: { name: "host" },
  generate: async (request) => (hasTool(request)
    ? reply(`done: ${request.messages.filter((m) => m.role === "tool").at(-1).content}`)
    : reply("", [call(name, args)])),
});
const delegate = (target) => callsOnce("task", { subagent_name: target, prompt: `work for ${target}` });
const abortedWith = (signal) => new Promise((resolve) => signal?.addEventListener("abort", () => resolve(signal.reason), { once: true }));
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

test("a host subagent's nested run carries the delegation, so Rust refuses a cycle A -> B -> A", async () => {
  const handled = [];
  const subagent = (name, run) => new HostSubagent({ name, description: `agent ${name}`, execute: run });
  const nested = (name, target) => async (task, context, signal) => {
    handled.push([name, task, signal instanceof AbortSignal]);
    return (await new Agent().runAsync(task, { name, model: delegate(target), subagents: [subagent(target, nested(target, name))] })).content;
  };
  // B ran (chain A -> B); its own `task` call back to A was refused by Rust before reaching the host. The refusal
  // (subagent_cycle) is fatal, as a refused depth is: it ends B's run and then A's.
  await assert.rejects(
    new Agent().runAsync("start", { name: "A", model: delegate("B"), subagents: [subagent("B", nested("B", "A"))] }),
    (error) => error.code === "subagent_cycle" && /Circular subagent delegation detected: A -> B/.test(error.message),
  );
  assert.deepEqual(handled, [["B", "work for B", true]]);
});

test("Rust enforces max_depth across nested host subagent runs", async () => {
  const errors = [];
  let created = 0;
  const level = () => {
    const name = `L${++created}`;
    return new HostSubagent({
      name,
      description: name,
      execute: async (task) => {
        const child = level();
        try {
          return (await new Agent().runAsync(task, { name, model: delegate(child.name), subagents: [child] })).content;
        } catch (error) {
          errors.push(error);
          throw error;
        }
      },
    });
  };
  const first = level();
  // subagent_depth_exceeded is fatal (Rust classifies the host failure report once): the root run ends with that code.
  await assert.rejects(new Agent().runAsync("go", { name: "root", max_depth: 2, model: delegate(first.name), subagents: [first] }),
    (error) => error.code === "subagent_depth_exceeded" && error.name === "RecursionDepthExceededError");
  assert.match(errors[0].message, /Subagent recursion depth 3 exceeded max_depth=2\. Delegation chain: root -> L1 -> L2/);
  assert.equal(errors[0].code, "subagent_depth_exceeded");
  assert.equal(created, 3); // root -> L1 -> L2 ran; L3 never did
});

test("an explicit delegation option is forwarded unchanged", async () => {
  await assert.rejects(
    new Agent().runAsync("go", { name: "A", model: callsOnce("none"), delegation: { depth: 2, max_depth: 5, chain: ["A", "B"] } }),
    { code: "subagent_cycle", message: "Circular subagent delegation detected: A -> B" },
  );
});

test("the host model receives a signal Rust aborts when it abandons the request; one-argument providers still work", async () => {
  // Kernel level: the per-request signal alone (no run signal is combined here) is aborted by __ish_cancel.
  const controller = new AbortController();
  let requestSignal;
  const started = new Promise((resolve) => {
    const model = (json, signal) => { requestSignal = signal; resolve(); return new Promise(() => undefined); };
    void nativeAddon.runAgentAsync(
      JSON.stringify({ user_prompt: "hi", model: { name: "host" } }), { model }, controller.signal,
    ).catch(() => undefined);
  });
  await started;
  assert.equal(requestSignal.aborted, false);
  const reason = abortedWith(requestSignal);
  controller.abort();
  assert.match(String((await reason).message), /ISH abandoned the host request/);

  // Agent level: generate(request, signal) sees the run's cancellation.
  const run = new AbortController();
  let seen;
  const pending = new Agent().runAsync("hi", {
    model: { options: { name: "host" }, generate: (request, signal) => { seen = signal; queueMicrotask(() => run.abort()); return abortedWith(signal).then(() => reply("late")); } },
  }, run.signal);
  await assert.rejects(pending);
  assert.equal(seen.aborted, true);
  assert.equal((await new Agent().runAsync("hi", { model: { generate: () => reply("one-arg") } })).content, "one-arg");
});

/** Runs `definition` as the only tool of a run cancelled 50 ms in; `order` records the tool's and the run's progress. */
async function cancelDuring(definition, order) {
  const run = new AbortController();
  const pending = new Agent().runAsync("go", { model: callsOnce(definition.name), tools: [definition] }, run.signal)
    .then(() => order.push("run finished"), () => order.push("run rejected"));
  await sleep(50);
  run.abort();
  await pending;
}

test("cancelling a run interrupts an in-flight read-only tool", async () => {
  // Kernel level: Rust abandons the read-only, unstaged call and the tool callback's own signal aborts.
  const controller = new AbortController();
  let toolSignal;
  const started = new Promise((resolve) => {
    let turn = 0;
    const model = async () => JSON.stringify(turn++ === 0 ? reply("", [call("look")]) : reply("never"));
    const tools = (json, signal) => { toolSignal = signal; resolve(); return new Promise(() => undefined); };
    const request = { user_prompt: "hi", model: { name: "host" }, tools: [{ name: "look", description: "d", parameters: { type: "object", properties: {} }, read_only: true }] };
    void nativeAddon.runAgentAsync(JSON.stringify(request), { model, tool: tools }, controller.signal).catch(() => undefined);
  });
  await started;
  const reason = abortedWith(toolSignal);
  controller.abort();
  assert.match(String((await reason).message), /abandoned the host request/);

  // Agent level: a read-only tool that never settles; the run still ends, and the tool's signal was aborted.
  const order = [];
  let readSignal;
  await cancelDuring({ name: "read", description: "r", parameters: { type: "object", properties: {} }, read_only: true,
    execute: (_args, signal) => { readSignal = signal; order.push("read started"); return new Promise(() => undefined); } }, order);
  assert.equal(readSignal.aborted, true);
  assert.deepEqual(order, ["read started", "run rejected"]);
});

// Rust's rule (cancellation_interrupts_in_flight = read_only && !staged): a mutating tool is awaited.
test("cancelling a run awaits an in-flight mutating tool", async () => {
  const order = [];
  await cancelDuring({ name: "write", description: "w", parameters: { type: "object", properties: {} }, read_only: false, mutates: true,
    execute: async () => { order.push("write started"); await sleep(200); order.push("write finished"); return "written"; } }, order);
  assert.deepEqual(order, ["write started", "write finished", "run rejected"]);
});

const SPAN_ID = /^sp_(model|tool)_tr_host_\d+_[0-9a-f]{6}$/;

function recordingPersistence(history) {
  const calls = [];
  let ended;
  const endedPromise = new Promise((resolve) => { ended = resolve; });
  return {
    calls,
    ended: endedPromise,
    persistence: {
      startTrace: (fields) => { calls.push(["start_trace", fields]); },
      getSessionHistory: async (fields) => { calls.push(["get_session_history", fields]); return history; },
      logSpan: (fields) => { calls.push(["log_span", fields]); },
      endTrace: (fields) => { calls.push(["end_trace", fields]); ended(fields); },
      saveSessionMessage: (fields) => { calls.push(["save_session_message", fields]); },
    },
  };
}

test("a host persistence object receives Rust's hooks in order with Rust's span ids and session history", async () => {
  const { calls, persistence } = recordingPersistence([{ role: "user", content: "earlier" }, { role: "assistant", content: "before" }]);
  const requests = [];
  const model = {
    options: { name: "host" },
    generate: async (request) => {
      requests.push(request);
      return hasTool(request) ? reply("finished") : reply("", [call("echo")]);
    },
  };
  const result = await new Agent().runAsync("p", {
    name: "keeper", trace_id: "tr_host", session_id: "sess-1", history: [{ role: "user", content: "caller turn" }],
    model, persistence,
    tools: [{ name: "echo", description: "d", parameters: { type: "object", properties: {} }, execute: () => "echoed" }],
  });
  assert.equal(result.content, "finished");
  const hooks = calls.map(([hook]) => hook);
  assert.deepEqual(hooks.slice(0, 2), ["start_trace", "get_session_history"]);
  const spans = calls.filter(([hook]) => hook === "log_span").map(([, fields]) => fields);
  assert.ok(spans.length >= 2);
  assert.equal(hooks.indexOf("end_trace"), 2 + spans.length);
  assert.ok(hooks.slice(3 + spans.length).every((hook) => hook === "save_session_message"));
  assert.ok(hooks.includes("save_session_message"));
  for (const span of spans) assert.match(span.span_id, SPAN_ID);
  assert.deepEqual(calls[0][1].trace_id, "tr_host");
  assert.equal(calls[0][1].agent_name, "keeper");
  assert.equal(calls[1][1].session_id, "sess-1");
  const first = JSON.stringify(requests[0].messages);
  assert.ok(first.indexOf("earlier") >= 0 && first.indexOf("earlier") < first.indexOf("caller turn"));
});

test("closing a stream early ends the host persistence trace as cancelled", async () => {
  const { calls, ended, persistence } = recordingPersistence(null);
  let toolSignal;
  const options = {
    trace_id: "tr_host", model: callsOnce("wait"), persistence,
    tools: [{ name: "wait", description: "w", parameters: { type: "object", properties: {} }, read_only: true,
      execute: (_args, signal) => { toolSignal = signal; return abortedWith(signal).then(() => "stopped"); } }],
  };
  for await (const event of new Agent().streamAsync("go", options)) {
    if (JSON.stringify(event).includes("wait")) break;
  }
  const fields = await ended;
  assert.equal(fields.status, "cancelled");
  assert.equal(calls[0][0], "start_trace");
  await sleep(10);
  assert.equal(toolSignal?.aborted ?? true, true);
});

test("McpClient.agentTools returns descriptors Rust runs as agent tools", async () => {
  const ish = new IshClient();
  const fixture = fileURLToPath(new URL("./fixtures/mcp-server.mjs", import.meta.url));
  const transport = new McpClient(ish, { command: [process.execPath, fixture] });
  try {
    const tools = transport.agentTools();
    assert.equal(tools.length, 1);
    assert.equal(tools[0].name, "echo");
    assert.equal(tools[0].operation, "mcp.transport.call");
    assert.equal(tools[0].arguments_field, "params.arguments");
    const result = await new Agent().runAsync("go", { model: callsOnce("echo", { value: 1 }), tools });
    assert.equal(result.content, "done: shared transport works");
  } finally {
    transport.close();
    ish.close();
  }
});

test("resolvePersistence opens a SQLite store or returns an existing one", () => {
  const ish = new IshClient();
  try {
    const opened = resolvePersistence(ish);
    assert.ok(opened instanceof PersistenceStore);
    assert.equal(resolvePersistence(ish, opened), opened);
    const named = resolvePersistence(ish, ":memory:", { mode: "Memory" });
    assert.notEqual(named.handle, opened.handle);
    assert.throws(() => resolvePersistence(ish, "postgres://db/x"), /not implemented/i);
    named.close();
    opened.close();
  } finally {
    ish.close();
  }
});

test("AGUIStream.receive waits up to timeoutMs for an event", () => {
  const ish = new IshClient();
  const stream = new AGUIStream(ish);
  try {
    const started = performance.now();
    assert.deepEqual(stream.receive({ timeoutMs: 80 }), { status: "empty" });
    assert.ok(performance.now() - started >= 70);
    assert.deepEqual(stream.receive(), { status: "empty" });
    stream.emit({ eventType: "token", data: "hi", timestamp: 1 });
    const read = stream.receive({ timeoutMs: 1000 });
    assert.equal(read.status, "event");
    assert.equal(read.event.data, "hi");
    assert.throws(() => stream.receive({ timeoutMs: 60001 }));
    stream.closeStream();
    assert.deepEqual(stream.receive({ timeoutMs: 1000 }), { status: "closed" });
  } finally {
    stream.close();
    ish.close();
  }
});

test("MetricsInterceptor and OTelInterceptor observers pass straight into an agent run", async () => {
  const ish = new IshClient();
  const metrics = new MetricsInterceptor(ish);
  const exporter = new OTelInterceptor(ish, { exportToMemory: true });
  try {
    const result = await new Agent().runAsync("hi", {
      model: { options: { name: "host" }, generate: async () => reply("hello") },
      lifecycle_observers: [metrics.observer(), exporter.observer()],
    });
    assert.equal(result.content, "hello");
    assert.ok(Object.keys(metrics.snapshot().calls).length > 0, "Rust fed the metrics observer");
    assert.ok(exporter.exportedSpans().length > 0, "Rust fed the OTel observer");
  } finally {
    exporter.close();
    metrics.close();
    ish.close();
  }
});

// The leftover agent surface (workflows, reasoning_effort, resume claims, streams with a policy): Rust's behaviour,
// forwarded by the TypeScript SDK.
const valueTool = (name, calls, execute = (args) => `${name}:${args.value}`) => ({
  name, description: `${name} tool`, parameters: { type: "object", properties: { value: { type: "string" } } },
  execute: (args) => (calls.push(name), execute(args)),
});
/** A synchronous host model: call 1 asks for `name`, then it answers "done"; every request is recorded. */
const syncModel = (name) => {
  const requests = [];
  return { requests, generate: (request) => (requests.push(request), requests.length === 1 ? reply("", [call(name, { value: "v" })]) : reply("done")) };
};

test("workflows are sent as wire workflows, served like tools and observed as workflow lifecycle events", async () => {
  const sent = [];
  const original = nativeAddon.runAgentAsync;
  nativeAddon.runAgentAsync = (json, ...rest) => (sent.push(JSON.parse(json)), original(json, ...rest));
  const metrics = new MetricsInterceptor(new IshClient());
  try {
    const calls = [], model = syncModel("publish");
    const result = await new Agent().runAsync("go", { model, tools: [valueTool("lookup", calls)], workflows: [valueTool("publish", calls)],
      lifecycle_observers: [metrics.observer({ events: ["after_tool"] })] });
    assert.equal(result.content, "done");
    assert.deepEqual(calls, ["publish"]);
    assert.deepEqual(sent[0].tools.map((tool) => tool.name), ["lookup"]);
    assert.deepEqual(sent[0].workflows.map((tool) => tool.name), ["publish"]);
    assert.deepEqual(sent[0].registered_tools, ["lookup", "publish"]);
    assert.deepEqual(model.requests[0].tools.map((tool) => tool.function?.name ?? tool.name), ["lookup", "publish"]);
    assert.deepEqual(metrics.snapshot().calls, { workflow: 1 });
    await assert.rejects(new Agent().runAsync("go", { model: syncModel("x"), tools: [valueTool("publish", [])], workflows: [valueTool("publish", [])] }),
      { message: "Duplicate tool name: publish" });
  } finally {
    nativeAddon.runAgentAsync = original;
    metrics.close();
  }
});

test("reasoning_effort is Rust's override of the model's for the run", async () => {
  const model = { options: { name: "host", reasoning_effort: "low" }, generate: syncModel("none").generate };
  const requests = [];
  model.generate = (request) => (requests.push(request), reply("done"));
  await new Agent().runAsync("go", { model, reasoning_effort: "high" });
  await new Agent().runAsync("go", { model });
  assert.deepEqual(requests.map((request) => request.options.reasoning_effort), ["high", "low"]);
});

test("the agent's resume claim and its reconciliation are Rust's, on the agent's persistence handle", () => {
  const ish = new IshClient();
  const store = new PersistenceStore(ish, { mode: "Memory" });
  try {
    const agent = new Agent({ persistence_handle: store.handle });
    ish.invoke("persistence.snapshot.save", { handle: store.handle, snapshot_id: "s1", payload: { snapshot_id: "s1", trace_id: "t1",
      status: "pending_approval", step_index: 0, history_json: "[]", pending_actions_json: '[{"id":"c1","name":"write","arguments":{}}]' } });
    assert.equal(agent.getResumeClaim("s1"), null);
    ish.invoke("handle.close", { handle: ish.approvalResumeSessionBegin({ persistence_handle: store.handle, snapshot_id: "s1" }).handle });
    assert.equal(agent.getResumeClaim("s1").status, "running");
    assert.equal(agent.reconcileResume("s1", "retry", true, true), true);
    assert.equal(agent.getResumeClaim("s1").status, "retry_authorized");
    assert.equal(agent.reconcileResume("missing", "completed", true), false);
    // Without a persistence handle Rust's handle error surfaces.
    assert.throws(() => new Agent().getResumeClaim("s1"));
  } finally {
    store.close();
    ish.close();
  }
});

test("IshClient streams serve host tools and a host model; the synchronous form refuses an asynchronous callback", async () => {
  const ish = new IshClient();
  const calls = [], events = [];
  const result = ish.streamTo({ user_prompt: "go", model: syncModel("echo"), tools: [valueTool("echo", calls)] }, (event) => events.push(event.event_type));
  assert.equal(result.content, "done");
  assert.deepEqual(calls, ["echo"]);
  assert.deepEqual(events, ["tool_start", "tool_end", "token", "done"]);
  const asyncTool = valueTool("echo", [], async () => "late");
  // Rust's rule in every SDK: a blocking call cannot await, so a pending result ends it with async_handler_in_sync_call.
  assert.throws(() => ish.streamWithPolicy({ user_prompt: "go", model: syncModel("echo"), tools: [asyncTool] },
    () => {}, () => true), (error) => error instanceof AsyncHandlerInSyncCallError && error.code === "async_handler_in_sync_call");
  // The asynchronous form serves it, and its signal cancels the run.
  const viaAsync = await ish.streamWithPolicyAsync({ user_prompt: "go", model: syncModel("echo"), tools: [asyncTool] }, () => {}, async () => true);
  assert.equal(viaAsync.content, "done");
  // IshClient.streamTo has its Async form too: same events, an asynchronous tool awaited.
  const asyncEvents = [];
  const streamed = await ish.streamToAsync({ user_prompt: "go", model: syncModel("echo"), tools: [asyncTool] }, (event) => asyncEvents.push(event.event_type));
  assert.equal(streamed.content, "done");
  assert.deepEqual(asyncEvents, events);
  assert.throws(() => ish.streamTo({ user_prompt: "go", model: syncModel("echo"), tools: [asyncTool] }, () => {}),
    (error) => error instanceof AsyncHandlerInSyncCallError);
  const controller = new AbortController();
  const waiting = valueTool("wait", [], () => new Promise(() => controller.abort()));
  await assert.rejects(ish.streamWithPolicyAsync({ user_prompt: "go", model: syncModel("wait"), tools: [{ ...waiting, read_only: true }] },
    () => {}, () => true, controller.signal), { code: "stream_cancelled" });
});

test("every agent call has a blocking form and an Async form that give the same run", async () => {
  const ish = new IshClient();
  const options = () => ({ model: syncModel("echo"), tools: [valueTool("echo", [])] });
  const types = (events) => events.map((event) => event.event_type);
  assert.equal(new Agent(options()).run("go").content, "done");
  assert.equal((await new Agent(options()).runAsync("go")).content, "done");
  const blocking = types([...new Agent(options()).stream("go")]), viaAsync = [];
  for await (const event of new Agent(options()).streamAsync("go")) viaAsync.push(event);
  assert.deepEqual(blocking, ["tool_start", "tool_end", "token", "done"]);
  assert.deepEqual(types(viaAsync), blocking);
  const frames = [...new Agent(options()).streamSse("go")], asyncFrames = [];
  for await (const frame of new Agent(options()).streamSseAsync("go")) asyncFrames.push(frame);
  assert.equal(frames.length, 4);
  assert.match(frames[0], /^event: tool_start\ndata: /);
  assert.deepEqual(asyncFrames.map((f) => f.split("\n")[0]), frames.map((f) => f.split("\n")[0]));
  // The client-level policy run: blocking, and asynchronous with an async policy.
  const decisions = [];
  const request = () => ({ user_prompt: "go", ...options() });
  assert.equal(ish.runWithPolicy(request(), (entry) => (decisions.push(entry.action), true)).content, "done");
  assert.equal((await ish.runWithPolicyAsync(request(), async () => true)).content, "done");
  ish.close();
});

test("the blocking stream is lazy and leaving it early closes the run", () => {
  const model = syncModel("echo");
  const stream = new Agent({ model, tools: [valueTool("echo", [])] }).stream("go");
  assert.equal(model.requests.length, 0);
  for (const event of stream) { assert.equal(event.event_type, "tool_start"); break; }
  // The agent stays usable after an early exit.
  assert.equal(new Agent({ model: syncModel("echo"), tools: [valueTool("echo", [])] }).run("go").content, "done");
});

test("a blocking call refuses a host handler that returns a promise with Rust's code; the Async form awaits it", async () => {
  const asyncTool = () => valueTool("echo", [], async () => "late");
  const refused = (error) => error instanceof AsyncHandlerInSyncCallError && error.code === "async_handler_in_sync_call";
  assert.throws(() => new Agent({ model: syncModel("echo"), tools: [asyncTool()] }).run("go"), refused);
  assert.throws(() => [...new Agent({ model: syncModel("echo"), tools: [asyncTool()] }).stream("go")], refused);
  assert.throws(() => new Agent({ model: { generate: async () => reply("done") } }).run("go"), refused);
  assert.throws(() => new IshClient().runWithPolicy({ user_prompt: "go", sanitize_literal_arguments: true, model: syncModel("echo"),
    tools: [valueTool("echo", [])] }, async () => true), (error) => error.code === "async_handler_in_sync_call");
  assert.equal((await new Agent({ model: syncModel("echo"), tools: [asyncTool()] }).runAsync("go")).content, "done");
});

test("tools, workflows and subagents register as option arrays or one at a time", async () => {
  const names = (model) => model.requests[0].tools.map((tool) => tool.function?.name ?? tool.name).sort();
  const listed = { requests: [], generate(request) { this.requests.push(request); return reply("done"); } };
  new Agent({ model: listed, tools: [valueTool("echo", []), valueTool("lookup", [])], workflows: [valueTool("publish", [])],
    subagents: [{ name: "helper", description: "Helps", instructions: "Help." }] }).run("go");
  const single = { requests: [], generate(request) { this.requests.push(request); return reply("done"); } };
  const agent = new Agent({ model: single });
  assert.equal(agent.addTool(valueTool("echo", [])).addTool(valueTool("lookup", [])), agent);
  agent.addWorkflow(valueTool("publish", [])).addSubagent({ name: "helper", description: "Helps", instructions: "Help." }).run("go");
  assert.deepEqual(names(single), names(listed));
  assert.deepEqual(names(listed), ["echo", "lookup", "publish", "task"]);
});
