import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import * as ish from "../dist/index.js";
import { open } from "./support.mjs";

test("a facade creates, uses and releases its handle", async () => {
  const client = open();
  const store = ish.ContextStore.create(client, {});
  store.set({ key: "k", value: "v" });
  assert.equal(store.get({ key: "k" }).entry.value, "v");
  assert.equal((await store.getAsync({ key: "k" })).entry.value, "v");
  store.close();
  store.close();
  assert.throws(() => store.handleId(), (error) => error.code === "handle_closed");
  assert.throws(() => store.get({ key: "k" }), (error) => error.code === "handle_closed");
  client.close();
});

test("attach adopts a handle and close releases it", () => {
  const client = open();
  const owner = ish.ContextStore.create(client, {});
  owner.set({ key: "k", value: "v" });
  const attached = ish.ContextStore.attach(client, owner.handleId());
  assert.equal(attached.handleId(), owner.handleId());
  attached.close();
  assert.throws(() => owner.get({ key: "k" }), ish.IshError);
  client.close();
});

test("a facade that uses another class's handle borrows it and never releases it", () => {
  const client = open();
  const description = JSON.parse(readFileSync(new URL("../../generator/describe/api.json", import.meta.url), "utf8"));
  const user = Object.values(description.facades).find((facade) => facade.uses_handle && !facade.creator);
  assert.ok(user, "the description has a borrowing facade");
  assert.equal(typeof ish[user.name].borrow, "function");
  const borrowed = ish[user.name].borrow(client, "some-handle");
  assert.equal(borrowed.handleId(), "some-handle");
  borrowed.close();
  assert.throws(() => borrowed.handleId(), (error) => error.code === "handle_closed");
  client.close();
});

test("a stateless facade only borrows the client and has no handle", () => {
  const client = open();
  const tools = new ish.ToolDefinitions(client);
  assert.equal(tools.handleId(), "");
  tools.close();
  assert.throws(() => tools.handleId(), (error) => error.code === "handle_closed");
  client.close();
});

test("a call on a closed client fails through the facade too", () => {
  const client = open();
  const store = ish.ContextStore.create(client, {});
  client.close();
  assert.throws(() => store.get({ key: "k" }), ish.ClientClosedError);
});
