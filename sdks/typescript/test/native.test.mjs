import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { createServer } from "node:http";
import { test } from "node:test";
import * as ish from "../dist/index.js";

const library = process.env.ISH_NATIVE_LIBRARY;
const live = library !== undefined && existsSync(library);
// A hung native call fails its test with a message after this long instead of holding the job until it is cancelled.
const TEST_TIMEOUT_MS = 3 * 60 * 1000;

test("a plain operation and a bare result through the native library", { skip: !live, timeout: TEST_TIMEOUT_MS }, () => {
  const plan = new ish.Plan();
  assert.equal(plan.markdown().markdown, "");
  plan.close();
});

test("a Rust error surfaces as a typed IshError", { skip: !live, timeout: TEST_TIMEOUT_MS }, () => {
  assert.throws(() => ish.Trace.parse("bad"), (error) => error instanceof ish.errors.IshError && typeof error.code === "string");
});

test("an operation with host functions runs them and the async form resolves", { skip: !live, timeout: TEST_TIMEOUT_MS }, async () => {
  const echo = new ish.Tool("echo", "Echoes.", { type: "object" }, (args) => args);
  const server = new ish.McpServer({ server_name: "t" });
  const answer = server.handle('{"jsonrpc":"2.0","id":1,"method":"tools/list"}', [echo]);
  assert.ok(answer !== undefined);
  const again = await server.handleAsync('{"jsonrpc":"2.0","id":2,"method":"tools/list"}', [echo]);
  assert.ok(again !== undefined);
  server.close();
});

