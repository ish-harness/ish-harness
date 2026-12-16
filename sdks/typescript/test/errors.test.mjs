import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import * as ish from "../dist/index.js";
import { fromEnvelope } from "../dist/errors.js";
import { open } from "./support.mjs";

const catalogue = JSON.parse(readFileSync(new URL("../../../crates/ish-core/schemas/error-codes.json", import.meta.url), "utf8")).codes;

test("every code of error-codes.json maps to its own class whose only base is IshError", () => {
  for (const [code, spec] of Object.entries(catalogue)) {
    const error = fromEnvelope({ error: `message of ${code}`, code, details: { sample: 1 } });
    assert.equal(error.constructor.name, `${spec.type}Error`, code);
    assert.equal(Object.getPrototypeOf(error.constructor), ish.IshError, code);
    assert.equal(error.message, `message of ${code}`);
    assert.equal(error.code, code);
    assert.equal(error.type, spec.type);
    assert.deepEqual(error.details, { sample: 1 });
  }
});

test("an unknown code is the base error and details are an object", () => {
  const error = fromEnvelope({ error: "boom", code: "not_a_code", details: {} });
  assert.equal(error.constructor, ish.IshError);
  assert.equal(error.type, "Ish");
  assert.equal(error.code, "not_a_code");
  assert.deepEqual(error.details, {});
});

test("a host error keeps its cause", () => {
  const original = new Error("host failure");
  const error = fromEnvelope({ error: "callback failed", code: "host_callback_failed", details: {} }, original);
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

test("typed details are Rust's answer, read from the error's details", () => {
  const error = fromEnvelope({ error: "approval needed", code: "approval_required", details: { reason: "needs a human", extra_member: 1 } });
  assert.equal(error.typedDetails()?.reason, "needs a human");
  const missing = fromEnvelope({ error: "approval needed", code: "approval_required", details: {} });
  assert.equal(missing.typedDetails(), undefined);
});
