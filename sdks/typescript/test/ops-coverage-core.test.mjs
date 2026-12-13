import assert from "node:assert/strict";
import { mkdtempSync, rmSync } from "node:fs";
import { spawn } from "node:child_process";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import {
  A2ARouter,
  ApprovalResumeSession,
  AsyncJobStore,
  ContextStore,
  CycleDetector,
  DurableWorkflow,
  EvaluationClient,
  EventBus,
  IshClient,
  McpClient,
  PermissionsManager,
  PersistenceStore,
  RemoteAgent,
  SecretMasker,
  SkillCatalog,
} from "../dist/index.js";

function withClient(body) {
  return async () => {
    const ish = new IshClient();
    const directory = mkdtempSync(join(tmpdir(), "ish-ops-coverage-"));
    try {
      await body(ish, directory);
    } finally {
      ish.close();
      rmSync(directory, { recursive: true, force: true });
    }
  };
}

test("A2ARouter clear and unregisterEndpoint are enforced by Rust", withClient((ish) => {
  const router = new A2ARouter(ish);
  try {
    router.registerEndpoint("worker", () => "ok");
    router.appendMessage(router.createMessage("lead", "worker", "query", { q: 1 }, "corr-1"));
    assert.equal(router.history().length, 1);
    assert.equal(router.unregisterEndpoint("worker"), true);
    assert.equal(router.unregisterEndpoint("worker"), false);
    router.clear();
    assert.deepEqual(router.history(), []);
  } finally {
    router.close();
  }
}));

test("approval.resume.inspect reports the pending snapshot", withClient((ish) => {
  const store = new PersistenceStore(ish, { mode: "Memory" });
  try {
    ish.invoke("persistence.snapshot.save", {
      handle: store.handle,
      snapshot_id: "snap_inspect",
      payload: {
        snapshot_id: "snap_inspect",
        trace_id: "tr_inspect",
        status: "pending_approval",
        step_index: 0,
        history_json: "[]",
        pending_actions_json: "[]",
      },
    });
    // No facade carries approval.resume.inspect yet; it is reached through the generic invoke.
    const inspection = ish.invoke("approval.resume.inspect", {
      handle: store.handle, snapshot_id: "snap_inspect", verify_environment: false, on_drift: "raise",
    });
    assert.equal(inspection.snapshot.snapshot_id, "snap_inspect");
    assert.equal(inspection.blocked, false);
    assert.equal(typeof inspection.revision, "number");
  } finally {
    store.close();
  }
}));

test("PersistenceStore.reconcileResume authorizes retry of an uncertain approval resume", withClient((ish) => {
  const store = new PersistenceStore(ish, { mode: "Memory" });
  try {
    ish.invoke("persistence.snapshot.save", {
      handle: store.handle,
      snapshot_id: "snap_reconcile",
      payload: {
        snapshot_id: "snap_reconcile",
        trace_id: "tr_reconcile",
        status: "pending_approval",
        step_index: 0,
        history_json: "[]",
        pending_actions_json: JSON.stringify([{ id: "call-1", name: "write", arguments: {} }]),
      },
    });
    const session = new ApprovalResumeSession(ish, { snapshotId: "snap_reconcile" }, store);
    session.finish({ status: "uncertain" });
    session.close();
    assert.equal(store.reconcileResume({ snapshotId: "snap_reconcile", resolution: "retry", processStopped: true, safeToRetry: true }), true);
    const claim = ish.invoke("persistence.snapshot.get_resume_claim", {
      handle: store.handle,
      snapshot_id: "snap_reconcile",
    }).claim;
    assert.equal(claim.status, "retry_authorized");
  } finally {
    store.close();
  }
}));

