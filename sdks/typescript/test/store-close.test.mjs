import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { test } from "node:test";

const CHILD = `
import { Persistence } from "../dist/index.js";

let closed = 0;
const open = () => new Persistence({ storage: () => null, storage_close: () => { closed += 1; throw new Error("disk close failed"); } });
if (process.argv[1] === "close") {
  try {
    open().close();
    process.exit(2);
  } catch (error) {
    if (error.message !== "disk close failed") throw error;
  }
} else {
  (() => { open(); })();
  for (let turn = 0; turn < 500 && closed === 0; turn += 1) {
    globalThis.gc();
    await new Promise((resolve) => setTimeout(resolve, 20));
  }
  if (closed === 0) process.exit(3);
  await new Promise((resolve) => setTimeout(resolve, 1000)); // the warning follows the close function
}
`;

test("a failed store close is told once: close() throws it unwarned, a store nobody closed is one warning", () => {
  for (const [part, warnings] of [["close", 0], ["drop", 1]]) {
    const child = spawnSync(process.execPath, ["--expose-gc", "--input-type=module", "-e", CHILD, part], { cwd: new URL(".", import.meta.url), encoding: "utf8", timeout: 120_000 });
    assert.equal(child.status, 0, child.stdout + child.stderr);
    assert.equal(child.stderr.split("ish: warning:").length - 1, warnings, `${part}: ${child.stderr}`);
    if (warnings) assert.match(child.stderr, /disk close failed/);
  }
});
