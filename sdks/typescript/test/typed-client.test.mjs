// The typed IshClient reaches the operations no other TypeScript facade calls (same behaviour as the Go/C#/Java typed
// clients: sdks/go/tests/conveniences_test.go, port_protocols_test.go; Python: tests/test_typed_client_ops.py).
import assert from "node:assert/strict";
import { existsSync, mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { IshClient } from "../dist/index.js";

test("approval resume session is held in Rust", () => {
  const client = new IshClient();
  const store = client.persistenceResolve({ path: join(mkdtempSync(join(tmpdir(), "ish-")), "session.sqlite") }).handle;
  const snapshot = {
    snapshot_id: "snap_session", trace_id: "tr_session", status: "pending_approval", step_index: 0,
    history_json: "[]", pending_actions_json: JSON.stringify([{ id: "call_1", name: "write", arguments: {} }]),
  };
  client.persistenceSnapshotSave({ handle: store, snapshot_id: "snap_session", payload: snapshot });
  const session = client.approvalResumeSessionBegin({ persistence_handle: store, snapshot_id: "snap_session" }).handle;
  const first = client.approvalResumeSessionState({ handle: session });
  assert.ok(first.claim_token && first.snapshot_id === "snap_session" && !first.finished);
  assert.throws(() => client.approvalResumeSessionBegin({ persistence_handle: store, snapshot_id: "snap_session" }));
  const saved = client.approvalResumeSessionSaveProgress({ handle: session, history: [{ role: "user", content: "go" }] });
  assert.ok(saved.saved);
  assert.equal(saved.revision, first.revision + 1);
  assert.equal(client.approvalResumeSessionState({ handle: session }).revision, first.revision + 1);
  assert.ok(client.approvalResumeSessionFinish({ handle: session, status: "completed" }).finished);
  assert.throws(() => client.approvalResumeSessionFinish({ handle: session }), /already finished/);
  client.handleClose({ handle: session });
  assert.throws(() => client.approvalResumeSessionState({ handle: session }), /Invalid approval session handle/);
  client.handleClose({ handle: store });
});

test("handle-free approval.resume steps reach Rust", () => {
  // As the Go/C#/Java typed clients (sdks/go/tests/port_agent_async_workflow_test.go TestPortApprovalResumeInspectBeginFinish).
  const client = new IshClient();
  const store = client.persistenceResolve({ path: join(mkdtempSync(join(tmpdir(), "ish-")), "steps.sqlite") }).handle;
  for (const snapshotId of ["snap_steps", "snap_settle"]) {
    client.persistenceSnapshotSave({ handle: store, snapshot_id: snapshotId, payload: {
      snapshot_id: snapshotId, trace_id: "tr_steps", status: "pending_approval", step_index: 0,
      history_json: "[]", pending_actions_json: JSON.stringify([{ id: "call_1", name: "write", arguments: {} }]),
    } });
  }
  const inspected = client.approvalResumeInspect({ handle: store, snapshot_id: "snap_steps" });
  assert.equal(inspected.snapshot.status, "pending_approval");
  assert.ok(!inspected.blocked);
  assert.throws(() => client.approvalResumeInspect({ handle: store, snapshot_id: "absent" }));
  let begun = client.approvalResumeBegin({ handle: store, snapshot_id: "snap_steps" });
  assert.ok(begun.claim_token);
  const saved = client.approvalResumeSaveProgress({ handle: store, snapshot_id: "snap_steps", expected_revision: begun.revision,
    claim_token: begun.claim_token, history: [{ role: "user", content: "go" }] });
  assert.ok(saved.saved);
  assert.equal(saved.revision, begun.revision + 1);
  assert.ok(client.approvalResumeFinish({ handle: store, snapshot_id: "snap_steps", claim_token: begun.claim_token, status: "completed" }).finished);
  assert.equal(client.persistenceSnapshotGetResumeClaim({ handle: store, snapshot_id: "snap_steps" }).claim.status, "completed");
  begun = client.approvalResumeBegin({ handle: store, snapshot_id: "snap_settle" });
  const settled = client.approvalResumeSettle({ handle: store, snapshot_id: "snap_settle", claim_token: begun.claim_token,
    outcome: "completed", history: [{ role: "assistant", content: "done" }] });
  assert.ok(settled.settled);
  assert.equal(settled.status, "completed");
  client.handleClose({ handle: store });
});

test("context.storage.create makes the directory in Rust", () => {
  const client = new IshClient();
  const target = join(mkdtempSync(join(tmpdir(), "ish-")), "nested", "context");
  assert.ok(client.contextStorageCreate({ storage_dir: target }).path);
  assert.ok(existsSync(target));
});

test("plan.agent_tools matches the markdown descriptor", () => {
  const client = new IshClient();
  const plan = client.planCreate().handle;
  const tools = client.planAgentTools({ handle: plan }).tools;
  assert.deepEqual(tools.map((t) => t.name), ["update_plan"]);
  assert.equal(tools[0].operation, "plan.update");
  assert.equal(tools[0].base_payload.handle, plan);
  assert.deepEqual(client.planMarkdown({ handle: plan }).tools.map((t) => t.name), ["update_plan"]);
  client.handleClose({ handle: plan });
});

test("mcp.server.dispatch and complete_result", () => {
  const client = new IshClient();
  const tools = [{ name: "same", inputSchema: { type: "object" } }, { name: "same", inputSchema: { type: "object" } }];
  const listed = client.mcpServerDispatch({ request: { jsonrpc: "2.0", id: 1, method: "tools/list" }, tools });
  assert.deepEqual(listed.response.result.tools.map((t) => t.name), ["same", "same"]);
  const planned = client.mcpServerDispatch({ request: { jsonrpc: "2.0", id: 2, method: "tools/call", params: { name: "same", arguments: {} } }, tools });
  assert.equal(planned.action, "call_tool");
  assert.equal(planned.callback_id, "tool:same");
  const done = client.mcpServerCompleteResult({ id: 2, result: "first", action: planned });
  assert.deepEqual(done.result.content, [{ type: "text", text: "first" }]);
});

test("server.json_body frames JSON", () => {
  const body = new IshClient().serverJsonBody({ data: { a: 1 } });
  assert.deepEqual(JSON.parse(body.body), { a: 1 });
  assert.match(body.content_type, /application\/json/);
});
