// Runs never hold a libuv thread-pool thread (Rust runs them on its own threads), cancellation tokens are Rust's checked
// ids, errors keep their code across the host worker, and the host worker survives bundling and preload flags.
import assert from "node:assert/strict";
import test from "node:test";
import { spawn, spawnSync } from "node:child_process";
import { copyFileSync, mkdirSync, mkdtempSync, symlinkSync, writeFileSync } from "node:fs";
import { readFile } from "node:fs/promises";
import { lookup } from "node:dns/promises";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { Agent, IshClient, toolSchemaFromSignature } from "../dist/index.js";
import { hostModel } from "./fixtures/host-model.mjs";

const sharedClient = new IshClient();
// The agent with `options` over its own (Agent calls take no per-call options; the agent's options are its request).
function withAgentOptions(agent, options) {
  return new Agent(sharedClient, { ...agent.request, ...options });
}

const PACKAGE = join(dirname(fileURLToPath(import.meta.url)), "..");
const reply = (content, calls = []) => ({ content, tool_calls: calls, prompt_tokens: 1, completion_tokens: 1 });
const tool = (name, execute) => ({ name, description: name, parameters: { type: "object", properties: {} }, read_only: true, execute });
/** A model that calls `name` once, then answers with the tool's output. */
const callsOnce = (name) => ({
  generate: async (request) => {
    const result = request.messages.find((m) => m.role === "tool");
    return result ? reply(`done:${result.content}`) : reply("", [{ id: "1", name, arguments: {} }]);
  },
});
const slowModel = (ms) => ({ generate: async () => { await new Promise((r) => setTimeout(r, ms)); return reply("ok"); } });

/** An OpenAI-compatible streaming endpoint in a child process (a synchronous call blocks this thread). */
async function modelServer(t) {
  const server = spawn(process.execPath, ["-e", [
    "const http = require('node:http');",
    "const sse = (o) => 'data: ' + JSON.stringify(o) + '\\n\\n';",
    "http.createServer((req, res) => { req.resume(); req.on('end', () => { res.writeHead(200, { 'content-type': 'text/event-stream' });",
    "res.end(sse({ choices: [{ delta: { content: 'one' } }] }) + sse({ choices: [{ delta: {}, finish_reason: 'stop' }], usage: { prompt_tokens: 1, completion_tokens: 1 } }) + 'data: [DONE]\\n\\n'); }); })",
    ".listen(0, '127.0.0.1', function () { process.stdout.write(this.address().port + '\\n'); });",
  ].join(" ")], { stdio: ["ignore", "pipe", "inherit"] });
  t.after(() => server.kill());
  const port = await new Promise((resolve) => server.stdout.once("data", (chunk) => resolve(Number(String(chunk).trim()))));
  return { provider: "openai_chat", name: "m", api_key: "test", base_url: `http://127.0.0.1:${port}/v1`, retry_attempts: 0 };
}

test("32 concurrent runs with a 300 ms host model run in parallel, not four at a time", async () => {
  const agent = new Agent(sharedClient);
  await withAgentOptions(agent, { model_provider: hostModel(slowModel(1)) }).runAsync("warm");
  const started = Date.now();
  const results = await Promise.all(Array.from({ length: 32 }, () => withAgentOptions(agent, { model_provider: hostModel(slowModel(300)) }).runAsync("x")));
  const elapsed = Date.now() - started;
  assert.ok(results.every((r) => r.content === "ok"));
  assert.ok(elapsed < 900, `32 runs took ${elapsed} ms (a 4-thread pool takes ~2400 ms)`);
});

test("async tools using fs and dns complete while 8 runs are in flight", async () => {
  const agent = new Agent(sharedClient);
  const watchdog = setTimeout(() => assert.fail("thread-pool starvation: fs/dns tools never completed"), 20000);
  try {
    const fsRuns = Array.from({ length: 8 }, () => withAgentOptions(agent, {
      model_provider: hostModel(callsOnce("read")), tools: [tool("read", async () => String((await readFile(fileURLToPath(import.meta.url), "utf8")).length))],
    }).runAsync("x"));
    const dnsRuns = Array.from({ length: 8 }, () => withAgentOptions(agent, {
      model_provider: hostModel(callsOnce("resolve")), tools: [tool("resolve", async () => (await lookup("localhost")).address)],
    }).runAsync("x"));
    const results = await Promise.all([...fsRuns, ...dnsRuns]);
    assert.ok(results.every((r) => r.content.startsWith("done:")), JSON.stringify(results.map((r) => r.content)));
  } finally {
    clearTimeout(watchdog);
  }
});

test("a nested Agent.run inside a tool completes with 8 concurrent outer runs", async () => {
  const agent = new Agent(sharedClient);
  const inner = tool("inner", async () => (await withAgentOptions(agent, { model_provider: hostModel(slowModel(20)) }).runAsync("in")).content);
  const watchdog = setTimeout(() => assert.fail("nested runs deadlocked"), 20000);
  try {
    const results = await Promise.all(Array.from({ length: 8 }, () => withAgentOptions(agent, { model_provider: hostModel(callsOnce("inner")), tools: [inner] }).runAsync("x")));
    assert.deepEqual(results.map((r) => r.content), Array(8).fill("done:ok"));
  } finally {
    clearTimeout(watchdog);
  }
});

test("a synchronous stream completes while 8 async runs are in flight", async (t) => {
  const model = await modelServer(t);
  const agent = new Agent(sharedClient);
  const runs = Array.from({ length: 8 }, () => withAgentOptions(agent, { model_provider: hostModel(slowModel(200)) }).runAsync("x"));
  await new Promise((r) => setTimeout(r, 20));
  const events = [];
  const result = new IshClient().streamTo({ prompt: "hi", model }, (event) => events.push(event.event_type));
  assert.equal(result.content, "one");
  assert.ok(events.length > 0);
  assert.ok((await Promise.all(runs)).every((r) => r.content === "ok"));
});

