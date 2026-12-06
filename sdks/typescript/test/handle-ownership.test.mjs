import test from "node:test";
import assert from "node:assert/strict";
import { IshClient, MemoryStore } from "../dist/index.js";

test("closed Rust handle errors come from Rust operations", () => {
  const client = new IshClient();
  const memory = new MemoryStore(client, "team");
  try {
    memory.close();
    assert.throws(() => memory.get("missing"), /Invalid memory handle/);
  } finally {
    client.close();
  }
});
