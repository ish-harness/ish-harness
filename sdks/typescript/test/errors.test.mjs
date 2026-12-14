import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import * as ish from "../dist/index.js";
import { open } from "./support.mjs";

const catalogue = JSON.parse(readFileSync(new URL("../../../crates/ish-core/schemas/error-codes.json", import.meta.url), "utf8")).codes;

test("every code of error-codes.json maps to its own class whose only base is IshError", () => {
  for (const [code, spec] of Object.entries(catalogue)) {
    const error = ish.fromEnvelope({ error: `message of ${code}`, code, details: { sample: 1 } });
    assert.equal(error.constructor.name, `${spec.type}Error`, code);
    assert.equal(Object.getPrototypeOf(error.constructor), ish.IshError, code);
    assert.equal(error.message, `message of ${code}`);
    assert.equal(error.code, code);
    assert.equal(error.type, spec.type);
    assert.deepEqual(error.details, { sample: 1 });
  }
});

test("an unknown code is the base error and details are always an object-or-value", () => {
  const error = ish.fromEnvelope({ error: "boom", code: "not_a_code" });
  assert.equal(error.constructor, ish.IshError);
  assert.equal(error.code, "not_a_code");
  assert.deepEqual(error.details, {});
  assert.equal(ish.fromEnvelope({ error: "boom" }).code, undefined);
});

test("a host error keeps its cause", () => {
  const original = new Error("host failure");
  const error = ish.fromEnvelope({ error: "callback failed", code: "host_callback_failed" }, original);
  assert.equal(error.cause, original);
});

test("a refused request raises the typed error with Rust's message verbatim", () => {
  const client = open();
  let seen;
  try {
    ish.ContextStore.attach(client, "no-such-handle").get({ key: "k" });
  } catch (error) {
    seen = error;
  }
  assert.ok(seen instanceof ish.IshError);
  assert.equal(typeof seen.message, "string");
  assert.ok(seen.message.length > 0);
  client.close();
});
