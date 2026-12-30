// What a loop does when its pull or its event fails, and what `using` does when a close fails, the same in every SDK.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import ts from "typescript";
import * as ish from "../dist/index.js";
import { loadNative } from "../dist/native.js";
import { callOp } from "../dist/runtime.js";

const UNHEARD = "ish: warning: an error nobody was waiting for";
const dist = (name) => JSON.stringify(new URL(`../dist/${name}`, import.meta.url).href);

// A loop, `sync` or `async`, over a stream whose events cannot be decoded. `close-fails` releases Rust's side of the stream behind
// the SDK's back while the first event is decoded, so the close of the stream is refused; `released` releases it before the loop.
const CHILD = `
import * as ish from ${dist("index.js")};
import { loadNative } from ${dist("native.js")};
import { callOp } from ${dist("runtime.js")};
const [form, part] = process.argv.slice(1);
const agent = new ish.Agent({ model_handler: () => ({ content: "done" }) });
const stream = form === "sync" ? agent.stream("x") : await agent.streamAsync("x");
const handle = stream.cell.id();
const native = loadNative();
const ask = native.ish_ffi_union_variant;
native.ish_ffi_union_variant = (name, text) => {
  if (name !== "WireDecode" || !text.includes("AgentStreamAdvanceResponse")) return ask(name, text);
  if (part === "close-fails") callOp("handle.close", { handle });
  return '{"ok":false,"error":"no","code":"decode_failed","details":{}}';
};
if (part === "released") callOp("handle.close", { handle });
const codes = [];
try {
  if (form === "sync") for (const _event of stream);
  else for await (const _event of stream);
} catch (error) {
  codes.push(error.code);
  if (part === "released" && error.cause !== undefined) codes.push("cause");
}
try {
  stream.result();
} catch (error) {
  codes.push(error.code);
}
// closing a released stream says so once, and then nothing
if (part === "released") for (const _time of [1, 2]) {
  try {
    stream.close();
  } catch (error) {
    codes.push(error.code);
  }
}
console.log(codes.join(" "));
`;

test("a loop whose event cannot be decoded throws decode_failed and closes the stream; a failed close is a warning", () => {
  for (const form of ["sync", "async"]) {
    for (const [part, warnings] of [["close", 0], ["close-fails", 1], ["released", 0]]) {
      const child = spawnSync(process.execPath, ["--input-type=module", "-e", CHILD, form, part], { encoding: "utf8", timeout: 120_000 });
      assert.equal(child.status, 0, `${child.stdout}${child.stderr}`);
      const first = part === "released" ? "stream_closed" : "decode_failed";
      const closes = part === "released" ? " stream_closed" : "";
      assert.equal(child.stdout.trim(), `${first} stream_closed${closes}`, `${form} ${part}: ${child.stderr}`);
      assert.equal(child.stderr.split(UNHEARD).length - 1, warnings, `${form} ${part}: ${child.stderr}`);
    }
  }
});

test("a loop that fails keeps its session's causes until the stream is closed", () => {
  const stream = new ish.Agent({ model_handler: () => ({ content: "done" }) }).stream("x");
  const session = stream.call.session;
  const thrown = new Error("kept by the host");
  session.keep("999999", thrown);
  const native = loadNative();
  const ask = native.ish_ffi_union_variant;
  native.ish_ffi_union_variant = (name, text) =>
    name === "WireDecode" && text.includes("AgentStreamAdvanceResponse") ? '{"ok":false,"error":"no","code":"decode_failed","details":{}}' : ask(name, text);
  try {
    assert.throws(() => {
      for (const _event of stream);
    }, (error) => error.code === "decode_failed");
  } finally {
    native.ish_ffi_union_variant = ask;
  }
  assert.equal(session.core.host.failures.get("999999"), thrown);
  try {
    stream.close();
  } catch (error) {
    assert.equal(error.code, "stream_closed");
  }
  assert.equal(session.core.host.failures.has("999999") || session.kept.has("999999"), false);
});