test("a Fleet with a synchronous function and a database path drains to completed and the process can exit", { skip: !live, timeout: TEST_TIMEOUT_MS }, async () => {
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
import { CELL, HANDLE, Session, callOp, core, releaseCancellation } from "../dist/runtime.js";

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

test("a stream of a dropped agent still runs with its context", { skip: !live, timeout: TEST_TIMEOUT_MS }, async () => {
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

test("an asynchronous call keeps the object it was made on reachable until it settles", { skip: !live, timeout: TEST_TIMEOUT_MS }, async () => {
  for (let run = 0; run < Number(process.env.ISH_LIFETIME_RUNS ?? 3); run++) {
    let id;
    const start = () => {
      const sandbox = new ish.Sandbox({ process_sandbox: false });
      id = sandbox[HANDLE]();
      return sandbox.executeAsync('node -e "setTimeout(function(){console.log(\'finished\')},300)"'); // the last use of the sandbox: only the pending call refers to it
    };
    const running = start();
    const ran = canary();
    await collectGarbage();
    assert.ok(await collected(ran), "the collector never ran: the test would prove nothing");
    assert.doesNotThrow(() => callOp("sandbox.ls", { handle: id }), `run ${run}: the handle was released while the call ran`);
    assert.match(String(await running), /finished/);
    // The call has settled: nothing holds the sandbox, so its handle is released once the collector has run its finalizer (V8 decides when).
    assert.ok(await eventually(() => released(() => callOp("sandbox.ls", { handle: id }), /Invalid sandbox handle/)), `run ${run}: the handle was never released`);
  }
});

/** A loopback model server that streams a `done` reply to every request (a session turn is served by Rust's own model). */
async function modelServer() {
  const server = createServer((request, response) => {
    request.resume();
    request.on("end", () => {
      const text = { choices: [{ index: 0, delta: { role: "assistant", content: "done" } }] };
      const end = { choices: [{ index: 0, delta: {}, finish_reason: "stop" }], usage: { prompt_tokens: 1, completion_tokens: 1, total_tokens: 2 } };
      response.writeHead(200, { "Content-Type": "text/event-stream", Connection: "close" });
      response.end(`data: ${JSON.stringify(text)}\n\ndata: ${JSON.stringify(end)}\n\ndata: [DONE]\n\n`);
    });
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const model_config = { provider: "openai_chat", name: "fixture", base_url: `http://127.0.0.1:${server.address().port}/v1`, api_key: "fixture", retry_attempts: 0 };
  return { model_config, close: () => new Promise((resolve) => server.close(resolve)) };
}

test("a session prompted after its agent and context are unreachable still works", { skip: !live, timeout: TEST_TIMEOUT_MS }, async () => {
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

async function promptStream(session) {
  const stream = session.prompt("x");
  await collectGarbage();
  return stream;
}

test("an eval run works after its persistence is unreachable", { skip: !live, timeout: TEST_TIMEOUT_MS }, async () => {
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

test("closing a context a session uses takes effect at once", { skip: !live, timeout: TEST_TIMEOUT_MS }, async () => {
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

// The request text is never scanned for handle ids: the agent's own members hold the objects. V8 also keeps the receiver of a suspended
// async method alive, so this test passes even without `keepAlive`; it guards the end result (a long and an empty string before a handle member).
test("an asynchronous agent run still has the handles of its agent whatever strings precede them", { skip: !live, timeout: TEST_TIMEOUT_MS }, async () => {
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

const isStreamClosed = (error) => error instanceof ish.errors.IshError && error.code === "stream_closed";

test("leaving a stream loop early closes the stream", { skip: !live, timeout: TEST_TIMEOUT_MS }, () => {
  const stream = new ish.Agent({ model_handler: model }).stream("x");
  for (const _event of stream) break;
  assert.throws(() => stream.next(), isStreamClosed);
});

test("leaving an async stream loop early closes the stream, its run ends and the event loop is let go", { skip: !live, timeout: TEST_TIMEOUT_MS }, async () => {
  const host = core().host;
  const stream = await new ish.Agent({ model_handler: model }).streamAsync("x");
  for await (const _event of stream) break;
  await assert.rejects(stream.nextAsync(), isStreamClosed);
  assert.ok(await eventually(() => host.waiting === 0 && host.sessions.size === 0), "the run never ended: the MessagePort keeps the process alive");
});

test("a stream read to its end is not closed by the loop", { skip: !live, timeout: TEST_TIMEOUT_MS }, async () => {
  const stream = await new ish.Agent({ model_handler: model }).streamAsync("x");
  for await (const _event of stream);
  assert.equal((await stream.resultAsync()).content, "done");
  stream.close();
});

test("an async stream whose run cannot be spawned fails at once", { skip: !live, timeout: TEST_TIMEOUT_MS }, async () => {
  const cancellation = new ish.Cancellation();
  releaseCancellation(cancellation); // Rust no longer knows its token: the spawn is refused
  const hung = new Promise((resolve) => setTimeout(() => resolve("hung"), 10_000).unref());
  const started = new ish.Agent({ model_handler: model }).streamAsync("x", { cancellation });
  const outcome = await Promise.race([started.then((stream) => stream.nextAsync()).then(() => "no failure", (error) => error), hung]);
  assert.ok(outcome instanceof ish.errors.IshError && outcome.code === "spawn_failed", String(outcome));
});

test("a blocking stream dropped without close releases its pump", { skip: !live, timeout: TEST_TIMEOUT_MS }, async () => {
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

test("the failures of host functions a stream served are forgotten when it ends", { skip: !live, timeout: TEST_TIMEOUT_MS }, async () => {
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

test("a null host member or option counts as not given", { skip: !live, timeout: TEST_TIMEOUT_MS }, async () => {
  const agent = new ish.Agent({ model_handler: model, tools: null, persistence: null, on_event: null });
  assert.equal(agent.run("x").content, "done");
  assert.equal(agent.run("x", { model_handler: null, tools: null }).content, "done");
  assert.equal((await agent.runAsync("x", { model_handler: null })).content, "done");
});

test("a session's prompt stream and event stream are read to the end after the session is unreachable", { skip: !live, timeout: TEST_TIMEOUT_MS }, async () => {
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

test("a notice from Rust returns before the user code it triggers runs (on-cancel callbacks, a closed hook)", { skip: !live, timeout: TEST_TIMEOUT_MS }, async () => {
  const host = core().host;
  const session = new Session(core(), new Map(), undefined, ["__ish_test_closed"]);
  host.sessions.set(session.id, session);
  const cancellation = new ish.Cancellation();
  session.pending.set("7", cancellation);
  const ran = [];
  cancellation.onCancel(() => ran.push("cancel"));
  session.onClosed = () => ran.push("closed");
  host.notify(0, "__ish_cancel", JSON.stringify({ id: 7 }), session.id);
  host.notify(0, "__ish_test_closed", "{}", session.id);
  assert.deepEqual(ran, [], "user code ran inside Rust's notify");
  await new Promise((resolve) => setImmediate(resolve));
  await new Promise((resolve) => setImmediate(resolve));
  assert.deepEqual(ran, ["cancel", "closed"]);
});

test("a chunk sent after the run ended raises chunk_refused", { skip: !live, timeout: TEST_TIMEOUT_MS }, () => {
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

// A JavaScript host answers a storage connector only on its one thread, so every blocking call on a
// handle made from the store has to serve it. In a child process: a call that waits for an answer the
// thread cannot give blocks it for good.
const ONE_THREAD_HOST = `
import * as ish from INDEX;
import { core } from RUNTIME;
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
const held = core().retained.size;
context.close();
run.close();
console.log(JSON.stringify({ finished: finished.finished, value, held, left: core().retained.size }));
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
    const source = script.replace("INDEX", module("../dist/index.js")).replace("RUNTIME", module("../dist/runtime.js"));
    const child = spawnSync(process.execPath, ["--input-type=module", "-e", source], { encoding: "utf8", timeout: 60_000 });
    assert.equal(child.signal, null, `the host hung: ${child.stderr}`);
    assert.equal(child.status, 0, child.stderr);
    return JSON.parse(child.stdout.trim().split("\n").at(-1));
  };
}

test("blocking calls on a run and a context of a host store answer on a one-thread host", { skip: !live, timeout: TEST_TIMEOUT_MS }, async () => {
  // The run and the context are forgotten once closed: only the store's own handle stays.
  assert.deepEqual(await oneThreadHost(ONE_THREAD_HOST)(), { finished: true, value: "v", held: 3, left: 1 });
});

test("blocking calls on a run and a context of an asynchronous host store refuse on a one-thread host and do not hang", { skip: !live, timeout: TEST_TIMEOUT_MS }, async () => {
  assert.deepEqual(await oneThreadHost(ONE_THREAD_ASYNC_HOST)(), { codes: ["async_handler_in_sync_call", "async_handler_in_sync_call"] });
});
