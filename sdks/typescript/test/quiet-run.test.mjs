import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { test } from "node:test";

const CHILD = `
import { Agent } from "../dist/index.js";

const agent = new Agent({ model_handler: () => ({ content: "done" }) });
await agent.run("x");

const readToEnd = async (stream) => {
  for await (const _event of stream) {}
  await stream.result();
  await stream.close();
};
const leftEarly = async (stream) => {
  for await (const _event of stream) break;
  await stream.close();
};
const closedUnread = async (stream) => { await stream.close(); };

for (const turn of [readToEnd, leftEarly, closedUnread]) {
  await turn(agent.stream("x"));
  const session = agent.startSession();
  await turn(session.prompt("x"));
  await session.close();
}
console.log("quiet run child ok");
`;

test("an ordinary run, stream and session print no warning", () => {
  // a child process, so that all of standard error is read, the library's own lines too
  const child = spawnSync(process.execPath, ["--input-type=module", "-e", CHILD], { cwd: new URL(".", import.meta.url), encoding: "utf8", timeout: 120_000 });
  assert.equal(child.status, 0, child.stdout + child.stderr);
  assert.match(child.stdout, /quiet run child ok/);
  assert.doesNotMatch(child.stderr, /ish: warning/);
});
