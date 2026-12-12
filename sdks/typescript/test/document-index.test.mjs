import assert from "node:assert/strict";
import test from "node:test";
import { ContextStore, DocumentIndex, IshClient, ProgressiveContext } from "../dist/index.js";

test("DocumentIndex projects Rust retrieval and handle lifetime", () => {
  const client = new IshClient();
  const source = "service:\n  name: ledger\n  retries: 4\n";
  const index = new DocumentIndex(client, { source });
  try {
    assert.match(index.inspect(), /format=yaml/);
    assert.match(index.search({ query: "ledger" }), /ledger/);
    assert.match(index.compare({ queries: [{ label: "name", query: "ledger" }] }), /name:/);
    assert.equal(index.read({ path: "service.name" }), 'path=service.name\n"ledger"');
    assert.equal(index.read({ full: true }), source);
    assert.throws(() => index.search({ query: "ledger", limit: -1 }), /limit must be a non-negative integer/);
    assert.equal(index.stats().search_calls, 2);
    assert.equal(index.stats().full_read_calls, 1);
  } finally {
    index.close();
  }
  assert.throws(() => index.stats(), /Invalid document index handle/);
});

test("ProgressiveContext projects only the Rust Blackboard descriptor", () => {
  const client = new IshClient();
  const context = new ContextStore(client);
  try {
    const tools = new ProgressiveContext(context, "manual").getTools();
    assert.deepEqual(tools.map((tool) => tool.name), ["blackboard"]);
  } finally {
    context.close();
  }
});
