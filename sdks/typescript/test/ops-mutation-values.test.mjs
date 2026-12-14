import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import {
  A2ARouter,
  AgentsMdMemory,
  BlobTable,
  ContextStore,
  DecisionsClient,
  DurableWorkflow,
  EvaluationClient,
  EventBus,
  IshClient,
  Scratchpad,
  MemoryStore,
  MetricsInterceptor,
  ObjectTable,
  PermissionsManager,
  PersistenceStore,
  SkillCatalog,
} from "../dist/index.js";

function withClient(body) {
  return async () => {
    const ish = new IshClient();
    const directory = mkdtempSync(join(tmpdir(), "ish-ops-mutation-"));
    try {
      await body(ish, directory);
    } finally {
      ish.close();
      rmSync(directory, { recursive: true, force: true });
    }
  };
}

test("A2ARouter.appendMessage returns Rust's appended flag", withClient((ish) => {
  const router = new A2ARouter(ish);
  try {
    router.registerEndpoint("worker", () => "ok");
    const message = router.createMessage("lead", "worker", "query", { q: 1 }, "corr-1");
    assert.equal(router.appendMessage(message), true);
    assert.equal(router.history().length, 1);
  } finally {
    router.close();
  }
}));

test("ContextStore prompt and writeFile forward Rust's strings", withClient((ish, directory) => {
  const store = new ContextStore(ish, { storageDir: directory });
  try {
    store.set({ key: "project", value: "alpha-value" });
    const prompt = store.prompt();
    assert.ok(prompt.includes("project"), prompt);
    assert.ok(prompt.includes("alpha-value"), prompt);
    const { path } = store.writeFile({ filename: "note.txt", content: "hello file" });
    assert.ok(path.endsWith("note.txt"), path);
    assert.equal(readFileSync(path, "utf8"), "hello file");
    assert.equal(store.readFile({ filename: "note.txt" }), "hello file");
  } finally {
    store.close();
  }
}));

test("ObjectTable size and contains reflect Rust's table", withClient((ish) => {
  const table = new ObjectTable(ish);
  try {
    assert.equal(table.len(), 0);
    const reference = table.store({ text: "payload" });
    assert.match(reference, /^\$DATA:[0-9a-f]{64}$/);
    assert.equal(table.len(), 1);
    assert.equal(table.contains({ reference }), true);
    assert.equal(table.contains({ reference: "$DATA:" + "0".repeat(64) }), false);
    assert.equal(table.getString({ reference }), "payload");
    table.clear();
    assert.equal(table.len(), 0);
    assert.equal(table.contains({ reference }), false);
  } finally {
    table.close();
  }
}));

test("BlobTable.clear empties the table in Rust", withClient((ish, directory) => {
  const table = new BlobTable(ish, { directory });
  try {
    const { reference } = table.store({ text: "blob-bytes" });
    assert.equal(table.contains({ reference }), true);
    table.get({ reference });
    assert.equal(table.cacheStats().cached_bytes > 0, true);
    table.clear();
    assert.equal(table.cacheStats().cached_bytes, 0);
  } finally {
    table.close();
  }
}));

test("EvaluationClient.parseJsonl and listRuns return Rust's values", withClient((ish) => {
  const evaluation = new EvaluationClient(ish);
  const cases = evaluation.parseJsonl({ text: '{"input":"first question","expected_output_contains":"first answer"}\n# comment\n{"input":"second question"}\n' });
  assert.equal(cases.length, 2);
  assert.equal(cases[0].input, "first question");
  assert.equal(cases[0].id, evaluation.caseId({ input: "first question" }));
  assert.equal(cases[1].input, "second question");
  assert.equal(cases[1].id, evaluation.caseId({ input: "second question" }));

  const store = new PersistenceStore(ish, { mode: "Memory" });
  try {
    assert.deepEqual(evaluation.listRuns({ handle: store.handle }), []);
    const caseId = evaluation.caseId({ input: "Return the status" });
    const artifact = evaluation.buildSuite({ cases: [
      {
        id: caseId,
        input: "Return the status",
        observed: { content: "status: ready", history: [], duration_ms: 4, total_tokens: 8, total_cost_usd: 0 },
        expected: { expected_output_contains: "ready" },
      },
    ] });
    evaluation.saveRun({ handle: store.handle, runId: "run-listed", artifactJson: JSON.stringify(artifact) });
    const runs = evaluation.listRuns({ handle: store.handle });
    assert.equal(runs.length, 1);
    assert.equal(runs[0].run_id, "run-listed");
    assert.equal(runs[0].input_sha256, artifact.input_sha256);
  } finally {
    store.close();
  }
}));

