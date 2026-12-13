// Every call form on the Agent and on IshClient (an AgentRequest), the registration methods, every host callback kind
// in a client request, the host draft model, and the blocking and asynchronous forms of the workflow, side-effect,
// policy-engine and host-handler calls. The behaviour is Rust's; these tests check the TypeScript SDK reaches it.
import assert from "node:assert/strict";
import test from "node:test";
import {
  Agent, AgentRequest, AsyncHandlerInSyncCallError, BlockingCallInAsyncContextError, DataPlanePolicy, DurableWorkflow,
  HostSubagent, IshClient, PersistenceStore, TransactionalSideEffect,
} from "../dist/index.js";
import { hostModel } from "./fixtures/host-model.mjs";

const reply = (content, calls = []) => ({ content, tool_calls: calls, prompt_tokens: 1, completion_tokens: 1 });
const call = (name, args = {}) => ({ id: "c1", name, arguments: args });
/** A synchronous host model that calls `name` once with `args`, then answers "done"; `requests` records its requests. */
const scripted = (name, args = { value: "x" }) => {
  const requests = [];
  return { requests, generate: (request) => (requests.push(request), requests.length === 1 && name ? reply("", [call(name, args)]) : reply("done")) };
};
const echo = (calls = []) => ({
  name: "echo", description: "Echo a value", parameters: { type: "object", properties: { value: { type: "string" } } },
  execute: (args) => (calls.push(args), "echo:ok"),
});
const later = (value) => new Promise((resolve) => setTimeout(() => resolve(value), 5));
const types = (events) => events.map((event) => event.event_type);
const frameType = (frame) => /^event: ([^\n]*)\n/.exec(frame)?.[1];
const collect = async (items) => { const out = []; for await (const item of items) out.push(item); return out; };
const toolNames = (request) => (request?.tools ?? []).map((tool) => tool.function?.name ?? tool.name).sort();

test("IshClient has every agent call form, and each gives the Agent's events and result", async () => {
  const client = new IshClient();
  const agentOf = () => new Agent(client, { model_provider: hostModel(scripted("echo")), tools: [echo()] });
  const requestOf = () => new AgentRequest({ user_prompt: "go", model_provider: hostModel(scripted("echo")) }).addTool(echo());
  const expected = ["tool_start", "tool_end", "token", "done"];
  for (const [target, first] of [[() => agentOf(), "go"], [() => client, null]]) {
    const arg = () => first ?? requestOf();
    assert.equal(target().run(arg()).content, "done");
    assert.equal((await target().runAsync(arg())).content, "done");
    assert.deepEqual(types([...target().stream(arg())]), expected);
    assert.deepEqual(types(await collect(target().streamAsync(arg()))), expected);
    const pushed = [], pushedAsync = [];
    assert.equal(target().streamTo(arg(), (event) => pushed.push(event)).content, "done");
    assert.equal((await target().streamToAsync(arg(), (event) => pushedAsync.push(event))).content, "done");
    assert.deepEqual(types(pushed), expected);
    assert.deepEqual(types(pushedAsync), expected);
    assert.deepEqual([...target().streamSse(arg())].map(frameType), expected);
    assert.deepEqual((await collect(target().streamSseAsync(arg()))).map(frameType), expected);
    const frames = [], framesAsync = [];
    assert.equal(target().streamSseTo(arg(), (frame) => frames.push(frame)).content, "done");
    assert.equal((await target().streamSseToAsync(arg(), (frame) => framesAsync.push(frame))).content, "done");
    assert.deepEqual(frames.map(frameType), expected);
    assert.deepEqual(framesAsync.map(frameType), expected);
  }
  client.close();
});

