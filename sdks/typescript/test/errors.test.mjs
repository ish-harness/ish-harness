// Typed errors from Rust's error-code catalogue and host-callback failure identity: a failed envelope throws the typed
// error of its code, and its `cause` is exactly the host error of the callback the envelope names (details.callback_id).
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import * as ish from "../dist/index.js";
import { envelope, report } from "../dist/kernel.js";
import { hostModel } from "./fixtures/host-model.mjs";

const { A2ARouter, Agent, ApprovalRequiredError, BudgetExceededError, DurableWorkflow, IshClient, IshError,
  PersistenceStore, TransactionalSideEffect } = ish;
const CATALOGUE = JSON.parse(readFileSync(new URL("../../../crates/ish-core/schemas/error-codes.json", import.meta.url), "utf8"));
const reply = (content, calls = []) => ({ content, tool_calls: calls, prompt_tokens: 1, completion_tokens: 1 });
const tool = (name, execute, extra = {}) =>
  ({ name, description: name, parameters: { type: "object", properties: {} }, read_only: true, execute, ...extra });
/** A host model that calls `name` once, then answers. */
const callsOnce = (name) => ({
  generate: async (request) => (request.messages.some((m) => m.role === "tool") ? reply("done") : reply("", [{ id: "1", name, arguments: {} }])),
});

test("every catalogue code throws its typed error; an unknown code throws IshError", () => {
  for (const [code, entry] of Object.entries(CATALOGUE.codes)) {
    const cls = ish[`${entry.type}Error`];
    assert.equal(typeof cls, "function", `${entry.type}Error is exported`);
    assert.throws(() => envelope(JSON.stringify({ ok: false, error: `failed ${code}`, code, details: { callback_id: 9, callback_kind: "tool", callback_name: "t" } })),
      (error) => {
        assert.ok(error instanceof cls && error instanceof IshError && error instanceof Error, code);
        assert.equal(error.code, code);
        assert.equal(error.message, `failed ${code}`);
        assert.equal(error.callbackId, 9);
        assert.equal(error.callbackKind, "tool");
        assert.equal(error.callbackName, "t");
        assert.equal(error.cause, undefined); // no host error was kept under id 9
        return true;
      });
  }
  assert.throws(() => envelope('{"ok":false,"error":"x","code":"not_a_code","details":{"a":1}}'),
    (error) => error.constructor === IshError && error.code === "not_a_code" && error.details.a === 1);
  assert.throws(() => envelope('{"ok":false,"error":"x"}'), (error) => error.constructor === IshError && error.code === undefined);
});

test("typed accessors read the details members", () => {
  const error = new BudgetExceededError("over", { reason: "r", total_tokens: 3, total_cost_usd: 0.5 });
  assert.equal(error.code, "budget_exceeded");
  assert.equal(error.name, "BudgetExceededError");
  assert.deepEqual([error.reason, error.totalTokens, error.totalCostUsd, error.kind], ["r", 3, 0.5, undefined]);
});

test("every typed error has one host-facing constructor (message, details, cause) whose code is its type's first code", () => {
  const firstCode = {};
  for (const [code, entry] of Object.entries(CATALOGUE.codes)) firstCode[entry.type] ??= code;
  const cause = new Error("root");
  for (const [type, code] of Object.entries(firstCode)) {
    const error = new ish[`${type}Error`]("text", { a: 1 }, cause);
    assert.deepEqual([error.message, error.code, error.details, error.cause, error.name], ["text", code, { a: 1 }, cause, `${type}Error`]);
  }
  assert.deepEqual(new ish.InvalidArgumentError("m").details, {});
});

test("a failed host callback reaches Rust as one JSON failure report", () => {
  const typed = new ApprovalRequiredError("Approval required: r", { reason: "r" });
  assert.deepEqual(JSON.parse(report(typed)),
    { type: "ApprovalRequiredError", message: "Approval required: r", code: "approval_required", details: { reason: "r" } });
  assert.deepEqual(JSON.parse(report(new TypeError("bad"))), { type: "TypeError", message: "bad" });
  class OwnError extends Error {}
  assert.deepEqual(JSON.parse(report(new OwnError("own"))), { type: "OwnError", message: "own" });
  assert.deepEqual(JSON.parse(report("plain text")), { type: "Error", message: "plain text" });
  assert.deepEqual(JSON.parse(report(Object.assign(new Error("e"), { code: "ENOENT" }))), { type: "Error", message: "e" });
});