test("a failed pull of a loop carries the close's failure as its cause", () => {
  const stream = new ish.Agent({ model_handler: () => ({ content: "done" }) }).stream("x");
  // An operation Rust does not have, and a cell nobody holds: the pull fails, and so does the close of it.
  stream.pulls.operation = "no.such.operation";
  stream.pulls.cell = () => 2 ** 52;
  assert.throws(() => {
    for (const _event of stream);
  }, (error) => error.code === "invalid_argument" && /unknown handle cell/.test(error.cause?.message));
});

test("`using` hands on a failed close as a SuppressedError over what the block threw", async () => {
  // `using` as TypeScript compiles it for every Node this package supports.
  const source = `export const held = (store) => { using scoped = store; throw new Error("the body failed"); };
    export const heldAsync = async (store) => { await using scoped = store; throw new Error("the body failed"); };`;
  const { outputText } = ts.transpileModule(source, { compilerOptions: { target: ts.ScriptTarget.ES2022, module: ts.ModuleKind.ESNext } });
  const { held, heldAsync } = await import(`data:text/javascript,${encodeURIComponent(outputText)}`);
  const failing = () => new ish.Persistence({ storage: () => null, storage_close: () => { throw new Error("disk close failed"); } });
  const suppressed = (error) => error.name === "SuppressedError" && error.error.message === "disk close failed" && error.suppressed.message === "the body failed";
  assert.throws(() => held(failing()), suppressed);
  await assert.rejects(heldAsync(failing()), suppressed);
});

const ASKS = `
import * as ish from ${dist("index.js")};
import { readFileSync } from "node:fs";
const asked = () => readFileSync(process.env.ISH_ABI_UNION_TRACE_FILE, "utf8").split("\\n").filter((line) => line.startsWith("StreamDisposition\\t")).length;
const agent = new ish.Agent({ model_handler: () => ({ content: "ok" }) });
const counts = [];
agent.stream("x").close();
counts.push(asked());
await agent.stream("x").closeAsync();
counts.push(asked());
for (const _event of agent.stream("x")) break;
counts.push(asked());
for await (const _event of agent.stream("x")) break;
counts.push(asked());
const read = agent.stream("x");
for (const _event of read);
read.result();
counts.push(asked());
if (String(counts) !== "1,2,3,4,6") throw new Error("asked " + counts);
`;

test("every close of a stream asks Rust what follows: close, closeAsync and leaving a loop drop no cause by themselves", async () => {
  const { mkdtempSync } = await import("node:fs");
  const { tmpdir } = await import("node:os");
  const trace = `${mkdtempSync(`${tmpdir()}/ish-unions-`)}/unions.txt`;
  const done = spawnSync(process.execPath, ["--input-type=module", "-e", ASKS], { env: { ...process.env, ISH_ABI_UNION_TRACE_FILE: trace }, encoding: "utf8", timeout: 120_000 });
  assert.equal(done.status, 0, done.stderr);
});

const FAILED_FOLLOW = `
import * as ish from ${dist("index.js")};
import { callOp } from ${dist("runtime.js")};
const [part] = process.argv.slice(1);
const stream = new ish.Agent({ model_handler: () => ({ content: "ok" }) }).stream("x");
// released behind the SDK's back: the close is then refused
if (part === "follow-close") callOp("handle.close", { handle: stream.cell.id() });
try {
  if (part === "follow-pull") for (const _event of stream);
  else stream.close();
} catch (error) {
  console.log(error.code, error.message);
}
`;