test("DurableWorkflow.reconcileClaim resolves an uncertain host step claim", withClient(async (ish) => {
  const workflow = new DurableWorkflow(ish, "reconcile-claim-check");
  const controller = new AbortController();
  try {
    let started;
    const callbackStarted = new Promise((resolve) => { started = resolve; });
    const running = workflow.runHostStepAsync({ stepName: "charge", input: { amount: 3 }, ...{ stepKey: "charge-1", signal: controller.signal } }, async (_input, signal) => {
        started();
        await new Promise((_resolve, reject) => {
          signal.addEventListener("abort", () => reject(signal.reason), { once: true });
        });
      }, controller.signal);
    await callbackStarted;
    controller.abort(new Error("stop"));
    await assert.rejects(running, /stop/);
    assert.equal(workflow.executionClaims()[0].status, "uncertain");
    const resolved = workflow.reconcileClaim({
      workflowId: "reconcile-claim-check",
      stepName: "charge",
      stepKey: "charge-1",
      resolution: "completed",
      output: { receipt: "r-1" },
      processStopped: true,
    });
    assert.equal(resolved.resolved, true);
    assert.equal(resolved.resolution, "completed");
    assert.notEqual(workflow.executionClaims()[0].status, "uncertain");
  } finally {
    workflow.close();
  }
}));

test("AsyncJobStore update, fail, cancel and reconcile transitions come from Rust", withClient((ish, directory) => {
  const databasePath = join(directory, "jobs.db");
  let jobs = new AsyncJobStore(ish, { dbPath: databasePath });
  try {
    const updated = jobs.launch({ subagentName: "worker", prompt: "first" });
    const withGuidance = jobs.update({ jobId: updated.job_id, message: "more detail" });
    assert.match(withGuidance.prompt, /more detail/);
    assert.equal(withGuidance.status, "running");

    const failing = jobs.launch({ subagentName: "worker", prompt: "second" });
    const failed = jobs.fail({ jobId: failing.job_id, error: "boom" });
    assert.equal(failed.status, "failed");
    assert.equal(failed.error, "boom");

    const cancelling = jobs.launch({ subagentName: "worker", prompt: "third" });
    assert.equal(jobs.cancel({ jobId: cancelling.job_id }).status, "cancelled");

    const orphan = jobs.launch({ subagentName: "worker", prompt: "fourth" });
    jobs.close();
    jobs = new AsyncJobStore(ish, { dbPath: databasePath });
    assert.equal(jobs.get({ jobId: orphan.job_id }).status, "interrupted");
    const reconciled = jobs.reconcile({ jobId: orphan.job_id, outcome: "completed", detail: "verified externally" });
    assert.equal(reconciled.status, "completed");
    assert.equal(reconciled.result, "verified externally");
  } finally {
    jobs.close();
  }
}));

test("AsyncJobStore claim lease operations are owned by Rust", withClient((ish, directory) => {
  const jobs = new AsyncJobStore(ish, { dbPath: join(directory, "claims.db") });
  try {
    const claimed = (prompt, worker) => {
      jobs.launch({ subagentName: "worker", prompt });
      const job = jobs.claim({ workerId: worker, leaseSeconds: 60 });
      assert.ok(job, "expected a claimable job");
      assert.equal(job.claim.worker_id, worker);
      return job;
    };

    const first = claimed("lease", "w1");
    const token = first.claim.token;
    assert.ok(jobs.renew({ jobId: first.job_id, workerId: "w1", claimToken: token, leaseSeconds: 120 }).claim.expires_at >= first.claim.expires_at);
    jobs.releaseClaim({ jobId: first.job_id, workerId: "w1", claimToken: token });
    assert.throws(() => jobs.renew({ jobId: first.job_id, workerId: "w1", claimToken: token, leaseSeconds: 60 }), /lease/);

    const reclaimed = jobs.claim({ workerId: "w2", leaseSeconds: 60 });
    assert.equal(reclaimed.job_id, first.job_id);
    const done = jobs.completeClaimed({ jobId: reclaimed.job_id, workerId: "w2", claimToken: reclaimed.claim.token, result: "all good" });
    assert.equal(done.status, "completed");
    assert.equal(done.result, "all good");

    const nudged = claimed("will update", "w5");
    const updatedClaimed = jobs.updateClaimed({ jobId: nudged.job_id, workerId: "w5", claimToken: nudged.claim.token, message: "nudge" });
    assert.match(updatedClaimed.prompt, /nudge/);
    assert.equal(updatedClaimed.status, "running");

    const failing = claimed("will fail", "w3");
    const failed = jobs.failClaimed({ jobId: failing.job_id, workerId: "w3", claimToken: failing.claim.token, error: "bad" });
    assert.equal(failed.status, "failed");
    assert.equal(failed.error, "bad");

    const cancelling = claimed("will cancel", "w4");
    assert.equal(jobs.cancelClaimed({ jobId: cancelling.job_id, workerId: "w4", claimToken: cancelling.claim.token }).status, "cancelled");
  } finally {
    jobs.close();
  }
}));

