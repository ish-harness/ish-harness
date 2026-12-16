import assert from "node:assert/strict";
import { test } from "node:test";
import * as ish from "../dist/index.js";
import { loadNative } from "../dist/native.js";
import { decode, report } from "../dist/runtime.js";
import { open } from "./support.mjs";

const { Cancellation, DurableWorkflow, ToolHandler, IshError } = ish;
const live = () => Number(loadNative().ish_ffi_cancellation_token_live_count());

function graph(client, nodes, state = {}) {
  const store = client.persistenceCreate({}).handle;
  const edges = Object.fromEntries(nodes.map((node, index) => [node.id, [index + 1 < nodes.length ? nodes[index + 1].id : "END"]]));
  return { handle: store, workflow_id: `wf_${Math.random().toString(16).slice(2)}`, initial_state: state, graph: { entry: nodes[0].id, max_steps: 5, edges, nodes } };
}

test("a Cancellation owns a Rust token: cancel() and isCancelled() go through the native token", () => {
  const native = loadNative();
  const before = live();
  const cancellation = new Cancellation();
  assert.equal(live(), before + 1);
  assert.equal(cancellation.isCancelled(), false);
  const other = new Cancellation();
  cancellation.cancel();
  cancellation.cancel();
  assert.equal(cancellation.isCancelled(), true);
  assert.equal(other.isCancelled(), false, "another Cancellation is untouched");
  assert.equal(native.ish_ffi_cancellation_token_is_cancelled_id(0), 0);
  let fired = 0;
  cancellation.onCancel(() => (fired += 1));
  assert.equal(fired, 1, "a callback registered after the cancel runs at once");
});

test("a synchronous handler polling its Cancellation sees a cancel delivered while it runs, and its token is released", () => {
  const client = open();
  const outer = new Cancellation();
  const request = graph(client, [{ id: "poll", handler: "poll" }, { id: "after", handler: "after" }]);
  const workflow = DurableWorkflow.borrow(client, request.handle, {});
  const before = live();
  let observed = false;
  const poll = ToolHandler.blocking((_name, _args, signal) => {
    assert.equal(signal.isCancelled(), false);
    outer.cancel();
    const started = Date.now();
    while (!signal.isCancelled() && Date.now() - started < 5000);
    observed = signal.isCancelled();
    return {};
  });
  assert.throws(() => workflow.runGraph(request, { poll, after: ToolHandler.blocking(() => ({})) }, undefined, outer), (error) => error instanceof IshError && error.code === "stream_cancelled");
  assert.equal(observed, true);
  assert.equal(live(), before, "the handler's request token was released");
});

test("a blocking call refuses a handler registered as asynchronous before it runs, and a blocking handler's promise after", () => {
  const client = open();
  const run = (handler) => {
    const request = graph(client, [{ id: "n", handler: "n" }]);
    return DurableWorkflow.borrow(client, request.handle, {}).runGraph(request, { n: handler }, undefined, undefined);
  };
  let invoked = 0;
  const refused = (error) => error instanceof IshError && error.code === "async_handler_in_sync_call";
  assert.throws(() => run(ToolHandler.asynchronous(async () => { invoked += 1; return {}; })), refused);
  assert.equal(invoked, 0);
  assert.throws(() => run(ToolHandler.blocking(() => { invoked += 1; return Promise.resolve({}); })), refused);
  assert.equal(invoked, 1);
  // Negative: a handler that returns a plain value is served.
  assert.doesNotThrow(() => run(ToolHandler.blocking(() => ({}))));
});

test("blocking calls serve one handler at a time; the asynchronous form overlaps them", async () => {
  const client = open();
  const nodes = [{ id: "map", kind: "map_fan_out", handler: "probe", items_path: "items", output_key: "mapped", max_concurrency: 4 }];
  let running = 0;
  let peak = 0;
  const enter = () => { running += 1; peak = Math.max(peak, running); };
  let request = graph(client, nodes, { items: [1, 2, 3, 4] });
  DurableWorkflow.borrow(client, request.handle, {}).runGraph(request, { probe: ToolHandler.blocking(() => { enter(); const t = Date.now(); while (Date.now() - t < 20); running -= 1; return {}; }) }, undefined, undefined);
  assert.equal(peak, 1);
  peak = 0;
  request = graph(client, nodes, { items: [1, 2, 3, 4] });
  await DurableWorkflow.borrow(client, request.handle, {}).runGraphAsync(request, { probe: ToolHandler.asynchronous(async () => { enter(); await new Promise((r) => setTimeout(r, 50)); running -= 1; return {}; }) }, undefined, undefined);
  assert.ok(peak > 1, `the async form overlapped its handlers (peak ${peak})`);
});

test("typed integers decode exactly: a number up to 2^53 - 1, a bigint beyond, a float stays a number", () => {
  assert.strictEqual(decode("9007199254740991"), 9007199254740991);
  assert.strictEqual(decode("9007199254740993"), 9007199254740993n);
  assert.strictEqual(decode("-9007199254740993"), -9007199254740993n);
  assert.strictEqual(decode("123456789012345678901234567890"), 123456789012345678901234567890n);
  assert.strictEqual(decode("1.5"), 1.5);
  assert.deepEqual(decode('{"a":[1,9223372036854775807]}'), { a: [1, 9223372036854775807n] });
});

test("a number Rust refuses surfaces Rust's error, not decode_failed", () => {
  const native = loadNative();
  const real = native.ish_ffi_union_variant;
  native.ish_ffi_union_variant = () => '{"ok":false,"error":"a JSON number is required","code":"invalid_argument"}';
  try {
    assert.throws(() => decode("7"), (error) => error instanceof IshError && error.code === "invalid_argument" && error.message === "a JSON number is required");
  } finally {
    native.ish_ffi_union_variant = real;
  }
  assert.strictEqual(decode("7"), 7);
});

test("the failure report always names a type, and a typed ISH error adds its code and details", () => {
  assert.deepEqual(JSON.parse(report(new TypeError("boom"))), { type: "TypeError", message: "boom" });
  assert.deepEqual(JSON.parse(report("plain")), { type: "string", message: "plain" });
  const typed = JSON.parse(report(new IshError("nope", "stream_cancelled", { why: 1 })));
  assert.equal(typeof typed.type, "string");
  assert.equal(typed.code, "stream_cancelled");
  assert.deepEqual(typed.details, { why: 1 });
});

test("a stream ends without leaking its token, and close() releases locally yet surfaces Rust's error", () => {
  const client = open();
  const before = live();
  const stream = client.agentStream({ user_prompt: "go" }, Object.assign(new ish.AgentHandlers(), { model: ish.ModelHandler.blocking(() => ({ content: "done" })) }), undefined);
  for (const _event of stream);
  assert.equal(stream.result()?.content, "done");
  stream.close();
  assert.equal(live(), before);
  const other = open();
  const doomed = other.agentStream({ user_prompt: "go" }, Object.assign(new ish.AgentHandlers(), { model: ish.ModelHandler.blocking(() => ({ content: "done" })) }), undefined);
  other.close();
  assert.throws(() => doomed.close(), (error) => error instanceof IshError && error.code === "client_closed");
  assert.doesNotThrow(() => doomed.close());
});
