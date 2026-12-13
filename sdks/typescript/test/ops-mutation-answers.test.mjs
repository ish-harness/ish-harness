// Wrappers whose answer only Rust gives: each test asserts the value Rust returned, so a poisoned
// answer (ISH_ABI_MUTATE) fails it.
import assert from "node:assert/strict";
import { mkdtempSync, realpathSync, rmSync, statSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { AGUIStream, IshClient, SubagentDefinition } from "../dist/index.js";

test("AGUIStream.emit returns the timestamp Rust recorded (agui.stream.emit)", () => {
  const stream = new AGUIStream(new IshClient());
  try {
    assert.equal(stream.emit({ eventType: "token", data: { t: "hi" }, timestamp: 12.5 }), 12.5);
  } finally {
    stream.close();
  }
});

test("contextStorageCreate returns the directory Rust made (context.storage.create)", () => {
  const dir = mkdtempSync(join(tmpdir(), "ish-context-storage-"));
  try {
    const target = join(dir, "nested", "context");
    const created = new IshClient().contextStorageCreate({ storage_dir: target });
    assert.ok(statSync(target).isDirectory());
    assert.equal(realpathSync.native(created.path), realpathSync.native(target));
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("SubagentDefinition.toDict is Rust's normalized definition (subagent.definition.normalize)", () => {
  const definition = new SubagentDefinition({ name: "reviewer", model: { provider: "anthropic", model: "claude-sonnet" } });
  const normalized = definition.toDict();
  assert.equal(normalized.name, "reviewer");
  assert.deepEqual(normalized.model, { provider: "anthropic", model: "claude-sonnet" });
  assert.equal("return_direct" in normalized, false);
});
