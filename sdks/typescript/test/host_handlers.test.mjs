// HostHandlers: Rust keeps the table's names (host.handlers.add); a blocking call refuses a pending promise and runs its
// handlers synchronously on this thread, an asynchronous call awaits them.
import assert from "node:assert/strict";
import test from "node:test";
import { AsyncHandlerInSyncCallError, HostHandlers, InvalidArgumentError, IshClient } from "../dist/index.js";

const later = (value) => new Promise((resolve) => setTimeout(() => resolve(value), 5));

function message(client) {
  const { handle } = client.a2aCreate({});
  client.a2aEndpointRegister({ handle, name: "worker" });
  const created = client.a2aMessageCreate({ handle, sender: "c", recipient: "worker", action: "a" });
  return { handle, message: created.message };
}

test("Rust keeps the HostHandlers names; the table is read-only", () => {
  const table = new HostHandlers({ b: () => 1 }).add("a", () => 2).add("b", () => 3);
  assert.deepEqual([...table.names], ["b", "a"]);
  assert.throws(() => table.add("", () => 1), InvalidArgumentError);
  assert.throws(() => new HostHandlers([["", () => 1]]), InvalidArgumentError);
  assert.deepEqual([...new HostHandlers(table).names], ["b", "a"]);
});

test("a blocking call refuses a pending handler; the asynchronous call awaits it", async () => {
  const client = new IshClient();
  try {
    const handlers = new HostHandlers().add("worker", () => later(1));
    assert.throws(() => client.a2aMessageSend(message(client), handlers), AsyncHandlerInSyncCallError);
    assert.equal((await client.a2aMessageSendAsync(message(client), handlers)).status, "dispatched");
  } finally {
    client.close();
  }
});

test("a blocking call runs its handlers synchronously, before it returns", () => {
  const client = new IshClient();
  try {
    const order = [];
    const handlers = new HostHandlers().add("worker", () => (order.push("handler"), 1));
    client.a2aMessageSend(message(client), handlers);
    order.push("returned");
    assert.deepEqual(order, ["handler", "returned"]);
  } finally {
    client.close();
  }
});
