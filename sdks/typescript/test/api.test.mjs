import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import * as ish from "../dist/index.js";

const description = JSON.parse(readFileSync(new URL("../../generator/describe/api.json", import.meta.url), "utf8"));

test("the package exports every top-level class and the two namespaces", () => {
  const expected = Object.entries(description.classes).filter(([, c]) => c.top_level && !c.internal).map(([name]) => name);
  for (const name of expected) {
    if (description.classes[name].kind === "stream") continue;
    assert.equal(typeof ish[name], "function", `missing export ${name}`);
  }
  assert.equal(typeof ish.types, "object");
  assert.equal(typeof ish.errors, "object");
  assert.equal(ish.IshClient, undefined);
});

test("objects are values: construction never fails and touches no library", () => {
  const tool = new ish.Tool("echo", "Echoes.", { type: "object" }, (args) => args);
  assert.equal(tool.name, "echo");
  assert.equal(tool.is_async, false);
  const asyncTool = new ish.AsyncTool("echo", "Echoes.", { type: "object" }, async (args) => args);
  assert.equal(asyncTool.is_async, true);
  assert.ok(asyncTool instanceof ish.Tool);
  const subagent = new ish.Subagent("helper", "Helps.", (args) => args);
  assert.equal(subagent.is_async, false);
  assert.ok(new ish.Agent({ name: "a" }) instanceof ish.Agent);
});

test("errors are one hierarchy with typed details", () => {
  assert.ok(ish.errors.IshError.prototype instanceof Error);
  assert.equal(typeof ish.errors.fromEnvelope, "undefined");
});

test("a member rust sent as null is written back as null and an absent one stays absent", async () => {
  const { decodeShape, encode } = await import("../dist/runtime.js");
  const ref = ["s", "DataObjectGetResponse"];
  const response = decodeShape({ text: null, data: "YWJj" }, ref);
  assert.equal(response.text, undefined);
  assert.deepEqual(JSON.parse(encode(response)), { text: null, data: "YWJj" });
  const absent = decodeShape({ data: "YWJj" }, ref);
  assert.deepEqual(JSON.parse(encode(absent)), { data: "YWJj" });
  const set = decodeShape({ text: null, data: "YWJj" }, ref);
  set.text = "x";
  assert.equal(JSON.parse(encode(set)).text, "x");
});

test("an unknown native error code is unclassified", async () => {
  const { openEnvelope } = await import("../dist/runtime.js");
  assert.throws(() => openEnvelope('{"ok":false,"error":"x","code":"not_in_the_catalogue"}'),
    (error) => error.code === "unclassified_error" && error.message === "x");
});

test("a member the SDK fills is kept off the decoded value and is written back", async () => {
  const { decodeShape, encode, filled, hiddenOf } = await import("../dist/runtime.js");
  const ref = ["s", "A2aCreateResponse"];
  const decoded = decodeShape({ handle: "a2a_1", max_messages: 5 }, ref);
  assert.equal("handle" in decoded, false);
  assert.equal(JSON.stringify(decoded).includes("a2a_1"), false);
  assert.equal(filled(decoded, "handle"), "a2a_1");
  assert.equal(JSON.parse(encode(decoded)).handle, "a2a_1");
  assert.equal(Object.keys(hiddenOf({})).length, 0);
});

test("a keep type holds the members it does not know off its public members and writes them back; so does a send type, whose extra is its member alone", async () => {
  const { decodeShape, encode } = await import("../dist/runtime.js");
  const keep = decodeShape({ future_member: 7 }, ["s", "ModelUsage"]);
  assert.equal("extra" in keep, false);
  assert.equal(JSON.stringify(keep).includes("future_member"), false);
  assert.deepEqual(JSON.parse(encode(keep)), { future_member: 7 });
  const send = decodeShape({ name: "m", future_member: 7, extra: { vendor: 1 } }, ["s", "ModelConfig"]);
  assert.deepEqual(send.extra, { vendor: 1 });
  assert.deepEqual(JSON.parse(encode(send)), { name: "m", future_member: 7, extra: { vendor: 1 } });
});

