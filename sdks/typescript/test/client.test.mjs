import assert from "node:assert/strict";
import { test } from "node:test";
import * as ish from "../dist/index.js";
import { open } from "./support.mjs";

test("a client reports the ABI of the core it loaded", () => {
  const client = open();
  assert.equal(client.abiVersion().major, 4);
  assert.equal(client.isClosed(), false);
  client.close();
});

test("blocking and asynchronous forms answer the same typed response", async () => {
  const client = open();
  const blocking = client.abiSchema({});
  const asynchronous = await client.abiSchemaAsync({});
  assert.deepEqual(asynchronous, blocking);
  client.close();
});

test("close is idempotent and later calls fail with Rust's client_closed error", async () => {
  const client = open();
  client.close();
  client.close();
  await client.closeAsync();
  assert.equal(client.isClosed(), true);
  for (const call of [() => client.abiSchema({}), () => client.abiVersion()]) {
    assert.throws(call, (error) => error instanceof ish.ClientClosedError && error.code === "client_closed" && error instanceof ish.IshError);
  }
  await assert.rejects(client.abiSchemaAsync({}), ish.ClientClosedError);
});

test("an explicit library path that is not a file is refused by Rust's own error vocabulary", () => {
  assert.throws(() => ish.IshClient.open({ native_library: "/definitely/not/a/library" }), (error) => error instanceof ish.IshError);
});

test("Symbol.dispose closes the client", () => {
  const client = open();
  assert.equal(client.isClosed(), false);
  client[Symbol.dispose]();
  assert.equal(client.isClosed(), true);
});

test("integers beyond 2^53 survive the codec exactly and NaN is a bare token Rust refuses", () => {
  const client = open();
  const bus = client.eventsCreate({}).handle;
  const subscription = client.eventsSubscribe({ handle: bus }).subscription;
  client.eventsPublish({ handle: bus, topic: "n", payload: { n: 9007199254740993n } });
  const polled = client.eventsPoll({ subscription });
  assert.ok(polled.messages.some((message) => String(message).includes("9007199254740993")));
  assert.throws(() => client.eventsPublish({ handle: bus, topic: "n", payload: { n: Number.NaN } }), ish.IshError);
  client.handleClose({ handle: bus });
  client.close();
});
