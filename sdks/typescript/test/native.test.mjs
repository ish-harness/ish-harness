import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { test } from "node:test";
import * as ish from "../dist/index.js";

const library = process.env.ISH_NATIVE_LIBRARY;
const live = library !== undefined && existsSync(library);
// A hung native call fails its test with a message after this long instead of holding the job until it is cancelled.
const TEST_TIMEOUT_MS = 3 * 60 * 1000;

test("a plain operation and a bare result through the native library", { skip: !live, timeout: TEST_TIMEOUT_MS }, () => {
  const plan = new ish.Plan();
  assert.equal(plan.markdown().markdown, "");
  plan.close();
});

test("a Rust error surfaces as a typed IshError", { skip: !live, timeout: TEST_TIMEOUT_MS }, () => {
  assert.throws(() => ish.Trace.parse("bad"), (error) => error instanceof ish.errors.IshError && typeof error.code === "string");
});

test("an operation with host functions runs them and the async form resolves", { skip: !live, timeout: TEST_TIMEOUT_MS }, async () => {
  const echo = new ish.Tool("echo", "Echoes.", { type: "object" }, (args) => args);
  const server = new ish.McpServer({ server_name: "t" });
  const answer = server.handle('{"jsonrpc":"2.0","id":1,"method":"tools/list"}', [echo]);
  assert.ok(answer !== undefined);
  const again = await server.handleAsync('{"jsonrpc":"2.0","id":2,"method":"tools/list"}', [echo]);
  assert.ok(again !== undefined);
  server.close();
});

test("a Fleet with a synchronous function and a database path drains to completed and the process can exit", { skip: !live, timeout: TEST_TIMEOUT_MS }, async () => {
  const { mkdtempSync, rmSync } = await import("node:fs");
  const { tmpdir } = await import("node:os");
  const { join } = await import("node:path");
  const directory = mkdtempSync(join(tmpdir(), "ish-fleet-"));
  const fleet = new ish.Fleet(
    [new ish.Subagent("service_researcher", "Check a service in the background.", (args) => `Checked: ${args.prompt} -> operational`)],
    { db_path: join(directory, "async-jobs.sqlite") },
  );
  try {
    fleet.launch("service_researcher", "billing-api");
    fleet.launch("service_researcher", "auth-api");
    await fleet.drainAsync();
    const jobs = fleet.list();
    assert.deepEqual(jobs.map((job) => job.status), ["completed", "completed"]);
    assert.deepEqual(jobs.map((job) => job.result).sort(), ["Checked: auth-api -> operational", "Checked: billing-api -> operational"]);
  } finally {
    fleet.close();
    rmSync(directory, { recursive: true, force: true });
  }
});

test("koffi stays on 3.3.x: 3.4 crashes and 3.5 drops string arguments in host callbacks", { timeout: TEST_TIMEOUT_MS }, () => {
  const { dependencies } = JSON.parse(readFileSync(new URL("../package.json", import.meta.url), "utf8"));
  assert.equal(dependencies.koffi, "~3.3.8");
});