test("cancellation-token misuse throws instead of reaching native code", () => {
  const ish = new IshClient();
  assert.throws(() => ish.cancelCancellationToken(123456789n), /^Error: Unknown or released cancellation token$/);
  assert.throws(() => ish.cancelCancellationToken(0n), /^Error: Invalid cancellation token$/);
  assert.throws(() => ish.cancelCancellationToken(5), /Unknown or released cancellation token/);
  const token = ish.createCancellationToken();
  assert.equal(typeof token, "bigint");
  ish.cancelCancellationToken(token);
  ish.freeCancellationToken(token);
  assert.throws(() => ish.cancelCancellationToken(token), /Unknown or released cancellation token/);
  assert.throws(() => ish.freeCancellationToken(token), /Unknown or already released cancellation token/);
  assert.throws(() => ish.streamTo({ prompt: "x" }, () => {}, token), /Unknown or released cancellation token/);
});

test("errors from the host worker keep their code and details", async (t) => {
  const model = await modelServer(t);
  const ish = new IshClient();
  const token = ish.createCancellationToken();
  ish.cancelCancellationToken(token);
  try {
    assert.throws(() => ish.streamTo({ prompt: "hi", model }, () => {}, token), (error) => error.code === "stream_cancelled");
  } finally {
    ish.freeCancellationToken(token);
  }
  assert.throws(() => ish.streamTo({ prompt: "hi", model: { ...model, base_url: "http://127.0.0.1:1/v1" } }, () => {}),
    (error) => typeof error.code === "string" && error.details !== undefined);
});

test("a failing lifecycle hook fails the run with the hook's message and a code", async () => {
  const model = callsOnce("echo");
  await assert.rejects(
    new Agent(sharedClient, { model_provider: hostModel(model), tools: [tool("echo", () => "e")], lifecycle: (request) => { if (request.event === "before_tool") throw new Error("life no"); } }).runAsync("x"),
    (error) => error.message === "life no" && error.code === "lifecycle_hook_failed" && error.details?.message === "life no",
  );
});

test("toolSchemaFromSignature derives the schema in Rust and explicit values win", () => {
  const ish = new IshClient();
  const fn = { name: "get_weather", doc: "Get weather for a city.", parameters: [
    { name: "city", kind: "POSITIONAL_OR_KEYWORD", annotation: { type: "str" }, has_default: false },
    { name: "days", kind: "POSITIONAL_OR_KEYWORD", annotation: { type: "int" }, has_default: true, default: 3 },
  ] };
  assert.deepEqual(toolSchemaFromSignature({ function: fn }), {
    name: "get_weather", description: "Get weather for a city.",
    parameters_schema: { type: "object", properties: { city: { type: "string" }, days: { type: "integer", default: 3 } }, required: ["city"] },
  });
  const explicit = { name: "w", description: "d", parameters_schema: { type: "object", properties: {} } };
  assert.deepEqual(toolSchemaFromSignature({ function: fn, ...explicit }), { name: "w", description: "d", parameters_schema: { type: "object", properties: {} } });
  assert.deepEqual(toolSchemaFromSignature({ name: "x" }), { name: "x", description: null, parameters_schema: null });
});

/** Run `script` (ESM) in a child with `args` before it; returns its stdout or fails with its output. */
function child(dir, script, args = []) {
  writeFileSync(join(dir, "main.mjs"), script);
  const out = spawnSync(process.execPath, [...args, join(dir, "main.mjs")], { cwd: dir, encoding: "utf8", timeout: 60000 });
  assert.equal(out.status, 0, `${out.stdout}\n${out.stderr}`);
  return out.stdout;
}
const SYNC_CALL = (from) => `import { kernel } from ${JSON.stringify(from)};
try { console.log(kernel().callWithStorage("model.cacheable_text", '{"content":"hi"}', "none", () => "{}")); }
catch (error) { console.log("ERROR " + error.message); }
process.exit(0);
`;

test("synchronous APIs work from a bundle: they run on a Rust thread, not a worker that loads the SDK's files", () => {
  const dir = mkdtempSync(join(tmpdir(), "ish-bundle-"));
  mkdirSync(join(dir, "node_modules"));
  mkdirSync(join(dir, "generated"));
  symlinkSync(join(PACKAGE, "node_modules", "koffi"), join(dir, "node_modules", "koffi"), "junction");
  copyFileSync(join(PACKAGE, "dist", "kernel.js"), join(dir, "bundle.mjs")); // the kernel inside an application bundle
  copyFileSync(join(PACKAGE, "dist", "generated", "library.js"), join(dir, "generated", "library.js"));
  copyFileSync(join(PACKAGE, "dist", "generated", "ffi.js"), join(dir, "generated", "ffi.js"));
  assert.match(child(dir, SYNC_CALL("./bundle.mjs")), /"text":"hi"/);
});

test("a preload flag that blocks worker threads does not block synchronous APIs", () => {
  const dir = mkdtempSync(join(tmpdir(), "ish-preload-"));
  writeFileSync(join(dir, "block.cjs"),
    "if (!require('node:worker_threads').isMainThread) Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0);\n");
  const kernelUrl = new URL("../dist/kernel.js", import.meta.url).href;
  assert.match(child(dir, SYNC_CALL(kernelUrl), ["--require", join(dir, "block.cjs")]), /"text":"hi"/);
});