test("the policy forms take one policy shape on the Agent and the client: a value, or a promise in the Async forms", async () => {
  const client = new IshClient();
  for (const object of ["agent", "client"]) {
    const counts = [];
    const make = () => (object === "agent"
      ? [new Agent(client, { model_provider: hostModel(scripted("echo")), tools: [echo()], sanitize_literal_arguments: true }), "go"]
      : [client, new AgentRequest({ user_prompt: "go", model_provider: hostModel(scripted("echo")), sanitize_literal_arguments: true }).addTool(echo())]);
    const counted = (answer) => { let n = 0; counts.push(() => n); return () => (n += 1, answer()); };
    let [target, first] = make();
    assert.equal(target.runWithPolicy(first, counted(() => true)).content, "done");
    [target, first] = make();
    assert.equal(target.streamWithPolicy(first, () => {}, counted(() => ({ allowed: true }))).content, "done");
    for (const answer of [() => true, () => later(true)]) {
      [target, first] = make();
      assert.equal((await target.runWithPolicyAsync(first, counted(answer))).content, "done");
      [target, first] = make();
      assert.equal((await target.streamWithPolicyAsync(first, () => {}, counted(answer))).content, "done");
    }
    assert.ok(counts.every((count) => count() === counts[0]() && count() > 0));
    [target, first] = make();
    assert.throws(() => target.runWithPolicy(first, () => later(true)), AsyncHandlerInSyncCallError);
  }
  client.close();
});

test("the Agent and the AgentRequest register tools, workflows and subagents one at a time and as lists", async () => {
  const client = new IshClient();
  const tools = () => [echo(), { ...echo(), name: "lookup" }];
  const workflows = () => [{ ...echo(), name: "publish" }];
  const subagents = () => [{ name: "helper", description: "Helps", instructions: "Help." }];
  const single = (target) => {
    for (const tool of tools()) target.addTool(tool);
    for (const workflow of workflows()) target.addWorkflow(workflow);
    for (const subagent of subagents()) target.addSubagent(subagent);
    return target;
  };
  const list = (target) => target.addTools(tools()).addWorkflows(workflows()).addSubagents(subagents());
  const seen = [];
  for (const register of [single, list]) {
    let model = scripted();
    register(new Agent(client, { model_provider: hostModel(model) })).run("go");
    seen.push(toolNames(model.requests[0]));
    model = scripted();
    await client.runAsync(register(new AgentRequest({ user_prompt: "go", model_provider: hostModel(model) })));
    seen.push(toolNames(model.requests[0]));
  }
  assert.deepEqual(seen[0], ["echo", "lookup", "publish", "task"]);
  assert.ok(seen.every((names) => JSON.stringify(names) === JSON.stringify(seen[0])));
  client.close();
});

test("a client request carries host subagents, the lifecycle hook and host persistence", async () => {
  const client = new IshClient();
  const delegated = [], stages = [], traces = [];
  const request = () => new AgentRequest({
    user_prompt: "go", model_provider: hostModel(scripted("task", { subagent_name: "helper", prompt: "work" })),
    lifecycle: (event) => { stages.push(event.event ?? event.stage ?? "event"); },
    host_persistence: { startTrace: (fields) => { traces.push(fields.trace_id); } },
  }).addSubagent(new HostSubagent({ name: "helper", description: "Helps", execute: (task) => (delegated.push(task), "helped") }));
  assert.equal(client.run(request()).content, "done");
  assert.equal((await client.runAsync(request())).content, "done");
  assert.deepEqual(delegated, ["work", "work"]);
  assert.ok(stages.length > 0);
  assert.equal(traces.length, 2);
  client.close();
});

test("a host draft model serves Rust's __ish_draft_model requests, synchronously or asynchronously", async () => {
  const client = new IshClient();
  for (const asynchronous of [false, true]) {
    const drafts = [];
    const draft = { generate: (request) => (drafts.push(request), asynchronous ? later(reply("draft")) : reply("draft")) };
    const options = { model_provider: hostModel(scripted("echo")), tools: [{ ...echo(), read_only: true }], draft_model_provider: hostModel(draft) };
    const result = asynchronous ? await new Agent(client, options).runAsync("go") : new Agent(client, options).run("go");
    assert.equal(result.content, "done");
    assert.ok(drafts.length > 0);
  }
  const pending = { generate: () => later(reply("draft")) };
  assert.throws(() => new Agent(client, { model_provider: hostModel(scripted("echo")), tools: [{ ...echo(), read_only: true }], draft_model_provider: hostModel(pending) }).run("go"),
    AsyncHandlerInSyncCallError);
  client.close();
});

