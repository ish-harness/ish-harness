import assert from "node:assert/strict";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { ControlPlaneServer, IshClient } from "../dist/index.js";

const adminApiKey = "typescript-sdk-control-plane-admin-key-01";

test("ControlPlaneServer starts on a free port, reports status and stops", async () => {
  const client = new IshClient();
  const workspace = mkdtempSync(join(tmpdir(), "ish-control-plane-"));
  try {
    const server = new ControlPlaneServer(client, { port: 0, workspace, databasePath: "control.sqlite3", adminApiKey });
    const status = server.status();
    assert.equal(status.running, true);
    assert.ok(status.port > 0);
    assert.equal(status.url, server.url);
    assert.equal(status.address, server.address);
    assert.equal(status.handle, server.handle);
    assert.equal(client.invoke("control_plane.status", { handle: server.handle }).port, status.port);
    const health = await fetch(`${server.url}/`, { headers: { accept: "application/json" } });
    assert.equal(health.status, 200);
    assert.equal((await health.json()).status, "ok");
    assert.equal(server.port, status.port);
    assert.equal(server.host, status.host);
    assert.deepEqual(server.stop({ timeoutMs: 2000 }), { stopped: true, drained: true });
    assert.deepEqual(server.stop(), { stopped: false, drained: false });
    assert.throws(() => server.status(), (error) => error.code === "invalid_argument");
  } finally {
    rmSync(workspace, { recursive: true, force: true });
  }
});

test("ControlPlaneServer rejects an invalid port with invalid_argument", () => {
  const client = new IshClient();
  assert.throws(
    () => new ControlPlaneServer(client, { port: 70000, adminApiKey }),
    (error) => error.code === "invalid_argument" && /port must be an integer/.test(error.message),
  );
});

test("ControlPlaneServer without an admin key gets a generated one", { skip: process.env.ISH_ADMIN_API_KEY !== undefined }, async () => {
  const client = new IshClient();
  const workspace = mkdtempSync(join(tmpdir(), "ish-control-plane-"));
  try {
    const server = new ControlPlaneServer(client, { port: 0, workspace });
    assert.equal(server.adminApiKey?.length, 64);
    const status = await fetch(`${server.url}/api/status`, { headers: { authorization: `Bearer ${server.adminApiKey}` } });
    assert.equal(status.status, 200);
    server.close();
    const explicit = new ControlPlaneServer(client, { port: 0, workspace, databasePath: "b.sqlite3", adminApiKey });
    assert.equal(explicit.adminApiKey, undefined);
    explicit.close();
  } finally {
    rmSync(workspace, { recursive: true, force: true });
  }
});
