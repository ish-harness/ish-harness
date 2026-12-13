import assert from "node:assert/strict";
import test from "node:test";
import { spawn } from "node:child_process";
import { Agent, IshClient } from "../dist/index.js";
import { LIBRARY_ENV, locateLibrary } from "../dist/generated/library.js";
import { hostModel } from "./fixtures/host-model.mjs";

const reply = (content, calls = []) => ({ content, tool_calls: calls, prompt_tokens: 1, completion_tokens: 1 });
const tool = (name, execute) => ({ name, description: name, parameters: { type: "object", properties: {} }, read_only: true, execute });

test("two async handlers of one run that await each other complete without deadlock", async () => {
  let release;
  const gate = new Promise((resolve) => { release = resolve; });
  const order = [];
  const tools = [
    tool("waits", async () => { order.push("waits:start"); await gate; order.push("waits:done"); return "A"; }),
    tool("releases", async () => { order.push("releases"); await new Promise((r) => setTimeout(r, 25)); release(); return "B"; }),
  ];
  let turn = 0;
  const model = {
    generate: async () => (turn++ === 0
      ? reply("", [{ id: "1", name: "waits", arguments: {} }, { id: "2", name: "releases", arguments: {} }])
      : reply("both finished")),
  };
  const watchdog = setTimeout(() => { throw new Error("deadlock: handlers did not run concurrently"); }, 20000);
  const result = await new Agent(new IshClient(), { model_provider: hostModel(model), tools }).runAsync("go");
  clearTimeout(watchdog);
  assert.equal(result.content, "both finished");
  assert.deepEqual(order.slice(0, 2).sort(), ["releases", "waits:start"]);
  assert.equal(order.at(-1), "waits:done");
});

test("event loop stays free while an async handler is pending", async () => {
  let ticks = 0;
  const timer = setInterval(() => { ticks += 1; }, 2);
  let turn = 0;
  const model = { generate: async () => (turn++ === 0 ? reply("", [{ id: "1", name: "slow", arguments: {} }]) : reply("ok")) };
  const result = await new Agent(new IshClient(), { model_provider: hostModel(model), tools: [tool("slow", () => new Promise((r) => setTimeout(() => r("done"), 60)))] }).runAsync("go");
  clearInterval(timer);
  assert.equal(result.content, "ok");
  assert.ok(ticks >= 3, `event loop ran ${ticks} ticks`);
});

test("a throwing async handler becomes the tool error, not a crash", async () => {
  let turn = 0;
  const model = { generate: async () => (turn++ === 0 ? reply("", [{ id: "1", name: "boom", arguments: {} }]) : reply("recovered")) };
  const result = await new Agent(new IshClient(), { model_provider: hostModel(model), tools: [tool("boom", async () => { throw new Error("kaboom"); })] }).runAsync("go");
  assert.equal(result.content, "recovered");
});

test("library lookup: explicit path, then an existing ISH_NATIVE_LIBRARY file, then the bundled or bare file name", () => {
  assert.equal(LIBRARY_ENV, "ISH_NATIVE_LIBRARY");
  assert.equal(locateLibrary("/explicit/libish_core.so"), "/explicit/libish_core.so");
  assert.equal(locateLibrary(), process.env.ISH_NATIVE_LIBRARY);
  const saved = process.env.ISH_NATIVE_LIBRARY;
  try {
    process.env.ISH_NATIVE_LIBRARY = "/no/such/libish_core.so";
    assert.throws(() => locateLibrary(), /ISH_NATIVE_LIBRARY=\/no\/such\/libish_core.so is not a file/);
    delete process.env.ISH_NATIVE_LIBRARY;
    assert.match(locateLibrary(), /ish_core\.(dylib|so|dll)$/);
  } finally {
    process.env.ISH_NATIVE_LIBRARY = saved;
  }
});

test("a throwing synchronous stream handler ends the run with stream_handler_failed, its error as the cause", async () => {
  // The synchronous call blocks this thread, so the model endpoint runs in a child process.
  const server = spawn(process.execPath, ["-e", [
    "const http = require('node:http');",
    "const sse = (o) => 'data: ' + JSON.stringify(o) + '\\n\\n';",
    "http.createServer((req, res) => { req.resume(); req.on('end', () => { res.writeHead(200, { 'content-type': 'text/event-stream' });",
    "res.end(sse({ choices: [{ delta: { content: 'one' } }] }) + sse({ choices: [{ delta: {}, finish_reason: 'stop' }], usage: { prompt_tokens: 1, completion_tokens: 1 } }) + 'data: [DONE]\\n\\n'); }); })",
    ".listen(0, '127.0.0.1', function () { process.stdout.write(this.address().port + '\\n'); });",
  ].join(" ")], { stdio: ["ignore", "pipe", "inherit"] });
  const port = await new Promise((resolve) => server.stdout.once("data", (chunk) => resolve(Number(String(chunk).trim()))));
  const ish = new IshClient();
  try {
    const request = { model: { provider: "openai_chat", name: "m", api_key: "test", base_url: `http://127.0.0.1:${port}/v1`, retry_attempts: 0 }, user_prompt: "go" };
    let calls = 0;
    const exploded = new Error("handler exploded");
    // Rust waits for each event's handler before the run goes on or settles, so even on this short run the failure
    // always wins: Rust's stream_handler_failed, the handler error as its cause.
    assert.throws(() => ish.streamTo(request, () => { calls += 1; throw exploded; }),
      (error) => error.code === "stream_handler_failed" && error.cause === exploded);
    assert.equal(calls, 1);
    const events = [];
    assert.equal(ish.streamTo(request, (event) => events.push(event)).content, "one");
    assert.ok(events.length > 0);
  } finally {
    ish.close();
    server.kill();
  }
});