test("ContextStore list, inspect, stats, storage path and clear delegate to Rust", withClient((ish, directory) => {
  const context = new ContextStore(ish, { storageDir: directory });
  try {
    context.set({ key: "notes", value: "line one\nline two", author: "tester" });
    const entries = context.list();
    assert.equal(entries.length, 1);
    assert.equal(entries[0].key, "notes");
    assert.equal(entries[0].author, "tester");
    assert.match(context.inspectDocument({ key: "notes" }), /format=text/);
    const stats = context.documentStats({ key: "notes" });
    assert.equal(stats.source_characters, 17);
    assert.equal(stats.inspect_calls, 1);
    assert.equal(context.checkStoragePath({ filename: "report.txt" }), join(context.checkStoragePath({ filename: "report.txt" }).replace(/report\.txt$/, ""), "report.txt"));
    assert.throws(() => context.checkStoragePath({ filename: "../escape.txt" }));
    context.clear();
    assert.deepEqual(context.list(), []);
  } finally {
    context.close();
  }
}));

test("CycleDetector beforeTool, recordEvent and history report Rust cycle state", withClient((ish) => {
  const cycles = new CycleDetector(ish, { maxRepeatedCalls: 2 });
  try {
    const first = cycles.beforeTool({ toolName: "search", payload: { q: "x" } });
    assert.equal(first.cycle, false);
    assert.equal(first.repeated_calls, 1);
    const second = cycles.beforeTool({ toolName: "search", payload: { q: "x" } });
    assert.equal(second.cycle, true);
    assert.equal(second.repeated_calls, 2);
    assert.match(second.message, /search/);
    const event = cycles.recordEvent({ toolName: "search", payloadJson: JSON.stringify({ q: "x" }) });
    assert.equal(event.cycle, true);
    assert.equal(event.repeated_calls, 3);
    const history = cycles.history();
    assert.equal(history.length, 2);
    assert.equal(history[0].tool_name, "search");
  } finally {
    cycles.close();
  }
}));

test("EvaluationClient validation, assertion, aggregation and run claims come from Rust", withClient((ish) => {
  const evaluation = new EvaluationClient(ish);
  assert.equal(evaluation.normalizeConcurrency({ concurrency: 0 }), 1);
  assert.equal(evaluation.normalizeConcurrency({ concurrency: 3 }), 3);
  assert.ok(evaluation.normalizeConcurrency() >= 1);

  const cases = evaluation.validateCases({ cases: [{ input: "say hi", expected_output_contains: "hi" }] });
  assert.equal(cases.length, 1);
  assert.equal(typeof cases[0].id, "string");
  assert.throws(() => evaluation.validateCases({ cases: [{ input: "bad", expected: "x" }] }), /unsupported assertion/);

  const ok = evaluation.assertCase({ content: "status ready", expectedOutputContains: "ready" });
  assert.equal(ok.passed, true);
  const bad = evaluation.assertCase({ content: "status ready", expectedOutputContains: "missing" });
  assert.equal(bad.passed, false);
  assert.ok(bad.failures.length > 0);

  const results = [
    evaluation.evaluateCase({ content: "ready", history: [], durationMs: 2, totalTokens: 4, totalCostUsd: 0, expectedOutputContains: "ready" }),
    evaluation.evaluateCase({ content: "nope", history: [], durationMs: 4, totalTokens: 6, totalCostUsd: 0, expectedOutputContains: "ready" }),
  ];
  const summary = evaluation.aggregate({ results });
  assert.equal(summary.total, 2);
  assert.equal(summary.passed, 1);
  assert.equal(summary.failed, 1);
  assert.equal(summary.total_tokens, 10);

  const persistence = ish.invoke("persistence.create", { mode: "Memory" }).handle;
  try {
    assert.equal(evaluation.claimRun({ handle: persistence, runId: "run-claim" }).claimed, true);
    assert.throws(() => evaluation.claimRun({ handle: persistence, runId: "run-claim" }), /already in progress/);
    assert.equal(evaluation.releaseRunClaim({ handle: persistence, runId: "run-claim" }), true);
    assert.equal(evaluation.releaseRunClaim({ handle: persistence, runId: "run-claim" }), false);
  } finally {
    ish.invoke("handle.close", { handle: persistence });
  }
}));

