// The unified error contract as the TypeScript SDK forwards it: Rust's lazy pull stream, one cancellation code
// (stream_cancelled) whether the signal aborts before or during a call, events.poll's cancellable wait, exact JSON numbers
// (bigint beyond 2^53; NaN reaches Rust, which rejects it) and the Rust-owned workflow approval raise.
import assert from "node:assert/strict";
import test from "node:test";
import { Agent, ApprovalRequiredError, CancelledError, DurableWorkflow, EventBus, InvalidArgumentError, IshClient, PersistenceStore }
  from "../dist/index.js";
import { hostModel } from "./fixtures/host-model.mjs";

const delay = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const reply = (content, calls = []) => ({ content, tool_calls: calls, prompt_tokens: 1, completion_tokens: 1 });
const tool = (name, execute) => ({ name, description: name, parameters: { type: "object", properties: {} }, read_only: true, execute });
/** A host model that calls `name` once, then answers; `calls` counts its turns. */
function scripted(name) {
  const counter = { calls: 0 };
  counter.model = { generate: async (request) => {
    counter.calls += 1;
    return request.messages.some((m) => m.role === "tool") ? reply("done") : reply("", [{ id: "1", name, arguments: {} }]);
  } };
  return counter;
}

const ishClient = new IshClient();

test("Agent.stream starts nothing until the first pull and yields Rust's events in order", async () => {
  const model = scripted("lookup");
  const stream = new Agent(ishClient, { model_provider: hostModel(model.model), tools: [tool("lookup", () => "found")] }).streamAsync("go");
  await delay(100);
  assert.equal(model.calls, 0);
  const types = [];
  for await (const event of stream) types.push(event.event_type);
  assert.equal(model.calls, 2);
  assert.equal(types.at(-1), "done");
});

test("leaving a stream early stops the run and waits for it; the consumer's own error is rethrown unchanged", async () => {
  let started = false, sawAbort = false;
  const slow = tool("lookup", (_args, signal) => new Promise((_resolve, reject) => {
    started = true;
    signal.addEventListener("abort", () => { sawAbort = true; reject(signal.reason); }, { once: true });
  }));
  for await (const _event of new Agent(ishClient, { model_provider: hostModel(scripted("lookup").model), tools: [slow] }).streamAsync("go")) break;
  // The loop exits only after Rust ended the run: a tool it had started was cancelled; none starts later.
  assert.equal(sawAbort, started);
  await delay(200);
  assert.equal(sawAbort, started);
  const mine = new Error("consumer stopped");
  await assert.rejects((async () => {
    for await (const _event of new Agent(ishClient, { model_provider: hostModel(scripted("lookup").model), tools: [slow] }).streamAsync("go")) throw mine;
  })(), (error) => error === mine);
});

test("an aborted signal gives Rust's stream_cancelled, before or during a call", async () => {
  const aborted = AbortSignal.abort();
  let modelCalled = false;
  const model = { generate: async () => { modelCalled = true; return reply("x"); } };
  await assert.rejects(new Agent(ishClient, { model_provider: hostModel(model) }).runAsync("go", aborted), (error) => error instanceof CancelledError && error.code === "stream_cancelled");
  await assert.rejects((async () => { for await (const _event of new Agent(ishClient, { model_provider: hostModel(model) }).streamAsync("go", aborted)); })(),
    (error) => error instanceof CancelledError && error.code === "stream_cancelled");
  assert.equal(modelCalled, false);
  const controller = new AbortController();
  let sawAbort = false;
  const wait = tool("wait", (_args, signal) => new Promise((_resolve, reject) => {
    signal.addEventListener("abort", () => { sawAbort = true; reject(signal.reason); }, { once: true });
    controller.abort();
  }));
  await assert.rejects(new Agent(ishClient, { model_provider: hostModel(scripted("wait").model), tools: [wait] }).runAsync("go", controller.signal),
    (error) => error instanceof CancelledError && error.code === "stream_cancelled");
  assert.equal(sawAbort, true);
});

test("EventBus.pollAsync waits up to waitMs for a message and its signal cancels the wait with stream_cancelled", async () => {
  const bus = new EventBus(new IshClient());
  try {
    const subscription = bus.subscribe({ pattern: "w.*" });
    setTimeout(() => bus.publish({ topic: "w.one", payload: { n: 1 } }), 50);
    const started = Date.now();
    const { messages } = await bus.pollAsync({ subscription, waitMs: 5000 });
    assert.deepEqual(messages.map((m) => JSON.parse(m)), [{ n: 1 }]);
    assert.ok(Date.now() - started < 4000);
    const controller = new AbortController();
    setTimeout(() => controller.abort(), 50);
    await assert.rejects(bus.pollAsync({ subscription: bus.subscribe({ pattern: "never" }), waitMs: 10_000 }, controller.signal),
      (error) => error instanceof CancelledError && error.code === "stream_cancelled");
    await assert.rejects(bus.pollAsync({ subscription, waitMs: 10_000 }, AbortSignal.abort()), (error) => error.code === "stream_cancelled");
  } finally {
    bus.close();
  }
});

test("JSON numbers: bigint beyond 2^53 is exact both ways; NaN and Infinity reach Rust, which rejects them", async () => {
  const bus = new EventBus(new IshClient());
  try {
    const subscription = bus.subscribe({ pattern: "n" });
    bus.publish({ topic: "n", payload: { n: 9007199254740993n } });
    const { messages } = bus.poll({ subscription });
    assert.match(messages[0], /"n":9007199254740993\b/);
    for (const n of [NaN, Infinity, -Infinity]) {
      assert.throws(() => bus.publish({ topic: "n", payload: { n } }), (error) => error instanceof InvalidArgumentError && error.code === "invalid_argument"
        && error.message === "payload contains a non-finite number (NaN or Infinity)");
    }
  } finally {
    bus.close();
  }
});

test("a workflow step needing approval: pending by default, Rust's ApprovalRequiredError with raiseOnPendingApproval", async () => {
  const client = new IshClient();
  const store = new PersistenceStore(client);
  const gate = (id, raise) => new DurableWorkflow(new IshClient(), id, { persistence: store }).raiseOnPendingApproval(raise).entry("gate")
    .addStep("gate", (input) => input, { requiresApproval: true }).addEdge("gate", "END").runAsync({ n: 0 });
  try {
    assert.equal((await gate("pending-default", undefined)).status, "pending_approval");
    await assert.rejects(gate("pending-raise", true), (error) => error instanceof ApprovalRequiredError
      && error.code === "approval_required" && error.message.startsWith("Approval required: ") && error.stepName === "gate");
  } finally {
    store.close();
    client.close();
  }
});
