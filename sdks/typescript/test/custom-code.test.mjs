import assert from "node:assert/strict";
import { test } from "node:test";
import * as ish from "../dist/index.js";

test("a constructed error keeps the code it was given", () => {
  const error = new ish.errors.IshError("boom", "custom_code", {});
  assert.equal(error.code, "custom_code");
  assert.equal(error.message, "boom");
});