test("EventBus.runTool and clearHistory execute Rust tool actions", withClient((ish) => {
  const bus = new EventBus(ish);
  try {
    assert.equal(bus.runTool({ name: "publish_event", arguments: { topic: "ops.done", payload: "{}" } }).text, "Published to ops.done");
    assert.equal(bus.history().length, 1);
    bus.clearHistory();
    assert.deepEqual(bus.history(), []);
  } finally {
    bus.close();
  }
}));

test("MCP notification, response routing, catalog, toolText and serverError are Rust-encoded", withClient((ish) => {
  const notification = ish.mcpClientNotification({ method: "notifications/initialized" });
  assert.equal(notification.jsonrpc, "2.0");
  assert.equal(notification.method, "notifications/initialized");
  assert.equal(notification.id, undefined);

  const routed = ish.mcpClientRouteResponse({ response_json: JSON.stringify({ jsonrpc: "2.0", id: 7, result: { ok: true } }) });
  assert.equal(routed.id, 7);
  assert.deepEqual(routed.result, { ok: true });

  assert.deepEqual(ish.mcpClientCatalog({ result: { tools: [{ name: "a" }, { name: "b" }] }, kind: "tools" }).items.map((t) => t.name), ["a", "b"]);
  assert.equal(ish.mcpClientToolText({ result: { content: [{ type: "text", text: "hello" }] } }).text, "hello");

  const error = ish.mcpServerError({ id: 5, code: -32601, message: "Method not found" });
  assert.equal(error.id, 5);
  assert.equal(error.error.code, -32601);
  assert.equal(error.error.message, "Method not found");
}));

test("PermissionsManager.checkToolCall applies the Rust default mode", withClient((ish) => {
  const denied = new PermissionsManager(ish, { rules: [], defaultMode: "deny" });
  const allowed = new PermissionsManager(ish, { rules: [], defaultMode: "allow" });
  try {
    const no = denied.checkToolCall({ toolName: "read_file", inputPayload: { path: "/tmp/x" } });
    assert.equal(no.allowed, false);
    assert.match(no.reason, /denied by default mode/);
    assert.equal(allowed.checkToolCall({ toolName: "read_file", inputPayload: { path: "/tmp/x" } }).allowed, true);
  } finally {
    denied.close();
    allowed.close();
  }
}));

test("SecretMasker.unmask restores text masked by Rust", withClient((ish) => {
  const masker = new SecretMasker(ish, { knownSecrets: ["hunter2-secret"] });
  try {
    const masked = masker.mask({ text: "password is hunter2-secret" });
    assert.ok(!masked.includes("hunter2-secret"));
    assert.equal(masker.unmaskText({ text: masked }), "password is hunter2-secret");
  } finally {
    masker.close();
  }
}));

test("SkillCatalog.list returns registered skill names and descriptions", withClient((ish) => {
  const catalog = new SkillCatalog(ish);
  try {
    catalog.register({ name: "triage", description: "Triage incidents", content: "Step one" });
    catalog.register({ name: "review", description: "Review code", content: "Step two" });
    const listed = catalog.list();
    assert.equal(listed.length, 2);
    assert.ok(listed.some(([name, description]) => name === "triage" && description === "Triage incidents"));
    assert.ok(listed.some(([name]) => name === "review"));
  } finally {
    catalog.close();
  }
}));

