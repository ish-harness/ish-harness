import assert from "node:assert/strict";
import { mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { IshClient, LocalSandbox, Subagent, Tool, Workflow, filesystemTools, subagent, tool, workflow } from "../dist/index.js";

test("filesystemTools binds Rust's tool set to a sandbox and leaves the caller's sandbox open", () => {
  const dir = mkdtempSync(join(tmpdir(), "ish-fs-tools-"));
  const sandbox = new LocalSandbox({ rootDir: dir });
  try {
    const toolSet = filesystemTools(sandbox);
    const names = toolSet.tools.map((t) => t.name);
    assert.ok(names.includes("read_file") && !names.includes("eval_code"), names.join(","));
    assert.ok(toolSet.tools.every((t) => t instanceof Tool && t.operation));
    toolSet.close();
    assert.equal(typeof sandbox.ls(), "string"); // still open
    const fromRoot = filesystemTools(undefined, { rootDir: dir });
    assert.equal(fromRoot.tools.length, toolSet.tools.length);
    fromRoot.close();
  } finally {
    sandbox.close();
  }
});

test("a filesystem tool set owns the sandbox it opens for a path", () => {
  const dir = mkdtempSync(join(tmpdir(), "ish-fs-owned-"));
  const client = new IshClient();
  try {
    const toolSet = filesystemTools(dir);
    const handle = toolSet.tools[0].base_payload.handle;
    client.invoke("sandbox.ls", { handle });
    toolSet.close();
    assert.throws(() => client.invoke("sandbox.ls", { handle }));
    toolSet.close();
  } finally {
    client.close();
  }
});

test("tool, workflow and subagent build primitives from a host function", () => {
  function echo(args) {
    return args;
  }
  const built = tool(echo, { description: "Echo." });
  assert.ok(built instanceof Tool);
  assert.equal(built.name, "echo");
  assert.ok(workflow(echo, { name: "flow" }) instanceof Workflow);
  assert.ok(subagent((task) => task, { name: "helper" }) instanceof Subagent);
});