test("EventBus.publishBatch returns the events Rust published", withClient((ish) => {
  const bus = new EventBus(ish);
  try {
    const events = bus.publishBatch({
      events: [{ topic: "alpha.one", payload: { n: 1 } }, { topic: "alpha.two", payload: { n: 2 } }],
      source: "batch-source",
    });
    assert.equal(events.length, 2);
    assert.equal(events[0].topic, "alpha.one");
    assert.equal(events[1].topic, "alpha.two");
    assert.equal(events[0].source, "batch-source");
    assert.equal(events[0].event_id, "evt_1");
    assert.equal(events[1].event_id, "evt_2");
    assert.equal(typeof events[0].timestamp, "number");
  } finally {
    bus.close();
  }
}));

test("DecisionsClient.decide returns Rust's parsed decision response", withClient(async (ish) => {
  // Rust performs the HTTP call synchronously, so the server must live in another process.
  const script = `
    const http = require("node:http");
    const server = http.createServer((request, response) => {
      let body = "";
      request.on("data", (chunk) => { body += chunk; });
      request.on("end", () => {
        response.setHeader("content-type", "application/json");
        response.end(JSON.stringify({
          answers: [{ name: "is_ok", probability: 0.75, confidence: 0.5 }],
          usage: { input_tokens: 11, output_tokens: 4 },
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
    const result = new DecisionsClient(ish).decide({
      provider: "openai",
      model: "decision-model",
      baseUrl: `http://127.0.0.1:${port}`,
      apiKey: "test",
      retryAttempts: 0,
      input: "is it ok?",
      questions: [{ type: "predicate", name: "is_ok", instructions: "Is it ok?" }],
    });
    assert.equal(result.model, "decision-model");
    assert.equal(result.provider, "openai");
    assert.equal(result.input_tokens, 11);
    assert.equal(result.output_tokens, 4);
    assert.equal(result.answers.length, 1);
    assert.equal(result.answers[0].name, "is_ok");
    assert.equal(result.answers[0].answer, 0.75);
    assert.equal(result.answers[0].confidence, 0.5);
  } finally {
    child.kill();
  }
}));

test("PersistenceStore workflow list and intent update return Rust's values", withClient((ish) => {
  const store = new PersistenceStore(ish, { mode: "Memory" });
  try {
    assert.deepEqual(store.listWorkflows(), []);
    store.saveStep({ workflowId: "wf-listed", stepName: "first", status: "Completed", output: { n: 1 } });
    const workflows = store.listWorkflows();
    assert.equal(workflows.length, 1);
    assert.equal(workflows[0].workflow_id, "wf-listed");

    const now = Date.now() / 1000;
    const intent = {
      intent_id: "intent-seq",
      step_id: "step-1",
      idempotency_key: "key-seq",
      tool_name: "write",
      arguments_json: '{"value":1}',
      capability_tier: "StableIdempotency",
      status: "PendingIntent",
      created_at: now,
      updated_at: now,
    };
    const saved = store.saveIntent({ intent });
    const updated = store.updateIntentStatus({ intentId: "intent-seq", status: "Completed", resultJson: '{"ok":true}' });
    assert.equal(updated, saved + 1);
    assert.equal(store.getIntent({ intentId: "intent-seq" }).status, "Completed");
  } finally {
    store.close();
  }
}));