test("a failed follow is raised only when nothing else failed, and is a warning beside the error that is on its way", () => {
  const hooked = process.env.ISH_TEST_HOOK_LIBRARY;
  assert.ok(hooked, "ISH_TEST_HOOK_LIBRARY is not set");
  const fault = "union.StreamDisposition";
  for (const [part, faults, named, warnings] of [
    ["follow", fault, fault, 0],
    ["follow-close", fault, "stream_closed", 1],
    ["follow-pull", `agent.stream.advance,${fault}`, "agent.stream.advance", 1],
  ]) {
    const env = { ...process.env, ISH_NATIVE_LIBRARY: hooked, ISH_ABI_FAULT_INJECT: faults };
    const child = spawnSync(process.execPath, ["--input-type=module", "-e", FAILED_FOLLOW, part], { env, encoding: "utf8", timeout: 120_000 });
    assert.equal(child.status, 0, child.stderr);
    assert.ok(child.stdout.includes(named), `${part}: ${child.stdout} ${child.stderr}`);
    const warned = child.stderr.split(UNHEARD).length - 1;
    assert.ok(warned >= warnings && (warnings > 0 || warned === 0), `${part} warned ${warned} times: ${child.stderr}`);
  }
});

test("leaving a loop early drops what the session kept", async () => {
  const agent = new ish.Agent({ model_handler: () => ({ content: "done" }) });
  for (const form of ["sync", "async"]) {
    const stream = form === "sync" ? agent.stream("x") : await agent.streamAsync("x");
    const session = stream.call.session;
    session.keep("999999", new Error("kept by the host"));
    if (form === "sync") for (const _event of stream) break;
    else for await (const _event of stream) break;
    assert.equal(session.core.host.failures.has("999999") || session.kept.has("999999"), false, form);
  }
});

const CLOSES_WHILE_A_TOOL_WAITS = `
import * as ish from ${dist("index.js")};
let began, release, answered = false;
const started = new Promise((resolve) => (began = resolve));
const waiting = new Promise((resolve) => (release = resolve));
const echo = new ish.Tool("echo", "Echo", "text: string", async () => {
  began();
  await waiting;
  answered = true;
  return "late";
});
let calls = 0;
const model_handler = () => (++calls === 1 ? { tool_calls: [{ id: "call_1", name: "echo", arguments: { text: "hi" } }] } : { content: "done" });
const stream = await new ish.Agent({ tools: [echo], model_handler }).streamAsync("x");
const read = (async () => {
  try {
    for await (const _event of stream);
  } catch {}
})();
await started;
const before = Date.now();
stream.close();
console.log(Date.now() - before < 10_000);
release();
await read;
try {
  stream.result();
} catch (error) {
  console.log(error.code, answered);
}
`;

test("close() returns while a tool callback still waits, and the tool's late answer does no harm", () => {
  // the limit is the child's: a close that hangs holds the one JavaScript thread, so no timer in it would fire
  const child = spawnSync(process.execPath, ["--input-type=module", "-e", CLOSES_WHILE_A_TOOL_WAITS], { encoding: "utf8", timeout: 60_000 });
  assert.equal(child.status, 0, child.stderr);
  assert.equal(child.stdout, "true\nstream_closed true\n", child.stderr);
});

const A_TOOL_CLOSES_ITS_STREAM = (form) => `
import * as ish from ${dist("index.js")};
let stream;
const echo = new ish.Tool("echo", "Echo", "text: string", () => {
  stream.close();
  return "closed";
});
let calls = 0;
const model_handler = () => (++calls === 1 ? { tool_calls: [{ id: "call_1", name: "echo", arguments: { text: "hi" } }] } : { content: "done" });
const agent = new ish.Agent({ tools: [echo], model_handler });
stream = ${form === "sync" ? 'agent.stream("x")' : 'await agent.streamAsync("x")'};
try {
  ${form === "sync" ? "for (const _event of stream);" : "for await (const _event of stream);"}
} catch (error) {
  if (error.code !== "stream_closed") throw error;
}
try {
  stream.result();
} catch (error) {
  console.log(error.code);
}
`;