test("durable workflow runs, host steps and side effects have a blocking form and an Async form", async () => {
  const client = new IshClient();
  const store = new PersistenceStore(client, { mode: "Memory" });
  try {
    const graph = (id) => new DurableWorkflow(new IshClient(), id, { persistence: store }).entry("start").addStep("start", () => ({ value: 7 }))
      .addEdge("start", "END");
    assert.equal(graph("blocking").run({}).state.value, 7);
    assert.equal((await graph("async").runAsync({})).state.value, 7);
    const pendingStep = new DurableWorkflow(new IshClient(), "pending", { persistence: store }).entry("start").addStep("start", () => later({ value: 1 }))
      .addEdge("start", "END");
    assert.throws(() => pendingStep.run({}), AsyncHandlerInSyncCallError);
    const workflow = new DurableWorkflow(new IshClient(), "steps", { persistence: store });
    assert.equal(workflow.runHostStep({ stepName: "a", stepKey: "a", input: { n: 1 } }, (input) => ({ seen: input.n })).output.seen, 1);
    assert.equal((await workflow.runHostStepAsync({ stepName: "b", stepKey: "b", input: { n: 2 } }, async (input) => ({ seen: input.n }))).output.seen, 2);
    const effect = new TransactionalSideEffect(store);
    const request = (key) => ({ intentId: key, stepId: key, idempotencyKey: key, toolName: "charge", arguments: {}, capabilityTier: "StableIdempotency" });
    assert.ok(effect.execute(request("e1"), () => ({ charged: true })));
    assert.ok(await effect.executeAsync(request("e2"), async () => ({ charged: true })));
  } finally {
    store.close();
    client.close();
  }
});

test("a blocking workflow run serves the workflow's host storage connector on the calling thread", () => {
  const client = new IshClient();
  const records = new Map();
  const at = (collection, key) => `${collection}/${key}`;
  const connector = {
    get: (collection, key) => records.get(at(collection, key)) ?? null,
    put: (collection, key, record) => { records.set(at(collection, key), record); },
    putIf: (collection, key, record, revision) => {
      const current = records.get(at(collection, key));
      if (revision === undefined ? current !== undefined : current?.revision !== revision) return false;
      records.set(at(collection, key), record);
      return true;
    },
    scan: (collection) => [...records.entries()].filter(([key]) => key.startsWith(`${collection}/`)).map(([, record]) => record),
    delete: (collection, key) => records.delete(at(collection, key)),
  };
  const synchronous = client.openStorageConnector(connector, { mode: "Memory" });
  const pending = client.openStorageConnector(Object.fromEntries(Object.entries(connector)
    .map(([name, method]) => [name, async (...args) => method(...args)])), { mode: "Memory" });
  const run = (store, id) => new DurableWorkflow(new IshClient(), id, { persistence: store }).entry("start").addStep("start", () => ({ value: 1 }))
    .addEdge("start", "END").run({});
  try {
    assert.equal(run(synchronous, "sync-connector").state.value, 1);
    assert.ok(records.size > 0);
    assert.throws(() => run(pending, "async-connector"), AsyncHandlerInSyncCallError);
  } finally {
    synchronous.close();
    pending.close();
    client.close();
  }
});

test("IshClient runs a workflow graph whose steps the host serves, blocking and asynchronously", async () => {
  const client = new IshClient();
  const store = new PersistenceStore(client, { mode: "Memory" });
  const graph = new DurableWorkflow(new IshClient(), "shape", { persistence: store }).entry("start").addStep("start", () => ({})).addEdge("start", "END").graph();
  try {
    const blocking = client.workflowGraphRunHandlers({ handle: store.handle, workflow_id: "g-blocking", graph, initial_state: {} }, { start: () => ({ value: 3 }) });
    const viaAsync = await client.workflowGraphRunHandlersAsync({ handle: store.handle, workflow_id: "g-async", graph, initial_state: {} }, { start: async () => ({ value: 3 }) });
    assert.deepEqual(blocking.state, viaAsync.state);
    assert.equal(blocking.state.value, 3);
  } finally {
    store.close();
    client.close();
  }
});