test("the extra of a send type goes to Rust as given, in the request, for Rust to write beside the known members", async () => {
  const { spawnSync } = await import("node:child_process");
  const { mkdtempSync, readFileSync } = await import("node:fs");
  const { tmpdir } = await import("node:os");
  const { join } = await import("node:path");
  const trace = join(mkdtempSync(join(tmpdir(), "ish-extra-")), "abi.txt");
  const program = `import { Agent } from ${JSON.stringify(new URL("../dist/index.js", import.meta.url).href)};
    new Agent({ model: "openai:gpt-4o", speculative_draft_model: { name: "draft", extra: { zz_future: 1 } }, model_handler: () => ({ content: "ok" }) }).run("hi");`;
  const done = spawnSync(process.execPath, ["--input-type=module", "-e", program], { env: { ...process.env, ISH_ABI_TRACE_FILE: trace }, encoding: "utf8" });
  assert.equal(done.status, 0, done.stderr);
  const sent = readFileSync(trace, "utf8").split("\n").filter((line) => line.startsWith("agent.run\t")).map((line) => JSON.parse(line.slice("agent.run\t".length)));
  // the trace keeps the names under `extra` and none of the values
  assert.deepEqual(sent[0].speculative_draft_model, { name: "draft", extra: { zz_future: "<redacted>" } });
});

test("a text is sent as it is, whatever it looks like", () => {
  const context = new ish.Context();
  for (const text of ["\0ish:NaN\0", "\0ish:+Inf\0", "\0ish:-Inf\0", "\0ish:invalid\0", "1e+9001", '"1e+9002" \\ 1e+9003']) {
    context.set(text, { [text]: [text] });
    assert.deepEqual(context.get(text).value, { [text]: [text] });
    for (const number of [NaN, Infinity, -Infinity]) {
      assert.throws(() => context.set(text, { [text]: [text, number] }), (error) => error.code === "invalid_argument");
    }
  }
  context.close();
});

test("an integer above 2^53 among shown pairs is shown exactly", async () => {
  const { shown } = await import("../dist/runtime.js");
  const { inspect } = await import("node:util");
  assert.match(inspect(shown({ headers: [["limit", 9007199254740993n]] }, [], [], ["headers"])), /9007199254740993n/);
});

const done = () => ({ content: "done" });
const refusal = (name) => ({ code: "invalid_argument", message: `unknown option '${name}'` });

test("Rust refuses what a class or a call does not declare", async () => {
  const tool = new ish.Tool("a", "A", "x: string", () => 1, { modle: 1 });
  const calls = [
    ["max_mesages", () => new ish.A2aRouter({ max_mesages: 5 })],
    ["namespac", () => new ish.Context({ namespac: "x" })],
    ["modle", () => new ish.Agent({ modle: "x", model_handler: done }).run("p")],
    ["bogus", () => new ish.Agent({ model_handler: done }).run("p", { bogus: 1 })],
    ["porrt", () => new ish.HttpServer([], { porrt: 1 })],
    ["temprature", () => new ish.Model("m", { temprature: 1 }).generate("x")],
    ["limt", () => new ish.A2aRouter().history({ limt: 1 })],
    ["modle", () => new ish.Agent({ model_handler: done, tools: [tool] }).run("p")],
  ];
  for (const [name, call] of calls) {
    assert.throws(call, (error) => {
      assert.deepEqual({ code: error.code, message: error.message }, refusal(name));
      return true;
    }, name);
  }
});

test("the refusal of an unknown option comes before the refusal of the agent", () => {
  const twice = [0, 1].map(() => new ish.Tool("a", "A", "x: string", () => 1));
  const agent = new ish.Agent({ model_handler: done, tools: twice });
  assert.throws(() => agent.startSession({ bogus: 1 }), refusal("bogus"));
});
