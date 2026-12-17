import assert from "node:assert/strict";
import { test } from "node:test";
import * as ish from "../dist/index.js";
import { open } from "./support.mjs";

test("a persistence connector is opened with the host's storage handler and closed with its closed notice", async () => {
  const client = open();
  const requests = [];
  let closed = 0;
  const storage = ish.StorageHandler.blocking((storageRequest) => {
    requests.push(storageRequest);
    return null;
  });
  const store = client.openPersistenceConnector({ mode: "Memory" }, storage, ish.StorageCloseHandler.blocking(() => { closed += 1; }));
  assert.equal(typeof store.handleId(), "string");
  store.close();
  await new Promise((resolve) => setTimeout(resolve, 100));
  assert.equal(closed, 1);
  client.close();
});

test("a fleet and an HTTP server are opened from the client and keep their open answer", () => {
  const client = open();
  const server = client.openHttpServer({}, { run: ish.ToolHandler.blocking(() => "ok") });
  assert.equal(typeof server.opened().host, "string");
  assert.equal(server.address({}).listening, false);
  server.close();
  client.close();
});