test("a host tool's typed error is classified by Rust: approval pauses the run with Rust's text and the host error as cause", async () => {
  const thrown = new ApprovalRequiredError("Approval required: needs sign-off", { reason: "needs sign-off" });
  await assert.rejects(new Agent(new IshClient(), { model_provider: hostModel(callsOnce("ship")), tools: [tool("ship", () => { throw thrown; })] }).runAsync("x"), (error) => {
    assert.ok(error instanceof ApprovalRequiredError && error !== thrown);
    assert.deepEqual([error.code, error.message, error.reason, error.cause], ["approval_required", "Approval required: needs sign-off", "needs sign-off", thrown]);
    return true;
  });
});

test("a failed host tool: the model sees Rust's text in report mode; raise mode throws HostCallbackFailedError with the cause", async () => {
  const original = new Error("tool boom");
  const requests = [];
  const model = { generate: async (request) => (requests.push(request), callsOnce("echo").generate(request)) };
  const result = await new Agent(new IshClient(), { model_provider: hostModel(model), tools: [tool("echo", () => { throw original; })] }).runAsync("x");
  assert.equal(result.content, "done");
  assert.equal(requests[1].messages.find((m) => m.role === "tool").content, "Error executing tool 'echo': tool boom");
  await assert.rejects(new Agent(new IshClient(), { model_provider: hostModel(callsOnce("echo")), tools: [tool("echo", () => { throw original; })], tool_errors: "raise" }).runAsync("x"),
    (error) => error instanceof ish.HostCallbackFailedError && error.cause === original && error.message.includes("tool boom"));
});

test("a failing workflow step's error is the cause, by identity", async () => {
  const client = new IshClient();
  const original = new Error("step boom");
  try {
    await assert.rejects(new DurableWorkflow(client, "cause-step").runHostStepAsync({ stepName: "s", input: {}, stepKey: "k" }, async () => { throw original; }),
      (error) => error instanceof ish.HostCallbackFailedError && error.cause === original && error.callbackKind === "step");
    const graph = new DurableWorkflow(client, "cause-graph").entry("start").addStep("start", async () => { throw original; }).addEdge("start", "END");
    await assert.rejects(graph.runAsync({}), (error) => error instanceof IshError && error.cause === original && error.callbackKind === "step");
  } finally {
    client.close();
  }
});

test("a transactional side effect's error is the cause, by identity", async () => {
  const client = new IshClient();
  const original = new Error("effect boom");
  try {
    const store = new PersistenceStore(client, { mode: "Memory" });
    const request = { intentId: "i", stepId: "s", idempotencyKey: "k", toolName: "charge", arguments: {}, capabilityTier: "StableIdempotency" };
    await assert.rejects(new TransactionalSideEffect(store).executeAsync(request, async () => { throw original; }),
      (error) => error.code === "host_callback_failed" && error.cause === original && error.callbackKind === "side_effect");
  } finally {
    client.close();
  }
});

test("an A2A endpoint handler's error is the cause of Rust's host callback failure", async () => {
  // Rust runs a2a.message.send and calls the endpoint through the host-handler kernel, like every other callback.
  const client = new IshClient();
  const router = new A2ARouter(client);
  const original = new Error("endpoint boom");
  try {
    router.registerEndpoint("worker", () => { throw original; });
    await assert.rejects(router.sendAsync(router.createMessage("caller", "worker", "query", {})), (error) => error instanceof ish.HostCallbackFailedError && error.cause === original);
  } finally {
    router.close();
    client.close();
  }
});

