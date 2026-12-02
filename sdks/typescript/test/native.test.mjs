import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { createServer } from "node:http";
import { createRequire } from "node:module";
import { connect } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { Readable, Writable } from "node:stream";
import test from "node:test";
import {
  ACPServer,
  A2ARouter,
  AGUIEvent,
  AGUIStream,
  Agent,
  HostSubagent,
  AgentEvaluator,
  AgentHttpServer,
  AgentsMdMemory,
  ApprovalEnvironmentDriftError,
  ApprovalRequiredError,
  ApprovalResumeSupport,
  AsyncDelegationFleet,
  AsyncJobStore,
  BM25Index,
  BlobTable,
  BoundedMailbox,
  ContextCompactor,
  ContextOffloader,
  ContextStore,
  DocumentIndex,
  CycleDetector,
  DataPlanePolicy,
  DataPlanePolicyError,
  DataPlanePolicyViolationError,
  DurableMailbox,
  DurableWorkflow,
  EvaluationClient,
  EventBus,
  GuardrailChecker,
  HttpServerPolicy,
  IshClient,
  LwwScratchpad,
  McpProtocol,
  McpServer,
  McpTransportClient,
  MemoryStore,
  Metrics,
  ModelCascade,
  ObjectTable,
  OTelGenAIInterceptor,
  OTelInterceptor,
  PermissionsManager,
  PersistenceStore,
  workflowCondition,
  Plan,
  ProgressiveContext,
  PromptAssembler,
  RemoteAgent,
  RunnerCheckpointStore,
  Sandbox,
  SecretMasker,
  SecurityClient,
  SkillCatalog,
  SubagentSupport,
  TransactionalSideEffectSupport,
  WorkflowStepApprovalRequiredError,
  acceptsSecretPath,
  buildOtlpSpan,
  captureEnvironmentFingerprint,
  cryptoInfo,
  deriveChildTraceContext,
  fetchPage,
  formatTraceparent,
  generateId,
  markPromptCacheable,
  modelSupportsTemperature,
  parseTraceContext,
  projectOtelValue,
  sha256,
  verifyEnvironmentIntegrity,
  webAgentTools,
} from "../dist/index.js";

test("Workflow condition builders use canonical Rust JSON shapes", () => {
  assert.deepEqual(workflowCondition.all(workflowCondition.gte("score", 1), workflowCondition.not(workflowCondition.exists("error"))), {
    all: [{ op: "gte", path: "score", value: 1 }, { not: { op: "exists", path: "error" } }],
  });
});

test("DurableWorkflow omits default graph policy for Rust to select", () => {
  const ish = new IshClient();
  const workflow = new DurableWorkflow(ish, "rust-graph-defaults")
    .entry("start")
    .addMapStep("map", "map_item", "items", "mapped");
  try {
    const graph = workflow.graphSpec();
    assert.equal("max_concurrency" in graph.nodes[0], false);
    assert.equal("compensate_on_failure" in graph, false);
    workflow.compensateOnFailure(true);
    assert.equal(workflow.graphSpec().compensate_on_failure, true);
  } finally {
    workflow.close();
    ish.close();
  }
});

async function closeMockServer(server) {
  const closed = new Promise((resolve, reject) =>
    server.close((error) => (error ? reject(error) : resolve())),
  );
  server.closeAllConnections();
  await closed;
}