test("RemoteAgent.run posts the prompt to /run through Rust and returns the JSON result", withClient(async (ish) => {
  // Rust performs the HTTP call synchronously, so the server must live in another process.
  const script = `
    const http = require("node:http");
    const server = http.createServer((request, response) => {
      let body = "";
      request.on("data", (chunk) => { body += chunk; });
      request.on("end", () => {
        response.setHeader("content-type", "application/json");
        response.end(JSON.stringify({
          content: "remote answer",
          echo: { method: request.method, url: request.url, auth: request.headers.authorization, body: JSON.parse(body) },
        }));
      });
    });
    server.listen(0, "127.0.0.1", () => console.log(server.address().port));
  `;
  const child = spawn(process.execPath, ["-e", script], { stdio: ["ignore", "pipe", "inherit"] });
  try {
    const port = await new Promise((resolve, reject) => {
      child.once("error", reject);
      child.stdout.once("data", (data) => resolve(Number(String(data).trim())));
    });
    const agent = new RemoteAgent(ish, `http://127.0.0.1:${port}`, "test-key", 5);
    const result = await agent.run({ prompt: "hello remote" });
    assert.equal(result.content, "remote answer");
    assert.deepEqual(result.echo, {
      method: "POST",
      url: "/run",
      auth: "Bearer test-key",
      body: { prompt: "hello remote" },
    });
  } finally {
    child.kill();
  }
}));

test("mcpTransportStartHttp opens a streamable HTTP MCP transport the McpClient facade drives", withClient(async (ish) => {
  // Rust performs the HTTP calls synchronously, so the server must live in another process.
  const script = `
    const http = require("node:http");
    const server = http.createServer((request, response) => {
      let body = "";
      request.on("data", (chunk) => { body += chunk; });
      request.on("end", () => {
        const message = JSON.parse(body);
        if (message.id === undefined) { response.statusCode = 202; response.end(); return; }
        const result = message.method === "initialize"
          ? { protocolVersion: "2025-03-26", capabilities: {}, serverInfo: { name: "s", version: "1" } }
          : { tools: [{ name: "echo", inputSchema: { type: "object" } }] };
        response.setHeader("content-type", "application/json");
        response.end(JSON.stringify({ jsonrpc: "2.0", id: message.id, result }));
      });
    });
    server.listen(0, "127.0.0.1", () => console.log(server.address().port));
  `;
  const child = spawn(process.execPath, ["-e", script], { stdio: ["ignore", "pipe", "inherit"] });
  try {
    const port = await new Promise((resolve, reject) => {
      child.once("error", reject);
      child.stdout.once("data", (data) => resolve(Number(String(data).trim())));
    });
    const { handle } = ish.mcpTransportStartHttp({ url: `http://127.0.0.1:${port}/mcp`, timeout: 5 });
    const mcp = McpClient.fromHandle(ish, handle);
    try {
      assert.deepEqual(mcp.listTools().map((tool) => tool.name), ["echo"]);
    } finally {
      mcp.close();
    }
  } finally {
    child.kill();
  }
}));

test("EventBus delivery failure log starts empty and clears through Rust", withClient((ish) => {
  const bus = new EventBus(ish);
  try {
    bus.publish({ topic: "task.done", payload: { ok: true }, source: "worker" });
    assert.deepEqual(bus.deliveryFailures(), []);
    bus.clearDeliveryFailures();
    assert.deepEqual(bus.deliveryFailures(), []);
  } finally {
    bus.close();
  }
}));

test("IshClient.mcpClientCatalogPage parses paginated MCP catalog pages through Rust", withClient((ish) => {
  const page = ish.mcpClientCatalogPage({
    kind: "tools",
    result: { tools: [{ name: "echo", description: "Echo" }], nextCursor: "cursor-2" },
  });
  assert.deepEqual(page.items, [{ name: "echo", description: "Echo" }]);
  assert.equal(page.next_cursor, "cursor-2");
  const last = ish.mcpClientCatalogPage({
    kind: "prompts",
    result: { prompts: [{ name: "summarize" }] },
  });
  assert.deepEqual(last.items, [{ name: "summarize" }]);
  assert.equal(last.next_cursor, null);
}));
