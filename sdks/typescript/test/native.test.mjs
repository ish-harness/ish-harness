import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, readFileSync, rmdirSync, rmSync } from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { Worker, threadId } from "node:worker_threads";
import * as ish from "../dist/index.js";

// Every test here needs the native library and none is skipped: a library that cannot be loaded (ISH_NATIVE_LIBRARY naming a missing
// file, or no library at all) fails them, as it fails the other SDKs' suites.
// A hung native call fails its test with a message after this long instead of holding the job until it is cancelled.
const TEST_TIMEOUT_MS = 3 * 60 * 1000;

test("a plain operation and a bare result through the native library", { timeout: TEST_TIMEOUT_MS }, () => {
  const plan = new ish.Plan();
  assert.equal(plan.markdown().markdown, "");
  plan.close();
});

test("a creator property refuses access after its handle closes", { timeout: TEST_TIMEOUT_MS }, () => {
  const sandbox = new ish.Sandbox({ root_dir: tmpdir() });
  assert.ok(sandbox.root_dir());
  sandbox.close();
  assert.throws(() => sandbox.root_dir(), (error) => error instanceof ish.errors.IshError && error.code === "handle_closed");
});

test("a Rust error surfaces as a typed IshError", { timeout: TEST_TIMEOUT_MS }, () => {
  assert.throws(() => ish.Trace.parse("bad"), (error) => error instanceof ish.errors.IshError && typeof error.code === "string");
});

test("an operation with host functions runs them and the async form resolves", { timeout: TEST_TIMEOUT_MS }, async () => {
  const echo = new ish.Tool("echo", "Echoes.", { type: "object" }, (args) => args);
  const server = new ish.McpServer({ server_name: "t" });
  const answer = server.handle('{"jsonrpc":"2.0","id":1,"method":"tools/list"}', [echo]);
  assert.ok(answer !== undefined);
  const again = await server.handleAsync('{"jsonrpc":"2.0","id":2,"method":"tools/list"}', [echo]);
  assert.ok(again !== undefined);
  server.close();
});

test("a Fleet with a synchronous function and a database path drains to completed and the process can exit", { timeout: TEST_TIMEOUT_MS }, async () => {
  const { mkdtempSync, rmSync } = await import("node:fs");
  const { tmpdir } = await import("node:os");
  const { join } = await import("node:path");
  const directory = mkdtempSync(join(tmpdir(), "ish-fleet-"));
  const fleet = new ish.Fleet(
    [new ish.Subagent("service_researcher", "Check a service in the background.", (args) => `Checked: ${args.prompt} -> operational`)],
    { db_path: join(directory, "async-jobs.sqlite") },
  );
  try {
    fleet.launch("service_researcher", "billing-api");
    fleet.launch("service_researcher", "auth-api");
    await fleet.drainAsync();
    const jobs = fleet.list();
    assert.deepEqual(jobs.map((job) => job.status), ["completed", "completed"]);
    assert.deepEqual(jobs.map((job) => job.result).sort(), ["Checked: auth-api -> operational", "Checked: billing-api -> operational"]);
  } finally {
    fleet.close();
    rmSync(directory, { recursive: true, force: true });
  }
});

test("koffi stays on 3.3.x: 3.4 crashes and 3.5 drops string arguments in host callbacks", { timeout: TEST_TIMEOUT_MS }, () => {
  const { dependencies } = JSON.parse(readFileSync(new URL("../package.json", import.meta.url), "utf8"));
  assert.equal(dependencies.koffi, "~3.3.8");
});

// ---- a handle the SDK stopped referring to stays open while the core still uses it, and an explicit close takes effect at once --------------------------

import { setFlagsFromString } from "node:v8";
import { runInNewContext } from "node:vm";
import { CELL, HANDLE, Pulls, Session, StreamPump, callOp, core, openEnvelope, releaseCancellation, requestCancellation } from "../dist/runtime.js";

setFlagsFromString("--expose-gc");
const collect = runInNewContext("gc");

/** Lets the garbage collector run and its finalization callbacks (macrotasks) be served. */
async function collectGarbage() {
  for (let round = 0; round < 6; round++) {
    await new Promise((resolve) => setTimeout(resolve, 5));
    collect();
  }
}

/** Whether `check()` holds before the deadline, collecting garbage between tries (a finalizer runs when V8 decides). */
async function eventually(check, seconds = 15) {
  const deadline = Date.now() + seconds * 1000;
  while (Date.now() < deadline) {
    if (check()) return true;
    await collectGarbage();
  }
  return check();
}

/** The finalization callbacks this file observed, by token: an object's callback runs in the same cleanup as the SDK's own finalizer. */
const finalized = new Set();
const observer = new FinalizationRegistry((token) => finalized.add(token));
let tokens = 0;

/** Watches an SDK object and the handle cell whose finalizer releases its handle: weak references and a finalization token for each. */
function weakly(...objects) {
  return objects.flatMap((object) => [object, ...(object[CELL] ? [object[CELL]] : [])]).map((object) => {
    const token = ++tokens;
    observer.register(object, token);
    return { ref: new WeakRef(object), token };
  });
}

/** Whether every watched object was collected and its finalization callback ran (garbage is collected until then, or the deadline
 * passes): a lifetime test asserts it before its outcome, so it never passes without the collector and the finalizers having run. */
async function collected(watched) {
  const done = await eventually(() => watched.every(({ ref, token }) => ref.deref() === undefined && finalized.has(token)));
  await collectGarbage(); // the SDK's finalizers of the same cleanup have run too
  return done;
}

/** An object nothing refers to: once it is collected and finalized, the collector has run (for a test whose objects must stay alive). */
function canary() {
  return weakly({ canary: [1, 2, 3] });
}

/** Whether `call` fails with the error `pattern` names. */
function released(call, pattern) {
  try {
    call();
    return false;
  } catch (error) {
    return pattern.test(String(error?.message ?? error));
  }
}

/** Fails (Rust's handle_closed) when the handle was released. */
function assertOpen(id) {
  assert.doesNotThrow(() => callOp("context.get", { handle: id, key: "k" }));
}

const model = () => ({ content: "done" });

test("a stream of a dropped agent still runs with its context", { timeout: TEST_TIMEOUT_MS }, async () => {
  let id;
  let refs;
  const make = () => {
    const context = new ish.Context();
    id = context[HANDLE]();
    const agent = new ish.Agent({ context, model_handler: model });
    refs = weakly(context, agent);
    return agent.stream("x");
  };
  const stream = make();
  assert.ok(await collected(refs), "the agent and its context were never collected: the test would prove nothing");
  assertOpen(id);
  assert.ok([...stream].length > 0);
  assert.equal(stream.result().content, "done");
  stream.close();
});

test("an asynchronous call keeps the object it was made on reachable until it settles", { timeout: TEST_TIMEOUT_MS }, async (context) => {
  const { mkdtempSync, rmSync, writeFileSync } = await import("node:fs");
  const { tmpdir } = await import("node:os");
  const { join } = await import("node:path");
  const directory = mkdtempSync(join(tmpdir(), "ish-lifetime-"));
  context.after(() => rmSync(directory, { recursive: true, force: true }));
  for (let run = 0; run < Number(process.env.ISH_LIFETIME_RUNS ?? 3); run++) {
    let id;
    // The command ends when the test says so, not after a time the collector may need longer than.
    const go = join(directory, `go-${run}`);
    const waits = `const t=setInterval(()=>{if(require('fs').existsSync('${go.replaceAll("\\", "/")}')){clearInterval(t);console.log('finished')}},10)`;
    const start = () => {
      const sandbox = new ish.Sandbox({ process_sandbox: false });
      id = sandbox[HANDLE]();
      return sandbox.executeAsync(`node -e "${waits}"`); // the last use of the sandbox: only the pending call refers to it
    };
    const running = start();
    const ran = canary();
    await collectGarbage();
    assert.ok(await collected(ran), "the collector never ran: the test would prove nothing");
    assert.doesNotThrow(() => callOp("sandbox.ls", { handle: id }), `run ${run}: the handle was released while the call ran`);
    writeFileSync(go, "");
    assert.match(String(await running), /finished/);
    // The call has settled: nothing holds the sandbox, so its handle is released once the collector has run its finalizer (V8 decides when).
    assert.ok(await eventually(() => released(() => callOp("sandbox.ls", { handle: id }), /Invalid sandbox handle/)), `run ${run}: the handle was never released`);
  }
});

/**
 * A loopback model server that streams a `done` reply to every request (a session turn is served by Rust's own model). With `held`, the
 * reply waits until `release()` is called, and `asked` resolves when a request has arrived.
 */