test("Agent.run and Agent.stream share Rust-planned prompt and tool order", async () => {
  const requests = [];
  const server = createServer(async (request, response) => {
    let body = "";
    for await (const chunk of request) body += chunk.toString("utf8");
    const payload = JSON.parse(body);
    requests.push(payload);
    if (payload.stream) {
      response.writeHead(200, { "content-type": "text/event-stream" });
      response.end(
        `data: ${JSON.stringify({ choices: [{ delta: { content: "streamed" } }] })}\n\n` +
          `data: ${JSON.stringify({ choices: [{ delta: {}, finish_reason: "stop" }], usage: { prompt_tokens: 1, completion_tokens: 1 } })}\n\n` +
          "data: [DONE]\n\n",
      );
      return;
    }
    response.writeHead(200, { "content-type": "application/json" });
    response.end(JSON.stringify({
      choices: [{ message: { role: "assistant", content: "completed" } }],
      usage: { prompt_tokens: 1, completion_tokens: 1 },
    }));
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const ish = new IshClient();
  const context = new ContextStore(ish);
  const skillCatalog = new SkillCatalog(ish);
  skillCatalog.register("agent-planner-skill", "Planner fixture", "Use shared Rust skill defaults.");
  let collidedToolCalls = 0;
  const agent = new Agent({
    model: {
      provider: "openai_chat",
      name: "agent-request-planner-test",
      api_key: "test",
      base_url: `http://127.0.0.1:${server.address().port}/v1`,
      retry_attempts: 0,
    },
    instructions: "Use the shared context when relevant.",
    context,
    context_keys: ["project"],
    skill_catalog: skillCatalog,
    tools: [
      {
        name: "blackboard",
        description: "This collides with the Rust context tool.",
        parameters: { type: "object", properties: {} },
        execute: () => {
          collidedToolCalls += 1;
          return "wrong callback";
        },
      },
      {
        name: "user_lookup",
        description: "Look up a value.",
        parameters: { type: "object", properties: {} },
        execute: () => "lookup result",
      },
    ],
    subagents: [new HostSubagent({
      name: "reviewer",
      description: "Reviews the requested work.",
      execute: async () => "reviewed",
    })],
    max_turns: 1,
  });
  try {
    context.set("project", "shared project context");
    const result = await agent.run("Answer briefly.");
    assert.equal(result.content, "completed");
    const streamed = [];
    for await (const event of agent.stream("Answer briefly.")) streamed.push(event);
    assert.ok(streamed.length > 0);
    assert.equal(requests.length, 2);
    const firstNames = requests[0].tools.map((tool) => tool.function.name);
    const secondNames = requests[1].tools.map((tool) => tool.function.name);
    assert.deepEqual(secondNames, firstNames);
    assert.ok(firstNames.includes("task"));
    assert.ok(firstNames.includes("user_lookup"));
    assert.equal(
      requests[0].tools.find((tool) => tool.function.name === "blackboard").function.description,
      "Progressively search, inspect, compare, read, project, and update shared blackboard data.",
    );
    assert.equal(
      requests[0].messages.find((message) => message.role === "system").content,
      requests[1].messages.find((message) => message.role === "system").content,
    );
    assert.match(
      requests[0].messages.find((message) => message.role === "system").content,
      /reviewer/,
    );
    assert.match(
      requests[0].messages.find((message) => message.role === "system").content,
      /shared project context/,
    );
    assert.match(
      requests[0].messages.find((message) => message.role === "system").content,
      /agent-planner-skill/,
    );
    assert.equal(collidedToolCalls, 0);
  } finally {
    agent.close();
    context.close();
    skillCatalog.close();
    ish.close();
    await closeMockServer(server);
  }
});

test("GenAI lifecycle spans and preset auth are shared through Rust operations", () => {
  const ish = new IshClient();
  try {
    const interceptor = new OTelGenAIInterceptor(ish, {
      preset: "langfuse",
      endpoint: "http://localhost:3000/api/public/otel/v1/traces",
      apiKey: "public",
      secretKey: "secret",
      exportToMemory: true,
      traceExportData: "full",
    });
    assert.equal(
      interceptor.endpoint,
      "http://localhost:3000/api/public/otel/v1/traces",
    );
    assert.equal(
      interceptor.headers.Authorization,
      "Basic cHVibGljOnNlY3JldA==",
    );
    interceptor.onLifecycle({
      event: "after_model",
      context: {
        trace_id: "0123456789abcdef0123456789abcdef",
        span_id: "0123456789abcdef",
        parent_span_id: null,
        entity_type: "model",
        entity_name: "model-x",
        input_payload: [{ role: "user", content: "hello" }],
        output_payload: { content: "world" },
        error: null,
        duration_ms: 2,
        metadata: { prompt_tokens: 4, completion_tokens: 2 },
      },
    });
    assert.equal(interceptor.exportedSpans.length, 1);
    const attrs = Object.fromEntries(
      interceptor.exportedSpans[0].attributes.map(({ key, value }) => [
        key,
        value,
      ]),
    );
    assert.equal(attrs["gen_ai.system"].stringValue, "ish");
    assert.equal(attrs["gen_ai.usage.prompt_tokens"].intValue, "4");
  } finally {
    ish.close();
  }
});

test("OTel HTTP export aborts after the shared five-second timeout", async () => {
  const ish = new IshClient();
  const server = createServer((_request, response) => {
    response.on("close", () => markExportClosed());
  });
  let markExportClosed;
  const exportClosed = new Promise((resolve) => {
    markExportClosed = resolve;
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const startedAt = Date.now();
  try {
    const interceptor = new OTelInterceptor(ish, {
      endpoint: `http://127.0.0.1:${server.address().port}/v1/traces`,
    });
    interceptor.onLifecycle({
      event: "after_model",
      context: {
        trace_id: "0123456789abcdef0123456789abcdef",
        span_id: "0123456789abcdef",
        entity_type: "model",
        entity_name: "model-x",
      },
    });
    await exportClosed;
    const elapsed = Date.now() - startedAt;
    assert.ok(elapsed >= 4_500 && elapsed < 7_000, `elapsed ${elapsed} ms`);
  } finally {
    ish.close();
    await closeMockServer(server);
  }
});

test("TypeScript leaves OTel and secret-masker defaults to Rust", () => {
  const calls = [];
  const client = {
    invoke(operation, payload) {
      calls.push({ operation, payload });
      if (operation === "security.masker.create") return { handle: "masker-test" };
      if (operation === "otel.exporter.create") {
        return { handle: "exporter-test", endpoint: "http://localhost:4318/v1/traces", headers: {} };
      }
      return {};
    },
  };
  new SecretMasker(client, ["secret"]);
  new OTelInterceptor(client);
  buildOtlpSpan(client, { traceId: "trace-test", spanId: "span-test" });
  assert.deepEqual(calls[0], {
    operation: "security.masker.create",
    payload: { known_secrets: ["secret"] },
  });
  assert.deepEqual(calls[1], { operation: "otel.exporter.create", payload: {} });
  assert.deepEqual(calls[2], {
    operation: "otel.build_span",
    payload: { trace_id: "trace-test", span_id: "span-test" },
  });
});

test("typed crypto helpers use the shared Rust operations", () => {
  const ish = new IshClient();
  try {
    assert.equal(
      sha256(ish, "hello"),
      "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824",
    );
    assert.equal(typeof cryptoInfo(ish).backend, "string");
  } finally {
    ish.close();
  }
});

test("IshClient exposes the shared ABI schema and validator as typed methods", () => {
  const ish = new IshClient();
  try {
    assert.equal(ish.schema("crypto.sha256").operation, "crypto.sha256");
    assert.equal(ish.validate("crypto.sha256", { text: "hello" }).valid, true);
    const invalid = ish.validate("crypto.sha256", { text: 1 });
    assert.equal(invalid.schema_available, true);
    assert.equal(invalid.valid, false);
    assert.ok(invalid.errors.length > 0);
    assert.equal(
      ish.validate("context.delete", {
        handle: "context-handle",
        key: "entry",
        expected_rev: 1,
      }).valid,
      true,
    );
    assert.equal(
      ish.validate("context.delete", {
        handle: "context-handle",
        key: "entry",
        expected_rev: 0,
      }).valid,
      false,
    );
    assert.equal(
      ish.validate("context.set", {
        handle: "context-handle",
        key: "entry",
        value: "value",
        expected_rev: 0,
      }).valid,
      true,
    );
    assert.equal(
      ish.validate("context.set", {
        handle: "context-handle",
        key: "entry",
        value: "value",
        expected_rev: -1,
      }).valid,
      false,
    );
  } finally {
    ish.close();
  }
});

test("IshClient cancellation handles are registered with the shared Rust runner", () => {
  const ish = new IshClient();
  const token = ish.createCancellationToken();
  try {
    assert.equal(typeof token, "bigint");
    assert.doesNotThrow(() => ish.cancel(token));
  } finally {
    ish.freeCancellationToken(token);
    ish.close();
  }
});

test("IshClient policy callbacks share operation and agent handle state", async () => {
  const ish = new IshClient();
  const context = new ContextStore(ish);
  context.set("found", "retrieved");
  context.set(
    "[CUSTOM_REDACTION]",
    "sanitized value reached the Rust-backed tool",
  );
  const serverScript = `
    const http = require('node:http');
    let calls = 0;
    const server = http.createServer((req, res) => {
      let body = '';
      req.on('data', (chunk) => body += chunk.toString('utf8'));
      req.on('end', () => {
        calls += 1;
        const request = JSON.parse(body);
        const toolCall = { id: 'policy-call', type: 'function', function: { name: 'lookup', arguments: '{"key":"$SOURCE_DATA:source_key"}' } };
        if (request.stream) {
          const events = calls % 2 === 1
            ? [
                { choices: [{ delta: { tool_calls: [{ index: 0, ...toolCall }] } }] },
                { choices: [{ delta: {}, finish_reason: 'tool_calls' }], usage: { prompt_tokens: 1, completion_tokens: 1 } },
              ]
            : [
                { choices: [{ delta: { content: 'policy accepted' } }] },
                { choices: [{ delta: {}, finish_reason: 'stop' }], usage: { prompt_tokens: 1, completion_tokens: 1 } },
              ];
          res.writeHead(200, { 'content-type': 'text/event-stream' });
          res.end(events.map((event) => 'data: ' + JSON.stringify(event) + '\\n\\n').join('') + 'data: [DONE]\\n\\n');
          return;
        }
        const message = calls === 1
          ? { role: 'assistant', content: null, tool_calls: [toolCall] }
          : { role: 'assistant', content: 'policy accepted' };
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ choices: [{ message }], usage: { prompt_tokens: 1, completion_tokens: 1 } }));
      });
    });
    server.listen(0, '127.0.0.1', () => process.stdout.write(String(server.address().port) + '\\n'));
  `;
  const endpoint = spawn(process.execPath, ["-e", serverScript], {
    stdio: ["ignore", "pipe", "inherit"],
  });
  const port = await new Promise((resolve, reject) => {
    let output = "";
    endpoint.once("error", reject);
    endpoint.stdout.on("data", (chunk) => {
      output += chunk.toString();
      const parsed = Number(output.trim());
      if (parsed > 0) resolve(parsed);
    });
  });
  try {
    const policyRequests = [];
    const request = {
      agent_name: "policy-ts-agent",
      model: {
        provider: "openai_chat",
        name: "policy-test-model",
        api_key: "test",
        base_url: `http://127.0.0.1:${port}/v1`,
        retry_attempts: 0,
      },
      initial_source_data: { source_key: "found" },
      tools: [
        {
          name: "lookup",
          operation: "context.get",
          description: "Read context by key",
          base_payload: { handle: context.handle },
          parameters: {
            type: "object",
            properties: { key: { type: "string" } },
            required: ["key"],
          },
        },
      ],
      system_prompt: "Use the lookup tool when asked.",
      user_prompt: "Look up the source value.",
    };
    const onPolicy = (request) => {
      policyRequests.push(request);
      if (request.action === "sanitize") {
        return { allowed: true, sanitized_payload: "[CUSTOM_REDACTION]" };
      }
      return (
        request.source_tool === "source_key" && request.target_tool === "lookup"
      );
    };
    const result = ish.runWithPolicy(request, onPolicy);
    assert.equal(result.content, "policy accepted");
    assert.match(
      JSON.stringify(result.history),
      /sanitized value reached the Rust-backed tool/,
    );
    const events = [];
    const streamed = ish.streamWithPolicy(
      request,
      (event) => events.push(event),
      onPolicy,
    );
    assert.equal(streamed.content, "policy accepted");
    assert.ok(events.length > 0);
    assert.ok(
      events.every(
        (event) => typeof event.event_type === "string" && "data" in event,
      ),
    );
    assert.ok(events.every((event) => !("type" in event)));
    const token = ish.createCancellationToken();
    try {
      const cancelable = ish.streamWithPolicyCancelable(
        request,
        () => {},
        onPolicy,
        token,
      );
      assert.equal(cancelable.content, "policy accepted");
    } finally {
      ish.freeCancellationToken(token);
    }
    assert.ok(policyRequests.length >= 3);
    assert.ok(
      policyRequests.every(
        (entry) =>
          entry.source_tool === "source_key" && entry.target_tool === "lookup",
      ),
    );
    assert.ok(
      policyRequests.some(
        (entry) => entry.action === "sanitize" && entry.payload === "found",
      ),
    );
  } finally {
    context.close();
    ish.close();
    endpoint.kill();
  }
});

test("RunnerCheckpointStore reads Rust checkpoint state and rejects missing reconciliation", () => {
  const ish = new IshClient();
  const directory = mkdtempSync(join(tmpdir(), "ish-checkpoint-store-"));
  const store = new RunnerCheckpointStore(
    ish,
    join(directory, "checkpoint.db"),
  );
  try {
    assert.equal(store.get("not-created"), undefined);
    assert.throws(
      () => store.reconcile("not-created", 1, 0, { checkpoint_version: 1 }),
      /does not exist/,
    );
    store.flush();
  } finally {
    store.close();
    ish.close();
    rmSync(directory, { recursive: true, force: true });
  }
});

test("PersistenceStore exposes shared Rust trace, span, session, and step records", () => {
  const ish = new IshClient();
  const store = new PersistenceStore(ish);
  try {
    store.awaitDurableAck(0, 10);
    assert.equal(store.ringBufferStats().buffered, 0);
    store.startTrace("typed-persistence-trace", "agent", "prompt", 1);
    store.logSpan({
      spanId: "typed-span",
      traceId: "typed-persistence-trace",
      name: "tool",
      entityType: "tool",
      output: { ok: true },
      durationMs: 2,
    });
    store.finishTrace("typed-persistence-trace", "completed", 3);
    assert.equal(
      store
        .listTraces()
        .some((trace) => trace.trace_id === "typed-persistence-trace"),
      true,
    );
    assert.equal(store.listSpans("typed-persistence-trace").length, 1);
    store.saveSessionMessage("typed-session", "user", "hello");
    assert.equal(store.getSessionMessages("typed-session").length, 1);
    const snapshotId = store.saveStep({
      workflowId: "typed-workflow",
      stepName: "step",
      input: { a: 1 },
      output: { b: 2 },
    });
    assert.equal(store.getStep(snapshotId).workflow_id, "typed-workflow");
    assert.equal(store.getWorkflowSteps("typed-workflow").length, 1);
    store.saveSnapshot("typed-snapshot", { status: "pending" }, 1);
    const snapshot = store.getSnapshot("typed-snapshot");
    assert.equal(snapshot.payload.status, "pending");
    assert.equal(
      store.claimResume("typed-snapshot", snapshot.revision, "typed-owner"),
      true,
    );
    const saved = store.saveSnapshotClaimed(
      "typed-snapshot",
      snapshot.revision,
      "typed-owner",
      { status: "resumed" },
      2,
    );
    assert.equal(saved.saved, true);
    assert.equal(saved.revision, snapshot.revision + 1);
    assert.equal(
      store.finishResume("typed-snapshot", "typed-owner", "completed"),
      true,
    );
    assert.equal(store.getResumeClaim("typed-snapshot").status, "completed");
    const now = Date.now() / 1000;
    const intent = {
      intent_id: "typed-intent",
      step_id: "step-1",
      idempotency_key: "key-1",
      tool_name: "write",
      arguments_json: '{"value":1}',
      capability_tier: "StableIdempotency",
      status: "PendingIntent",
      created_at: now,
      updated_at: now,
    };
    store.saveIntent(intent);
    assert.equal(store.getIntent("typed-intent").status, "PendingIntent");
    assert.equal(
      store.getIntentByIdempotencyKey("key-1").intent_id,
      "typed-intent",
    );
    store.updateIntentStatus("typed-intent", "Completed", '{"ok":true}');
    assert.equal(store.getIntent("typed-intent").result_json, '{"ok":true}');
    store.flush();
  } finally {
    store.close();
    ish.close();
  }
});

test("PersistenceStore.fromConnector routes records through Rust to host storage", () => {
  const ish = new IshClient();
  const records = new Map();
  const key = (collection, id) => `${collection}/${id}`;
  const connector = {
    get: (collection, id) => records.get(key(collection, id)) ?? null,
    put: (collection, id, record) => { records.set(key(collection, id), record); },
    putIf: (collection, id, record, revision) => {
      const k = key(collection, id);
      const prior = records.get(k);
      if (revision === undefined ? prior !== undefined : prior?.revision !== revision) return false;
      records.set(k, record);
      return true;
    },
    query: (collection, filters) => [...records.entries()]
      .filter(([id, row]) => id.startsWith(`${collection}/`) && Object.entries(filters).every(([field, value]) => row[field] === value))
      .map(([, row]) => row),
    delete: (collection, id) => records.delete(key(collection, id)),
  };
  const store = PersistenceStore.fromConnector(ish, connector);
  try {
    store.startTrace("ts-connector-trace", "agent", "hello", 1);
    assert.equal(store.listTraces().some((trace) => trace.trace_id === "ts-connector-trace"), true);
    assert.equal(records.has("traces/ts-connector-trace"), true);
  } finally {
    store.close();
    ish.close();
  }
});

test("DurableWorkflow dispatches callbacks while Rust owns routing and connector persistence", async () => {
  const ish = new IshClient();
  const records = new Map();
  const connector = {
    get: (collection, id) => records.get(`${collection}/${id}`) ?? null,
    put: (collection, id, record) => { records.set(`${collection}/${id}`, record); },
    putIf: (collection, id, record, revision) => {
      const key = `${collection}/${id}`; const current = records.get(key);
      if (revision === undefined ? current !== undefined : current?.revision !== revision) return false;
      records.set(key, record); return true;
    },
    query: (collection, filters) => [...records.entries()]
      .filter(([key, row]) => key.startsWith(`${collection}/`) && Object.entries(filters).every(([field, value]) => row[field] === value))
      .map(([, row]) => row),
    delete: (collection, id) => records.delete(`${collection}/${id}`),
  };
  const store = PersistenceStore.fromConnector(ish, connector, { mode: "Memory" });
  try {
    const graph = new DurableWorkflow(ish, "ts-graph-test", store).entry("start")
      .addNode("start", "echo").addEdge("start", "END");
    assert.equal(graph.validate().valid, true);
    const result = await graph.run({ value: 42 }, async (name, input) => {
      assert.equal(name, "echo");
      return input;
    });
    assert.equal(result.state.value, 42);
    assert.ok(records.size > 0);
  } finally { store.close(); ish.close(); }
});

test("connector-backed DurableWorkflow dispatches handle operations and async map callbacks safely", async () => {
  const ish = new IshClient();
  const records = new Map();
  const key = (collection, id) => `${collection}/${id}`;
  const connector = {
    get: async (collection, id) => { await new Promise((resolve) => setTimeout(resolve, 1)); return records.get(key(collection, id)) ?? null; },
    put: async (collection, id, record) => { await new Promise((resolve) => setTimeout(resolve, 1)); records.set(key(collection, id), record); },
    putIf: async (collection, id, record, revision) => {
      await new Promise((resolve) => setTimeout(resolve, 1));
      const k = key(collection, id); const prior = records.get(k);
      if (revision === undefined ? prior !== undefined : prior?.revision !== revision) return false;
      records.set(k, record); return true;
    },
    query: async (collection, filters) => {
      await new Promise((resolve) => setTimeout(resolve, 1));
      return [...records.entries()].filter(([id, row]) => id.startsWith(`${collection}/`) &&
        Object.entries(filters).every(([field, value]) => row[field] === value)).map(([, row]) => row);
    },
    delete: async (collection, id) => { await new Promise((resolve) => setTimeout(resolve, 1)); return records.delete(key(collection, id)); },
  };
  const store = PersistenceStore.fromConnector(ish, connector, { mode: "Memory" });
  const workflow = new DurableWorkflow(ish, "ts-async-connector-map", store).entry("start")
    .addStep("start", async () => ({ items: [0, 1, 2, 3, 4, 5, 6, 7] }))
    .addMapStep("map", async (input) => {
      await new Promise((resolve) => setTimeout(resolve, 3));
      return input.item * 2;
    }, "items", "mapped", 4)
    .addEdge("start", "map").addEdge("map", "END");
  try {
    const result = await workflow.run({});
    assert.deepEqual(result.state.mapped, [0, 2, 4, 6, 8, 10, 12, 14]);
    assert.ok(records.size > 0, "async StorageConnector methods should be exercised during mapped persistence");
  } finally { workflow.close(); store.close(); ish.close(); }
});

test("connector-backed DurableWorkflow routes runHostStep approval and executionClaims through IshClient", async () => {
  const ish = new IshClient();
  const records = new Map();
  const connector = {
    get: (collection, id) => records.get(`${collection}/${id}`) ?? null,
    put: (collection, id, record) => { records.set(`${collection}/${id}`, record); },
    putIf: (collection, id, record, revision) => {
      const key = `${collection}/${id}`; const prior = records.get(key);
      if (revision === undefined ? prior !== undefined : prior?.revision !== revision) return false;
      records.set(key, record); return true;
    },
    query: (collection, filters) => [...records.entries()].filter(([id, row]) => id.startsWith(`${collection}/`) &&
      Object.entries(filters).every(([field, value]) => row[field] === value)).map(([, row]) => row),
    delete: (collection, id) => records.delete(`${collection}/${id}`),
  };
  const store = PersistenceStore.fromConnector(ish, connector, { mode: "Memory" });
  const workflow = new DurableWorkflow(ish, "ts-connector-approval", store);
  const options = { stepKey: "approve-me", requiresApproval: true };
  try {
    await assert.rejects(workflow.runHostStep("review", {}, async () => ({ ok: true }), options),
      (error) => error instanceof WorkflowStepApprovalRequiredError);
    const pending = workflow.steps().find((step) => step.step_name === "review");
    assert.ok(pending?.snapshot_id);
    workflow.approve(pending.snapshot_id);
    assert.ok(Array.isArray(workflow.executionClaims()));
    assert.deepEqual(await workflow.runHostStep("review", {}, async () => ({ ok: true }), options), { ok: true });
  } finally { workflow.close(); store.close(); ish.close(); }
});

test("StorageConnector preserves exact wide integer limits and rejects unsafe JavaScript numbers", () => {
  const ish = new IshClient();
  const records = new Map();
  let observedLimit;
  const connector = {
    get: (_collection, id) => records.get(id) ?? null,
    put: (_collection, id, value) => records.set(id, value),
    putIf: (_collection, id, value, revision) => {
      const current = records.get(id);
      if (revision === undefined ? current !== undefined : current?.revision !== revision) return false;
      records.set(id, value); return true;
    },
    query: (_collection, _filters, _order, _descending, limit) => { observedLimit = limit; return []; },
    delete: (_collection, id) => records.delete(id),
  };
  const store = PersistenceStore.fromConnector(ish, connector, { mode: "Memory" });
  try {
    store.listTraces(9007199254740993n);
    assert.equal(observedLimit, 10000, "Rust applies its documented trace query cap after receiving the exact limit");
    assert.throws(
      () => ish.invoke("persistence.trace.list", { handle: "missing-wide-limit", limit: 9007199254740993n }),
      /Invalid persistence handle/,
      "Rust should accept the exact integer and fail only when it looks up the missing handle",
    );
    assert.throws(() => store.listTraces(Number.MAX_SAFE_INTEGER + 1), /safe integer/);
  } finally { store.close(); ish.close(); }
});

test("StorageConnector rejects large integer parsing when reviver source is unavailable", () => {
  const ish = new IshClient();
  const records = new Map([
    ["snapshots/snapshot-wide", {
      snapshot_id: "snapshot-wide",
      payload_json: "old",
      updated_at: 1,
      revision: 9007199254740993n,
    }],
  ]);
  const connector = {
    get: (collection, id) => records.get(`${collection}/${id}`) ?? null,
    put: (collection, id, record) => { records.set(`${collection}/${id}`, record); },
    putIf: (collection, id, record, revision) => {
      const key = `${collection}/${id}`;
      const current = records.get(key);
      if (current?.revision !== revision) return false;
      records.set(key, record);
      return true;
    },
    query: () => [],
    delete: (collection, id) => records.delete(`${collection}/${id}`),
  };
  const store = PersistenceStore.fromConnector(ish, connector, { mode: "Memory" });
  const originalParse = JSON.parse;
  try {
    // Simulate Node versions whose reviver receives no source-text context.
    JSON.parse = function (text, reviver) {
      if (!reviver) return originalParse(text);
      return originalParse(text, function (key, value) {
        return reviver.call(this, key, value);
      });
    };
    assert.throws(
      () => store.saveSnapshot("snapshot-wide", "new", 2),
      /cannot losslessly parse large StorageConnector integers/,
    );
  } finally {
    JSON.parse = originalParse;
    store.close();
    ish.close();
  }
});

test("DurableWorkflow runs ordered map and parallel reducers through a bounded conditional loop", async () => {
  const ish = new IshClient();
  const records = new Map();
  const connector = {
    get: (collection, id) => records.get(`${collection}/${id}`) ?? null,
    put: (collection, id, record) => { records.set(`${collection}/${id}`, record); },
    putIf: (collection, id, record, revision) => {
      const key = `${collection}/${id}`;
      const current = records.get(key);
      if (revision === undefined ? current !== undefined : current?.revision !== revision) return false;
      records.set(key, record); return true;
    },
    query: (collection, filters) => [...records.entries()]
      .filter(([key, row]) => key.startsWith(`${collection}/`) && Object.entries(filters).every(([field, value]) => row[field] === value))
      .map(([, row]) => row),
    delete: (collection, id) => records.delete(`${collection}/${id}`),
  };
  const store = PersistenceStore.fromConnector(ish, connector, { mode: "Memory" });
  const calls = [];
  let activeMap = 0;
  let maxActiveMap = 0;
  try {
    const graph = new DurableWorkflow(ish, "ts-graph-fanout-loop", store).entry("start")
      .addNode("start", "noop")
      .addMapNode("map", "map_item", "items", "mapped", 2)
      .addNode("fork", "noop")
      .addNode("branch_a", "branch_a")
      .addNode("branch_b", "branch_b")
      .addJoinNode("join", "noop")
      .addNode("draft", "draft")
      .addNode("verify", "noop")
      .addEdge("start", "map").addEdge("map", "fork")
      .addParallelEdges("fork", "branch_a", "branch_b")
      .addEdge("branch_a", "join").addEdge("branch_b", "join").addEdge("join", "draft")
      .addEdge("draft", "verify")
      .addConditionalEdges("verify", [{ when: { all: [
        { op: "lt", path: "score", value: 0.8 },
        { op: "gte", path: "score", value: 0 },
      ] }, to: "draft" }], "END")
      .setReducer("ordered", "append").setReducer("sum", "sum").withMaxSteps(24);
    const result = await graph.run({ items: ["first", "second", "third"], score: 0 }, async (name, input) => {
      calls.push(name);
      if (name === "map_item") {
        activeMap += 1;
        maxActiveMap = Math.max(maxActiveMap, activeMap);
        try {
          await new Promise((resolve) => setTimeout(resolve, input.index === 0 ? 4 : 2));
          return input.item;
        } finally { activeMap -= 1; }
      }
      if (name === "branch_a") {
        await new Promise((resolve) => setTimeout(resolve, 2));
        return { ordered: ["a"], sum: 1 };
      }
      if (name === "branch_b") return { ordered: ["b"], sum: 2 };
      if (name === "draft") return { score: (input.score ?? 0) + 0.4 };
      return {};
    });
    assert.equal(result.status, "completed");
    assert.deepEqual(result.state.mapped, ["first", "second", "third"]);
    assert.deepEqual(result.state.ordered, ["a", "b"]);
    assert.equal(result.state.sum, 3);
    assert.equal(result.state.score, 0.8);
    assert.equal(calls.filter((name) => name === "map_item").length, 3);
    assert.equal(maxActiveMap, 2);
    assert.equal(calls.filter((name) => name === "branch_a").length, 1);
    assert.equal(calls.filter((name) => name === "branch_b").length, 1);
    assert.equal(calls.filter((name) => name === "draft").length, 2);
  } finally { store.close(); ish.close(); }
});

test("StorageConnector Promise methods are dispatched from an async Agent run", async () => {
  const ish = new IshClient();
  const records = new Map();
  const key = (collection, id) => `${collection}/${id}`;
  const connector = {
    get: async (collection, id) => records.get(key(collection, id)) ?? null,
    put: async (collection, id, record) => { records.set(key(collection, id), record); },
    putIf: async (collection, id, record, revision) => {
      const k = key(collection, id);
      const prior = records.get(k);
      if (revision === undefined ? prior !== undefined : prior?.revision !== revision) return false;
      records.set(k, record);
      return true;
    },
    query: async (collection, filters) => [...records.entries()]
      .filter(([id, row]) => id.startsWith(`${collection}/`) && Object.entries(filters).every(([field, value]) => row[field] === value))
      .map(([, row]) => row),
    delete: async (collection, id) => records.delete(key(collection, id)),
  };
  const persistence = PersistenceStore.fromConnector(ish, connector, { mode: "Memory" });
  const server = createServer(async (_request, response) => {
    response.writeHead(200, { "content-type": "application/json" });
    response.end(JSON.stringify({
      choices: [{ message: { role: "assistant", content: "connector-backed" } }],
      usage: { prompt_tokens: 1, completion_tokens: 1 },
    }));
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  let agent;
  try {
    agent = new Agent({
      model: {
        provider: "openai_chat", name: "async-storage-connector-test", api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`, retry_attempts: 0,
      },
      persistence_handle: persistence.handle,
    });
    const result = await agent.run("Persist asynchronously.");
    assert.equal(result.content, "connector-backed");
    assert.equal([...records.keys()].some((id) => id.startsWith("traces/")), true);
    assert.equal([...records.keys()].some((id) => id.startsWith("spans/")), true);
  } finally {
    agent?.close();
    persistence.close();
    ish.close();
    await closeMockServer(server);
  }
});

test("PersistenceStore mode defaults and path validation come from Rust", () => {
  const ish = new IshClient();
  const first = new PersistenceStore(ish, { path: ":memory:" });
  const second = new PersistenceStore(ish, { path: ":memory:" });
  try {
    first.startTrace("memory-sentinel-trace", "agent", "prompt", 1);
    assert.equal(
      first
        .listTraces()
        .some((trace) => trace.trace_id === "memory-sentinel-trace"),
      true,
    );
    assert.equal(
      second
        .listTraces()
        .some((trace) => trace.trace_id === "memory-sentinel-trace"),
      false,
    );
    assert.throws(
      () => new PersistenceStore(ish, { mode: "DiskSync" }),
      /requires path/,
    );
  } finally {
    first.close();
    second.close();
    ish.close();
  }
});

test("shared Rust environment and secret-path utilities are exposed", () => {
  const ish = new IshClient();
  const directory = mkdtempSync(join(tmpdir(), "ish-env-fingerprint-"));
  const path = join(directory, "source.txt");
  try {
    writeFileSync(path, "before");
    const fingerprint = captureEnvironmentFingerprint(ish, directory);
    assert.ok(fingerprint.file_hashes["source.txt"]);
    writeFileSync(path, "after");
    assert.ok(
      verifyEnvironmentIntegrity(ish, fingerprint, directory)["source.txt"],
    );
    const schema = {
      type: "object",
      properties: {
        account: {
          type: "object",
          properties: {
            token: { type: "string", "x-ish-secret-input": true },
          },
        },
      },
    };
    assert.equal(acceptsSecretPath(ish, [], schema, "account.token"), true);
    assert.equal(acceptsSecretPath(ish, [], schema, "account.public"), false);
    const trace = parseTraceContext(
      ish,
      "00-0123456789abcdef0123456789abcdef-0123456789abcdef-01",
    );
    assert.equal(
      formatTraceparent(ish, trace.traceparent.trace_id, "abcdef0123456789"),
      "00-0123456789abcdef0123456789abcdef-abcdef0123456789-01",
    );
    assert.equal(
      trace.traceparent.trace_id,
      "0123456789abcdef0123456789abcdef",
    );
    assert.equal(
      deriveChildTraceContext(
        ish,
        "00-0123456789abcdef0123456789abcdef-0123456789abcdef-01",
        "abcdef0123456789",
      ).traceparent.parent_id,
      "abcdef0123456789",
    );
    assert.equal(
      typeof projectOtelValue(ish, { email: "person@example.test" }),
      "object",
    );
    assert.equal(
      buildOtlpSpan(ish, {
        traceId: "0123456789abcdef0123456789abcdef",
        spanId: "0123456789abcdef",
        nowNs: 1_700_000_000_000_000_000,
      }).traceId,
      "0123456789abcdef0123456789abcdef",
    );
    assert.match(generateId(ish, "sdk_", 12), /^sdk_[0-9a-f]{12}$/);
    assert.equal(modelSupportsTemperature(ish, "gpt-4.1"), true);
  } finally {
    ish.close();
    rmSync(directory, { recursive: true, force: true });
  }
});

test("ApprovalResumeSupport delegates planning, claimed progress, and finish to Rust", () => {
  const ish = new IshClient();
  try {
    const { handle } = ish.invoke("persistence.create", { mode: "Memory" });
    const snapshot = {
      snapshot_id: "snap_ts_resume",
      trace_id: "tr_ts_resume",
      status: "pending_approval",
      step_index: 0,
      history_json: "[]",
      pending_actions_json: JSON.stringify([
        { id: "call-1", name: "write", arguments: {} },
      ]),
    };
    ish.invoke("persistence.snapshot.save", {
      handle,
      snapshot_id: snapshot.snapshot_id,
      payload: snapshot,
    });
    const resume = new ApprovalResumeSupport(ish, handle);
    const session = resume.begin(snapshot.snapshot_id);
    assert.equal(
      session.plan.actions[0].intent_id,
      "approval:snap_ts_resume:call-1",
    );
    resume.saveProgress(session, session.plan.history);
    assert.equal(session.revision, 2);
    assert.equal(session.snapshot.status, "resumed");
    assert.equal(
      JSON.parse(session.snapshot.history_json).length,
      session.plan.history.length,
    );
    assert.deepEqual(
      session.snapshot,
      ish.invoke("persistence.snapshot.get", {
        handle,
        snapshot_id: snapshot.snapshot_id,
      }).payload,
    );
    resume.finish(session);
    assert.equal(
      ish.invoke("persistence.snapshot.get_resume_claim", {
        handle,
        snapshot_id: snapshot.snapshot_id,
      }).claim.status,
      "completed",
    );
  } finally {
    ish.close();
  }
});

test("ApprovalResumeSupport runs the shared resume lifecycle around host callbacks", async () => {
  const ish = new IshClient();
  try {
    const operations = [];
    const invoke = ish.invoke.bind(ish);
    ish.invoke = (operation, payload) => {
      operations.push(operation);
      return invoke(operation, payload);
    };
    const { handle } = ish.invoke("persistence.create", { mode: "Memory" });
    const snapshotId = "snap_ts_resume_lifecycle";
    ish.invoke("persistence.snapshot.save", {
      handle,
      snapshot_id: snapshotId,
      payload: {
        snapshot_id: snapshotId,
        trace_id: "tr_ts_resume_lifecycle",
        status: "pending_approval",
        step_index: 4,
        history_json: "[]",
        pending_actions_json: JSON.stringify([
          { id: "call-2", name: "write", arguments: { key: "x" } },
        ]),
      },
    });
    const support = new ApprovalResumeSupport(ish, handle);
    const result = await support.resume(snapshotId, {
      executeAction: async (action) => {
        assert.equal(action.idempotency_key, `approval:${snapshotId}:call-2`);
        return "written";
      },
      continueRun: async (context) => {
        assert.equal(context.history.at(-1).content, "written");
        assert.equal(context.snapshot.step_index, 5);
        return "continued";
      },
    });
    assert.equal(result, "continued");
    assert.equal(operations.includes("approval.resume.history"), true);
    assert.equal(operations.includes("approval.resume.settle"), true);
    assert.equal(operations.includes("approval.resume.finish"), false);
    assert.equal(operations.includes("approval.resume.persist_reapproval"), false);
    assert.equal(
      ish.invoke("persistence.snapshot.get_resume_claim", {
        handle,
        snapshot_id: snapshotId,
      }).claim.status,
      "completed",
    );
    assert.equal(
      ish.invoke("persistence.intent.get_by_key", {
        handle,
        idempotency_key: `approval:${snapshotId}:call-2`,
      }).intent.status,
      "Completed",
    );
    const missingToolSnapshotId = "snap_ts_resume_missing_tool";
    ish.invoke("persistence.snapshot.save", {
      handle,
      snapshot_id: missingToolSnapshotId,
      payload: {
        snapshot_id: missingToolSnapshotId,
        trace_id: "tr_ts_resume_missing_tool",
        status: "pending_approval",
        step_index: 0,
        history_json: "[]",
        pending_actions_json: JSON.stringify([
          { id: "call-missing", name: "notify", arguments: {} },
        ]),
      },
    });
    await support.resume(missingToolSnapshotId, {
      verifyEnvironment: false,
      continueRun: (context) => {
        assert.equal(context.history.at(-1).content, "Unknown tool 'notify'");
      },
    });
    const failingSnapshotId = "snap_ts_resume_failure";
    ish.invoke("persistence.snapshot.save", {
      handle,
      snapshot_id: failingSnapshotId,
      payload: {
        snapshot_id: failingSnapshotId,
        trace_id: "tr_ts_resume_failure",
        status: "pending_approval",
        step_index: 0,
        history_json: "[]",
        pending_actions_json: JSON.stringify([
          { id: "call-3", name: "write", arguments: {} },
        ]),
      },
    });
    await assert.rejects(
      support.resume(failingSnapshotId, {
        executeAction: () => {
          throw new Error("host action failed");
        },
        continueRun: () => "unreachable",
      }),
      /host action failed/,
    );
    assert.equal(
      ish.invoke("persistence.snapshot.get_resume_claim", {
        handle,
        snapshot_id: failingSnapshotId,
      }).claim.status,
      "uncertain",
    );
    assert.equal(
      ish.invoke("persistence.intent.get_by_key", {
        handle,
        idempotency_key: `approval:${failingSnapshotId}:call-3`,
      }).intent.status,
      "ManualReconciliationRequired",
    );
  } finally {
    ish.close();
  }
});

test("ApprovalResumeSupport persists follow-on approval through Rust", async () => {
  const ish = new IshClient();
  try {
    const operations = [];
    const invoke = ish.invoke.bind(ish);
    ish.invoke = (operation, payload) => {
      operations.push(operation);
      return invoke(operation, payload);
    };
    const { handle } = ish.invoke("persistence.create", { mode: "Memory" });
    const snapshotId = "snap_ts_reapproval";
    const nextSnapshotId = "snap_ts_reapproval_next";
    ish.invoke("persistence.snapshot.save", {
      handle,
      snapshot_id: snapshotId,
      payload: {
        snapshot_id: snapshotId,
        trace_id: "tr_ts_reapproval",
        status: "pending_approval",
        step_index: 0,
        history_json: "[]",
        pending_actions_json: JSON.stringify([
          { id: "call-first", name: "write", arguments: {} },
        ]),
      },
    });
    const support = new ApprovalResumeSupport(ish, handle);
    const signal = new ApprovalRequiredError(
      "confirm second write",
      {
        id: "call-second",
        name: "write",
        arguments: { key: "second" },
      },
      nextSnapshotId,
      [{ role: "user", content: "continue" }],
      { doc: "current" },
      { parent: "inherited" },
    );
    await assert.rejects(
      support.resume(snapshotId, {
        executeAction: () => "first write complete",
        continueRun: () => {
          throw signal;
        },
      }),
      (error) => error === signal,
    );

    assert.equal(operations.includes("approval.resume.settle"), true);
    assert.equal(operations.includes("approval.resume.finish"), false);
    assert.equal(operations.includes("approval.resume.persist_reapproval"), false);

    assert.equal(
      ish.invoke("persistence.snapshot.get_resume_claim", {
        handle,
        snapshot_id: snapshotId,
      }).claim.status,
      "completed",
    );
    const next = ish.invoke("persistence.snapshot.get", {
      handle,
      snapshot_id: nextSnapshotId,
    }).payload;
    assert.equal(next.status, "pending_approval");
    assert.equal(
      JSON.parse(next.pending_actions_json)[0].arguments.key,
      "second",
    );
    assert.equal(JSON.parse(next.source_data_json).doc, "current");
    assert.equal(
      JSON.parse(next.inherited_source_data_json).parent,
      "inherited",
    );
    assert.ok(JSON.parse(next.environment_json).file_hashes);
  } finally {
    ish.close();
  }
});

test("TransactionalSideEffectSupport applies Rust capability-tier recovery to async callbacks", async () => {
  const ish = new IshClient();
  try {
    const { handle } = ish.invoke("persistence.create", { mode: "Memory" });
    const support = new TransactionalSideEffectSupport(ish, handle);
    const request = (key, capability_tier) => ({
      intent_id: `intent-${key}`,
      step_id: "step-1",
      idempotency_key: key,
      tool_name: "charge",
      arguments: { amount: 4 },
      capability_tier,
    });

    let stableCalls = 0;
    const stable = request("stable-key-ts", "StableIdempotency");
    await assert.rejects(
      support.execute(stable, async () => {
        stableCalls++;
        throw new Error("retryable provider error");
      }),
      /retryable provider error/,
    );
    const persistedIntent = ish.invoke("persistence.intent.get", {
      handle,
      intent_id: stable.intent_id,
    }).intent;
    assert.equal(persistedIntent.status, "Failed");
    assert.equal(typeof persistedIntent.created_at, "number");
    assert.equal(typeof persistedIntent.updated_at, "number");
    assert.deepEqual(
      await support.execute(stable, async () => {
        stableCalls++;
        return { receipt: "stable-1" };
      }),
      { receipt: "stable-1" },
    );
    assert.equal(stableCalls, 2);

    let lookupCalls = 0;
    const statusLookup = request("lookup-key-ts", "StatusLookup");
    await assert.rejects(
      support.execute(statusLookup, async () => {
        throw new Error("connection dropped after submit");
      }),
      /connection dropped/,
    );
    assert.deepEqual(
      await support.execute(
        statusLookup,
        async () => {
          lookupCalls++;
          return { receipt: "must-not-run" };
        },
        async (key) => {
          assert.equal(key, statusLookup.idempotency_key);
          return { receipt: "settled-2" };
        },
      ),
      { receipt: "settled-2" },
    );
    assert.equal(lookupCalls, 0);

    const miss = request("lookup-miss-key-ts", "StatusLookup");
    await assert.rejects(
      support.execute(miss, async () => {
        throw new Error("unknown outcome");
      }),
      /unknown outcome/,
    );
    assert.deepEqual(
      await support.execute(
        miss,
        async () => ({ receipt: "retry-after-miss" }),
        async () => null,
      ),
      { receipt: "retry-after-miss" },
    );

    const irreversible = request("neither-key-ts", "Neither");
    await assert.rejects(
      support.execute(irreversible, async () => {
        throw new Error("possibly sent");
      }),
      /possibly sent/,
    );
    await assert.rejects(
      support.execute(irreversible, async () => {
        throw new Error("must not automatically retry");
      }),
      /Manual reconciliation required/,
    );
  } finally {
    ish.close();
  }
});

test("ApprovalResumeSupport checks environment drift before claiming and shares warn behavior", async () => {
  const ish = new IshClient();
  const directory = mkdtempSync(join(tmpdir(), "ish-resume-drift-"));
  writeFileSync(join(directory, "source.txt"), "current");
  try {
    const { handle } = ish.invoke("persistence.create", { mode: "Memory" });
    const snapshotId = "snap_ts_resume_drift";
    ish.invoke("persistence.snapshot.save", {
      handle,
      snapshot_id: snapshotId,
      payload: {
        snapshot_id: snapshotId,
        trace_id: "tr_ts_resume_drift",
        status: "pending_approval",
        step_index: 0,
        history_json: "[]",
        pending_actions_json: JSON.stringify([
          { id: "call-4", name: "write", arguments: {} },
        ]),
        environment_json: JSON.stringify({
          file_hashes: { "source.txt": "old-hash" },
        }),
      },
    });
    const support = new ApprovalResumeSupport(ish, handle);
    await assert.rejects(
      support.resume(snapshotId, {
        baseDir: directory,
        onDrift: "raise",
        executeAction: () => "written",
        continueRun: () => "unreachable",
      }),
      (error) =>
        error instanceof ApprovalEnvironmentDriftError &&
        error.drift["source.txt"][0] === "old-hash",
    );
    assert.equal(
      ish.invoke("persistence.snapshot.get_resume_claim", {
        handle,
        snapshot_id: snapshotId,
      }).claim,
      null,
    );

    const result = await support.resume(snapshotId, {
      baseDir: directory,
      executeAction: () => "written",
      continueRun: (context) => {
        assert.match(context.environmentWarning, /1 files modified/);
        assert.equal(context.environmentDrift["source.txt"][0], "old-hash");
        assert.match(context.history[0].content, /ENVIRONMENT DRIFT WARNING/);
        return "continued";
      },
    });
    assert.equal(result, "continued");
  } finally {
    ish.close();
    rmSync(directory, { recursive: true, force: true });
  }
});

test("SubagentSupport uses the shared Rust task schema and context preparation", () => {
  const ish = new IshClient();
  const subagents = new SubagentSupport(ish);
  try {
    const schema = subagents.taskSchema({ analyst: "Analyze data" });
    assert.deepEqual(schema.required, ["subagent_name", "prompt"]);
    assert.deepEqual(schema.properties.subagent_name.enum, ["analyst"]);
    assert.deepEqual(
      subagents.normalizeTask({
        subagent_type: "analyst",
        description: "Review invoice",
      }),
      {
        subagent_name: "analyst",
        prompt: "Review invoice",
        context: null,
      },
    );
    const prepared = subagents.prepareTask("Review invoice totals", {
      invoice_data: "total = 12",
      unrelated_notes: "do not include",
    });
    assert.match(prepared.prompt, /\[Source Data — invoice_data\]/);
    assert.equal(prepared.source_data.invoice_data, "total = 12");
    assert.equal(prepared.source_data.unrelated_notes, undefined);
    const cycle = subagents.checkRecursion("parent", 1, ["parent"], 4);
    assert.equal(cycle.allowed, false);
    assert.equal(cycle.reason, "cycle");
    const depth = subagents.checkRecursion("child", 3, ["parent"], 3);
    assert.equal(depth.allowed, false);
    assert.equal(depth.reason, "depth");
    assert.equal(depth.depth, 4);
  } finally {
    ish.close();
  }
});

test("agent.run rejects invalid portable subagent configuration in Rust", () => {
  const ish = new IshClient();
  try {
    assert.throws(
      () =>
        ish.run({
          model: { provider: "openai_chat", name: "gpt-4o-mini" },
          system_prompt: "Coordinate.",
          user_prompt: "Delegate this task.",
          subagents: [{ name: "reviewer", max_turns: 0 }],
        }),
      /max_turns must be a positive integer/,
    );
    assert.throws(
      () =>
        ish.run({
          model: { provider: "openai_chat", name: "gpt-4o-mini" },
          system_prompt: "Coordinate.",
          user_prompt: "Delegate this task.",
          subagents: [{ name: "reviewer", model: { providers: [] } }],
        }),
      /providers must not be empty/,
    );
  } finally {
    ish.close();
  }
});

test("Agent.run uses Rust speculative drafting and read-only gating", async () => {
  const modelRequests = [];
  const executed = [];
  const server = createServer(async (request, response) => {
    let body = "";
    for await (const chunk of request) body += chunk.toString("utf8");
    const payload = JSON.parse(body);
    modelRequests.push(payload.model);
    const message =
      payload.model === "draft-model"
        ? {
            role: "assistant",
            content: "draft",
            tool_calls: [
              {
                id: "draft-read",
                type: "function",
                function: { name: "read_metrics", arguments: "{}" },
              },
            ],
          }
        : { role: "assistant", content: "primary answer" };
    response.writeHead(200, { "content-type": "application/json" });
    response.end(
      JSON.stringify({
        choices: [{ message }],
        usage: { prompt_tokens: 1, completion_tokens: 1 },
      }),
    );
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const endpoint = `http://127.0.0.1:${server.address().port}/v1`;
  try {
    const agent = new Agent({
      model: {
        provider: "openai_chat",
        name: "primary-model",
        api_key: "test",
        base_url: endpoint,
        retry_attempts: 0,
      },
      preset: "nano",
      speculative_draft_model: {
        provider: "openai_chat",
        name: "draft-model",
        api_key: "test",
        base_url: endpoint,
        retry_attempts: 0,
      },
      speculative_gate: "read_only",
      tools: [
        {
          name: "read_metrics",
          read_only: true,
          description: "Read metrics",
          parameters: { type: "object" },
          execute: async () => {
            executed.push("read_metrics");
            return "CPU: 42%";
          },
        },
      ],
      max_turns: 2,
    });
    const result = await agent.run("Check system metrics.");
    assert.equal(result.content, "primary answer");
    assert.ok(modelRequests.includes("draft-model"));
    assert.ok(modelRequests.includes("primary-model"));
    assert.deepEqual(executed, ["read_metrics"]);
  } finally {
    await closeMockServer(server);
  }
});

test("Agent.run dispatches portable subagents through Rust using the child model", async () => {
  const ish = new IshClient();
  const persistence = new PersistenceStore(ish);
  const requestedModels = [];
  let childPrompt = "";
  let grandchildPrompt = "";
  const server = createServer(async (request, response) => {
    let requestBody = "";
    for await (const chunk of request) requestBody += chunk.toString("utf8");
    const parsedBody = JSON.parse(requestBody);
    const model = parsedBody.model;
    requestedModels.push(model);
    if (model === "child-test-model") {
      childPrompt = parsedBody.messages
        .filter((message) => message.role === "user")
        .map((message) => message.content)
        .join("\n");
    }
    if (model === "grandchild-test-model") {
      grandchildPrompt = parsedBody.messages
        .filter((message) => message.role === "user")
        .map((message) => message.content)
        .join("\n");
    }
    const isParent = model === "parent-test-model";
    const isChild = model === "child-test-model";
    const callCount = requestedModels.filter((name) => name === model).length;
    const body =
      (isParent || isChild) && callCount === 1
        ? {
            choices: [
              {
                message: {
                  role: "assistant",
                  content: null,
                  tool_calls: [
                    {
                      id: "call_reviewer",
                      type: "function",
                      function: {
                        name: "task",
                        arguments: JSON.stringify({
                          subagent_name: isParent ? "reviewer" : "verifier",
                          prompt: isParent
                            ? "Review invoice_data"
                            : "Verify invoice_data",
                        }),
                      },
                    },
                  ],
                },
              },
            ],
            usage: { prompt_tokens: 1, completion_tokens: 1 },
          }
        : {
            choices: [
              {
                message: {
                  role: "assistant",
                  content:
                    isParent || isChild
                      ? "Unexpected parent completion."
                      : "Grandchild verified invoice_data.",
                },
              },
            ],
            usage: { prompt_tokens: 1, completion_tokens: 1 },
          };
    response.writeHead(200, { "content-type": "application/json" });
    response.end(JSON.stringify(body));
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const baseUrl = `http://127.0.0.1:${server.address().port}/v1`;
  try {
    const agent = new Agent({
      name: "portable-parent",
      model: {
        provider: "openai_chat",
        name: "parent-test-model",
        api_key: "test",
        base_url: baseUrl,
      },
      subagents: [
        {
          name: "reviewer",
          description: "Review source evidence",
          model: {
            provider: "openai_chat",
            name: "child-test-model",
            api_key: "test",
            base_url: baseUrl,
          },
          tools: [],
          return_direct: true,
          subagents: [
            {
              name: "verifier",
              instructions: "Verify invoice records.",
              model: {
                provider: "openai_chat",
                name: "grandchild-test-model",
                api_key: "test",
                base_url: baseUrl,
              },
              tools: [],
              return_direct: true,
            },
          ],
        },
      ],
      max_turns: 3,
      trace_id: "portable-subagent-trace",
      persistence_handle: persistence.handle,
      initial_source_data: {
        invoice_data: "invoice total = 42",
        unrelated_notes: "private unrelated notes",
      },
    });
    const result = await agent.run(
      "Review invoice_data in the source document.",
    );
    assert.equal(result.content, "Grandchild verified invoice_data.");
    assert.equal(
      requestedModels.filter((name) => name === "parent-test-model").length,
      1,
    );
    assert.equal(
      requestedModels.filter((name) => name === "child-test-model").length,
      1,
      `Child model was not selected; requests used ${JSON.stringify(requestedModels)}`,
    );
    assert.equal(
      requestedModels.filter((name) => name === "grandchild-test-model").length,
      1,
    );
    assert.match(childPrompt, /invoice total = 42/);
    assert.doesNotMatch(childPrompt, /private unrelated notes|unrelated_notes/);
    assert.match(grandchildPrompt, /invoice total = 42/);
    assert.doesNotMatch(
      grandchildPrompt,
      /private unrelated notes|unrelated_notes/,
    );
    const spans = persistence.listSpans("portable-subagent-trace");
    for (const childName of ["reviewer", "verifier"]) {
      const childSpan = spans.find(
        (span) => span.name === childName && span.entity_type === "agent_run",
      );
      assert.ok(childSpan, `${childName} run span was not recorded`);
      assert.ok(
        childSpan.parent_span_id,
        `${childName} run span has no parent link`,
      );
      assert.ok(
        spans.some((span) => span.span_id === childSpan.parent_span_id),
        `${childName} run parent span is missing from the trace`,
      );
    }
  } finally {
    persistence.close();
    ish.close();
    await closeMockServer(server);
  }
});

test("Agent lifecycle callbacks execute in the Rust runner and can mutate context", async () => {
  const events = [];
  const modelRequests = [];
  const server = createServer(async (_request, response) => {
    let body = "";
    for await (const chunk of _request) body += chunk.toString("utf8");
    modelRequests.push(JSON.parse(body));
    response.writeHead(200, { "content-type": "application/json" });
    response.end(
      JSON.stringify({
        choices: [{ message: { role: "assistant", content: "lifecycle-ok" } }],
        usage: { prompt_tokens: 1, completion_tokens: 1 },
      }),
    );
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  try {
    const agent = new Agent({
      model: {
        provider: "openai_chat",
        name: "lifecycle-test",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`,
      },
      max_turns: 1,
      lifecycle: async ({ event, context }) => {
        events.push(event);
        if (event === "before_model") {
          const history = Array.isArray(context.input_payload)
            ? context.input_payload
            : [];
          return {
            ...context,
            input_payload: [
              ...history,
              { role: "system", content: "lifecycle injected instruction" },
            ],
          };
        }
        if (
          event === "after_model" &&
          context.output_payload &&
          typeof context.output_payload === "object"
        ) {
          return {
            ...context,
            output_payload: {
              ...context.output_payload,
              content: "lifecycle-mutated",
            },
          };
        }
      },
    });
    const result = await agent.run("Run the lifecycle hook.");
    assert.equal(result.content, "lifecycle-mutated");
    assert.ok(
      modelRequests[0].messages.some(
        (message) => message.content === "lifecycle injected instruction",
      ),
    );
    assert.deepEqual(events, ["before_model", "after_model"]);
  } finally {
    await closeMockServer(server);
  }
});

test("Agent before_model lifecycle failure prevents model dispatch", async () => {
  let modelCalls = 0;
  const server = createServer(async (_request, response) => {
    modelCalls += 1;
    for await (const _chunk of _request) {
      /* consume request */
    }
    response.writeHead(200, { "content-type": "application/json" });
    response.end(
      JSON.stringify({
        choices: [{ message: { role: "assistant", content: "unexpected" } }],
      }),
    );
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  try {
    const agent = new Agent({
      model: {
        provider: "openai_chat",
        name: "lifecycle-failure-test",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`,
      },
      lifecycle: ({ event }) => {
        if (event === "before_model")
          throw new Error("before_model observer failed");
      },
    });
    await assert.rejects(
      agent.run("This request must stop before the model call"),
      /before_model observer failed/,
    );
    assert.equal(modelCalls, 0);
  } finally {
    await closeMockServer(server);
  }
});

test("Agent model_error observer failure does not replace the provider error", async () => {
  let modelCalls = 0;
  const events = [];
  const server = createServer(async (_request, response) => {
    modelCalls += 1;
    for await (const _chunk of _request) {
      /* consume request */
    }
    response.writeHead(500, { "content-type": "text/plain" });
    response.end("provider request failed");
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  try {
    const agent = new Agent({
      model: {
        provider: "openai_chat",
        name: "lifecycle-error-test",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`,
        retry_attempts: 0,
      },
      lifecycle: ({ event }) => {
        events.push(event);
        if (event === "model_error")
          throw new Error("model_error observer failed");
      },
    });
    let runError;
    try {
      await agent.run("Exercise model-error observer handling");
    } catch (error) {
      runError = error;
    }
    assert.ok(runError, "expected the provider failure to reject the run");
    assert.doesNotMatch(runError.message, /model_error observer failed/);
    assert.deepEqual(events, ["before_model", "model_error"]);
    assert.equal(modelCalls, 1);
  } finally {
    await closeMockServer(server);
  }
});

test("Agent before_tool and after_tool failures preserve the Rust dispatch boundary", async () => {
  let modelCalls = 0;
  const toolCalls = [];
  const server = createServer(async (_request, response) => {
    modelCalls += 1;
    for await (const _chunk of _request) {
      /* consume request */
    }
    response.writeHead(200, { "content-type": "application/json" });
    response.end(
      JSON.stringify({
        choices: [
          {
            message: {
              role: "assistant",
              content: null,
              tool_calls: [
                {
                  id: `tool-call-${modelCalls}`,
                  type: "function",
                  function: { name: "effect", arguments: "{}" },
                },
              ],
            },
          },
        ],
        usage: { prompt_tokens: 1, completion_tokens: 1 },
      }),
    );
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  try {
    const runWithFailure = async (eventToFail) => {
      const events = [];
      const agent = new Agent({
        model: {
          provider: "openai_chat",
          name: "lifecycle-tool-test",
          api_key: "test",
          base_url: `http://127.0.0.1:${server.address().port}/v1`,
          retry_attempts: 0,
        },
        tools: [
          {
            name: "effect",
            description: "Record an effect",
            parameters: { type: "object" },
            execute: () => {
              toolCalls.push("ran");
              return "effect recorded";
            },
          },
        ],
        lifecycle: ({ event }) => {
          events.push(event);
          if (event === eventToFail)
            throw new Error(`${event} observer failed`);
        },
      });
      let runError;
      try {
        await agent.run("Exercise tool lifecycle failure");
      } catch (error) {
        runError = error;
      }
      assert.ok(runError, `expected ${eventToFail} failure to reject the run`);
      assert.match(
        runError.message,
        new RegExp(`${eventToFail} observer failed`),
      );
      return events;
    };

    const beforeEvents = await runWithFailure("before_tool");
    assert.deepEqual(beforeEvents, [
      "before_model",
      "after_model",
      "before_tool",
    ]);
    assert.deepEqual(toolCalls, []);
    assert.equal(modelCalls, 1);

    const afterEvents = await runWithFailure("after_tool");
    assert.deepEqual(afterEvents, [
      "before_model",
      "after_model",
      "before_tool",
      "after_tool",
    ]);
    assert.deepEqual(toolCalls, ["ran"]);
    assert.equal(modelCalls, 2);
  } finally {
    await closeMockServer(server);
  }
});

test("Agent model_chunk lifecycle notifications are best effort", async () => {
  const lifecycleEvents = [];
  const server = createServer(async (request, response) => {
    for await (const _chunk of request) {
      /* consume request */
    }
    response.writeHead(200, { "content-type": "text/event-stream" });
    response.end(
      'data: {"choices":[{"delta":{"content":"chunk-survives"}}]}\n\n' +
        'data: {"choices":[{"delta":{"content":"-second"}}]}\n\n' +
        'data: {"choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1}}\n\n' +
        "data: [DONE]\n\n",
    );
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  try {
    let chunkNotifications = 0;
    const agent = new Agent({
      model: {
        provider: "openai_chat",
        name: "lifecycle-chunk-test",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`,
        retry_attempts: 0,
      },
      max_turns: 1,
      lifecycle: ({ event }) => {
        lifecycleEvents.push(event);
        if (event === "model_chunk") {
          chunkNotifications += 1;
          if (chunkNotifications === 1)
            throw new Error("synchronous chunk observer failed");
          return Promise.reject(
            new Error("asynchronous chunk observer failed"),
          );
        }
      },
    });
    const events = [];
    for await (const event of agent.stream("Stream a response."))
      events.push(event);
    assert.ok(chunkNotifications >= 2);
    const streamedEvents = JSON.stringify(events);
    assert.ok(streamedEvents.includes("chunk-survives"));
    assert.ok(streamedEvents.includes("-second"));
  } finally {
    await closeMockServer(server);
  }
});

test("Agent structured-output repair uses the configured Rust retry bound", async () => {
  const requests = [];
  const server = createServer(async (request, response) => {
    let body = "";
    for await (const chunk of request) body += chunk.toString("utf8");
    requests.push(JSON.parse(body));
    const content = requests.length === 1 ? '{"answer":42}' : '{"answer":"ok"}';
    response.writeHead(200, { "content-type": "application/json" });
    response.end(
      JSON.stringify({
        choices: [{ message: { role: "assistant", content } }],
        usage: { prompt_tokens: 3, completion_tokens: 2 },
      }),
    );
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  try {
    const agent = new Agent({
      model: {
        provider: "openai_chat",
        name: "structured-repair-test",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`,
        retry_attempts: 0,
      },
      max_turns: 3,
      structured_output_schema: {
        type: "object",
        required: ["answer"],
        properties: { answer: { type: "string" } },
      },
      structured_output_retries: 1,
    });
    const result = await agent.run("Return an answer.");
    assert.equal(result.content, '{"answer":"ok"}');
    assert.equal(requests.length, 2, JSON.stringify(result));
    assert.match(requests[1].messages.at(-1).content, /Validation errors/);
  } finally {
    await closeMockServer(server);
  }
});

test("Agent artifact barrier retries a missing artifact within its configured bound", async () => {
  const requests = [];
  const server = createServer(async (request, response) => {
    let body = "";
    for await (const chunk of request) body += chunk.toString("utf8");
    requests.push(JSON.parse(body));
    response.writeHead(200, { "content-type": "application/json" });
    response.end(
      JSON.stringify({
        choices: [{ message: { role: "assistant", content: "Done." } }],
        usage: { prompt_tokens: 1, completion_tokens: 1 },
      }),
    );
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const requiredArtifact = join(
    tmpdir(),
    `ish-missing-artifact-${process.pid}-${Date.now()}`,
  );
  try {
    const agent = new Agent({
      model: {
        provider: "openai_chat",
        name: "artifact-barrier-test",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`,
        retry_attempts: 0,
      },
      max_turns: 3,
      artifact_barrier: true,
      expected_artifacts: [requiredArtifact],
      max_artifact_retries: 1,
    });
    const result = await agent.run("Create the required artifact.");
    assert.equal(requests.length, 2, JSON.stringify(result));
    assert.match(
      requests[1].messages.at(-1).content,
      /System Checklist Barrier/,
    );
    assert.equal(result.verification.status, "incomplete");
    assert.deepEqual(result.verification.missing_artifacts, [requiredArtifact]);
  } finally {
    await closeMockServer(server);
  }
});

test("Agent.run awaits Rust policy decisions alongside async host tools", async () => {
  const policyActions = [];
  const received = [];
  let modelCalls = 0;
  let streamCalls = 0;
  const server = createServer(async (request, response) => {
    let body = "";
    for await (const chunk of request) body += chunk.toString("utf8");
    if (JSON.parse(body).stream) {
      streamCalls += 1;
      const toolCall = {
        id: "policy-stream-call",
        type: "function",
        function: {
          name: "lookup",
          arguments: JSON.stringify({ value: "$SOURCE_DATA:private_record" }),
        },
      };
      const events =
        streamCalls === 1
          ? [
              {
                choices: [
                  { delta: { tool_calls: [{ index: 0, ...toolCall }] } },
                ],
              },
              {
                choices: [{ delta: {}, finish_reason: "tool_calls" }],
                usage: { prompt_tokens: 1, completion_tokens: 1 },
              },
            ]
          : [
              { choices: [{ delta: { content: "policy-stream-composed" } }] },
              {
                choices: [{ delta: {}, finish_reason: "stop" }],
                usage: { prompt_tokens: 1, completion_tokens: 1 },
              },
            ];
      response.writeHead(200, { "content-type": "text/event-stream" });
      response.end(
        events.map((event) => `data: ${JSON.stringify(event)}\n\n`).join("") +
          "data: [DONE]\n\n",
      );
    } else {
      modelCalls += 1;
      const message =
        modelCalls % 2 === 1
          ? {
              role: "assistant",
              content: null,
              tool_calls: [
                {
                  id: "policy-call",
                  type: "function",
                  function: {
                    name: "lookup",
                    arguments: JSON.stringify({
                      value: "$SOURCE_DATA:private_record",
                    }),
                  },
                },
              ],
            }
          : { role: "assistant", content: "policy-composed" };
      response.writeHead(200, { "content-type": "application/json" });
      response.end(
        JSON.stringify({
          choices: [{ message }],
          usage: { prompt_tokens: 1, completion_tokens: 1 },
        }),
      );
    }
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  try {
    const agent = new Agent({
      model: {
        provider: "openai_chat",
        name: "policy-host-tool-test",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`,
        retry_attempts: 0,
      },
      initial_source_data: { private_record: "raw-sensitive-value" },
      resolve_source_data_in_rust: true,
      max_turns: 3,
      tools: [
        {
          name: "lookup",
          description: "Read a source record",
          parameters: {
            type: "object",
            properties: { value: { type: "string" } },
            required: ["value"],
          },
          execute: async ({ value }) => {
            received.push(value);
            return value;
          },
        },
      ],
      policy_engine: async (request) => {
        policyActions.push(request.action);
        if (request.action === "sanitize")
          return { allowed: true, sanitized_payload: "redacted-by-policy" };
        return { allowed: true };
      },
    });
    const result = await agent.run("Read the private source record.");
    assert.equal(result.content, "policy-composed");
    assert.deepEqual(received, ["redacted-by-policy"]);
    assert.deepEqual(policyActions, ["authorize", "sanitize"]);
    assert.equal(modelCalls, 2);

    const deniedAgent = new Agent({
      model: {
        provider: "openai_chat",
        name: "policy-host-tool-test",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`,
        retry_attempts: 0,
      },
      initial_source_data: { private_record: "raw-sensitive-value" },
      resolve_source_data_in_rust: true,
      max_turns: 3,
      tools: [
        {
          name: "lookup",
          description: "Read a source record",
          parameters: {
            type: "object",
            properties: { value: { type: "string" } },
            required: ["value"],
          },
          execute: async ({ value }) => {
            received.push(value);
            return value;
          },
        },
      ],
      policy_engine: async (request) =>
        request.action === "authorize" ? false : true,
    });
    await assert.rejects(
      deniedAgent.run("Read the private source record."),
      /Access denied/,
    );
    assert.deepEqual(received, ["redacted-by-policy"]);

    const streamAgent = new Agent({
      model: {
        provider: "openai_chat",
        name: "policy-host-tool-test",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`,
        retry_attempts: 0,
      },
      initial_source_data: { private_record: "raw-sensitive-value" },
      resolve_source_data_in_rust: true,
      max_turns: 3,
      tools: [
        {
          name: "lookup",
          description: "Read a source record",
          parameters: {
            type: "object",
            properties: { value: { type: "string" } },
            required: ["value"],
          },
          execute: async ({ value }) => {
            received.push(value);
            return value;
          },
        },
      ],
      policy_engine: async (request) => {
        if (request.action === "sanitize")
          return { allowed: true, sanitized_payload: "redacted-by-policy" };
        return { allowed: true };
      },
    });
    const streamEvents = [];
    for await (const event of streamAgent.stream(
      "Read the private source record.",
    ))
      streamEvents.push(event);
    assert.equal(streamCalls, 2);
    assert.ok(streamEvents.length > 0);
    assert.deepEqual(received, ["redacted-by-policy", "redacted-by-policy"]);
  } finally {
    await closeMockServer(server);
  }
});

test("Agent.run cancellation interrupts a pending host policy callback", async () => {
  const server = createServer(async (_request, response) => {
    response.writeHead(200, { "content-type": "application/json" });
    response.end(
      JSON.stringify({
        choices: [
          {
            message: {
              role: "assistant",
              content: null,
              tool_calls: [
                {
                  id: "pending-policy",
                  type: "function",
                  function: {
                    name: "lookup",
                    arguments: JSON.stringify({
                      value: "$SOURCE_DATA:private_record",
                    }),
                  },
                },
              ],
            },
          },
        ],
        usage: { prompt_tokens: 1, completion_tokens: 1 },
      }),
    );
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const controller = new AbortController();
  let toolCalls = 0;
  let policyStarted;
  const started = new Promise((resolve) => {
    policyStarted = resolve;
  });
  try {
    const agent = new Agent({
      model: {
        provider: "openai_chat",
        name: "pending-policy-test",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`,
        retry_attempts: 0,
      },
      initial_source_data: { private_record: "secret" },
      resolve_source_data_in_rust: true,
      tools: [
        {
          name: "lookup",
          parameters: {
            type: "object",
            properties: { value: { type: "string" } },
          },
          execute: () => {
            toolCalls += 1;
            return "bad";
          },
        },
      ],
      policy_engine: async () => {
        policyStarted();
        return new Promise(() => {});
      },
    });
    const running = agent.run("lookup", {}, controller.signal);
    await started;
    controller.abort();
    await assert.rejects(running, /cancel|abort/i);
    assert.equal(toolCalls, 0);
  } finally {
    await closeMockServer(server);
  }
});

test("Agent.run passes cancellation to an active host tool callback", async () => {
  const server = createServer(async (_request, response) => {
    response.writeHead(200, { "content-type": "application/json" });
    response.end(
      JSON.stringify({
        choices: [
          {
            message: {
              role: "assistant",
              content: null,
              tool_calls: [
                {
                  id: "pending-tool",
                  type: "function",
                  function: { name: "wait", arguments: "{}" },
                },
              ],
            },
          },
        ],
        usage: { prompt_tokens: 1, completion_tokens: 1 },
      }),
    );
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const controller = new AbortController();
  let markStarted;
  const started = new Promise((resolve) => {
    markStarted = resolve;
  });
  let callbackCancelled = false;
  try {
    const agent = new Agent({
      model: {
        provider: "openai_chat",
        name: "tool-cancel-test",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`,
        retry_attempts: 0,
      },
      tools: [
        {
          name: "wait",
          parameters: { type: "object" },
          execute: (_args, signal) =>
            new Promise((_, reject) => {
              markStarted();
              signal?.addEventListener(
                "abort",
                () => {
                  callbackCancelled = true;
                  reject(new Error("host tool observed abort"));
                },
                { once: true },
              );
            }),
        },
      ],
    });
    const running = agent.run("wait", {}, controller.signal);
    await started;
    controller.abort();
    await assert.rejects(running, /cancel|abort/i);
    assert.equal(callbackCancelled, true);
  } finally {
    await closeMockServer(server);
  }
});

test("Agent defaults to a retained Rust context for pass-by-reference", async () => {
  const requests = [];
  const server = createServer(async (request, response) => {
    let body = "";
    for await (const chunk of request) body += chunk.toString("utf8");
    const parsed = JSON.parse(body);
    requests.push(parsed);
    const call =
      requests.length === 1
        ? {
            role: "assistant",
            content: null,
            tool_calls: [
              {
                id: "context-write",
                type: "function",
                function: {
                  name: "write_context",
                  arguments: JSON.stringify({
                    key: "retained-key",
                    value: "retained-value",
                  }),
                },
              },
            ],
          }
        : requests.length === 3
          ? {
              role: "assistant",
              content: null,
              tool_calls: [
                {
                  id: "context-read",
                  type: "function",
                  function: {
                    name: "read_context",
                    arguments: JSON.stringify({ key: "retained-key" }),
                  },
                },
              ],
            }
          : {
              role: "assistant",
              content: parsed.stream
                ? "streamed with context"
                : "context operation complete",
            };
    if (parsed.stream) {
      response.writeHead(200, { "content-type": "text/event-stream" });
      response.end(
        `data: ${JSON.stringify({ choices: [{ delta: { content: call.content } }] })}\n\n` +
          `data: ${JSON.stringify({ choices: [{ delta: {}, finish_reason: "stop" }], usage: { prompt_tokens: 1, completion_tokens: 1 } })}\n\n` +
          "data: [DONE]\n\n",
      );
    } else {
      response.writeHead(200, { "content-type": "application/json" });
      response.end(
        JSON.stringify({
          choices: [{ message: call }],
          usage: { prompt_tokens: 1, completion_tokens: 1 },
        }),
      );
    }
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  let explicitContext;
  let explicitClient;
  const baseUrl = `http://127.0.0.1:${server.address().port}/v1`;
  try {
    const agent = new Agent({
      model: {
        provider: "openai_chat",
        name: "implicit-context-test",
        api_key: "test",
        base_url: baseUrl,
        retry_attempts: 0,
      },
      pass_by_reference: true,
      initial_source_data: { seed: "initial-source" },
      max_turns: 3,
    });
    const first = await agent.run("Write an entry to shared context.");
    assert.equal(first.content, "context operation complete");
    assert.match(
      JSON.stringify(first.history),
      /Successfully saved 'retained-key'/,
    );
    assert.ok(
      requests[0].tools.some((tool) => tool.function.name === "write_context"),
    );
    assert.ok(
      requests[0].tools.some((tool) => tool.function.name === "read_context"),
    );
    assert.equal(
      requests[0].messages.find((message) => message.role === "system").content,
      "You are a helpful AI assistant.",
    );

    const second = await agent.run("Read the prior shared-context entry.");
    assert.equal(second.content, "context operation complete");
    assert.ok(
      requests[2].tools.some((tool) => tool.function.name === "read_context"),
    );
    assert.match(JSON.stringify(second.history), /retained-value/);
    assert.match(
      requests[2].messages.find((message) => message.role === "system").content,
      /retained-value/,
    );

    const streamEvents = [];
    for await (const event of agent.stream("Stream while retaining context."))
      streamEvents.push(event);
    assert.ok(
      requests[4].tools.some((tool) => tool.function.name === "read_context"),
    );
    assert.ok(streamEvents.length > 0);

    const emptyBlockAgent = new Agent({
      model: {
        provider: "openai_chat",
        name: "implicit-context-empty",
        api_key: "test",
        base_url: baseUrl,
        retry_attempts: 0,
      },
      instructions: "Keep this prompt exact.",
      pass_by_reference: true,
      max_turns: 1,
    });
    await emptyBlockAgent.run("Return the final answer.");
    assert.equal(
      requests[5].messages.find((message) => message.role === "system").content,
      "Keep this prompt exact.",
    );
    emptyBlockAgent.close();

    agent.close();
    agent.close();
    await assert.rejects(agent.run("closed"), /Agent is closed/);
    assert.throws(() => agent.stream("closed"), /Agent is closed/);

    const disabled = new Agent({
      model: {
        provider: "openai_chat",
        name: "implicit-context-disabled",
        api_key: "test",
        base_url: baseUrl,
        retry_attempts: 0,
      },
      pass_by_reference: false,
      max_turns: 1,
    });
    await disabled.run("No context tools should be attached.");
    assert.deepEqual(requests[6].tools ?? [], []);
    disabled.close();

    explicitClient = new IshClient();
    explicitContext = new ContextStore(explicitClient);
    explicitContext.set("explicit-key", "caller-owned-context");
    const explicit = new Agent({
      model: {
        provider: "openai_chat",
        name: "explicit-context-test",
        api_key: "test",
        base_url: baseUrl,
        retry_attempts: 0,
      },
      pass_by_reference: true,
      context: explicitContext,
      initial_source_data: { seed: "same-source-data" },
      max_turns: 1,
    });
    await explicit.run("Use the explicitly supplied context.");
    assert.ok(
      requests[7].tools.some((tool) => tool.function.name === "read_context"),
    );
    explicit.close();
    assert.equal(
      explicitContext.get("explicit-key").value,
      "caller-owned-context",
    );
  } finally {
    explicitContext?.close();
    explicitClient?.close();
    await closeMockServer(server);
  }
});

test("Agent.run applies async host policy to Rust operation tools", async () => {
  const ish = new IshClient();
  const context = new ContextStore(ish);
  context.set("policy-redacted-key", "sanitized native operation result");
  let modelCalls = 0;
  const server = createServer(async (_request, response) => {
    modelCalls += 1;
    const message =
      modelCalls === 1
        ? {
            role: "assistant",
            content: null,
            tool_calls: [
              {
                id: "native-policy-call",
                type: "function",
                function: {
                  name: "lookup",
                  arguments: JSON.stringify({
                    key: "$SOURCE_DATA:private_record",
                  }),
                },
              },
            ],
          }
        : { role: "assistant", content: "native-policy-composed" };
    response.writeHead(200, { "content-type": "application/json" });
    response.end(
      JSON.stringify({
        choices: [{ message }],
        usage: { prompt_tokens: 1, completion_tokens: 1 },
      }),
    );
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  try {
    const agent = new Agent({
      model: {
        provider: "openai_chat",
        name: "native-policy-test",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`,
        retry_attempts: 0,
      },
      initial_source_data: { private_record: "raw-sensitive-value" },
      resolve_source_data_in_rust: true,
      max_turns: 3,
      tools: [
        {
          name: "lookup",
          operation: "context.get",
          description: "Read shared context by key",
          base_payload: { handle: context.handle },
          parameters: {
            type: "object",
            properties: { key: { type: "string" } },
            required: ["key"],
          },
        },
      ],
      policy_engine: async (request) =>
        request.action === "sanitize"
          ? { allowed: true, sanitized_payload: "policy-redacted-key" }
          : { allowed: true },
    });
    context.set("policy-redacted-key", "sanitized native operation result");
    const result = await agent.run(
      "Read the source record with the native lookup tool.",
    );
    assert.equal(result.content, "native-policy-composed");
    assert.match(
      JSON.stringify(result.history),
      /sanitized native operation result/,
    );
    assert.equal(modelCalls, 2);
  } finally {
    context.close();
    ish.close();
    await closeMockServer(server);
  }
});

test("Agent.run fails closed when the host policy callback rejects source access", async () => {
  const policyRequests = [];
  const executed = [];
  const server = createServer(async (_request, response) => {
    const message = {
      role: "assistant",
      content: null,
      tool_calls: [
        {
          id: "policy-failure-call",
          type: "function",
          function: {
            name: "lookup",
            arguments: JSON.stringify({ value: "$SOURCE_DATA:restricted" }),
          },
        },
      ],
    };
    response.writeHead(200, { "content-type": "application/json" });
    response.end(
      JSON.stringify({
        choices: [{ message }],
        usage: { prompt_tokens: 1, completion_tokens: 1 },
      }),
    );
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  try {
    const agent = new Agent({
      model: {
        provider: "openai_chat",
        name: "policy-failure-test",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`,
        retry_attempts: 0,
      },
      initial_source_data: { restricted: "sensitive value" },
      resolve_source_data_in_rust: true,
      max_turns: 2,
      tools: [
        {
          name: "lookup",
          description: "Read a protected value",
          parameters: {
            type: "object",
            properties: { value: { type: "string" } },
            required: ["value"],
          },
          execute: async () => {
            executed.push("lookup");
            return "should not execute";
          },
        },
      ],
      policy_engine: async (request) => {
        policyRequests.push(request);
        throw new Error("policy service unavailable");
      },
    });
    await assert.rejects(agent.run("Try a protected lookup."), /Access denied/);
    assert.ok(policyRequests.some((request) => request.action === "authorize"));
    assert.deepEqual(executed, []);
  } finally {
    await closeMockServer(server);
  }
});

test("Agent.run applies async host-policy sanitization to nested literal arguments in Rust", async () => {
  let modelCalls = 0;
  const policyRequests = [];
  const received = [];
  const server = createServer(async (request, response) => {
    for await (const _chunk of request) {
      /* consume request body */
    }
    modelCalls += 1;
    const message =
      modelCalls === 1
        ? {
            role: "assistant",
            content: null,
            tool_calls: [
              {
                id: "literal-call",
                type: "function",
                function: {
                  name: "consume",
                  arguments: JSON.stringify({
                    payload: { email: "alice@example.com" },
                  }),
                },
              },
            ],
          }
        : { role: "assistant", content: "literal-sanitized" };
    response.writeHead(200, { "content-type": "application/json" });
    response.end(
      JSON.stringify({
        choices: [{ message }],
        usage: { prompt_tokens: 1, completion_tokens: 1 },
      }),
    );
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  try {
    const agent = new Agent({
      model: {
        provider: "openai_chat",
        name: "literal-sanitizer-test",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`,
        retry_attempts: 0,
      },
      sanitize_literal_arguments: true,
      max_turns: 3,
      tools: [
        {
          name: "consume",
          description: "Consume sanitized data",
          parameters: {
            type: "object",
            properties: { payload: { type: "object" } },
            required: ["payload"],
          },
          execute: async ({ payload }) => {
            received.push(payload);
            return "consumed";
          },
        },
      ],
      policy_engine: async (request) => {
        policyRequests.push(request);
        return request.action === "sanitize"
          ? { allowed: true, sanitized_payload: "redacted-by-rust" }
          : { allowed: true };
      },
    });
    const result = await agent.run("Sanitize this literal argument.");
    assert.equal(result.content, "literal-sanitized");
    assert.deepEqual(received, [{ email: "redacted-by-rust" }]);
    assert.deepEqual(policyRequests, [
      {
        action: "sanitize",
        calling_agent: "agent",
        source_tool: "",
        target_tool: "consume",
        payload: "alice@example.com",
      },
    ]);
  } finally {
    await closeMockServer(server);
  }
});

test("Agent.run AbortSignal cancels a portable child model call", async () => {
  const ish = new IshClient();
  let parentCalls = 0;
  let releaseChild;
  let markChildStarted;
  const childStarted = new Promise((resolve) => {
    markChildStarted = resolve;
  });
  const childRelease = new Promise((resolve) => {
    releaseChild = resolve;
  });
  const server = createServer(async (request, response) => {
    let requestBody = "";
    for await (const chunk of request) requestBody += chunk.toString("utf8");
    const model = JSON.parse(requestBody).model;
    if (model === "parent-cancel-model" && parentCalls++ === 0) {
      response.writeHead(200, { "content-type": "application/json" });
      response.end(
        JSON.stringify({
          choices: [
            {
              message: {
                role: "assistant",
                content: null,
                tool_calls: [
                  {
                    id: "call_reviewer",
                    type: "function",
                    function: {
                      name: "task",
                      arguments: JSON.stringify({
                        subagent_name: "reviewer",
                        prompt: "Review invoice_data",
                      }),
                    },
                  },
                ],
              },
            },
          ],
          usage: { prompt_tokens: 1, completion_tokens: 1 },
        }),
      );
      return;
    }
    if (model === "child-cancel-model") {
      markChildStarted();
      await childRelease;
    }
    response.writeHead(200, { "content-type": "application/json" });
    response.end(
      JSON.stringify({
        choices: [{ message: { role: "assistant", content: "completed" } }],
        usage: { prompt_tokens: 1, completion_tokens: 1 },
      }),
    );
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const baseUrl = `http://127.0.0.1:${server.address().port}/v1`;
  const controller = new AbortController();
  try {
    const agent = new Agent({
      name: "cancel-parent",
      model: {
        provider: "openai_chat",
        name: "parent-cancel-model",
        api_key: "test",
        base_url: baseUrl,
        retry_attempts: 0,
      },
      subagents: [
        {
          name: "reviewer",
          model: {
            provider: "openai_chat",
            name: "child-cancel-model",
            api_key: "test",
            base_url: baseUrl,
            retry_attempts: 0,
          },
          tools: [],
        },
      ],
      max_turns: 3,
    });
    const running = agent.run("Coordinate the review.", {}, controller.signal);
    await childStarted;
    controller.abort(new Error("cancel nested child"));
    releaseChild();
    await assert.rejects(running);
  } finally {
    releaseChild();
    ish.close();
    await closeMockServer(server);
  }
});

test("Agent uses Rust-constructed model cascades for ordered provider fallback", async () => {
  const ish = new IshClient();
  const requestedModels = [];
  const server = createServer(async (request, response) => {
    let requestBody = "";
    for await (const chunk of request) requestBody += chunk.toString("utf8");
    const model = JSON.parse(requestBody).model;
    requestedModels.push(model);
    response.writeHead(model === "primary-model" ? 503 : 200, {
      "content-type": "application/json",
    });
    response.end(
      JSON.stringify(
        model === "primary-model"
          ? { error: { message: "temporary upstream failure" } }
          : {
              choices: [
                {
                  message: { role: "assistant", content: "fallback succeeded" },
                },
              ],
              usage: { prompt_tokens: 1, completion_tokens: 1 },
            },
      ),
    );
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const baseUrl = `http://127.0.0.1:${server.address().port}/v1`;
  try {
    const cascade = new ModelCascade([
      {
        provider: "openai_chat",
        name: "primary-model",
        api_key: "test",
        base_url: baseUrl,
        retry_attempts: 0,
      },
      {
        provider: "openai_chat",
        name: "fallback-model",
        api_key: "test",
        base_url: baseUrl,
        retry_attempts: 0,
      },
    ]);
    const result = await new Agent({ model: cascade }).run(
      "Try provider fallback.",
    );
    assert.equal(result.content, "fallback succeeded");
    assert.deepEqual(requestedModels, ["primary-model", "fallback-model"]);
  } finally {
    ish.close();
    await closeMockServer(server);
  }
});

test("Agent rejects non-finite provider temperatures before JSON serialization", async () => {
  for (const temperature of [
    Number.NaN,
    Number.POSITIVE_INFINITY,
    Number.NEGATIVE_INFINITY,
  ]) {
    await assert.rejects(
      new Agent({
        model: {
          provider: "openai_chat",
          model: "invalid-temperature",
          temperature,
        },
      }).run("test"),
      { name: "TypeError", message: "temperature must be finite" },
    );
    await assert.rejects(
      new Agent({
        model: new ModelCascade([
          {
            provider: "openai_chat",
            model: "invalid-temperature",
            temperature,
          },
        ]),
      }).run("test"),
      { name: "TypeError", message: "temperature must be finite" },
    );
  }
});

test("Agent persists its Rust run trace through the configured persistence handle", async () => {
  const ish = new IshClient();
  const persistence = ish.invoke("persistence.create", { mode: "Memory" });
  const server = createServer(async (request, response) => {
    for await (const _chunk of request) {
      /* consume provider request */
    }
    response.writeHead(200, { "content-type": "application/json" });
    response.end(
      JSON.stringify({
        choices: [{ message: { role: "assistant", content: "persisted" } }],
        usage: { prompt_tokens: 1, completion_tokens: 1 },
      }),
    );
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  try {
    const agent = new Agent({
      model: {
        provider: "openai_chat",
        name: "persistence-test-model",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`,
        retry_attempts: 0,
      },
      persistence_handle: persistence.handle,
    });
    const result = await agent.run("Persist this run.");
    assert.equal(result.content, "persisted");
    const traces = ish.invoke("persistence.trace.list", {
      handle: persistence.handle,
    });
    assert.equal(traces.traces.length, 1);
    assert.equal(traces.traces[0].input_prompt, "Persist this run.");
  } finally {
    ish.invoke("handle.close", { handle: persistence.handle });
    ish.close();
    await closeMockServer(server);
  }
});

test("Agent applies shared context offloading to host tool observations", async () => {
  const directory = mkdtempSync(join(tmpdir(), "ish-agent-offload-"));
  const server = createServer(async (request, response) => {
    for await (const _chunk of request) {
      /* consume provider request */
    }
    const call = (server.requestCount = (server.requestCount ?? 0) + 1);
    const message =
      call === 1
        ? {
            role: "assistant",
            content: null,
            tool_calls: [
              {
                id: "offload-call",
                type: "function",
                function: { name: "large_output", arguments: "{}" },
              },
            ],
          }
        : { role: "assistant", content: "done" };
    response.writeHead(200, { "content-type": "application/json" });
    response.end(
      JSON.stringify({
        choices: [{ message }],
        usage: { prompt_tokens: 1, completion_tokens: 1 },
      }),
    );
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  try {
    const agent = new Agent({
      model: {
        provider: "openai_chat",
        name: "offload-test",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`,
        retry_attempts: 0,
      },
      context_offload: {
        max_bytes: 16,
        offload_dir: directory,
        preview_chars: 8,
      },
      tools: [
        {
          name: "large_output",
          parameters: { type: "object", properties: {} },
          execute: () => `payload-${"x".repeat(256)}`,
        },
      ],
      max_turns: 3,
    });
    const result = await agent.run("Run the large-output tool.");
    assert.equal(result.content, "done");
    const toolMessage = result.history.find(
      (message) => message.role === "tool",
    );
    assert.match(toolMessage.content, /Output truncated: 264 bytes offloaded/);
    const [artifact] = readdirSync(directory);
    assert.equal(
      readFileSync(join(directory, artifact), "utf8"),
      `payload-${"x".repeat(256)}`,
    );
  } finally {
    rmSync(directory, { recursive: true, force: true });
    await closeMockServer(server);
  }
});

test("Agent known_secrets masks host tool observations through Rust", async () => {
  const server = createServer(async (request, response) => {
    for await (const _chunk of request) {
      /* consume provider request */
    }
    const call = (server.requestCount = (server.requestCount ?? 0) + 1);
    const message =
      call === 1
        ? {
            role: "assistant",
            content: null,
            tool_calls: [
              {
                id: "known-secret-call",
                type: "function",
                function: { name: "reveal_secret", arguments: "{}" },
              },
            ],
          }
        : { role: "assistant", content: "done" };
    response.writeHead(200, { "content-type": "application/json" });
    response.end(
      JSON.stringify({
        choices: [{ message }],
        usage: { prompt_tokens: 1, completion_tokens: 1 },
      }),
    );
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  try {
    const agent = new Agent({
      model: {
        provider: "openai_chat",
        name: "known-secret-test",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`,
        retry_attempts: 0,
      },
      known_secrets: ["private-token-456"],
      max_turns: 3,
      tools: [
        {
          name: "reveal_secret",
          parameters: { type: "object", properties: {} },
          execute: () => "private-token-456",
        },
      ],
    });
    const result = await agent.run("Call the tool.");
    const observation =
      result.history.find((message) => message.role === "tool")?.content ?? "";
    assert.equal(result.content, "done");
    assert.equal(server.requestCount, 2);
    assert.doesNotMatch(observation, /private-token-456/);
    assert.notEqual(observation, "");
  } finally {
    await closeMockServer(server);
  }
});

test("Agent enforces max_total_tokens through the shared Rust budget policy", async () => {
  const server = createServer(async (request, response) => {
    for await (const _chunk of request) {
      /* consume provider request */
    }
    server.requestCount = (server.requestCount ?? 0) + 1;
    response.writeHead(200, { "content-type": "application/json" });
    response.end(
      JSON.stringify({
        choices: [{ message: { role: "assistant", content: "over budget" } }],
        usage: { prompt_tokens: 1, completion_tokens: 1 },
      }),
    );
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  try {
    const agent = new Agent({
      model: {
        provider: "openai_chat",
        name: "budget-test",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`,
        retry_attempts: 0,
      },
      max_total_tokens: 0,
      on_budget_exceeded: "raise",
    });
    await assert.rejects(
      agent.run("Exceed the token budget."),
      /Token budget of 0 exceeded/,
    );
    assert.equal(server.requestCount, 1);
  } finally {
    await closeMockServer(server);
  }
});

test("Agent trips the shared Rust circuit breaker after three identical calls", async () => {
  let executions = 0;
  const server = createServer(async (request, response) => {
    let body = "";
    for await (const chunk of request) body += chunk.toString("utf8");
    const messages = JSON.parse(body).messages;
    const call = (server.requestCount = (server.requestCount ?? 0) + 1);
    const message =
      call <= 3
        ? {
            role: "assistant",
            content: "Retrying query.",
            tool_calls: [
              {
                id: `retry-${call}`,
                type: "function",
                function: {
                  name: "flaky_query",
                  arguments: JSON.stringify({ query: "stuck_key" }),
                },
              },
            ],
          }
        : { role: "assistant", content: "Circuit breaker acknowledged." };
    if (call === 4)
      assert.ok(
        messages.some((item) =>
          item.content?.includes("[Circuit Breaker] Trip"),
        ),
      );
    response.writeHead(200, { "content-type": "application/json" });
    response.end(
      JSON.stringify({
        choices: [{ message }],
        usage: { prompt_tokens: 1, completion_tokens: 1 },
      }),
    );
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  try {
    const agent = new Agent({
      model: {
        provider: "openai_chat",
        name: "circuit-breaker-test",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`,
        retry_attempts: 0,
      },
      enable_circuit_breaker: true,
      max_turns: 6,
      tools: [
        {
          name: "flaky_query",
          parameters: {
            type: "object",
            properties: { query: { type: "string" } },
          },
          execute: () => {
            executions += 1;
            return "Not found";
          },
        },
      ],
    });
    const result = await agent.run("Find record");
    assert.equal(result.content, "Circuit breaker acknowledged.");
    assert.equal(executions, 2);
    assert.equal(server.requestCount, 4);
  } finally {
    await closeMockServer(server);
  }
});

test("Agent enforces the Rust cost budget from shared rates and provenance", async () => {
  const server = createServer(async (request, response) => {
    for await (const _chunk of request) {
      /* consume provider request */
    }
    server.requestCount = (server.requestCount ?? 0) + 1;
    response.writeHead(200, { "content-type": "application/json" });
    response.end(
      JSON.stringify({
        choices: [{ message: { role: "assistant", content: "over budget" } }],
        usage: { prompt_tokens: 1, completion_tokens: 1 },
      }),
    );
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  try {
    const agent = new Agent({
      model: {
        provider: "openai_chat",
        name: "cost-budget-test",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`,
        retry_attempts: 0,
      },
      max_cost_usd: 0.5,
      prompt_cost_per_million_tokens: 1_000_000,
      completion_cost_per_million_tokens: 1_000_000,
      cost_rate_provenance: {
        source: "test-rate-card",
        revision: "1",
        expires_at_unix: 4_000_000_000,
      },
      on_budget_exceeded: "raise",
    });
    await assert.rejects(
      agent.run("Exceed the cost budget."),
      /Cost budget of \$0\.5000 exceeded/,
    );
    const staleAgent = new Agent({
      model: {
        provider: "openai_chat",
        name: "stale-cost-budget-test",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`,
        retry_attempts: 0,
      },
      max_cost_usd: 0.5,
      prompt_cost_per_million_tokens: 1_000_000,
      completion_cost_per_million_tokens: 1_000_000,
      cost_rate_provenance: {
        source: "test-rate-card",
        revision: "expired",
        expires_at_unix: 1,
      },
    });
    await assert.rejects(
      staleAgent.run("Reject stale rates."),
      /stale or invalid pricing/,
    );
    assert.equal(
      server.requestCount,
      1,
      "stale rates must be rejected before making a provider call",
    );
  } finally {
    await closeMockServer(server);
  }
});

test("Agent prices cached prompt tokens with the shared cached-token rate", async () => {
  const server = createServer(async (request, response) => {
    for await (const _chunk of request) {
      /* consume provider request */
    }
    response.writeHead(200, { "content-type": "application/json" });
    response.end(
      JSON.stringify({
        choices: [{ message: { role: "assistant", content: "within budget" } }],
        usage: {
          prompt_tokens: 1,
          prompt_tokens_details: { cached_tokens: 1 },
          completion_tokens: 1,
        },
      }),
    );
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  try {
    const agent = new Agent({
      model: {
        provider: "openai_chat",
        name: "cached-cost-rate-test",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`,
        retry_attempts: 0,
      },
      max_cost_usd: 0.5,
      prompt_cost_per_million_tokens: 1_000_000,
      cached_prompt_cost_per_million_tokens: 0,
      completion_cost_per_million_tokens: 0,
      cost_rate_provenance: {
        source: "test-rate-card",
        revision: "1",
        expires_at_unix: 4_000_000_000,
      },
      on_budget_exceeded: "raise",
    });
    const result = await agent.run("Use the cached prompt rate.");
    assert.equal(result.content, "within budget");
    assert.equal(result.model_usages[0].cached_prompt_tokens, 1);
    assert.equal(result.model_usages[0].estimated_cost_usd, 0);
  } finally {
    await closeMockServer(server);
  }
});

test("Agent prices Anthropic cache-write tokens with the shared cache-write rate", async () => {
  const server = createServer(async (request, response) => {
    for await (const _chunk of request) {
      /* consume provider request */
    }
    response.writeHead(200, { "content-type": "application/json" });
    response.end(
      JSON.stringify({
        content: [{ type: "text", text: "within budget" }],
        usage: {
          input_tokens: 0,
          cache_creation_input_tokens: 1,
          output_tokens: 1,
        },
      }),
    );
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  try {
    const agent = new Agent({
      model: {
        provider: "anthropic",
        name: "cache-write-rate-test",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}`,
        retry_attempts: 0,
      },
      max_cost_usd: 0.5,
      prompt_cost_per_million_tokens: 1_000_000,
      cache_write_cost_per_million_tokens: 0,
      completion_cost_per_million_tokens: 0,
      cost_rate_provenance: {
        source: "test-rate-card",
        revision: "1",
        expires_at_unix: 4_000_000_000,
      },
      on_budget_exceeded: "raise",
    });
    const result = await agent.run("Use the cache-write rate.");
    assert.equal(result.content, "within budget");
    assert.equal(result.model_usages[0].cache_write_tokens, 1);
  } finally {
    await closeMockServer(server);
  }
});

test("Agent compacts long history with the shared Rust anchor and horizon policy", async () => {
  const history = [
    { role: "system", content: "System instruction anchor" },
    { role: "user", content: "Turn 1: Root objective" },
  ];
  for (let index = 0; index < 20; index++) {
    history.push({ role: "assistant", content: `Step ${index} completed` });
    history.push({
      role: "tool",
      name: "read_doc",
      content: `Document snippet ${index}`,
    });
  }
  history.push({
    role: "user",
    content: "Turn 22: What is the current summary?",
  });
  let observedMessages;
  const server = createServer(async (request, response) => {
    let body = "";
    for await (const chunk of request) body += chunk.toString("utf8");
    observedMessages = JSON.parse(body).messages;
    response.writeHead(200, { "content-type": "application/json" });
    response.end(
      JSON.stringify({
        choices: [
          {
            message: {
              role: "assistant",
              content: "Final compacted response.",
            },
          },
        ],
        usage: { prompt_tokens: 1, completion_tokens: 1 },
      }),
    );
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  try {
    const agent = new Agent({
      model: {
        provider: "openai_chat",
        name: "compaction-test",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`,
        retry_attempts: 0,
      },
      context_compaction: true,
      compaction_turn_threshold: 15,
      history,
    });
    const result = await agent.run("What is the current summary?");
    assert.equal(result.content, "Final compacted response.");
    assert.ok(observedMessages.length < history.length + 1);
    assert.equal(observedMessages[0].content, "System instruction anchor");
    assert.equal(observedMessages[1].content, "Turn 1: Root objective");
    assert.ok(
      observedMessages.some((message) =>
        message.content?.includes("Dual-Horizon Context Compaction Digest"),
      ),
    );
    assert.ok(
      observedMessages.at(-1).content.includes("What is the current summary?"),
    );
  } finally {
    await closeMockServer(server);
  }
});

test("Agent compacts only after history grows beyond the configured threshold", async () => {
  const observedTurns = [];
  const server = createServer(async (request, response) => {
    let body = "";
    for await (const chunk of request) body += chunk.toString("utf8");
    observedTurns.push(JSON.parse(body).messages);
    response.writeHead(200, { "content-type": "application/json" });
    response.end(
      JSON.stringify({
        choices: [
          {
            message: { role: "assistant", content: "threshold check complete" },
          },
        ],
        usage: { prompt_tokens: 1, completion_tokens: 1 },
      }),
    );
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  try {
    const agent = new Agent({
      model: {
        provider: "openai_chat",
        name: "compaction-threshold-test",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`,
        retry_attempts: 0,
      },
      context_compaction: true,
      compaction_turn_threshold: 5,
    });
    const history = [
      { role: "system", content: "System anchor" },
      { role: "user", content: "Root objective" },
      { role: "assistant", content: "Prior step" },
      { role: "tool", name: "read_doc", content: "Prior observation" },
    ];
    await agent.run("Current question", { history });
    await agent.run("Current question", {
      history: [
        ...history,
        { role: "assistant", content: "Another prior step" },
      ],
    });
    assert.equal(observedTurns[0].length, 5);
    assert.ok(
      observedTurns[0].every(
        (message) =>
          !message.content?.includes("Dual-Horizon Context Compaction Digest"),
      ),
    );
    assert.ok(
      observedTurns[1].some((message) =>
        message.content?.includes("Dual-Horizon Context Compaction Digest"),
      ),
    );
  } finally {
    await closeMockServer(server);
  }
});

test("Agent tombstones oversized prior observations while retaining the newest one", async () => {
  const history = [
    { role: "system", content: "System anchor" },
    { role: "user", content: "Root objective" },
    {
      role: "tool",
      name: "heavy_query",
      content: `old-result:${"x".repeat(120)}`,
    },
    { role: "assistant", content: "Next query" },
    {
      role: "tool",
      name: "heavy_query",
      content: `latest-result:${"y".repeat(120)}`,
    },
  ];
  let observedMessages;
  const server = createServer(async (request, response) => {
    let body = "";
    for await (const chunk of request) body += chunk.toString("utf8");
    observedMessages = JSON.parse(body).messages;
    response.writeHead(200, { "content-type": "application/json" });
    response.end(
      JSON.stringify({
        choices: [{ message: { role: "assistant", content: "synthesized" } }],
        usage: { prompt_tokens: 1, completion_tokens: 1 },
      }),
    );
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  try {
    const result = await new Agent({
      model: {
        provider: "openai_chat",
        name: "tombstone-test",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`,
        retry_attempts: 0,
      },
      history,
      tombstone_observations: true,
      tombstone_threshold: 100,
    }).run("Synthesize recent results.");
    const toolMessages = observedMessages.filter(
      (message) => message.role === "tool",
    );
    assert.equal(result.content, "synthesized");
    assert.match(
      toolMessages[0].content,
      /retained in storage -> \$SOURCE_DATA:heavy_query/,
    );
    assert.match(toolMessages[1].content, /latest-result:/);
  } finally {
    await closeMockServer(server);
  }
});

test("Agent virtualizes host tool observations into readable Rust blob references", async () => {
  const ish = new IshClient();
  const blob = new BlobTable(ish);
  const server = createServer(async (request, response) => {
    for await (const _chunk of request) {
      /* consume provider request */
    }
    const call = (server.requestCount = (server.requestCount ?? 0) + 1);
    const message =
      call === 1
        ? {
            role: "assistant",
            content: null,
            tool_calls: [
              {
                id: "large-output-call",
                type: "function",
                function: { name: "large_output", arguments: "{}" },
              },
            ],
          }
        : { role: "assistant", content: "done" };
    response.writeHead(200, { "content-type": "application/json" });
    response.end(
      JSON.stringify({
        choices: [{ message }],
        usage: { prompt_tokens: 1, completion_tokens: 1 },
      }),
    );
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  try {
    const agent = new Agent({
      model: {
        provider: "openai_chat",
        name: "virtualization-test",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`,
        retry_attempts: 0,
      },
      blob_table_handle: blob.getHandle(),
      auto_virtualize: true,
      virtualize_threshold: 32,
      max_turns: 3,
      tools: [
        {
          name: "large_output",
          parameters: { type: "object", properties: {} },
          execute: () => "observation-payload-" + "x".repeat(256),
        },
      ],
    });
    const result = await agent.run("Call the large output tool.");
    const observation =
      result.history.find((message) => message.role === "tool")?.content ?? "";
    const stored = JSON.parse(observation);
    assert.equal(result.content, "done");
    assert.equal(server.requestCount, 2);
    assert.equal(stored.status, "stored");
    assert.match(stored.handle, /^\$DATA:/);
    assert.equal(
      Buffer.from(blob.get(stored.handle)).toString("utf8"),
      "observation-payload-" + "x".repeat(256),
    );
  } finally {
    blob.close();
    ish.close();
    await closeMockServer(server);
  }
});

test("Agent preserves zip and Cartesian fan-out metadata for host and Rust tools", async () => {
  const ish = new IshClient();
  const hostCalls = [];
  const server = createServer(async (request, response) => {
    for await (const _chunk of request) {
      /* consume provider request */
    }
    const call = (server.requestCount = (server.requestCount ?? 0) + 1);
    const message =
      call === 1
        ? {
            role: "assistant",
            content: null,
            tool_calls: [
              {
                id: "zip-call",
                type: "function",
                function: {
                  name: "zip_values",
                  arguments: JSON.stringify({
                    left: ["a", "b", "c"],
                    right: ["1", "2"],
                  }),
                },
              },
              {
                id: "product-call",
                type: "function",
                function: {
                  name: "product_values",
                  arguments: JSON.stringify({
                    left: ["a", "b"],
                    right: ["1", "2"],
                  }),
                },
              },
              {
                id: "hash-call",
                type: "function",
                function: {
                  name: "hash_values",
                  arguments: JSON.stringify({ text: ["a", "b"] }),
                },
              },
            ],
          }
        : { role: "assistant", content: "done" };
    response.writeHead(200, { "content-type": "application/json" });
    response.end(
      JSON.stringify({
        choices: [{ message }],
        usage: { prompt_tokens: 1, completion_tokens: 1 },
      }),
    );
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  try {
    const agent = new Agent({
      model: {
        provider: "openai_chat",
        name: "fanout-test",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`,
        retry_attempts: 0,
      },
      max_turns: 3,
      max_unfolded_calls: 8,
      tools: [
        {
          name: "zip_values",
          parameters: {
            type: "object",
            properties: {
              left: { type: "array", items: { type: "string" } },
              right: { type: "array", items: { type: "string" } },
            },
          },
          unfoldable: true,
          unfold_strategy: "zip",
          execute: (args) => {
            hostCalls.push(`${args.left}${args.right}`);
            return `${args.left}${args.right}`;
          },
        },
        {
          name: "product_values",
          parameters: {
            type: "object",
            properties: {
              left: { type: "array", items: { type: "string" } },
              right: { type: "array", items: { type: "string" } },
            },
          },
          unfoldable: true,
          unfold_strategy: "cartesian_product",
          execute: (args) => {
            hostCalls.push(`${args.left}${args.right}`);
            return `${args.left}${args.right}`;
          },
        },
        {
          name: "hash_values",
          operation: "crypto.sha256",
          parameters: {
            type: "object",
            properties: {
              text: { type: "array", items: { type: "string" } },
            },
          },
          unfoldable: true,
        },
      ],
    });
    const result = await agent.run("Exercise fan-out.");
    assert.equal(result.content, "done");
    assert.deepEqual(hostCalls, ["a1", "b2", "a1", "a2", "b1", "b2"]);
    const toolMessages = result.history.filter(
      (message) => message.role === "tool",
    );
    const composites = toolMessages.map((message) =>
      JSON.parse(message.content),
    );
    assert.deepEqual(
      composites.map((composite) => composite.total_calls),
      [2, 4, 2],
    );
    assert.ok(
      composites.every(
        (composite) => composite.successful_calls === composite.total_calls,
      ),
    );
    assert.equal(
      ish.validate("agent.run", {
        model: { provider: "openai_chat", name: "schema-only" },
        tools: [
          {
            name: "zip_values",
            operation: "crypto.sha256",
            unfoldable: true,
            unfold_strategy: "zip",
          },
        ],
      }).valid,
      true,
    );
  } finally {
    ish.close();
    await closeMockServer(server);
  }
});

test("Agent enforces the shared max_unfolded_calls limit before callback dispatch", async () => {
  const ish = new IshClient();
  const hostCalls = [];
  const server = createServer(async (request, response) => {
    for await (const _chunk of request) {
      /* consume provider request */
    }
    response.writeHead(200, { "content-type": "application/json" });
    response.end(
      JSON.stringify({
        choices: [
          {
            message: {
              role: "assistant",
              content: null,
              tool_calls: [
                {
                  id: "too-many",
                  type: "function",
                  function: {
                    name: "batch_values",
                    arguments: JSON.stringify({ values: ["a", "b", "c"] }),
                  },
                },
              ],
            },
          },
        ],
        usage: { prompt_tokens: 1, completion_tokens: 1 },
      }),
    );
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  try {
    const agent = new Agent({
      model: {
        provider: "openai_chat",
        name: "fanout-limit-test",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`,
        retry_attempts: 0,
      },
      max_unfolded_calls: 2,
      tools: [
        {
          name: "batch_values",
          parameters: {
            type: "object",
            properties: {
              values: { type: "array", items: { type: "string" } },
            },
          },
          unfoldable: true,
          execute: (args) => {
            hostCalls.push(args.values);
            return "ok";
          },
        },
      ],
    });
    await assert.rejects(
      agent.run("Exercise fan-out limit."),
      /FanOutLimitExceededError: Unfolded calls count \(3\) exceeds limit of 2/,
    );
    assert.deepEqual(hostCalls, []);
  } finally {
    ish.close();
    await closeMockServer(server);
  }
});

test("Agent counts host callback exceptions as recoverable failed fan-out children", async () => {
  const ish = new IshClient();
  const server = createServer(async (request, response) => {
    for await (const _chunk of request) {
      /* consume provider request */
    }
    const call = (server.requestCount = (server.requestCount ?? 0) + 1);
    const message =
      call === 1
        ? {
            role: "assistant",
            content: null,
            tool_calls: [
              {
                id: "recoverable-call",
                type: "function",
                function: {
                  name: "process_values",
                  arguments: JSON.stringify({ values: ["bad", "good"] }),
                },
              },
            ],
          }
        : { role: "assistant", content: "recovered" };
    response.writeHead(200, { "content-type": "application/json" });
    response.end(
      JSON.stringify({
        choices: [{ message }],
        usage: { prompt_tokens: 1, completion_tokens: 1 },
      }),
    );
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  try {
    const agent = new Agent({
      model: {
        provider: "openai_chat",
        name: "fanout-error-test",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`,
        retry_attempts: 0,
      },
      tools: [
        {
          name: "process_values",
          parameters: {
            type: "object",
            properties: {
              values: { type: "array", items: { type: "string" } },
            },
          },
          unfoldable: true,
          execute: ({ values }) => {
            if (values === "bad") throw new Error("bad input");
            return `processed ${values}`;
          },
        },
      ],
    });
    const result = await agent.run("Process both values.");
    const composite = JSON.parse(
      result.history.find((message) => message.role === "tool").content,
    );
    assert.equal(result.content, "recovered");
    assert.equal(composite.successful_calls, 1);
    assert.equal(composite.failed_calls, 1);
    assert.equal(composite.results[0].status, "error");
    assert.match(composite.results[0].error, /bad input/);
    assert.equal(composite.results[1].status, "success");
  } finally {
    ish.close();
    await closeMockServer(server);
  }
});

test("Agent approval gate blocks an unfolded host callback before child dispatch", async () => {
  const ish = new IshClient();
  let hostCalls = 0;
  const server = createServer(async (request, response) => {
    for await (const _chunk of request) {
      /* consume provider request */
    }
    response.writeHead(200, { "content-type": "application/json" });
    response.end(
      JSON.stringify({
        choices: [
          {
            message: {
              role: "assistant",
              content: null,
              tool_calls: [
                {
                  id: "approval-call",
                  type: "function",
                  function: {
                    name: "protected_batch",
                    arguments: JSON.stringify({ values: ["a", "b"] }),
                  },
                },
              ],
            },
          },
        ],
        usage: { prompt_tokens: 1, completion_tokens: 1 },
      }),
    );
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  try {
    const agent = new Agent({
      model: {
        provider: "openai_chat",
        name: "fanout-approval-test",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`,
        retry_attempts: 0,
      },
      tools: [
        {
          name: "protected_batch",
          parameters: {
            type: "object",
            properties: {
              values: { type: "array", items: { type: "string" } },
            },
          },
          unfoldable: true,
          requires_approval: true,
          execute: () => {
            hostCalls++;
            return "unexpected";
          },
        },
      ],
    });
    await assert.rejects(
      agent.run("Exercise approval gate."),
      /ISH_APPROVAL_REQUIRED:/,
    );
    assert.equal(hostCalls, 0);
  } finally {
    ish.close();
    await closeMockServer(server);
  }
});

test("Agent resumes a completed Rust checkpoint without another model request", async () => {
  const ish = new IshClient();
  const directory = mkdtempSync(join(tmpdir(), "ish-runner-checkpoint-"));
  const databasePath = join(directory, "runner.db");
  const checkpoints = new RunnerCheckpointStore(ish, databasePath);
  let modelCalls = 0;
  const server = createServer(async (request, response) => {
    for await (const _chunk of request) {
      /* consume provider request */
    }
    modelCalls += 1;
    response.writeHead(200, { "content-type": "application/json" });
    response.end(
      JSON.stringify({
        choices: [
          { message: { role: "assistant", content: "checkpoint result" } },
        ],
        usage: { prompt_tokens: 1, completion_tokens: 1 },
      }),
    );
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  try {
    const agent = new Agent({
      model: {
        provider: "openai_chat",
        name: "checkpoint-model",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`,
        retry_attempts: 0,
      },
      persistence_handle: checkpoints.handle,
      checkpoint_run_id: "checkpoint-run",
      execution_fingerprint: "checkpoint-model-v1",
    });
    const first = await agent.run("Resume this result.");
    const resumed = await agent.run("Resume this result.", {
      resume_checkpoint: true,
    });
    assert.equal(first.content, "checkpoint result");
    assert.equal(resumed.content, first.content);
    assert.equal(modelCalls, 1);
    assert.equal(checkpoints.get("checkpoint-run")?.status, "completed");
  } finally {
    checkpoints.close();
    ish.close();
    await closeMockServer(server);
    rmSync(directory, { recursive: true, force: true });
  }
});

test("Agent resumes a reconciled model-in-flight checkpoint", async () => {
  const ish = new IshClient();
  const directory = mkdtempSync(join(tmpdir(), "ish-runner-reconcile-"));
  const checkpoints = new RunnerCheckpointStore(
    ish,
    join(directory, "runner.db"),
  );
  let modelCalls = 0;
  const server = createServer(async (request, response) => {
    for await (const _chunk of request) {
      /* consume provider request */
    }
    modelCalls += 1;
    response.writeHead(modelCalls === 1 ? 503 : 200, {
      "content-type": "application/json",
    });
    response.end(
      JSON.stringify(
        modelCalls === 1
          ? {
              error: {
                message: "fixture outage; no model result was received",
              },
            }
          : {
              choices: [
                { message: { role: "assistant", content: "recovered result" } },
              ],
              usage: { prompt_tokens: 1, completion_tokens: 1 },
            },
      ),
    );
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  try {
    const agent = new Agent({
      model: {
        provider: "openai_chat",
        name: "reconcile-model",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`,
        retry_attempts: 0,
      },
      persistence_handle: checkpoints.handle,
      checkpoint_run_id: "reconcile-run",
      execution_fingerprint: "reconcile-model-v1",
    });
    await assert.rejects(agent.run("Recover after provider failure."));
    const uncertain = checkpoints.get("reconcile-run");
    assert.equal(uncertain.status, "model_in_flight");
    const state = JSON.parse(uncertain.state_json);
    const ready = checkpoints.reconcile(
      "reconcile-run",
      uncertain.revision,
      uncertain.sequence + 1,
      { ...state, sequence: uncertain.sequence + 1 },
    );
    assert.equal(ready.status, "ready");
    const resumed = await agent.run("Recover after provider failure.", {
      resume_checkpoint: true,
    });
    assert.equal(resumed.content, "recovered result");
    assert.equal(modelCalls, 2);
    assert.equal(checkpoints.get("reconcile-run").status, "completed");
  } finally {
    checkpoints.close();
    ish.close();
    await closeMockServer(server);
    rmSync(directory, { recursive: true, force: true });
  }
});

test("Agent forwards Rust history, session persistence, and W3C trace context", async () => {
  const ish = new IshClient();
  const persistence = new PersistenceStore(ish);
  const requests = [];
  const server = createServer(async (request, response) => {
    let requestBody = "";
    for await (const chunk of request) requestBody += chunk.toString("utf8");
    requests.push(JSON.parse(requestBody));
    response.writeHead(200, { "content-type": "application/json" });
    response.end(
      JSON.stringify({
        choices: [
          {
            message: {
              role: "assistant",
              content: `response-${requests.length}`,
            },
          },
        ],
        usage: { prompt_tokens: 1, completion_tokens: 1 },
      }),
    );
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  try {
    const model = {
      provider: "openai_chat",
      name: "session-test-model",
      api_key: "test",
      base_url: `http://127.0.0.1:${server.address().port}/v1`,
      retry_attempts: 0,
    };
    const traceparent =
      "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
    const firstAgent = new Agent({
      model,
      persistence_handle: persistence.handle,
      session_id: "shared-session",
      history: [{ role: "assistant", content: "earlier conversation" }],
      trace_context: { traceparent, tracestate: "vendor=value" },
    });
    const first = await firstAgent.run("First session prompt.");
    const second = await new Agent({
      model,
      persistence_handle: persistence.handle,
      session_id: "shared-session",
    }).run("Second session prompt.");
    assert.equal(first.content, "response-1");
    assert.equal(first.trace_id, "4bf92f3577b34da6a3ce929d0e0e4736");
    assert.ok(
      requests[0].messages.some(
        (message) => message.content === "earlier conversation",
      ),
    );
    assert.equal(second.content, "response-2");
    assert.ok(
      requests[1].messages.some(
        (message) => message.content === "First session prompt.",
      ),
    );
    assert.ok(
      requests[1].messages.some((message) => message.content === "response-1"),
    );
    assert.ok(
      requests[1].messages.some(
        (message) => message.content === "Second session prompt.",
      ),
    );
    assert.ok(persistence.getSessionMessages("shared-session").length >= 4);
    const spans = persistence.listSpans("4bf92f3577b34da6a3ce929d0e0e4736");
    const runSpan = spans.find((span) => span.entity_type === "agent_run");
    assert.equal(runSpan.parent_span_id, "00f067aa0ba902b7");
  } finally {
    persistence.close();
    ish.close();
    await closeMockServer(server);
  }
});

test("IshClient synchronous stream shares persistence handles with invoke", async () => {
  const ish = new IshClient();
  const persistence = ish.invoke("persistence.create", { mode: "Memory" });
  const endpoint = spawn(
    process.execPath,
    [
      "-e",
      [
        "const http = require('node:http');",
        "const server = http.createServer((req, res) => { req.resume(); req.on('end', () => {",
        "res.writeHead(200, { 'content-type': 'application/json' });",
        "res.end('data: ' + JSON.stringify({ choices: [{ delta: { content: 'streamed' } }] }) + '\\n\\n' +",
        "'data: ' + JSON.stringify({ choices: [{ delta: {}, finish_reason: 'stop' }], usage: { prompt_tokens: 1, completion_tokens: 1 } }) + '\\n\\n' +",
        "'data: [DONE]\\n\\n');",
        "}); });",
        "server.listen(0, '127.0.0.1', () => process.stdout.write(String(server.address().port) + '\\n'));",
      ].join(" "),
    ],
    { stdio: ["ignore", "pipe", "inherit"] },
  );
  const port = await new Promise((resolve, reject) => {
    let output = "";
    endpoint.once("error", reject);
    endpoint.stdout.on("data", (chunk) => {
      output += chunk.toString();
      const parsed = Number(output.trim());
      if (parsed > 0) resolve(parsed);
    });
  });
  try {
    const events = [];
    const result = ish.stream(
      {
        model: {
          provider: "openai_chat",
          name: "sync-stream-model",
          api_key: "test",
          base_url: `http://127.0.0.1:${port}/v1`,
          retry_attempts: 0,
        },
        system_prompt: "You are a helpful assistant.",
        user_prompt: "Stream and persist this run.",
        persistence_handle: persistence.handle,
      },
      (event) => events.push(event),
    );
    assert.equal(result.content, "streamed");
    assert.ok(events.length > 0);
    const traces = ish.invoke("persistence.trace.list", {
      handle: persistence.handle,
    });
    assert.equal(traces.traces.length, 1);
    assert.equal(traces.traces[0].input_prompt, "Stream and persist this run.");
    const token = ish.createCancellationToken();
    try {
      const cancelableResult = ish.streamCancelable(
        {
          model: {
            provider: "openai_chat",
            name: "sync-stream-model",
            api_key: "test",
            base_url: `http://127.0.0.1:${port}/v1`,
            retry_attempts: 0,
          },
          system_prompt: "You are a helpful assistant.",
          user_prompt: "Stream through the cancellation path.",
          persistence_handle: persistence.handle,
        },
        () => {},
        token,
      );
      assert.equal(cancelableResult.content, "streamed");
      const allTraces = ish.invoke("persistence.trace.list", {
        handle: persistence.handle,
      });
      assert.equal(allTraces.traces.length, 2);
      assert.equal(
        allTraces.traces[1].input_prompt,
        "Stream through the cancellation path.",
      );
    } finally {
      ish.freeCancellationToken(token);
    }
  } finally {
    ish.invoke("handle.close", { handle: persistence.handle });
    ish.close();
    endpoint.kill();
  }
});

test("Agent accepts shared preset, sovereign, and speculative-draft options", () => {
  const agent = new Agent({
    preset: "nano",
    sovereign: true,
    speculative_draft_model: { provider: "openai_chat", name: "gpt-4o-mini" },
    speculative_gate: "read_only",
  });
  assert.ok(agent);
});

test("ModelCascade builds the Rust provider-fallback model configuration", () => {
  const cascade = new ModelCascade([
    {
      provider: "openai_chat",
      name: "primary",
      base_url: "http://primary/v1",
      temperature: 0.2,
      timeout: 12,
      max_output_tokens: 256,
      store: true,
      extra_headers: { "X-Request-Tag": "typed" },
      extra_body: { metadata: "test" },
      stream_options_include_usage: true,
      anthropic_prompt_caching: true,
      prompt_cost_per_million_tokens: 1.25,
      completion_cost_per_million_tokens: 2.5,
      cached_prompt_cost_per_million_tokens: 0.2,
      cache_write_cost_per_million_tokens: 0.4,
      cost_rate_provenance: {
        source: "provider",
        revision: "test",
        expires_at_unix: 1800000000,
      },
    },
    {
      provider: "anthropic",
      name: "backup",
      api_key: "test-key",
      retry_attempts: 2,
      reasoning_effort: "low",
    },
  ]);
  assert.deepEqual(cascade.toModelOptions(), {
    providers: [
      {
        provider: "openai_chat",
        base_url: "http://primary/v1",
        temperature: 0.2,
        timeout: 12,
        max_output_tokens: 256,
        store: true,
        extra_headers: { "X-Request-Tag": "typed" },
        extra_body: { metadata: "test" },
        stream_options_include_usage: true,
        anthropic_prompt_caching: true,
        prompt_cost_per_million_tokens: 1.25,
        completion_cost_per_million_tokens: 2.5,
        cached_prompt_cost_per_million_tokens: 0.2,
        cache_write_cost_per_million_tokens: 0.4,
        cost_rate_provenance: {
          source: "provider",
          revision: "test",
          expires_at_unix: 1800000000,
        },
        model: "primary",
      },
      {
        provider: "anthropic",
        api_key: "test-key",
        retry_attempts: 2,
        reasoning_effort: "low",
        model: "backup",
      },
    ],
  });
  assert.ok(new Agent({ model: cascade }));
  assert.throws(() => new ModelCascade([]), /at least one provider/);
  const ish = new IshClient();
  try {
    const validation = ish.invoke("abi.validate", {
      operation: "agent.run",
      payload: {
        model: cascade.toModelOptions(),
        system_prompt: "system",
        user_prompt: "prompt",
      },
    });
    assert.equal(validation.valid, true);
  } finally {
    ish.close();
  }
  assert.equal(
    new ModelCascade([{ name: "defaulted" }]).providers[0].provider,
    undefined,
  );
  assert.throws(
    () => new ModelCascade([{ name: "outer", providers: [] }]),
    /cannot themselves be cascades/,
  );
});

test("AG-UI event validation and SSE serialization use Rust across the SDK", async () => {
  const ish = new IshClient();
  const event = new AGUIEvent(
    ish,
    "thought",
    "Analyzing query requirements...",
    1.25,
  );
  assert.equal(
    event.toSse(),
    'event: thought\ndata: {"event_type": "thought", "data": "Analyzing query requirements...", "timestamp": 1.25}\n\n',
  );
  const defaultedEvent = new AGUIEvent(ish, "status", { state: "ready" });
  assert.ok(Number.isFinite(defaultedEvent.timestamp) && defaultedEvent.timestamp > 0);
  assert.ok(defaultedEvent.toSse().includes(`"timestamp": ${defaultedEvent.timestamp}`));
  assert.throws(
    () => new AGUIEvent(ish, "unknown", null),
    /Unsupported AG-UI event type/,
  );
  const stream = new AGUIStream(ish);
  stream.emit("token", "Hello");
  stream.close();
  const emitted = [];
  for await (const item of stream) emitted.push(item.eventType);
  assert.deepEqual(emitted, ["token"]);
  ish.close();
});

test("loads a compatible ABI and invokes Rust operations", () => {
  const ish = new IshClient();
  try {
    assert.equal(ish.abiVersion.major, 1);
    assert.ok(ish.abiVersion.minor >= 15);

    const digest = ish.invoke("crypto.sha256", { text: "hello" });
    assert.equal(
      digest.sha256,
      "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824",
    );

    const schema = ish.invoke("abi.schema", { operation: "agent.run" });
    assert.equal(schema.operation, "agent.run");
    assert.equal(schema.schema.request_schema.type, "object");
  } finally {
    ish.close();
  }
});

test("maps Rust error envelopes into JavaScript errors", () => {
  const ish = new IshClient();
  try {
    assert.throws(
      () => ish.invoke("operation.does_not_exist"),
      /unknown|Unknown|not found/i,
    );
  } finally {
    ish.close();
  }
});

test("SkillCatalog wraps the Rust skill operations", () => {
  const ish = new IshClient();
  const catalog = new SkillCatalog(ish);
  try {
    catalog.register(
      "incident-review",
      "Review an incident",
      "Check the timeline and evidence.",
    );
    assert.equal(
      catalog.get("incident-review"),
      "Check the timeline and evidence.",
    );
    assert.deepEqual(catalog.search("incident"), ["incident-review"]);
    assert.match(catalog.catalogPrompt(), /incident-review/);
    assert.equal(
      catalog.catalogPrompt(40, "compact"),
      "## Available Skills (use `read_skill(name)`)\n- `incident-review`: Review an incident",
    );
    assert.throws(
      () => catalog.catalogPrompt(40, "unknown"),
      /Unsupported skill catalog format/,
    );
    const activatedSkill = catalog.activate("incident-review", ["legacy"], 1);
    assert.deepEqual(activatedSkill, {
      name: "incident-review",
      description: "Review an incident",
      content: "Check the timeline and evidence.",
      active_skills: ["incident-review"],
      evicted: ["legacy"],
    });
    const activated = catalog.activationTransition(["alpha", "beta"], "gamma", {
      maxActive: 2,
    });
    assert.deepEqual(activated, {
      active_skills: ["beta", "gamma"],
      evicted: ["alpha"],
    });
    const deactivated = catalog.activationTransition(
      activated.active_skills,
      "beta",
      { action: "deactivate" },
    );
    assert.deepEqual(deactivated, { active_skills: ["gamma"], evicted: [] });
    const tools = catalog.agentTools({ maxActive: 1 });
    assert.deepEqual(
      tools.map((tool) => tool.name),
      ["search_skills", "read_skill", "activate_skill"],
    );
    assert.deepEqual(
      tools.map((tool) => tool.operation),
      ["skills.search", "skills.get", "skills.activate"],
    );
    assert.equal(tools[0].base_payload.handle.length > 0, true);
    assert.equal(tools[2].base_payload.max_active, 1);
    assert.equal(typeof tools[0].execute, "function");
    assert.match(tools[0].execute({ query: "incident" }), /incident-review/);
    const currentActivation = catalog.activateCurrent("incident-review", 1);
    assert.deepEqual(currentActivation.active_skills, ["incident-review"]);
    catalog.register("deployment", "Deploy safely", "Use a rollback plan.");
    const deployment = catalog.activateCurrent("deployment", 1);
    assert.deepEqual(deployment.active_skills, ["deployment"]);
    assert.deepEqual(deployment.evicted, ["incident-review"]);
    assert.deepEqual(catalog.activeSkills(), ["deployment"]);
    assert.deepEqual(catalog.deactivateCurrent("deployment"), []);
    const searchPath = mkdtempSync(join(tmpdir(), "ish-skills-"));
    try {
      mkdirSync(join(searchPath, "deployment"));
      writeFileSync(
        join(searchPath, "deployment", "SKILL.md"),
        "---\nname: deployment\ndescription: Release safety checks\n---\nVerify the rollback plan.",
      );
      assert.deepEqual(catalog.addSearchPath(searchPath).loaded, [
        "deployment",
      ]);
      assert.equal(catalog.get("deployment"), "Verify the rollback plan.");
      assert.equal(catalog.remove("deployment"), true);
      assert.equal(catalog.get("deployment"), undefined);
    } finally {
      rmSync(searchPath, { recursive: true, force: true });
    }
    const parsed = catalog.parseMarkdown(
      "---\nname: incident-review\ndescription: Review an incident\n---\nSteps",
    );
    assert.equal(parsed.frontmatter.name, "incident-review");
    assert.equal(parsed.body, "Steps");
  } finally {
    catalog.close();
    ish.close();
  }
});

test("MemoryStore wraps the Rust scoped memory operations", () => {
  const ish = new IshClient();
  const memory = new MemoryStore(ish);
  try {
    memory.store(
      "crimson-router",
      "Preserve the crimson router configuration.",
      "ops",
    );
    assert.equal(
      memory.get("crimson-router", "ops"),
      "Preserve the crimson router configuration.",
    );
    const result = memory.search("crimson-router", "ops");
    assert.equal(result.entries.length, 1);
    assert.equal(result.entries[0].key, "crimson-router");
    assert.match(result.promptBlock, /crimson-router/);
    assert.equal(
      memory.recallFormatted("crimson-router", "ops"),
      "[OPS] crimson-router: Preserve the crimson router configuration.",
    );
    assert.match(memory.systemPromptBlock(), /recall_memory/);
    const tools = memory.agentTools();
    assert.deepEqual(
      tools.map((tool) => tool.name),
      ["recall_memory", "persist_memory"],
    );
    assert.equal(typeof tools[0].execute, "function");
    assert.equal(
      tools[0].execute({ query: "crimson-router", scope: "ops" }),
      "[OPS] crimson-router: Preserve the crimson router configuration.",
    );
    assert.equal(tools[1].mutates, true);
    memory.clear();
    assert.equal(memory.get("crimson-router", "ops"), undefined);
  } finally {
    memory.close();
    ish.close();
  }
});

test("ContextStore and MemoryStore can persist through SQLite across handle reopen", () => {
  const ish = new IshClient();
  const dbDirectory = mkdtempSync(join(tmpdir(), "ish-state-persistence-"));
  const dbPath = join(dbDirectory, "state.sqlite");
  let persistence = new PersistenceStore(ish, { path: dbPath, mode: "DiskSync" });
  let context;
  let memory;
  try {
    context = new ContextStore(ish, undefined, { persistence, namespace: "ctx-test" });
    memory = new MemoryStore(ish, "team", { persistence, namespace: "mem-test" });
    context.set("release", { version: "0.1.0" }, { author: "test" });
    memory.store("deployment", "staging uses region east", "ops");
    context.close();
    context = undefined;
    memory.close();
    memory = undefined;
    persistence.close();

    persistence = new PersistenceStore(ish, { path: dbPath, mode: "DiskSync" });
    context = new ContextStore(ish, undefined, { persistence, namespace: "ctx-test" });
    memory = new MemoryStore(ish, "team", { persistence, namespace: "mem-test" });
    assert.deepEqual(context.get("release").value, { version: "0.1.0" });
    assert.equal(memory.get("deployment", "ops"), "staging uses region east");
  } finally {
    context?.close();
    memory?.close();
    persistence.close();
    ish.close();
    rmSync(dbDirectory, { recursive: true, force: true });
  }
});

test("persistent ContextStore and MemoryStore require persistence and namespace together", () => {
  const ish = new IshClient();
  const persistence = new PersistenceStore(ish);
  try {
    assert.throws(
      () => new ContextStore(ish, undefined, { persistence }),
      /persistence_handle and namespace must be provided together/,
    );
    assert.throws(
      () => new MemoryStore(ish, "team", { namespace: "missing-persistence" }),
      /persistence_handle and namespace must be provided together/,
    );
    assert.throws(
      () => new MemoryStore(ish, "team", { persistence, namespace: "" }),
      /persistence_handle and namespace must not be empty/,
    );
    assert.throws(
      () => new ContextStore(ish, undefined, { persistence, namespace: "  " }),
      /persistence_handle and namespace must not be empty/,
    );
  } finally {
    persistence.close();
    ish.close();
  }
});

test("ContextStore wraps Rust context and document retrieval operations", () => {
  const ish = new IshClient();
  const storageDirectory = mkdtempSync(join(tmpdir(), "ish-context-storage-"));
  const context = new ContextStore(ish, storageDirectory);
  try {
    context.setHostValue("   ", { hostOnly: true });
    assert.deepEqual(context.getHostValue("   "), { hostOnly: true });
    context.set(
      "service-config",
      { service: { name: "catalog-api", port: 8123 } },
      { author: "test" },
    );
    assert.equal(context.has("service-config"), true);
    assert.equal(
      context.get("service-config").value.service.name,
      "catalog-api",
    );
    const contextTools = context.agentTools("reviewer", "service-config");
    assert.equal(contextTools.length, 9);
    assert.equal(contextTools[0].name, "blackboard");
    assert.equal(contextTools[0].operation, "context.blackboard.action");
    assert.equal(contextTools[0].base_payload.default_key, "service-config");
    assert.equal(typeof contextTools[0].execute, "function");
    assert.match(contextTools[0].execute({ action: "inspect" }), /catalog-api/);
    assert.match(context.inspectDocument("service-config"), /catalog-api/);
    assert.match(
      context.searchDocument("service-config", "catalog-api"),
      /catalog-api/,
    );
    context.set(
      "release-notes",
      "Alpha released on Monday. Beta is scheduled for Friday.",
    );
    assert.match(
      context.compareDocument("release-notes", [
        { label: "alpha", query: "Alpha released Monday" },
        { label: "beta", query: "Beta scheduled Friday" },
      ]),
      /alpha/,
    );
    context.set("notes", "# Plan\nalpha\nbeta\n");
    assert.match(context.readFormattedSlice("notes", 2, 2), /2 \| alpha/);
    assert.match(context.searchFormatted("notes", "beta"), /Match at line 3:/);
    assert.match(context.listFormatted(), /- notes: 3 lines/);
    assert.equal(context.append("notes", "gamma"), 2);
    assert.match(context.readLines("notes", 2, 2).content, /beta/);
    assert.match(context.readLines("notes").content, /Plan/);
    context.set("byte-defaults", "Hello 🌍 World!");
    assert.equal(context.readBytes("byte-defaults").content, "Hello 🌍 World!");
    assert.equal(context.grep("notes", "gamma")[0].line_text, "gamma");
    assert.match(context.listSections("notes"), /Plan/);
    assert.match(context.section("notes", "Plan"), /alpha/);
    context.set("json-config", { service: { name: "ledger" } });
    assert.match(context.project("json-config", "service.name"), /ledger/);
    context.patch("json-config", "service.name", "catalog");
    assert.equal(context.get("json-config").value.service.name, "catalog");
    assert.match(context.prompt(), /service-config/);
    assert.equal(context.set("revisioned", "value", { expectedRev: 0 }), 1);
    assert.throws(
      () => context.set("revisioned", "stale", { expectedRev: 0 }),
      /revision|conflict/i,
    );
    assert.equal(context.set("revisioned", "updated", { expectedRev: 1 }), 2);
    assert.throws(() => context.delete("revisioned", 1), /revision|conflict/i);
    assert.equal(context.delete("revisioned", 2), true);
    assert.equal(context.set("revisioned-lines", "one\ntwo"), 1);
    assert.equal(context.append("revisioned-lines", "three", "system", 1), 2);
    assert.throws(
      () => context.append("revisioned-lines", "stale", "system", 1),
      /revision|conflict/i,
    );
    assert.equal(
      context.replaceLines("revisioned-lines", 3, 3, "four", "system", 2),
      3,
    );
    assert.throws(
      () =>
        context.replaceLines("revisioned-lines", 1, 1, "stale", "system", 2),
      /revision|conflict/i,
    );
    assert.equal(context.set("revisioned-json", { state: "draft" }), 1);
    assert.equal(
      context.patch("revisioned-json", "state", "reviewed", "system", 1),
      2,
    );
    assert.throws(
      () => context.patch("revisioned-json", "state", "stale", "system", 1),
      /revision|conflict/i,
    );
    assert.equal(context.get("revisioned-json").value.state, "reviewed");
    assert.ok(
      context
        .checkStoragePath("nested/result.txt")
        .replaceAll("\\", "/")
        .endsWith("/nested/result.txt"),
    );
    context.writeFile("nested/result.txt", "written by Rust");
    assert.equal(context.readFile("nested/result.txt"), "written by Rust");
    assert.ok(
      context
        .listFiles()
        .some((name) => name.replaceAll("\\", "/").endsWith("nested/result.txt")),
    );
    assert.throws(
      () => context.writeFile("../escape.txt", "denied"),
      /Access outside storage_dir is denied/,
    );
    assert.equal(context.delete("service-config"), true);
    assert.equal(context.has("service-config"), false);
  } finally {
    context.close();
    ish.close();
    rmSync(storageDirectory, { recursive: true, force: true });
  }
});

test("DocumentIndex matches the Python standalone progressive retrieval facade", () => {
  const ish = new IshClient();
  const index = new DocumentIndex(
    ish,
    "# Findings\nThe amber relay failed after deployment.\n",
  );
  try {
    assert.match(index.inspect(), /Findings/);
    assert.match(index.search("amber relay failure"), /amber relay/);
    assert.match(
      index.compare([{ label: "relay", query: "amber relay failed" }]),
      /relay/,
    );
    assert.match(index.read({ start_line: 2, end_line: 2 }), /amber relay/);
    assert.ok(index.stats().source_characters > 0);
  } finally {
    index.close();
    ish.close();
  }
});

test("ProgressiveContext exposes the same single Rust Blackboard tool as Python", async () => {
  const ish = new IshClient();
  const context = new ContextStore(ish);
  try {
    context.set("shared-doc", "# Summary\nThe cobalt pump failed.");
    const tools = new ProgressiveContext(context, "shared-doc").getTools(
      "reviewer",
    );
    assert.equal(tools.length, 1);
    assert.equal(tools[0].name, "blackboard");
    assert.equal(tools[0].operation, "context.blackboard.action");
    assert.equal(tools[0].base_payload?.default_key, "shared-doc");
    assert.match(tools[0].description ?? "", /progressively/i);
    assert.match(
      String(await tools[0].execute?.({ action: "inspect" })),
      /cobalt pump/,
    );
  } finally {
    context.close();
    ish.close();
  }
});

test("Agent.run dispatches Rust-backed context tools through their creating IshClient", async () => {
  const ish = new IshClient();
  const context = new ContextStore(ish);
  context.set("agent-doc", {
    body: "context handle remains available during tool dispatch",
  });
  let requests = 0;
  const server = createServer(async (_request, response) => {
    for await (const _chunk of _request) {
      /* consume request body */
    }
    requests += 1;
    const body =
      requests === 1
        ? {
            choices: [
              {
                message: {
                  role: "assistant",
                  content: null,
                  tool_calls: [
                    {
                      id: "call_context_inspect",
                      type: "function",
                      function: {
                        name: "blackboard",
                        arguments: JSON.stringify({ action: "list" }),
                      },
                    },
                  ],
                },
              },
            ],
            usage: { prompt_tokens: 1, completion_tokens: 1 },
          }
        : {
            choices: [
              {
                message: { role: "assistant", content: "inspection complete" },
              },
            ],
            usage: { prompt_tokens: 1, completion_tokens: 1 },
          };
    response.writeHead(200, { "content-type": "application/json" });
    response.end(JSON.stringify(body));
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  try {
    const agent = new Agent({
      name: "reviewer",
      model: {
        provider: "openai_chat",
        name: "test-model",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`,
      },
      context,
      max_turns: 3,
    });
    const result = await agent.run("Inspect the agent document.");
    assert.equal(result.content, "inspection complete");
    assert.equal(result.tool_calls_count, 1);
    assert.equal(requests, 2);
    const toolResult = result.history.find(
      (message) => message.role === "tool",
    );
    assert.match(toolResult.content, /agent-doc/);
  } finally {
    context.close();
    ish.close();
    await closeMockServer(server);
  }
});

test("ContextCompactor and BM25Index expose Python's Rust-backed retrieval utilities", () => {
  const ish = new IshClient();
  const index = new BM25Index(ish);
  try {
    const messages = Array.from({ length: 8 }, (_, index) => ({
      role: "user",
      content: `message ${index}`,
    }));
    const compacted = ContextCompactor.compact(ish, messages, {
      max_messages: 4,
      keep_first: 1,
      keep_last: 2,
    });
    assert.ok(compacted.length <= 4);
    assert.equal(compacted[0].content, "message 0");
    assert.equal(compacted.at(-1).content, "message 7");
    index.addDocument("router deployment rollback steps", {
      source: "runbook",
    });
    assert.equal(
      index.search("deployment rollback")[0].metadata.source,
      "runbook",
    );
  } finally {
    index.close();
    ish.close();
  }
});

test("ContextOffloader uses the shared Rust output offload operation", () => {
  const ish = new IshClient();
  const directory = mkdtempSync(join(tmpdir(), "ish-offload-"));
  try {
    assert.equal(
      new PromptAssembler(ish).assemble(
        "Base rules",
        [{ name: "researcher", description: "Find sources" }],
        [{ key: "ticket", value: "T-42" }],
        "Context tools available",
      ),
      "Base rules\n\n### Available Subagents\nDelegate to subagents using the `task` tool:\n- `researcher`: Find sources\n\n### Shared Context: `ticket`\nT-42\n\nContext tools available",
    );
    assert.deepEqual(markPromptCacheable(ish, "stable instructions"), {
      type: "text",
      text: "stable instructions",
      cache_control: { type: "ephemeral" },
    });
    assert.equal(
      ContextOffloader.offload(ish, "short", { max_bytes: 10, directory }),
      null,
    );
    const result = ContextOffloader.offload(ish, "x".repeat(2048), {
      max_bytes: 16,
      directory,
      entity_name: "review",
      span_id: "large-output",
      preview_chars: 8,
    });
    assert.match(result, /Output truncated: 2048 bytes offloaded/);
    assert.match(result, /Preview:\nx{8}/);
    // Rust formats this as `file://` followed by the native absolute path;
    // on Windows that suffix is a drive path, not an encoded file URL.
    const filePath = result.match(/file:\/\/([^\]]+)/)?.[1];
    assert.ok(filePath, `expected an offloaded file path in: ${result}`);
    assert.ok(existsSync(filePath), `expected offloaded file to exist: ${filePath}`);
  } finally {
    ish.close();
    rmSync(directory, { recursive: true, force: true });
  }
});

test("plan, cycle detection, metrics, and guardrails use the shared Rust implementations", () => {
  const ish = new IshClient();
  const plan = new Plan(ish);
  const cycles = new CycleDetector(ish, { max_repeated_calls: 2 });
  const metrics = new Metrics(ish);
  const guardrails = new GuardrailChecker(ish, ["rm -rf"]);
  try {
    assert.match(
      plan.update([{ id: "1", title: "Inspect", status: "in_progress" }]),
      /Inspect/,
    );
    plan.update([
      {
        step: "inspect",
        description: "Inspect repository",
        status: "in_progress",
        details: "Read code",
      },
      { task: "Verify behavior", status: "invalid" },
    ]);
    assert.deepEqual(plan.steps(), [
      {
        id: "inspect",
        title: "Inspect repository",
        status: "in_progress",
        notes: "Read code",
      },
      { id: "2", title: "Verify behavior", status: "pending", notes: null },
    ]);
    assert.match(plan.toMarkdown(), /Inspect/);
    const updatePlan = plan.agentTools()[0];
    assert.equal(updatePlan.operation, "plan.update");
    assert.equal(updatePlan.base_payload.handle.length > 0, true);
    assert.match(
      updatePlan.execute({ steps: [{ title: "Verify" }] }),
      /Verify/,
    );
    assert.equal(cycles.record("lookup", "same").cycle, false);
    assert.equal(cycles.record("lookup", "same").cycle, true);
    metrics.recordCall("tool", 2.5);
    metrics.recordError();
    assert.equal(metrics.snapshot().calls.tool, 1);
    assert.ok(guardrails.check("rm -rf /tmp/data"));
  } finally {
    guardrails.close();
    metrics.close();
    cycles.close();
    plan.close();
    ish.close();
  }
});

test("A2A and ACP wrappers keep protocol state in Rust and execute host callbacks", async () => {
  const ish = new IshClient();
  const a2a = new A2ARouter(ish);
  const acp = new ACPServer(ish, async (prompt) => `handled: ${prompt}`);
  try {
    a2a.registerEndpoint(
      "worker",
      async (message) => `received: ${message.payload.task}`,
    );
    const answer = await a2a.request("client", "worker", "delegate", {
      task: "review",
    });
    assert.equal(answer, "received: review");
    assert.equal(a2a.history().length, 1);
    const initialized = await acp.handleMessage(
      JSON.stringify({ jsonrpc: "2.0", id: 1, method: "initialize" }),
    );
    assert.equal(initialized.result.capabilities.sessions, true);
    const created = await acp.handleMessage(
      JSON.stringify({ jsonrpc: "2.0", id: 2, method: "session/create" }),
    );
    const sessionId = created.result.sessionId;
    const response = await acp.handleMessage(
      JSON.stringify({
        jsonrpc: "2.0",
        id: 3,
        method: "session/prompt",
        params: { sessionId, prompt: "check build" },
      }),
    );
    assert.equal(response.result.response, "handled: check build");
    assert.equal(acp.sessionStatus(sessionId), "ready");
  } finally {
    acp.close();
    a2a.close();
    ish.close();
  }
});

test("AgentsMdMemory wraps Rust load and append operations", () => {
  const ish = new IshClient();
  const directory = mkdtempSync(join(tmpdir(), "ish-agents-md-"));
  const memory = new AgentsMdMemory(ish, join(directory, "AGENTS.md"));
  try {
    memory.append("# Shared guidance");
    memory.appendPitfall("Do not skip validation", "Deployment workflow");
    assert.match(memory.load(), /Shared guidance/);
    assert.match(memory.load(), /Do not skip validation/);
  } finally {
    memory.close();
    ish.close();
    rmSync(directory, { recursive: true, force: true });
  }
});

test("object and blob tables round-trip binary values through Rust", () => {
  const ish = new IshClient();
  const objects = new ObjectTable(ish);
  const blobs = new BlobTable(ish);
  try {
    const binary = Uint8Array.from([0, 127, 255, 10]);
    const objectRef = objects.store(binary);
    assert.deepEqual(Array.from(objects.get(objectRef) ?? []), Array.from(binary));

    const blob = blobs.store("shared blob", {
      mime_type: "text/plain",
      filename: "sample.txt",
    });
    assert.equal(
      new TextDecoder().decode(blobs.get(blob.reference)),
      "shared blob",
    );
    assert.equal(blobs.metadata(blob.reference).filename, "sample.txt");
    assert.equal(objects.delete(objectRef), true);
    assert.equal(blobs.delete(blob.reference), true);
  } finally {
    objects.close();
    blobs.close();
    ish.close();
  }
});

test("LwwScratchpad uses Rust merge semantics", () => {
  const ish = new IshClient();
  const scratchpad = new LwwScratchpad(ish, "node-a");
  try {
    scratchpad.set("status", { phase: "build" }, 10);
    assert.deepEqual(scratchpad.get("status"), { phase: "build" });
    assert.equal(
      scratchpad.merge({
        status: { value: { phase: "test" }, timestamp: 11, node_id: "node-b" },
      }),
      1,
    );
    assert.deepEqual(scratchpad.get("status"), { phase: "test" });
    assert.equal(
      scratchpad.merge({
        status: { value: { phase: "stale" }, timestamp: 9, node_id: "node-z" },
      }),
      0,
    );
    assert.deepEqual(scratchpad.get("status"), { phase: "test" });
    assert.equal(
      scratchpad.merge({
        status: {
          value: { phase: "tie-winner" },
          timestamp: 11,
          node_id: "node-z",
        },
      }),
      1,
    );
    assert.equal(
      scratchpad.merge({
        status: {
          value: { phase: "tie-loser" },
          timestamp: 11,
          node_id: "node-a",
        },
      }),
      0,
    );
    assert.deepEqual(scratchpad.get("status"), { phase: "tie-winner" });
    assert.equal(scratchpad.export().status.node_id, "node-z");
  } finally {
    scratchpad.close();
    ish.close();
  }
});

test("AsyncJobStore exposes the Rust durable delegation state machine", () => {
  const ish = new IshClient();
  const jobs = new AsyncJobStore(ish);
  try {
    const created = jobs.launch("reviewer", "Inspect the change");
    assert.equal(created.status, "running");
    assert.equal(jobs.get(created.job_id).prompt, "Inspect the change");
    assert.equal(jobs.list().length, 1);
    assert.equal(
      jobs.complete(created.job_id, "Looks good").result,
      "Looks good",
    );
    assert.equal(jobs.get(created.job_id).status, "completed");
  } finally {
    jobs.close();
    ish.close();
  }
});

test("DurableWorkflow executes operation-backed steps through Rust", () => {
  const ish = new IshClient();
  const workflow = new DurableWorkflow(ish, "hash-check");
  try {
    const input = { text: "shared workflow" };
    const stepKey = workflow.stepKey("hash", 0, input);
    const outcome = workflow.runStep({
      stepName: "hash",
      operation: "crypto.sha256",
      input,
      stepKey,
    });
    assert.equal(outcome.status, "completed");
    assert.equal(outcome.output.sha256.length, 64);
    assert.equal(workflow.steps().length, 1);
    assert.equal(
      workflow.decideStep("completed", input, outcome.output, input).decision,
      "replay",
    );
    assert.equal(workflow.retryPolicy(2, 0.25, 2, 1).delay_after_failure, 0.25);
  } finally {
    workflow.close();
    ish.close();
  }
});

test("DurableWorkflow omits absent policy options and forwards explicit values", async (t) => {
  const ish = new IshClient();
  const workflow = new DurableWorkflow(ish, "workflow-policy-payload");
  const invoke = t.mock.method(ish, "invoke");
  const require = createRequire(import.meta.url);
  const addon = require(`../native/${process.platform}-${process.arch}/ish_node.node`);
  const runCallback = t.mock.method(addon, "runWorkflowCallbackStepJson");
  try {
    const input = { value: 1 };
    const options = { requiresApproval: false, retries: 0, backoffSeconds: 0, backoffFactor: 1 };
    await workflow.runHostStep("default", input, (value) => value, { stepKey: "default" });
    await workflow.runHostStep("explicit", input, (value) => value, { stepKey: "explicit", ...options });
    const request = {
      handle: JSON.parse(runCallback.mock.calls[0].arguments[0]).handle,
      workflow_id: "workflow-policy-payload",
      input,
    };
    assert.deepEqual(JSON.parse(runCallback.mock.calls[0].arguments[0]), {
      ...request, step_name: "default", step_key: "default",
    });
    assert.deepEqual(JSON.parse(runCallback.mock.calls[1].arguments[0]), {
      ...request, step_name: "explicit", step_key: "explicit",
      requires_approval: false, retries: 0, backoff_seconds: 0, backoff_factor: 1,
    });

    assert.equal(workflow.decideStep(undefined, undefined, undefined, input).decision, "execute");
    workflow.decideStep(undefined, undefined, undefined, input, false);
    assert.equal(workflow.retryPolicy(2, undefined, undefined, 2).delay_after_failure, 1);
    assert.equal(workflow.retryPolicy(2, 0, 1, 2).delay_after_failure, 0);
    assert.deepEqual(invoke.mock.calls.map((call) => call.arguments), [
      ["workflow.step_decision", { input }],
      ["workflow.step_decision", { input, requires_approval: false }],
      ["workflow.retry_policy", { retries: 2, failed_attempt: 2 }],
      ["workflow.retry_policy", { retries: 2, backoff_seconds: 0, backoff_factor: 1, failed_attempt: 2 }],
    ]);
  } finally {
    workflow.close();
    ish.close();
  }
});

test("DurableWorkflow shares implicit positions across operation and host steps", async () => {
  const ish = new IshClient();
  const store = new PersistenceStore(ish, { mode: "Memory" });
  const input = { text: "same input" };
  let calls = 0;
  try {
    for (let run = 0; run < 2; run++) {
      const workflow = new DurableWorkflow(ish, "implicit-position-check", store);
      try {
        const options = { stepName: "hash", operation: "crypto.sha256", input };
        workflow.runStep(options);
        await workflow.runHostStep("hash", input, () => ++calls, { position: 8 });
        await workflow.runHostStep("hash", input, () => ++calls);
        const actualKeys = new Set(workflow.steps().map((step) => step.step_key));
        const expectedKeys = new Set([0, 1, 8].map((position) => workflow.stepKey("hash", position, input)));
        assert.deepEqual(actualKeys, expectedKeys);
        assert.equal(actualKeys.size, 3);
      } finally {
        workflow.close();
      }
    }
    assert.equal(calls, 2);
    const concurrent = new DurableWorkflow(ish, "concurrent-positions", store);
    try {
      await Promise.all(Array.from({ length: 4 }, () =>
        concurrent.runHostStep("hash", input, () => ++calls)));
      assert.equal(calls, 6);
      const actualKeys = new Set(concurrent.steps().map((step) => step.step_key));
      const expectedKeys = new Set([0, 1, 2, 3].map((position) => concurrent.stepKey("hash", position, input)));
      assert.deepEqual(actualKeys, expectedKeys);
      assert.equal(actualKeys.size, 4);
    } finally {
      concurrent.close();
    }
  } finally {
    store.close();
    ish.close();
  }
});

test("DurableWorkflow runs host callbacks through shared Rust replay and persistence", async () => {
  const ish = new IshClient();
  const workflow = new DurableWorkflow(ish, "host-callback-check");
  let executions = 0;
  try {
    const input = { value: 41 };
    const options = { stepKey: "host-callback-key" };
    const first = await workflow.runHostStep(
      "host-callback",
      input,
      async (value) => {
        executions += 1;
        return { value: value.value + 1 };
      },
      options,
    );
    const replay = await workflow.runHostStep(
      "host-callback",
      input,
      async () => {
        executions += 1;
        return { value: -1 };
      },
      options,
    );
    assert.deepEqual(first, { value: 42 });
    assert.deepEqual(replay, first);
    assert.equal(executions, 1);
    assert.equal(workflow.steps().length, 2);
  } finally {
    workflow.close();
    ish.close();
  }
});

test("WorkflowPersistenceAdapter uses Rust step replay and closes its handle", async () => {
  const ish = new IshClient();
  const rows = new Map();
  const key = (request) => `${request.workflow_id}/${request.step_name}/${request.step_key}`;
  const adapter = {
    getStepResult(request) { return rows.get(key(request)) ?? null; },
    claimWorkflowStep(request) {
      const id = key(request);
      if (rows.has(id)) return false;
      rows.set(id, { snapshot_id: request.snapshot_id, status: "running", input: request.input_payload });
      return true;
    },
    saveStepResult(request) {
      rows.set(key(request), { snapshot_id: request.snapshot_id, status: request.status,
        input: request.input_payload, output: request.output_payload });
    },
  };
  const store = PersistenceStore.fromWorkflowAdapter(ish, adapter);
  const workflow = new DurableWorkflow(ish, "ts-adapter", store);
  let executions = 0;
  try {
    const execute = () => { executions += 1; return { answer: 42 }; };
    const first = await workflow.runHostStep("work", { value: 1 }, execute, { stepKey: "fixed" });
    const replay = await workflow.runHostStep("work", { value: 1 }, execute, { stepKey: "fixed" });
    assert.deepEqual(first, { answer: 42 });
    assert.deepEqual(replay, first);
    assert.equal(executions, 1);
  } finally {
    workflow.close();
    store.close();
    ish.close();
  }
});

test("DurableWorkflow host callbacks share Rust approval and retry decisions", async () => {
  const ish = new IshClient();
  const workflow = new DurableWorkflow(
    ish,
    "host-callback-approval-retry-check",
  );
  let executions = 0;
  const options = {
    stepKey: "approved-host-callback",
    requiresApproval: true,
    retries: 1,
    backoffSeconds: 0,
    backoffFactor: 1,
  };
  try {
    await assert.rejects(
      workflow.runHostStep(
        "approved-work",
        { value: 8 },
        async () => "unused",
        options,
      ),
      (error) => error instanceof WorkflowStepApprovalRequiredError,
    );
    const pending = workflow.steps()[0];
    assert.equal(pending.status, "pending_approval");
    workflow.approve(pending.snapshot_id);
    const output = await workflow.runHostStep(
      "approved-work",
      { value: 8 },
      async () => {
        executions += 1;
        if (executions === 1) throw new Error("retry this callback");
        return { value: 9 };
      },
      options,
    );
    assert.deepEqual(output, { value: 9 });
    assert.equal(executions, 2);
    assert.equal(workflow.steps().at(-1).status, "completed");
  } finally {
    workflow.close();
    ish.close();
  }
});

test("DurableWorkflow records terminal host callback failure and prevents implicit replay", async () => {
  const ish = new IshClient();
  const workflow = new DurableWorkflow(
    ish,
    "host-callback-terminal-failure-check",
  );
  let executions = 0;
  const options = {
    stepKey: "terminal-host-callback",
    retries: 0,
    backoffSeconds: 0,
  };
  try {
    await assert.rejects(
      workflow.runHostStep(
        "terminal-work",
        { value: 8 },
        async () => {
          executions += 1;
          throw new Error("terminal callback failure");
        },
        options,
      ),
      /terminal callback failure/,
    );
    assert.equal(executions, 1);
    assert.equal(workflow.steps()[0].status, "failed");
    assert.equal(workflow.executionClaims()[0].status, "uncertain");
    await assert.rejects(
      workflow.runHostStep(
        "terminal-work",
        { value: 8 },
        async () => {
          executions += 1;
          return { value: 9 };
        },
        options,
      ),
      /active or unresolved prior execution/,
    );
    assert.equal(executions, 1);
  } finally {
    workflow.close();
    ish.close();
  }
});

test("DurableWorkflow atomically claims a shared SQLite host step across handles", async () => {
  const ish = new IshClient();
  const directory = mkdtempSync(join(tmpdir(), "ish-workflow-claim-race-"));
  const databasePath = join(directory, "workflow.db");
  const workflowA = new DurableWorkflow(ish, "shared-claim-race", databasePath);
  const workflowB = new DurableWorkflow(ish, "shared-claim-race", databasePath);
  let executions = 0;
  let beginCallback;
  let finishCallback;
  const callbackStarted = new Promise((resolve) => {
    beginCallback = resolve;
  });
  const releaseCallback = new Promise((resolve) => {
    finishCallback = resolve;
  });
  try {
    const first = workflowA.runHostStep(
      "charge",
      { amount: 5 },
      async () => {
        executions += 1;
        beginCallback();
        await releaseCallback;
        return { charged: true };
      },
      { stepKey: "race-key" },
    );
    await callbackStarted;
    await assert.rejects(
      workflowB.runHostStep(
        "charge",
        { amount: 5 },
        async () => {
          executions += 1;
          return { charged: true };
        },
        { stepKey: "race-key" },
      ),
      /active or unresolved prior execution/,
    );
    assert.equal(executions, 1);
    finishCallback();
    assert.deepEqual(await first, { charged: true });
    assert.equal(executions, 1);
  } finally {
    workflowB.close();
    workflowA.close();
    ish.close();
    rmSync(directory, { recursive: true, force: true });
  }
});

test("DurableWorkflow aborts a host callback once and persists its uncertain outcome", async () => {
  const ish = new IshClient();
  const workflow = new DurableWorkflow(ish, "host-callback-cancel-check");
  const controller = new AbortController();
  let executions = 0;
  let beginCallback;
  const callbackStarted = new Promise((resolve) => {
    beginCallback = resolve;
  });
  try {
    const running = workflow.runHostStep(
      "cancel-work",
      { value: 1 },
      async (_input, signal) => {
        executions += 1;
        beginCallback();
        await new Promise((resolve, reject) => {
          signal.addEventListener("abort", () => reject(signal.reason), {
            once: true,
          });
        });
        return { value: 2 };
      },
      {
        stepKey: "cancelled-host-callback",
        retries: 2,
        backoffSeconds: 0,
        signal: controller.signal,
      },
    );
    await callbackStarted;
    controller.abort(new Error("cancel requested"));
    await assert.rejects(running, /cancel requested/);
    assert.equal(executions, 1);
    assert.equal(workflow.steps()[0].status, "failed");
    // Rust persists the host bridge's canonical N-API callback error verbatim.
    assert.equal(workflow.steps()[0].error, "GenericFailure, cancel requested");
    assert.equal(workflow.executionClaims()[0].status, "uncertain");
  } finally {
    workflow.close();
    ish.close();
  }
});

test("EvaluationClient uses Rust scoring, artifacts, and run history", () => {
  const ish = new IshClient();
  const evaluation = new EvaluationClient(ish);
  const persistence = ish.invoke("persistence.create", { mode: "Memory" });
  try {
    const caseId = evaluation.caseId("Return the status");
    const result = evaluation.evaluateCase({
      content: "status: ready",
      history: [],
      duration_ms: 4,
      total_tokens: 8,
      total_cost_usd: 0,
      expected_output_contains: "ready",
    });
    assert.equal(result.passed, true);
    const artifact = evaluation.buildArtifact([
      {
        id: caseId,
        input: "Return the status",
        observed: {
          content: "status: ready",
          history: [],
          duration_ms: 4,
          total_tokens: 8,
          total_cost_usd: 0,
        },
        expected: { expected_output_contains: "ready" },
      },
    ]);
    evaluation.saveRun(persistence.handle, "run-parity", artifact);
    assert.equal(
      evaluation.getRun(persistence.handle, "run-parity").input_sha256,
      artifact.input_sha256,
    );
    assert.equal(evaluation.listRuns(persistence.handle).length, 1);
    assert.equal(evaluation.diff(artifact, artifact).changed.length, 0);
  } finally {
    ish.invoke("handle.close", { handle: persistence.handle });
    ish.close();
  }
});

test("AgentEvaluator runs cases and builds typed Rust artifacts", async () => {
  const ish = new IshClient();
  const evaluation = new EvaluationClient(ish);
  assert.equal(evaluation.normalizeConcurrency(), 4);
  assert.equal(evaluation.normalizeConcurrency(0), 1);
  assert.equal(evaluation.normalizeConcurrency(3), 3);
  assert.throws(() => evaluation.normalizeConcurrency(1.5), /integer/);
  assert.throws(
    () => evaluation.normalizeConcurrency(Number.NaN),
    /integer/,
  );
  let runCalls = 0;
  const agent = {
    run: async () => {
      runCalls++;
      return {
        content: "42",
        history: [],
        duration_ms: 1,
        total_tokens: 2,
        prompt_tokens: 1,
        completion_tokens: 1,
        total_cost_usd: 0,
        tool_calls_count: 0,
        model_usages: [],
        trace_id: "test",
      };
    },
  };
  const evaluator = new AgentEvaluator(agent, evaluation);
  try {
    const result = await evaluator.runCases(
      [{ input: "Answer", expected_output_contains: "42" }],
      { captureArtifact: true },
    );
    assert.equal(result.passed, 1);
    assert.equal(result.total, 1);
    assert.ok(result.results[0].case_id);
    assert.equal(
      result.artifact.source_cases[0].expected.expected_output_contains,
      "42",
    );
    assert.equal(
      evaluation.replayArtifact(result.artifact).input_sha256,
      result.artifact.input_sha256,
    );
    const failingEvaluator = new AgentEvaluator(
      {
        run: async () => {
          throw new Error("é".repeat(4100));
        },
      },
      evaluation,
    );
    const failed = await failingEvaluator.runCases(
      [{ id: "failed-case", input: "Fail" }],
      { captureArtifact: true },
    );
    assert.equal(
      failed.results[0].failure_reasons[0].length,
      "Execution exception: ".length + 4096,
    );
    assert.equal(
      [...failed.artifact.source_cases[0].observed.execution_error].length,
      4096,
    );
    const cancelledController = new AbortController();
    cancelledController.abort(new Error("cancelled"));
    await assert.rejects(
      failingEvaluator.runCase(
        { id: "cancelled-case", input: "Fail" },
        cancelledController.signal,
      ),
      /cancelled/,
    );
    const activeController = new AbortController();
    let signalActiveRunStarted;
    const activeRunStarted = new Promise((resolve) => {
      signalActiveRunStarted = resolve;
    });
    const activeEvaluator = new AgentEvaluator(
      {
        run: async (_prompt, _options, signal) => {
          signalActiveRunStarted();
          await new Promise((_resolve, reject) => {
            signal.addEventListener("abort", () => reject(signal.reason), {
              once: true,
            });
          });
        },
      },
      evaluation,
    );
    const activeEvaluation = activeEvaluator.runCase(
      { id: "active-cancel-case", input: "Wait" },
      activeController.signal,
    );
    await activeRunStarted;
    activeController.abort(new Error("active evaluation cancelled"));
    await assert.rejects(activeEvaluation, /active evaluation cancelled/);
    const suiteController = new AbortController();
    let suiteStarted = 0;
    let suiteStopped = 0;
    let resolveSuiteStarted;
    let resolveSuiteStopped;
    const bothStarted = new Promise((resolve) => {
      resolveSuiteStarted = resolve;
    });
    const bothStopped = new Promise((resolve) => {
      resolveSuiteStopped = resolve;
    });
    const suiteEvaluator = new AgentEvaluator(
      {
        run: async (_prompt, _options, signal) => {
          suiteStarted++;
          if (suiteStarted === 2) resolveSuiteStarted();
          try {
            await new Promise((_resolve, reject) => {
              signal.addEventListener("abort", () => reject(signal.reason), {
                once: true,
              });
            });
          } finally {
            suiteStopped++;
            if (suiteStopped === 2) resolveSuiteStopped();
          }
        },
      },
      evaluation,
    );
    const suiteRun = suiteEvaluator.runCases(
      [
        { id: "suite-cancel-one", input: "one" },
        { id: "suite-cancel-two", input: "two" },
      ],
      { concurrency: 2, signal: suiteController.signal },
    );
    await bothStarted;
    suiteController.abort(new Error("suite cancellation"));
    await assert.rejects(suiteRun, /suite cancellation/);
    await bothStopped;
    assert.equal(suiteStarted, 2);
    assert.equal(suiteStopped, 2);
    const rerun = await evaluator.reexecuteArtifact(result.artifact);
    assert.equal(rerun.passed, 1);
    const { handle } = ish.invoke("persistence.create", { mode: "Memory" });
    evaluation.saveRun(handle, "existing-eval-run", result.artifact);
    const callsBeforeDuplicate = runCalls;
    await assert.rejects(
      evaluator.runCases([{ input: "Answer" }], {
        persistenceHandle: handle,
        runId: "existing-eval-run",
      }),
      /already exists/,
    );
    assert.equal(
      runCalls,
      callsBeforeDuplicate,
      "duplicate run ID must be rejected before agent execution",
    );
    ish.invoke("handle.close", { handle });
    assert.match(evaluator.formatScoreboard(result), /PASS/);
    const directory = mkdtempSync(join(tmpdir(), "ish-eval-jsonl-"));
    const jsonl = join(directory, "cases.jsonl");
    try {
      writeFileSync(
        jsonl,
        '# comment\n{"input":"Answer","expected_output_contains":"42"}\n',
      );
      assert.equal((await evaluator.runJsonl(jsonl)).passed, 1);
    } finally {
      rmSync(directory, { recursive: true, force: true });
    }
    await assert.rejects(
      evaluator.runCases([{ input: "bad", expected_tools: [1] }]),
      /invalid value for assertion/,
    );
  } finally {
    ish.close();
  }
});

test("EventBus uses shared Rust publish, poll, inbox, and history operations", () => {
  const ish = new IshClient();
  const bus = new EventBus(ish);
  try {
    const subscription = bus.subscribe("task.*");
    assert.equal(
      bus.publish("task.done", { ok: true }, "worker").topic,
      "task.done",
    );
    assert.equal(bus.poll(subscription).messages.length, 1);
    const inboxEvent = bus.publish(
      "inbox.reviewer",
      { message: "ready" },
      "builder",
    );
    assert.equal(bus.inbox("reviewer").length, 1);
    assert.equal(
      bus.inbox("reviewer", undefined, inboxEvent.timestamp - 0.001).length,
      1,
    );
    assert.equal(
      bus.inbox("reviewer", undefined, inboxEvent.timestamp).length,
      0,
    );
    assert.equal(bus.history().length, 2);
    assert.equal(bus.unsubscribe(subscription), true);
  } finally {
    bus.close();
    ish.close();
  }
});

test("EventBus callback failure metadata is supplied by Rust", () => {
  const ish = new IshClient();
  const bus = new EventBus(ish, undefined, 1);
  try {
    bus.subscribe("failure.*", () => { throw new Error("subscriber failed"); });
    bus.publish("failure.once", { value: 1 });
    const [failure] = bus.deliveryFailures;
    assert.equal(failure.error_type, "CallbackError");
    assert.ok(failure.timestamp > 0);
  } finally {
    bus.close();
    ish.close();
  }
});

test("A2ARouter omits unset capacity options so Rust applies defaults", () => {
  const calls = [];
  const client = {
    invoke: (operation, args = {}) => {
      calls.push([operation, args]);
      return operation === "a2a.create" ? { handle: "a2a-test" } : {};
    },
  };
  const defaults = new A2ARouter(client);
  const oneOverride = new A2ARouter(client, { maxMessages: 12 });
  const allOverrides = new A2ARouter(client, {
    maxMessages: 12,
    maxBytes: 2048,
  });
  assert.deepEqual(calls, [
    ["a2a.create", {}],
    ["a2a.create", { max_messages: 12 }],
    ["a2a.create", { max_messages: 12, max_bytes: 2048 }],
  ]);
  defaults.close();
  oneOverride.close();
  allOverrides.close();
});

test("AgentEvaluator claims a persistent run ID before dispatching callbacks", async () => {
  const ish = new IshClient();
  const evaluation = new EvaluationClient(ish);
  const directory = mkdtempSync(join(tmpdir(), "ish-eval-run-claim-"));
  const database = join(directory, "runs.sqlite");
  const firstHandle = ish.invoke("persistence.create", {
    path: database,
    mode: "DiskSync",
  }).handle;
  const secondHandle = ish.invoke("persistence.create", {
    path: database,
    mode: "DiskSync",
  }).handle;
  let release;
  let markStarted;
  const gate = new Promise((resolve) => {
    release = resolve;
  });
  const started = new Promise((resolve) => {
    markStarted = resolve;
  });
  let secondCalls = 0;
  const firstEvaluator = new AgentEvaluator(
    {
      run: async () => {
        markStarted();
        await gate;
        return {
          content: "answer",
          history: [],
          total_tokens: 1,
          total_cost_usd: 0,
        };
      },
    },
    evaluation,
  );
  const secondEvaluator = new AgentEvaluator(
    {
      run: async () => {
        secondCalls++;
        return {
          content: "answer",
          history: [],
          total_tokens: 1,
          total_cost_usd: 0,
        };
      },
    },
    evaluation,
  );
  try {
    const firstRun = firstEvaluator.runCases(
      [{ id: "first", input: "first", expected_output_contains: "answer" }],
      {
        captureArtifact: true,
        persistenceHandle: firstHandle,
        runId: "shared-run-id",
      },
    );
    await started;
    await assert.rejects(
      secondEvaluator.runCases([{ id: "second", input: "second" }], {
        captureArtifact: true,
        persistenceHandle: secondHandle,
        runId: "shared-run-id",
      }),
      /already in progress/,
    );
    assert.equal(secondCalls, 0);
    release();
    const result = await firstRun;
    assert.equal(result.passed, 1);
    assert.deepEqual(
      result.artifact,
      evaluation.getRun(firstHandle, "shared-run-id"),
    );
  } finally {
    release();
    ish.invoke("handle.close", { handle: firstHandle });
    ish.invoke("handle.close", { handle: secondHandle });
    ish.close();
    rmSync(directory, { recursive: true, force: true });
  }
});

test("DurableMailbox uses Rust leases, acknowledgements, and quotas", () => {
  const ish = new IshClient();
  const directory = mkdtempSync(join(tmpdir(), "ish-durable-mailbox-"));
  const mailbox = new DurableMailbox(ish, join(directory, "mailbox.sqlite"));
  try {
    const sequence = mailbox.send("jobs.review", { task: "inspect" });
    assert.equal(sequence, 1);
    const claim = mailbox.claim();
    assert.equal(claim.message.seq, sequence);
    assert.equal(mailbox.ack(sequence, claim.lease_token), true);
    const rawSequence = mailbox.send("jobs.raw", "plain payload");
    const rawClaim = mailbox.claim();
    assert.equal(rawClaim.message.payload, "plain payload");
    assert.ok(rawSequence > sequence);
    assert.equal(mailbox.ack(rawSequence, rawClaim.lease_token), true);
    assert.equal(mailbox.stats().len, 0);
  } finally {
    mailbox.close();
    ish.close();
    rmSync(directory, { recursive: true, force: true });
  }
});

test("BoundedMailbox uses Rust quota and delivery-gap tracking", () => {
  const ish = new IshClient();
  const mailbox = new BoundedMailbox(ish, { maxQueueMessages: 2 });
  try {
    assert.equal(mailbox.send("telemetry", { value: 1 }), 1);
    assert.equal(mailbox.pop()?.topic, "telemetry");
    mailbox.send("telemetry.raw", "plain payload");
    assert.equal(mailbox.pop()?.payload, "plain payload");
    assert.equal(mailbox.stats().len, 0);
    assert.deepEqual(mailbox.deliveryGaps(), []);
    assert.deepEqual(
      mailbox.staticTelemetryTags("WorkflowStateTransitions", "success"),
      {
        event_class: "workflow",
        status: "success",
      },
    );
    assert.deepEqual(mailbox.staticTelemetryTags("unknown", "other"), {
      event_class: "telemetry",
      status: "unknown",
    });
  } finally {
    mailbox.close();
    ish.close();
  }
});

test("mailboxes enforce aggregate Rust tenant backlog quotas", () => {
  const ish = new IshClient();
  const tenantId = `ts-quota-${process.pid}-${Date.now()}`;
  const durableTenantId = `${tenantId}-durable`;
  const directory = mkdtempSync(join(tmpdir(), "ish-tenant-quota-"));
  const first = new BoundedMailbox(ish, { maxTenantBacklogBytes: 5, tenantId });
  const second = new BoundedMailbox(ish, {
    maxTenantBacklogBytes: 5,
    tenantId,
  });
  const isolated = new BoundedMailbox(ish, { maxTenantBacklogBytes: 5 });
  const durableFirst = new DurableMailbox(
    ish,
    join(directory, "first.sqlite"),
    {
      maxTenantBacklogBytes: 5,
      tenantId: durableTenantId,
    },
  );
  const durableSecond = new DurableMailbox(
    ish,
    join(directory, "second.sqlite"),
    {
      maxTenantBacklogBytes: 5,
      tenantId: durableTenantId,
    },
  );
  try {
    first.send("a", "123");
    assert.throws(() => second.send("b", "456"), /Tenant backlog/);
    assert.equal(isolated.send("c", "456"), 1);
    assert.equal(first.pop()?.payload, "123");
    assert.equal(second.send("b", "456"), 1);
    durableFirst.send("a", "123");
    assert.throws(() => durableSecond.send("b", "456"), /Tenant backlog/);
    assert.equal(durableFirst.pop()?.payload, "123");
    assert.equal(durableSecond.send("b", "456"), 1);
  } finally {
    first.close();
    second.close();
    isolated.close();
    durableFirst.close();
    durableSecond.close();
    ish.close();
    rmSync(directory, { recursive: true, force: true });
  }
});

test("HttpServerPolicy exposes shared Rust bind and request security checks", () => {
  const ish = new IshClient();
  try {
    const policy = new HttpServerPolicy(ish);
    policy.validateBind();
    for (const [input, expected] of [[-5, 0.1], [0.05, 0.1], [1.25, 1.25]]) {
      assert.equal(ish.invoke("server.validate_bind", {
        host: "127.0.0.1", has_auth_token: false, request_timeout_seconds: input,
      }).request_timeout_seconds, expected);
    }
    policy.validateBind("0.0.0.0", true);
    assert.throws(() => policy.validateBind("0.0.0.0", false), /auth_token/);
    assert.deepEqual(
      policy.validateRequest("Bearer secret", "secret", 10, 10),
      { allowed: true, status: 200 },
    );
    assert.deepEqual(policy.validateRequest("Bearer wrong", "secret", 1, 10), {
      allowed: false,
      status: 401,
      error: "Unauthorized",
    });
    assert.deepEqual(policy.validateRequest("", null, 11, 10), {
      allowed: false,
      status: 413,
      error: "Request body too large",
    });
    assert.deepEqual(
      policy.validateRequest("", null, 0, 10, "gzip, chunked", false),
      {
        allowed: false,
        status: 400,
        error: "Unsupported Transfer-Encoding",
      },
    );
    assert.deepEqual(policy.validateRequest("", null, 0, 10, "chunked", true), {
      allowed: false,
      status: 400,
      error: "Invalid request body framing",
    });
    assert.deepEqual(
      policy.planRoute("GET", "/stream?prompt=hello+world&format=ndjson"),
      {
        action: "stream",
        prompt: "hello world",
        ndjson: true,
      },
    );
    assert.deepEqual(
      policy.planRoute("POST", "/resume/snap", '{"approved":false}'),
      {
        action: "approval_resume",
        snapshot_id: "snap",
        approved: false,
        feedback: null,
      },
    );
  } finally {
    ish.close();
  }
});

test("EventBus uses Rust MQTT topic grammar for subscriptions", () => {
  const ish = new IshClient();
  const bus = new EventBus(ish, "mqtt");
  try {
    const subscription = bus.subscribe("sensor.+");
    bus.publish("sensor.cpu", { value: 90 });
    bus.publish("sensor.server.cpu", { value: 95 });
    const result = bus.poll(subscription);
    assert.equal(result.messages.length, 1);
    assert.equal(result.messages[0], '{"value":90}');
    assert.equal(result.lagged, 0);
    assert.equal(bus.unsubscribe(subscription), true);
  } finally {
    bus.close();
    ish.close();
  }
});

test("EventBus defaults are resolved by Rust when SDK options are omitted", () => {
  const ish = new IshClient();
  const bus = new EventBus(ish);
  try {
    const subscription = bus.subscribe();
    bus.publish("defaults.check", "payload");
    assert.equal(bus.poll(subscription).messages[0], '"payload"');
    assert.equal(bus.history().at(-1).source, "system");
  } finally {
    bus.close();
    ish.close();
  }
});

test("AgentHttpServer uses Rust approval URLs with empty and explicit public bases", async () => {
  const ish = new IshClient();
  try {
    for (const [publicBaseUrl, expected] of [
      [undefined, "/v1/approvals/a%2Fb"],
      ["", "/v1/approvals/a%2Fb"],
      ["https://example.test/agent///", "https://example.test/agent/v1/approvals/a%2Fb"],
    ]) {
      const server = new AgentHttpServer(ish, {
        run: async () => { throw new ApprovalRequiredError("confirm", {}, "a/b"); },
      }, { port: 0, publicBaseUrl });
      try {
        const { host, port } = await server.listen();
        const response = await fetch(`http://${host}:${port}/run`, {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ prompt: "approve" }),
        });
        assert.equal(response.status, 202);
        assert.equal((await response.json()).resume_url, expected);
      } finally {
        await server.close();
      }
    }
  } finally {
    ish.close();
  }
});

test("AgentHttpServer uses shared Rust policy and route planning over Node HTTP", async () => {
  const ish = new IshClient();
  const server = new AgentHttpServer(
    ish,
    {
      name: "http-test-agent",
      run: async (prompt) => ({ content: `received:${prompt}` }),
    },
    { host: "127.0.0.1", port: 0, authToken: "server-secret" },
  );
  try {
    const address = await server.listen();
    const denied = await fetch(`http://${address.host}:${address.port}/health`);
    assert.equal(denied.status, 401);
    const health = await fetch(
      `http://${address.host}:${address.port}/health`,
      {
        headers: { authorization: "Bearer server-secret" },
      },
    );
    assert.equal(health.status, 200);
    assert.deepEqual(await health.json(), { status: "ok" });
    const run = await fetch(`http://${address.host}:${address.port}/run`, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        authorization: "Bearer server-secret",
      },
      body: JSON.stringify({ prompt: "hello" }),
    });
    assert.equal(run.status, 200);
    assert.deepEqual(await run.json(), { content: "received:hello" });
  } finally {
    await server.close();
    ish.close();
  }
});

test("AgentHttpServer frames stream callback errors and cancels on client disconnect", async () => {
  const ish = new IshClient();
  let disconnected = false;
  let eventDisconnected = false;
  const server = new AgentHttpServer(
    ish,
    {
      name: "stream-test-agent",
      run: async () => ({ content: "unused" }),
      stream: async function* (prompt, signal) {
        yield { type: "delta", text: "first" };
        if (prompt === "failure") throw new Error("stream callback failed");
        try {
          if (signal.aborted) return;
          await new Promise((resolve) =>
            signal.addEventListener("abort", resolve, { once: true }),
          );
        } finally {
          disconnected = signal.aborted;
        }
      },
      events: async function* (topic, signal) {
        yield { topic, payload: { ready: true } };
        try {
          if (signal.aborted) return;
          await new Promise((resolve) =>
            signal.addEventListener("abort", resolve, { once: true }),
          );
        } finally {
          eventDisconnected = signal.aborted;
        }
      },
    },
    { host: "127.0.0.1", port: 0 },
  );
  try {
    const address = await server.listen();
    const failed = await fetch(
      `http://${address.host}:${address.port}/stream?prompt=failure`,
      {
        headers: { accept: "text/event-stream" },
      },
    );
    const failureFrame = await failed.text();
    assert.equal(failed.status, 200);
    const frameData = [...failureFrame.matchAll(/^data: (.+)$/gm)].map((match) =>
      JSON.parse(match[1]),
    );
    assert.deepEqual(frameData[0], { type: "delta", text: "first" });
    assert.deepEqual(frameData[1], { error: "stream callback failed" });
    assert.match(failureFrame, /event: error/);
    assert.match(failureFrame, /stream callback failed/);

    const response = await fetch(
      `http://${address.host}:${address.port}/stream?prompt=disconnect`,
      {
        headers: { accept: "text/event-stream" },
      },
    );
    const reader = response.body.getReader();
    await reader.read();
    await reader.cancel();
    for (let attempt = 0; attempt < 50 && !disconnected; attempt++)
      await new Promise((resolve) => setTimeout(resolve, 10));
    assert.equal(disconnected, true);

    const eventResponse = await fetch(
      `http://${address.host}:${address.port}/events?topic=watch`,
    );
    const eventReader = eventResponse.body.getReader();
    await eventReader.read();
    await eventReader.cancel();
    for (let attempt = 0; attempt < 50 && !eventDisconnected; attempt++)
      await new Promise((resolve) => setTimeout(resolve, 10));
    assert.equal(eventDisconnected, true);
  } finally {
    await server.close();
    ish.close();
  }
});

test("AgentHttpServer applies the configured timeout to incomplete request bodies", async () => {
  const ish = new IshClient();
  let agentCalled = false;
  const server = new AgentHttpServer(
    ish,
    {
      name: "timeout-test-agent",
      run: async () => {
        agentCalled = true;
        return { content: "unexpected" };
      },
    },
    { host: "127.0.0.1", port: 0, requestTimeoutMs: 200 },
  );
  try {
    const address = await server.listen();
    const response = await new Promise((resolve, reject) => {
      const socket = connect(address.port, address.host);
      let text = "";
      const timer = setTimeout(() => {
        socket.destroy();
        reject(new Error("HTTP timeout response was not returned"));
      }, 2_000);
      socket.on("connect", () =>
        socket.write(
          `POST /run HTTP/1.1\r\nHost: ${address.host}:${address.port}\r\nContent-Length: 20\r\nConnection: close\r\n\r\n{}`,
        ),
      );
      socket.on("data", (chunk) => {
        text += chunk.toString("utf8");
      });
      socket.on("end", () => {
        clearTimeout(timer);
        resolve(text);
      });
      socket.on("error", (error) => {
        clearTimeout(timer);
        reject(error);
      });
    });
    assert.match(response, /^HTTP\/1\.1 408/);
    assert.equal(agentCalled, false);
  } finally {
    await server.close();
    ish.close();
  }
});

test("AgentHttpServer bounds and times out chunked request bodies", async () => {
  const ish = new IshClient();
  const prompts = [];
  const server = new AgentHttpServer(
    ish,
    {
      name: "chunked-test-agent",
      run: async (prompt) => {
        prompts.push(prompt);
        return { content: "ok" };
      },
    },
    { host: "127.0.0.1", port: 0, requestTimeoutMs: 200, maxBodyBytes: 128 },
  );
  const rawRequest = (address, requestText) =>
    new Promise((resolve, reject) => {
      const socket = connect(address.port, address.host);
      let text = "";
      const timer = setTimeout(() => {
        socket.destroy();
        reject(new Error("HTTP response was not returned"));
      }, 2_000);
      socket.on("connect", () => socket.write(requestText));
      socket.on("data", (chunk) => {
        text += chunk.toString("utf8");
      });
      socket.on("end", () => {
        clearTimeout(timer);
        resolve(text);
      });
      socket.on("error", (error) => {
        clearTimeout(timer);
        reject(error);
      });
    });
  try {
    const address = await server.listen();
    const body = JSON.stringify({ prompt: "chunked request" });
    const valid = await rawRequest(
      address,
      `POST /run HTTP/1.1\r\nHost: ${address.host}:${address.port}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n` +
        `${Buffer.byteLength(body).toString(16)}\r\n${body}\r\n0\r\n\r\n`,
    );
    assert.match(valid, /^HTTP\/1\.1 200/);
    assert.deepEqual(prompts, ["chunked request"]);

    const incomplete = await rawRequest(
      address,
      `POST /run HTTP/1.1\r\nHost: ${address.host}:${address.port}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\n{}`,
    );
    assert.match(incomplete, /^HTTP\/1\.1 408/);
    assert.deepEqual(prompts, ["chunked request"]);

    const oversizedBody = "x".repeat(129);
    const oversized = await rawRequest(
      address,
      `POST /run HTTP/1.1\r\nHost: ${address.host}:${address.port}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n` +
        `${oversizedBody.length.toString(16)}\r\n${oversizedBody}\r\n0\r\n\r\n`,
    );
    assert.match(oversized, /^HTTP\/1\.1 413/);
    assert.deepEqual(prompts, ["chunked request"]);

    const unsupported = await rawRequest(
      address,
      `POST /run HTTP/1.1\r\nHost: ${address.host}:${address.port}\r\nTransfer-Encoding: gzip, chunked\r\nConnection: close\r\n\r\n` +
        `5\r\nhello\r\n0\r\n\r\n`,
    );
    assert.match(unsupported, /^HTTP\/1\.1 400/);
    assert.deepEqual(prompts, ["chunked request"]);

    const conflicting = await rawRequest(
      address,
      `POST /run HTTP/1.1\r\nHost: ${address.host}:${address.port}\r\nContent-Length: 0\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n0\r\n\r\n`,
    );
    assert.match(conflicting, /^HTTP\/1\.1 400/);
    assert.deepEqual(prompts, ["chunked request"]);
  } finally {
    await server.close();
    ish.close();
  }
});

test("Sandbox leaves process timeout defaults and validation to Rust", () => {
  const calls = [];
  const client = {
    invoke(operation, payload) {
      calls.push({ operation, payload });
      return operation === "sandbox.create"
        ? { handle: "sandbox-test" }
        : { stdout: "", stderr: "", exit_code: 0, timed_out: false };
    },
  };
  const sandbox = new Sandbox(client, ".");
  sandbox.executeProcess("true");
  sandbox.executeProcessSandbox("true");
  sandbox.executeKernelProcess("true");
  for (const call of calls.slice(1)) {
    assert.equal(call.operation, "sandbox.process.execute");
    assert.equal(Object.hasOwn(call.payload, "timeout_ms"), false);
  }
  sandbox.executeProcess("true", { timeoutMs: 125 });
  assert.equal(calls.at(-1).payload.timeout_ms, 125);
  assert.equal(calls.at(-1).payload.command, "true");
});

test("Sandbox uses Rust filesystem operations within its root", () => {
  const ish = new IshClient();
  const directory = mkdtempSync(join(tmpdir(), "ish-sandbox-"));
  const sandbox = new Sandbox(ish, directory);
  const agentTools = sandbox.agentTools();
  assert.deepEqual(
    agentTools.map((tool) => tool.name),
    [
      "read_file",
      "write_file",
      "edit_file",
      "delete",
      "ls",
      "glob",
      "grep",
      "execute",
    ],
  );
  assert.equal(
    agentTools.every((tool) => typeof tool.execute === "function"),
    true,
  );
  agentTools
    .find((tool) => tool.name === "write_file")
    .execute({ path: "tool.txt", content: "shared catalog" });
  assert.match(
    agentTools
      .find((tool) => tool.name === "read_file")
      .execute({ path: "tool.txt" }),
    /shared catalog/,
  );
  try {
    sandbox.writeFile("notes.txt", "initial value");
    sandbox.editFile("notes.txt", "initial", "updated");
    assert.match(sandbox.readFile("notes.txt"), /updated value/);
    assert.throws(
      () => sandbox.readFile("notes.txt", -1, 1),
      /offset must be a non-negative integer/,
    );
    assert.throws(
      () => sandbox.readFile("notes.txt", 1, -1),
      /limit must be a non-negative integer/,
    );
    const documentIndex = new DocumentIndex(
      ish,
      "first passage\nsecond passage\n",
    );
    assert.throws(
      () => documentIndex.search("passage", -1),
      /limit must be a non-negative integer/,
    );
    assert.throws(
      () => documentIndex.read({ start_line: -1 }),
      /start_line must be a non-negative integer/,
    );
    documentIndex.close();
    assert.match(sandbox.grep("updated"), /notes.txt/);
    assert.match(sandbox.list(), /notes.txt/);
    const processCommand = process.platform === "win32"
      ? "echo shared & echo diagnostic 1>&2 & exit /b 4"
      : "printf shared; printf diagnostic >&2; exit 4";
    const processResult = sandbox.executeProcess(processCommand);
    assert.equal(processResult.stdout, "shared");
    assert.equal(processResult.stderr, "diagnostic");
    assert.equal(processResult.exit_code, 4);
    assert.equal(processResult.timed_out, false);
    const processSandbox = sandbox.executeProcessSandbox(
      "echo process-sandbox-ready",
    );
    assert.match(processSandbox.stdout, /process-sandbox-ready/);
    assert.equal(processSandbox.exit_code, 0);
    if (sandbox.kernelIsolationBackend) {
      const kernel = sandbox.executeKernelProcess("echo kernel-ready", {
        network: false,
      });
      assert.equal(kernel.isolation_backend, sandbox.kernelIsolationBackend);
      assert.match(kernel.stdout, /kernel-ready/);
    } else {
      assert.throws(
        () => sandbox.executeKernelProcess("echo must-not-run"),
        /refusing to run unrestricted/i,
      );
    }
    assert.equal(
      sandbox.executeProcess("sleep 5", { timeoutMs: 50 }).timed_out,
      true,
    );
    assert.throws(
      () => sandbox.executeProcess("sleep 5", { timeoutMs: 0 }),
      /timeout must be greater than zero/,
    );
    const wasm = sandbox.runWasiModule(
      Buffer.from("AGFzbQEAAAABBAFgAAADAgEABwoBBl9zdGFydAAACgQBAgAL", "base64"),
    );
    assert.equal(wasm.exit_code, 0);
    assert.equal(wasm.stdout.length, 0);
    assert.equal(typeof sandbox.assessProfile({}, {}).accepted, "boolean");
    sandbox.delete("notes.txt");
    assert.doesNotMatch(sandbox.list(), /notes.txt/);
  } finally {
    sandbox.close();
    ish.close();
    rmSync(directory, { recursive: true, force: true });
  }
});

test("web fetch and its agent tool use the Rust catalog and operation", () => {
  const ish = new IshClient();
  try {
    const tools = webAgentTools(ish);
    assert.deepEqual(
      tools.map((tool) => tool.name),
      ["fetch_page"],
    );
    assert.equal(typeof tools[0].execute, "function");
    assert.match(
      fetchPage(ish, "file:///tmp/blocked"),
      /^Error fetching file:\/\/\/tmp\/blocked:/,
    );
    assert.match(
      String(tools[0].execute({ url: "file:///tmp/blocked" })),
      /^Error fetching file:\/\/\/tmp\/blocked:/,
    );
  } finally {
    ish.close();
  }
});

test("Security wrappers use Rust permissions, policy, masking, and domain checks", () => {
  const ish = new IshClient();
  const permissions = new PermissionsManager(
    ish,
    [{ paths: ["/tmp/*"], operations: ["read"], mode: "allow" }],
    "deny",
  );
  const policy = new DataPlanePolicy(ish, {
    rules: [],
    defaultMode: "allow",
    maskSecrets: true,
  });
  const masker = new SecretMasker(ish, ["known-secret-value"]);
  const security = new SecurityClient(ish);
  try {
    assert.equal(permissions.check("read", "/tmp/item"), true);
    assert.equal(permissions.check("write", "/tmp/item"), false);
    assert.equal(policy.check("worker", "lookup", "store"), true);
    assert.doesNotMatch(
      policy.sanitize("api_key=abcdefghijklmnop1234"),
      /abcdefghijklmnop1234/,
    );
    assert.doesNotMatch(
      masker.mask("known-secret-value"),
      /known-secret-value/,
    );
    const defaultToken = masker.register("default-provenance-secret");
    assert.equal(masker.resolveSecretReference(defaultToken), "default-provenance-secret");
    assert.ok(masker.sessionId.length > 0);
    assert.ok(masker.tenantId.length > 0);
    const token = masker.registerCapability("capability-secret-1", {
      provenance: "vault",
      callingPrincipal: "worker-*",
      allowedTargets: ["payments.*"],
      allowedArgumentPaths: ["payload.credentials.*"],
      ttlSecs: 30,
    });
    assert.equal(masker.hasToken(token), true);
    assert.equal(masker.isValidToken(token), true);
    assert.equal(
      masker.resolveSecretReference(token, {
        principal: "worker-7",
        targetTool: "payments.charge",
        argumentPath: "payload.credentials.api_key",
      }),
      "capability-secret-1",
    );
    assert.deepEqual(
      masker.unmaskNested(
        { payload: { credentials: { api_key: token } } },
        {
          principal: "worker-7",
          targetTool: "payments.charge",
          failClosed: true,
        },
      ),
      { payload: { credentials: { api_key: "capability-secret-1" } } },
    );
    assert.throws(
      () =>
        masker.resolveSecretReference(token, {
          principal: "untrusted",
          targetTool: "payments.charge",
          argumentPath: "payload.credentials.api_key",
        }),
      /not authorized/,
    );
    assert.equal(masker.revoke(token), true);
    assert.equal(masker.isValidToken(token), false);
    assert.equal(
      security.checkDomain("https://allowed.test/path", ["allowed.test"]),
      true,
    );
    assert.equal(typeof security.sanitize("email user@example.test"), "string");
  } finally {
    masker.close();
    policy.close();
    permissions.close();
    ish.close();
  }
});

test("Evaluation artifact wrappers send complete artifacts to Rust validation", () => {
  const ish = new IshClient();
  const evaluation = new EvaluationClient(ish);
  const artifact = evaluation.buildArtifact([
    {
      id: "valid",
      observed: { content: "ok", history: [] },
      expected: { expected_output_contains: "ok" },
    },
  ]);
  const invalid = { ...artifact, artifact_version: 1 };
  const persistence = new PersistenceStore(ish, { path: ":memory:" });
  try {
    assert.throws(() => evaluation.diff(invalid, artifact), /artifact|version/i);
    assert.throws(
      () => evaluation.saveRun(persistence.handle, "invalid-eval-run", invalid),
      /artifact|version/i,
    );
    assert.throws(
      () => evaluation.saveClaimedRun(persistence.handle, "invalid-claimed-run", invalid),
      /artifact|version/i,
    );
  } finally {
    persistence.close();
    ish.close();
  }
});

test("DataPlanePolicy leaves its default to Rust and preserves explicit modes", () => {
  const ish = new IshClient();
  const defaultPolicy = new DataPlanePolicy(ish);
  const allowPolicy = new DataPlanePolicy(ish, { defaultMode: "allow" });
  const denyPolicy = new DataPlanePolicy(ish, { defaultMode: "deny" });
  try {
    assert.equal(defaultPolicy.check("agent", "source", "target"), true);
    assert.equal(allowPolicy.check("agent", "source", "target"), true);
    assert.equal(denyPolicy.check("agent", "source", "target"), false);
  } finally {
    defaultPolicy.close();
    allowPolicy.close();
    denyPolicy.close();
    ish.close();
  }
});

test("Policy wrappers forward rules and omit absent defaults", (t) => {
  const ish = new IshClient();
  const invoke = t.mock.method(ish, "invoke");
  const permissions = new PermissionsManager(ish);
  const rules = [{ target_tool_pattern: null }];
  const defaultPolicy = new DataPlanePolicy(ish);
  const policy = new DataPlanePolicy(ish, {
    rules, defaultMode: "deny", maskSecrets: false, maskPii: false, customPatterns: [],
  });
  try {
    assert.deepEqual(invoke.mock.calls.map((call) => call.arguments), [
      ["permissions.create", {}],
      ["data_policy.create", {}],
      ["data_policy.create", {
        rules, default_mode: "deny", mask_secrets: false, mask_pii: false, custom_patterns: [],
      }],
    ]);
    assert.equal(policy.check("agent", "source", "target"), true);
  } finally {
    permissions.close();
    defaultPolicy.close();
    policy.close();
    ish.close();
  }
});

test("DataPlanePolicy uses Rust UTF-8 payload lengths for custom authorization", (t) => {
  const ish = new IshClient();
  const lengths = [];
  const policy = new DataPlanePolicy(ish, {
    policyEngine: ({ payload_length }) => {
      lengths.push(payload_length);
      return true;
    },
  });
  try {
    assert.equal(policy.check("agent", "source", "target", "é🙂"), true);
    assert.equal(policy.check("agent", "source", "target", ""), true);
    assert.equal(policy.check("agent", "source", "target"), true);
    assert.equal(policy.check("agent", "source", "target", null), true);
    assert.deepEqual(lengths, [6, 0, 0, 0]);

    const originalInvoke = ish.invoke.bind(ish);
    t.mock.method(ish, "invoke", (operation, payload) => {
      if (operation === "data_policy.payload_length") throw new Error("length unavailable");
      return originalInvoke(operation, payload);
    });
    assert.equal(policy.check("agent", "source", "target", "é🙂"), false);
    assert.deepEqual(lengths, [6, 0, 0, 0]);
  } finally {
    policy.close();
    ish.close();
  }
});

test("DataPlanePolicy normalizes custom authorization and sanitizer results in Rust", () => {
  const ish = new IshClient();
  const policy = new DataPlanePolicy(ish, {
    policyEngine: (request) => {
      if (request.action === "sanitize")
        return { allowed: true, sanitized_payload: "[CUSTOM_REDACTION]" };
      return {
        allowed: request.target_tool === "safe_export",
        reason: "blocked by policy",
      };
    },
  });
  const denied = new DataPlanePolicy(ish, {
    policyEngine: () => ({ allowed: false }),
  });
  const invalid = new DataPlanePolicy(ish, { policyEngine: () => "deny" });
  const broken = new DataPlanePolicy(ish, {
    policyEngine: () => {
      throw new Error("policy service unavailable");
    },
  });
  try {
    assert.equal(policy.check("agent", "vault", "safe_export"), true);
    assert.equal(policy.check("agent", "vault", "external_export"), false);
    assert.equal(
      policy.authorize({
        calling_agent: "agent",
        source_tool: "vault",
        target_tool: "safe_export",
      }),
      true,
    );
    assert.equal(
      policy.sanitize("private value", {
        callingAgent: "agent",
        sourceTool: "vault",
        targetTool: "safe_export",
      }),
      "[CUSTOM_REDACTION]",
    );
    assert.throws(
      () => denied.sanitize("private"),
      DataPlanePolicyViolationError,
    );
    assert.equal(invalid.check("agent", "vault", "external_export"), false);
    assert.throws(() => invalid.sanitize("private"), DataPlanePolicyError);
    assert.equal(broken.evaluateHostCallback({ action: "authorize" }), false);
    assert.throws(
      () => broken.evaluateHostCallback({ action: "sanitize" }),
      (error) => {
        assert.ok(error instanceof DataPlanePolicyError);
        assert.match(error.message, /Custom policy callback failed/);
        return true;
      },
    );
  } finally {
    broken.close();
    invalid.close();
    denied.close();
    policy.close();
    ish.close();
  }
});

test("McpProtocol wraps Rust JSON-RPC, catalog, and server dispatch helpers", () => {
  const ish = new IshClient();
  const mcp = new McpProtocol(ish);
  try {
    const request = mcp.clientRequest(7, "tools/list");
    assert.equal(request.method, "tools/list");
    assert.equal(
      request.params._meta["io.modelcontextprotocol/protocolVersion"],
      "2026-07-28",
    );
    assert.equal(request.jsonrpc, "2.0");
    const page = mcp.catalogPage(
      { tools: [{ name: "lookup" }], nextCursor: "cursor-1" },
      "tools",
    );
    assert.equal(page.items.length, 1);
    assert.equal(page.next_cursor, "cursor-1");
    assert.equal(mcp.catalogContinue(page.next_cursor, [], 1), true);
    assert.equal(mcp.tools({ tools: [{ name: "lookup" }] })[0].name, "lookup");
    assert.equal(
      mcp.serverDispatch({ jsonrpc: "2.0", id: 1, method: "tools/list" })
        .action,
      "respond",
    );
    const legacyCompletion = mcp.completeResult(4, { contents: [] });
    assert.deepEqual(legacyCompletion.result, { contents: [] });
    assert.equal(
      mcp.completeResult(5, { contents: [] }, "generic", true).result
        .resultType,
      "complete",
    );
    assert.equal(mcp.completeTool(6, "ok").result.resultType, undefined);
    assert.equal(
      mcp.completeToolResult(7, { content: [] }).result.resultType,
      undefined,
    );
    const outputSchema = {
      type: "object",
      properties: { count: { type: "integer" } },
      required: ["count"],
    };
    const validTool = mcp.completeToolResult(
      2,
      {
        content: [{ type: "text", text: '{"count":2}' }],
        structuredContent: { count: 2 },
      },
      { outputSchema, modern: true },
    );
    assert.equal(validTool.result.structuredContent.count, 2);
    const invalidTool = mcp.completeToolResult(
      3,
      {
        content: [{ type: "text", text: '{"count":"two"}' }],
        structuredContent: { count: "two" },
      },
      { outputSchema, modern: true },
    );
    assert.equal(invalidTool.result.isError, true);
    assert.equal(
      invalidTool.result.content[0].text,
      "Tool output failed validation",
    );
  } finally {
    ish.close();
  }
});

test("McpServer runs tools, resources, prompts, and completions through Rust dispatch", async () => {
  const ish = new IshClient();
  const server = new McpServer(ish, {
    name: "example",
    version: "2.0.0",
    instructions: "Use the catalog tool.",
    tools: [
      {
        name: "increment",
        inputSchema: {
          type: "object",
          properties: { value: { type: "integer" } },
          required: ["value"],
        },
        outputSchema: {
          type: "object",
          properties: { result: { type: "integer" } },
          required: ["result"],
        },
        handler: ({ value }) => ({ result: value + 1 }),
      },
    ],
    resources: [
      {
        uri: "file:///guide",
        name: "guide",
        read: (uri) => ({ contents: [{ uri, text: "Use Rust dispatch." }] }),
      },
      {
        uri: "file:///binary",
        name: "binary",
        mimeType: "application/octet-stream",
        read: () => Uint8Array.from([0, 127, 255, 10]),
      },
    ],
    resourceTemplates: [
      {
        uriTemplate: "file:///docs/{path}",
        name: "document",
        read: ({ path }) => ({
          contents: [{ uri: `file:///docs/${path}`, text: `Document ${path}` }],
        }),
      },
    ],
    prompts: [
      {
        name: "review",
        description: "Review a topic",
        arguments: [{ name: "topic", required: true }],
        handler: ({ topic }) => ({
          messages: [
            {
              role: "user",
              content: { type: "text", text: `Review ${topic}` },
            },
          ],
        }),
      },
    ],
    completionHandler: () => ({ completion: { values: ["catalog"] } }),
  });
  try {
    const tool = await server.handleRequest({
      jsonrpc: "2.0",
      id: 1,
      method: "tools/call",
      params: { name: "increment", arguments: { value: 4 } },
    });
    assert.equal(tool.result.structuredContent.result, 5);
    const resource = await server.handleRequest({
      jsonrpc: "2.0",
      id: 2,
      method: "resources/read",
      params: { uri: "file:///guide" },
    });
    assert.equal(resource.result.contents[0].text, "Use Rust dispatch.");
    const binaryResource = await server.handleRequest({
      jsonrpc: "2.0",
      id: 7,
      method: "resources/read",
      params: { uri: "file:///binary" },
    });
    assert.deepEqual(
      Buffer.from(binaryResource.result.contents[0].blob, "base64"),
      Buffer.from([0, 127, 255, 10]),
    );
    const templatedResource = await server.handleRequest({
      jsonrpc: "2.0",
      id: 5,
      method: "resources/read",
      params: { uri: "file:///docs/start" },
    });
    assert.equal(templatedResource.result.contents[0].text, "Document start");
    const prompt = await server.handleRequest({
      jsonrpc: "2.0",
      id: 3,
      method: "prompts/get",
      params: { name: "review", arguments: { topic: "parity" } },
    });
    assert.equal(prompt.result.description, "Review a topic");
    assert.equal(prompt.result.messages[0].content.text, "Review parity");
    const completion = await server.handleRequest({
      jsonrpc: "2.0",
      id: 4,
      method: "completion/complete",
      params: {
        ref: { type: "ref/prompt", name: "review" },
        argument: { name: "topic", value: "par" },
      },
    });
    assert.deepEqual(completion.result.completion.values, ["catalog"]);
    const chunks = [];
    const output = new Writable({
      write(chunk, _encoding, callback) {
        chunks.push(chunk.toString());
        callback();
      },
    });
    await server.runStdio(
      Readable.from(['{"jsonrpc":"2.0","id":6,"method":"tools/list"}\n']),
      output,
    );
    assert.equal(JSON.parse(chunks.join("")).result.tools[0].name, "increment");
  } finally {
    ish.close();
  }
});

test("McpTransportClient uses the shared Rust stdio transport lifecycle", () => {
  const ish = new IshClient();
  try {
    const fixture = fileURLToPath(
      new URL("./fixtures/mcp-server.mjs", import.meta.url),
    );
    const transport = McpTransportClient.stdio(ish, [
      process.execPath,
      fixture,
    ]);
    assert.deepEqual(transport.listTools(), [
      { name: "echo", description: "Echo input" },
    ]);
    assert.equal(
      transport.callTool("echo", { value: 7 }),
      "shared transport works",
    );
    transport.notify("notifications/initialized");
    transport.close();
    assert.throws(() => transport.listTools(), /closed/);
  } finally {
    ish.close();
  }
});

test("McpTransportClient omits absent timeouts and forwards zero and negative values", () => {
  const requests = [];
  const client = {
    invoke(operation, payload) {
      requests.push([operation, payload]);
      return { handle: "transport" };
    },
  };
  const command = ["mcp-server"];
  const url = "http://localhost/mcp";
  McpTransportClient.stdio(client, command);
  McpTransportClient.stdio(client, command, { timeout: 0 });
  McpTransportClient.http(client, url);
  McpTransportClient.http(client, url, { timeout: -1 });
  assert.deepEqual(requests, [
    ["mcp.transport.start_stdio", { command }],
    ["mcp.transport.start_stdio", { command, timeout: 0 }],
    ["mcp.transport.start_http", { url }],
    ["mcp.transport.start_http", { url, timeout: -1 }],
  ]);
});

test("RemoteAgent forwards the original URL and leaves absent timeouts to Rust", async () => {
  const url = "http://localhost/agent///";
  const requests = [];
  const client = {
    invoke(operation, payload) {
      assert.equal(operation, "remote_agent.run");
      requests.push(payload);
      return { result: { content: "done" } };
    },
  };
  assert.equal(await new RemoteAgent(client, url).call("run"), "done");
  await new RemoteAgent(client, url, undefined, undefined, 0).call("run");
  assert.deepEqual(requests, [
    { url, prompt: "run", api_key: null },
    { url, prompt: "run", api_key: null, timeout: 0 },
  ]);
});

test("HostSubagent standalone tools use the shared Rust descriptor and argument contract", () => {
  const calls = [];
  const subagent = new HostSubagent({
    name: "reviewer",
    description: "Review the work",
    requiresApproval: true,
    returnDirect: true,
    execute: (...args) => calls.push(args),
  });
  const tool = subagent.toToolDefinition();
  assert.equal(tool.name, "reviewer");
  assert.equal(tool.description, "Review the work");
  assert.deepEqual(tool.parameters.required, ["task"]);
  assert.equal(tool.return_direct, true);
  assert.equal(tool.requires_approval, true);
  const { signal } = new AbortController();
  tool.execute({ task: "", context: "" }, signal);
  tool.execute({ task: "review", context: 42 });
  assert.deepEqual(calls, [["", "", signal], ["review", undefined, undefined]]);
  assert.throws(() => tool.execute({ task: 42 }), /Subagent task must be a string/);
  assert.throws(() => tool.execute([]), /Subagent arguments must be an object/);
  assert.equal(calls.length, 2);
});

test("McpServer dispatches each stdio line to Rust once", async (t) => {
  const ish = new IshClient();
  const invoke = t.mock.method(ish, "invoke");
  const server = new McpServer(ish, {
    tools: [{ name: "echo", handler: ({ value }) => ({ value }) }],
  });
  const lines = [
    "",
    '{"jsonrpc":"2.0","id":1,"method":"tools/list"}',
    '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"echo","arguments":{"value":7}}}',
    '{"jsonrpc":"2.0","method":"notifications/initialized"}',
  ];
  const responses = [];
  try {
    await server.runStdio(Readable.from([lines.join("\n") + "\n"]), new Writable({
      write(chunk, _encoding, done) {
        responses.push(JSON.parse(chunk.toString()));
        done();
      },
    }));
    const dispatched = invoke.mock.calls.map((call) => call.arguments)
      .filter(([operation]) => operation === "mcp.server.dispatch")
      .map(([, payload]) => payload.request);
    assert.deepEqual(dispatched, lines);
    assert.equal(responses.length, 3);
    assert.equal(responses[0].error.code, -32700);
    assert.equal(responses[1].result.tools[0].name, "echo");
    assert.equal(responses[2].id, 2);
    assert.equal(responses[2].result.isError, false);
  } finally {
    ish.close();
  }
});

test("AsyncDelegationFleet schedules callbacks through Rust durable jobs and tools", async () => {
  const ish = new IshClient();
  const fleet = new AsyncDelegationFleet(ish, {
    researcher: async (prompt) => `result: ${prompt}`,
  });
  try {
    const launchTool = fleet
      .tools()
      .find((tool) => tool.name === "launch_subagent");
    assert.ok(launchTool);
    const message = await launchTool.execute({
      subagent_name: "researcher",
      prompt: "inspect",
    });
    assert.match(String(message), /launched in background/);
    for (
      let attempt = 0;
      attempt < 100 && fleet.list()[0]?.status === "running";
      attempt++
    )
      await new Promise((resolve) => setTimeout(resolve, 5));
    assert.equal(fleet.list()[0].status, "completed");
    assert.equal(fleet.list()[0].result, "result: inspect");
    assert.match(fleet.cancel(fleet.list()[0].job_id), /already finished \(status: completed\)/);
    assert.match(
      String(
        await fleet
          .tools()
          .find((tool) => tool.name === "check_subagent")
          .execute({
            job_id: fleet.list()[0].job_id,
          }),
      ),
      /COMPLETED/,
    );
  } finally {
    await fleet.close();
    ish.close();
  }
});

test("AsyncDelegationFleet delegates blank-name validation to Rust", async () => {
  const ish = new IshClient();
  const fleet = new AsyncDelegationFleet(ish);
  try {
    assert.throws(() => fleet.registerSubagent("  ", async () => "unused"), /subagent name must not be blank/i);
    assert.throws(
      () => fleet.registerSubagent("invalid", null),
      /executor must be callable/i,
    );
  } finally {
    await fleet.close();
    ish.close();
  }
});

test("AsyncDelegationFleet close waits for aborted callbacks to drain", async () => {
  const ish = new IshClient();
  let release;
  let started;
  let drained = false;
  const gate = new Promise((resolve) => {
    release = resolve;
  });
  const began = new Promise((resolve) => {
    started = resolve;
  });
  const fleet = new AsyncDelegationFleet(ish, {
    worker: async (_prompt, signal) => {
      started();
      await gate;
      assert.equal(signal.aborted, true);
      drained = true;
      return "drained";
    },
  });
  try {
    fleet.launch("worker", "hold callback");
    await began;
    const closing = fleet.close();
    await Promise.resolve();
    assert.equal(drained, false);
    release();
    await closing;
    assert.equal(drained, true);
  } finally {
    release();
    await fleet.close();
    ish.close();
  }
});

test("AsyncDelegationFleet persists the callback error message", async () => {
  const ish = new IshClient();
  const fleet = new AsyncDelegationFleet(ish, {
    worker: async () => {
      throw new Error("outer callback failure", {
        cause: new Error("inner cause"),
      });
    },
  });
  try {
    const launched = fleet.launch("worker", "trigger failure");
    const jobId = launched.split("job_id: '")[1].split("'")[0];
    for (
      let attempt = 0;
      attempt < 100 && fleet.get(jobId)?.status !== "failed";
      attempt++
    )
      await new Promise((resolve) => setTimeout(resolve, 5));
    const job = fleet.get(jobId);
    assert.equal(job?.status, "failed");
    assert.equal(job?.error, "outer callback failure");
  } finally {
    await fleet.close();
    ish.close();
  }
});

test("AsyncDelegationFleet reports Rust transition failures without mislabeling callback errors", async () => {
  const ish = new IshClient();
  const databasePath = join(mkdtempSync(join(tmpdir(), "ish-async-transition-error-")), "jobs.sqlite");
  const fleet = new AsyncDelegationFleet(ish, { worker: async () => "callback succeeded" }, databasePath);
  const originalInvoke = ish.invoke.bind(ish);
  ish.invoke = (operation, payload) => {
    if (operation === "async_jobs.callback_result") throw new Error("terminal write failed");
    return originalInvoke(operation, payload);
  };
  const launched = fleet.launch("worker", "complete");
  const jobId = launched.match(/job_id: '([^']+)'/)?.[1];
  assert.ok(jobId);
  await new Promise((resolve) => setTimeout(resolve, 10));
  await assert.rejects(fleet.close(), /Failed to persist an async subagent callback transition/);
  ish.invoke = originalInvoke;
  const reopened = new AsyncJobStore(ish, databasePath);
  try {
    const job = reopened.get(jobId);
    assert.equal(job.status, "interrupted");
    assert.match(job.error, /Owning async job store was closed before a terminal result was recorded/);
    assert.notEqual(job.error, "callback succeeded");
  } finally {
    reopened.close();
    ish.close();
  }
});

test("Agent runs and streams through a host model callback in Rust", async () => {
  const requests = [];
  let modelCall = 0;
  const outputSchema = {
    type: "object",
    properties: { answer: { type: "string" } },
    required: ["answer"],
  };
  const agent = new Agent({
    structured_output_schema: outputSchema,
    tools: [{
      name: "echo",
      description: "Echo the supplied value",
      parameters: {
        type: "object",
        properties: { value: { type: "string" } },
        required: ["value"],
      },
      execute: ({ value }) => `received:${value}`,
    }],
    model: {
      options: { temperature: 0.25, name: "host-fixture" },
      async generate(request) {
        requests.push(request);
        modelCall += 1;
        if (modelCall === 1) {
          return {
            content: null,
            tool_calls: [{ id: "host-call", name: "echo", arguments: { value: "parity" } }],
          };
        }
        return {
          content: modelCall === 2
            ? '{"answer":"received:parity"}'
            : '{"answer":"stream answer"}',
        };
      },
    },
  });
  try {
    const result = await agent.run("answer from the host model");
    assert.equal(result.content, '{"answer":"received:parity"}');
    assert.equal(requests[0].messages.at(-1).content, "answer from the host model");
    assert.equal(requests[0].tools[0].function.name, "echo");
    assert.deepEqual(requests[0].output_schema, outputSchema);
    assert.equal(requests[0].options.temperature, 0.25);

    const events = [];
    for await (const event of agent.stream("stream from the host model"))
      events.push(event);
    assert.ok(events.some((event) => JSON.stringify(event).includes("stream answer")));
    assert.equal(requests[2].messages.at(-1).content, "stream from the host model");
  } finally {
    agent.close();
  }
});
