import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { test } from "node:test";
import { Cancellation } from "../dist/index.js";

test("a callback that unsubscribes a later one does not stop the others", () => {
  const cancellation = new Cancellation();
  const ran = [];
  let later = () => {};
  cancellation.onCancel(() => { ran.push("first"); later(); });
  later = cancellation.onCancel(() => ran.push("second"));
  cancellation.onCancel(() => ran.push("third"));
  cancellation.cancel();
  assert.deepEqual(ran, ["first", "second", "third"]);
});

const CANCEL_CHILD = `
import { core, Session } from ${JSON.stringify(new URL("../dist/runtime.js", import.meta.url).href)};
const work = ({ cancellation }) => {
  cancellation.onCancel(() => { throw new Error("first callback"); });
  cancellation.onCancel(() => console.log("second ran"));
  return {};
};
const session = new Session(core(), new Map([["work", work]]), undefined, []);
session.work("work", {}, 1);
core().host.deliver(session, 0, "__ish_cancel", JSON.stringify({ id: 1 }), false, true);
`;

test("a callback that throws on a cancel notice is one warning and the others run", () => {
  const child = spawnSync(process.execPath, ["--input-type=module", "-e", CANCEL_CHILD], { encoding: "utf8", timeout: 120_000 });
  assert.equal(child.status, 0, `${child.stdout}${child.stderr}`);
  assert.equal(child.stdout.trim(), "second ran", child.stderr);
  const warned = child.stderr.split("\n").filter((line) => line.includes("ish: warning: an error nobody was waiting for"));
  assert.equal(warned.length, 1, child.stderr);
  assert.match(warned[0], /first callback/);
});

test("without a library debug text is the placeholder and the next call raises the load error", () => {
  const source = `
import assert from "node:assert/strict";
import { inspect } from "node:util";
import * as ish from ${JSON.stringify(new URL("../dist/index.js", import.meta.url).href)};
const text = inspect(new ish.Agent({ model_config: { api_key: "tok-never-printed" } }));
assert.ok(!text.includes("tok-never-printed") && text.includes("<redacted>"), text);
try {
  new ish.Agent().run("x");
} catch (error) {
  console.log(error.code);
}
`;
  const child = spawnSync(process.execPath, ["--input-type=module", "-e", source], {
    encoding: "utf8", timeout: 120_000, env: { ...process.env, ISH_NATIVE_LIBRARY: "/nonexistent/ish" },
  });
  assert.equal(child.status, 0, `${child.stdout}${child.stderr}`);
  assert.deepEqual([child.stdout.trim(), child.stderr], ["library_not_found", ""]);
});

test("an async callback that fails under cancel() is one warning, and one registered late too", () => {
  const source = `
import { Cancellation } from ${JSON.stringify(new URL("../dist/index.js", import.meta.url).href)};
const cancellation = new Cancellation();
cancellation.onCancel(async () => { throw new Error("async callback"); });
cancellation.cancel();
cancellation.onCancel(async () => { throw new Error("late callback"); });
`;
  const child = spawnSync(process.execPath, ["--input-type=module", "-e", source], { encoding: "utf8", timeout: 120_000 });
  assert.equal(child.status, 0, `${child.stdout}${child.stderr}`);
  const warned = child.stderr.split("\n").filter((line) => line.includes("ish: warning: an error nobody was waiting for"));
  assert.equal(warned.length, 2, child.stderr);
});
