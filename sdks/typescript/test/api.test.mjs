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
  const { decodeShape, encodeShape } = await import("../dist/runtime.js");
  const ref = ["s", "DataObjectGetResponse"];
  const response = decodeShape({ text: null, data: "YWJj" }, ref);
  assert.equal(response.text, undefined);
  assert.deepEqual(JSON.parse(JSON.stringify(encodeShape(response, ref))), { text: null, data: "YWJj" });
  const absent = decodeShape({ data: "YWJj" }, ref);
  assert.deepEqual(JSON.parse(JSON.stringify(encodeShape(absent, ref))), { data: "YWJj" });
  const set = decodeShape({ text: null, data: "YWJj" }, ref);
  set.text = "x";
  assert.equal(encodeShape(set, ref).text, "x");
});

test("an unknown code in a directly constructed error uses the base class", async () => {
  const { fromEnvelope } = await import("../dist/error-core.js");
  const unknown = fromEnvelope({ error: "x", code: "not_in_the_catalogue", details: {} });
  assert.equal(unknown.code, "not_in_the_catalogue");
  assert.equal(unknown.message, "x");
  assert.equal(unknown.type, "Ish");
  const known = fromEnvelope({ error: "x", code: "invalid_argument", details: {} });
  assert.equal(known.code, "invalid_argument");
  assert.equal(known.message, "x");
});

test("a member the SDK fills is kept off the decoded value and is written back", async () => {
  const { decodeShape, encodeShape, filled, hiddenOf } = await import("../dist/runtime.js");
  const ref = ["s", "A2aCreateResponse"];
  const decoded = decodeShape({ handle: "a2a_1", max_messages: 5 }, ref);
  assert.equal("handle" in decoded, false);
  assert.equal(JSON.stringify(decoded).includes("a2a_1"), false);
  assert.equal(filled(decoded, "handle"), "a2a_1");
  assert.equal(encodeShape(decoded, ref).handle, "a2a_1");
  assert.equal(Object.keys(hiddenOf({})).length, 0);
});

test("a keep type holds the members it does not know off its public members and writes them back; a send type declares extra", async () => {
  const { decodeShape, encodeShape } = await import("../dist/runtime.js");
  const keep = decodeShape({ future_member: 7 }, ["s", "ModelUsage"]);
  assert.equal("extra" in keep, false);
  assert.equal(JSON.stringify(keep).includes("future_member"), false);
  assert.deepEqual(encodeShape(keep, ["s", "ModelUsage"]), { future_member: 7 });
  const send = decodeShape({ name: "m", future_member: 7 }, ["s", "ModelConfig"]);
  assert.deepEqual(send.extra, { future_member: 7 });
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
  assert.deepEqual(sent[0].speculative_draft_model, { name: "draft", extra: { zz_future: 1 } });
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
