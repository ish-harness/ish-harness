import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { test } from "node:test";

const CHILD = `
import { Agent } from "../dist/index.js";
try {
  new Agent().validate();
} catch (error) {
  console.log(error.constructor.name, error.details.path);
}
`;

test("the details of a loader failure are read without a library", () => {
  const child = spawnSync(process.execPath, ["--input-type=module", "-e", CHILD], {
    cwd: new URL(".", import.meta.url), encoding: "utf8", timeout: 120_000, env: { ...process.env, ISH_NATIVE_LIBRARY: "/nonexistent/ish" },
  });
  assert.equal(child.stdout, "NativeLibraryError /nonexistent/ish\n", child.stdout + child.stderr);
});

const BUILT = `
import { BudgetExceededError } from "../dist/error-core.js";
const error = new BudgetExceededError("spent", { kind: "x" });
let raw;
try {
  raw = JSON.stringify(error.rawDetails); // Rust writes them: with no library, the loader's error
} catch (failed) {
  raw = failed.code;
}
console.log(error.code, error.message, JSON.stringify(error.details), raw);
`;

test("a typed error is built and read without a library", () => {
  const child = spawnSync(process.execPath, ["--input-type=module", "-e", BUILT], {
    cwd: new URL(".", import.meta.url), encoding: "utf8", timeout: 120_000, env: { ...process.env, ISH_NATIVE_LIBRARY: "/nonexistent/ish" },
  });
  assert.equal(child.stdout, 'budget_exceeded spent {"kind":"x"} library_not_found\n', child.stdout + child.stderr);
});
