import assert from "node:assert/strict";
import { test } from "node:test";
import { fromEnvelope, IshError, openText } from "../dist/error-core.js";
import { openEnvelope } from "../dist/runtime.js";

test("the cause of a failure envelope is the error's cause", () => {
  assert.throws(() => openEnvelope('{"ok":false,"error":"no","code":"decode_failed","details":{},"cause":"why it failed"}'), (error) => error.cause?.message === "why it failed");
});

test("an error of a code outside the catalogue keeps its cause", () => {
  const cause = new Error("why it failed");
  const error = fromEnvelope({ ok: false, error: "no", code: "a_code_nobody_has", details: {} }, cause);
  assert.ok(error instanceof IshError);
  assert.equal(error.code, "a_code_nobody_has");
  assert.equal(error.cause, cause);
});

test("an error of Rust raised while an envelope is parsed is not re-coded", () => {
  const raised = new IshError("Rust's own words", "decode_failed", {});
  const answer = () => "{}";
  assert.throws(() => openText("{}", answer, () => { throw raised; }), (error) => error === raised);
  assert.throws(() => openText("{}", answer, () => { throw new SyntaxError("not JSON"); }), { code: "envelope_malformed" });
});
