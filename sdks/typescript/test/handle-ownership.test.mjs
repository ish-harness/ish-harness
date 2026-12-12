import test from "node:test";
import assert from "node:assert/strict";
import { IshClient, MemoryStore } from "../dist/index.js";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

test("closed Rust handle errors come from Rust operations", () => {
  const client = new IshClient();
  const memory = new MemoryStore(client, { defaultScope: "team" });
  try {
    memory.close();
    assert.throws(() => memory.get({ key: "missing" }), /Invalid memory handle/);
  } finally {
    client.close();
  }
});

// A blocked thread cannot be interrupted by a test timeout, so the scenario runs in a child process with a deadline.
test("a connector-backed handle used through another IshClient fails fast", () => {
  const child = spawnSync(process.execPath, [fileURLToPath(new URL("./fixtures/foreign-connector-call.mjs", import.meta.url))],
    { encoding: "utf8", timeout: 20_000 });
  assert.equal(child.signal, null, "the call blocked instead of failing fast");
  assert.match(child.stdout, /^BlockingCallInAsyncContextError blocking_call_in_async_context StorageConnector is a blocking call and was made on a thread running an asynchronous event loop/, child.stderr);
});
