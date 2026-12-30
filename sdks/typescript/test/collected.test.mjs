import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { test } from "node:test";

// Every object that serves host functions is collected when nobody closes it, and its functions are let go: an owned handle is released and
// Rust's closed notice arrives; a run's functions end with the run.
const CHILD = `
import { Agent, Fleet, Graph, HttpServer, Persistence, SandboxBackend, Subagent, Tool } from "../dist/index.js";

const tool = (marker) => new Tool("run", "Runs.", "text: string", () => marker);
const holding = (marker) => new Agent({ tools: [tool(marker)], model_handler: () => ({ content: typeof marker }), on_event: () => { void marker; } });
const objects = {
  Persistence: (marker) => new Persistence({ storage: () => marker, storage_close: () => { void marker; } }),
  SandboxBackend: (marker) => new SandboxBackend({ execute: () => marker, upload_files: () => marker, download_files: () => marker, close: () => { void marker; } }),
  Fleet: (marker) => new Fleet([new Subagent("worker", "Works.", () => marker)]),
  HttpServer: (marker) => new HttpServer([tool(marker)], { port: 0 }),
  Graph: (marker) => new Graph().addNode("work", () => marker),
  Agent: (marker) => holding(marker).run("x"),
  AgentStream: (marker) => { holding(marker).stream("x"); },
  AgentSession: (marker) => { holding(marker).startSession(); },
};

const dropped = async (open) => {
  const marker = {};
  await open(marker);
  return new WeakRef(marker);
};
const held = await dropped(objects[process.argv[1]]);
for (let turn = 0; turn < 500; turn += 1) {
  await new Promise((resolve) => setTimeout(resolve, 20));
  globalThis.gc();
  if (held.deref() === undefined) process.exit(0);
}
process.exit(3);
`;

for (const name of ["Persistence", "SandboxBackend", "Fleet", "HttpServer", "Graph", "Agent", "AgentStream", "AgentSession"]) {
  test(`a ${name} that nobody closes is collected with its host functions`, () => {
    const child = spawnSync(process.execPath, ["--expose-gc", "--input-type=module", "-e", CHILD, name], { cwd: new URL(".", import.meta.url), encoding: "utf8", timeout: 120_000 });
    assert.equal(child.status, 0, child.stdout + child.stderr);
  });
}