async function modelServer(held = false) {
  let release;
  const released = held ? new Promise((resolve) => (release = resolve)) : Promise.resolve();
  let arrived;
  const asked = new Promise((resolve) => (arrived = resolve));
  const server = createServer((request, response) => {
    request.resume();
    request.on("end", async () => {
      arrived();
      await released;
      const text = { choices: [{ index: 0, delta: { role: "assistant", content: "done" } }] };
      const end = { choices: [{ index: 0, delta: {}, finish_reason: "stop" }], usage: { prompt_tokens: 1, completion_tokens: 1, total_tokens: 2 } };
      response.writeHead(200, { "Content-Type": "text/event-stream", Connection: "close" });
      response.end(`data: ${JSON.stringify(text)}\n\ndata: ${JSON.stringify(end)}\n\ndata: [DONE]\n\n`);
    });
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const model_config = { provider: "openai_chat", name: "fixture", base_url: `http://127.0.0.1:${server.address().port}/v1`, api_key: "fixture", retry_attempts: 0 };
  return { model_config, asked, release: () => release?.(), close: () => new Promise((resolve) => server.close(resolve)) };
}

test("a session prompted after its agent and context are unreachable still works", { timeout: TEST_TIMEOUT_MS }, async () => {
  const served = await modelServer();
  try {
    let id;
    let refs;
    const make = () => {
      const context = new ish.Context();
      id = context[HANDLE]();
      const agent = new ish.Agent({ context, model_config: served.model_config });
      refs = weakly(context, agent);
      return agent.startSession(); // the agent is a temporary
    };
    const session = make();
    assert.ok(await collected(refs), "the agent and its context were never collected: the test would prove nothing");
    assertOpen(id);
    for (let turn = 0; turn < 2; turn++) {
      const stream = await promptStream(session);
      let events = 0;
      for await (const event of stream) events += event === undefined ? 0 : 1; // the loopback server answers on this event loop
      assert.ok(events > 0);
      assert.equal((await stream.resultAsync()).content, "done");
      assertOpen(id);
      stream.close();
    }
    session.close();
  } finally {
    await served.close();
  }
});

test("an agent without functions routes nothing, and one with functions is served", { timeout: TEST_TIMEOUT_MS }, async () => {
  const native = core();
  const plainMode = () => openEnvelope(native.native.ish_ffi_union_variant("HostRouting", JSON.stringify({ action: "mode", loop: threadId + 1 }))).plain;
  const plain = new ish.Agent({ model_config: { provider: "openai_chat", name: "m", api_key: "k" } }).startSession();
  assert.ok(plainMode(), "a blocking call would serve a session that calls nothing");
  const serving = new ish.Agent({ model_handler: model }).startSession();
  assert.ok(!plainMode());
  serving.close();
  plain.close();

});

// The child of the next test: it closes a session and ends at once, by `process.exit` or because its script is over.
const CLOSE_THEN_EXIT_CHILD = `
import * as ish from ${JSON.stringify(new URL("../dist/index.js", import.meta.url).href)};
const echo = new ish.Tool("echo", "Echoes.", { type: "object" }, (args) => args);
new ish.Agent({ tools: [echo], model_handler: () => ({ content: "done" }) }).startSession().close();
if (process.env.ISH_TEST_EXIT === "exit") process.exit(0);
`;

test("a process that closes a session and exits at once ends cleanly", { timeout: TEST_TIMEOUT_MS }, async () => {
  const { execFile } = await import("node:child_process");
  const child = (ending) =>
    new Promise((resolve) => {
      const env = { ...process.env, ISH_TEST_EXIT: ending };
      execFile(process.execPath, ["--input-type=module", "-e", CLOSE_THEN_EXIT_CHILD], { env, timeout: 60_000 }, (error, stdout, stderr) =>
        resolve({ ending, code: error?.code ?? 0, signal: error?.signal ?? null, stdout, stderr }));
    });
  const endings = Array.from({ length: 50 }, (_, index) => (index % 2 === 0 ? "return" : "exit"));
  const together = Array.from({ length: 4 }, async () => {
    for (let ending = endings.pop(); ending !== undefined; ending = endings.pop()) {
      assert.deepEqual(await child(ending), { ending, code: 0, signal: null, stdout: "", stderr: "" });
    }
  });
  await Promise.all(together);
});

async function promptStream(session) {
  const stream = session.prompt("x");
  await collectGarbage();
  return stream;
}

test("an eval run works after its persistence is unreachable", { timeout: TEST_TIMEOUT_MS }, async () => {
  let id;
  let refs;
  const make = () => {
    const persistence = new ish.Persistence();
    id = persistence[HANDLE]();
    refs = weakly(persistence);
    return ish.Evaluation.prepareRun([{ id: "a", input: "x" }], { persistence, run_id: "run-1" });
  };
  const run = make();
  assert.ok(await collected(refs), "the persistence was never collected: the test would prove nothing");
  assert.doesNotThrow(() => callOp("persistence.info", { handle: id }));
  assert.equal(run.finish({ status: "failed" }).released, true); // releasing the claim goes through the persistence handle
});

test("closing a context a session uses takes effect at once", { timeout: TEST_TIMEOUT_MS }, async () => {
  const served = await modelServer();
  try {
    const context = new ish.Context();
    const id = context[HANDLE]();
    const session = new ish.Agent({ context, model_config: served.model_config }).startSession();
    assertOpen(id);
    context.close();
    assert.throws(() => callOp("context.get", { handle: id, key: "k" }), /Invalid context handle/);
    assert.throws(() => context.get("k"), (error) => error instanceof ish.errors.IshError && error.code === "handle_closed");
    session.close();
  } finally {
    await served.close();
  }
});

test("a session whose folder is gone is loaded with a cwd and keeps it", { timeout: TEST_TIMEOUT_MS }, async () => {
  const top = mkdtempSync(join(tmpdir(), "ish-load-cwd-"));
  const root = join(top, "root");
  for (const folder of ["old", "new"]) mkdirSync(join(root, folder), { recursive: true });
  const persistence = new ish.Persistence({ path: join(top, "sessions.db") });
  const sandbox = new ish.Sandbox({ root_dir: root });
  try {
    const agent = new ish.Agent({ model_config: { provider: "openai_chat", name: "m", api_key: "k" }, persistence, sandbox });
    const session = agent.startSession({ cwd: "old" });
    const id = session.id();
    session.close();
    rmdirSync(join(root, "old"));
    const refused = (error) => error instanceof ish.errors.IshError && error.code === "invalid_argument";
    for (const options of [undefined, { cwd: "old" }, { cwd: ".." }]) assert.throws(() => agent.loadSession(id, options), refused);
    agent.loadSession(id, { cwd: "new" }).close();
    (await agent.loadSessionAsync(id)).close();
    rmdirSync(join(root, "new"));
    assert.throws(() => agent.loadSession(id), /new.*load the session with a cwd/);
  } finally {
    sandbox.close();
    persistence.close();
    rmSync(top, { recursive: true, force: true });
  }
});

// The request text is never scanned for handle ids: the agent's own members hold the objects. V8 also keeps the receiver of a suspended
// async method alive, so this test passes even without `keepAlive`; it guards the end result (a long and an empty string before a handle member).
test("an asynchronous agent run still has the handles of its agent whatever strings precede them", { timeout: TEST_TIMEOUT_MS }, async () => {
  let id;
  const start = () => {
    const sandbox = new ish.Sandbox({ process_sandbox: false });
    id = sandbox[HANDLE]();
    const agent = new ish.Agent({
      instructions: "x".repeat(300), // longer than any fixed-width scan of the request text would read
      name: "", // an empty string before the handle member
      sandbox,
      async_model_handler: async () => {
        const ran = canary();
        await collectGarbage();
        assert.ok(await collected(ran), "the collector never ran: the test would prove nothing");
        assert.doesNotThrow(() => callOp("sandbox.ls", { handle: id }), "the sandbox was released while the run was in progress");
        return { content: "done" };
      },
    });
    return agent.runAsync("go"); // the agent and the sandbox are referenced by nothing else
  };
  assert.equal((await start()).content, "done");
});

// ---- the language's own cleanup, cancel and iterator hooks: each calls one core operation ----------------------------------------------

/** A host model that asks for the tool `echo` once, then answers `done`. */
function toolThenDone() {
  let calls = 0;
  return () => (++calls === 1 ? { tool_calls: [{ id: "call_1", name: "echo", arguments: { text: "hi" } }] } : { content: "done" });
}

test("a cancel that arrives as a wait begins, and whose call then ends, is reported", { timeout: TEST_TIMEOUT_MS }, async () => {
  // The state read as not cancelled, then as cancelled (another thread cancelled the call), then as not cancelled (its token was released).
  const cancellation = new ish.Cancellation();
  const reads = [false, true];
  cancellation.isCancelled = () => reads.shift() ?? false;
  assert.equal(await cancellation.wait(0.01), true);
});

test("a handler's wait and onCancel see a call that is already cancelled", { timeout: TEST_TIMEOUT_MS }, async () => {
  // The Cancellation a handler receives reads its call's token too: once the call is cancelled, wait returns at once and onCancel runs at
  // once, before (or without) the request's own cancel notice.
  const call = new ish.Cancellation();
  call.cancel();
  const request = requestCancellation(call.token);
  const began = Date.now();
  assert.ok(await request.wait(10), "wait answered not cancelled although the call was cancelled");
  assert.ok(Date.now() - began < 5000, "wait slept although the call was cancelled");
  let ran = false;
  request.onCancel(() => (ran = true));
  assert.ok(ran, "onCancel did not run although the call was cancelled");
});

test("a cancellation reaches a host tool and the run returns cancelled", { timeout: TEST_TIMEOUT_MS }, async () => {
  const cancel = new ish.Cancellation();
  let saw = false;
  const echo = new ish.AsyncTool("echo", "Echo", "text: string", async (_args, handlerCancel) => {
    setTimeout(() => cancel.cancel(), 50);
    saw = await handlerCancel.wait(10);
    return "stopped";
  });
  const response = await new ish.Agent({ model_handler: toolThenDone(), tools: [echo] }).runAsync("x", { cancellation: cancel });
  assert.ok(saw, "the host tool saw the cancellation");
  assert.equal(response.stop_reason, "cancelled", "a cancelled run returns a result with stop_reason cancelled");
});

test("cancelling one fleet job wakes only its own handler, which keeps running and answers", { timeout: TEST_TIMEOUT_MS }, async () => {
  // Cancelling one job of a fleet cancels that job's request only (Rust's __ish_cancel notice for its id; no call's token is cancelled): the
  // handler waiting on its Cancellation wakes, keeps running and still answers, and Rust waits for that answer; the handler of the other job
  // running beside it is not cancelled.
  const started = {};
  const began = { a: new Promise((resolve) => (started.a = resolve)), b: new Promise((resolve) => (started.b = resolve)) };
  const woke = {};
  const finished = new Set();
  const worker = new ish.AsyncSubagent("worker", "Waits on its cancellation.", async (args, cancellation) => {
    const prompt = args.prompt;
    started[prompt]();
    woke[prompt] = await cancellation.wait(prompt === "a" ? 10 : 3);
    await new Promise((resolve) => setTimeout(resolve, 50)); // still running after the notice
    finished.add(prompt);
    return `stopped ${prompt}`;
  });
  const fleet = new ish.Fleet([worker]);
  try {
    // Asynchronous handlers are served by asynchronous calls: a blocking launch would serve a job's request on this thread, where its
    // handler's promise cannot be awaited.
    const a = (await fleet.launchAsync("worker", "a")).job.job_id;
    const b = (await fleet.launchAsync("worker", "b")).job.job_id;
    const drained = fleet.drainAsync(); // the pending call keeps the event loop alive while the jobs start
    await Promise.all([began.a, began.b]);
    await fleet.cancelAsync(a);
    await drained;
    assert.deepEqual(woke, { a: true, b: false }, "cancelling job a woke the handlers");
    assert.deepEqual([...finished].sort(), ["a", "b"], "Rust did not wait for the cancelled handler's answer");
    assert.equal(fleet.get(a).status, "cancelled");
    const job = fleet.get(b);
    assert.deepEqual([job.status, job.result], ["completed", "stopped b"]);
  } finally {
    fleet.close();
  }
});

test("a cancelled drain leaves the jobs running", { timeout: TEST_TIMEOUT_MS }, async () => {
  let release;
  const released = new Promise((resolve) => (release = resolve));
  let begin;
  const began = new Promise((resolve) => (begin = resolve));
  const worker = new ish.AsyncSubagent("worker", "Waits.", async () => {
    begin();
    await released;
    return "finished";
  });
  const fleet = new ish.Fleet([worker]);
  // A job nobody waits for does not keep the event loop alive, and the test waits for the start of one.
  const alive = setInterval(() => undefined, 1000);
  try {
    const id = (await fleet.launchAsync("worker", "a")).job.job_id;
    await began;
    const cancellation = new ish.Cancellation();
    const drained = fleet.drainAsync({ cancellation });
    // A call Rust answers after it took the drain: the drain waits for the job now.
    assert.equal((await fleet.getAsync(id)).status, "running");
    assert.equal(await Promise.race([drained.then(() => "ended"), new Promise((resolve) => setTimeout(resolve, 100, "waiting"))]), "waiting");
    cancellation.cancel();
    await assert.rejects(drained, (error) => error.code === "stream_cancelled");
    assert.equal(fleet.get(id).status, "running");
    release();
    assert.equal((await fleet.drainAsync()).idle, true);
    assert.deepEqual([fleet.get(id).status, fleet.get(id).result], ["completed", "finished"]);
  } finally {
    release();
    clearInterval(alive);
    fleet.close();
  }
});

test("a failed handler's error is dropped once Rust says no error will name it", { timeout: TEST_TIMEOUT_MS }, async () => {
  // A fleet records a job handler's failure as the job's error and no error envelope ever names it: Rust says so in its answer to the
  // failure report, and the error object is dropped then, not kept for the life of the fleet.
  const raised = [];
  const worker = new ish.Subagent("worker", "Fails.", (args) => {
    const error = new Error(`boom ${args.prompt}`);
    raised.push(new WeakRef(error));
    throw error;
  });
  const fleet = new ish.Fleet([worker]);
  try {
    const jobs = [0, 1, 2].map((number) => fleet.launch("worker", String(number)).job.job_id);
    await fleet.drainAsync();
    assert.deepEqual(jobs.map((job) => fleet.get(job).status), ["failed", "failed", "failed"]);
    assert.match(fleet.get(jobs[0]).error, /boom 0/);
    assert.equal(raised.length, 3);
    assert.ok(await eventually(() => raised.every((error) => error.deref() === undefined), 5), "the fleet keeps its handlers' errors");
  } finally {
    fleet.close();
  }
});

test("a failure whose text cannot be read still answers its request", { timeout: TEST_TIMEOUT_MS }, async () => {
  // A handler's error whose message throws is reported by its type: the request is answered and the run ends with that failure.
  class Unreadable extends Error {
    get message() {
      throw new Error("no text");
    }
  }
  const model = () => {
    throw new Unreadable();
  };
  await assert.rejects(new ish.Agent({ model_handler: model }).runAsync("x"), (error) => error instanceof ish.errors.IshError && error.code === "model_failure" && error.message === "Unreadable");
});

test("an integer above 2^53 round-trips exactly", { timeout: TEST_TIMEOUT_MS }, () => {
  // 2^53 + 1 has no exact double: it goes to Rust in a request and comes back in its answer as the same integer.
  const context = new ish.Context();
  try {
    context.set("n", 9007199254740993n);
    assert.equal(context.get("n").value, 9007199254740993n);
  } finally {
    context.close();
  }
});

test("releasing a handle after its close is harmless", { timeout: TEST_TIMEOUT_MS }, async () => {
  // A release of a closed handle (the finalizer of an object closed before) answers closed=false, every time, and touches no other handle;
  // the closed object stays closed.
  let handle;
  const closedContext = () => {
    const first = new ish.Context();
    handle = first[HANDLE]();
    first.close();
    assert.throws(() => first.get("k"), (error) => error instanceof ish.errors.IshError && error.code === "handle_closed");
    return weakly(first);
  };
  const watched = closedContext();
  const second = new ish.Context();
  try {
    second.set("k", 1);
    for (let i = 0; i < 2; i++) assert.equal(callOp("handle.release", { handle }).closed, false, "a release of the closed handle answered closed");
    assert.ok(await collected(watched), "the closed context was never collected: the test would prove nothing");
    assert.equal(second.get("k").value, 1);
    assert.equal(callOp("handle.release", { handle }).closed, false, "a release of the closed handle answered closed");
  } finally {
    second.close();
  }
});

test("closing a call's stream leaves the caller's shared Cancellation alone", { timeout: TEST_TIMEOUT_MS }, async () => {
  // Closing one call's stream cancels that call only: the Cancellation the caller shares with other calls stays uncancelled and a later call
  // under it runs to its end.
  const shared = new ish.Cancellation();
  let started;
  const began = new Promise((resolve) => (started = resolve));
  const echo = new ish.Tool("echo", "Echo", { type: "object" }, async (_args, cancellation) => {
    started();
    await cancellation.wait(30);
    return "stopped";
  });
  const stream = await new ish.Agent({ model_handler: toolThenDone(), tools: [echo] }).streamAsync("x", { cancellation: shared });
  const pulling = stream.nextAsync().catch(() => undefined);
  await began;
  stream.close();
  assert.ok(!shared.isCancelled(), "closing one call's stream cancelled the Cancellation other calls share");
  assert.equal(new ish.Agent({ model_handler: model }).run("x", { cancellation: shared }).content, "done");
  await pulling;
});

const isStreamClosed = (error) => error instanceof ish.errors.IshError && error.code === "stream_closed";

test("leaving a stream loop early closes the stream", { timeout: TEST_TIMEOUT_MS }, () => {
  const stream = new ish.Agent({ model_handler: model }).stream("x");
  for (const _event of stream) break;
  assert.throws(() => stream.next(), isStreamClosed);
});

test("leaving an async stream loop early closes the stream, its run ends and the event loop is let go", { timeout: TEST_TIMEOUT_MS }, async () => {
  const host = core().host;
  const stream = await new ish.Agent({ model_handler: model }).streamAsync("x");
  for await (const _event of stream) break;
  await assert.rejects(stream.nextAsync(), isStreamClosed);
  assert.ok(await eventually(() => host.waiting === 0 && host.sessions.size === 0), "the run never ended: the MessagePort keeps the process alive");
});

// The child of the next test: Rust fails every pull of an agent stream (ISH_ABI_FAULT_INJECT is read once per process).
const PULL_FAULT_CHILD = `
import * as ish from ${JSON.stringify(new URL("../dist/index.js", import.meta.url).href)};
const model = () => ({ content: "done" });
const check = (failures, stream) => {
  if (failures !== 1) throw new Error("the loop surfaced " + failures + " errors");
  let code;
  try {
    stream.result();
  } catch (error) {
    code = error.code;
  }
  if (code !== "stream_closed") throw new Error("the result after a failed pull: " + code);
};
const sync = new ish.Agent({ model_handler: model }).stream("x");
let failures = 0;
try {
  for (const _event of sync);
} catch (error) {
  if (!(error instanceof ish.errors.IshError)) throw error;
  failures += 1;
}
check(failures, sync);
const later = await new ish.Agent({ model_handler: model }).streamAsync("x");
failures = 0;
try {
  for await (const _event of later);
} catch (error) {
  if (!(error instanceof ish.errors.IshError)) throw error;
  failures += 1;
}
check(failures, later);
console.log("pull fault child ok");
`;

test("an error from a pull in the loop is thrown once and closes the stream", { timeout: TEST_TIMEOUT_MS }, async () => {
  // The pull operation itself fails in Rust (not the run): the loop throws it once and closes the stream at once, so the result is
  // Rust's stream_closed; a stream left open would answer stream_not_finished.
  const { spawnSync } = await import("node:child_process");
  const hooked = process.env.ISH_TEST_HOOK_LIBRARY;
  assert.ok(hooked, "ISH_TEST_HOOK_LIBRARY is not set: build the test library with `cargo build -p ish-core --features abi-mutation-hook --target-dir target/test-hooks` and set ISH_TEST_HOOK_LIBRARY to the absolute path of the library it wrote.");
  const child = spawnSync(process.execPath, ["--input-type=module", "-e", PULL_FAULT_CHILD], {
    env: { ...process.env, ISH_NATIVE_LIBRARY: hooked, ISH_ABI_FAULT_INJECT: "agent.stream.advance" },
    encoding: "utf8",
    timeout: 120_000,
  });
  assert.ok(child.status === 0 && child.stdout.includes("pull fault child ok"), `${child.stdout}${child.stderr}`);
});

const BLOCKING_PULL_CHILD = `
import * as ish from ${JSON.stringify(new URL("../dist/index.js", import.meta.url).href)};
const stream = await new ish.Agent({ model_handler: () => ({ content: "done" }) }).streamAsync("x");
const kinds = [];
for (let event = stream.next(); event !== undefined; event = stream.next()) kinds.push(event.event_type);
if (stream.result().content !== "done") throw new Error("the result of the run");
stream.close();
console.log("blocking pull child ok " + kinds.join(","));
`;

test("a blocking pull on a stream opened asynchronously serves the run's host functions", { timeout: TEST_TIMEOUT_MS }, async () => {
  // The run of a stream opened with streamAsync calls its model handler on the event loop; a blocking next() or result() holds the
  // event loop, so it serves the run's callbacks itself while it waits (a child process, so a hang fails the test instead of the suite).
  const { spawnSync } = await import("node:child_process");
  // Run several times: a notice left queued for the event loop killed the process at exit in about one run in two.
  for (let run = 0; run < 12; run += 1) {
    const child = spawnSync(process.execPath, ["--input-type=module", "-e", BLOCKING_PULL_CHILD], { encoding: "utf8", timeout: 60_000 });
    assert.ok(child.status === 0 && child.stdout.includes("blocking pull child ok") && child.stdout.includes("done"), `${child.status} ${child.signal} ${child.stdout}${child.stderr}`);
  }
});

/** The loopback model server of `modelServer` on a thread of its own: it answers while this thread blocks in a native call. */
async function modelServerOnAThread(gate) {
  const source = `
    const { createServer } = require("node:http");
    const { parentPort, workerData } = require("node:worker_threads");
    const server = createServer((request, response) => {
      request.resume();
      request.on("end", () => {
        if (workerData.gate) Atomics.wait(workerData.gate, 0, 0, 60000); // until the test opens the gate
        const text = { choices: [{ index: 0, delta: { role: "assistant", content: "done" } }] };
        const end = { choices: [{ index: 0, delta: {}, finish_reason: "stop" }], usage: { prompt_tokens: 1, completion_tokens: 1, total_tokens: 2 } };
        response.writeHead(200, { "Content-Type": "text/event-stream", Connection: "close" });
        response.end("data: " + JSON.stringify(text) + "\\n\\ndata: " + JSON.stringify(end) + "\\n\\ndata: [DONE]\\n\\n");
      });
    });
    server.listen(0, "127.0.0.1", () => parentPort.postMessage(server.address().port));
  `;
  const worker = new Worker(source, { eval: true, workerData: { gate } });
  const port = await new Promise((resolve, reject) => {
    worker.once("message", resolve);
    worker.once("error", reject);
  });
  const model_config = { provider: "openai_chat", name: "fixture", base_url: `http://127.0.0.1:${port}/v1`, api_key: "fixture", retry_attempts: 0 };
  return { model_config, close: () => worker.terminate() };
}

test("a blocking turn of a session whose agent stores through a host function is served on the calling thread", { timeout: TEST_TIMEOUT_MS }, async () => {
  // The turn runs in Rust and asks the host's storage function for its records while this thread blocks in the pull. No member of
  // the pull's request names the store, so the request is served only if every retained session is routed to the blocking call.
  const served = await modelServerOnAThread();
  const stored = [];
  const store = new ish.Persistence({
    storage: (request) => {
      stored.push(request.collection);
      return request.op === "query" ? [] : {};
    },
  });
  try {
    const session = new ish.Agent({ model_config: served.model_config, persistence: store, session_id: "blocking" }).startSession();
    const stream = session.prompt("x");
    let events = 0;
    for (const event of stream) events += event === undefined ? 0 : 1;
    assert.ok(events > 0, "the turn streamed nothing");
    assert.equal(stream.result().content, "done");
    assert.ok(stored.includes("traces"), `the turn stored nothing through the host: ${stored}`);
    stream.close();
    session.close();
  } finally {
    store.close();
    await served.close();
  }
});

/** A model server on a thread of its own that streams one token at once and the tool calls of that reply only after `callTools()`. */
async function modelServerThatHoldsItsToolCalls(calls) {
  const source = `
    const { createServer } = require("node:http");
    const { parentPort, workerData } = require("node:worker_threads");
    const told = new Promise((resolve) => parentPort.once("message", resolve));
    const data = (chunk) => "data: " + JSON.stringify(chunk) + "\\n\\n";
    const server = createServer((request, response) => {
      request.resume();
      request.on("end", async () => {
        response.writeHead(200, { "Content-Type": "text/event-stream", Connection: "close" });
        response.write(data({ choices: [{ index: 0, delta: { role: "assistant", content: "on it" } }] }));
        await told;
        const tool_calls = workerData.map(([name, args], index) => ({ index, id: "c" + index, type: "function", function: { name, arguments: JSON.stringify(args) } }));
        response.write(data({ choices: [{ index: 0, delta: { tool_calls } }] }));
        response.write(data({ choices: [{ index: 0, delta: {}, finish_reason: "tool_calls" }], usage: { prompt_tokens: 1, completion_tokens: 1, total_tokens: 2 } }));
        response.end("data: [DONE]\\n\\n");
      });
    });
    server.listen(0, "127.0.0.1", () => parentPort.postMessage(server.address().port));
  `;
  const worker = new Worker(source, { eval: true, workerData: calls });
  const port = await new Promise((resolve, reject) => {
    worker.once("message", resolve);
    worker.once("error", reject);
  });
  const model_config = { provider: "openai_chat", name: "fixture", base_url: `http://127.0.0.1:${port}/v1`, api_key: "fixture", retry_attempts: 0 };
  return { model_config, callTools: () => worker.postMessage("call"), close: () => worker.terminate() };
}

test("closing a blocking stream returns at once and a host function it never took is not run", { timeout: TEST_TIMEOUT_MS }, async () => {
  // A run does not wait for its consumer, so a host function it asks for during a pull is served by that pull. Here the model holds its
  // tool calls until the last pull has returned: the run asks while nobody pulls, so the request waits in the stream's pump. The close
  // releases the pump, Rust fails the request nobody can answer any more, and neither the close nor the run waits for it.
  let ran = 0;
  const tool = new ish.Tool("echo", "Echo", "text: string", () => String(++ran), { mutates: true });
  const root = mkdtempSync(join(tmpdir(), "ish-reached-"));
  const sandbox = new ish.Sandbox({ process_sandbox: false, root_dir: root });
  // Both calls change something, so they run in order: once Rust's own `write` is done, the run is at the host function.
  const served = await modelServerThatHoldsItsToolCalls([["write", { path: "reached", content: "x" }], ["echo", { text: "hi" }]]);
  // Closing the stream does not wait for the run, whose `write` may still hold the workspace folder open when the file is already
  // listed (on Windows the folder cannot be removed then). Rust records the end of the run's trace once the run is over.
  const store = new ish.Persistence();
  try {
    const stream = new ish.Agent({ model_config: served.model_config, sandbox, tools: [tool], persistence: store }).stream("x");
    for (let event = stream.next(); event.event_type !== "token"; event = stream.next()) assert.notEqual(event, undefined);
    served.callTools();
    const pause = new Int32Array(new SharedArrayBuffer(4));
    const deadline = Date.now() + 30_000;
    // Polled without yielding this thread: nothing takes from the stream while it waits.
    while (!JSON.stringify(sandbox.list()).includes("reached")) {
      assert.ok(Date.now() < deadline, "the run never made its first tool call");
      Atomics.wait(pause, 0, 0, 5);
    }
    const started = Date.now();
    stream.close();
    assert.ok(Date.now() - started < 5000, "the close waited for a request nobody could answer");
    while (store.traces()[0]?.end_time === undefined) {
      assert.ok(Date.now() < deadline, "the run of the closed stream never ended");
      Atomics.wait(pause, 0, 0, 5);
    }
    assert.equal(ran, 0, "a host function ran after its stream was closed");
  } finally {
    store.close();
    await served.close();
    sandbox.close();
    rmSync(root, { recursive: true, force: true });
  }
});

test("a stream read to its end is not closed by the loop", { timeout: TEST_TIMEOUT_MS }, async () => {
  const stream = await new ish.Agent({ model_handler: model }).streamAsync("x");
  for await (const _event of stream);
  assert.equal((await stream.resultAsync()).content, "done");
  stream.close();
});

const failingModel = () => {
  throw new Error("the model is down");
};

/** `result` of a stream whose run failed: the run's own failure, with its code and message. */
const isRunFailure = (message) => (error) => error instanceof ish.errors.IshError && error.code === "model_failure" && error.message.includes(message);

test("a failed streamed run ends the loop and its result throws the failure", { timeout: TEST_TIMEOUT_MS }, () => {
  // A failed run ends the loop with no error (an agent stream of a failed run delivers no event); result() reports it.
  const stream = new ish.Agent({ model_handler: failingModel }).stream("x");
  assert.deepEqual([...stream], []);
  assert.throws(() => stream.result(), isRunFailure("the model is down"));
  stream.close();
});

test("a failed streamed run ends the async loop and its result throws the failure", { timeout: TEST_TIMEOUT_MS }, async () => {
  const stream = await new ish.Agent({ model_handler: failingModel }).streamAsync("x");
  const events = [];
  for await (const event of stream) events.push(event);
  assert.deepEqual(events, []);
  await assert.rejects(stream.resultAsync(), isRunFailure("the model is down"));
  stream.close();
});

test("a cancelled streamed run ends the loop and its result is cancelled", { timeout: TEST_TIMEOUT_MS }, () => {
  const cancellation = new ish.Cancellation();
  const model = () => {
    cancellation.cancel();
    return { content: "done" };
  };
  const stream = new ish.Agent({ model_handler: model }).stream("x", { cancellation });
  for (const _event of stream);
  assert.equal(stream.result().stop_reason, "cancelled");
  stream.close();
});

/** A loopback model server that refuses every request (HTTP 400): a session turn fails. */
async function failingModelServer() {
  const server = createServer((request, response) => {
    request.resume();
    request.on("end", () => {
      response.writeHead(400, { "Content-Type": "application/json", Connection: "close" });
      response.end(JSON.stringify({ error: { message: "the provider is down", type: "invalid_request_error" } }));
    });
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const model_config = { provider: "openai_chat", name: "fixture", base_url: `http://127.0.0.1:${server.address().port}/v1`, api_key: "fixture", retry_attempts: 0 };
  return { model_config, close: () => new Promise((resolve) => server.close(resolve)) };
}

test("a failed session turn ends its streams with turn_end and its result throws the failure", { timeout: TEST_TIMEOUT_MS }, async () => {
  // The prompt stream and the event stream of a failed turn end it with turn_end (stop reason error, the failure's message).
  const served = await failingModelServer();
  try {
    const session = new ish.Agent({ model_config: served.model_config }).startSession();
    const turn = session.prompt("x");
    const events = [];
    for await (const event of turn) events.push(event); // the loopback server answers on this event loop
    const last = events.at(-1);
    assert.equal(last.event_type, "turn_end");
    assert.equal(last.data.stop_reason, "error");
    assert.match(last.data.message, /the provider is down/);
    await assert.rejects(turn.resultAsync(), isRunFailure("the provider is down"));
    const log = session.events();
    let ended;
    for await (const event of log) {
      if (event.kind === "turn_end") {
        ended = event;
        break;
      }
    }
    assert.equal(ended.payload.stop_reason, "error");
    assert.match(ended.payload.message, /the provider is down/);
    turn.close();
    session.close();
  } finally {
    await served.close();
  }
});

test("a pull or a loop over a closed stream is Rust's stream_closed", { timeout: TEST_TIMEOUT_MS }, async () => {
  const session = new ish.Agent({ model_handler: model }).startSession();
  const stream = session.events();
  stream.close();
  const closed = (error) => error.code === "stream_closed";
  assert.throws(() => stream.next(), closed);
  await assert.rejects(stream.nextAsync(), closed);
  assert.throws(() => [...stream], closed);
  await assert.rejects(async () => { for await (const _event of stream) { /* none */ } }, closed);
  session.close();
});

test("a closed handle is refused by Rust, not worded by the SDK", async () => {
  const { loadNative } = await import("../dist/native.js");
  const native = loadNative();
  const union = native.ish_ffi_union_variant;
  const asked = [];
  const context = new ish.Context();
  context.close();
  native.ish_ffi_union_variant = (name, value) => {
    asked.push(name);
    return union.call(native, name, value);
  };
  try {
    assert.throws(() => context.get("k"), (error) => error.code === "handle_closed" && error.message === "Context is closed");
  } finally {
    native.ish_ffi_union_variant = union;
  }
  assert.ok(asked.includes("HostHandle") && !asked.includes("HostRequire"), String(asked));
});

test("an async stream whose run cannot be spawned fails at once", { timeout: TEST_TIMEOUT_MS }, async () => {
  const cancellation = new ish.Cancellation();
  releaseCancellation(cancellation); // Rust no longer knows its token: the spawn is refused
  const hung = new Promise((resolve) => setTimeout(() => resolve("hung"), 10_000).unref());
  const started = new ish.Agent({ model_handler: model }).streamAsync("x", { cancellation });
  const outcome = await Promise.race([started.then((stream) => stream.nextAsync()).then(() => "no failure", (error) => error), hung]);
  assert.ok(outcome instanceof ish.errors.IshError && outcome.code === "spawn_failed", String(outcome));
});

test("a blocking stream dropped without close releases its pump", { timeout: TEST_TIMEOUT_MS }, async () => {
  let pump;
  let refs;
  const make = () => {
    const stream = new ish.Agent({ model_handler: model }).stream("x");
    stream.next();
    pump = stream.pumped.id;
    refs = weakly(stream, stream.pumped);
  };
  make();
  assert.ok(await collected(refs), "the stream was never collected: the test would prove nothing");
  const native = core().native;
  // An unknown (released) pump refuses a route with 5; a route to session 0 reaches no session.
  assert.ok(await eventually(() => native.ish_ffi_pump_route(pump, core().host.trampoline, 0) === 5), "the pump of the dropped stream was never released");
});

test("the failures of host functions a stream served are forgotten when it ends", { timeout: TEST_TIMEOUT_MS }, async () => {
  const failures = core().host.failures;
  const boom = new ish.Tool("echo", "Echo", { type: "object" }, () => {
    throw new Error("boom");
  });
  const before = failures.size;
  const blocking = new ish.Agent({ model_handler: toolThenDone(), tools: [boom] }).stream("x");
  assert.ok([...blocking].length > 0);
  assert.equal(blocking.result().content, "done");
  blocking.close();
  assert.equal(failures.size, before);
  const streamed = await new ish.Agent({ model_handler: toolThenDone(), tools: [boom] }).streamAsync("x");
  for await (const _event of streamed);
  assert.equal(failures.size, before);
  streamed.close();
  const left = await new ish.Agent({ model_handler: toolThenDone(), tools: [boom] }).streamAsync("x");
  for await (const event of left) if (event.type === "tool_call_end" || event.type === "tool_result") break;
  assert.ok(await eventually(() => failures.size === before));
});

test("a null host member or option counts as not given", { timeout: TEST_TIMEOUT_MS }, async () => {
  const agent = new ish.Agent({ model_handler: model, tools: null, persistence: null, on_event: null });
  assert.equal(agent.run("x").content, "done");
  assert.equal(agent.run("x", { model_handler: null, tools: null }).content, "done");
  assert.equal((await agent.runAsync("x", { model_handler: null })).content, "done");
});

/** Whether Rust still has the session behind `id` (asked by the handle id, past the SDK object). */
function sessionOpen(id) {
  try {
    callOp("session.config", { handle: id });
    return true;
  } catch (error) {
    assert.match(String(error?.message ?? error), /closed or never opened/);
    return false;
  }
}

test("a session released while its turn runs stays open until its prompt stream is read to the end", { timeout: TEST_TIMEOUT_MS }, async () => {
  // A session released by its handle (its object was collected) stays alive until its running turn's prompt stream is read to the end,
  // closed or released. The model holds its reply, so the turn is still running when the session is collected.
  const served = await modelServer(true);
  try {
    let id;
    let refs;
    const open = () => {
      const session = new ish.Agent({ model_config: served.model_config }).startSession();
      id = session[HANDLE]();
      refs = weakly(session);
      return session.prompt("x"); // only the running turn keeps the session open now
    };
    const stream = open();
    await served.asked;
    assert.ok(await collected(refs), "the session was never collected: the test would prove nothing");
    assert.ok(sessionOpen(id), "the session closed under its running turn");
    served.release();
    let count = 0;
    for await (const _event of stream) count += 1; // the loopback server answers on this event loop
    assert.ok(count > 0);
    assert.equal((await stream.resultAsync()).content, "done");
    stream.close();
    assert.ok(await eventually(() => !sessionOpen(id)), "the session stayed open after its turn's stream was read and closed");
  } finally {
    served.release();
    await served.close();
  }
});

test("a session's prompt stream and event stream are read to the end after the session is unreachable", { timeout: TEST_TIMEOUT_MS }, async () => {
  const served = await modelServer();
  try {
    let refs;
    const open = () => {
      const session = new ish.Agent({ model_config: served.model_config }).startSession();
      refs = weakly(session);
      return [session.prompt("x"), session.events()]; // only the two streams reach the session now
    };
    const [stream, events] = open();
    assert.ok(await collected(refs), "the session was never collected: the test would prove nothing");
    let count = 0;
    for await (const _event of stream) count += 1; // the loopback server answers on this event loop
    assert.ok(count > 0);
    assert.equal((await stream.resultAsync()).content, "done");
    stream.close();
    const kinds = [];
    for await (const event of events) {
      kinds.push(event.kind);
      if (event.kind === "turn_end") break;
    }
    assert.deepEqual(kinds.slice(-1), ["turn_end"]);
    assert.ok(!kinds.includes("session_closed"), String(kinds));
  } finally {
    await served.close();
  }
});

test("the user code a notice triggers runs after the notifications queued with it are taken (on-cancel callbacks)", { timeout: TEST_TIMEOUT_MS }, async () => {
  const host = core().host;
  const session = new Session(core(), new Map(), undefined, ["__ish_test_closed"]);
  host.sessions.set(session.id, session);
  const cancellation = new ish.Cancellation();
  session.pending.set("7", cancellation);
  const ran = [];
  cancellation.onCancel(() => ran.push("cancel"));
  host.take(0, "__ish_cancel", JSON.stringify({ id: 7 }), session.id);
  host.take(0, "__ish_test_closed", "{}", session.id);
  assert.deepEqual(ran, [], "user code ran while the notifications were taken");
  await new Promise((resolve) => setImmediate(resolve));
  await new Promise((resolve) => setImmediate(resolve));
  assert.deepEqual(ran, ["cancel"]);
});

test("a storage_close that throws reaches the caller of close", { timeout: TEST_TIMEOUT_MS }, () => {
  const store = new ish.Persistence({
    storage: () => null,
    storage_close: () => {
      throw new Error("disk close failed");
    },
  });
  assert.throws(() => store.close(), (error) => error.code === "host_callback_failed" && error.message === "disk close failed");
  store.close();
});

test("a collected object that held the last share of a store runs its asynchronous storage_close", { timeout: TEST_TIMEOUT_MS }, async () => {
  const closed = [];
  let watched;
  (() => {
    const store = new ish.Persistence({
      storage: (request) => (request.op === "query" ? [] : request.op === "get" ? null : true),
      storage_close: async () => {
        closed.push("closed");
      },
    });
    const context = new ish.Context({ persistence: store, namespace: "n" });
    store.close(); // the context now holds the last share
    watched = weakly(context);
  })();
  assert.deepEqual(closed, []);
  assert.ok(await collected(watched), "the context was never collected");
  assert.ok(await eventually(() => closed.length === 1), "the finalizer's release never ran storage_close");
});

test("a blocking close cannot wait for an asynchronous storage_close and says so", { timeout: TEST_TIMEOUT_MS }, () => {
  const store = new ish.Persistence({ storage: () => null, storage_close: async () => {} });
  assert.throws(() => store.close(), (error) => error.code === "async_handler_in_sync_call");
});

test("a chunk sent after the run ended raises chunk_refused", { timeout: TEST_TIMEOUT_MS }, () => {
  const kept = [];
  const agent = new ish.Agent({
    model_handler: (_request, chunks) => {
      kept.push(chunks);
      return { content: "done" };
    },
  });
  assert.equal(agent.run("x").content, "done");
  assert.throws(() => kept[0].send("late"), (error) => error instanceof ish.errors.IshError && error.code === "chunk_refused");
});

// The child of the next test: the store's handler is asynchronous, so no blocking call that needs the store can be answered.
const ASYNC_STORE_CHILD = `
import * as ish from ${JSON.stringify(new URL("../dist/index.js", import.meta.url).href)};
const store = new ish.Persistence({ storage: async (request) => (request.op === "query" ? [] : request.op === "get" ? null : request.op === "put_if" ? true : {}) });
const model_config = JSON.parse(process.env.FIXTURE_MODEL);
const code = (work) => {
  try {
    work();
    return "answered";
  } catch (error) {
    return error.code;
  }
};
const agent = (id) => new ish.Agent({ model_config, persistence: store, session_id: id });
const session = await agent("prompted").startSessionAsync();
const run = await ish.Evaluation.prepareRunAsync([{ id: "a", input: "x" }], { persistence: store, run_id: "run-1" });
console.log("startSession " + code(() => agent("blocking").startSession()));
console.log("prompt " + code(() => {
  const stream = session.prompt("x");
  for (const event of stream) if (event === undefined) break;
  stream.result();
}));
console.log("set " + code(() => new ish.Context({ persistence: store, namespace: "n" }).set("k", "v")));
console.log("finish " + code(() => run.finish({ status: "failed" })));
process.exit(0);
`;

test("a blocking call that needs a store with an asynchronous handler is refused, not hung", { timeout: TEST_TIMEOUT_MS }, async () => {
  // Opening the session and its turn do not wait for the store, so they answer; writing the context and finishing the eval run do,
  // and Rust says so on the requests they cannot end without.
  const { spawnSync } = await import("node:child_process");
  const served = await modelServerOnAThread();
  try {
    const env = { ...process.env, FIXTURE_MODEL: JSON.stringify(served.model_config) };
    const child = spawnSync(process.execPath, ["--input-type=module", "-e", ASYNC_STORE_CHILD], { env, encoding: "utf8", timeout: 60_000 });
    const expected = ["startSession answered", "prompt answered", "set async_handler_in_sync_call", "finish async_handler_in_sync_call"];
    assert.equal(child.stdout.trim(), expected.join("\n"), child.stderr);
  } finally {
    await served.close();
  }
});

// The child of the next test: an asynchronous tool of a session's turn waits on the event loop, and then a blocking call holds that loop.
const HELD_LOOP_CHILD = `
import * as ish from ${JSON.stringify(new URL("../dist/index.js", import.meta.url).href)};
const code = (work) => {
  try {
    return work() ?? "answered";
  } catch (error) {
    return error.code;
  }
};
const turn = async (block) => {
  let begun, release, cancelled;
  const started = new Promise((resolve) => (begun = resolve));
  const model_handler = (request) =>
    request.messages.some((message) => message.role === "tool") ? { content: "done" } : { tool_calls: [{ id: "c", name: "echo", arguments: { text: "a" } }] };
  const echo = new ish.Tool("echo", "Echo", "text: string", async (_args, request) => {
    begun();
    await new Promise((resolve) => (release = resolve));
    cancelled = request.isCancelled();
    return "echoed";
  }, { read_only: true });
  const session = await new ish.Agent({ model_handler, tools: [echo] }).startSessionAsync();
  const events = await session.eventsAsync();
  const stream = await session.promptAsync("x");
  await started;
  const answer = code(() => block(session, stream));
  release();
  let end;
  for await (const event of events) if (event.kind === "turn_end") { end = event.payload; break; }
  await session.closeAsync();
  return [answer, end.error?.code ?? end.stop_reason, cancelled];
};
setInterval(() => undefined, 1000); // a turn nobody reads keeps no event loop alive
const drained = (_session, stream) => { for (const event of stream) if (event === undefined) break; stream.result(); };
console.log(JSON.stringify([await turn(drained), await turn((session) => { session.config(); }), await turn((_session, stream) => stream.close())]));
process.exit(0);
`;

test("a blocking call refuses an asynchronous tool that already waits on the event loop when it cannot end without it", { timeout: TEST_TIMEOUT_MS }, async () => {
  const { spawnSync } = await import("node:child_process");
  const child = spawnSync(process.execPath, ["--input-type=module", "-e", HELD_LOOP_CHILD], { encoding: "utf8", timeout: 60_000 });
  assert.equal(child.signal, null, `the call hung: ${child.stderr}`);
  const refused = "async_handler_in_sync_call";
  assert.deepEqual(JSON.parse(child.stdout || "null"), [[refused, refused, true], ["answered", "end_turn", false], ["answered", "end_turn", false]], child.stderr);
});

test("every cancelled run wakes a tool that waits without limit", { timeout: TEST_TIMEOUT_MS }, async () => {
  // Each run is cancelled from inside its tool, which waits for nothing but that cancellation.
  const model_handler = () => ({ tool_calls: [{ id: "c1", name: "hold", arguments: { text: "x" } }] });
  let woke = 0;
  const runs = 100;
  for (let index = 0; index < runs; index += 1) {
    const cancellation = new ish.Cancellation();
    const wait = (_args, request) =>
      new Promise((resolve) => {
        request.onCancel(() => {
          woke += 1;
          resolve("woke");
        });
        cancellation.cancel();
      });
    const hold = new ish.Tool("hold", "d", "text: string", wait);
    const agent = new ish.Agent({ model_handler, tools: [hold] });
    await agent.runAsync("x", { cancellation });
  }
  for (let deadline = Date.now() + 10_000; woke < runs && Date.now() < deadline; ) await new Promise((resolve) => setTimeout(resolve, 10));
  assert.equal(woke, runs);
});

/**
 * Runs an agent whose tool `hold` runs already when Rust has given its request up, before the event loop says that it serves the request:
 * the request's cancel notice comes only after that, and must still find the function's Cancellation. `over` ends the request.
 */
async function told_after_the_request_is_over({ over, tool, settle, timeout_ms = 0 }) {
  const native = core().native;
  const { ish_ffi_callback_on_loop: onLoop, ish_ffi_spawn_completion: spawn } = native;
  const cell = new Int32Array(new SharedArrayBuffer(4));
  const answers = [];
  native.ish_ffi_callback_on_loop = (id, loop) => {
    over(native, id, cancellation);
    for (const deadline = Date.now() + 10_000; onLoop(id, 0) === 0 && Date.now() < deadline; ) Atomics.wait(cell, 0, 0, 1);
    answers.push(onLoop(id, loop) !== 0);
    return onLoop(id, loop);
  };
  native.ish_ffi_spawn_completion = (entry, payload, event, notify, user, token, _timeout, mask) => spawn(entry, payload, event, notify, user, token, timeout_ms, mask);
  const cancellation = new ish.Cancellation();
  let told = 0;
  let turns = 0;
  let wake;
  const woke = new Promise((resolve) => (wake = resolve));
  const work = woke.then(settle);
  const wait = (_args, request) => {
    request.onCancel(() => {
      told += 1;
      wake("woke");
    });
    return work;
  };
  const hold = new ish.Tool("hold", "d", "text: string", wait, tool);
  const model_handler = () => (++turns === 1 ? { tool_calls: [{ id: "c1", name: "hold", arguments: { text: "x" } }] } : { content: "done" });
  const kept = core().host.failures.size;
  try {
    const answer = await new ish.Agent({ model_handler, tools: [hold], tool_errors: "raise" }).runAsync("x", { cancellation }).then((response) => response.stop_reason, (error) => error.code);
    assert.deepEqual(answers, [true], "the request was not over when the event loop took it: the test proves nothing");
    let timer;
    const late = new Promise((resolve) => (timer = setTimeout(resolve, 10_000, "never told")));
    assert.equal(await Promise.race([woke, late]), "woke");
    clearTimeout(timer);
    await new Promise((resolve) => setImmediate(resolve));
    assert.equal(told, 1);
    await work.catch(() => undefined);
    await new Promise((resolve) => setImmediate(resolve)); // an unhandled rejection would fail the test here
    assert.equal(core().host.failures.size, kept, "a late failure was kept");
    return answer;
  } finally {
    native.ish_ffi_callback_on_loop = onLoop;
    native.ish_ffi_spawn_completion = spawn;
  }
}

test("a tool that already runs when Rust gives its request up is told of the cancel once", { timeout: TEST_TIMEOUT_MS }, async () => {
  // A cancel drops the request of a read-only tool at once.
  const answer = await told_after_the_request_is_over({ tool: { read_only: true }, settle: (value) => value, over: (_native, _id, cancellation) => cancellation.cancel() });
  assert.equal(answer, "cancelled");
});

test("a tool that already runs and fails after its request is over is told once, and its late failure is nobody's", { timeout: TEST_TIMEOUT_MS }, async () => {
  const settle = () => {
    throw new Error("late");
  };
  const answer = await told_after_the_request_is_over({ tool: { read_only: true }, settle, over: (_native, _id, cancellation) => cancellation.cancel() });
  assert.equal(answer, "cancelled");
});

test("a tool that is not read-only and already runs when its request times out is told once", { timeout: TEST_TIMEOUT_MS }, async () => {
  assert.equal(await told_after_the_request_is_over({ tool: {}, settle: (value) => value, over: () => undefined, timeout_ms: 2_000 }), "handler_timeout");
});

test("a tool that already runs when Rust refuses its request for the event loop is told once", { timeout: TEST_TIMEOUT_MS }, async () => {
  const over = (native, id) => native.ish_ffi_callback_reject_async(id);
  assert.equal(await told_after_the_request_is_over({ tool: {}, settle: (value) => value, over }), "async_handler_in_sync_call");
});

test("a function refused for its promise in a blocking call is told once and keeps its Cancellation until the promise ends", { timeout: TEST_TIMEOUT_MS }, async () => {
  let told = 0;
  let request;
  let end;
  const work = new Promise((_resolve, reject) => (end = reject));
  const wait = (_args, cancellation) => {
    request = cancellation;
    cancellation.onCancel(() => (told += 1));
    return work;
  };
  const model_handler = () => ({ tool_calls: [{ id: "c1", name: "hold", arguments: { text: "x" } }] });
  const agent = new ish.Agent({ model_handler, tools: [new ish.Tool("hold", "d", "text: string", wait)], tool_errors: "raise" });
  assert.throws(() => agent.run("x"), { code: "async_handler_in_sync_call" });
  assert.equal(told, 1);
  assert.ok(request.isCancelled(), "the request was forgotten while its promise runs");
  end(new Error("late")); // nobody's failure: an unhandled rejection would fail the test
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(told, 1);
});

test("a tool whose request timed out while the event loop was busy never starts", { timeout: TEST_TIMEOUT_MS }, async () => {
  const native = core().native;
  const { ish_ffi_callback_complete: complete, ish_ffi_spawn_completion: spawn } = native;
  let started = 0;
  let turns = 0;
  native.ish_ffi_spawn_completion = (entry, payload, event, notify, user, token, _timeout, mask) => spawn(entry, payload, event, notify, user, token, 2_000, mask);
  native.ish_ffi_callback_complete = (id, text) => {
    const status = complete(id, text);
    // The model's answer makes Rust ask for the tool; the thread is busy until that request has timed out.
    Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 4_000);
    return status;
  };
  const tool = new ish.Tool("work", "d", "text: string", () => String((started += 1)));
  const model_handler = () => (++turns === 1 ? { tool_calls: [{ id: "c1", name: "work", arguments: { text: "x" } }] } : { content: "done" });
  try {
    await assert.rejects(new ish.Agent({ model_handler, tools: [tool], tool_errors: "raise" }).runAsync("x"), { code: "handler_timeout", message: /HandlerTimeout.*2000 ms/ });
    assert.equal(started, 0);
  } finally {
    native.ish_ffi_callback_complete = complete;
    native.ish_ffi_spawn_completion = spawn;
  }
});

test("an asynchronously opened stream read to its end with blocking pulls keeps no failed handler's error", { timeout: TEST_TIMEOUT_MS }, async () => {
  let turns = 0;
  const model_handler = () => (++turns === 1 ? { tool_calls: [{ id: "c1", name: "fail", arguments: { text: "x" } }] } : { content: "done" });
  const tool = new ish.Tool("fail", "d", "text: string", () => {
    throw new Error("the tool failed");
  });
  const kept = core().host.failures.size;
  const stream = await new ish.Agent({ model_handler, tools: [tool] }).streamAsync("x");
  for (let event = stream.next(); event !== undefined; event = stream.next());
  assert.equal(turns, 2);
  assert.equal(core().host.failures.size, kept);
  stream.close();
});

test("a blocking pull behind an asynchronous one of the same thread is refused and takes no event", { timeout: TEST_TIMEOUT_MS }, async () => {
  const open = () => new ish.Agent({ model_handler: (_request, chunks) => (chunks.send("a"), chunks.send("b"), { content: "ab" }) }).stream("x");
  const [reference, stream] = [open(), open()];
  const expected = [...reference].map((event) => event.event_type);
  const waiting = stream.nextAsync();
  assert.throws(() => stream.next(), (error) => error instanceof ish.errors.InvalidArgumentError && /await that pull first/.test(error.message));
  const events = [await waiting, stream.next()];
  for (const event of stream) events.push(event);
  assert.deepEqual(events.map((event) => event.event_type), expected);
  for (const each of [reference, stream]) each.close();
});

// The child of the next test counts its own threads: in a process of its own no other test's threads come and go.
const WORKER_PUMPS_CHILD = `
const { readFileSync } = require("node:fs");
const { Worker } = require("node:worker_threads");
const threads = () => Number(/Threads:\\s+(\\d+)/.exec(readFileSync("/proc/self/status", "utf8"))[1]);
const terminated = process.env.TERMINATE === "1";
// A worker that is to be terminated stays alive with a store open, whose requests its watched pump takes.
const source = \`
  const { parentPort, workerData } = require("node:worker_threads");
  import(workerData.url).then(async (ish) => {
    await new ish.Agent({ model_handler: () => ({ content: "done" }) }).runAsync("x");
    if (workerData.terminated) {
      const store = new ish.Persistence({ storage: (request) => (request.op === "query" ? [] : request.op === "put_if" ? true : {}) });
      new ish.Context({ persistence: store, namespace: "n" }).set("k", "v");
      setInterval(() => {}, 1000);
    }
    parentPort.postMessage("done");
  });
\`;
const once = () =>
  new Promise((resolve, reject) => {
    const worker = new Worker(source, { eval: true, workerData: { url: process.env.ISH_SDK_URL, terminated } });
    worker.once("error", reject);
    worker.once("exit", resolve);
    if (terminated) worker.once("message", () => worker.terminate());
  });
(async () => {
  for (let run = 0; run < 3; run += 1) await once(); // the runtime's own threads are started
  const before = threads();
  const runs = 12;
  for (let run = 0; run < runs; run += 1) await once();
  let after = threads();
  for (let deadline = Date.now() + 10000; after >= before + runs && Date.now() < deadline; after = threads()) await new Promise((resolve) => setTimeout(resolve, 20));
  console.log(after < before + runs ? "released" : before + " threads before " + runs + " workers, " + after + " after");
  process.exit(0);
})();
`;

test("a worker thread that ends leaves no pump behind", { timeout: TEST_TIMEOUT_MS }, async (context) => {
  const { existsSync } = await import("node:fs");
  if (!existsSync("/proc/self/status")) return context.skip("thread counts are read from /proc");
  const { spawnSync } = await import("node:child_process");
  for (const TERMINATE of ["0", "1"]) {
    const env = { ...process.env, ISH_SDK_URL: new URL("../dist/index.js", import.meta.url).href, TERMINATE };
    const child = spawnSync(process.execPath, ["-e", WORKER_PUMPS_CHILD], { env, encoding: "utf8", timeout: 90_000 });
    assert.equal(child.stdout.trim(), "released", `terminate ${TERMINATE}: ${child.signal} ${child.stderr}`);
  }
});

// The child of the next test: a worker ends (terminated by its parent, or by its own process.exit) while a pull, a call that serves no
// handler, waits for a model server that answers after one second; the process then lives on until the turn has ended in Rust.
const WORKER_ENDS_MID_RUN_CHILD = `
const { createServer } = require("node:http");
const { Worker } = require("node:worker_threads");
const source = \`
  const { workerData } = require("node:worker_threads");
  import(workerData.url).then((ish) => {
    const model_config = { provider: "openai_chat", name: "fixture", base_url: workerData.base_url, api_key: "fixture", retry_attempts: 0 };
    const turn = new ish.Agent({ model_config }).startSession().prompt("x");
    (async () => { for await (const event of turn); })();
    if (workerData.exits) setTimeout(() => process.exit(0), 200);
  });
\`;
const text = { choices: [{ index: 0, delta: { role: "assistant", content: "done" }, finish_reason: "stop" }] };
let ended = 0;
const server = createServer((request, response) => {
  if (process.env.EXITS !== "1") setTimeout(() => worker.terminate(), 200);
  setTimeout(() => {
    response.writeHead(200, { "Content-Type": "text/event-stream", Connection: "close" });
    response.end("data: " + JSON.stringify(text) + "\\n\\ndata: [DONE]\\n\\n");
    setTimeout(() => {
      server.close();
      console.log(ended === 1 ? "lived on" : "the worker had not ended");
    }, 500);
  }, 1000);
  request.resume();
});
let worker;
server.listen(0, "127.0.0.1", () => {
  const base_url = "http://127.0.0.1:" + server.address().port + "/v1";
  worker = new Worker(source, { eval: true, workerData: { url: process.env.ISH_SDK_URL, base_url, exits: process.env.EXITS === "1" } });
  worker.once("exit", () => (ended += 1));
});
`;

test("a worker that ends while a call without handlers runs does not end the process", { timeout: TEST_TIMEOUT_MS }, async () => {
  const { spawnSync } = await import("node:child_process");
  for (const EXITS of ["0", "1"]) {
    const env = { ...process.env, ISH_SDK_URL: new URL("../dist/index.js", import.meta.url).href, EXITS };
    const child = spawnSync(process.execPath, ["-e", WORKER_ENDS_MID_RUN_CHILD], { env, encoding: "utf8", timeout: 60_000 });
    assert.deepEqual([child.status, child.stdout.trim()], [0, "lived on"], `process.exit ${EXITS}: ${child.signal} ${child.stderr}`);
  }
});

test("every call that runs on a Rust thread is routed before it starts", { timeout: TEST_TIMEOUT_MS }, async () => {
  // Nothing takes a request of a session that is not routed: it fails at once. So the route comes first.
  const native = core().native;
  const wrapped = ["ish_ffi_pump_route", "ish_ffi_spawn_completion", "ish_ffi_persistence_open_connector_completion", "ish_ffi_async_jobs_open_fleet_completion"];
  const originals = wrapped.map((name) => native[name]);
  const [routed, started] = [new Set(), []];
  native.ish_ffi_pump_route = (pump, notify, user) => (pump ? routed.add(user) : routed.delete(user), originals[0](pump, notify, user));
  native.ish_ffi_spawn_completion = (...args) => (started.push(["call", routed.has(args[4])]), originals[1](...args));
  for (const index of [2, 3]) native[wrapped[index]] = (...args) => (started.push([wrapped[index], routed.has(args[2])]), originals[index](...args));
  try {
    const context = new ish.Context();
    await context.setAsync("k", 1); // serves no handler
    context.close();
    await new ish.Agent({ model_handler: model }).runAsync("x"); // serves handlers
    new ish.Persistence({ storage: (request) => (request.op === "query" ? [] : request.op === "put_if" ? true : {}) }).close();
    new ish.Fleet([new ish.Subagent("worker", "d", () => "done")]).close();
  } finally {
    wrapped.forEach((name, index) => (native[name] = originals[index]));
  }
  assert.deepEqual([...new Set(started.map(([entry]) => entry))].sort(), ["call", ...wrapped.slice(2)].sort());
  assert.deepEqual(started.filter(([, first]) => !first), []);
});

test("a Node that does not offer what the library's module needs is library_load_failed", { timeout: TEST_TIMEOUT_MS }, async () => {
  const { spawnSync } = await import("node:child_process");
  const env = { ...process.env, ISH_SDK_URL: new URL("../dist/index.js", import.meta.url).href };
  const source = `
    (async () => {
      const load = process.dlopen;
      process.dlopen = (module, path, ...flags) => (path.includes("ish_core") ? undefined : load.call(process, module, path, ...flags));
      const ish = await import(process.env.ISH_SDK_URL);
      await new ish.Context().setAsync("k", 1).catch((error) => console.log(error.code));
    })().catch((error) => console.log(error.code));
  `;
  const child = spawnSync(process.execPath, ["-e", source], { env, encoding: "utf8", timeout: 60_000 });
  assert.deepEqual([child.status, child.stdout.trim()], [0, "library_load_failed"], child.stderr);
});

test("a pump nothing can watch is spawn_failed, and the next call tries again", { timeout: TEST_TIMEOUT_MS }, async () => {
  const { spawnSync } = await import("node:child_process");
  const env = { ...process.env, ISH_SDK_URL: new URL("../dist/index.js", import.meta.url).href };
  const source = `
    (async () => {
      const load = process.dlopen;
      process.dlopen = (module, path, ...flags) => {
        load.call(process, module, path, ...flags);
        if (path.includes("ish_core")) module.exports = { notify: module.exports.notify, watch: () => 4n };
      };
      const ish = await import(process.env.ISH_SDK_URL);
      const told = (error) => console.log(error.code, error.details.status);
      const use = async () => new ish.Context().setAsync("k", 1);
      await use().catch(told);
      process.dlopen = load;
      await use().then(() => console.log("works"), told);
    })();
  `;
  const child = spawnSync(process.execPath, ["-e", source], { env, encoding: "utf8", timeout: 60_000 });
  assert.deepEqual([child.status, child.stdout.trim()], [0, "spawn_failed 4\nworks"], child.stderr);
});

// Only workers open ish here, one after the other: each ends in its own way, most of them in the middle of a run whose tools and model
// Rust asks from its own threads, and the next one opens ish again. A thread of Rust left inside an environment that has ended is a crash
// of the process.
const WORKER_ENDS_CHILD = `
const { Worker } = require("node:worker_threads");
const source = \`
const { parentPort, workerData } = require("node:worker_threads");
import(workerData.url).then(async (ish) => {
  let asked = 0;
  const steps = workerData.end === "last" ? 3 : 1000000;
  const model_handler = () => (++asked < steps ? { tool_calls: [{ id: "c" + asked, name: "echo", arguments: {} }] } : { content: "done" });
  const echo = new ish.Tool("echo", "Echoes.", { type: "object" }, () => {
    if (asked === 5) parentPort.postMessage("running");
    if (asked === 5 && workerData.end === "exit") process.exit(0);
    return "x";
  });
  const answer = await new ish.Agent({ model_handler, tools: [echo] }).runAsync("x", { max_turns: 1000000 });
  parentPort.postMessage(answer.content);
});
\`;
const end = (how) =>
  new Promise((resolve, reject) => {
    let last;
    const worker = new Worker(source, { eval: true, workerData: { url: process.env.ISH_SDK_URL, end: how } });
    worker.on("message", (text) => {
      last = text;
      if (how === "terminate") worker.terminate();
    });
    worker.once("error", reject);
    worker.once("exit", () => resolve(last));
  });
(async () => {
  const seen = [];
  for (let round = 0; round < 5; round += 1) for (const how of ["terminate", "last", "exit", "last"]) seen.push(await end(how));
  console.log(seen.join(" ") === Array(5).fill("running done running done").join(" ") ? "ended" : seen.join(" "));
})();
`;

test("a worker that ends in the middle of a run is left alone, and the next worker opens ish", { timeout: TEST_TIMEOUT_MS }, async () => {
  const { spawnSync } = await import("node:child_process");
  const env = { ...process.env, ISH_SDK_URL: new URL("../dist/index.js", import.meta.url).href };
  const child = spawnSync(process.execPath, ["-e", WORKER_ENDS_CHILD], { env, encoding: "utf8", timeout: 90_000 });
  assert.equal(child.stdout.trim(), "ended", `${child.signal ?? child.status} ${child.stderr}`);
});

// A JavaScript host answers a storage connector only on its one thread, so every blocking call on a
// handle made from the store has to serve it. In a child process: a call that waits for an answer the
// thread cannot give blocks it for good.
const ONE_THREAD_HOST = `
import * as ish from INDEX;
const rows = new Map();
const storage = (request) => {
  const slot = request.collection + "\\u0000" + request.key;
  const found = rows.get(slot);
  switch (request.op) {
    case "get": return found === undefined ? null : found.record;
    case "put": rows.set(slot, { collection: request.collection, record: request.record }); return null;
    case "put_if":
      if ((found?.record.revision ?? null) !== (request.expected_revision ?? null)) return false;
      rows.set(slot, { collection: request.collection, record: request.record });
      return true;
    case "delete": return rows.delete(slot);
    default: return [...rows.values()].filter((row) => row.collection === request.collection).map((row) => row.record);
  }
};
const store = new ish.Persistence({ storage });
const cases = [{ id: "c", input: "x", expected_output_contains: "x" }];
const run = ish.Evaluation.prepareRun(cases, { persistence: store, run_id: "r" });
run.recordCase({ output: "x" });
const finished = run.finish();
const context = new ish.Context({ persistence: store, namespace: "n" });
context.set("k", "v");
const value = context.get("k").value;
context.close();
run.close();
console.log(JSON.stringify({ finished: finished.finished, value }));
store.close();
`;

// A blocking call cannot wait for an asynchronous handler: it refuses, on the calling thread, rather than wait.
const ONE_THREAD_ASYNC_HOST = ONE_THREAD_HOST.slice(0, ONE_THREAD_HOST.indexOf("const store =")).replace("const storage = ", "const answer = ") + `
// Asynchronous once the objects exist: their construction is a blocking call too.
let later = false;
const storage = (request) => (later ? Promise.resolve(answer(request)) : answer(request));
const store = new ish.Persistence({ storage });
const cases = [{ id: "c", input: "x", expected_output_contains: "x" }];
const run = await ish.Evaluation.prepareRunAsync(cases, { persistence: store, run_id: "r" });
await run.recordCaseAsync({ output: "x" });
const context = new ish.Context({ persistence: store, namespace: "n" });
later = true;
const codes = [() => run.finish(), () => context.set("k", "v")].map((call) => {
  try {
    call();
    return "answered";
  } catch (error) {
    return error.code;
  }
});
console.log(JSON.stringify({ codes }));
process.exit(0);
`;

function oneThreadHost(script) {
  return async () => {
    const { spawnSync } = await import("node:child_process");
    const module = (path) => JSON.stringify(new URL(path, import.meta.url).href);
    const source = script.replace("INDEX", module("../dist/index.js"));
    const child = spawnSync(process.execPath, ["--input-type=module", "-e", source], { encoding: "utf8", timeout: 60_000 });
    assert.equal(child.signal, null, `the host hung: ${child.stderr}`);
    assert.equal(child.status, 0, child.stderr);
    return JSON.parse(child.stdout.trim().split("\n").at(-1));
  };
}

test("blocking calls on a run and a context of a host store answer on a one-thread host", { timeout: TEST_TIMEOUT_MS }, async () => {
  assert.deepEqual(await oneThreadHost(ONE_THREAD_HOST)(), { finished: true, value: "v" });
});

test("blocking calls on a run and a context of an asynchronous host store refuse on a one-thread host and do not hang", { timeout: TEST_TIMEOUT_MS }, async () => {
  assert.deepEqual(await oneThreadHost(ONE_THREAD_ASYNC_HOST)(), { codes: ["async_handler_in_sync_call", "async_handler_in_sync_call"] });
});

test("a streamed run is not something its store uses: a blocking run on the store does not serve it", { timeout: TEST_TIMEOUT_MS }, async () => {
  const { mkdtempSync, rmSync } = await import("node:fs");
  const { tmpdir } = await import("node:os");
  const { join } = await import("node:path");
  const directory = mkdtempSync(join(tmpdir(), "ish-uses-"));
  const store = new ish.Persistence({ path: join(directory, "store.sqlite") });
  const stream = await new ish.Agent({ model_handler: async () => ({ content: "streamed" }), persistence: store }).streamAsync("x");
  // The blocking run waits for a model server that answers only once this thread, blocked on the run, has taken the streamed run's request for
  // its model; the pull that makes the streamed run ask starts when the blocking run has.
  const gate = new Int32Array(new SharedArrayBuffer(4));
  const served = await modelServerOnAThread(gate);
  const native = core().native;
  const { ish_ffi_union_variant: union, ish_ffi_pump_next: next } = native;
  const needed = [];
  let pulled;
  native.ish_ffi_union_variant = (...args) => {
    const answer = union(...args);
    if (args[0] === "HostPumpSpawn" && JSON.parse(args[1]).entry === "ish_ffi_agent_run_completion_v2") pulled ??= stream.nextAsync();
    return answer;
  };
  native.ish_ffi_pump_next = (own, shared) => {
    const text = next(own, shared);
    const item = JSON.parse(text);
    if (item?.routed && item.id !== 0 && own !== 0) {
      needed.push(item.needed);
      Atomics.store(gate, 0, 1);
      Atomics.notify(gate, 0);
    }
    return text;
  };
  try {
    assert.equal(new ish.Agent({ model_config: served.model_config, persistence: store }).run("y").content, "done");
    assert.deepEqual(needed, [false]);
    await pulled;
    for await (const event of stream) assert.ok(event.event_type);
    assert.equal(stream.result().content, "streamed");
  } finally {
    Object.assign(native, { ish_ffi_union_variant: union, ish_ffi_pump_next: next });
    await served.close();
    stream.close();
    store.close();
    rmSync(directory, { recursive: true, force: true });
  }
});

// The child of the next test: an exit handler makes a blocking call on a store's handle, on the main thread or in a worker.
const EXIT_HANDLER_CHILD = `
const { writeSync } = require("node:fs");
const { Worker, isMainThread } = require("node:worker_threads");
const program = (close) => \`
  const { writeSync } = require("node:fs");
  import(\${JSON.stringify(process.env.ISH_SDK_URL)}).then((ish) => {
    let writes = 0;
    const store = new ish.Persistence({ storage: (request) => (request.op === "query" ? [] : ((writes += request.op === "get" ? 0 : 1), request.op === "put_if" ? true : {})) });
    const context = new ish.Context({ persistence: store, namespace: "n" });
    process.on("exit", () => {
      context.set("state", "ended");
      \${close ? "store.close();" : ""}
      writeSync(1, writes > 0 ? "written" : "no write");
    });
  });
\`;
const source = program(process.env.CLOSE === "1");
if (process.env.IN_WORKER === "1") new Worker(source, { eval: true }).once("exit", (code) => (process.exitCode = code));
else eval(source);
`;

test("a blocking call in an exit handler is served, not hung", { timeout: TEST_TIMEOUT_MS }, async () => {
  const { spawnSync } = await import("node:child_process");
  const url = new URL("../dist/index.js", import.meta.url).href;
  for (const IN_WORKER of ["0", "1"]) {
    for (const CLOSE of ["0", "1"]) {
      const env = { ...process.env, ISH_SDK_URL: url, IN_WORKER, CLOSE };
      const child = spawnSync(process.execPath, ["-e", EXIT_HANDLER_CHILD], { env, encoding: "utf8", timeout: 60_000 });
      assert.deepEqual([child.status, child.stdout], [0, "written"], `worker ${IN_WORKER}, close ${CLOSE}: ${child.signal} ${child.stderr}`);
    }
  }
});

test("the error of a failed streamed run has the thrown object as its cause, however the stream was read", { timeout: TEST_TIMEOUT_MS }, async () => {
  const thrown = new Error("the model is down");
  const model_handler = () => {
    throw thrown;
  };
  const caused = (error) => error instanceof ish.errors.IshError && error.cause === thrown;
  const before = core().host.failures.size;
  const blocking = new ish.Agent({ model_handler }).stream("x");
  for (const _event of blocking);
  assert.throws(() => blocking.result(), caused);
  const looped = await new ish.Agent({ model_handler }).streamAsync("x");
  for await (const _event of looped);
  await assert.rejects(looped.resultAsync(), caused);
  const pulled = await new ish.Agent({ model_handler }).streamAsync("x");
  for (let event = pulled.next(); event !== undefined; event = pulled.next());
  assert.throws(() => pulled.result(), caused);
  assert.equal(core().host.failures.size, before);
  for (const stream of [blocking, looped, pulled]) {
    stream.close();
    assert.equal(stream.call.session.kept.size, 0, "a closed stream keeps a failed handler's error");
  }
});

test("a session, a server and a validation layer the agent's own members alone, as every SDK does", { timeout: TEST_TIMEOUT_MS }, async () => {
  const native = core().native;
  const call = native.ish_ffi_call;
  const sent = [];
  native.ish_ffi_call = (operation, payload) => {
    if (operation === "agent.request.layer") sent.push(JSON.parse(payload).layers);
    return call(operation, payload);
  };
  try {
    const served = await modelServer();
    const agent = new ish.Agent({ model_config: served.model_config, session_id: "alone" });
    try {
      agent.validate();
      await agent.validateAsync();
      agent.startSession().close();
      (await agent.startSessionAsync()).close();
      // a load without a store is refused, after its agent was layered
      assert.throws(() => agent.loadSession("absent"), ish.errors.IshError);
      await assert.rejects(agent.loadSessionAsync("absent"), ish.errors.IshError);
    } finally {
      await served.close();
    }
  } finally {
    native.ish_ffi_call = call;
  }
  assert.deepEqual(sent.map((layers) => layers.length), [1, 1, 1, 1, 1, 1]);
  for (const [own] of sent.slice(2)) assert.equal(own.session_id, "alone");
});

test("a released run claim lets the run id be prepared again", { timeout: TEST_TIMEOUT_MS }, () => {
  const persistence = new ish.Persistence();
  const prepare = () => ish.Evaluation.prepareRun([{ id: "a", input: "x" }], { persistence, run_id: "run-1" });
  const abandoned = prepare();
  assert.throws(prepare, ish.errors.IshError);
  assert.deepEqual({ ...ish.Evaluation.releaseRunClaim("run-1", { persistence }) }, { released: true, run_id: "run-1" });
  assert.equal(ish.Evaluation.releaseRunClaim("run-1", { persistence }).released, false); // nothing is claimed any more
  prepare().close();
  abandoned.close();
  persistence.close();
});

// Rust is stood in for: it cannot be made to answer an event its own SDK does not know. Which event a pull asks for is kept by Rust,
// which records a delivery before it answers (tested there), so every form of pull is one call that names the stream and the operation.
for (const operation of ["agent.stream.advance", "session.events.advance"]) {
  test(`${operation}: an event that cannot be decoded is the pull's error`, { timeout: TEST_TIMEOUT_MS }, async () => {
    const native = core();
    const asked = [];
    const answer = (call) => {
      asked.push(JSON.parse(call.payload));
      return { sequence: asked.length, event: 7 };
    };
    const { stream } = native.call("agent.stream.open", {});
    const pulls = new Pulls(operation, () => stream);
    const pumped = Object.assign(Object.create(StreamPump.prototype), {
      call: {},
      spawnCall: (_entry, payload) => ((pumped.data = answer({ payload })), 2),
      pump: () => ({ done: JSON.stringify({ ok: true, data: pumped.data }) }), // what Rust keeps of the pump: the call has ended
    });
    const undecodable = { code: "decode_failed" };
    try {
      native.runBlocking = (call) => answer(call);
      assert.throws(() => pulls.next(), undecodable);
      assert.throws(() => pulls.next(undefined, pumped), undecodable);
    } finally {
      delete native.runBlocking;
    }
    try {
      native.runAsync = async (call) => answer(call); // set where its delete is certain: a stand-in left behind fails every later test
      await assert.rejects(pulls.nextAsync(), undecodable);
    } finally {
      delete native.runAsync;
      native.call("handle.close", { handle: stream });
    }
    assert.equal(asked.length, 3);
    for (const { stream: named, operation: advance } of asked) assert.deepEqual([named, advance], [stream, operation]);
  });
}

// Rust is stood in for, as above: the same answer of `agent.stream.result` reaches a stream that pumps and one that does not.
test("agent.stream.result: a pumped stream decodes the answer as a direct one does", { timeout: TEST_TIMEOUT_MS }, () => {
  const native = core();
  const answer = (part) => ({
    trace_id: "t", content: "c", history: [{ role: "user", content: [part] }], tool_calls_count: 0, duration_ms: 1, total_tokens: 1,
    prompt_tokens: 1, completion_tokens: 0, reasoning_tokens: 0, total_cost_usd: 0, cost_estimate_complete: true,
    verification: { status: "not_configured", structured_output_configured: false, structured_output_validated: false, expected_artifacts: [], missing_artifacts: [] },
    warnings: [], stop_reason: "end_turn", background_jobs: [],
  });
  const stream = (pumped) => Object.assign(Object.create(ish.AgentStream.prototype), { cell: { id: () => "stream" }, call: undefined, pumped, ended: false });
  const results = (data) => {
    const state = { released: 0 };
    const pumped = Object.assign(Object.create(StreamPump.prototype), {
      call: {},
      spawnCall: () => 2,
      pump: () => ({ done: JSON.stringify({ ok: true, data }) }),
      finish: () => "",
      release: () => void (state.released += 1),
    });
    native.call = () => data;
    return { state, direct: () => stream(undefined).result(), pumped: () => stream(pumped).result() };
  };
  try {
    const good = results(answer({ type: "text", text: "hi" }));
    assert.deepEqual(good.pumped(), good.direct());
    const bad = results(answer(7));
    assert.throws(bad.direct, { code: "decode_failed" });
    assert.throws(bad.pumped, { code: "decode_failed" });
    assert.equal(bad.state.released, 1);
  } finally {
    delete native.call;
  }
});

test("consuming a stream of stream() asynchronously leaves the event loop free", { timeout: TEST_TIMEOUT_MS }, async () => {
  // The model server answers on this event loop, so an asynchronous pull that blocked the thread would never end. In a child process:
  // a blocked thread cannot run the test's own timeout.
  const { spawnSync } = await import("node:child_process");
  const child = spawnSync(process.execPath, ["--input-type=module", "-e", ASYNC_CONSUMPTION_CHILD], { encoding: "utf8", timeout: 60_000 });
  assert.ok(child.status === 0 && child.stdout.includes("async consumption child ok"), `signal ${child.signal} ${child.stdout}${child.stderr}`);
});

const ASYNC_CONSUMPTION_CHILD = `
import { createServer } from "node:http";
import { setFlagsFromString } from "node:v8";
import { runInNewContext } from "node:vm";
import * as ish from ${JSON.stringify(new URL("../dist/index.js", import.meta.url).href)};
const served = async (answers) => {
  const server = createServer((request, response) => {
    request.resume();
    request.on("end", () => {
      if (!answers) return;
      const text = { choices: [{ index: 0, delta: { role: "assistant", content: "done" } }] };
      const end = { choices: [{ index: 0, delta: {}, finish_reason: "stop" }], usage: { prompt_tokens: 1, completion_tokens: 1, total_tokens: 2 } };
      response.writeHead(200, { "Content-Type": "text/event-stream", Connection: "close" });
      response.end("data: " + JSON.stringify(text) + "\\n\\ndata: " + JSON.stringify(end) + "\\n\\ndata: [DONE]\\n\\n");
    });
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  server.unref();
  const model_config = { provider: "openai_chat", name: "m", base_url: "http://127.0.0.1:" + server.address().port + "/v1", api_key: "k", retry_attempts: 0 };
  return new ish.Agent({ model_config });
};
const agent = await served(true);
const loop = agent.stream("x");
let events = 0;
for await (const _event of loop) events += 1;
if (events === 0) throw new Error("no events");
const pulled = agent.stream("x");
while ((await pulled.nextAsync()) !== undefined);
if ((await pulled.resultAsync()).content !== "done") throw new Error("the result of the run");
const early = agent.stream("x");
await early.resultAsync().then(
  () => { throw new Error("a result before the end"); },
  (error) => { if (error.code !== "stream_not_finished") throw error; },
);
await early.closeAsync();
const cancellation = new ish.Cancellation();
const waiting = (await served(false)).stream("x", { cancellation });
setTimeout(() => cancellation.cancel(), 50);
for await (const _event of waiting);
const stopped = await waiting.resultAsync();
if (stopped.stop_reason !== "cancelled") throw new Error("the run ended for " + stopped.stop_reason);
// A pull that waits while its stream is closed settles. The pending pull is collected with the pump when nothing but the closed stream held
// it (a collection after close() shows that), and the run's final notice may or may not come before the pump is released: so often.
setFlagsFromString("--expose-gc");
const collect = runInNewContext("gc");
const silent = await served(false);
for (let attempt = 0; attempt < 30; attempt += 1) {
  const closed = silent.stream("x");
  const pulling = closed.nextAsync().then(() => "settled", () => "settled");
  setTimeout(() => { closed.close(); if (attempt % 2 === 0) setImmediate(collect); }, 20);
  if ((await pulling) !== "settled") throw new Error("the pull of a closed stream");
}
console.log("async consumption child ok");
`;

test("a persistence over a storage function sends the members of its request", { timeout: TEST_TIMEOUT_MS }, () => {
  const native = core();
  const sent = [];
  const opened = native.openRetained;
  native.openRetained = (entry, payload, session) => (sent.push(JSON.parse(payload)), opened.call(native, entry, payload, session));
  try {
    new ish.Persistence({ storage: () => null, path: "x.db", sqlite_synchronous: "FULL", sqlite_busy_timeout_ms: 5, capacity: 8 }).close();
  } finally {
    delete native.openRetained;
  }
  assert.deepEqual(sent, [{ capacity: 8, close_function: false }]);
});

test("a method that answers an object refuses an answer without a handle", { timeout: TEST_TIMEOUT_MS }, () => {
  const sdk = core();
  try {
    for (const data of [{}, { run_handle: "" }, { run_handle: null }]) {
      // the call itself, not the native entry: which entry it takes depends on whether another test's store is still open
      sdk.call = (operation, ...rest) => (operation === "eval.run.prepare" ? data : Object.getPrototypeOf(sdk).call.call(sdk, operation, ...rest));
      assert.throws(
        () => ish.Evaluation.prepareRun([{ id: "a", input: "x" }], { persistence: new ish.Persistence(), run_id: "no-handle" }),
        (error) => error.code === "no_handle",
      );
    }
  } finally {
    delete sdk.call;
  }
});

test("an open that answers without a handle is refused and retains nothing", { timeout: TEST_TIMEOUT_MS }, () => {
  const sdk = core();
  const before = sdk.host.sessions.size;
  for (const data of [{}, { handle: "" }, { handle: null }, null]) {
    sdk.native.ish_test_open = () => JSON.stringify({ ok: true, data });
    try {
      assert.throws(() => sdk.openRetained("ish_test_open", "{}", new Session(sdk, new Map(), undefined, [])), (error) => error.code === "no_handle");
    } finally {
      delete sdk.native.ish_test_open;
    }
    assert.equal(sdk.host.sessions.size, before);
  }
});

test("typed error details follow the catalogue", async () => {
  const { openEnvelope } = await import("../dist/runtime.js");
  const { BudgetExceededError } = await import("../dist/error-core.js");
  for (const [details, present] of [[{reason: "r", total_tokens: 7, total_cost_usd: 0.5, kind: 4}, true], [{kind: "x"}, false]]) {
    assert.throws(() => openEnvelope(JSON.stringify({ok: false, error: "x", code: "budget_exceeded", details})), (error) => {
      assert.ok(error instanceof BudgetExceededError);
      assert.deepEqual(error.details, present ? {reason: "r", total_tokens: 7, total_cost_usd: 0.5} : undefined);
      assert.deepEqual(error.rawDetails, details);
      return true;
    });
  }
});

test("a NUL in a native argument uses the catalogue error", async () => {
  const { loadNative } = await import("../dist/native.js");
  assert.throws(() => loadNative().ish_ffi_call("bad\0name", "{}"), (error) => error.code === "nul_byte" && error instanceof ish.errors.IshError);
});

test("a date is refused by the core", async () => {
  const { encode } = await import("../dist/runtime.js");
  assert.throws(() => encode(new Date(0)), (error) => error.code === "encode_failed");
});

test("an unencodable agent request never calls the model", () => {
  let calls = 0;
  const agent = new ish.Agent({ model_handler: () => { calls++; return { content: "unused" }; } });
  assert.throws(() => agent.run("hello", { model_config: new Date(0) }));
  assert.equal(calls, 0);
});

test("a graph's named node takes precedence over its fallback", { timeout: TEST_TIMEOUT_MS }, async () => {
  const graph = new ish.Graph({ entry: "a" });
  const calls = [];
  graph.addNode("a", () => { calls.push("named"); return { seen: true }; });
  graph.addEdge("a", "END");
  const workflow = new ish.Workflow("graph-dispatch");
  const options = { fallback: () => { calls.push("fallback"); return {}; } };
  workflow.runGraph(graph, {}, options);
  await new ish.Workflow("graph-dispatch-async").runGraphAsync(graph, {}, options);
  assert.deepEqual(calls, ["named", "named"]);
});

test("a typed error raised in a tool arrives with its code, message and details, and a record the caller made is its details", async () => {
  const { BudgetExceededError } = await import("../dist/error-core.js");
  const given = { kind: "x" }; // no required member
  const made = new BudgetExceededError("spent", given);
  assert.equal(made.details, given);
  given.reason = "changed after";
  assert.deepEqual(made.rawDetails, { kind: "x", reason: "changed after" });
  const boom = () => { throw new BudgetExceededError("spent", { kind: "x" }); };
  const model_handler = () => ({ tool_calls: [{ id: "c1", name: "echo", arguments: { text: "x" } }] });
  const agent = new ish.Agent({ model_handler, tools: [new ish.Tool("echo", "Echo", "text: string", boom)], tool_errors: "raise" });
  await assert.rejects(agent.runAsync("x"), (error) => {
    assert.deepEqual([error.constructor.name, error.code, error.message, error.rawDetails.kind, error.details], ["BudgetExceededError", "budget_exceeded", "spent", "x", undefined]);
    return true;
  });
});

test("only a class with documented members has details", async () => {
  const { IshError, RunnerClosedError, fromEnvelope } = await import("../dist/error-core.js");
  const sent = fromEnvelope({ error: "m", code: "runner_closed", details: { a: 1 } });
  for (const without of [new IshError("m", undefined, { a: 1 }), new RunnerClosedError("m"), sent]) {
    assert.ok(!("details" in without) && typeof without.rawDetails === "object");
  }
});
