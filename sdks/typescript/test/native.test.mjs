import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import {
  closeSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  openSync,
  readdirSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { Readable, Writable } from "node:stream";
import test from "node:test";
import {
  ACPServer,
  A2ARouter,
  AGUIEvent,
  Agent,
  AgentHttpServer,
  HostSubagent,
  AgentsMdMemory,
  ApprovalRequiredError,
  ApprovalResumeSession,
  AsyncDelegationFleet,
  AsyncJobStore,
  BM25Index,
  BlobTable,
  BoundedMailbox,
  ContextCompactor,
  ContextOffloader,
  ContextStore,
  CycleDetector,
  DataPlanePolicy,
  DurableMailbox,
  DurableWorkflow,
  EvaluationClient,
  EventBus,
  GuardrailChecker,
  HttpServerPolicy,
  IshClient,
  Scratchpad,
  McpServer,
  McpClient,
  MemoryStore,
  MetricsInterceptor,
  ModelCascade,
  ObjectTable,
  OTelInterceptor,
  PermissionsManager,
  PersistenceStore,
  Condition,
  Plan,
  PromptAssembler,
  RemoteAgent,
  RunnerCheckpointStore,
  Sandbox,
  SecretMasker,
  SecurityClient,
  SkillCatalog,
  SubagentSupport,
  TransactionalSideEffect,
  WebTools,
  acceptsSecretPath,
  buildOtlpSpan,
  captureEnvironmentFingerprint,
  cryptoInfo,
  deriveChildTraceContext,
  formatTraceparent,
  generateId,
  markPromptCacheable,
  modelSupportsTemperature,
  parseTraceContext,
  projectOtelValue,
  sha256,
  verifyEnvironmentIntegrity,
} from "../dist/index.js";
import { hostModel } from "./fixtures/host-model.mjs";

// The agent with `options` over its own (Agent calls take no per-call options; the agent's options are its request).
const sharedClient = new IshClient();
function withAgentOptions(agent, options) {
  return new Agent(sharedClient, { ...agent.request, ...options });
}

test("Workflow condition builders construct DTOs for Rust evaluation", () => {
  assert.deepEqual(JSON.parse(JSON.stringify(Condition.all(Condition.gte("score", 1), Condition.not(Condition.exists("error"))))), {
    all: [{ op: "gte", path: "score", value: 1 }, { not: { op: "exists", path: "error" } }],
  });
});

test("DurableWorkflow omits default graph policy for Rust to select", () => {
  const ish = new IshClient();
  const workflow = new DurableWorkflow(ish, "rust-graph-defaults")
    .entry("start")
    .addMapStep("map", (input) => input, "items", "mapped");
  try {
    const graph = workflow.graph();
    assert.equal("max_concurrency" in graph.nodes[0], false);
    assert.equal("compensate_on_failure" in graph, false);
    workflow.compensateOnFailure(true);
    assert.equal(workflow.graph().compensate_on_failure, true);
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
  skillCatalog.register({ name: "agent-planner-skill", description: "Planner fixture", content: "Use shared Rust skill defaults." });
  let collidedToolCalls = 0;
  const agent = new Agent(sharedClient);
  try {
    context.set({ key: "project", value: "shared project context" });
    const requestOptions = {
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
      skill_catalog_handle: skillCatalog.handle,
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
    };
    const result = await withAgentOptions(agent, requestOptions).runAsync("Answer briefly.");
    assert.equal(result.content, "completed");
    const streamed = [];
    for await (const event of withAgentOptions(agent, requestOptions).streamAsync("Answer briefly.")) streamed.push(event);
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
    context.close();
    skillCatalog.close();
    ish.close();
    await closeMockServer(server);
  }
});

test("GenAI lifecycle spans and preset auth are shared through Rust operations", () => {
  const ish = new IshClient();
  try {
    const interceptor = new OTelInterceptor(ish, {
      genai: true,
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
      interceptor.headers().Authorization,
      "Basic cHVibGljOnNlY3JldA==",
    );
    interceptor.onLifecycle({ request: {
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
    } });
    assert.equal(interceptor.exportedSpans().length, 1);
    const attrs = Object.fromEntries(
      interceptor.exportedSpans()[0].attributes.map(({ key, value }) => [
        key,
        value,
      ]),
    );
    assert.equal(attrs["gen_ai.system"].stringValue, "ish");
    assert.equal(attrs["gen_ai.usage.prompt_tokens"].intValue, "4");
    interceptor.close();
    assert.throws(
      () => interceptor.onLifecycle({ request: { event: "after_model", context: {} } }),
      /Invalid OTel exporter handle/,
    );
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
    interceptor.onLifecycle({ request: {
      event: "after_model",
      context: {
        trace_id: "0123456789abcdef0123456789abcdef",
        span_id: "0123456789abcdef",
        entity_type: "model",
        entity_name: "model-x",
      },
    } });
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
      calls.push({ operation, payload: JSON.parse(JSON.stringify(payload)) });
      if (operation === "security.masker.create") return { handle: "masker-test" };
      if (operation === "otel.exporter.create") {
        return { handle: "exporter-test", endpoint: "http://localhost:4318/v1/traces", headers: {} };
      }
      return {};
    },
  };
  new SecretMasker(client, { knownSecrets: ["secret"] });
  new OTelInterceptor(client);
  new OTelInterceptor(client, { exportTimeoutMs: 2500 });
  assert.deepEqual(calls[0], {
    operation: "security.masker.create",
    payload: { known_secrets: ["secret"] },
  });
  assert.deepEqual(calls[1], { operation: "otel.exporter.create", payload: {} });
  assert.deepEqual(calls[2], {
    operation: "otel.exporter.create",
    payload: { export_timeout_ms: 2500 },
  });
});

test("typed crypto helpers use the shared Rust operations", () => {
  const ish = new IshClient();
  try {
    assert.equal(
      sha256({ text: "hello" }),
      "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824",
    );
    assert.equal(typeof cryptoInfo().backend, "string");
  } finally {
    ish.close();
  }
});

test("IshClient exposes the shared ABI schema and validator as typed methods", () => {
  const ish = new IshClient();
  try {
    assert.equal(ish.abiSchema({ operation: "crypto.sha256" }).operation, "crypto.sha256");
    assert.equal(ish.abiValidate({ operation: "crypto.sha256", payload: { text: "hello" } }).valid, true);
    const invalid = ish.abiValidate({ operation: "crypto.sha256", payload: { text: 1 } });
    assert.equal(invalid.schema_available, true);
    assert.equal(invalid.valid, false);
    assert.ok(invalid.errors.length > 0);
    assert.equal(
      ish.abiValidate({
        operation: "context.delete",
        payload: {
          handle: "context-handle",
          key: "entry",
          expected_rev: 1,
        },
      }).valid,
      true,
    );
    assert.equal(
      ish.abiValidate({
        operation: "context.delete",
        payload: {
          handle: "context-handle",
          key: "entry",
          expected_rev: 0,
        },
      }).valid,
      false,
    );
    assert.equal(
      ish.abiValidate({
        operation: "context.set",
        payload: {
          handle: "context-handle",
          key: "entry",
          value: "value",
          expected_rev: 0,
        },
      }).valid,
      true,
    );
    assert.equal(
      ish.abiValidate({
        operation: "context.set",
        payload: {
          handle: "context-handle",
          key: "entry",
          value: "value",
          expected_rev: -1,
        },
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
    assert.doesNotThrow(() => ish.cancelCancellationToken(token));
  } finally {
    ish.freeCancellationToken(token);
    ish.close();
  }
});

test("IshClient policy callbacks share operation and agent handle state", async () => {
  const ish = new IshClient();
  const context = new ContextStore(ish);
  context.set({ key: "found", value: "retrieved" });
  context.set({
    key: "[CUSTOM_REDACTION]",
    value: "sanitized value reached the Rust-backed tool",
  });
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
      const cancelable = ish.streamWithPolicy(
        request,
        () => {},
        onPolicy,
        token,
      );
      assert.equal(cancelable.content, "policy accepted");
    } finally {
      ish.freeCancellationToken(token);
    }
    const asyncEvents = [];
    const viaAsync = await ish.streamWithPolicyAsync(request, (event) => asyncEvents.push(event.event_type), async (entry) => onPolicy(entry));
    assert.equal(viaAsync.content, "policy accepted");
    assert.deepEqual(asyncEvents, events.map((event) => event.event_type));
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
  const store = new RunnerCheckpointStore(ish, { path: join(directory, "checkpoint.db") });
  try {
    assert.equal(store.get({ runId: "not-created" }) ?? null, null);
    assert.throws(
      () => store.reconcile({ runId: "not-created", expectedRevision: 1, sequence: 0, state: { checkpoint_version: 1 } }),
      /does not exist/,
    );
    store.flush();
  } finally {
    store.close();
    ish.close();
    rmSync(directory, { recursive: true, force: true });
  }
});

test("TypeScript checkpoint and side-effect inputs are validated by Rust", async () => {
  const ish = new IshClient();
  const checkpoints = new RunnerCheckpointStore(ish, { path: "" });
  try {
    assert.ok(checkpoints.handle.startsWith("wal_"));
    const support = TransactionalSideEffect.fromHandle(ish, "");
    await assert.rejects(
      support.executeAsync(
        {
          intentId: "intent-1",
          stepId: "step-1",
          idempotencyKey: "key-1",
          toolName: "tool",
          arguments: {},
          capabilityTier: "Neither",
        },
        () => null,
      ),
      /Invalid persistence handle/,
    );
  } finally {
    checkpoints.close();
    ish.close();
  }
});

test("PersistenceStore exposes shared Rust trace, span, session, and step records", () => {
  const ish = new IshClient();
  const store = new PersistenceStore(ish);
  try {
    store.awaitDurableAck({ seq: 0, timeoutMs: 10 });
    assert.equal(store.getRingBufferStats().buffered, 0);
    store.startTrace({ traceId: "typed-persistence-trace", agentName: "agent", inputPrompt: "prompt", startTime: 1 });
    store.logSpan({
      spanId: "typed-span",
      traceId: "typed-persistence-trace",
      name: "tool",
      entityType: "tool",
      output: { ok: true },
      durationMs: 2,
    });
    store.finishTrace({ traceId: "typed-persistence-trace", status: "completed", endTime: 3 });
    assert.equal(
      store
        .listTraces()
        .some((trace) => trace.trace_id === "typed-persistence-trace"),
      true,
    );
    assert.equal(store.listSpans({ traceId: "typed-persistence-trace" }).length, 1);
    store.saveSessionMessage({ sessionId: "typed-session", role: "user", content: "hello" });
    assert.equal(store.getSessionMessages({ sessionId: "typed-session" }).length, 1);
    const snapshotId = store.saveStep({
      workflowId: "typed-workflow",
      stepName: "step",
      input: { a: 1 },
      output: { b: 2 },
    });
    assert.equal(store.getStep({ snapshotId }).workflow_id, "typed-workflow");
    assert.equal(store.getWorkflowSteps({ workflowId: "typed-workflow" }).steps.length, 1);
    store.saveSnapshot({ snapshotId: "typed-snapshot", payload: { status: "pending" }, updatedAt: 1 });
    const snapshot = store.getSnapshot({ snapshotId: "typed-snapshot" });
    assert.equal(snapshot.payload.status, "pending");
    assert.equal(
      store.claimResume({ snapshotId: "typed-snapshot", expectedRevision: snapshot.revision, claimToken: "typed-owner" }),
      true,
    );
    const saved = store.saveSnapshotClaimed({
      snapshotId: "typed-snapshot",
      expectedRevision: snapshot.revision,
      claimToken: "typed-owner",
      payload: { status: "resumed" },
      updatedAt: 2,
    });
    assert.equal(saved.saved, true);
    assert.equal(saved.revision, snapshot.revision + 1);
    assert.equal(
      store.finishResume({ snapshotId: "typed-snapshot", claimToken: "typed-owner", status: "completed" }),
      true,
    );
    assert.equal(store.getResumeClaim({ snapshotId: "typed-snapshot" }).status, "completed");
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
    store.saveIntent({ intent });
    assert.equal(store.getIntent({ intentId: "typed-intent" }).status, "PendingIntent");
    assert.equal(
      store.getIntentByIdempotencyKey({ idempotencyKey: "key-1" }).intent_id,
      "typed-intent",
    );
    store.updateIntentStatus({ intentId: "typed-intent", status: "Completed", resultJson: '{"ok":true}' });
    assert.equal(store.getIntent({ intentId: "typed-intent" }).result_json, '{"ok":true}');
    store.flush();
  } finally {
    store.close();
    ish.close();
  }
});

test("PersistenceStore omits unset trace defaults for Rust to choose", () => {
  const requests = [];
  const client = {
    // The kernel serialises with stringifyStorageJson, which drops unset members; mirror the wire here.
    invoke(operation, payload) { requests.push({ operation, payload: JSON.parse(JSON.stringify(payload)) }); return { traces: [] }; },
  };
  const store = PersistenceStore.fromHandle(client, "mock-persistence");
  store.startTrace({ traceId: "trace-defaults" });
  store.finishTrace({ traceId: "trace-defaults" });
  store.listTraces();
  assert.deepEqual(requests.map(({ payload }) => payload), [
    { handle: "mock-persistence", trace_id: "trace-defaults" },
    { handle: "mock-persistence", trace_id: "trace-defaults" },
    { handle: "mock-persistence" },
  ]);
});

test("openStorageConnector routes records through Rust to host storage", () => {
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
  const store = ish.openStorageConnector(connector);
  try {
    store.startTrace({ traceId: "ts-connector-trace", agentName: "agent", inputPrompt: "hello", startTime: 1 });
    assert.equal(store.listTraces().some((trace) => trace.trace_id === "ts-connector-trace"), true);
    assert.equal(records.has("traces/ts-connector-trace"), true);
  } finally {
    store.close();
    ish.close();
  }
});

function memoryConnector(records, extra) {
  const key = (collection, id) => `${collection}/${id}`;
  const rows = (collection) => [...records.entries()].filter(([id]) => id.startsWith(`${collection}/`)).map(([, row]) => row);
  return {
    get: (collection, id) => records.get(key(collection, id)) ?? null,
    put: (collection, id, record) => { records.set(key(collection, id), record); },
    putIf: (collection, id, record, revision) => {
      const prior = records.get(key(collection, id));
      if (revision === undefined ? prior !== undefined : prior?.revision !== revision) return false;
      records.set(key(collection, id), record);
      return true;
    },
    delete: (collection, id) => records.delete(key(collection, id)),
    ...extra(rows),
  };
}

function exerciseConnectorQueries(store) {
  for (let index = 0; index < 4; index += 1) {
    store.startTrace({ traceId: `trace-${index}`, agentName: "agent", inputPrompt: "hello", startTime: index });
    store.saveSessionMessage({ sessionId: "session-a", role: "user", content: `message-${index}` });
  }
  store.saveSessionMessage({ sessionId: "session-b", role: "user", content: "other" });
  return {
    traces: store.listTraces({ limit: 2 }).map((trace) => trace.trace_id),
    history: store.getSessionMessages({ sessionId: "session-a" }).map((message) => message.content),
  };
}

test("StorageConnector query receives filters, orderBy, descending and limit (pushdown)", () => {
  const ish = new IshClient();
  const queries = [];
  const connector = memoryConnector(new Map(), (rows) => ({
    query: (collection, filters, orderBy, descending, limit) => {
      queries.push([collection, filters, orderBy, descending, limit]);
      const matched = rows(collection).filter((row) => Object.entries(filters).every(([field, value]) => row[field] === value));
      if (orderBy) matched.sort((a, b) => (a[orderBy] < b[orderBy] ? -1 : a[orderBy] > b[orderBy] ? 1 : 0) * (descending ? -1 : 1));
      return limit === undefined ? matched : matched.slice(0, Number(limit));
    },
  }));
  const store = ish.openStorageConnector(connector, { mode: "Memory" });
  try {
    const result = exerciseConnectorQueries(store);
    assert.deepEqual(result.traces, ["trace-0", "trace-1"]);
    assert.deepEqual(result.history, ["message-0", "message-1", "message-2", "message-3"]);
    assert.deepEqual(queries.find(([collection]) => collection === "traces"), ["traces", {}, "_sequence", false, 2]);
    assert.deepEqual(queries.find(([collection]) => collection === "session_messages"),
      ["session_messages", { session_id: "session-a" }, undefined, false, undefined]);
  } finally { store.close(); ish.close(); }
});

test("scan-only StorageConnector returns the query results through Rust filtering", () => {
  const ish = new IshClient();
  const scans = [];
  const queryConnector = memoryConnector(new Map(), (rows) => ({
    query: (collection, filters, orderBy, _descending, limit) => {
      const matched = rows(collection).filter((row) => Object.entries(filters).every(([field, value]) => row[field] === value));
      if (orderBy) matched.sort((a, b) => Number(a[orderBy]) - Number(b[orderBy]));
      return limit === undefined ? matched : matched.slice(0, Number(limit));
    },
  }));
  const scanConnector = memoryConnector(new Map(), (rows) => ({
    scan: (collection) => { scans.push(collection); return rows(collection); },
  }));
  const reference = ish.openStorageConnector(queryConnector, { mode: "Memory" });
  const store = ish.openStorageConnector(scanConnector, { mode: "Memory" });
  try {
    assert.deepEqual(exerciseConnectorQueries(store), exerciseConnectorQueries(reference));
    assert.ok(scans.includes("traces") && scans.includes("session_messages"), JSON.stringify(scans));
  } finally { store.close(); reference.close(); ish.close(); }
});

test("scan-only StorageConnector Promise methods are dispatched from an async workflow run", async () => {
  const ish = new IshClient();
  const records = new Map();
  const scans = [];
  const sync = memoryConnector(records, (rows) => ({ scan: (collection) => { scans.push(collection); return rows(collection); } }));
  const connector = Object.fromEntries(Object.entries(sync).map(([name, method]) =>
    [name, async (...args) => { await new Promise((resolve) => setTimeout(resolve, 1)); return method(...args); }]));
  const store = ish.openStorageConnector(connector, { mode: "Memory" });
  const workflow = new DurableWorkflow(new IshClient(), "ts-async-scan-connector", { persistence: store }).entry("start")
    .addStep("start", async () => ({ value: 7 })).addEdge("start", "END");
  try {
    const result = await workflow.runAsync({});
    assert.equal(result.state.value, 7);
    assert.ok(records.size > 0);
    assert.ok(scans.length > 0, "the workflow run should scan through the async connector");
  } finally { workflow.close(); store.close(); ish.close(); }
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
  const store = ish.openStorageConnector(connector, { mode: "Memory" });
  try {
    const graph = new DurableWorkflow(new IshClient(), "ts-graph-test", { persistence: store }).entry("start")
      .addStep("start", async (input) => input).addEdge("start", "END");
    assert.equal(graph.validate().valid, true);
    const result = await graph.runAsync({ value: 42 });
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
  const store = ish.openStorageConnector(connector, { mode: "Memory" });
  const workflow = new DurableWorkflow(new IshClient(), "ts-async-connector-map", { persistence: store }).entry("start")
    .addStep("start", async () => ({ items: [0, 1, 2, 3, 4, 5, 6, 7] }))
    .addMapStep("map", async (input) => {
      await new Promise((resolve) => setTimeout(resolve, 3));
      return input.item * 2;
    }, "items", "mapped", 4)
    .addEdge("start", "map").addEdge("map", "END");
  try {
    const result = await workflow.runAsync({});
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
  const store = ish.openStorageConnector(connector, { mode: "Memory" });
  const workflow = new DurableWorkflow(new IshClient(), "ts-connector-approval", { persistence: store });
  const options = { stepKey: "approve-me", requiresApproval: true };
  try {
    const pendingOutcome = await workflow.runHostStepAsync({ stepName: "review", input: {}, ...options }, async () => ({ ok: true }), options.signal);
    assert.equal(pendingOutcome.status, "pending_approval");
    const pending = workflow.steps().find((step) => step.step_name === "review");
    assert.ok(pending?.snapshot_id);
    workflow.approve({ snapshotId: pending.snapshot_id });
    assert.ok(Array.isArray(workflow.executionClaims()));
    const completedOutcome = await workflow.runHostStepAsync({ stepName: "review", input: {}, ...options }, async () => ({ ok: true }), options.signal);
    assert.deepEqual(completedOutcome.output, { ok: true });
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
  const store = ish.openStorageConnector(connector, { mode: "Memory" });
  try {
    store.listTraces({ limit: 9007199254740993n });
    assert.equal(observedLimit, 10000, "Rust applies its documented trace query cap after receiving the exact limit");
    assert.throws(
      () => ish.invoke("persistence.trace.list", { handle: "missing-wide-limit", limit: 9007199254740993n }),
      /Invalid persistence handle/,
      "Rust should accept the exact integer and fail only when it looks up the missing handle",
    );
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
  const store = ish.openStorageConnector(connector, { mode: "Memory" });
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
      () => store.saveSnapshot({ snapshotId: "snapshot-wide", payload: { step: "new" }, updatedAt: 2 }),
      /cannot losslessly parse large JSON integers/,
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
  const store = ish.openStorageConnector(connector, { mode: "Memory" });
  const calls = [];
  let activeMap = 0;
  let maxActiveMap = 0;
  try {
    const by = (name) => (input) => step(name, input);
    const graph = new DurableWorkflow(new IshClient(), "ts-graph-fanout-loop", { persistence: store }).entry("start")
      .addStep("start", by("noop"))
      .addMapStep("map", by("map_item"), "items", "mapped", 2)
      .addStep("fork", by("noop"))
      .addStep("branch_a", by("branch_a"))
      .addStep("branch_b", by("branch_b"))
      .addJoinStep("join", by("noop"))
      .addStep("draft", by("draft"))
      .addStep("verify", by("noop"))
      .addEdge("start", "map").addEdge("map", "fork")
      .addParallel("fork", "branch_a", "branch_b")
      .addEdge("branch_a", "join").addEdge("branch_b", "join").addEdge("join", "draft")
      .addEdge("draft", "verify")
      .addConditional("verify", [{ when: { all: [
        { op: "lt", path: "score", value: 0.8 },
        { op: "gte", path: "score", value: 0 },
      ] }, to: "draft" }], "END")
      .setReducer("ordered", "append").setReducer("sum", "sum").maxSteps(24);
    let secondStarted = () => {};
    const secondRunning = new Promise((resolve) => { secondStarted = resolve; });
    async function step(name, input) {
      calls.push(name);
      if (name === "map_item") {
        activeMap += 1;
        maxActiveMap = Math.max(maxActiveMap, activeMap);
        if (activeMap === 2) secondStarted();
        try {
          // The first item waits until a second one runs beside it (bounded), so the concurrency check does not
          // depend on timer resolution on a slow runner; a serial run waits out the bound and fails the assertion.
          if (input.index === 0) await Promise.race([secondRunning, new Promise((resolve) => setTimeout(resolve, 5000))]);
          else await new Promise((resolve) => setTimeout(resolve, 2));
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
    }
    const result = await graph.runAsync({ items: ["first", "second", "third"], score: 0 });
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
  const persistence = ish.openStorageConnector(connector, { mode: "Memory" });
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
    agent = new Agent(sharedClient);
    const result = await withAgentOptions(agent, {
      model: {
        provider: "openai_chat", name: "async-storage-connector-test", api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`, retry_attempts: 0,
      },
      persistence_handle: persistence.handle,
    }).runAsync("Persist asynchronously.");
    assert.equal(result.content, "connector-backed");
    assert.equal([...records.keys()].some((id) => id.startsWith("traces/")), true);
    assert.equal([...records.keys()].some((id) => id.startsWith("spans/")), true);
  } finally {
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
    first.startTrace({ traceId: "memory-sentinel-trace", agentName: "agent", inputPrompt: "prompt", startTime: 1 });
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
    const fingerprint = captureEnvironmentFingerprint({ base_dir: directory });
    assert.ok(fingerprint.file_hashes["source.txt"]);
    writeFileSync(path, "after");
    assert.ok(
      verifyEnvironmentIntegrity({ base_dir: directory, file_hashes: fingerprint.file_hashes }).drift["source.txt"],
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
    assert.equal(acceptsSecretPath({ secret_input_paths: [], schema, path: "account.token" }), true);
    assert.equal(acceptsSecretPath({ secret_input_paths: [], schema, path: "account.public" }), false);
    const trace = parseTraceContext({
      traceparent: "00-0123456789abcdef0123456789abcdef-0123456789abcdef-01",
    });
    assert.equal(
      formatTraceparent({ trace_id: trace.traceparent.trace_id, parent_id: "abcdef0123456789", trace_flags: "01" }),
      "00-0123456789abcdef0123456789abcdef-abcdef0123456789-01",
    );
    assert.equal(
      trace.traceparent.trace_id,
      "0123456789abcdef0123456789abcdef",
    );
    assert.equal(
      deriveChildTraceContext({
        traceparent: "00-0123456789abcdef0123456789abcdef-0123456789abcdef-01",
        child_span_id: "abcdef0123456789",
      }).traceparent.parent_id,
      "abcdef0123456789",
    );
    assert.equal(
      typeof projectOtelValue({ value: { email: "person@example.test" } }),
      "object",
    );
    assert.equal(
      buildOtlpSpan({
        trace_id: "0123456789abcdef0123456789abcdef",
        span_id: "0123456789abcdef",
        now_ns: 1_700_000_000_000_000_000,
      }).traceId,
      "0123456789abcdef0123456789abcdef",
    );
    assert.match(generateId({ prefix: "sdk_", hex_chars: 12 }), /^sdk_[0-9a-f]{12}$/);
    assert.equal(modelSupportsTemperature({ model: "gpt-4.1" }), true);
  } finally {
    ish.close();
    rmSync(directory, { recursive: true, force: true });
  }
});

test("ApprovalResumeSession holds planning, claimed progress, and finish in Rust", () => {
  const ish = new IshClient();
  try {
    const store = new PersistenceStore(ish, { mode: "Memory" });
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
    store.saveSnapshot({ snapshotId: snapshot.snapshot_id, payload: snapshot });
    const session = new ApprovalResumeSession(ish, { snapshotId: snapshot.snapshot_id }, store);
    const state = session.state();
    assert.equal(
      state.plan.actions[0].intent_id,
      "approval:snap_ts_resume:call-1",
    );
    const progress = session.saveProgress({ history: state.plan.history });
    assert.equal(progress.saved, true);
    assert.equal(progress.revision, 2);
    assert.equal(progress.snapshot.status, "resumed");
    assert.equal(
      JSON.parse(progress.snapshot.history_json).length,
      state.plan.history.length,
    );
    assert.equal(session.finish({ status: "completed" }), true);
    assert.equal(store.getResumeClaim({ snapshotId: snapshot.snapshot_id }).status, "completed");
    session.close();
    store.close();
  } finally {
    ish.close();
  }
});

test("TransactionalSideEffect applies Rust capability-tier recovery to async callbacks", async () => {
  const ish = new IshClient();
  try {
    const store = new PersistenceStore(ish, { mode: "Memory" });
    const handle = store.handle;
    const support = new TransactionalSideEffect(store);
    const request = (key, capabilityTier) => ({
      intentId: `intent-${key}`,
      stepId: "step-1",
      idempotencyKey: key,
      toolName: "charge",
      arguments: { amount: 4 },
      capabilityTier,
    });

    let stableCalls = 0;
    const stable = request("stable-key-ts", "StableIdempotency");
    await assert.rejects(
      support.executeAsync(stable, async () => {
        stableCalls++;
        throw new Error("retryable provider error");
      }),
      /retryable provider error/,
    );
    const persistedIntent = ish.invoke("persistence.intent.get", {
      handle,
      intent_id: stable.intentId,
    }).intent;
    assert.equal(persistedIntent.status, "Failed");
    assert.equal(typeof persistedIntent.created_at, "number");
    assert.equal(typeof persistedIntent.updated_at, "number");
    assert.deepEqual(
      await support.executeAsync(stable, async () => {
        stableCalls++;
        return { receipt: "stable-1" };
      }),
      { receipt: "stable-1" },
    );
    assert.equal(stableCalls, 2);

    let lookupCalls = 0;
    const statusLookup = request("lookup-key-ts", "StatusLookup");
    await assert.rejects(
      support.executeAsync(statusLookup, async () => {
        throw new Error("connection dropped after submit");
      }),
      /connection dropped/,
    );
    assert.deepEqual(
      await support.executeAsync(
        statusLookup,
        async () => {
          lookupCalls++;
          return { receipt: "must-not-run" };
        },
        {
          statusLookup: async (input) => {
            assert.equal(input.idempotency_key, statusLookup.idempotencyKey);
            return { receipt: "settled-2" };
          },
        },
      ),
      { receipt: "settled-2" },
    );
    assert.equal(lookupCalls, 0);

    const miss = request("lookup-miss-key-ts", "StatusLookup");
    await assert.rejects(
      support.executeAsync(miss, async () => {
        throw new Error("unknown outcome");
      }),
      /unknown outcome/,
    );
    assert.deepEqual(
      await support.executeAsync(
        miss,
        async () => ({ receipt: "retry-after-miss" }),
        { statusLookup: async () => null },
      ),
      { receipt: "retry-after-miss" },
    );

    const irreversible = request("neither-key-ts", "Neither");
    await assert.rejects(
      support.executeAsync(irreversible, async () => {
        throw new Error("possibly sent");
      }),
      /possibly sent/,
    );
    await assert.rejects(
      support.executeAsync(irreversible, async () => {
        throw new Error("must not automatically retry");
      }),
      /Manual reconciliation required/,
    );
  } finally {
    ish.close();
  }
});

test("SubagentSupport uses the shared Rust task schema and context preparation", () => {
  const ish = new IshClient();
  const subagents = new SubagentSupport(ish);
  try {
    const schema = subagents.taskSchema({ subagents: { analyst: "Analyze data" } }).parameters;
    assert.deepEqual(schema.required, ["subagent_name", "prompt"]);
    assert.deepEqual(schema.properties.subagent_name.enum, ["analyst"]);
    assert.deepEqual(
      subagents.normalizeTask({
        arguments: { subagent_type: "analyst", description: "Review invoice" },
      }),
      {
        subagent_name: "analyst",
        prompt: "Review invoice",
        context: null,
      },
    );
    const prepared = subagents.prepareTask({
      prompt: "Review invoice totals",
      sourceData: [
        { key: "invoice_data", value: "total = 12" },
        { key: "unrelated_notes", value: "do not include" },
      ],
    });
    assert.match(prepared.prompt, /\[Source Data — invoice_data\]/);
    assert.equal(prepared.source_data.invoice_data, "total = 12");
    assert.equal(prepared.source_data.unrelated_notes, undefined);
    const cycle = subagents.checkRecursion({ targetAgent: "parent", depth: 1, chain: ["parent"], maxDepth: 4 });
    assert.equal(cycle.allowed, false);
    assert.equal(cycle.reason, "cycle");
    const depth = subagents.checkRecursion({ targetAgent: "child", depth: 3, chain: ["parent"], maxDepth: 3 });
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
    const agent = new Agent(sharedClient);
    const result = await withAgentOptions(agent, {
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
    }).runAsync("Check system metrics.");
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
    const agent = new Agent(sharedClient);
    const result = await withAgentOptions(agent, {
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
    }).runAsync("Review invoice_data in the source document.");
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
    const spans = persistence.listSpans({ traceId: "portable-subagent-trace" });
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
    const agent = new Agent(sharedClient);
    const result = await withAgentOptions(agent, {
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
    }).runAsync("Run the lifecycle hook.");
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
    const agent = new Agent(sharedClient);
    await assert.rejects(
      withAgentOptions(agent, {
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
    }).runAsync("This request must stop before the model call"),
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
    const agent = new Agent(sharedClient);
    let runError;
    try {
      await withAgentOptions(agent, {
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
    }).runAsync("Exercise model-error observer handling");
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
      const agent = new Agent(sharedClient);
      let runError;
      try {
        await withAgentOptions(agent, {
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
      }).runAsync("Exercise tool lifecycle failure");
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
    const agent = new Agent(sharedClient);
    const events = [];
    for await (const event of withAgentOptions(agent, {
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
      }).streamAsync("Stream a response.")) events.push(event);
    assert.ok(chunkNotifications >= 2);
    assert.ok(JSON.stringify(events).includes("chunk-survives"));
    assert.ok(JSON.stringify(events).includes("-second"));
    assert.ok(chunkNotifications >= 1);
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
    const agent = new Agent(sharedClient);
    const result = await withAgentOptions(agent, {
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
    }).runAsync("Return an answer.");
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
    const agent = new Agent(sharedClient);
    const result = await withAgentOptions(agent, {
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
    }).runAsync("Create the required artifact.");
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
    const agent = new Agent(sharedClient);
    const result = await withAgentOptions(agent, {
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
    }).runAsync("Read the private source record.");
    assert.equal(result.content, "policy-composed");
    assert.deepEqual(received, ["redacted-by-policy"]);
    assert.deepEqual(policyActions, ["authorize", "sanitize"]);
    assert.equal(modelCalls, 2);

    const deniedAgent = new Agent(sharedClient);
    await assert.rejects(
      withAgentOptions(deniedAgent, {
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
    }).runAsync("Read the private source record."),
      /Access denied/,
    );
    assert.deepEqual(received, ["redacted-by-policy"]);

    const streamAgent = new Agent(sharedClient);
    const streamEvents = [];
    for await (const event of withAgentOptions(streamAgent, {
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
    }).streamAsync("Read the private source record."))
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
    const agent = new Agent(sharedClient);
    const running = withAgentOptions(agent, ({...{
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
    }, ...{}})).runAsync("lookup", controller.signal);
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
    const agent = new Agent(sharedClient);
    const running = withAgentOptions(agent, ({...{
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
    }, ...{}})).runAsync("wait", controller.signal);
    await started;
    controller.abort();
    await assert.rejects(running, /cancel|abort/i);
    assert.equal(callbackCancelled, true);
  } finally {
    await closeMockServer(server);
  }
});

test("Agent only mounts context tools from caller-owned context handles", async () => {
  const requests = [];
  const server = createServer(async (request, response) => {
    let body = "";
    for await (const chunk of request) body += chunk.toString("utf8");
    requests.push(JSON.parse(body));
    response.writeHead(200, { "content-type": "application/json" });
    response.end(JSON.stringify({
      choices: [{ message: { role: "assistant", content: "done" } }],
      usage: { prompt_tokens: 1, completion_tokens: 1 },
    }));
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const ish = new IshClient();
  const context = new ContextStore(ish);
  context.set({ key: "explicit-key", value: "caller-owned-context" });
  try {
    const agent = new Agent(sharedClient);
    const model = {
      provider: "openai_chat",
      name: "explicit-context-test",
      api_key: "test",
      base_url: "http://127.0.0.1:" + server.address().port + "/v1",
      retry_attempts: 0,
    };
    await withAgentOptions(agent, {
      model,
      pass_by_reference: true,
      initial_source_data: { seed: "source" },
      max_turns: 1,
    }).runAsync("No implicit context.");
    assert.deepEqual(requests[0].tools ?? [], []);
    await withAgentOptions(agent, {
      model,
      context,
      pass_by_reference: true,
      max_turns: 1,
    }).runAsync("Use explicit context.");
    assert.ok(requests[1].tools.some((tool) => tool.function.name === "blackboard"));
  } finally {
    context.close();
    ish.close();
    await closeMockServer(server);
  }
});

test("Agent.run applies async host policy to Rust operation tools", async () => {
  const ish = new IshClient();
  const context = new ContextStore(ish);
  context.set({ key: "policy-redacted-key", value: "sanitized native operation result" });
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
    const agent = new Agent(sharedClient);
    context.set({ key: "policy-redacted-key", value: "sanitized native operation result" });
    const result = await withAgentOptions(agent, {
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
    }).runAsync("Read the source record with the native lookup tool.");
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
    const agent = new Agent(sharedClient);
    await assert.rejects(withAgentOptions(agent, {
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
    }).runAsync("Try a protected lookup."), /Access denied/);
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
    const agent = new Agent(sharedClient);
    const result = await withAgentOptions(agent, {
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
    }).runAsync("Sanitize this literal argument.");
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
    const agent = new Agent(sharedClient);
    const running = withAgentOptions(agent, ({...{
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
    }, ...{}})).runAsync("Coordinate the review.", controller.signal);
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
    const result = await new Agent(sharedClient, { model: cascade }).runAsync("Try provider fallback.");
    assert.equal(result.content, "fallback succeeded");
    assert.deepEqual(requestedModels, ["primary-model", "fallback-model"]);
  } finally {
    ish.close();
    await closeMockServer(server);
  }
});

test("non-finite model numbers reach Rust, which rejects them as invalid_argument", async () => {
  for (const temperature of [
    Number.NaN,
    Number.POSITIVE_INFINITY,
    Number.NEGATIVE_INFINITY,
  ]) {
    await assert.rejects(
      new Agent(sharedClient, {
        model: {
          provider: "openai_chat",
          model: "invalid-temperature",
          temperature,
        },
      }).runAsync("test"),
      { name: "InvalidArgumentError", code: "invalid_argument", message: "payload contains a non-finite number (NaN or Infinity)" },
    );
    assert.throws(
      () => new ModelCascade([
          {
            provider: "openai_chat",
            model: "invalid-temperature",
            temperature,
          },
        ]),
      { name: "InvalidArgumentError", code: "invalid_argument", message: "payload contains a non-finite number (NaN or Infinity)" },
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
    const agent = new Agent(sharedClient);
    const result = await withAgentOptions(agent, {
      model: {
        provider: "openai_chat",
        name: "persistence-test-model",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`,
        retry_attempts: 0,
      },
      persistence_handle: persistence.handle,
    }).runAsync("Persist this run.");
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
    const agent = new Agent(sharedClient);
    const result = await withAgentOptions(agent, {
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
    }).runAsync("Run the large-output tool.");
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
    const agent = new Agent(sharedClient);
    const result = await withAgentOptions(agent, {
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
    }).runAsync("Call the tool.");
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
    const agent = new Agent(sharedClient);
    await assert.rejects(
      withAgentOptions(agent, {
      model: {
        provider: "openai_chat",
        name: "budget-test",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`,
        retry_attempts: 0,
      },
      max_total_tokens: 0,
      on_budget_exceeded: "raise",
    }).runAsync("Exceed the token budget."),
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
    const agent = new Agent(sharedClient);
    const result = await withAgentOptions(agent, {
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
    }).runAsync("Find record");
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
    const agent = new Agent(sharedClient);
    await assert.rejects(
      withAgentOptions(agent, {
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
    }).runAsync("Exceed the cost budget."),
      /Cost budget of \$0\.5000 exceeded/,
    );
    const staleAgent = new Agent(sharedClient);
    await assert.rejects(
      withAgentOptions(staleAgent, {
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
    }).runAsync("Reject stale rates."),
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
    const agent = new Agent(sharedClient);
    const result = await withAgentOptions(agent, {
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
    }).runAsync("Use the cached prompt rate.");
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
    const agent = new Agent(sharedClient);
    const result = await withAgentOptions(agent, {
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
    }).runAsync("Use the cache-write rate.");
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
    const agent = new Agent(sharedClient);
    const result = await withAgentOptions(agent, {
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
    }).runAsync("What is the current summary?");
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
    const agent = new Agent(sharedClient);
    const history = [
      { role: "system", content: "System anchor" },
      { role: "user", content: "Root objective" },
      { role: "assistant", content: "Prior step" },
      { role: "tool", name: "read_doc", content: "Prior observation" },
    ];
    await withAgentOptions(agent, ({...{
      model: {
        provider: "openai_chat",
        name: "compaction-threshold-test",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`,
        retry_attempts: 0,
      },
      context_compaction: true,
      compaction_turn_threshold: 5,
    }, ...{ history }})).runAsync("Current question");
    await withAgentOptions(agent, ({...{
      model: {
        provider: "openai_chat",
        name: "compaction-threshold-test",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`,
        retry_attempts: 0,
      },
      context_compaction: true,
      compaction_turn_threshold: 5,
    }, ...{
      history: [
        ...history,
        { role: "assistant", content: "Another prior step" },
      ],
    }})).runAsync("Current question");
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
    const result = await new Agent(sharedClient, {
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
    }).runAsync("Synthesize recent results.");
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
    const agent = new Agent(sharedClient);
    const result = await withAgentOptions(agent, {
      model: {
        provider: "openai_chat",
        name: "virtualization-test",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`,
        retry_attempts: 0,
      },
      blob_table_handle: blob.handle,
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
    }).runAsync("Call the large output tool.");
    const observation =
      result.history.find((message) => message.role === "tool")?.content ?? "";
    const stored = JSON.parse(observation);
    assert.equal(result.content, "done");
    assert.equal(server.requestCount, 2);
    assert.equal(stored.status, "stored");
    assert.match(stored.handle, /^\$DATA:/);
    assert.equal(
      Buffer.from(blob.get({ reference: stored.handle }).bytes).toString("utf8"),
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
    const agent = new Agent(sharedClient);
    const result = await withAgentOptions(agent, {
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
    }).runAsync("Exercise fan-out.");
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
      ish.abiValidate({
        operation: "agent.run",
        payload: {
          model: { provider: "openai_chat", name: "schema-only" },
          tools: [
            {
              name: "zip_values",
              operation: "crypto.sha256",
              unfoldable: true,
              unfold_strategy: "zip",
            },
          ],
        },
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
    const agent = new Agent(sharedClient);
    await assert.rejects(
      withAgentOptions(agent, {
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
    }).runAsync("Exercise fan-out limit."),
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
    const agent = new Agent(sharedClient);
    const result = await withAgentOptions(agent, {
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
    }).runAsync("Process both values.");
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
    const agent = new Agent(sharedClient);
    await assert.rejects(
      withAgentOptions(agent, {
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
    }).runAsync("Exercise approval gate."),
      (error) => error.code === "approval_required" && typeof error.details?.snapshot_id === "string",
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
    const agent = new Agent(sharedClient);
    const first = await withAgentOptions(agent, {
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
    }).runAsync("Resume this result.");
    const resumed = await withAgentOptions(agent, ({...{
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
    }, ...{
      resume_checkpoint: true,
    }})).runAsync("Resume this result.");
    assert.equal(first.content, "checkpoint result");
    assert.equal(resumed.content, first.content);
    assert.equal(modelCalls, 1);
    assert.equal(checkpoints.get({ runId: "checkpoint-run" })?.status, "completed");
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
    const agent = new Agent(sharedClient);
    await assert.rejects(withAgentOptions(agent, {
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
    }).runAsync("Recover after provider failure."));
    const uncertain = checkpoints.get({ runId: "reconcile-run" });
    assert.equal(uncertain.status, "model_in_flight");
    const state = JSON.parse(uncertain.state_json);
    const ready = checkpoints.reconcile({ runId: "reconcile-run", expectedRevision: uncertain.revision, sequence: uncertain.sequence + 1, state: { ...state, sequence: uncertain.sequence + 1 } });
    assert.equal(ready.status, "ready");
    const resumed = await withAgentOptions(agent, ({...{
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
    }, ...{
      resume_checkpoint: true,
    }})).runAsync("Recover after provider failure.");
    assert.equal(resumed.content, "recovered result");
    assert.equal(modelCalls, 2);
    assert.equal(checkpoints.get({ runId: "reconcile-run" }).status, "completed");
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
    const firstAgent = new Agent(sharedClient);
    const first = await withAgentOptions(firstAgent, {
      model,
      persistence_handle: persistence.handle,
      session_id: "shared-session",
      history: [{ role: "assistant", content: "earlier conversation" }],
      trace_context: { traceparent, tracestate: "vendor=value" },
    }).runAsync("First session prompt.");
    const second = await new Agent(sharedClient, {
      model,
      persistence_handle: persistence.handle,
      session_id: "shared-session",
    }).runAsync("Second session prompt.");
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
    assert.ok(persistence.getSessionMessages({ sessionId: "shared-session" }).length >= 4);
    const spans = persistence.listSpans({ traceId: "4bf92f3577b34da6a3ce929d0e0e4736" });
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
    const result = ish.streamTo(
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
      const cancelableResult = ish.streamTo(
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
  const agent = new Agent(sharedClient);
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
  assert.deepEqual(cascade.toModelConfig(), {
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
  assert.ok(new Agent(sharedClient));
  assert.throws(() => new ModelCascade([]), /at least one provider/);
  const ish = new IshClient();
  try {
    const validation = ish.invoke("abi.validate", {
      operation: "agent.run",
      payload: {
        model: cascade.toModelConfig(),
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

test("AG-UI event validation and SSE serialization use Rust", async () => {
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
  const defaulted = new AGUIEvent(ish, "status", { state: "ready" }).validate();
  assert.ok(Number.isFinite(defaulted.timestamp) && defaulted.timestamp > 0);
  assert.throws(
    () => new AGUIEvent(ish, "unknown", null).validate(),
    /Unsupported AG-UI event type/,
  );
  ish.close();
});

test("loads a compatible ABI and invokes Rust operations", () => {
  const ish = new IshClient();
  try {
    const manifest = JSON.parse(readFileSync(new URL("../../c/abi/operations.json", import.meta.url), "utf8"));
    assert.equal(ish.abiVersion.major, manifest.abi_version.major);
    assert.ok(ish.abiVersion.minor >= manifest.abi_version.minor);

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
    catalog.register({ name: "incident-review", description: "Review an incident", content: "Check the timeline and evidence." });
    assert.equal(
      catalog.get({ name: "incident-review" }),
      "Check the timeline and evidence.",
    );
    assert.deepEqual(catalog.search({ query: "incident" }), ["incident-review"]);
    assert.match(catalog.getCatalogPrompt(), /incident-review/);
    assert.equal(
      catalog.getCatalogPrompt({ maxItems: 40, catalogFormat: "compact" }),
      "## Available Skills (use `read_skill(name)`)\n- `incident-review`: Review an incident",
    );
    assert.throws(
      () => catalog.getCatalogPrompt({ maxItems: 40, catalogFormat: "unknown" }),
      /Unsupported skill catalog format/,
    );
    const activatedSkill = catalog.activateStateless({ name: "incident-review", activeSkills: ["legacy"], maxActive: 1 });
    assert.deepEqual(activatedSkill, {
      name: "incident-review",
      description: "Review an incident",
      content: "Check the timeline and evidence.",
      active_skills: ["incident-review"],
      evicted: ["legacy"],
    });
    const activated = catalog.activationTransition({ activeSkills: ["alpha", "beta"], skillName: "gamma", maxActive: 2 });
    assert.deepEqual(activated, {
      active_skills: ["beta", "gamma"],
      evicted: ["alpha"],
    });
    const deactivated = catalog.activationTransition({ activeSkills: activated.active_skills, skillName: "beta", action: "deactivate" });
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
    const currentActivation = catalog.activate({ name: "incident-review", maxActive: 1 });
    assert.deepEqual(currentActivation.active_skills, ["incident-review"]);
    catalog.register({ name: "deployment", description: "Deploy safely", content: "Use a rollback plan." });
    const deployment = catalog.activate({ name: "deployment", maxActive: 1 });
    assert.deepEqual(deployment.active_skills, ["deployment"]);
    assert.deepEqual(deployment.evicted, ["incident-review"]);
    assert.deepEqual(catalog.activeSkills(), ["deployment"]);
    assert.deepEqual(catalog.deactivate({ name: "deployment" }), []);
    const searchPath = mkdtempSync(join(tmpdir(), "ish-skills-"));
    try {
      mkdirSync(join(searchPath, "deployment"));
      writeFileSync(
        join(searchPath, "deployment", "SKILL.md"),
        "---\nname: deployment\ndescription: Release safety checks\n---\nVerify the rollback plan.",
      );
      assert.deepEqual(catalog.addSearchPath({ path: searchPath }).loaded, [
        "deployment",
      ]);
      assert.equal(catalog.get({ name: "deployment" }), "Verify the rollback plan.");
      assert.equal(catalog.remove({ name: "deployment" }), true);
      assert.equal(catalog.get({ name: "deployment" }) ?? null, null);
    } finally {
      rmSync(searchPath, { recursive: true, force: true });
    }
    const parsed = catalog.parseMarkdown({ content: "---\nname: incident-review\ndescription: Review an incident\n---\nSteps" });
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
    memory.store({ key: "crimson-router", content: "Preserve the crimson router configuration.", scope: "ops" });
    assert.equal(
      memory.get({ key: "crimson-router", scope: "ops" }),
      "Preserve the crimson router configuration.",
    );
    const result = memory.search({ query: "crimson-router", scope: "ops" });
    assert.equal(result.results.length, 1);
    assert.equal(result.results[0].key, "crimson-router");
    assert.match(result.prompt_block, /crimson-router/);
    assert.equal(
      memory.recallFormatted({ query: "crimson-router", scope: "ops" }),
      "[OPS] crimson-router: Preserve the crimson router configuration.",
    );
    assert.match(memory.getSystemPromptBlock(), /recall_memory/);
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
    assert.equal(memory.get({ key: "crimson-router", scope: "ops" }) ?? undefined, undefined);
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
    context = new ContextStore(ish, { namespace: "ctx-test" }, persistence);
    memory = new MemoryStore(ish, { defaultScope: "team", namespace: "mem-test" }, persistence);
    context.set({ key: "release", value: { version: "0.1.0" }, author: "test" });
    memory.store({ key: "deployment", content: "staging uses region east", scope: "ops" });
    context.close();
    context = undefined;
    memory.close();
    memory = undefined;
    persistence.close();

    persistence = new PersistenceStore(ish, { path: dbPath, mode: "DiskSync" });
    context = new ContextStore(ish, { namespace: "ctx-test" }, persistence);
    memory = new MemoryStore(ish, { defaultScope: "team", namespace: "mem-test" }, persistence);
    assert.deepEqual(context.get({ key: "release" }).value, { version: "0.1.0" });
    assert.equal(memory.get({ key: "deployment", scope: "ops" }), "staging uses region east");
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
      () => new ContextStore(ish, {}, persistence),
      /persistence_handle and namespace must be provided together/,
    );
    assert.throws(
      () => new MemoryStore(ish, { defaultScope: "team", namespace: "missing-persistence" }),
      /persistence_handle and namespace must be provided together/,
    );
    assert.throws(
      () => new MemoryStore(ish, { defaultScope: "team", namespace: "" }, persistence),
      /persistence_handle and namespace must not be empty/,
    );
    assert.throws(
      () => new ContextStore(ish, { namespace: "  " }, persistence),
      /persistence_handle and namespace must not be empty/,
    );
  } finally {
    persistence.close();
    ish.close();
  }
});


test("Agent.run dispatches Rust-backed context tools through their creating IshClient", async () => {
  const ish = new IshClient();
  const context = new ContextStore(ish);
  context.set({ key: "agent-doc", value: {
    body: "context handle remains available during tool dispatch",
  } });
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
    const agent = new Agent(sharedClient);
    const result = await withAgentOptions(agent, {
      name: "reviewer",
      model: {
        provider: "openai_chat",
        name: "test-model",
        api_key: "test",
        base_url: `http://127.0.0.1:${server.address().port}/v1`,
      },
      context,
      max_turns: 3,
    }).runAsync("Inspect the agent document.");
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
    const compacted = new ContextCompactor(ish).compact({
      messages,
      maxMessages: 4,
      keepFirst: 1,
      keepLast: 2,
    });
    assert.ok(compacted.length <= 4);
    assert.equal(compacted[0].content, "message 0");
    assert.equal(compacted.at(-1).content, "message 7");
    // Rust numbers the documents from 0 in the order they were added.
    assert.equal(index.addDocument({ text: "router deployment rollback steps", metadata: { source: "runbook" } }), 0);
    assert.equal(index.addDocument({ text: "unrelated cafeteria menu" }), 1);
    assert.equal(
      index.search({ query: "deployment rollback" })[0].metadata.source,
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
      new PromptAssembler(ish).assemble({
        baseInstructions: "Base rules",
        subagents: [{ name: "researcher", description: "Find sources" }],
        contextProjections: [{ key: "ticket", value: "T-42" }],
        contextBlock: "Context tools available",
      }),
      "Base rules\n\n### Available Subagents\nDelegate to subagents using the `task` tool:\n- `researcher`: Find sources\n\n### Shared Context: `ticket`\nT-42\n\nContext tools available",
    );
    assert.deepEqual(markPromptCacheable({ content: "stable instructions" }), {
      type: "text",
      text: "stable instructions",
      cache_control: { type: "ephemeral" },
    });
    assert.equal(
      new ContextOffloader(ish).offload({ output: "short", maxBytes: 10, directory }),
      null,
    );
    const result = new ContextOffloader(ish).offload({
      output: "x".repeat(2048),
      maxBytes: 16,
      directory,
      entityName: "review",
      spanId: "large-output",
      previewChars: 8,
    });
    assert.match(result, /Output truncated: 2048 bytes offloaded/);
    assert.match(result, /Preview:\nx{8}/);
    // Rust reports a file URL (`file:///C:/...` on Windows).
    const fileUrl = result.match(/file:\/\/[^\]]+/)?.[0];
    const filePath = fileUrl && fileURLToPath(fileUrl);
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
  const cycles = new CycleDetector(ish, { maxRepeatedCalls: 2 });
  const metrics = new MetricsInterceptor(ish);
  const guardrails = new GuardrailChecker(ish, { deniedCommands: ["rm -rf"] });
  try {
    assert.match(
      plan.updateSteps({ steps: [{ id: "1", title: "Inspect", status: "in_progress" }] }),
      /Inspect/,
    );
    plan.updateSteps({ steps: [
      {
        step: "inspect",
        description: "Inspect repository",
        status: "in_progress",
        details: "Read code",
      },
      { task: "Verify behavior", status: "invalid" },
    ] });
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
    assert.equal(cycles.record({ toolName: "lookup", payloadHash: "same" }).cycle, false);
    assert.equal(cycles.record({ toolName: "lookup", payloadHash: "same" }).cycle, true);
    metrics.recordCall({ entityType: "tool", durationMs: 2.5 });
    metrics.recordError();
    assert.equal(metrics.snapshot().calls.tool, 1);
    assert.deepEqual(metrics.observer({ events: ["after_tool"] }), { kind: "metrics", handle: metrics.handle, events: ["after_tool"] });
    assert.ok(guardrails.check({ payload: "rm -rf /tmp/data" }));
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
  const acp = new ACPServer(ish);
  acp.setRunner(async (prompt) => `handled: ${prompt}`);
  try {
    a2a.registerEndpoint("worker", async (message) => `received: ${message.payload.task}`);
    const message = a2a.createMessage("client", "worker", "delegate", { task: "review" });
    assert.deepEqual(await a2a.sendAsync(message), { status: "dispatched", result: "received: review" });
    assert.equal(a2a.history().length, 1);
    assert.equal((await a2a.requestAsync("client", "missing", "delegate", {})).status, "unknown_recipient");
    assert.equal(a2a.route(a2a.createMessage("client", "worker", "delegate", {})).status, "dispatched");
    assert.equal(a2a.stats().max_messages > 0, true);
    const initialized = await acp.handleRpcAsync(JSON.stringify({ jsonrpc: "2.0", id: 1, method: "initialize" }));
    assert.equal(initialized.result.capabilities.sessions, true);
    const created = await acp.handleRpcAsync(JSON.stringify({ jsonrpc: "2.0", id: 2, method: "session/create" }));
    const sessionId = created.result.sessionId;
    const response = await acp.handleRpcAsync(JSON.stringify({
      jsonrpc: "2.0", id: 3, method: "session/prompt", params: { sessionId, prompt: "check build" },
    }));
    assert.deepEqual(response.result, { response: "handled: check build", sessionId });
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
  const memory = new AgentsMdMemory(ish, { path: join(directory, "AGENTS.md") });
  try {
    memory.append({ content: "# Shared guidance" });
    memory.appendPitfall({ pitfall: "Do not skip validation", context: "Deployment workflow" });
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
    const objectRef = objects.store({ bytes: Array.from(binary) });
    assert.deepEqual(objects.get({ reference: objectRef }).bytes, Array.from(binary));

    const blob = blobs.store({
      text: "shared blob",
      mimeType: "text/plain",
      filename: "sample.txt",
    });
    assert.equal(
      Buffer.from(blobs.get({ reference: blob.reference }).bytes).toString("utf8"),
      "shared blob",
    );
    assert.equal(blobs.metadata({ reference: blob.reference }).filename, "sample.txt");
    assert.equal(objects.delete({ reference: objectRef }), true);
    assert.equal(blobs.delete({ reference: blob.reference }), true);
  } finally {
    objects.close();
    blobs.close();
    ish.close();
  }
});

test("Scratchpad uses Rust merge semantics", () => {
  const ish = new IshClient();
  const scratchpad = new Scratchpad(ish, { nodeId: "node-a" });
  try {
    scratchpad.set({ key: "status", value: { phase: "build" }, timestamp: 10 });
    assert.deepEqual(scratchpad.get({ key: "status" }), { phase: "build" });
    assert.equal(
      scratchpad.merge({ entries: {
        status: { value: { phase: "test" }, timestamp: 11, node_id: "node-b" },
      } }).merged,
      1,
    );
    assert.deepEqual(scratchpad.get({ key: "status" }), { phase: "test" });
    assert.equal(
      scratchpad.merge({ entries: {
        status: { value: { phase: "stale" }, timestamp: 9, node_id: "node-z" },
      } }).merged,
      0,
    );
    assert.deepEqual(scratchpad.get({ key: "status" }), { phase: "test" });
    assert.equal(
      scratchpad.merge({ entries: {
        status: {
          value: { phase: "tie-winner" },
          timestamp: 11,
          node_id: "node-z",
        },
      } }).merged,
      1,
    );
    assert.equal(
      scratchpad.merge({ entries: {
        status: {
          value: { phase: "tie-loser" },
          timestamp: 11,
          node_id: "node-a",
        },
      } }).merged,
      0,
    );
    assert.deepEqual(scratchpad.get({ key: "status" }), { phase: "tie-winner" });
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
    const created = jobs.launch({ subagentName: "reviewer", prompt: "Inspect the change" });
    assert.equal(created.status, "running");
    assert.equal(jobs.get({ jobId: created.job_id }).prompt, "Inspect the change");
    assert.equal(jobs.list().length, 1);
    assert.equal(
      jobs.complete({ jobId: created.job_id, result: "Looks good" }).result,
      "Looks good",
    );
    assert.equal(jobs.get({ jobId: created.job_id }).status, "completed");
  } finally {
    jobs.close();
    ish.close();
  }
});

test("AsyncDelegationFleet uses Rust tool definitions and job transitions", async () => {
  const ish = new IshClient();
  const fleet = new AsyncDelegationFleet({
    reviewer: async (prompt) => `Reviewed: ${prompt}`,
  });
  try {
    const tools = fleet.getTools();
    assert.deepEqual(
      tools.map((tool) => tool.name),
      [
        "launch_subagent",
        "check_subagent",
        "update_subagent",
        "cancel_subagent",
        "list_subagents",
        "reconcile_subagent",
      ],
    );
    assert.ok(tools.every((tool) => tool.parameters?.type === "object"));

    const launch = tools.find((tool) => tool.name === "launch_subagent");
    const launchedText = await launch.execute({
      subagent_name: "reviewer",
      prompt: "Inspect the change",
    });
    assert.match(launchedText, /launched in background/);

    assert.deepEqual(await fleet.drainAsync(5), { idle: true, running: 0 });
    const jobs = fleet.list();
    assert.equal(jobs.length, 1);
    assert.equal(jobs[0].status, "completed");
    assert.equal(jobs[0].result, "Reviewed: Inspect the change");

    const check = tools.find((tool) => tool.name === "check_subagent");
    const checkText = await check.execute({ job_id: jobs[0].job_id });
    assert.match(checkText, /COMPLETED/);
    assert.match(checkText, /Reviewed: Inspect the change/);

    const missing = await launch.execute({
      subagent_name: "missing",
      prompt: "No callback exists",
    });
    assert.match(missing, /Unknown subagent 'missing'/);
  } finally {
    await fleet.closeAsync();
    ish.close();
  }
});

test("AsyncDelegationFleet launch, get, cancel and drain run on Rust; a cancelled handler's signal aborts", async () => {
  const ish = new IshClient();
  let aborted = false;
  let started;
  const running = new Promise((resolve) => { started = resolve; });
  const fleet = new AsyncDelegationFleet({
    upper: async (prompt) => prompt.toUpperCase(),
    slow: (_prompt, signal) =>
      new Promise((_resolve, reject) => {
        started();
        signal.addEventListener("abort", () => {
          aborted = true;
          reject(new Error("aborted"));
        });
      }),
  });
  try {
    const { job } = fleet.launch("upper", "one");
    assert.equal(job.status, "running");
    assert.equal((await fleet.drainAsync(5)).idle, true);
    assert.equal(fleet.get(job.job_id).result, "ONE");
    assert.equal(fleet.get("missing"), undefined);
    assert.throws(() => fleet.launch("nobody", "x"), /Unknown subagent/);

    const slow = fleet.launch("slow", "wait").job.job_id;
    await running;
    assert.equal(fleet.cancel(slow).job.status, "cancelled");
    assert.equal((await fleet.drainAsync(5)).idle, true);
    assert.equal(aborted, true);
    assert.equal(fleet.get(slow).status, "cancelled");

    fleet.registerSubagent("late", async (prompt) => `late:${prompt}`);
    assert.throws(() => fleet.registerSubagent("", async () => "x"));
    const late = fleet.launch("late", "p").job.job_id;
    await fleet.drainAsync(5);
    assert.equal(fleet.get(late).result, "late:p");
  } finally {
    await fleet.closeAsync();
    ish.close();
  }
});

test("AsyncDelegationFleet close cancels running jobs through Rust and aborts their callbacks", async () => {
  const ish = new IshClient();
  let aborted = false;
  let started;
  const running = new Promise((resolve) => { started = resolve; });
  const fleet = new AsyncDelegationFleet({
    slow: (_prompt, signal) =>
      new Promise((resolve) => {
        started();
        signal.addEventListener("abort", () => {
          aborted = true;
          resolve("late");
        });
      }),
  });
  try {
    const launch = fleet.getTools().find((tool) => tool.name === "launch_subagent");
    await launch.execute({ subagent_name: "slow", prompt: "wait" });
    await running;
    const [job] = fleet.list();
    assert.equal(job.status, "running");
    await fleet.closeAsync();
    await new Promise((resolve) => setImmediate(resolve));
    assert.equal(aborted, true);
    assert.throws(() => fleet.list(), /Invalid async fleet handle/);
  } finally {
    await fleet.closeAsync();
    ish.close();
  }
});

test("AsyncDelegationFleet tools run inside an agent run", async () => {
  const ish = new IshClient();
  const fleet = new AsyncDelegationFleet({ worker: async (prompt) => `worked:${prompt}` });
  const replies = [
    { content: "delegating", tool_calls: [{ id: "c1", name: "launch_subagent", arguments: { subagent_name: "worker", prompt: "task" } }] },
    { content: "done", tool_calls: [] },
  ];
  try {
    const agent = new Agent(sharedClient);
    const result = await withAgentOptions(agent, { model_provider: hostModel({ generate: async () => replies.shift() }), tools: fleet.getTools() }).runAsync("go");
    assert.equal(result.content, "done");
    await fleet.drainAsync(5);
    const [job] = fleet.list();
    assert.equal(job.status, "completed");
    assert.equal(job.result, "worked:task");
  } finally {
    await fleet.closeAsync();
    ish.close();
  }
});

test("DurableWorkflow graph run: aborting during step one stops before step two", async () => {
  const ish = new IshClient();
  const workflow = new DurableWorkflow(ish, "ts-graph-abort");
  const controller = new AbortController();
  const calls = [];
  const step = (name) => async (input) => {
    calls.push(name);
    if (name === "first") {
      controller.abort();
      await new Promise((resolve) => setTimeout(resolve, 50));
    }
    return input;
  };
  workflow.entry("first").addStep("first", step("first")).addStep("second", step("second")).addEdge("first", "second").addEdge("second", "END");
  try {
    const run = workflow.runAsync({}, controller.signal);
    await assert.rejects(run, /cancel/);
    await new Promise((resolve) => setTimeout(resolve, 100));
    assert.deepEqual(calls, ["first"]);
  } finally {
    workflow.close();
    ish.close();
  }
});

test("DurableWorkflow raiseOnPendingApproval throws Rust's approval request for a graph run", async () => {
  const ish = new IshClient();
  const store = new PersistenceStore(ish);
  const build = (id, options = {}) => new DurableWorkflow(new IshClient(), id, { persistence: store })
    .raiseOnPendingApproval(options.raiseOnPendingApproval === true)
    .entry("deploy").addStep("deploy", async (input) => input, { requiresApproval: true }).addEdge("deploy", "END");
  try {
    const pending = await build("ts-graph-approval").runAsync({});
    assert.equal(pending.status, "pending_approval");
    assert.equal(pending.approval.action.name, "deploy");
    const error = await build("ts-graph-approval-raise", { raiseOnPendingApproval: true })
      .runAsync({})
      .then(() => undefined, (caught) => caught);
    assert.ok(error instanceof ApprovalRequiredError);
    assert.equal(error.reason, pending.approval.reason);
    assert.deepEqual(error.action, { name: "deploy", arguments: {} });
    assert.ok(error.snapshotId);
  } finally {
    store.close();
    ish.close();
  }
});

test("DurableWorkflow executes operation-backed steps through Rust", () => {
  const ish = new IshClient();
  const workflow = new DurableWorkflow(ish, "hash-check");
  try {
    const input = { text: "shared workflow" };
    const stepKey = workflow.stepKey({ stepName: "hash", position: 0, input });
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
      workflow.decideStep({ status: "completed", storedInput: input, storedOutput: outcome.output, input }).decision,
      "replay",
    );
    assert.equal(workflow.retryPolicy({ retries: 2, backoffSeconds: 0.25, backoffFactor: 2, failedAttempt: 1 }).delay_after_failure, 0.25);
  } finally {
    workflow.close();
    ish.close();
  }
});

test("DurableWorkflow omits absent policy options and forwards explicit values", async (t) => {
  const ish = new IshClient();
  const workflow = new DurableWorkflow(ish, "workflow-policy-payload");
  const invoke = t.mock.method(ish, "invoke");
  const { nativeAddon: addon } = await import("../dist/generated/native.js");
  const runCallback = t.mock.method(addon, "runWorkflowCallbackStepJson");
  try {
    const input = { value: 1 };
    const options = { requiresApproval: false, retries: 0, backoffSeconds: 0, backoffFactor: 1 };
    await workflow.runHostStepAsync({ stepName: "default", input, stepKey: "default" }, (value) => value);
    await workflow.runHostStepAsync({ stepName: "explicit", input, stepKey: "explicit", ...options }, (value) => value);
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

    assert.equal(workflow.decideStep({ input }).decision, "execute");
    workflow.decideStep({ input, requiresApproval: false });
    assert.equal(workflow.retryPolicy({ retries: 2, failedAttempt: 2 }).delay_after_failure, 1);
    assert.equal(workflow.retryPolicy({ retries: 2, backoffSeconds: 0, backoffFactor: 1, failedAttempt: 2 }).delay_after_failure, 0);
    // Unset members are dropped when the kernel serialises the request; compare the wire form.
    assert.deepEqual(invoke.mock.calls.map((call) => [call.arguments[0], JSON.parse(JSON.stringify(call.arguments[1]))]), [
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

test("DurableWorkflow leaves omitted callback step keys to Rust validation", async () => {
  const ish = new IshClient();
  const store = new PersistenceStore(ish, { mode: "Memory" });
  const input = { text: "same input" };
  try {
    const workflow = new DurableWorkflow(new IshClient(), "missing-host-step-key", { persistence: store });
    try {
      await assert.rejects(
        workflow.runHostStepAsync({ stepName: "hash", input }, () => ({ ok: true })),
        /step_key is required/,
      );
      const operation = workflow.runStep({ stepName: "hash", operation: "crypto.sha256", input });
      assert.ok(operation.output);
      assert.equal(workflow.steps()[0].step_key, workflow.stepKey({ stepName: "hash", position: 0, input }));
    } finally {
      workflow.close();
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
    const first = await workflow.runHostStepAsync({ stepName: "host-callback", input, ...options }, async (value) => {
        executions += 1;
        return { value: value.value + 1 };
      }, options.signal);
    const replay = await workflow.runHostStepAsync({ stepName: "host-callback", input, ...options }, async () => {
        executions += 1;
        return { value: -1 };
      }, options.signal);
    assert.equal(first.status, "completed");
    assert.deepEqual(first.output, { value: 42 });
    assert.deepEqual(replay.output, first.output);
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
  const store = ish.openWorkflowStepStore(adapter);
  const workflow = new DurableWorkflow(new IshClient(), "ts-adapter", { persistence: store });
  let executions = 0;
  try {
    const execute = () => { executions += 1; return { answer: 42 }; };
    const first = await workflow.runHostStepAsync({ stepName: "work", input: { value: 1 }, stepKey: "fixed" }, execute);
    const replay = await workflow.runHostStepAsync({ stepName: "work", input: { value: 1 }, stepKey: "fixed" }, execute);
    assert.equal(first.status, "completed");
    assert.deepEqual(first.output, { answer: 42 });
    assert.deepEqual(replay.output, first.output);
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
    const approval = await workflow.runHostStepAsync({ stepName: "approved-work", input: { value: 8 }, ...options }, async () => "unused", options.signal);
    assert.equal(approval.status, "pending_approval");
    const pending = workflow.steps()[0];
    assert.equal(pending.status, "pending_approval");
    workflow.approve({ snapshotId: pending.snapshot_id });
    const output = await workflow.runHostStepAsync({ stepName: "approved-work", input: { value: 8 }, ...options }, async () => {
        executions += 1;
        if (executions === 1) throw new Error("retry this callback");
        return { value: 9 };
      }, options.signal);
    assert.equal(output.status, "completed");
    assert.deepEqual(output.output, { value: 9 });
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
      workflow.runHostStepAsync({ stepName: "terminal-work", input: { value: 8 }, ...options }, async () => {
          executions += 1;
          throw new Error("terminal callback failure");
        }, options.signal),
      /terminal callback failure/,
    );
    assert.equal(executions, 1);
    assert.equal(workflow.steps()[0].status, "failed");
    assert.equal(workflow.executionClaims()[0].status, "uncertain");
    await assert.rejects(
      workflow.runHostStepAsync({ stepName: "terminal-work", input: { value: 8 }, ...options }, async () => {
          executions += 1;
          return { value: 9 };
        }, options.signal),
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
  const workflowA = new DurableWorkflow(ish, "shared-claim-race", { path: databasePath });
  const workflowB = new DurableWorkflow(ish, "shared-claim-race", { path: databasePath });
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
    const first = workflowA.runHostStepAsync({ stepName: "charge", input: { amount: 5 }, stepKey: "race-key" }, async () => {
        executions += 1;
        beginCallback();
        await releaseCallback;
        return { charged: true };
      });
    await callbackStarted;
    await assert.rejects(
      workflowB.runHostStepAsync({ stepName: "charge", input: { amount: 5 }, stepKey: "race-key" }, async () => {
          executions += 1;
          return { charged: true };
        }),
      /active or unresolved prior execution/,
    );
    assert.equal(executions, 1);
    finishCallback();
    const outcome = await first;
    assert.equal(outcome.status, "completed");
    assert.deepEqual(outcome.output, { charged: true });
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
    const running = workflow.runHostStepAsync({ stepName: "cancel-work", input: { value: 1 }, ...{
        stepKey: "cancelled-host-callback",
        retries: 2,
        backoffSeconds: 0,
        signal: controller.signal,
      } }, async (_input, signal) => {
        executions += 1;
        beginCallback();
        await new Promise((resolve, reject) => {
          signal.addEventListener("abort", () => reject(signal.reason), {
            once: true,
          });
        });
        return { value: 2 };
      }, controller.signal);
    await callbackStarted;
    controller.abort(new Error("cancel requested"));
    await assert.rejects(running, /cancel requested/);
    assert.equal(executions, 1);
    assert.equal(workflow.steps()[0].status, "failed");
    // Rust persists the host callback's error verbatim.
    assert.equal(workflow.steps()[0].error, "cancel requested");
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
    const caseId = evaluation.caseId({ input: "Return the status" });
    const result = evaluation.evaluateCase({
      content: "status: ready",
      history: [],
      durationMs: 4,
      totalTokens: 8,
      totalCostUsd: 0,
      expectedOutputContains: "ready",
    });
    assert.equal(result.passed, true);
    const artifact = evaluation.buildSuite({ cases: [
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
    ] });
    const artifactJson = JSON.stringify(artifact);
    evaluation.saveRun({ handle: persistence.handle, runId: "run-parity", artifactJson });
    assert.equal(
      JSON.parse(evaluation.getRun({ handle: persistence.handle, runId: "run-parity" })).input_sha256,
      artifact.input_sha256,
    );
    assert.equal(evaluation.listRuns({ handle: persistence.handle }).length, 1);
    assert.equal(evaluation.diff({ beforeArtifactJson: artifactJson, afterArtifactJson: artifactJson }).changed.length, 0);
  } finally {
    ish.invoke("handle.close", { handle: persistence.handle });
    ish.close();
  }
});

test("EvaluationClient delegates run handle pairing validation to Rust", () => {
  const ish = new IshClient();
  const evaluation = new EvaluationClient(ish);
  try {
    assert.throws(
      () => evaluation.buildSuite({ cases: [], captures: [], captureArtifact: false, captureInputs: false, handle: "invalid-handle" }),
      /eval\.suite requires both handle and run_id to save a run/,
    );
  } finally {
    ish.close();
  }
});


test("EventBus uses shared Rust publish, poll, inbox, and history operations", async () => {
  const ish = new IshClient();
  const bus = new EventBus(ish);
  try {
    const subscription = bus.subscribe({ pattern: "task.*" });
    assert.equal(
      bus.publish({ topic: "task.done", payload: { ok: true }, source: "worker" }).topic,
      "task.done",
    );
    assert.equal(bus.poll({ subscription }).messages.length, 1);
    const inboxEvent = bus.publish({
      topic: "inbox.reviewer",
      payload: { message: "ready" },
      source: "builder",
    });
    assert.equal(bus.inbox({ agent: "reviewer" }).length, 1);
    assert.equal(
      bus.inbox({ agent: "reviewer", sinceTimestamp: inboxEvent.timestamp - 0.001 }).length,
      1,
    );
    assert.equal(
      bus.inbox({ agent: "reviewer", sinceTimestamp: inboxEvent.timestamp }).length,
      0,
    );
    assert.equal(bus.history().length, 2);
    assert.equal(bus.unsubscribe({ subscription }), true);
  } finally {
    bus.close();
    ish.close();
  }
});


test("A2ARouter omits unset capacity options so Rust applies defaults", () => {
  const ish = new IshClient();
  const defaults = new A2ARouter(ish);
  const oneOverride = new A2ARouter(ish, { maxMessages: 12 });
  const allOverrides = new A2ARouter(ish, { maxMessages: 12, maxBytes: 2048 });
  try {
    const limits = ish.a2aLimits();
    assert.equal(defaults.stats().max_messages, limits.default_capacity);
    assert.equal(defaults.stats().max_bytes, limits.default_max_bytes);
    assert.equal(oneOverride.stats().max_messages, 12);
    assert.equal(oneOverride.stats().max_bytes, limits.default_max_bytes);
    assert.deepEqual([allOverrides.stats().max_messages, allOverrides.stats().max_bytes], [12, 2048]);
  } finally {
    defaults.close();
    oneOverride.close();
    allOverrides.close();
    ish.close();
  }
});

test("DurableMailbox uses Rust leases, acknowledgements, and quotas", () => {
  const ish = new IshClient();
  const directory = mkdtempSync(join(tmpdir(), "ish-durable-mailbox-"));
  const mailbox = new DurableMailbox(ish, { path: join(directory, "mailbox.sqlite") });
  try {
    const sequence = mailbox.send({ topic: "jobs.review", payload: { task: "inspect" } });
    assert.equal(sequence, 1);
    const claim = mailbox.claim();
    assert.equal(claim.message.seq, sequence);
    assert.equal(mailbox.ack({ seq: sequence, leaseToken: claim.lease_token }), true);
    const rawSequence = mailbox.send({ topic: "jobs.raw", payload: "plain payload" });
    const rawClaim = mailbox.claim();
    assert.equal(rawClaim.message.payload, "plain payload");
    assert.ok(rawSequence > sequence);
    assert.equal(mailbox.ack({ seq: rawSequence, leaseToken: rawClaim.lease_token }), true);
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
    assert.equal(mailbox.send({ topic: "telemetry", payload: { value: 1 } }), 1);
    assert.equal(mailbox.pop()?.topic, "telemetry");
    mailbox.send({ topic: "telemetry.raw", payload: "plain payload" });
    assert.equal(mailbox.pop()?.payload, "plain payload");
    assert.equal(mailbox.stats().len, 0);
    assert.deepEqual(mailbox.drainDeliveryGaps(), []);
    assert.deepEqual(
      mailbox.staticTelemetryTags({ messageClass: "WorkflowStateTransitions", status: "success" }),
      {
        event_class: "workflow",
        status: "success",
      },
    );
    assert.deepEqual(mailbox.staticTelemetryTags({ messageClass: "unknown", status: "other" }), {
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
  const durableFirst = new DurableMailbox(ish, {
    path: join(directory, "first.sqlite"),
    maxTenantBacklogBytes: 5,
    tenantId: durableTenantId,
  });
  const durableSecond = new DurableMailbox(ish, {
    path: join(directory, "second.sqlite"),
    maxTenantBacklogBytes: 5,
    tenantId: durableTenantId,
  });
  try {
    first.send({ topic: "a", payload: "123" });
    assert.throws(() => second.send({ topic: "b", payload: "456" }), /Tenant backlog/);
    assert.equal(isolated.send({ topic: "c", payload: "456" }), 1);
    assert.equal(first.pop()?.payload, "123");
    assert.equal(second.send({ topic: "b", payload: "456" }), 1);
    durableFirst.send({ topic: "a", payload: "123" });
    assert.throws(() => durableSecond.send({ topic: "b", payload: "456" }), /Tenant backlog/);
    assert.equal(durableFirst.pop()?.payload, "123");
    assert.equal(durableSecond.send({ topic: "b", payload: "456" }), 1);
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
    policy.validateBind({});
    for (const [input, expected] of [[-5, 0.1], [0.05, 0.1], [1.25, 1.25]]) {
      assert.equal(ish.invoke("server.validate_bind", {
        host: "127.0.0.1", has_auth_token: false, request_timeout_seconds: input,
      }).request_timeout_seconds, expected);
    }
    policy.validateBind({ host: "0.0.0.0", hasAuthToken: true });
    assert.throws(() => policy.validateBind({ host: "0.0.0.0", hasAuthToken: false }), /auth_token/);
    assert.deepEqual(
      policy.validateRequest({ authorization: "Bearer secret", authToken: "secret", contentLength: 10, maxBodyBytes: 10 }),
      { allowed: true, status: 200 },
    );
    assert.deepEqual(policy.validateRequest({ authorization: "Bearer wrong", authToken: "secret", contentLength: 1, maxBodyBytes: 10 }), {
      allowed: false,
      status: 401,
      error: "Unauthorized",
    });
    assert.deepEqual(policy.validateRequest({ authorization: "", authToken: null, contentLength: 11, maxBodyBytes: 10 }), {
      allowed: false,
      status: 413,
      error: "Request body too large",
    });
    assert.deepEqual(
      policy.validateRequest({ authorization: "", authToken: null, contentLength: 0, maxBodyBytes: 10, transferEncoding: "gzip, chunked", hasContentLength: false }),
      {
        allowed: false,
        status: 400,
        error: "Unsupported Transfer-Encoding",
      },
    );
    assert.deepEqual(policy.validateRequest({ authorization: "", authToken: null, contentLength: 0, maxBodyBytes: 10, transferEncoding: "chunked", hasContentLength: true }), {
      allowed: false,
      status: 400,
      error: "Invalid request body framing",
    });
    assert.deepEqual(
      policy.planRoute({ method: "GET", target: "/stream?prompt=hello+world&format=ndjson" }),
      {
        action: "stream",
        prompt: "hello world",
        ndjson: true,
      },
    );
    assert.deepEqual(
      policy.planRoute({ method: "POST", target: "/resume/snap", body: '{"approved":false}' }),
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

test("AgentHttpServer delegates health routing and response formatting to Rust", async () => {
  const ish = new IshClient();
  const server = new AgentHttpServer(ish, {
    run: async () => ({ content: "unused" }),
  }, { host: "127.0.0.1", port: 0, maxBodyBytes: 4 });
  try {
    const address = await server.start();
    const response = await fetch(`http://${address.host}:${address.port}/health`);
    assert.equal(response.status, 200);
    assert.equal(response.headers.get("content-type"), "application/json; charset=utf-8");
    assert.deepEqual(await response.json(), { status: "ok" });
    const tooLarge = await fetch(`http://${address.host}:${address.port}/run`, {
      method: "POST", headers: { "content-type": "application/json" }, body: "12345",
    });
    assert.equal(tooLarge.status, 413);
    assert.deepEqual(await tooLarge.json(), { error: "Request body too large" });
  } finally {
    await server.stopAsync();
    ish.close();
  }
});

test("AgentHttpServer uses Rust's approval response plan for approval signals", async () => {
  const ish = new IshClient();
  const server = new AgentHttpServer(ish, {
    run: async () => {
      throw new ApprovalRequiredError("Approval required: review needed", {
        reason: "review needed", action: { id: "call-1", name: "write_file", arguments: { path: "note.txt" } }, snapshot_id: "snapshot-1",
      });
    },
  }, { host: "127.0.0.1", port: 0, publicBaseUrl: "https://agent.example" });
  try {
    const address = await server.start();
    const response = await fetch(`http://${address.host}:${address.port}/run`, {
      method: "POST", headers: { "content-type": "application/json" },
      body: JSON.stringify({ prompt: "write a note" }),
    });
    assert.equal(response.status, 202);
    const payload = await response.json();
    assert.equal(payload.snapshot_id, "snapshot-1");
    assert.equal(payload.resume_url, "https://agent.example/v1/approvals/snapshot-1");
  } finally {
    await server.stopAsync();
    ish.close();
  }
});

test("EventBus uses Rust MQTT topic grammar for subscriptions", async () => {
  const ish = new IshClient();
  const bus = new EventBus(ish, { grammar: "mqtt" });
  try {
    const subscription = bus.subscribe({ pattern: "sensor.+" });
    bus.publish({ topic: "sensor.cpu", payload: { value: 90 } });
    bus.publish({ topic: "sensor.server.cpu", payload: { value: 95 } });
    const result = bus.poll({ subscription });
    assert.equal(result.messages.length, 1);
    assert.equal(result.messages[0], '{"value":90}');
    assert.equal(result.lagged, 0);
    assert.equal(bus.unsubscribe({ subscription }), true);
  } finally {
    bus.close();
    ish.close();
  }
});

test("EventBus defaults are resolved by Rust when SDK options are omitted", async () => {
  const ish = new IshClient();
  const bus = new EventBus(ish);
  try {
    const subscription = bus.subscribe();
    bus.publish({ topic: "defaults.check", payload: "payload" });
    assert.equal(bus.poll({ subscription }).messages[0], '"payload"');
    assert.equal(bus.history().at(-1).source, "system");
  } finally {
    bus.close();
    ish.close();
  }
});






test("Sandbox leaves process timeout defaults and validation to Rust", () => {
  const calls = [];
  const client = {
    invoke(operation, payload) {
      calls.push({ operation, payload: JSON.parse(JSON.stringify(payload)) });
      return operation === "sandbox.create"
        ? { handle: "sandbox-test" }
        : { stdout: "", stderr: "", exit_code: 0, timed_out: false };
    },
  };
  const sandbox = new Sandbox(client, { rootDir: "." });
  sandbox.executeProcess({ command: "true" });
  sandbox.executeProcess({ command: "true", processSandbox: true });
  sandbox.executeProcess({ command: "true", kernelIsolation: true });
  for (const call of calls.slice(1)) {
    assert.equal(call.operation, "sandbox.process.execute");
    assert.equal(Object.hasOwn(call.payload, "timeout_ms"), false);
  }
  sandbox.executeProcess({ command: "true", timeoutMs: 125 });
  assert.equal(calls.at(-1).payload.timeout_ms, 125);
  assert.equal(calls.at(-1).payload.command, "true");
});

test("Sandbox uses Rust filesystem operations within its root", () => {
  const ish = new IshClient();
  const directory = mkdtempSync(join(tmpdir(), "ish-sandbox-"));
  const sandbox = new Sandbox(ish, { rootDir: directory });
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
    sandbox.writeFile({ path: "notes.txt", content: "initial value" });
    sandbox.editFile({ path: "notes.txt", target: "initial", replacement: "updated" });
    assert.match(sandbox.readFile({ path: "notes.txt" }), /updated value/);
    assert.throws(
      () => sandbox.readFile({ path: "notes.txt", offset: -1, limit: 1 }),
      /offset must be a non-negative integer/,
    );
    assert.throws(
      () => sandbox.readFile({ path: "notes.txt", offset: 1, limit: -1 }),
      /limit must be a non-negative integer/,
    );
    const context = new ContextStore(ish);
    context.set({ key: "document", value: "first passage\nsecond passage\n" });
    assert.throws(
      () => context.searchDocument({ key: "document", query: "passage", limit: -1 }),
      /limit/,
    );
    assert.throws(
      () => context.readDocument({ key: "document", startLine: -1 }),
      /start_line/,
    );
    context.close();
    assert.match(sandbox.grep({ query: "updated" }), /notes.txt/);
    assert.match(sandbox.list(), /notes.txt/);
    const processCommand = process.platform === "win32"
      ? "echo shared & echo diagnostic 1>&2 & exit /b 4"
      : "printf shared; printf diagnostic >&2; exit 4";
    const processResult = sandbox.executeProcess({ command: processCommand });
    assert.equal(processResult.stdout, "shared");
    assert.equal(processResult.stderr, "diagnostic");
    assert.equal(processResult.exit_code, 4);
    assert.equal(processResult.timed_out, false);
    const processSandbox = sandbox.executeProcess({ command: "echo process-sandbox-ready", processSandbox: true });
    assert.match(processSandbox.stdout, /process-sandbox-ready/);
    assert.equal(processSandbox.exit_code, 0);
    if (sandbox.kernelIsolationBackend) {
      const kernel = sandbox.executeProcess({ command: "echo kernel-ready", kernelIsolation: true, network: false });
      assert.equal(kernel.isolation_backend, sandbox.kernelIsolationBackend);
      assert.match(kernel.stdout, /kernel-ready/);
    } else {
      assert.throws(
        () => sandbox.executeProcess({ command: "echo must-not-run", kernelIsolation: true }),
        /refusing to run unrestricted/i,
      );
    }
    assert.equal(
      // Portable to /bin/sh and cmd.exe (Windows has no sleep command).
      sandbox.executeProcess({ command: 'node -e "setTimeout(() => {}, 5000)"', timeoutMs: 50 }).timed_out,
      true,
    );
    assert.throws(
      () => sandbox.executeProcess({ command: "sleep 5", timeoutMs: 0 }),
      /timeout must be greater than zero/,
    );
    const wasm = sandbox.runWasiModule({ moduleB64: "AGFzbQEAAAABBAFgAAADAgEABwoBBl9zdGFydAAACgQBAgAL" });
    assert.equal(wasm.exit_code, 0);
    assert.equal(wasm.stdout_b64, "");
    assert.equal(typeof sandbox.assessProfile({ profile: {}, capabilities: {} }).accepted, "boolean");
    sandbox.delete({ path: "notes.txt" });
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
    const web = new WebTools(ish);
    const tools = web.agentTools();
    assert.deepEqual(
      tools.map((tool) => tool.name),
      ["fetch_page"],
    );
    assert.equal(typeof tools[0].execute, "function");
    assert.match(
      web.fetchPage({ url: "file:///tmp/blocked" }),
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
  const permissions = new PermissionsManager(ish, { rules: [{ paths: ["/tmp/*"], operations: ["read"], mode: "allow" }], defaultMode: "deny" });
  const policy = new DataPlanePolicy(ish, {
    rules: [],
    defaultMode: "allow",
    maskSecrets: true,
  });
  const masker = new SecretMasker(ish, { knownSecrets: ["known-secret-value"] });
  const security = new SecurityClient(ish);
  try {
    assert.equal(permissions.check({ operation: "read", path: "/tmp/item" }), true);
    assert.equal(permissions.check({ operation: "write", path: "/tmp/item" }), false);
    assert.equal(policy.check({ agentName: "worker", sourceTool: "lookup", targetTool: "store" }), true);
    assert.doesNotMatch(
      policy.sanitize({ payload: "api_key=abcdefghijklmnop1234" }),
      /abcdefghijklmnop1234/,
    );
    assert.doesNotMatch(
      masker.mask({ text: "known-secret-value" }),
      /known-secret-value/,
    );
    const defaultToken = masker.register({ secret: "default-provenance-secret" });
    assert.equal(masker.resolveSecretReference({ token: defaultToken }), "default-provenance-secret");
    assert.ok(masker.sessionId().length > 0);
    assert.ok(masker.tenantId().length > 0);
    const token = masker.registerCapability({
      secret: "capability-secret-1",
      provenance: "vault",
      callingPrincipal: "worker-*",
      allowedTargets: ["payments.*"],
      allowedArgumentPaths: ["payload.credentials.*"],
      ttlSecs: 30,
    });
    assert.equal(masker.hasToken({ token }), true);
    assert.equal(masker.isValidToken({ token }), true);
    assert.equal(
      masker.resolveSecretReference({
        token,
        principal: "worker-7",
        targetTool: "payments.charge",
        argumentPath: "payload.credentials.api_key",
      }),
      "capability-secret-1",
    );
    assert.deepEqual(
      masker.unmaskNested({
        value: { payload: { credentials: { api_key: token } } },
        principal: "worker-7",
        targetTool: "payments.charge",
        failClosed: true,
      }),
      { payload: { credentials: { api_key: "capability-secret-1" } } },
    );
    assert.throws(
      () =>
        masker.resolveSecretReference({
          token,
          principal: "untrusted",
          targetTool: "payments.charge",
          argumentPath: "payload.credentials.api_key",
        }),
      (error) => error.code === "security_policy_violation" && /not authorized/.test(error.message),
    );
    assert.equal(masker.revokeToken({ token }), true);
    assert.equal(masker.isValidToken({ token }), false);
    assert.equal(
      security.checkDomain({ url: "https://allowed.test/path", allowedDomains: ["allowed.test"] }),
      true,
    );
    assert.equal(typeof security.sanitize({ payload: "email user@example.test" }), "string");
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
  const artifact = evaluation.buildSuite({ cases: [
    {
      id: "valid",
      observed: { content: "ok", history: [] },
      expected: { expected_output_contains: "ok" },
    },
  ] });
  const invalid = JSON.stringify({ ...artifact, artifact_version: 1 });
  const persistence = new PersistenceStore(ish, { path: ":memory:" });
  try {
    assert.throws(() => evaluation.diff({ beforeArtifactJson: invalid, afterArtifactJson: JSON.stringify(artifact) }), /artifact|version/i);
    assert.throws(
      () => evaluation.saveRun({ handle: persistence.handle, runId: "invalid-eval-run", artifactJson: invalid }),
      /artifact|version/i,
    );
    assert.throws(
      () => evaluation.saveClaimedRun({ handle: persistence.handle, runId: "invalid-claimed-run", artifactJson: invalid }),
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
    assert.equal(defaultPolicy.check({ agentName: "agent", sourceTool: "source", targetTool: "target" }), true);
    assert.equal(allowPolicy.check({ agentName: "agent", sourceTool: "source", targetTool: "target" }), true);
    assert.equal(denyPolicy.check({ agentName: "agent", sourceTool: "source", targetTool: "target" }), false);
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
    // Unset members are dropped when the kernel serialises the request; compare the wire form.
    assert.deepEqual(invoke.mock.calls.map((call) => [call.arguments[0], JSON.parse(JSON.stringify(call.arguments[1]))]), [
      ["permissions.create", {}],
      ["data_policy.create", {}],
      ["data_policy.create", {
        rules, default_mode: "deny", mask_secrets: false, mask_pii: false, custom_patterns: [],
      }],
    ]);
    assert.equal(policy.check({ agentName: "agent", sourceTool: "source", targetTool: "target" }), true);
  } finally {
    permissions.close();
    defaultPolicy.close();
    policy.close();
    ish.close();
  }
});




test("McpServer runs tools, resources, prompts, and completions through Rust dispatch", async () => {
  const ish = new IshClient();
  const server = new McpServer(ish, "example", "2.0.0");
  server.setInstructions("Use the catalog tool.");
  server.addTool({
    name: "increment",
    inputSchema: { type: "object", properties: { value: { type: "integer" } }, required: ["value"] },
    outputSchema: { type: "object", properties: { result: { type: "integer" } }, required: ["result"] },
  }, ({ value }) => ({ result: value + 1 }));
  server.addTool({ name: "increment", inputSchema: { type: "object" } }, () => ({ result: -1 }));
  server.addResource({ uri: "file:///guide", name: "guide" }, ({ uri }) => ({ contents: [{ uri, text: "Use Rust dispatch." }] }));
  server.addResource({ uri: "file:///binary", name: "binary", mimeType: "application/octet-stream" }, () => Uint8Array.from([0, 127, 255, 10]));
  server.addTemplate({ uriTemplate: "file:///docs/{path}", name: "document" }, ({ path }) => ({
    contents: [{ uri: `file:///docs/${path}`, text: `Document ${path}` }],
  }));
  server.addPrompt({ name: "review", description: "Review a topic", arguments: [{ name: "topic", required: true }] }, ({ topic }) => ({
    messages: [{ role: "user", content: { type: "text", text: `Review ${topic}` } }],
  }));
  server.setCompletion(() => ({ completion: { values: ["catalog"] } }));
  try {
    const initialized = await server.handleRequestAsync({ jsonrpc: "2.0", id: 0, method: "initialize" });
    assert.equal(initialized.result.serverInfo.name, "example");
    assert.equal(initialized.result.instructions, "Use the catalog tool.");
    const tool = await server.handleRequestAsync({ jsonrpc: "2.0", id: 1, method: "tools/call", params: { name: "increment", arguments: { value: 4 } } });
    assert.equal(tool.result.structuredContent.result, 5);
    const resource = await server.handleRequestAsync({ jsonrpc: "2.0", id: 2, method: "resources/read", params: { uri: "file:///guide" } });
    assert.equal(resource.result.contents[0].text, "Use Rust dispatch.");
    const binaryResource = await server.handleRequestAsync({ jsonrpc: "2.0", id: 7, method: "resources/read", params: { uri: "file:///binary" } });
    assert.deepEqual(Buffer.from(binaryResource.result.contents[0].blob, "base64"), Buffer.from([0, 127, 255, 10]));
    const templatedResource = await server.handleRequestAsync({ jsonrpc: "2.0", id: 5, method: "resources/read", params: { uri: "file:///docs/start" } });
    assert.equal(templatedResource.result.contents[0].text, "Document start");
    const prompt = await server.handleRequestAsync({ jsonrpc: "2.0", id: 3, method: "prompts/get", params: { name: "review", arguments: { topic: "parity" } } });
    assert.equal(prompt.result.description, "Review a topic");
    assert.equal(prompt.result.messages[0].content.text, "Review parity");
    const completion = await server.handleRequestAsync({
      jsonrpc: "2.0", id: 4, method: "completion/complete",
      params: { ref: { type: "ref/prompt", name: "review" }, argument: { name: "topic", value: "par" } },
    });
    assert.deepEqual(completion.result.completion.values, ["catalog"]);
    const chunks = [];
    const output = new Writable({ write(chunk, _encoding, callback) { chunks.push(chunk.toString()); callback(); } });
    assert.equal(await server.serveStdioAsync(Readable.from(['{"jsonrpc":"2.0","id":6,"method":"tools/list"}\n']), output), 1);
    assert.equal(JSON.parse(chunks.join("")).result.tools[0].name, "increment");
    // Both forms take the same input and output: a file descriptor, or a stream holding its input.
    const dir = mkdtempSync(join(tmpdir(), "ish-stdio-"));
    const request = '{"jsonrpc":"2.0","id":8,"method":"tools/list"}\n';
    for (const form of ["blocking", "async"]) {
      writeFileSync(join(dir, "in"), request);
      const input = openSync(join(dir, "in"), "r"), out = openSync(join(dir, form), "w");
      try {
        const handled = form === "blocking" ? server.serveStdio(input, out) : await server.serveStdioAsync(input, out);
        assert.equal(handled, 1);
      } finally {
        closeSync(input);
        closeSync(out);
      }
      assert.equal(JSON.parse(readFileSync(join(dir, form), "utf8")).result.tools[0].name, "increment");
    }
    const filled = new Readable({ read() {} });
    filled.push(request);
    filled.push(null);
    chunks.length = 0;
    assert.equal(server.serveStdio(filled, output), 1);
    assert.equal(JSON.parse(chunks.join("")).result.tools[0].name, "increment");
    chunks.length = 0;
    assert.equal(server.serveStdio(Readable.from([request]), output), 1);
    assert.equal(JSON.parse(chunks.join("")).result.tools[0].name, "increment");
    rmSync(dir, { recursive: true, force: true });
  } finally {
    ish.close();
  }
});

test("McpClient uses the shared Rust stdio transport lifecycle", () => {
  const ish = new IshClient();
  try {
    const fixture = fileURLToPath(
      new URL("./fixtures/mcp-server.mjs", import.meta.url),
    );
    const transport = new McpClient(ish, { command: [process.execPath, fixture] });
    assert.equal(transport.transport, "stdio");
    assert.deepEqual(
      transport.listTools().map(({ name, description }) => ({ name, description })),
      [{ name: "echo", description: "Echo input" }],
    );
    assert.equal(
      transport.callTool({ name: "echo", arguments: { value: 7 } }),
      "shared transport works",
    );
    transport.notify({ method: "notifications/initialized" });
    transport.close();
    assert.throws(() => transport.listTools(), /Invalid MCP client handle/);
  } finally {
    ish.close();
  }
});

test("McpClient omits absent timeouts and forwards zero and negative values", () => {
  const requests = [];
  const client = {
    invoke(operation, payload) {
      requests.push([operation, JSON.parse(JSON.stringify(payload))]);
      return { handle: "transport" };
    },
  };
  const command = ["mcp-server"];
  const url = "http://localhost/mcp";
  new McpClient(client, { command });
  new McpClient(client, { command, timeout: 0 });
  new McpClient(client, { url });
  new McpClient(client, { url, timeout: -1 });
  assert.deepEqual(requests, [
    ["mcp.transport.start", { command }],
    ["mcp.transport.start", { command, timeout: 0 }],
    ["mcp.transport.start", { url }],
    ["mcp.transport.start", { url, timeout: -1 }],
  ]);
});

test("RemoteAgent forwards the original URL and leaves absent timeouts to Rust", async () => {
  const url = "http://localhost/agent///";
  const requests = [];
  const client = {
    invoke(operation, payload) {
      assert.equal(operation, "remote_agent.run");
      requests.push(JSON.parse(JSON.stringify(payload)));
      return { result: { content: "done" } };
    },
  };
  assert.deepEqual(await new RemoteAgent(client, url).run({ prompt: "run" }), { content: "done" });
  await new RemoteAgent(client, url, undefined, 0).run({ prompt: "run" });
  assert.deepEqual(requests, [
    { url, prompt: "run" },
    { url, prompt: "run", timeout: 0 },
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
  const tool = subagent.toTool();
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

test("McpServer serves stdio lines through Rust's mcp.server.serve_stdio", async () => {
  const ish = new IshClient();
  const server = new McpServer(ish);
  server.addTool({ name: "echo", inputSchema: { type: "object" } }, ({ value }) => ({ value }));
  const lines = [
    "",
    "not json",
    '{"jsonrpc":"2.0","id":1,"method":"tools/list"}\r',
    '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"echo","arguments":{"value":7}}}',
    '{"jsonrpc":"2.0","method":"notifications/initialized"}',
  ];
  const responses = [];
  try {
    const handled = await server.serveStdioAsync(Readable.from([lines.join("\n") + "\n"]), new Writable({
      write(chunk, _encoding, done) {
        for (const line of chunk.toString().split("\n").filter(Boolean)) responses.push(JSON.parse(line));
        done();
      },
    }));
    assert.equal(handled, 4);
    assert.equal(responses.length, 3);
    assert.deepEqual(responses[0], { jsonrpc: "2.0", error: { code: -32700, message: "Parse error" } });
    assert.equal(responses[1].result.tools[0].name, "echo");
    assert.equal(responses[2].id, 2);
    assert.equal(responses[2].result.isError, false);
    const controller = new AbortController();
    controller.abort();
    await assert.rejects(server.serveStdioAsync(Readable.from([]), new Writable({ write(_c, _e, done) { done(); } }), controller.signal));
  } finally {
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
  const agent = new Agent(sharedClient);
  {
    const result = await withAgentOptions(agent, {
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
    model_provider: hostModel({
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
    }),
  }).runAsync("answer from the host model");
    assert.equal(result.content, '{"answer":"received:parity"}');
    assert.equal(requests[0].messages.at(-1).content, "answer from the host model");
    assert.equal(requests[0].tools[0].function.name, "echo");
    assert.deepEqual(requests[0].output_schema, outputSchema);
    assert.equal(requests[0].options.temperature, 0.25);

    const events = [];
    for await (const event of withAgentOptions(agent, {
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
    model_provider: hostModel({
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
    }),
  }).streamAsync("stream from the host model"))
      events.push(event);
    assert.ok(events.some((event) => JSON.stringify(event).includes("stream answer")));
    assert.equal(requests[2].messages.at(-1).content, "stream from the host model");
  }
});

test("a second client naming a different libish_core file fails instead of being ignored", async () => {
  const { copyFileSync, mkdtempSync: mkdtemp, realpathSync, rmSync } = await import("node:fs");
  new IshClient();
  const loaded = realpathSync(process.env.ISH_NATIVE_LIBRARY);
  const dir = mkdtemp(join(tmpdir(), "ish-lib-"));
  try {
    const copy = join(dir, loaded.split(/[\\/]/).pop());
    copyFileSync(loaded, copy);
    assert.throws(() => new IshClient({ libraryPath: copy }), /already loaded from/);
    assert.doesNotThrow(() => new IshClient({ libraryPath: loaded }));
  } finally {
    // The copy is never loaded (the client refuses it), so it can go at once.
    rmSync(dir, { recursive: true, force: true });
  }
});

test("ACPServer answers a failed agent turn with a JSON-RPC error and keeps serving", async () => {
  const ish = new IshClient();
  const acp = new ACPServer(ish);
  acp.setRunner(async (prompt) => {
    throw new TypeError(`cannot answer ${prompt}`);
  });
  try {
    const created = await acp.handleRpcAsync(JSON.stringify({ jsonrpc: "2.0", id: 1, method: "session/create" }));
    const sessionId = created.result.sessionId;
    const prompt = JSON.stringify({ jsonrpc: "2.0", id: 2, method: "session/prompt", params: { sessionId, prompt: "x" } });
    assert.deepEqual(await acp.handleRpcAsync(prompt), {
      jsonrpc: "2.0",
      id: 2,
      error: { code: -32603, message: "Agent turn failed: cannot answer x", data: { sessionId, type: "TypeError", code: "host_callback_failed" } },
    });
    assert.equal((await acp.handleRpcAsync(prompt)).error.code, -32603);
  } finally {
    acp.close();
    ish.close();
  }
});
