import assert from "node:assert/strict";
import { test } from "node:test";
import { inspect } from "node:util";
import { ModelConfig } from "../dist/index.js";
import { decodeShape, encode } from "../dist/runtime.js";

test("a configuration given null is given nothing and still refuses an unknown option", () => {
  assert.deepEqual({ ...new ModelConfig(null) }, { ...new ModelConfig() });
  assert.throws(() => new ModelConfig({ bogus: 1 }), (error) => error.code === "invalid_argument" && /unknown option 'bogus'/.test(error.message));
  // the members are given once: a second argument is refused, as Python refuses it
  assert.throws(() => new ModelConfig(null, 123), (error) => error.code === "invalid_argument");
});

test("a configuration copied from a decoded one keeps its explicit nulls and shows its own members", () => {
  const copy = new ModelConfig(decodeShape({ name: "c", timeout: null, api_key: "tok-never-printed" }, ["s", "ModelConfig"]));
  copy.name = "renamed";
  assert.deepEqual(JSON.parse(encode(copy)), { name: "renamed", timeout: null, api_key: "tok-never-printed" });
  const shown = inspect(copy);
  assert.ok(shown.includes("renamed") && !shown.includes("tok-never-printed"), shown);
});