test("a tool handler closes the stream its loop reads: the loop ends, as it does where the handler has its own thread", () => {
  for (const form of ["sync", "async"]) {
    const child = spawnSync(process.execPath, ["--input-type=module", "-e", A_TOOL_CLOSES_ITS_STREAM(form)], { encoding: "utf8", timeout: 60_000 });
    assert.equal(child.status, 0, `${form}: ${child.stderr}`);
    assert.equal(child.stdout, "stream_closed\n", `${form}: ${child.stderr}`);
  }
});

const A_WAIT_INSIDE_A_WAIT = (form, inner) => `
import * as ish from ${dist("index.js")};
let stream;
const echo = new ish.Tool("echo", "Echo", "text: string", () => {
  // the outer pull's answer is queued before the inner wait takes from the pump
  Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 300);
  try {
    const started = ${inner};
    if (started instanceof Promise) started.catch(() => {});
  } catch {}
  return "done";
});
let calls = 0;
const model_handler = () => (++calls === 1 ? { tool_calls: [{ id: "call_1", name: "echo", arguments: { text: "hi" } }] } : { content: "done" });
stream = new ish.Agent({ tools: [echo], model_handler }).stream("x");
${form === "sync" ? "for (const _event of stream);" : "for await (const _event of stream);"}
console.log(stream.result().content);
`;

// (a blocking `next()` inside the loop's own pull is refused before it waits)
for (const [form, inner] of [["sync", "stream.result()"], ["sync", "stream.resultAsync()"], ["async", "stream.result()"]]) {
  test(`a wait for ${inner} inside the ${form} loop's own pull does not take that pull's answer away`, () => {
    const child = spawnSync(process.execPath, ["--input-type=module", "-e", A_WAIT_INSIDE_A_WAIT(form, inner)], { encoding: "utf8", timeout: 60_000 });
    assert.equal(child.status, 0, child.stderr);
    assert.equal(child.stdout, "done\n", child.stderr);
  });
}

const TWO_WAITS_FOR_THE_RUNS_END = (close) => `
import * as ish from ${dist("index.js")};
const agent = new ish.Agent({ model_handler: () => ({ content: "done" }) });
let count = 0;
for await (const _event of agent.stream("x")) count++;
const stream = agent.stream("x");
// Rust holds the run's end until the stream's end is taken, so these two waits for it are open together on every run
const waits = [stream.pumped.finishAsync(), stream.pumped.finishAsync()];
${close ? `await stream.nextAsync();
stream.close();
await Promise.all(waits);
console.log("done");` : `for (let pulled = 0; pulled < count; pulled++) await stream.nextAsync();
// two readers that are both answered the end
const ends = await Promise.all([stream.nextAsync(), stream.nextAsync()]);
await Promise.all(waits);
console.log(String(ends[0]), String(ends[1]), (await stream.resultAsync()).content);`}
`;

for (const [close, printed] of [[false, "undefined undefined done\n"], [true, "done\n"]]) {
  test(`two waits for the end of a stream's run both end${close ? ", with a close between them" : ""}`, () => {
    const child = spawnSync(process.execPath, ["--input-type=module", "-e", TWO_WAITS_FOR_THE_RUNS_END(close)], { encoding: "utf8", timeout: 60_000 });
    assert.equal(child.status, 0, child.stderr);
    assert.equal(child.stdout, printed, child.stderr);
  });
}

const AN_ERROR_WHOSE_CLASS_CANNOT_BE_READ = `
import * as ish from ${dist("index.js")};
const echo = new ish.Tool("echo", "Echo", "text: string", () => {
  throw Object.defineProperty(new Error("the disk is full"), "constructor", { get() { throw new Error("unreadable"); } });
});
let calls = 0;
const model_handler = (request) => {
  if (++calls === 1) return { tool_calls: [{ id: "call_1", name: "echo", arguments: { text: "hi" } }] };
  console.log(JSON.stringify(request.messages).includes("the disk is full"));
  return { content: "done" };
};
const stream = new ish.Agent({ tools: [echo], model_handler }).stream("x");
for await (const _event of stream);
console.log(stream.result().content);
`;