test("a lifecycle hook's error is the cause; a recovered tool error is not attached", async () => {
  const original = new Error("life no");
  await assert.rejects(
    new Agent(new IshClient(), { model_provider: hostModel(callsOnce("echo")), tools: [tool("echo", () => "e")], lifecycle: (request) => { if (request.event === "before_tool") throw original; } }).runAsync("x"),
    (error) => error instanceof ish.LifecycleHookFailedError && error.cause === original && error.callbackName === "before_tool",
  );
  const result = await new Agent(new IshClient(), { model_provider: hostModel(callsOnce("echo")), tools: [tool("echo", () => { throw new Error("tool boom"); })] }).runAsync("x");
  assert.equal(result.content, "done"); // the tool error went to the model
});

test("a host model's error is the cause, by identity", async () => {
  const original = new Error("model boom");
  await assert.rejects(new Agent(new IshClient(), { model_provider: hostModel({ generate: async () => { throw original; } }) }).runAsync("x"),
    (error) => error instanceof ish.ModelFailureError && error.cause === original && error.callbackKind === "model");
});

test("a synchronous storage connector's error crosses the host worker as the same object", () => {
  // The blocking call runs in the host worker; the connector runs (and throws) on this thread, which keeps its error.
  const client = new IshClient();
  const original = new Error("store boom");
  const fail = () => { throw original; };
  try {
    const store = client.openStorageConnector({ get: fail, put: fail, putIf: fail, scan: fail, delete: fail }, { mode: "Memory" });
    assert.throws(() => store.startTrace({ traceId: "t" }),
      (error) => error instanceof ish.HostCallbackFailedError && error.cause === original && error.callbackKind === "storage");
  } finally {
    client.close();
  }
});

test("an agent run stopped for approval throws ApprovalRequiredError with all six fields", async () => {
  await assert.rejects(new Agent(new IshClient(), { model_provider: hostModel(callsOnce("echo")), tools: [tool("echo", () => "e", { requires_approval: true })] }).runAsync("x"), (error) => {
    assert.ok(error instanceof ApprovalRequiredError && error instanceof IshError);
    assert.equal(error.code, "approval_required");
    assert.equal(error.reason, "Action 'echo' requires manual approval");
    assert.deepEqual(error.action, { arguments: {}, id: "1", name: "echo" });
    assert.match(error.snapshotId, /^snap_/);
    assert.deepEqual(error.history.map((m) => m.role), ["system", "user", "assistant"]);
    assert.deepEqual(error.sourceData, {});
    assert.deepEqual(error.inheritedSourceData, {});
    assert.equal(error.kind, "approval_required");
    return true;
  });
  const details = { reason: "why", action: { id: "a", name: "n", arguments: {} }, snapshot_id: "snap_1" };
  const own = new ApprovalRequiredError("Approval required: why", details);
  assert.deepEqual([own.code, own.message, own.details, own.snapshotId, own.reason], ["approval_required", "Approval required: why", details, "snap_1", "why"]);
});

test("a budget stop throws BudgetExceededError with its details", async () => {
  await assert.rejects(
    new Agent(new IshClient(), { model_provider: hostModel(callsOnce("echo")), tools: [tool("echo", () => "e")], max_total_tokens: 0, on_budget_exceeded: "raise" }).runAsync("x"),
    (error) => error instanceof BudgetExceededError && error.code === "budget_exceeded" && error.reason === "Token budget of 0 exceeded"
      && error.totalTokens === 2 && typeof error.totalCostUsd === "number",
  );
});

test("a tool without execute is Rust's host_callback_not_registered error", async () => {
  await assert.rejects(
    new Agent(new IshClient(), { model_provider: hostModel(callsOnce("echo")), tools: [{ name: "echo", description: "e", parameters: { type: "object", properties: {} } }] }).runAsync("x"),
    (error) => error instanceof ish.HostCallbackNotRegisteredError && error.message === "no callback registered for tool 'echo'",
  );
});

test("the default trace id is tr_ and 32 hex digits", async () => {
  const result = await new Agent(new IshClient(), { model_provider: hostModel({ generate: async () => reply("hi") }) }).runAsync("x");
  assert.match(result.trace_id, /^tr_[0-9a-f]{32}$/);
});
