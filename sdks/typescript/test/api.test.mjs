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

test("a code outside the catalogue is the catalogues malformed envelope", async () => {
  const { fromEnvelope } = await import("../dist/error-core.js");
  const unknown = fromEnvelope({ error: "x", code: "not_in_the_catalogue", details: {} });
  assert.equal(unknown.code, "envelope_malformed");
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
  assert.deepEqual(hiddenOf({}), {});
});