// The wrappers below discard Rust's acknowledgement ({"registered": true}, {"recorded": true}, ...)
// and return void, so no wrapper-level assertion can observe a mutated ack. These tests still
// prove the observable Rust-side effect of each call.
test("void wrappers drive observable Rust state", withClient((ish) => {
  const skills = new SkillCatalog(ish);
  skills.register({ name: "skill-one", description: "first skill", content: "skill body" });
  assert.equal(skills.get({ name: "missing", filePath: "references/a.md" }), null);
  assert.ok(JSON.stringify(skills.list()).includes("skill-one"));
  skills.close();

  const memory = new MemoryStore(ish);
  memory.store({ key: "k", content: "v" });
  assert.equal(memory.get({ key: "k" }), "v");
  memory.clear();
  assert.equal(memory.get({ key: "k" }) ?? undefined, undefined);
  memory.close();

  const metrics = new MetricsInterceptor(ish);
  metrics.recordCall({ entityType: "tool", durationMs: 5 });
  metrics.recordError();
  metrics.onLifecycle({ request: {} });
  assert.deepEqual(metrics.snapshot(), { calls: { tool: 1 }, errors: 1, total_duration_ms: 5 });
  metrics.close();

  const agents = new AgentsMdMemory(ish, { path: join(mkdtempSync(join(tmpdir(), "ish-agents-md-")), "AGENTS.md") });
  agents.append({ content: "note-body" });
  agents.appendPitfall({ pitfall: "pit", context: "ctx" });
  const content = agents.load();
  assert.ok(content.includes("note-body") && content.includes("pit (ctx)"), content);
  agents.close();

  const scratch = new Scratchpad(ish);
  scratch.set({ key: "k", value: 7 });
  assert.equal(scratch.get({ key: "k" }), 7);
  scratch.close();

  const store = new PersistenceStore(ish, { mode: "Memory" });
  store.startTrace({ traceId: "t1", agentName: "agent", inputPrompt: "prompt", startTime: 1 });
  store.finishTrace({ traceId: "t1", status: "ok", endTime: 9 });
  store.logSpan({ spanId: "s1", traceId: "t1", name: "span", entityType: "tool" });
  store.saveSessionMessage({ sessionId: "sess", role: "user", content: "hello" });
  const traces = store.listTraces();
  assert.equal(traces.length, 1);
  assert.equal(traces[0].trace_id, "t1");
  assert.equal(store.listSpans({ traceId: "t1" })[0].span_id, "s1");
  assert.equal(store.getSessionMessages({ sessionId: "sess" })[0].content, "hello");
  store.close();

  const permissions = new PermissionsManager(ish);
  permissions.close();

  const router = new A2ARouter(ish);
  router.registerEndpoint("w", () => 1);
  assert.equal(router.unregisterEndpoint("w"), true);
  router.close();
}));

test("DurableWorkflow approve and reject act on a pending snapshot", withClient(async (ish) => {
  const store = new PersistenceStore(ish, { mode: "Memory" });
  const workflow = new DurableWorkflow(new IshClient(), "wf-approval", { persistence: store });
  try {
    for (const [stepKey, verdict] of [["approve-me", "approve"], ["reject-me", "reject"]]) {
      const outcome = await workflow.runHostStepAsync({ stepName: stepKey, input: {}, stepKey,
        requiresApproval: true }, async () => ({ ok: true }));
      assert.equal(outcome.status, "pending_approval");
      const pending = workflow.steps().find((step) => step.step_name === stepKey);
      assert.ok(pending?.snapshot_id);
      if (verdict === "approve") workflow.approve({ snapshotId: pending.snapshot_id });
      else workflow.reject({ snapshotId: pending.snapshot_id, feedback: "not allowed" });
    }
  } finally {
    workflow.close();
    store.close();
  }
}));