test("callWithHandlers and the WithEngine calls have a blocking form and an Async form", async () => {
  const client = new IshClient();
  const policy = new DataPlanePolicy(client);
  try {
    const blocking = policy.checkWithEngine({ sourceTool: "a", targetTool: "b", payload: "p" }, { policyEngine: () => true });
    const viaAsync = await policy.checkWithEngineAsync({ sourceTool: "a", targetTool: "b", payload: "p" }, { policyEngine: async () => true });
    assert.deepEqual(blocking, viaAsync);
    assert.throws(() => policy.checkWithEngine({ sourceTool: "a", targetTool: "b", payload: "p" }, { policyEngine: () => later(true) }),
      AsyncHandlerInSyncCallError);
  } finally {
    policy.close?.();
    client.close();
  }
});

test("Rust's blocking_call_in_async_context error reaches the typed error", () => {
  const client = new IshClient();
  assert.throws(() => client.hostBlockingCallInAsyncContext({ call: "Agent.run" }), (error) => error instanceof BlockingCallInAsyncContextError
    && error.code === "blocking_call_in_async_context" && error.details.call === "Agent.run");
  client.close();
});

test("McpServer, A2ARouter and ACPServer calls have a blocking form and an Async form", async () => {
  const { McpServer, A2ARouter, ACPServer } = await import("../dist/index.js");
  const client = new IshClient();
  const mcp = new McpServer(client, "parity");
  const router = new A2ARouter(client);
  try {
    mcp.addTool({ name: "echo", description: "Echo", inputSchema: { type: "object", properties: {} } }, () => "sync");
    const call = { jsonrpc: "2.0", id: 1, method: "tools/call", params: { name: "echo", arguments: {} } };
    assert.deepEqual(mcp.handleRequest(call), await mcp.handleRequestAsync(call));
    router.registerEndpoint("worker", (message) => `got ${message.payload.task}`);
    const blocking = router.request("client", "worker", "delegate", { task: "a" });
    const viaAsync = await router.requestAsync("client", "worker", "delegate", { task: "a" });
    assert.deepEqual([blocking.status, blocking.result], ["dispatched", "got a"]);
    assert.deepEqual([viaAsync.status, viaAsync.result], ["dispatched", "got a"]);
    router.registerEndpoint("slow", () => later("late"));
    assert.throws(() => router.request("client", "slow", "delegate", {}), AsyncHandlerInSyncCallError);
    assert.equal((await router.requestAsync("client", "slow", "delegate", {})).result, "late");
    for (const answer of [(prompt) => `echo ${prompt}`, (prompt) => later(`echo ${prompt}`)]) {
      const acp = new ACPServer(client);
      acp.setRunner(answer);
      try {
        const created = acp.handleRpc(JSON.stringify({ jsonrpc: "2.0", id: 1, method: "session/create" }));
        const prompt = JSON.stringify({ jsonrpc: "2.0", id: 2, method: "session/prompt",
          params: { sessionId: created.result.sessionId, prompt: [{ type: "text", text: "hi" }] } });
        const viaAsyncRpc = await acp.handleRpcAsync(prompt);
        assert.ok(viaAsyncRpc.result);
        // Rust answers a failed ACP turn with a JSON-RPC error carrying the code.
        if (answer("x") instanceof Promise) assert.equal(acp.handleRpc(prompt).error.data.code, "async_handler_in_sync_call");
        else assert.deepEqual(Object.keys(acp.handleRpc(prompt)), Object.keys(viaAsyncRpc));
      } finally {
        acp.close();
      }
    }
  } finally {
    router.close();
    mcp.close?.();
    client.close();
  }
});