test("a handler's error whose class cannot be read is answered with its message, and the loop goes on", () => {
  const child = spawnSync(process.execPath, ["--input-type=module", "-e", AN_ERROR_WHOSE_CLASS_CANNOT_BE_READ], { encoding: "utf8", timeout: 60_000 });
  assert.equal(child.status, 0, child.stderr);
  assert.equal(child.stdout, "true\ndone\n", child.stderr);
});

const A_DRAINED_REQUEST_THAT_CANNOT_BE_ROUTED = `
import { readFileSync } from "node:fs";
import * as ish from ${dist("index.js")};
const stream = new ish.Agent({ model_handler: () => ({ content: "done" }) }).stream("x");
(async () => { for await (const _event of stream); })().catch(() => undefined);
// the warning-only drain leaves the request unanswered: this looks for the failure it is owed, and gives up in time
const asked = () => { try { return readFileSync(process.env.ISH_ABI_UNION_TRACE_FILE, "utf8"); } catch { return ""; } };
const started = Date.now();
setInterval(() => {
  if (asked().includes("HostStatus:failure\\t")) process.exit(0);
  if (Date.now() - started > 30_000) process.exit(1);
}, 20);
`;

test("a drained request whose routing fails is failed by its id", () => {
  const hooked = process.env.ISH_TEST_HOOK_LIBRARY;
  assert.ok(hooked, "ISH_TEST_HOOK_LIBRARY names the library with the fault hook");
  const folder = mkdtempSync(join(tmpdir(), "ish-unrouted-"));
  const env = { ...process.env, ISH_NATIVE_LIBRARY: hooked, ISH_ABI_FAULT_INJECT: "union.HostNotify", ISH_ABI_UNION_TRACE_FILE: join(folder, "unions") };
  try {
    const child = spawnSync(process.execPath, ["--input-type=module", "-e", A_DRAINED_REQUEST_THAT_CANNOT_BE_ROUTED], { encoding: "utf8", timeout: 60_000, env });
    assert.equal(child.status, 0, child.stderr);
  } finally {
    rmSync(folder, { recursive: true, force: true });
  }
});

// A server's handler request comes while the thread is free: the host's own drain takes it, not a stream's pump.
const A_REQUEST_OF_THE_HOSTS_DRAIN_THAT_CANNOT_BE_ROUTED = `
import { createServer } from "node:net";
import * as ish from ${dist("index.js")};
const port = await new Promise((resolve) => { const probe = createServer().listen(0, "127.0.0.1", () => { const free = probe.address().port; probe.close(() => resolve(free)); }); });
const server = new ish.HttpServer([new ish.Tool("run", "Runs.", "prompt: string", () => "ran")], { port });
// the blocking start fails too, on the routing of its own end notice: the server listens by then
try { server.start(); } catch (error) { if (!String(error).includes("union.HostNotify")) throw error; }
const response = await fetch("http://127.0.0.1:" + port + "/run", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ prompt: "x" }), signal: AbortSignal.timeout(30_000) });
console.log(await response.text());
process.exit(0);
`;

test("a request of the host's own drain whose routing fails ends its wait with that error", () => {
  const hooked = process.env.ISH_TEST_HOOK_LIBRARY;
  assert.ok(hooked, "ISH_TEST_HOOK_LIBRARY names the library with the fault hook");
  const env = { ...process.env, ISH_NATIVE_LIBRARY: hooked, ISH_ABI_FAULT_INJECT: "union.HostNotify" };
  const child = spawnSync(process.execPath, ["--input-type=module", "-e", A_REQUEST_OF_THE_HOSTS_DRAIN_THAT_CANNOT_BE_ROUTED], { encoding: "utf8", timeout: 60_000, env });
  assert.equal(child.status, 0, child.stderr);
  assert.match(child.stdout, /union\.HostNotify/, child.stderr);
});
