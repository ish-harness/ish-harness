import assert from "node:assert/strict";
import { existsSync } from "node:fs";
import { test } from "node:test";
import * as ish from "../dist/index.js";

const library = process.env.ISH_NATIVE_LIBRARY;
const live = library !== undefined && existsSync(library);

test("a plain operation and a bare result through the native library", { skip: !live }, () => {
  const plan = new ish.Plan();
  assert.equal(plan.markdown().markdown, "");
  plan.close();
});

test("a Rust error surfaces as a typed IshError", { skip: !live }, () => {
  assert.throws(() => ish.Trace.parse("bad"), (error) => error instanceof ish.errors.IshError && typeof error.code === "string");
});

test("an operation with host functions runs them and the async form resolves", { skip: !live }, async () => {
  const echo = new ish.Tool("echo", "Echoes.", { type: "object" }, (args) => args);
  const server = new ish.McpServer({ server_name: "t" });
  const answer = server.handle('{"jsonrpc":"2.0","id":1,"method":"tools/list"}', [echo]);
  assert.ok(answer !== undefined);
  const again = await server.handleAsync('{"jsonrpc":"2.0","id":2,"method":"tools/list"}', [echo]);
  assert.ok(again !== undefined);
  server.close();
});
