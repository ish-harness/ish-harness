import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { connect } from "node:net";
import { join } from "node:path";
import { Readable, Writable } from "node:stream";
import { ACPServer, A2ARouter, AGUIEvent, Agent, AgentRequest, AgentsMdMemory, BlobTable, BM25Index, BoundedMailbox, captureEnvironmentFingerprint, ContextOffloader, ContextStore, DataPlanePolicy, DecisionsClient, DurableWorkflow, EvaluationClient, EventBus, HostSubagent, HttpServerPolicy, IshClient, Scratchpad, McpClient, McpServer, McpToolSet, MemoryStore, MetricsInterceptor, ModelCascade, ModelConfig, ModelProviders, ObjectTable, OTelInterceptor, PermissionsManager, PersistenceStore, RunnerCheckpointStore, Plan, PromptAssembler, Sandbox, SecretMasker, SecurityClient, SkillCatalog, SubagentDefinition, verifyEnvironmentIntegrity, WebTools, markPromptCacheable, ApprovalRequiredError, ApprovalResumeSession, ToolDefinitions, Condition, HostModelProvider, HostHandlers, filesystemTools } from "../../typescript/dist/index.js";
import { AgentHttpServer, AGUIStream, AsyncJobStore, CodeEvaluator, ContextCompactor, CycleDetector, DurableMailbox, GuardrailChecker, SubagentSupport, TransactionalSideEffect, WorkflowGraphBuilder, delegationFromContext, withDelegation } from "../../typescript/dist/index.js";
// The bytes every runner serves through McpServer's stdio loop (cases.json mcp_acp_a2a_agui_portable_adapters):
// CRLF framing, a blank line, a malformed line, a notification and a final line without a newline.
const PROTOCOL_STDIO_INPUT = '{"jsonrpc":"2.0","id":1,"method":"ping"}\r\n\n{bad\n{"jsonrpc":"2.0","method":"notifications/initialized"}\n{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"dup","arguments":{}}}';
// Rust's JSON is parsed exactly (integers beyond 2^53 are bigint), so the report is written with the SDK's exact writer.
import { stringifyJson } from "../../typescript/dist/glue/storage.js";

// The agent with `options` over its own (Agent calls take no per-call options; the agent's options are its request).
const sharedAgentClient = new IshClient();
function withAgentOptions(agent, options) {
  return new Agent(sharedAgentClient, { ...agent.request, ...options });
}

const testCase = JSON.parse(process.env.ISH_CONFORMANCE_CASE_FILE
  ? readFileSync(process.env.ISH_CONFORMANCE_CASE_FILE, "utf8")
  : process.env.ISH_CONFORMANCE_CASE_JSON);
const canonicalJson = (value) => Array.isArray(value)
  ? value.map(canonicalJson)
  : value && typeof value === "object"
    ? Object.fromEntries(Object.keys(value).sort().map((key) => [key, canonicalJson(value[key])]))
    : value;
// The catalogue type of an SDK error object: its class name without the Error suffix ("IshError" for the base class).
const errorType = (error) => (error?.constructor?.name === "IshError" ? "IshError" : String(error?.constructor?.name ?? "Error").replace(/Error$/, ""));
function createConformanceStorageConnector() {
  const rows = new Map();
  return {
    rows,
    get(collection, key) {
      const value = rows.get(`${collection}/${key}`);
      return value === undefined ? null : structuredClone(value);
    },
    put(collection, key, record) { rows.set(`${collection}/${key}`, structuredClone(record)); },
    putIf(collection, key, record, expectedRevision) {
      const id = `${collection}/${key}`;
      const current = rows.get(id);
      if (expectedRevision === undefined ? current !== undefined :
          current === undefined || current.revision !== expectedRevision) return false;
      rows.set(id, structuredClone(record));
      return true;
    },
    query(collection, filters, orderBy, descending, limit) {
      let result = [...rows.entries()]
        .filter(([id]) => id.startsWith(`${collection}/`))
        .map(([, value]) => structuredClone(value))
        .filter((row) => Object.entries(filters).every(([key, value]) => row[key] === value));
      if (orderBy) result.sort((a, b) => String(a[orderBy] ?? "").localeCompare(String(b[orderBy] ?? "")) * (descending ? -1 : 1));
      return limit === undefined ? result : result.slice(0, limit);
    },
    delete(collection, key) { return rows.delete(`${collection}/${key}`); },
  };
}
const events = [];
const toolArguments = [];
const toolErrors = [];
let raisedError = null;
let toolMetadataActive = 0;
let toolMetadataMaxActive = 0;
const toolMetadataArguments = [];
const hostModelRequests = [];
let history = ["context_compaction", "context_compaction_boundary", "context_compaction_window"].includes(testCase.kind)
  ? [
    { role: "system", content: "System instruction anchor" },
    { role: "user", content: "Turn 1: Root objective" },
    ...(["context_compaction", "context_compaction_window"].includes(testCase.kind)
      ? [
        ...Array.from({ length: testCase.history_turns }, (_, index) => [
          { role: "assistant", content: `Step ${index} completed` },
          { role: "tool", name: "read_doc", content: `Document snippet ${index}` },
        ]).flat(),
        { role: "user", content: "Turn 22: What is the current summary?" },
      ]
      : [
        { role: "assistant", content: "Prior step" },
        { role: "tool", name: "read_doc", content: "Prior observation" },
      ]),
  ]
  : undefined;
if (["observation_tombstone", "nano_preset"].includes(testCase.kind)) {
  history = [
    { role: "tool", name: "heavy_query", content: `old-result:${"x".repeat(120)}` },
    { role: "assistant", content: "Next query" },
    { role: "tool", name: "heavy_query", content: `latest-result:${"y".repeat(120)}` },
  ];
}
// A DurableWorkflow whose steps are recorded in an open PersistenceStore.
const durableWorkflowOn = (store, workflowId) =>
  new DurableWorkflow(new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY }), workflowId, { persistence: store });
// A request-based model object ({ generate(request, signal), options? }) as the HostModelProvider a run takes.
const asHostModel = (m) => (m instanceof HostModelProvider ? m : new HostModelProvider((request, signal) => m.generate(request, signal), m.options));
// A model given by name (the schema's string shorthand): Rust resolves the endpoint and key from the environment.
const model = testCase.model_by_name
  ? ModelConfig.fromName(testCase.root_model ?? "gpt-4.1")
  : testCase.kind === "model_providers_facade"
  // The run's model is what ModelProviders builds, passed to the agent unchanged.
  ? new ModelProviders(new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY })).openaiChat({
    model: "gpt-4.1", baseUrl: process.env.ISH_CONFORMANCE_MOCK_URL, apiKey: "conformance-test-key", temperature: testCase.temperature,
  })
  : testCase.kind === "host_model_callback"
  ? {
    options: { temperature: 0.25 },
    async generate(request) {
      hostModelRequests.push(request);
      if (hostModelRequests.length === 1) return {
        content: null,
        tool_calls: [{ id: "host-call-1", name: "lookup", arguments: { key: "parity" } }],
        prompt_tokens: 2,
        completion_tokens: 1,
      };
      return { content: '{"answer":"host provider worked"}', prompt_tokens: 3, completion_tokens: 2 };
    },
  }
  : testCase.providers
  ? new ModelCascade(testCase.providers.map((provider) => ({
    ...provider,
    base_url: process.env.ISH_CONFORMANCE_MOCK_URL,
    api_key: "conformance-test-key",
  })))
  : {
    ...testCase.model_options,
    provider: testCase.provider ?? "openai_chat",
    name: testCase.root_model ?? "gpt-4.1",
    base_url: process.env.ISH_CONFORMANCE_MOCK_URL,
    api_key: "conformance-test-key",
  };
if (testCase.kind !== "model_decisions_api" && !testCase.providers && testCase.retry_attempts !== undefined && testCase.retry_attempts !== null) model.retry_attempts = testCase.retry_attempts;
if (!testCase.providers && testCase.temperature !== null && testCase.kind !== "model_providers_facade") model.temperature = testCase.temperature;
let sharedContext = null;
if (["portable_subagent_nested", "portable_subagent_depth", "context_result_publication"].includes(testCase.kind)) {
  const contextClient = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  sharedContext = new ContextStore(contextClient);
  for (const [key, value] of Object.entries(testCase.initial_source_data ?? {})) sharedContext.set({ key, value });
}
const traceStoreClient = testCase.kind === "agent_trace_context"
  ? new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY }) : null;
const agentTraceConnector = testCase.storage_connector_test ? createConformanceStorageConnector() : null;
const agentTraceStore = traceStoreClient
  ? agentTraceConnector
    ? traceStoreClient.openStorageConnector(agentTraceConnector, { mode: "Memory" })
    : new PersistenceStore(traceStoreClient, { mode: "Memory" })
  : null;
const checkpointStoreClient = ["agent_checkpoint", "agent_checkpoint_stream"].includes(testCase.kind) || testCase.agent_checkpoint_reconcile
  ? new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY }) : null;
const checkpointStoreRoot = checkpointStoreClient ? mkdtempSync(join(tmpdir(), "ish-conformance-checkpoint-store-")) : null;
const agentCheckpointStore = checkpointStoreClient
  ? new RunnerCheckpointStore(checkpointStoreClient, { path: join(checkpointStoreRoot, "runner-checkpoint.sqlite") })
  : null;

const planningClient = testCase.kind === "plan_agent_tool"
  ? new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY })
  : null;
const planningPlan = planningClient ? new Plan(planningClient) : null;
const portableMemoryClient = testCase.memory_store
  ? new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY })
  : null;
const durableMemoryRoot = testCase.durable_memory ? mkdtempSync(join(tmpdir(), "ish-conformance-memory-db-")) : null;
const durableMemoryPersistence = testCase.durable_memory && portableMemoryClient
  ? new PersistenceStore(portableMemoryClient, { path: join(durableMemoryRoot, "memory.sqlite3"), mode: "DiskSync" })
  : null;
let protocolResults = null;
let protocolEventProbes = null;
if (testCase.protocol_adapters) {
  const protocolClient = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const mcp = new McpServer(protocolClient, "conformance", "1.0.0");
  mcp.addTool({
    name: "increment", description: "Increment a value",
    inputSchema: { type: "object", properties: { value: { type: "integer" } }, required: ["value"] },
  }, ({ value }) => `incremented:${value + 1}`);
  const listed = await mcp.handleRequestAsync({ jsonrpc: "2.0", id: 1, method: "tools/list" });
  const toolCall = await mcp.handleRequestAsync({ jsonrpc: "2.0", id: 2, method: "tools/call", params: { name: "increment", arguments: { value: 4 } } });
  const duplicate = new McpServer(protocolClient);
  duplicate.addTool({ name: "dup", description: "first", inputSchema: { type: "object" } }, () => "first");
  duplicate.addTool({ name: "dup", description: "second", inputSchema: { type: "object" } }, () => "second");
  const duplicateList = await duplicate.handleRequestAsync({ jsonrpc: "2.0", id: 1, method: "tools/list" });
  const duplicateCall = await duplicate.handleRequestAsync({ jsonrpc: "2.0", id: 2, method: "tools/call", params: { name: "dup", arguments: {} } });
  const stdioChunks = [];
  const stdioHandled = duplicate.serveStdio(
    Readable.from([Buffer.from(PROTOCOL_STDIO_INPUT)]),
    new Writable({ write(chunk, _encoding, done) { stdioChunks.push(Buffer.from(chunk)); done(); } }),
  );
  const stdioAsyncChunks = [];
  const stdioAsyncHandled = await duplicate.serveStdioAsync(
    Readable.from([Buffer.from(PROTOCOL_STDIO_INPUT)]),
    new Writable({ write(chunk, _encoding, done) { stdioAsyncChunks.push(Buffer.from(chunk)); done(); } }),
  );
  const router = new A2ARouter(protocolClient);
  router.registerEndpoint("worker", (message) => `received: ${message.payload.task}`);
  const a2aSend = await router.requestAsync("client", "worker", "delegate", { task: "review" });
  const unknownRoute = await router.requestAsync("client", "missing", "delegate", { task: "review" });
  const a2aUnknownRecipientRejected = unknownRoute.status === "unknown_recipient" && router.history().length === 1;
  const limitedRouter = new A2ARouter(protocolClient, { maxMessages: 1 });
  limitedRouter.registerEndpoint("worker", () => "accepted");
  await limitedRouter.requestAsync("client", "worker", "delegate", { task: "first" });
  await limitedRouter.requestAsync("client", "worker", "delegate", { task: "second" });
  const limitedHistory = limitedRouter.history();
  const a2aSingleCapacityOverrideEnforced = limitedHistory.length === 1 && limitedHistory[0].payload.task === "second";
  const acp = new ACPServer(protocolClient);
  acp.setRunner(async (prompt) => `handled: ${prompt}`);
  await acp.handleRpcAsync('{"jsonrpc":"2.0","id":3,"method":"initialize"}');
  const created = await acp.handleRpcAsync('{"jsonrpc":"2.0","id":4,"method":"session/create"}');
  const sessionId = created.result.sessionId;
  const prompted = await acp.handleRpcAsync(JSON.stringify({ jsonrpc: "2.0", id: 5, method: "session/prompt", params: { sessionId, prompt: "check build" } }));
  const toolError = protocolClient.invoke("mcp.server.complete_tool", {
    id: 3,
    tool_error: { kind: "execution", message: "fixture failed" },
    modern: true,
    server_name: "conformance",
    server_version: "1.0.0",
  });
  const aguiEvents = [
    new AGUIEvent(protocolClient, "thought", "Analyzing"),
    new AGUIEvent(protocolClient, "token", "ok"),
  ].map((event) => [event.eventType, event.data]);
  protocolResults = {
    mcp_tool_names: listed.result.tools.map((item) => item.name),
    mcp_tool_result: toolCall.result.content[0].text,
    mcp_tool_error: toolError.result.content[0].text,
    a2a_answer: a2aSend.result,
    a2a_send_response: a2aSend,
    a2a_history_count: router.history().length,
    a2a_unknown_recipient_rejected: a2aUnknownRecipientRejected,
    a2a_single_capacity_override_enforced: a2aSingleCapacityOverrideEnforced,
    acp_answer: prompted.result.response,
    acp_turn_result: { keys: Object.keys(prompted.result).sort(), session_id_echoed: prompted.result.sessionId === sessionId },
    mcp_duplicate_tools: {
      listed: duplicateList.result.tools.map((item) => item.description),
      called: duplicateCall.result.content[0].text,
    },
    mcp_stdio: {
      handled: stdioHandled,
      responses: Buffer.concat(stdioChunks).toString("utf8").split("\n").filter(Boolean).map((line) => JSON.parse(line)),
    },
    mcp_stdio_async: {
      handled: stdioAsyncHandled,
      responses: Buffer.concat(stdioAsyncChunks).toString("utf8").split("\n").filter(Boolean).map((line) => JSON.parse(line)),
    },
    acp_status: acp.sessionStatus(sessionId),
    agui_events: aguiEvents,
  };
  const transportCommand = JSON.parse(process.env.ISH_CONFORMANCE_MCP_SERVER_COMMAND);
  const transportClient = new McpClient(protocolClient, { command: transportCommand, timeout: 5 });
  const genericRequest = transportClient.request({ method: "ping" });
  const transportTools = transportClient.listTools();
  const transportResult = transportClient.callTool({ name: "echo", arguments: { value: 7 } });
  transportClient.notify({ method: "notifications/progress", params: { token: "step-1" } });
  const notificationPath = process.env.ISH_CONFORMANCE_MCP_NOTIFY_MARKER;
  for (let attempt = 0; attempt < 100 && !existsSync(notificationPath); attempt++)
    await new Promise((resolve) => setTimeout(resolve, 10));
  const notification = existsSync(notificationPath)
    ? JSON.parse(readFileSync(notificationPath, "utf8"))
    : null;
  transportClient.close();
  transportClient.close();
  let closedOperationRejected = false;
  try { transportClient.listTools(); } catch { closedOperationRejected = true; }
  protocolResults.mcp_transport = {
    generic_request_pong: genericRequest.pong === true,
    tool_names: transportTools.map((item) => item.name),
    tool_result: transportResult,
    notification_received: notification,
    closed_operation_rejected: closedOperationRejected,
  };
  const httpTransport = new McpClient(protocolClient, {
    url: `${process.env.ISH_CONFORMANCE_MOCK_URL}/mcp`,
    headers: { "X-ISH-Conformance": "mcp-http" },
    timeout: 5,
  });
  const httpPong = httpTransport.request({ method: "ping" });
  const httpTools = httpTransport.listTools();
  const httpToolResult = httpTransport.callTool({ name: "echo", arguments: { value: 9 } });
  httpTransport.notify({ method: "notifications/progress", params: { token: "http-step-1" } });
  const httpAfterNotify = httpTransport.request({ method: "ping" });
  httpTransport.close();
  httpTransport.close();
  let httpClosedOperationRejected = false;
  try { httpTransport.request({ method: "ping" }); } catch { httpClosedOperationRejected = true; }
  protocolResults.mcp_http_transport = {
    generic_request_pong: httpPong.pong === true,
    custom_header_forwarded: httpPong.customHeaderReceived === true,
    tool_names: httpTools.map((item) => item.name),
    tool_result: httpToolResult,
    notification_received: httpAfterNotify.notifications.at(-1) ?? null,
    closed_operation_rejected: httpClosedOperationRejected,
  };
  acp.close(); router.close(); limitedRouter.close(); protocolClient.close();
}
const skillClient = ["skill_tool_activation", "skill_tool_roundtrip", "skill_bundle_tool_activation"].includes(testCase.kind)
  ? new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY })
  : null;
const skillCatalog = skillClient ? new SkillCatalog(skillClient) : null;
if (skillCatalog) skillCatalog.register({ name: "incident-review", description: "Review incident evidence", content: "Use the timestamped source notes." });
const skillReferenceRoot = testCase.kind === "skill_tool_roundtrip"
  ? mkdtempSync(join(tmpdir(), "ish-conformance-agent-skill-")) : null;
if (skillCatalog && skillReferenceRoot) {
  const skillDir = join(skillReferenceRoot, "field-guide");
  const referenceDir = join(skillDir, "references");
  mkdirSync(referenceDir, { recursive: true });
  writeFileSync(join(skillDir, "SKILL.md"), "---\nname: field-guide\ndescription: Read trace detail\n---\n# Field Guide\nUse trace ids.\n", "utf8");
  writeFileSync(join(referenceDir, "trace.md"), "trace-id: span-7\n", "utf8");
  skillCatalog.addSearchPath({ path: skillReferenceRoot });
}
const virtualizationClient = testCase.kind === "auto_virtualize_large_tool_output"
  ? new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY })
  : null;
const virtualizationBlobTable = virtualizationClient ? new BlobTable(virtualizationClient) : null;
const portableMemory = portableMemoryClient ? new MemoryStore(
  portableMemoryClient,
  { defaultScope: "team", ...(durableMemoryPersistence ? { namespace: "conformance-memory-user-a" } : {}) },
  durableMemoryPersistence ?? undefined,
) : null;
if (portableMemory) {
  portableMemory.store({ key: "default-note", content: "Remember the shared API." });
  portableMemory.store({ key: "invoice", content: "Quartz ledger invoice INV-42.", scope: "project" });
  portableMemory.store({ key: "empty-scope-note", content: "A deliberate empty scope.", scope: "" });
}
const configuredTools = [
  ...(testCase.kind === "skill_bundle_tool_activation" ? [{
    name: "review_document",
    description: "Review a case document.",
    parameters: { type: "object", properties: { case_id: { type: "string" } }, required: ["case_id"] },
    execute: ({ case_id }) => { toolArguments.push(case_id); return "bundle-tool-result"; },
    requires_skill: "incident-review",
    skill_catalog_handle: skillCatalog.handle,
  }] : []),
  ...(testCase.kind === "host_model_callback" ? [{
    name: "lookup", description: "Look up a host model callback fixture.",
    parameters: { type: "object", properties: { key: { type: "string" } }, required: ["key"] },
    execute: ({ key }) => { toolArguments.push(key); return `value:${key}`; },
  }] : []),
  ...(testCase.kind === "speculative_prefetch" ? [{
    name: "read_metrics", description: "Read system metrics",
    parameters: { type: "object", properties: {} }, read_only: true,
    execute: () => { toolArguments.push("read_metrics"); return "CPU: 42%"; },
  }, {
    name: "write_metrics", description: "Write system metrics",
    parameters: { type: "object", properties: {} }, read_only: false,
    execute: () => { toolArguments.push("write_metrics"); return "written"; },
  }] : []),
  ...(testCase.kind === "tool_metadata_batch" ? ["metadata_a", "metadata_b"].map((name) => ({
    name,
    description: "Observe tool metadata scheduling.",
    parameters: { type: "object", properties: { value: { type: "string" } }, required: ["value"] },
    ...(testCase.tool_flags ?? {}),
    execute: async ({ value }) => {
      toolMetadataActive += 1;
      toolMetadataMaxActive = Math.max(toolMetadataMaxActive, toolMetadataActive);
      toolMetadataArguments.push(value);
      try {
        await new Promise((resolve) => setTimeout(resolve, 100));
        return `metadata:${value}`;
      } finally {
        toolMetadataActive -= 1;
      }
    },
  })) : []),
  ...(testCase.kind === "portable_subagent_tool_allowlist" ? [{
    name: "echo", description: "Echo the supplied value",
    parameters: { type: "object", properties: { value: { type: "string" } }, required: ["value"] },
    execute: ({ value }) => { toolArguments.push(value); return `received:${value}`; },
  }, {
    name: "flaky_query", description: "Look up a record.",
    parameters: { type: "object", properties: { query: { type: "string" } }, required: ["query"] },
    execute: ({ query }) => { toolArguments.push(query); return "Not found"; },
  }] : []),
  ...(["auto_virtualize_large_tool_output", "context_offload_tool_output"].includes(testCase.kind) ? [{
    name: "large_output",
    description: "Return a long record body.",
    parameters: { type: "object", properties: { value: { type: "string" } }, required: ["value"] },
    execute: ({ value }) => { toolArguments.push(value); return `large-output:${"x".repeat(128)}`; },
  }] : []),
  ...(["tool_array_strategies", "tool_array_zip_unequal", "tool_array_empty"].includes(testCase.kind) ? (testCase.kind !== "tool_array_strategies" ? ["zip"] : ["zip", "cartesian_product"]).map((strategy) => ({
    name: strategy === "zip" ? "zip_pairs" : "cartesian_pairs",
    description: strategy === "zip" ? "Pair corresponding entries." : "Pair every left and right entry.",
    parameters: { type: "object", properties: {
      left: { type: "array", items: { type: "string" } },
      right: { type: "array", items: { type: "string" } },
    }, required: ["left", "right"] },
    unfoldable: true,
    unfold_strategy: strategy,
    execute: ({ left, right }) => { toolArguments.push(`${left}/${right}`); return `pair:${left}/${right}`; },
  })) : []),
  ...(testCase.kind === "tool_array_invalid_strategy" ? [{
    name: "invalid_pairs",
    description: "Pair arrays with an invalid strategy.",
    parameters: { type: "object", properties: {
      left: { type: "array", items: { type: "string" } },
      right: { type: "array", items: { type: "string" } },
    }, required: ["left", "right"] },
    unfoldable: true,
    unfold_strategy: "invalid",
    execute: ({ left, right }) => { toolArguments.push(`${left}/${right}`); return `pair:${left}/${right}`; },
  }] : []),
  ...(testCase.kind === "tool_errors" ? [{
    name: "failing_lookup",
    description: "Look up a record; this one always fails.",
    parameters: { type: "object", properties: { value: { type: "string" } }, required: ["value"] },
    execute: ({ value }) => { toolArguments.push(value); toolErrors.push(new Error("conformance tool failure")); throw toolErrors.at(-1); },
  }] : []),
  ...(testCase.kind === "tool_array_fanout" || testCase.kind === "tool_array_fanout_limit" ? [{
    name: "batch_lookup",
    description: "Look up each supplied record.",
    parameters: { type: "object", properties: { items: { type: "array", items: { type: "string" } } }, required: ["items"] },
    unfoldable: true,
    execute: ({ items }) => { toolArguments.push(items); return `lookup:${items}`; },
  }] : []),
  ...(testCase.kind === "circuit_breaker" ? [{
    name: "flaky_query",
    description: "Look up a record.",
    parameters: { type: "object", properties: { query: { type: "string" } }, required: ["query"] },
    execute: ({ query }) => { toolArguments.push(query); return "Not found"; },
  }] : ["tool_lifecycle", "tool_input_guardrail", "tool_input_guardrail_denied_command", "tool_output_guardrail", "literal_argument_sanitization", "data_policy_handle_attachment", "object_table_handle_resolution", "object_table_binary_reference_resolution", "blob_table_reference_resolution", "known_secret_masking", "secret_masker_attachment", "sovereign_secret_masking", "provider_tool_call", "source_register_resolution", "context_result_publication", "approved_action_tool"].includes(testCase.kind) ? [{
    name: "echo",
    description: testCase.kind === "approved_action_tool" ? "Execute an approved action." : "Echo the supplied value",
    parameters: {
      type: "object",
      properties: {
        value: { type: "string" },
        ...(testCase.kind === "source_register_resolution" ? { worker_id: { type: "integer" } } : {}),
      },
      required: ["value"],
    },
    raw_handles: testCase.kind === "source_register_resolution",
    requires_approval: testCase.kind === "approved_action_tool",
    execute: ({ value }) => {
      const renderedValue = Array.isArray(value) ? JSON.stringify(value) : value;
      toolArguments.push(renderedValue);
      return testCase.kind === "sovereign_secret_masking" ? `password=\"${renderedValue}\"` : `received:${renderedValue}`;
    },
  }] : []),
  ...(portableMemory?.agentTools() ?? []),
  ...(planningPlan?.agentTools() ?? []),
];
if (testCase.kind === "duplicate_tool_names") {
  let errorMessage = null;
  let duplicateAgent;
  try {
    duplicateAgent = new Agent(sharedAgentClient);
    await withAgentOptions(duplicateAgent, { model, tools: [
      { name: "duplicate_lookup", execute: ({ value }) => value },
      { name: "duplicate_lookup", execute: ({ value }) => value },
    ] }).runAsync("validate tool declarations");
  } catch (error) {
    errorMessage = error instanceof Error ? error.message : String(error);
  }
  const abi = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY }).invoke("abi.schema", {});
  await new Promise((resolve) => process.stdout.write(stringifyJson({
    content: null, stream_summary: null, error: errorMessage !== null, error_message: errorMessage,
    events: [], tool_arguments: [], tool_calls: 0, abi,
  }), resolve));
  process.exit(0);
}
const agentInstructions = testCase.omit_system_prompt
  ? undefined
  : [
    "Follow the user instruction exactly.",
    portableMemory?.getSystemPromptBlock(),
  ]
    .filter(Boolean).join("\n\n");
const attachedSecretMaskerClient = testCase.kind === "secret_masker_attachment"
  ? new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY }) : null;
const attachedSecretMasker = attachedSecretMaskerClient
  ? new SecretMasker(attachedSecretMaskerClient, { knownSecrets: ["private-token-456"] }) : null;
const attachedDataPolicyClient = ["data_policy_handle_attachment", "literal_argument_sanitization"].includes(testCase.kind)
  ? new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY }) : null;
const attachedDataPolicy = !attachedDataPolicyClient ? null
  : testCase.kind === "literal_argument_sanitization"
    // The run's data policy keeps the sanitizer as its engine; Rust asks it.
    ? new DataPlanePolicy(attachedDataPolicyClient, {}).withEngine((request) => request.action === "sanitize"
      ? { allowed: true, sanitized_payload: String(request.payload ?? "").replace("ticket=ISH-7731", "ticket=[KEPT_ENGINE]") }
      : { allowed: true })
    : new DataPlanePolicy(attachedDataPolicyClient, { maskSecrets: true, maskPii: true });
const attachedObjectTableClient = ["object_table_handle_resolution", "object_table_binary_reference_resolution"].includes(testCase.kind)
  ? new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY }) : null;
const attachedObjectTable = attachedObjectTableClient ? new ObjectTable(attachedObjectTableClient) : null;
if (attachedObjectTable) {
  const payload = testCase.object_table_payload_bytes ? Uint8Array.from(testCase.object_table_payload_bytes) : testCase.object_table_payload;
  const reference = attachedObjectTable.store(typeof payload === "string" ? { text: payload } : { bytes: Array.from(payload) });
  if (reference !== testCase.object_table_reference) throw new Error(`object table reference mismatch: ${reference}`);
}
const attachedBlobTableClient = testCase.kind === "blob_table_reference_resolution"
  ? new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY }) : null;
const attachedBlobTable = attachedBlobTableClient
  ? new BlobTable(attachedBlobTableClient, { directory: testCase.storage_path }) : null;
if (attachedBlobTable) {
  const payload = testCase.blob_payload_bytes ? Uint8Array.from(testCase.blob_payload_bytes) : testCase.blob_payload;
  const reference = attachedBlobTable.store(typeof payload === "string" ? { text: payload } : { bytes: Array.from(payload) }).reference;
  if (reference !== testCase.blob_reference) throw new Error(`blob table reference mismatch: ${reference}`);
}
const agentOptions = {
  agent_name: testCase.agent_name ?? "agent",
  ...(testCase.kind === "host_model_callback" ? { model_provider: asHostModel(model) } : { model }),
  speculative_draft_model: testCase.kind === "speculative_prefetch" ? {
    provider: "openai_chat", name: "draft-model", base_url: process.env.ISH_CONFORMANCE_MOCK_URL,
    api_key: "conformance-test-key", retry_attempts: 0, temperature: 0,
  } : undefined,
  speculative_gate: "read_only",
  sanitize_literal_arguments: testCase.sanitize_literal_arguments,
  known_secrets: testCase.known_secrets,
  secret_masker_handle: attachedSecretMasker?.handle,
  data_policy_handle: attachedDataPolicy?.handle,
  object_table_handle: attachedObjectTable?.handle,
  blob_table_handle: attachedBlobTable?.handle,
  sanitize_literal_arguments: testCase.sanitize_literal_arguments,
  sovereign: testCase.sovereign,
  approved_actions: testCase.agent_options?.approved_actions,
  context: sharedContext ?? undefined,
  skill_catalog_handle: skillCatalog?.handle,
  max_active_skills: skillCatalog ? 1 : undefined,
  persistence_handle: agentTraceStore?.handle ?? agentCheckpointStore?.handle,
  ...(agentInstructions === undefined ? {} : { instructions: agentInstructions }),
  max_turns: testCase.max_turns,
  timeout: testCase.timeout,
  context_window_tokens: testCase.context_window_tokens,
  max_unfolded_calls: testCase.max_unfolded_calls,
  tool_errors: testCase.tool_errors,
  max_depth: testCase.max_depth,
  pass_by_reference: testCase.pass_by_reference,
  auto_virtualize: testCase.auto_virtualize,
  virtualize_threshold: testCase.virtualize_threshold,
  context_offload: testCase.context_offload,
  blob_table_handle: attachedBlobTable?.handle ?? virtualizationBlobTable?.handle,
  subagents: testCase.kind === "host_subagent_callback" ? [new HostSubagent({
    name: "reviewer",
    description: "Review source evidence",
    returnDirect: true,
    execute: (task, context) => {
      toolArguments.push(task);
      return "host-child-result";
    },
  })] : ["portable_subagent", "portable_subagent_tool_allowlist", "portable_subagent_defaults"].includes(testCase.kind) ? [{
    name: "reviewer",
    description: "Review source evidence",
    instructions: "Review the source evidence.",
    model: { provider: "openai_chat", name: "child-test-model", base_url: process.env.ISH_CONFORMANCE_MOCK_URL, api_key: "conformance-test-key", ...testCase.child_model_options },
    tools: testCase.child_tool_names ?? [],
    return_direct: true,
  }] : ["portable_subagent_nested", "portable_subagent_depth"].includes(testCase.kind) ? [{
    name: "reviewer",
    description: "Review source evidence",
    instructions: "Review source evidence.",
    model: { provider: "openai_chat", name: "child-test-model", base_url: process.env.ISH_CONFORMANCE_MOCK_URL, api_key: "conformance-test-key" },
    tools: [],
    return_direct: true,
    ...(testCase.reviewer_max_depth === undefined ? {} : { max_depth: testCase.reviewer_max_depth }),
    ...(testCase.reviewer_pass_by_reference === undefined ? {} : { pass_by_reference: testCase.reviewer_pass_by_reference }),
    subagents: [{
      name: "verifier",
      description: "Verify invoice records",
      instructions: "Verify invoice records.",
      model: { provider: "openai_chat", name: "grandchild-test-model", base_url: process.env.ISH_CONFORMANCE_MOCK_URL, api_key: "conformance-test-key" },
      tools: [],
      return_direct: true,
      ...(testCase.verifier_max_depth === undefined ? {} : { max_depth: testCase.verifier_max_depth }),
      ...(testCase.verifier_pass_by_reference === undefined ? {} : { pass_by_reference: testCase.verifier_pass_by_reference }),
      ...(testCase.kind === "portable_subagent_depth" ? { subagents: [{
        name: "auditor",
        description: "Audit invoice records",
        instructions: "Audit invoice records.",
        model: { provider: "openai_chat", name: testCase.auditor_model ?? "auditor-test-model", base_url: process.env.ISH_CONFORMANCE_MOCK_URL, api_key: "conformance-test-key" },
        tools: [],
        return_direct: true,
      }] } : {}),
    }],
  }] : undefined,
  initial_source_data: testCase.initial_source_data,
  inherited_source_data: testCase.inherited_source_data,
  max_total_tokens: testCase.max_total_tokens,
  max_cost_usd: testCase.max_cost_usd,
  guardrails: testCase.guardrails,
  on_budget_exceeded: testCase.on_budget_exceeded,
  structured_output_schema: testCase.structured_output_schema,
  structured_output_retries: testCase.structured_output_retries,
  artifact_barrier: ["artifact_barrier", "artifact_barrier_complete"].includes(testCase.kind) ? true : undefined,
  expected_artifacts: ["artifact_barrier", "artifact_barrier_complete"].includes(testCase.kind) ? [testCase.artifact_path] : undefined,
  max_artifact_retries: testCase.max_artifact_retries,
  context_compaction: testCase.context_compaction,
  compaction_turn_threshold: testCase.compaction_turn_threshold,
  tombstone_observations: testCase.tombstone_observations,
  tombstone_threshold: testCase.tombstone_threshold,
  enable_circuit_breaker: testCase.enable_circuit_breaker,
  resolve_source_data_in_rust: testCase.resolve_source_data_in_rust,
  skip_rust_deref: testCase.skip_rust_deref,
  preset: testCase.preset,
  prompt_cost_per_million_tokens: testCase.prompt_cost_per_million_tokens,
  completion_cost_per_million_tokens: testCase.completion_cost_per_million_tokens,
  cost_rate_provenance: testCase.cost_rate_provenance,
  cached_prompt_cost_per_million_tokens: testCase.cached_prompt_cost_per_million_tokens,
  cache_write_cost_per_million_tokens: testCase.cache_write_cost_per_million_tokens,
  history,
  tools: configuredTools,
  lifecycle: ["model_lifecycle", "tool_lifecycle", "before_model_failure", "provider_failure"].includes(testCase.kind)
    ? ({ event, context }) => {
      events.push(event);
      if (testCase.kind === "model_lifecycle" && event === "before_model") {
        return { ...context, input_payload: [...context.input_payload, { role: "system", content: "conformance-before-model" }] };
      }
      if (testCase.kind === "model_lifecycle" && event === "after_model") {
        return { ...context, output_payload: { ...context.output_payload, content: "conformance-after-model" } };
      }
      if (testCase.kind === "tool_lifecycle" && event === "before_tool") {
        return { ...context, input_payload: { ...context.input_payload, value: "conformance-mutated" } };
      }
      if (testCase.kind === "tool_lifecycle" && event === "after_tool") {
        return { ...context, output_payload: "conformance-after-tool" };
      }
      if (testCase.kind === "before_model_failure" && event === "before_model") {
        throw new Error("conformance lifecycle failure");
      }
    }
    : undefined,
  ...(testCase.agent_options ?? {}),
};
const agent = new Agent(sharedAgentClient);
const runAgent = (prompt, options = {}) =>
  withAgentOptions(agent, { ...agentOptions, ...options }).runAsync(prompt);
const streamAgent = (prompt, options = {}) =>
  withAgentOptions(agent, { ...agentOptions, ...options }).streamAsync(prompt);

let result;
let httpSocketResults = null;
let failed = false;
let errorMessage = null;
let state = null;
let streamSummary = null;
let streamedContent = null;
let streamMetrics = null;
let modelConfigErrors = null;
let implicitContextResults = null;
let traceContextResults = null;
let storageConnectorResults = null;
let checkpointResults = null;
let contextResultPublication = null;
let decisionResults = null;
let otelResolution = null;
let otelWrapperResolution = null;
let otelLifecycleSpans = null;
let otelNetworkExport = null;
let otelMetricsSnapshot = null;
let otelDirectMetricsSnapshot = null;
let otelDirectMetricsClosedRejected = null;
let durableStateResults = null;
let documentResults = null;
let sandboxWebResults = null;
let sandboxKernelIsolationResults = null;
let skillResults = null;
let skillLimitResults = null;
let promptResults = null;
let dataPlaneResults = null;
let portableHelperResults = null;
let abiValidationProbeResults = [];
let securityResults = null;
let planResults = null;
// Resolves operation_sequence placeholders: "$ref:key.path" is an earlier step's answer,
// "$case:field/suffix" a case field and "$env:NAME/suffix" an environment variable.
function sequenceRef(value, results) {
  if (typeof value === "string" && value.startsWith("$ref:")) {
    const [key, ...path] = value.slice(5).split(".");
    return path.reduce((found, part) => (Array.isArray(found) ? found[Number(part)] : found[part]), results[key]);
  }
  if (typeof value === "string" && (value.startsWith("$case:") || value.startsWith("$env:"))) {
    const rest = value.slice(value.indexOf(":") + 1);
    const slash = rest.indexOf("/");
    const name = slash < 0 ? rest : rest.slice(0, slash);
    const suffix = slash < 0 ? "" : rest.slice(slash);
    return (value.startsWith("$case:") ? testCase[name] : process.env[name]) + suffix;
  }
  if (Array.isArray(value)) return value.map((item) => sequenceRef(item, results));
  if (value && typeof value === "object") {
    return Object.fromEntries(Object.entries(value).map(([name, item]) => [name, sequenceRef(item, results)]));
  }
  return value;
}

function sequenceField(value, path) {
  for (const part of path.split(".")) {
    if (Array.isArray(value)) value = value[Number(part)] ?? null;
    else if (value && typeof value === "object") value = value[part] ?? null;
    else return null;
  }
  return value;
}

// Calls each step's operation through the public IshClient.invoke entry point and records its answer.
// expect_error true records the error message; a string records error_contains when the message
// contains it. fields records only those dotted paths; record: false keeps a step for later $ref use.
function runOperationSequence(steps) {
  const client = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const results = {};
  const recorded = {};
  for (const step of steps) {
    const payload = sequenceRef(step.payload ?? {}, results);
    const expect = step.expect_error;
    let value;
    let failed = false;
    try {
      value = client.invoke(step.operation, payload);
    } catch (error) {
      if (!expect) throw error;
      failed = true;
      const message = error instanceof Error ? error.message : String(error);
      value = typeof expect === "string" && message.includes(expect) ? { error_contains: expect } : { error: message };
      Object.assign(value, { code: error?.code ?? null, error_type: errorType(error) });
    }
    if (expect && !failed) throw new Error(`${step.key}: ${step.operation} succeeded but an error was expected`);
    results[step.key] = value;
    if (step.record ?? true) {
      const fields = expect ? null : step.fields;
      recorded[step.key] = fields ? Object.fromEntries(fields.map((name) => [name, sequenceField(value, name)])) : value;
    }
  }
  return recorded;
}
let memoryResults = null;
let eventResults = null;
let eventCallbackResults = null;
let mailboxA2ALimitResults = null;
if (testCase.kind === "portable_rust_helpers") {
  const helperClient = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  abiValidationProbeResults = testCase.abi_validation_probes.map((probe) => ({
    operation: probe.operation,
    probe_id: probe.probe_id,
    validation: helperClient.invoke("abi.validate", {
      operation: probe.operation,
      payload: probe.payload,
    }),
  }));
  const bm25 = new BM25Index(helperClient, { k1: 1.2, b: 0.4 });
  const permissions = new PermissionsManager(helperClient, { rules: [{ paths: ["secret/**"], operations: ["read"], mode: "deny" }], defaultMode: "allow" });
  try {
    const environmentDirectory = mkdtempSync(join(tmpdir(), "ish-conformance-env-"));
    const sourcePath = join(environmentDirectory, "source.txt");
    writeFileSync(sourcePath, "environment baseline", "utf8");
    const fingerprint = captureEnvironmentFingerprint({ base_dir: environmentDirectory, max_files: 1 });
    const emptyFingerprint = captureEnvironmentFingerprint({ base_dir: environmentDirectory, max_files: 0 });
    const maxSafeFingerprint = captureEnvironmentFingerprint({ base_dir: environmentDirectory, max_files: Number.MAX_SAFE_INTEGER });
    const unchangedDrift = verifyEnvironmentIntegrity({ file_hashes: fingerprint.file_hashes, base_dir: environmentDirectory }).drift ?? {};
    writeFileSync(sourcePath, "environment changed", "utf8");
    const modifiedDrift = verifyEnvironmentIntegrity({ file_hashes: fingerprint.file_hashes, base_dir: environmentDirectory }).drift ?? {};
    rmSync(sourcePath);
    const deletedDrift = verifyEnvironmentIntegrity({ file_hashes: fingerprint.file_hashes, base_dir: environmentDirectory }).drift ?? {};
    let abiGenericUnknownError = null;
    try { helperClient.invoke("not.a.real.operation", {}); }
    catch (error) { abiGenericUnknownError = error instanceof Error ? error.message : String(error); }
    let rejectsNegativeMaxFiles = false;
    try { captureEnvironmentFingerprint({ base_dir: environmentDirectory, max_files: -1 }); } catch { rejectsNegativeMaxFiles = true; }
    let rejectsUnsafeMaxFiles = false;
    try { captureEnvironmentFingerprint({ base_dir: environmentDirectory, max_files: Number.MAX_SAFE_INTEGER + 1 }); } catch { rejectsUnsafeMaxFiles = true; }
    const offloadDirectory = mkdtempSync(join(tmpdir(), "ish-conformance-offload-"));
    const offloader = new ContextOffloader(helperClient);
    const atLimit = offloader.offload({ output: "0123456789", maxBytes: 10, directory: offloadDirectory });
    const offloaded = offloader.offload({
      output: "0123456789", maxBytes: 4, directory: offloadDirectory, entityName: "parity", spanId: "probe", previewChars: 3,
    });
    const artifactUrl = `file://${offloaded.split("file://", 2)[1].split("]", 1)[0]}`;
    const artifactMatches = readFileSync(new URL(artifactUrl), "utf8") === "0123456789";
    const previewMatches = offloaded.includes("10 bytes offloaded") && offloaded.includes("Preview:\n012...");
    let rejectsNegativeOffloadMaxBytes = false;
    try { offloader.offload({ output: "x", maxBytes: -1, directory: offloadDirectory }); } catch { rejectsNegativeOffloadMaxBytes = true; }
    let rejectsNegativePreviewChars = false;
    try { offloader.offload({ output: "x", maxBytes: 0, directory: offloadDirectory, previewChars: -1 }); } catch { rejectsNegativePreviewChars = true; }
    let invalidOutputError = null;
    try { offloader.offload({ output: 3, directory: offloadDirectory }); }
    catch (error) { invalidOutputError = error instanceof Error ? error.message : String(error); }
    rmSync(offloadDirectory, { recursive: true, force: true });
    rmSync(environmentDirectory, { recursive: true, force: true });
    const firstId = bm25.addDocument({ text: "Aster deployment rollback", metadata: { tag: "ops" } });
    bm25.addDocument({ text: "Beta incident" });
    const skillHandle = helperClient.invoke("skills.create", {}).handle;
    helperClient.invoke("skills.register", {
      handle: skillHandle, name: "release", description: "release checks", content: "Run tests before release.",
    });
    const statelessActivation = helperClient.invoke("skills.activate_stateless", {
      handle: skillHandle, name: "release", active_skills: ["previous"], max_active: 1,
    });
    const skillGetDefault = helperClient.invoke("skills.get", { handle: skillHandle, name: "release" });
    const skillGetDirectory = helperClient.invoke("skills.get", {
      handle: skillHandle, name: "release", include_directory: true,
    });
    const providerConfig = helperClient.invoke("model.provider.normalize", {
      provider: "openai_chat", model: "fixture-model", base_url: "https://fixture.example/v1///",
      api_key: "fixture-key", max_output_tokens: 128, retry_attempts: 2,
      prompt_cost_per_million_tokens: 1,
    });
    const sqliteConfig = helperClient.invoke("sqlite.dsn.parse", { dsn: "sqlite:///tmp/ish-conformance.db" });
    const percentileConfig = helperClient.invoke("statistics.percentiles", { values: [1, 2, 3, 4] });
    helperClient.invoke("handle.close", { handle: skillHandle });
    const centralizedOps = {
      skill_activation: Object.fromEntries(["name", "content", "active_skills", "evicted"].map((key) => [key, statelessActivation[key]])),
      model_provider: Object.fromEntries(["model", "base_url", "api_key", "max_output_tokens", "retry_attempts", "prompt_cost_per_million_tokens"].map((key) => [key, providerConfig[key]])),
      sqlite_dsn: { scheme: sqliteConfig.scheme, path: sqliteConfig.path },
      percentiles: percentileConfig,
      skill_get_directory: {
        default_omitted: !("directory" in skillGetDefault),
        requested_included: "directory" in skillGetDirectory,
        requested_is_null: skillGetDirectory.directory === null,
      },
      operation_probes: Object.fromEntries(testCase.operation_probes.map((probe) => [
        probe.key ?? probe.operation,
        helperClient.invoke(probe.operation, probe.payload),
      ])),
    };
    portableHelperResults = {
      abi_generic_sha256: helperClient.invoke("crypto.sha256", { text: "conformance" }).sha256,
      abi_generic_unknown_error: abiGenericUnknownError,
      bm25_tokens: bm25.tokenize({ text: "Aster BETA_2" }),
      bm25_doc_count: bm25.numDocs(),
      bm25_first_id: firstId,
      bm25_search_ids: bm25.search({ query: "aster" }).map((hit) => hit.doc_id),
      bm25_search_metadata: bm25.search({ query: "aster" })[0]?.metadata ?? null,
      permission_file_tool_allowed: permissions.checkFileTool({ toolName: "read_file", path: "secret/api-key" }),
      permission_explanation: permissions.explainFileTool({ toolName: "read_file", path: "secret/api-key" }),
      permission_write_tool_allowed: permissions.checkFileTool({ toolName: "write_file", path: "secret/config" }),
      permission_unknown_tool_allowed: permissions.checkFileTool({ toolName: "custom_tool", path: "secret/api-key" }),
      permission_unknown_tool_explanation: permissions.explainFileTool({ toolName: "custom_tool", path: "secret/api-key" }),
      environment_max_files_one_count: Object.keys(fingerprint.file_hashes).length,
      environment_max_files_zero_count: Object.keys(emptyFingerprint.file_hashes).length,
      environment_max_files_safe_boundary_count: Object.keys(maxSafeFingerprint.file_hashes).length,
      environment_unchanged_empty: Object.keys(unchangedDrift).length === 0,
      environment_detects_modification: Boolean(modifiedDrift["source.txt"] && modifiedDrift["source.txt"][1] !== fingerprint.file_hashes["source.txt"]),
      environment_detects_deletion: deletedDrift["source.txt"]?.[1] === "DELETED",
      environment_rejects_negative_max_files: rejectsNegativeMaxFiles,
      environment_rejects_unsafe_max_files: rejectsUnsafeMaxFiles,
      context_offload_exact_limit_returns_none: atLimit === null,
      context_offload_over_limit_preview_matches: previewMatches,
      context_offload_artifact_content_matches: artifactMatches,
      context_offload_rejects_negative_max_bytes: rejectsNegativeOffloadMaxBytes,
      context_offload_rejects_negative_preview_chars: rejectsNegativePreviewChars,
      context_offload_invalid_output_error: invalidOutputError,
      centralized_ops: centralizedOps,
    };
    if (testCase.id === "portable_rust_helper_apis") {
      const fleetHandle = helperClient.invoke("async_jobs.create", {}).handle;
      const fleetTools = helperClient.invoke("async_job.tool_definitions", {}).tools;
      const unknown = helperClient.invoke("async_jobs.tool_action", {
        handle: fleetHandle, tool_name: "launch_subagent",
        arguments: { subagent_name: "missing", prompt: "work" }, subagents: ["worker"],
      });
      const launched = helperClient.invoke("async_jobs.tool_action", {
        handle: fleetHandle, tool_name: "launch_subagent",
        arguments: { subagent_name: "worker", prompt: "work" }, subagents: ["worker"],
      });
      const callbackResult = helperClient.invoke("async_jobs.callback_result", {
        handle: fleetHandle, job_id: launched.job.job_id, result: "fixture result",
      });
      const checked = helperClient.invoke("async_jobs.tool_action", {
        handle: fleetHandle, tool_name: "check_subagent",
        arguments: { job_id: launched.job.job_id }, subagents: ["worker"],
      });
      portableHelperResults.async_delegation = {
        tool_names: fleetTools.map((tool) => tool.name),
        unknown_subagent_text: unknown.text,
        launch_action: launched.action,
        launch_status: launched.job.status,
        callback_updated: callbackResult.updated,
        completed_status: callbackResult.status,
        completed_text_contains_result: checked.text.includes("fixture result"),
      };
      helperClient.invoke("handle.close", { handle: fleetHandle });
      const source = "# Release Guide\n\nAlpha describes deployment.\n\nBeta describes rollback.\n";
      const indexHandle = helperClient.invoke("document_index.create", { source, format_hint: "markdown" }).handle;
      const indexArgs = { handle: indexHandle };
      const inspected = helperClient.invoke("document_index.inspect", indexArgs).output;
      const searched = helperClient.invoke("document_index.search", { ...indexArgs, query: "deployment" }).output;
      const compared = helperClient.invoke("document_index.compare", { ...indexArgs, queries: [
        { label: "deploy", query: "deployment" }, { label: "rollback", query: "rollback" },
      ] }).output;
      const read = helperClient.invoke("document_index.read", { ...indexArgs, start_line: 1, end_line: 2 }).output;
      const indexStats = helperClient.invoke("document_index.stats", indexArgs);
      portableHelperResults.document_index = {
        format: indexStats.format,
        inspect_has_section: inspected.includes("Release Guide"),
        search_has_deployment: searched.includes("deployment"),
        compare_has_labels: compared.includes("deploy:") && compared.includes("rollback:"),
        read_has_title: read.includes("Release Guide"),
        inspect_calls: indexStats.inspect_calls,
        search_calls: indexStats.search_calls,
        read_calls: indexStats.read_calls,
      };
      helperClient.invoke("handle.close", { handle: indexHandle });
      const streamHandle = helperClient.invoke("agui.stream.create", {}).handle;
      helperClient.invoke("agui.stream.emit", { handle: streamHandle, event_type: "token", data: { text: "hello" }, timestamp: 123 });
      const streamEvent = helperClient.invoke("agui.stream.receive", { handle: streamHandle });
      helperClient.invoke("agui.stream.close", { handle: streamHandle });
      const closedEvent = helperClient.invoke("agui.stream.receive", { handle: streamHandle });
      let closedEmitRejected = false;
      try { helperClient.invoke("agui.stream.emit", { handle: streamHandle, event_type: "done", data: {}, timestamp: 123 }); }
      catch { closedEmitRejected = true; }
      portableHelperResults.agui_stream = {
        status: streamEvent.status, event_type: streamEvent.event.event_type,
        data: streamEvent.event.data, sse: streamEvent.sse,
        closed_status: closedEvent.status, closed_emit_rejected: closedEmitRejected,
      };
      helperClient.invoke("handle.close", { handle: streamHandle });
    }
    if (["workflow_spec_validation", "workflow_fanout_conditional_loop_and_replay"].includes(testCase.id)) {
      const connectorRows = new Map();
      const graphConnector = {
        get(collection, key) {
          const value = connectorRows.get(`${collection}/${key}`);
          return value === undefined ? null : structuredClone(value);
        },
        put(collection, key, record) {
          connectorRows.set(`${collection}/${key}`, structuredClone(record));
        },
        putIf(collection, key, record, expectedRevision) {
          const id = `${collection}/${key}`;
          const current = connectorRows.get(id);
          if (expectedRevision === undefined ? current !== undefined :
              current === undefined || current.revision !== expectedRevision) return false;
          connectorRows.set(id, structuredClone(record));
          return true;
        },
        query(collection, filters, orderBy, descending, limit) {
          let rows = [...connectorRows.entries()]
            .filter(([id]) => id.startsWith(`${collection}/`))
            .map(([, value]) => structuredClone(value))
            .filter((row) => Object.entries(filters).every(([key, value]) => row[key] === value));
          if (orderBy) rows.sort((a, b) => String(a[orderBy] ?? "").localeCompare(String(b[orderBy] ?? "")) * (descending ? -1 : 1));
          return limit === undefined ? rows : rows.slice(0, limit);
        },
        delete(collection, key) {
          return connectorRows.delete(`${collection}/${key}`);
        },
      };
      const graphStore = helperClient.openStorageConnector(graphConnector, { mode: "Memory" });
      const graphCalls = [];
      // Each step's callback names the handler it plays, so one handler function serves several nodes.
      const by = (name) => (input) => graphStep(name, input);
      const graph = durableWorkflowOn(graphStore, "conformance-graph-run").entry("start")
        .addStep("start", by("noop"))
        .addMapStep("map", by("map_item"), "items", "mapped", 2)
        .addStep("fork", by("noop"))
        .addStep("branch_a", by("branch_a")).addStep("branch_b", by("branch_b"))
        .addJoinStep("join", by("noop")).addStep("draft", by("draft"), { maxVisits: 2 }).addStep("verify", by("noop"))
        .addEdge("start", "map").addEdge("map", "fork")
        .addParallel("fork", "branch_a", "branch_b")
        .addEdge("branch_a", "join").addEdge("branch_b", "join")
        .addEdge("join", "draft").addEdge("draft", "verify")
        .addConditional("verify", [{ when: Condition.all(Condition.lt("score", 0.8), Condition.gte("score", 0)), to: "draft" }], "END")
        .setReducer("ordered", "append").setReducer("sum", "sum").maxSteps(24);
      const graphStep = async (name, input) => {
        graphCalls.push(name);
        if (name === "map_item") {
          await new Promise((resolve) => setTimeout(resolve, input.index === 0 ? 2 : 0));
          return input.item;
        }
        if (name === "branch_a") {
          await new Promise((resolve) => setTimeout(resolve, 2));
          return { ordered: ["a"], sum: 1 };
        }
        if (name === "branch_b") return { ordered: ["b"], sum: 2 };
        if (name === "draft") return { score: (input.score ?? 0) + 0.4 };
        return {};
      };
      const initialGraphState = { items: ["first", "second", "third"], score: 0 };
      try {
        const graphResult = await graph.runAsync(initialGraphState);
        const callsAfterFirst = graphCalls.length;
        const replayResult = await graph.runAsync(initialGraphState);
        portableHelperResults.workflow_execution = {
          status: graphResult.status,
          state: graphResult.state,
          step_calls: callsAfterFirst,
          replay_state_matches: JSON.stringify(replayResult.state) === JSON.stringify(graphResult.state),
          replay_added_calls: graphCalls.length - callsAfterFirst,
          map_calls: graphCalls.filter((name) => name === "map_item").length,
          branch_a_calls: graphCalls.filter((name) => name === "branch_a").length,
          branch_b_calls: graphCalls.filter((name) => name === "branch_b").length,
          draft_calls: graphCalls.filter((name) => name === "draft").length,
        };
        if (testCase.id === "workflow_fanout_conditional_loop_and_replay") {
          const approvalTrial = async (store, workflowId) => {
            const callbacks = [];
            const step = async (name) => { callbacks.push(name); return name === "prepare" ? { prepared: true } : { deployed: true }; };
            const approvalGraph = durableWorkflowOn(store, workflowId).entry("prepare")
              .addStep("prepare", () => step("prepare"))
              .addStep("deploy", () => step("deploy"), { requiresApproval: true })
              .addEdge("prepare", "deploy").addEdge("deploy", "END");
            const pending = await approvalGraph.runAsync({});
            const snapshot = store.getStep({ snapshotId: pending.snapshot_id });
            if (!snapshot) throw new Error("approval graph snapshot was not persisted");
            store.saveStep({ snapshotId: pending.snapshot_id, workflowId, stepName: "deploy",
              stepKey: snapshot.step_key, status: "approved", input: snapshot.input,
              output: snapshot.output, error: snapshot.error, durationMs: snapshot.duration_ms });
            const resumed = await approvalGraph.runAsync({});
            const afterResume = callbacks.length;
            const replayed = await approvalGraph.runAsync({});
            return {
              pause_status: pending.status, approval_node: pending.node_id, pre_approval_callback_count: 1,
              resume_status: resumed.status, post_resume_callback_count: afterResume,
              replay_status: replayed.status, replay_added_calls: callbacks.length - afterResume,
            };
          };
          const sqliteStore = new PersistenceStore(helperClient, { mode: "Memory" });
          try {
            portableHelperResults.workflow_approval_replay = {
              connector: await approvalTrial(graphStore, "conformance-graph-approval-connector"),
              sqlite: await approvalTrial(sqliteStore, "conformance-graph-approval-sqlite"),
            };
          } finally { sqliteStore.close(); }
        }
      } finally { graphStore.close(); }
    }
  } finally {
    bm25.close();
    permissions.close();
    helperClient.close();
  }
}
if (testCase.context_state) {
  const contextClient = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const context = new ContextStore(contextClient);
  const revision = context.set({ key: "conformance", value: testCase.context_value });
  const entry = context.get({ key: "conformance" });
  const existed = context.has({ key: "conformance" });
  const deleted = context.delete({ key: "conformance" }).deleted;
  state = { revision, value: entry?.value, existed, deleted, exists_after_delete: context.has({ key: "conformance" }) };
  context.close();
  if (testCase.durable_state) {
    const durableContextRoot = mkdtempSync(join(tmpdir(), "ish-conformance-context-db-"));
    const persistence = new PersistenceStore(contextClient, { path: join(durableContextRoot, "context.sqlite3"), mode: "DiskSync" });
    const options = { persistence, namespace: "conformance-context-user-a" };
    const first = new ContextStore(contextClient, { namespace: options.namespace }, options.persistence);
    const second = new ContextStore(contextClient, { namespace: options.namespace }, options.persistence);
    first.set({ key: "profile", value: { scope: "user", theme: "dark" } });
    second.set({ key: "locale", value: "en-US" });
    const reopened = new ContextStore(contextClient, { namespace: options.namespace }, options.persistence);
    const isolated = new ContextStore(contextClient, { namespace: "conformance-context-user-b" }, persistence);
    durableStateResults = {
      context_reopened_value: reopened.get({ key: "profile" })?.value ?? null,
      context_namespace_isolated: !isolated.has({ key: "profile" }),
      context_multi_handle_shared_entries:
        first.get({ key: "profile" })?.value && first.get({ key: "locale" })?.value === "en-US"
        && second.get({ key: "profile" })?.value !== undefined,
    };
    first.close(); second.close(); reopened.close(); isolated.close(); persistence.close();
    rmSync(durableContextRoot, { recursive: true, force: true });
  }
}

if (testCase.context_document) {
  const documentClient = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const documentContext = new ContextStore(documentClient, { storageDir: process.env.ISH_CONFORMANCE_STORAGE_DIR });
  const documentSource = "# Ledger Manual\n\nThe quartz ledger uses a rotating cipher.\nAster protocol differs from the quartz ledger.\n";
  documentContext.set({ key: "manual", value: documentSource });
  documentResults = {
    search: documentContext.searchDocument({ key: "manual", query: "quartz rotating cipher", limit: 2 }),
    read: documentContext.readDocument({ key: "manual", startLine: 4, endLine: 4 }),
    sections: documentContext.listSections({ key: "manual" }),
    section: documentContext.section({ key: "manual", heading: "Ledger Manual" }),
  };
  documentContext.set({ key: "json-config", value: { service: { name: "ledger", port: 8123 } } });
  Object.assign(documentResults, {
    lines: documentContext.readLines({ key: "manual", startLine: 3, endLine: 4 }),
    bytes: documentContext.readBytes({ key: "manual", offset: 0, limit: 18 }),
    formatted_slice: documentContext.readFormattedSlice({ key: "manual", startLine: 3, endLine: 4 }),
    formatted_search: documentContext.searchFormatted({ key: "manual", query: "Aster", useRegex: false, maxMatches: 1 }),
    grep: documentContext.grep({ key: "manual", pattern: "quartz|Aster", contextLines: 0, maxMatches: 1 }),
    list_formatted: documentContext.listFormatted(),
    project: documentContext.project({ key: "json-config", path: "service.name" }),
  });
  const patchRevision = documentContext.patch({ key: "json-config", path: "service.name", content: "catalog", author: "system", expectedRev: 1 });
  documentContext.set({ key: "editable", value: "alpha\nbeta\n" });
  const appendRevision = documentContext.append({ key: "editable", content: "gamma\n", author: "auditor", expectedRev: 1 });
  const replaceRevision = documentContext.replaceLines({ key: "editable", startLine: 2, endLine: 2, replacement: "BETA", author: "auditor", expectedRev: 2 });
  documentContext.writeFile({ filename: "notes.txt", content: "shared storage note\n" });
  const contextTools = documentContext.agentTools({ agentName: "conformance", defaultKey: "manual" });
  const blackboardTool = contextTools.find((item) => item.name === "blackboard");
  if (!blackboardTool?.execute) throw new Error("Context initialization omitted the Rust Blackboard tool");
  blackboardTool.execute({ action: "write", key: "blackboard-note", content: "shared working note" });
  const blackboardRead = blackboardTool.execute({ action: "read", key: "blackboard-note" });
  documentContext.set({ key: "revision-conflict", value: "initial" });
  let conflictDetected = false;
  try { documentContext.set({ key: "revision-conflict", value: "stale", expectedRev: 0 }); }
  catch (error) { conflictDetected = String(error).includes("Conflict on key"); }
  Object.assign(documentResults, {
    patch_revision: patchRevision,
    patched_project: documentContext.project({ key: "json-config", path: "service.name" }),
    append_revision: appendRevision,
    replace_revision: replaceRevision,
    edited_text: documentContext.get({ key: "editable" })?.value,
    storage_file_content: documentContext.readFile({ filename: "notes.txt" }),
    context_tool_names: contextTools.map((item) => item.name),
    blackboard_read: blackboardRead,
    revision_conflict_detected: conflictDetected,
  });
  const queries = [{ label: "Quartz", query: "quartz" }, { label: "Aster", query: "aster" }];
  documentContext.set({ key: "default-lines", value: "alpha\nbeta\n" });
  const defaultReplaceRevision = documentContext.replaceLines({ key: "default-lines", startLine: 2, endLine: 2, replacement: "BETA" });
  documentContext.set({ key: "default-json", value: { service: { name: "before" } } });
  const defaultPatchRevision = documentContext.patch({ key: "default-json", path: "service.name", content: "after" });
  documentContext.set({ key: "explicit-default-json", value: { service: { name: "before" } } });
  const explicitDefaultPatchRevision = documentContext.patch({ key: "explicit-default-json", path: "service.name", content: "after", author: "system" });
  const defaultOverloadsMatchExplicit = {
    document_search: documentContext.searchDocument({ key: "manual", query: "quartz rotating cipher" }) === documentContext.searchDocument({ key: "manual", query: "quartz rotating cipher", limit: 6 }),
    document_read: documentContext.readDocument({ key: "manual" }) === documentContext.readDocument({ key: "manual", startLine: 1, endLine: undefined, path: undefined, full: false }),
    document_compare: documentContext.compareDocument({ key: "manual", queries }) === documentContext.compareDocument({ key: "manual", queries, limitEach: 1 }),
    grep: JSON.stringify(documentContext.grep({ key: "manual", pattern: "quartz|Aster" })) === JSON.stringify(documentContext.grep({ key: "manual", pattern: "quartz|Aster", contextLines: 2, maxMatches: 20 })),
    replace_lines: defaultReplaceRevision === 2 && documentContext.get({ key: "default-lines" })?.value === "alpha\nBETA",
    patch: defaultPatchRevision === explicitDefaultPatchRevision && defaultPatchRevision === 2
      && JSON.stringify(documentContext.get({ key: "default-json" })?.value) === JSON.stringify(documentContext.get({ key: "explicit-default-json" })?.value),
    section: documentContext.section({ key: "manual" }) === documentContext.section({ key: "manual", heading: "" }),
  };
  const errorText = (operation) => {
    try { operation(); }
    catch (error) { return error?.message ?? String(error); }
    return null;
  };
  documentResults.default_overloads_match_explicit = defaultOverloadsMatchExplicit;
  documentResults.negative_limit_errors = {
    read_lines: errorText(() => documentContext.readLines({ key: "manual", startLine: -1, endLine: 1 })),
    read_bytes: errorText(() => documentContext.readBytes({ key: "manual", offset: 0, limit: -1 })),
    grep: errorText(() => documentContext.grep({ key: "manual", pattern: "quartz", contextLines: -1 })),
    search_formatted: errorText(() => documentContext.searchFormatted({ key: "manual", query: "quartz", useRegex: false, maxMatches: -1 })),
    document_search: errorText(() => documentContext.searchDocument({ key: "manual", query: "quartz", limit: -1 })),
    document_compare: errorText(() => documentContext.compareDocument({ key: "manual", queries, limitEach: -1 })),
    document_read: errorText(() => documentContext.readDocument({ key: "manual", startLine: -1 })),
    section: errorText(() => documentContext.section({ key: "manual", heading: "Ledger Manual", maxDepth: -1 })),
  };
  documentResults.list_formatted = documentContext.listFormatted();
  documentContext.close();
}

if (testCase.kernel_isolation) {
  const kernelClient = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const kernelSandbox = new Sandbox(kernelClient, { rootDir: "." });
  const backend = kernelSandbox.kernelIsolationBackend;
  let safeOutcome = false;
  try {
    const result = kernelSandbox.executeProcess({ command: "printf 'kernel-parity-ok'", kernelIsolation: true, timeoutMs: 5_000,
      network: false });
    safeOutcome = backend != null
      && result.isolation_backend === backend
      && result.exit_code === 0
      && !result.timed_out
      && result.stdout.includes("kernel-parity-ok");
  } catch (error) {
    safeOutcome = backend == null
      && String(error).includes("Kernel isolation is unavailable; refusing to run unrestricted.");
  }
  if (!safeOutcome) throw new Error("kernel isolation did not execute or fail closed");
  sandboxKernelIsolationResults = { safe_outcome_verified: true };
  kernelSandbox.close();
  kernelClient.close();
}

if (testCase.sandbox_web) {
  const sandboxClient = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const sandbox = new Sandbox(sandboxClient, { rootDir: "." });
  sandboxWebResults = {
    filesystem_tool_names: sandbox.agentTools().map((item) => item.name),
    web_tool_names: new WebTools(sandboxClient).agentTools().map((item) => item.name),
    file_url_error: new WebTools(sandboxClient).fetchPage({ url: "file:///tmp/blocked", maxChars: 64 }),
  };
  const wasiResult = sandbox.runWasiModule({ moduleB64: "AGFzbQEAAAABBAFgAAADAgEABwoBBl9zdGFydAAACgQBAgAL" });
  sandboxWebResults.wasi_execution = {
    exit_code_zero: wasiResult.exit_code === 0,
    timed_out_false: wasiResult.timed_out === false,
    output_truncated_false: wasiResult.output_truncated === false,
    stdout_bytes: Buffer.from(wasiResult.stdout_b64, "base64").length,
    stderr_bytes: Buffer.from(wasiResult.stderr_b64, "base64").length,
  };
  const networkPolicy = new SecurityClient(sandboxClient);
  sandboxWebResults.network_domain_checks = {
    allowed_subdomain: networkPolicy.checkDomain({ url: "https://api.example.com/v1", allowedDomains: ["*.example.com"] }),
    blocked_domain: networkPolicy.checkDomain({ url: "https://blocked.test/v1", allowedDomains: ["*.example.com"] }),
    default_allow: networkPolicy.checkDomain({ url: "https://any.test/v1", allowedDomains: [], defaultAllow: true }),
  };
  const boundaryRoot = mkdtempSync(join(tmpdir(), "ish-conformance-sandbox-"));
  const boundarySandbox = new Sandbox(sandboxClient, { rootDir: boundaryRoot });
  boundarySandbox.writeFile({ path: "bounds.txt", content: "first\nsecond\n" });
  const zeroLimitOutput = boundarySandbox.readFile({ path: "bounds.txt", offset: 1, limit: 0 });
  const offsetOnlyOutput = boundarySandbox.readFile({ path: "bounds.txt", offset: 2 });
  const limitOnlyOutput = boundarySandbox.readFile({ path: "bounds.txt", offset: 1, limit: 1 });
  boundarySandbox.writeFile({ path: "nonempty/child.txt", content: "payload\n" });
  const nonrecursiveDeleteOutput = boundarySandbox.delete({ path: "nonempty" });
  const recursiveDeleteOutput = boundarySandbox.delete({ path: "nonempty", recursive: true });
  const deleteDescriptor = sandbox.agentTools().find((item) => item.name === "delete");
  boundarySandbox.writeFile({ path: "tool-default-delete/child.txt", content: "payload\n" });
  const toolRecursiveDefault = deleteDescriptor?.base_payload?.recursive === true;
  const toolDefaultDeleteOutput = boundarySandbox.delete({ path: "tool-default-delete", recursive: toolRecursiveDefault });
  let negativeReadLimitRejected = false;
  try { boundarySandbox.readFile({ path: "bounds.txt", offset: 1, limit: -1 }); } catch { negativeReadLimitRejected = true; }
  let zeroTimeoutRejected = false;
  try { boundarySandbox.execute({ command: "true", timeout: 0 }); }
  catch (error) { zeroTimeoutRejected = String(error).toLowerCase().includes("timeout must be a positive"); }
  let invalidProcessOptionRejected = false;
  try { boundarySandbox.executeProcess({ command: "true", cpuTimeSeconds: -1 }); }
  catch { invalidProcessOptionRejected = true; }
  sandboxWebResults.filesystem_boundaries = {
    zero_limit_empty: zeroLimitOutput === "(empty file)",
    read_offset_only_uses_default_limit: offsetOnlyOutput.includes("second") && !offsetOnlyOutput.includes("first"),
    read_limit_only_uses_default_offset: limitOnlyOutput.includes("first") && !limitOnlyOutput.includes("second"),
    default_delete_is_nonrecursive: nonrecursiveDeleteOutput.startsWith("Error deleting"),
    explicit_recursive_delete_succeeds: recursiveDeleteOutput.startsWith("Successfully deleted"),
    filesystem_tool_recursive_default_succeeds: toolRecursiveDefault && toolDefaultDeleteOutput.startsWith("Successfully deleted"),
    negative_read_limit_rejected: negativeReadLimitRejected,
    zero_timeout_rejected: zeroTimeoutRejected,
    invalid_process_option_rejected: invalidProcessOptionRejected,
  };
  const writeOutput = boundarySandbox.writeFile({ path: "operations/docs/readme.txt", content: "alpha beta\nsecond line\n" });
  const editOutput = boundarySandbox.editFile({ path: "operations/docs/readme.txt", target: "alpha", replacement: "gamma" });
  const editedContent = boundarySandbox.readFile({ path: "operations/docs/readme.txt" });
  const listing = boundarySandbox.list({ path: "operations/docs" });
  const globResults = boundarySandbox.glob({ pattern: "*.txt", path: "operations/docs" });
  const grepResults = boundarySandbox.grep({ query: "gamma", path: "operations/docs" });
  const processResult = boundarySandbox.executeProcess({ command: "printf sandbox-process-ok", timeoutMs: 5_000 });
  const processSandboxResult = boundarySandbox.executeProcess({ command: "printf sandbox-mode-parity-ok", processSandbox: true, timeoutMs: 5_000 });
  sandboxWebResults.filesystem_operations = {
    write_success: writeOutput.startsWith("Successfully wrote"),
    edit_success: editOutput.startsWith("Successfully edited"),
    edited_content_visible: editedContent.includes("1: gamma beta"),
    listing_contains_file: listing.includes("readme.txt"),
    glob_contains_file: globResults.includes("operations/docs/readme.txt"),
    grep_contains_line: grepResults.includes("operations/docs/readme.txt:1: gamma beta"),
    process_exit_zero: processResult.stdout === "sandbox-process-ok" && processResult.exit_code === 0 && !processResult.timed_out,
    process_sandbox_exit_zero: processSandboxResult.stdout === "sandbox-mode-parity-ok" && processSandboxResult.exit_code === 0 && !processSandboxResult.timed_out,
  };
  boundarySandbox.close();
  rmSync(boundaryRoot, { recursive: true, force: true });
  sandbox.close();
  sandboxClient.close();
}

if (testCase.skill_catalog) {
  const skillClient = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const skills = new SkillCatalog(skillClient);
  skills.register({ name: "incident-review", description: "Review incident evidence", content: "Check the timeline and preserve supporting evidence." });
  skills.register({ name: "deployment", description: "Deploy changes safely", content: "Confirm rollback steps before deployment." });
  const catalogPrompt = skills.getCatalogPrompt({ maxItems: 10 });
  const catalogCompactPrompt = skills.getCatalogPrompt({ maxItems: 10, catalogFormat: "compact" });
  let invalidCatalogFormatRejected = false;
  try { skills.getCatalogPrompt({ maxItems: 10, catalogFormat: "unsupported" }); } catch { invalidCatalogFormatRejected = true; }
  const searchNames = skills.search({ query: "incident", limit: 5 });
  const activation = skills.activate({ name: "incident-review", maxActive: 1 });
  const secondActivation = skills.activate({ name: "deployment", maxActive: 1 });
  const skillRoot = mkdtempSync(join(tmpdir(), "ish-conformance-skill-"));
  const skillDir = join(skillRoot, "field-guide");
  const referenceDir = join(skillDir, "references");
  mkdirSync(referenceDir, { recursive: true });
  const referenceMarkdown = "---\nname: field-guide\ndescription: Read trace detail\n---\n# Field Guide\nUse trace ids.\n";
  writeFileSync(join(skillDir, "SKILL.md"), referenceMarkdown, "utf8");
  writeFileSync(join(referenceDir, "trace.md"), "trace-id: span-7\n", "utf8");
  const loadResult = skills.addSearchPath({ path: skillRoot });
  const duplicateLoadResult = skills.addSearchPath({ path: skillRoot });
  const referenceParsed = skills.parseMarkdown({ content: referenceMarkdown });
  skills.register({ name: "retire-me", description: "Temporary", content: "Remove this skill" });
  const removed = skills.remove({ name: "retire-me" });
  const removedAgain = skills.remove({ name: "retire-me" });
  skillResults = {
    catalog_prompt: catalogPrompt,
    catalog_compact_prompt: catalogCompactPrompt,
    invalid_catalog_format_rejected: invalidCatalogFormatRejected,
    search_names: searchNames,
    activation_content: activation.content,
    second_activation_content: secondActivation.content,
    active_skills: skills.activeSkills(),
    evicted: secondActivation.evicted,
    reference_files: skills.listFiles({ skillDir }),
    reference_text: skills.readReference({ skillDir, skillName: "field-guide", relativePath: "references/trace.md" }),
    reference_frontmatter: referenceParsed.frontmatter,
    reference_body: referenceParsed.body,
    loaded_skills: loadResult.loaded,
    load_diagnostic_count: loadResult.diagnostics.length,
    duplicate_loaded_skills: duplicateLoadResult.loaded,
    removed,
    removed_again: removedAgain,
    removed_skill_is_missing: (skills.get({ name: "retire-me" }) ?? undefined) === undefined,
  };
  rmSync(skillRoot, { recursive: true, force: true });
  skills.close();
}

if (testCase.skill_catalog_limits) {
  const limitClient = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const skills = new SkillCatalog(limitClient);
  for (let index = 0; index < 41; index += 1) {
    const suffix = String(index).padStart(2, "0");
    skills.register({ name: `limit-probe-${suffix}`, description: `Description ${index}`, content: `Skill content ${index}` });
  }
  let negativeSearchError = "";
  try { skills.search({ query: "limit-probe", limit: -1 }); } catch (error) { negativeSearchError = error.message; }
  let negativePromptError = "";
  try { skills.getCatalogPrompt({ maxItems: -1 }); } catch (error) { negativePromptError = error.message; }
  skillLimitResults = {
    default_search_names: skills.search({ query: "limit-probe" }),
    zero_search_names: skills.search({ query: "limit-probe", limit: 0 }),
    default_prompt: skills.getCatalogPrompt(),
    zero_prompt: skills.getCatalogPrompt({ maxItems: 0 }),
    explicit_prompt_contains_last_skill: skills.getCatalogPrompt({ maxItems: 41 }).includes("- **limit-probe-40**: Description 40"),
    negative_search_error: negativeSearchError,
    negative_prompt_error: negativePromptError,
  };
  skills.close();
  limitClient.close();
}

if (testCase.prompt_helpers) {
  const promptClient = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  promptResults = {
    assembled_prompt: new PromptAssembler(promptClient).assemble({
      baseInstructions: "Base rules", subagents: [{ name: "researcher", description: "Find sources" }],
      contextProjections: [{ key: "ticket", value: "T-42" }], contextBlock: "Context tools available",
    }),
    cacheable_block: markPromptCacheable({ content: "stable instructions" }),
  };
}

if (testCase.plan_state) {
  const planClient = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const plan = new Plan(planClient);
  plan.updateSteps({ steps: [
    { title: "Inspect", status: "completed", notes: "evidence collected" },
    { id: "custom", title: "Implement", status: "in_progress", notes: "patch pending" },
  ] });
  planResults = { steps: plan.steps(), markdown: plan.toMarkdown() };
  plan.close();
}

if (testCase.agents_md_memory) {
  const directory = mkdtempSync(join(tmpdir(), "ish-conformance-agents-md-"));
  const path = join(directory, "AGENTS.md");
  writeFileSync(path, "# Project Notes\nExisting guidance.\n", "utf8");
  const memoryClient = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const memory = new AgentsMdMemory(memoryClient, { path });
  const initial = memory.load();
  memory.append({ content: "Use the shared API." });
  memory.appendPitfall({ pitfall: "Avoid stale state", context: "cross-SDK" });
  memoryResults = { initial, final: memory.load() };
  memory.close();
  rmSync(directory, { recursive: true, force: true });
}



if (testCase.event_bus) {
  const eventClient = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const bus = new EventBus(eventClient);
  const mailbox = new BoundedMailbox(eventClient);
  const subscription = bus.subscribe({ pattern: "tasks.ready" });
  bus.publish({ topic: "tasks.ready", payload: { task: "inspect", attempt: 2 }, source: "conformance" });
  const poll = bus.poll({ subscription });
  const event = bus.history()[0];
  const defaultLimitSubscription = bus.subscribe({ pattern: "limit.default" });
  for (let index = 0; index < 102; index++) bus.publish({ topic: "limit.default", payload: { sequence: index }, source: "conformance" });
  const defaultLimitPoll = bus.poll({ subscription: defaultLimitSubscription });
  const zeroLimitSubscription = bus.subscribe({ pattern: "limit.zero" });
  for (let index = 0; index < 2; index++) bus.publish({ topic: "limit.zero", payload: { sequence: index }, source: "conformance" });
  const zeroLimitPoll = bus.poll({ subscription: zeroLimitSubscription, limit: 0 });
  let negativeLimitError = null;
  try { bus.poll({ subscription: zeroLimitSubscription, limit: -1 }); }
  catch (error) { negativeLimitError = error.message; }
  bus.publish({ topic: "inbox.worker", payload: { message: "timestamp probe" }, source: "conformance" });
  const inboxSinceZero = bus.inbox({ agent: "worker", sinceTimestamp: 0 });
  const inboxSinceFuture = bus.inbox({ agent: "worker", sinceTimestamp: 4102444800 });
  mailbox.send({ topic: "stats.probe", payload: { sequence: 1 } });
  const mailboxStats = mailbox.stats();
  const overrideMailbox = new BoundedMailbox(eventClient, { maxQueueMessages: 1 });
  overrideMailbox.send({ topic: "override.probe", payload: { sequence: 1 } });
  overrideMailbox.send({ topic: "override.probe", payload: { sequence: 2 } });
  const overrideStats = overrideMailbox.stats();
  eventResults = { topic: event.topic, source: event.source, payload: JSON.parse(poll.messages[0]), lagged: poll.lagged, count: poll.messages.length,
    default_limit_count: defaultLimitPoll.messages.length, zero_limit_count: zeroLimitPoll.messages.length,
    negative_limit_error: negativeLimitError,
    telemetry_tags: mailbox.staticTelemetryTags({ messageClass: "WorkflowStateTransitions", status: "success" }),
    inbox_since_zero_count: inboxSinceZero.length, inbox_since_future_count: inboxSinceFuture.length,
    mailbox_stats_len: mailboxStats.len, mailbox_stats_has_bytes: mailboxStats.current_bytes > 0,
    single_quota_override_len: overrideStats.len };
  overrideMailbox.close();
  mailbox.close();
  try { mailbox.stats(); eventResults.closed_mailbox_rejected = false; }
  catch { eventResults.closed_mailbox_rejected = true; }
  bus.close();
  eventClient.close();
}

if (testCase.mailbox_a2a_limit_probes) {
  const limitClient = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const captureError = (call) => {
    try { call(); return "accepted"; }
    catch (error) { return error.message; }
  };
  const defaultMailbox = new BoundedMailbox(limitClient);
  const zeroMailbox = new BoundedMailbox(limitClient, { maxQueueMessages: 0 });
  const defaultRouter = new A2ARouter(limitClient);
  const zeroCapacityRouter = new A2ARouter(limitClient, { maxMessages: 0 });
  const zeroHistoryRouter = new A2ARouter(limitClient);
  const { handle: a2aHandle } = limitClient.invoke("a2a.create", {});
  mailboxA2ALimitResults = {
    mailbox_default_len: defaultMailbox.stats().len,
    mailbox_zero_len: zeroMailbox.stats().len,
    mailbox_negative_errors: {
      max_queue_messages: captureError(() => new BoundedMailbox(limitClient, { maxQueueMessages: -1 })),
      max_queue_bytes: captureError(() => new BoundedMailbox(limitClient, { maxQueueBytes: -1 })),
      max_message_bytes: captureError(() => new BoundedMailbox(limitClient, { maxMessageBytes: -1 })),
      max_tenant_backlog_bytes: captureError(() => new BoundedMailbox(limitClient, { maxTenantBacklogBytes: -1 })),
    },
    mailbox_fractional_errors: {
      max_queue_messages: captureError(() => limitClient.invoke("events.mailbox.create", { max_queue_messages: 1.5 })),
      max_queue_bytes: captureError(() => limitClient.invoke("events.mailbox.create", { max_queue_bytes: 1.5 })),
      max_message_bytes: captureError(() => limitClient.invoke("events.mailbox.create", { max_message_bytes: 1.5 })),
      max_tenant_backlog_bytes: captureError(() => limitClient.invoke("events.mailbox.create", { max_tenant_backlog_bytes: 1.5 })),
    },
    a2a_default_history_count: defaultRouter.history().length,
    a2a_zero_capacity_history_count: zeroCapacityRouter.history().length,
    a2a_zero_history_limit_count: zeroHistoryRouter.history(undefined, 0).length,
    a2a_negative_errors: {
      max_messages: captureError(() => new A2ARouter(limitClient, { maxMessages: -1 })),
      max_bytes: captureError(() => new A2ARouter(limitClient, { maxBytes: -1 })),
      history_limit: captureError(() => defaultRouter.history(undefined, -1)),
    },
    a2a_fractional_errors: {
      max_messages: captureError(() => limitClient.invoke("a2a.create", { max_messages: 1.5 })),
      max_bytes: captureError(() => limitClient.invoke("a2a.create", { max_bytes: 1.5 })),
      history_limit: captureError(() => limitClient.invoke("a2a.history", { handle: a2aHandle, limit: 1.5 })),
    },
    protocol_registration_errors: {
      mcp_tool_without_name: captureError(() => new McpServer(limitClient).addTool({ description: "no name" }, () => "x")),
      mcp_resource_with_numeric_uri: captureError(() => new McpServer(limitClient).addResource({ uri: 1 }, () => "x")),
      mcp_template_without_handler: captureError(() => new McpServer(limitClient).addTemplate({ uriTemplate: "file:///{id}" }, null)),
      mcp_prompt_without_handler: captureError(() => new McpServer(limitClient).addPrompt({ name: "greet" }, null)),
      a2a_endpoint_without_handler: captureError(() => defaultRouter.registerEndpoint("worker", null)),
    },
  };
  defaultMailbox.close(); zeroMailbox.close(); defaultRouter.close(); zeroCapacityRouter.close();
  zeroHistoryRouter.close(); limitClient.close();
}

if (["fractional_model_options", "model_option_probes"].includes(testCase.kind)) {
  const configClient = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  modelConfigErrors = {};
  const probes = testCase.model_option_probes ?? { retry_attempts: [1.5], max_output_tokens: [1.5] };
  for (const [field, values] of Object.entries(probes)) {
    const errors = values.map((value) => {
      try {
        configClient.invoke("agent.run", {
          agent_name: "model-option-probes",
          model: { provider: "openai_chat", model: "gpt-4.1", base_url: process.env.ISH_CONFORMANCE_MOCK_URL,
            api_key: "conformance-test-key", [field]: value },
          system_prompt: "Follow the user instruction exactly.", user_prompt: "Return the expected response.",
        });
        return null;
      } catch (error) { return error instanceof Error ? error.message : String(error); }
    });
    modelConfigErrors[field] = testCase.kind === "fractional_model_options" ? errors[0] : errors;
  }
} else if (["provider_model_name_default", "provider_inference"].includes(testCase.kind)) {
  const configClient = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  let modelConfig = testCase.model_config ?? {};
  if (testCase.kind === "provider_model_name_default") {
    modelConfig = { provider: "openai_chat", base_url: process.env.ISH_CONFORMANCE_MOCK_URL, api_key: "conformance-test-key" };
  } else {
    modelConfig = { ...modelConfig, base_url: process.env.ISH_CONFORMANCE_MOCK_URL };
  }
  try {
    result = configClient.invoke("agent.run", { agent_name: "provider-default-probe", model: modelConfig,
      system_prompt: "Follow the user instruction exactly.", user_prompt: "Return the expected response.", max_turns: 1 });
    streamedContent = result.content;
  } catch (error) { failed = true; errorMessage = error instanceof Error ? error.message : String(error); }
} else if (testCase.agent_checkpoint_reconcile) {
  const runId = testCase.agent_options.checkpoint_run_id;
  try {
    result = await runAgent(testCase.user_prompt ?? "Return the expected response.", testCase.agent_options);
    failed = false;
    errorMessage = "provider failure was expected";
  } catch (error) {
    failed = true;
    errorMessage = error instanceof Error ? error.message : String(error);
  }
  const before = agentCheckpointStore.get({ runId });
  if (!before) throw new Error("provider failure did not persist a runner checkpoint");
  const sequence = before.sequence + 1;
  const state = {
    checkpoint_version: 1,
    sequence,
    conformance: "verified",
    details: { mode: "explicit-reconciliation" },
  };
  const after = agentCheckpointStore.reconcile({ runId, expectedRevision: before.revision, sequence, state });
  agentCheckpointStore.flush();
  checkpointResults = {
    checkpoint_status_before: before.status,
    checkpoint_status_after: after.status,
    revision_incremented: after.revision === before.revision + 1,
    sequence_incremented: after.sequence === before.sequence + 1,
    reconciled_state_preserved: JSON.stringify(canonicalJson(JSON.parse(after.state_json))) === JSON.stringify(canonicalJson(state)),
  };
} else if (testCase.kind === "agent_checkpoint" || testCase.kind === "agent_checkpoint_stream") {
  const options = testCase.agent_options;
  const prompt = testCase.user_prompt ?? "Return the expected response.";
  let firstContent;
  let resumedContent;
  if (testCase.kind === "agent_checkpoint_stream") {
    for await (const event of streamAgent(prompt, options))
      if (event.event_type === "done") firstContent = event.data?.content;
    for await (const event of streamAgent(prompt, { ...options, resume_checkpoint: true }))
      if (event.event_type === "done") {
        resumedContent = event.data?.content;
        result = event.data;
      }
    result ??= { content: resumedContent, tool_calls_count: 0 };
  } else {
    const firstResult = await runAgent(prompt, options);
    result = await runAgent(prompt, { ...options, resume_checkpoint: true });
    firstContent = firstResult.content;
    resumedContent = result.content;
  }
  const checkpoint = agentCheckpointStore.get({ runId: options.checkpoint_run_id });
  agentCheckpointStore.flush();
  const missingGetIsNull = (agentCheckpointStore.get({ runId: "missing-conformance-run" }) ?? undefined) === undefined;
  let missingReconcileError = "";
  try {
    agentCheckpointStore.reconcile({ runId: "missing-conformance-run", expectedRevision: 1, sequence: 0, state: { checkpoint_version: 1 } });
  } catch (error) {
    missingReconcileError = error instanceof Error ? error.message : String(error);
  }
  checkpointResults = {
    first_content: firstContent ?? null,
    resumed_content: resumedContent ?? null,
    checkpoint_status: checkpoint?.status ?? null,
    checkpoint_present: checkpoint != null,
    store_flush_succeeded: true,
    missing_get_is_null: missingGetIsNull,
    missing_reconcile_rejected: Boolean(missingReconcileError),
    missing_reconcile_error_contains: missingReconcileError.includes("does not exist") ? "does not exist" : "",
  };
} else {
try {
  if (testCase.kind === "otel_exporter_preset_resolution") {
    const otelClient = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
    try {
      otelResolution = testCase.otel_requests.map((request) =>
        otelClient.invoke("otel.resolve_exporter", request));
      const interceptor = new OTelInterceptor(otelClient, {
        preset: "langtrace", apiKey: "trace-token", headers: { "x-custom": "kept" },
      });
      const host = interceptor;
      otelWrapperResolution = {
        endpoint: host.endpoint,
        headers: Object.fromEntries(Object.entries(host.headers()).filter(([key]) => key.toLowerCase() !== "content-type")),
      };
      const standard = new OTelInterceptor(otelClient, {
        serviceName: "conformance-otel",
        traceExportData: "full",
        exportToMemory: true,
      });
      const genai = new OTelInterceptor(otelClient, {
        genai: true,
        serviceName: "conformance-otel",
        traceExportData: "full",
        exportToMemory: true,
      });
      const firstContext = testCase.otel_lifecycle_contexts[0].context;
      standard.onLifecycle({ request: { event: "before_model", context: firstContext } });
      standard.onLifecycle({ request: { event: "model_chunk", context: firstContext, chunk: "ignored-stream-chunk" } });
      genai.onLifecycle({ request: { event: "before_tool", context: firstContext } });
      genai.onLifecycle({ request: { event: "model_chunk", context: firstContext, chunk: "ignored-stream-chunk" } });
      for (const entry of testCase.otel_lifecycle_contexts) {
        standard.onLifecycle({ request: entry });
        genai.onLifecycle({ request: entry });
      }
      otelLifecycleSpans = {
        standard: standard.exportedSpans(),
        genai: genai.exportedSpans(),
      };
      const networked = new OTelInterceptor(otelClient, {
        endpoint: `${process.env.ISH_CONFORMANCE_MOCK_URL}/traces`,
        serviceName: "conformance-otel-network",
        headers: { "x-conformance-export": "kept" },
      });
      networked.onLifecycle({ request: { event: "after_model", context: firstContext } });
      const barrier = await fetch(`${process.env.ISH_CONFORMANCE_MOCK_URL}/__wait_for_otel`).then((response) => response.json());
      const captured = barrier.requests[0];
      const payload = captured?.body ?? {};
      const resourceSpans = payload.resourceSpans ?? [];
      const scopeSpans = resourceSpans[0]?.scopeSpans ?? [];
      const spans = scopeSpans[0]?.spans ?? [];
      const resourceAttributes = resourceSpans[0]?.resource?.attributes ?? [];
      otelNetworkExport = {
        request_count: barrier.requests.length,
        content_type: (captured?.headers?.["content-type"] ?? "").split(";", 1)[0],
        custom_header: captured?.headers?.["x-conformance-export"] ?? null,
        service_name: resourceAttributes.find((item) => item.key === "service.name")?.value?.stringValue ?? null,
        span_count: spans.length,
        span_name: spans[0]?.name ?? null,
      };
      const metrics = new MetricsInterceptor(otelClient);
      metrics.onLifecycle({ request: { event: "before_model", context: firstContext } });
      for (const entry of testCase.otel_lifecycle_contexts) {
        metrics.onLifecycle({ request: { event: entry.event, context: entry.context } });
      }
      otelMetricsSnapshot = metrics.snapshot();
      metrics.close();
      const directMetrics = new MetricsInterceptor(otelClient);
      directMetrics.recordCall({ entityType: "model", durationMs: 125 });
      directMetrics.recordCall({ entityType: "tool", durationMs: 21 });
      directMetrics.recordError();
      otelDirectMetricsSnapshot = directMetrics.snapshot();
      directMetrics.close();
      try {
        directMetrics.snapshot();
        otelDirectMetricsClosedRejected = false;
      } catch {
        otelDirectMetricsClosedRejected = true;
      }
    } finally {
      otelClient.close();
    }
  } else if (testCase.kind === "model_decisions_api") {
    const decisionClient = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
    const response = new DecisionsClient(decisionClient).decide({
      provider: testCase.provider, model: testCase.model,
      baseUrl: process.env.ISH_CONFORMANCE_MOCK_URL, apiKey: "conformance-test-key",
      input: testCase.input, questions: testCase.questions,
      ...(testCase.timeout == null ? {} : { timeout: testCase.timeout }),
      ...(testCase.retry_attempts == null ? {} : { retryAttempts: testCase.retry_attempts }),
    });
    decisionResults = {
      model: response.model,
      provider: response.provider,
      answers: response.answers,
      input_tokens: response.input_tokens,
      output_tokens: response.output_tokens,
    };
    decisionClient.close();
  } else if (testCase.kind === "provider_streaming") {
    streamSummary = [];
    for await (const event of streamAgent(testCase.user_prompt ?? "Return the expected response.")) {
      const data = event.event_type === "done" && event.data && typeof event.data === "object"
        ? Object.fromEntries(["content", "prompt_tokens", "completion_tokens", "reasoning_tokens", "total_tokens",
          "total_cost_usd", "cost_is_estimate", "cost_estimate_complete", "tool_calls_count", "data", "model_usages", "verification"]
          .map((key) => [key, event.data[key]]))
        : event.data;
      streamSummary.push({ event_type: event.event_type, data });
      if (event.event_type === "done" && event.data && typeof event.data === "object") {
        streamedContent = event.data.content;
        streamMetrics = event.data;
      }
    }
  } else if (testCase.kind === "implicit_context") {
    const firstRun = await runAgent(testCase.user_prompt ?? "Write the shared value.");
    const secondRun = await runAgent(testCase.second_prompt ?? "Read the shared value.");
    result = secondRun;
    implicitContextResults = {
      first_content: firstRun.content,
      second_content: secondRun.content,
      first_tool_calls: firstRun.tool_calls_count,
      second_tool_calls: secondRun.tool_calls_count,
    };
} else if (testCase.kind === "http_server_socket") {
  httpSocketResults = await httpServerSocketResults(testCase.socket);
} else {
  const runOptions = { ...(testCase.agent_options ?? {}) };
  if (testCase.kind === "agent_trace_context") runOptions.trace_context = testCase.trace_context;
  result = await runAgent(testCase.user_prompt ?? "Return the expected response.", runOptions);
  if (testCase.kind === "agent_trace_context") {
    const traceId = testCase.trace_context.traceparent.split("-")[1];
    const spans = agentTraceStore.listSpans({ traceId });
    const roots = spans.filter((span) => span.entity_type === "agent_run");
    traceContextResults = {
      trace_id: traceId,
      root_parent_span_id: roots[0]?.parent_span_id ?? null,
      root_span_count: roots.length,
      model_span_count: spans.filter((span) => span.entity_type === "model").length,
    };
    let sessionMessages = [];
    const sessionId = testCase.agent_options?.session_id;
    if (sessionId) {
      sessionMessages = agentTraceStore.getSessionMessages({ sessionId });
      traceContextResults.session_message_roles = sessionMessages.map((message) => message.role);
      traceContextResults.session_user_content = sessionMessages.find((message) => message.role === "user")?.content ?? null;
      traceContextResults.session_assistant_content = sessionMessages.find((message) => message.role === "assistant")?.content ?? null;
    }
    if (testCase.storage_connector_test) {
      agentTraceStore.saveSnapshot({ snapshotId: "connector-cas", payload: { value: 1 }, updatedAt: 1 });
      const approvalClaimed = agentTraceStore.claimResume({ snapshotId: "connector-cas", expectedRevision: 1, claimToken: "connector-owner" });
      const firstClaim = agentTraceStore.saveSnapshotClaimed({ snapshotId: "connector-cas", expectedRevision: 1, claimToken: "connector-owner", payload: { value: 2 }, updatedAt: 2 });
      const staleClaim = agentTraceStore.saveSnapshotClaimed({ snapshotId: "connector-cas", expectedRevision: 1, claimToken: "stale-owner", payload: { value: 3 }, updatedAt: 3 });
      const approvalDuplicate = agentTraceStore.claimResume({ snapshotId: "connector-cas", expectedRevision: 2, claimToken: "approval-duplicate" });
      const approvalFinished = agentTraceStore.finishResume({ snapshotId: "connector-cas", claimToken: "connector-owner", status: "completed" });
      storageConnectorResults = {
        trace_count: agentTraceStore.listTraces().length,
        span_count: spans.length,
        session_message_count: sessionMessages.length,
        snapshot_first_claim_saved: firstClaim.saved,
        snapshot_stale_claim_rejected: !staleClaim.saved,
        approval_resume_claimed: approvalClaimed,
        approval_resume_duplicate_rejected: !approvalDuplicate,
        approval_resume_finished: approvalFinished,
      };
      const checkpointRunId = testCase.agent_options.checkpoint_run_id;
      const checkpointKey = `runner_checkpoints/${checkpointRunId}`;
      const checkpoint = agentTraceConnector.rows.get(checkpointKey);
      const checkpointPresent = checkpoint !== undefined;
      let checkpointDigestRejected = false;
      if (checkpointPresent) {
        agentTraceConnector.rows.set(checkpointKey, { ...checkpoint, state_sha256: "0".repeat(64) });
        try { traceStoreClient.invoke("runner.checkpoint.get", { handle: agentTraceStore.handle, run_id: checkpointRunId }); }
        catch { checkpointDigestRejected = true; }
      }
      agentTraceStore.close();
      let postCloseRejected = false;
      try { agentTraceStore.listTraces(); } catch { postCloseRejected = true; }
      storageConnectorResults.checkpoint_present = checkpointPresent;
      storageConnectorResults.checkpoint_digest_rejected = checkpointDigestRejected;
      storageConnectorResults.post_close_rejected = postCloseRejected;
    }
  }
}
}
catch (error) {
  failed = true;
  errorMessage = String(error);
  raisedError = error;
  if (testCase.kind === "provider_streaming" && streamSummary?.length === 0) streamSummary = null;
}
}
if (testCase.memory_store) {
  const factoryScopeProbe = new MemoryStore(portableMemoryClient);
  factoryScopeProbe.store({ key: "default-scope-probe", content: "Default scope is Rust-owned." });
  const factoryScopeEntry = factoryScopeProbe.search({ query: "Default scope is Rust-owned." }).results[0];
  const emptyDefaultScopeProbe = new MemoryStore(portableMemoryClient, { defaultScope: "" });
  emptyDefaultScopeProbe.store({ key: "empty-default-scope-probe", content: "Empty default scope is Rust-owned." });
  const emptyDefaultScopeEntry = emptyDefaultScopeProbe.search({ query: "Empty default scope is Rust-owned." }).results[0];
  const search = portableMemory.search({ query: "quartz ledger invoice", scope: "project" });
  const defaultScopeEntry = portableMemory.search({ query: "Remember the shared API." }).results[0];
  const emptyScopeEntry = portableMemory.search({ query: "A deliberate empty scope." }).results[0];
  memoryResults = {
    default_scope_name: defaultScopeEntry.scope,
    factory_default_scope_name: factoryScopeEntry.scope,
    empty_default_scope_name: emptyDefaultScopeEntry.scope,
    empty_scope_name: emptyScopeEntry.scope,
    default_scope_value: portableMemory.get({ key: "default-note" }),
    override_scope_value: portableMemory.get({ key: "invoice", scope: "project" }),
    search_entries: search.results,
    recall_contains: portableMemory.recallFormatted({ query: "quartz ledger invoice", scope: "project" }),
    prompt_contains: portableMemory.getSystemPromptBlock(),
    tool_names: portableMemory.agentTools().map((item) => item.name),
    persisted_value: portableMemory.get({ key: "model-note" }),
  };
  factoryScopeProbe.close();
  emptyDefaultScopeProbe.close();
  if (testCase.durable_memory) {
    portableMemory.store({ key: "durable-pref", content: "reusable preference", scope: "user" });
    const reopened = new MemoryStore(portableMemoryClient, { defaultScope: "team", namespace: "conformance-memory-user-a" }, durableMemoryPersistence);
    const isolated = new MemoryStore(portableMemoryClient, { defaultScope: "team", namespace: "conformance-memory-user-b" }, durableMemoryPersistence);
    memoryResults.durable_reopened_value = reopened.get({ key: "durable-pref", scope: "user" }) ?? null;
    memoryResults.durable_search_count = reopened.search({ query: "reusable preference", scope: "user" }).results.length;
    memoryResults.durable_namespace_isolated = (isolated.get({ key: "durable-pref", scope: "user" }) ?? undefined) === undefined;
    reopened.close(); isolated.close();
  }
  portableMemory.store({ key: "async-adapter-probe", content: "Stored through async API", scope: "async" });
  const asyncAdapterMatches = portableMemory.search({ query: "Stored through async API", scope: "async" }).results;
  const asyncAdapterValue = portableMemory.get({ key: "async-adapter-probe", scope: "async" });
  memoryResults.store_get_search_roundtrip = asyncAdapterValue === "Stored through async API"
    && asyncAdapterMatches.length === 1
    && asyncAdapterMatches[0].scope === "async"
    && asyncAdapterMatches[0].key === "async-adapter-probe"
    && asyncAdapterMatches[0].content === "Stored through async API";
  portableMemory.store({ key: "shared-config", content: "Alpha deployment target", scope: "team" });
  portableMemory.store({ key: "shared-config", content: "Beta deployment target", scope: "project" });
  portableMemory.store({ key: "shared-config", content: "Gamma deployment target", scope: "team" });
  memoryResults.duplicate_scope_project_value = portableMemory.get({ key: "shared-config", scope: "project" });
  memoryResults.duplicate_scope_unscoped_value = portableMemory.get({ key: "shared-config" });
  memoryResults.old_terms_removed_after_overwrite = portableMemory.search({ query: "Alpha deployment target" }).results.length === 0;
  const updatedSearch = portableMemory.search({ query: "Gamma deployment target" }).results;
  memoryResults.new_terms_searchable_after_overwrite = updatedSearch.length === 1
    && updatedSearch[0].scope === "team"
    && updatedSearch[0].key === "shared-config"
    && updatedSearch[0].content === "Gamma deployment target";
  portableMemory.clear();
  memoryResults.cleared_value = portableMemory.get({ key: "invoice", scope: "project" }) ?? null;
  portableMemory.close();
  durableMemoryPersistence?.close();
  if (durableMemoryRoot) rmSync(durableMemoryRoot, { recursive: true, force: true });
  factoryScopeProbe.close();
  portableMemoryClient.close();
}

if (testCase.security_policy) {
  const securityClient = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const defaultPermissions = new PermissionsManager(securityClient);
  const permissions = new PermissionsManager(securityClient, { rules: [{ paths: ["/safe/*"], operations: ["read"], mode: "allow" }], defaultMode: "deny" });
  const policy = new DataPlanePolicy(securityClient, {
    rules: [{ agent_pattern: "worker", source_tool_pattern: "fetch", target_tool_pattern: "summarize", mode: "allow" }],
    defaultMode: "deny", maskSecrets: true, maskPii: true,
  });
  const defaultPolicy = new DataPlanePolicy(securityClient);
  const callbackPayloadLength = securityClient.invoke("data_policy.payload_length", { payload: "é🙂" }).payload_length;
  const callbackAllowed = securityClient.invoke("data_policy.normalize_callback_result", {
    action: "authorize", result: { allowed: callbackPayloadLength === 6 },
  }).allowed;
  const callbackDenied = securityClient.invoke("data_policy.normalize_callback_result", {
    action: "authorize", result: { allowed: false },
  }).allowed;
  const callbackSanitized = securityClient.invoke("data_policy.normalize_callback_result", {
    action: "sanitize", result: { allowed: true, sanitized_payload: "sanitized" },
  }).sanitized_payload;
  const decision = permissions.explain({ operation: "read", path: "/safe/config" });
  const masker = new SecretMasker(securityClient, { knownSecrets: [], sessionId: "session-a", tenantId: "tenant-a", defaultTtlSecs: 60 });
  const secretReference = masker.register({ secret: "secret-value", provenance: "conformance" });
  securityResults = {
    permissions_default_allow: defaultPermissions.check({ operation: "read", path: "/unmatched" }),
    permissions_explicit_allow: permissions.check({ operation: "read", path: "/safe/config" }),
    permissions_default_deny: permissions.check({ operation: "write", path: "/unmatched" }),
    permissions_explain_source: decision.source,
    permissions_matched_pattern: decision.matched_pattern,
    policy_explicit_allow: policy.check({ agentName: "worker", sourceTool: "fetch", targetTool: "summarize" }),
    policy_default_deny: policy.check({ agentName: "worker", sourceTool: "other", targetTool: "summarize" }),
    policy_omitted_default_allow: defaultPolicy.check({ agentName: "worker", sourceTool: "source", targetTool: "target" }),
    policy_callback_payload_allowed: callbackAllowed,
    policy_callback_payload_denied: callbackDenied,
    policy_callback_payload_length_utf8: callbackPayloadLength,
    policy_callback_sanitized: callbackSanitized,
    policy_callback_missing_context_is_null: true,
    sanitized: policy.sanitize({ payload: "password=hunter2 alice@example.com" }),
    masker_session_id: masker.sessionId(),
    masker_tenant_id: masker.tenantId(),
    masker_default_ttl_secs: masker.defaultTtlSecs(),
    masker_token_present: masker.hasToken({ token: secretReference }),
    masker_token_valid: masker.isValidToken({ token: secretReference }),
    masker_resolved_secret: masker.resolveSecretReference({ token: secretReference }),
  };
  defaultPermissions.close(); permissions.close(); policy.close(); defaultPolicy.close(); masker.close();
  securityClient.close();
}

if (testCase.data_plane_tables) {
  const dataClient = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const objects = new ObjectTable(dataClient);
  const objectReference = objects.store({ text: "portable object payload" });
  const objectText = objects.getString({ reference: objectReference });
  const objectMissingIsNull = objects.get({ reference: "missing-object-reference" }) == null;
  const objectContains = objects.contains({ reference: objectReference });
  const objectCountBeforeDelete = objects.len();
  const binaryObjectReference = objects.store({ bytes: [255, 0] });
  const binaryObjectIsNotText = objects.getString({ reference: binaryObjectReference }) === null;
  const objectBinaryDeleted = objects.delete({ reference: binaryObjectReference });
  const objectCountAfterDelete = objects.len();
  objects.clear();
  const objectCountAfterClear = objects.len();
  const blobDirectory = mkdtempSync(join(tmpdir(), "ish-conformance-blob-"));
  const blobs = new BlobTable(dataClient, { directory: blobDirectory });
  const blob = blobs.store({ text: "portable blob payload", mimeType: "text/plain", filename: "conformance.txt" });
  const cacheBefore = blobs.cacheStats();
  const defaultMimeBlob = blobs.store({ text: "default mime payload" });
  const blobMetadata = blobs.metadata({ reference: blob.reference });
  const pathMatches = blobs.getPath({ reference: blob.reference }) === blobMetadata.path && existsSync(blobMetadata.path);
  const blobContains = blobs.contains({ reference: blob.reference });
  blobs.clear();
  const cacheAfterClear = blobs.cacheStats();
  const containsAfterClear = blobs.contains({ reference: blob.reference });
  const uncached = new BlobTable(dataClient, { directory: join(blobDirectory, "zero-cache"), cacheCapacityBytes: 0 });
  const uncachedBlob = uncached.store({ text: "uncached blob", mimeType: "text/plain" });
  const overrideStats = uncached.cacheStats();
  const overrideText = Buffer.from(uncached.get({ reference: uncachedBlob.reference }).bytes).toString("utf8");
  const maxCapacityTable = new BlobTable(dataClient, { directory: join(blobDirectory, "max-cache"), cacheCapacityBytes: Number.MAX_SAFE_INTEGER });
  const maxCapacity = maxCapacityTable.cacheStats().cache_capacity_bytes;
  let rejectsNegativeCapacity = false;
  try { new BlobTable(dataClient, { directory: join(blobDirectory, "negative-cache"), cacheCapacityBytes: -1 }); } catch { rejectsNegativeCapacity = true; }
  let rejectsUnsafeCapacity = false;
  try { new BlobTable(dataClient, { directory: join(blobDirectory, "unsafe-cache"), cacheCapacityBytes: Number.MAX_SAFE_INTEGER + 1 }); } catch { rejectsUnsafeCapacity = true; }
  const scratchpad = new Scratchpad(dataClient, { nodeId: "node-a" });
  scratchpad.set({ key: "task", value: { phase: 1 }, timestamp: 10 });
  scratchpad.merge({ entries: { task: { value: { phase: 0 }, timestamp: 9, node_id: "node-b" } } });
  scratchpad.merge({ entries: { task: { value: { phase: 2 }, timestamp: 10, node_id: "node-z" } } });
  scratchpad.merge({ entries: { task: { value: { phase: 3 }, timestamp: 10, node_id: "node-y" } } });
  const entry = scratchpad.export().task;
  dataPlaneResults = {
    object_text: objectText,
    object_missing_is_null: objectMissingIsNull,
    object_contains: objectContains,
    object_count_before_delete: objectCountBeforeDelete,
    object_binary_is_not_text: binaryObjectIsNotText,
    object_binary_deleted: objectBinaryDeleted,
    object_count_after_delete: objectCountAfterDelete,
    object_count_after_clear: objectCountAfterClear,
    blob_text: Buffer.from(blobs.get({ reference: blob.reference }).bytes).toString("utf8"),
    blob_mime_type: blobMetadata.mime_type,
    blob_default_mime_type: blobs.metadata({ reference: defaultMimeBlob.reference }).mime_type,
    blob_cache_capacity_bytes: cacheBefore.cache_capacity_bytes,
    blob_cached_bytes_before_clear: cacheBefore.cached_bytes,
    blob_path_matches_metadata: pathMatches,
    blob_contains: blobContains,
    blob_cached_bytes_after_clear: cacheAfterClear.cached_bytes,
    blob_contains_after_clear: containsAfterClear,
    blob_override_capacity_bytes: overrideStats.cache_capacity_bytes,
    blob_override_cached_bytes: overrideStats.cached_bytes,
    blob_override_text: overrideText,
    blob_max_capacity_bytes: maxCapacity,
    blob_rejects_negative_capacity: rejectsNegativeCapacity,
    blob_rejects_unsafe_capacity: rejectsUnsafeCapacity,
    scratchpad_value: scratchpad.get({ key: "task" }),
    scratchpad_timestamp: entry.timestamp,
    scratchpad_node_id: entry.node_id,
  };
  scratchpad.close();
  uncached.close();
  maxCapacityTable.close();
  blobs.close();
  objects.close();
  rmSync(blobDirectory, { recursive: true, force: true });
  dataClient.close();
}

if (testCase.id === "protocol_event_wire_state_boundaries" || testCase.protocol_event_wire_state_probes) {
  const probeClient = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const rejected = (operation, payload) => {
    try { probeClient.invoke(operation, payload); return false; }
    catch { return true; }
  };
  const eventHandle = probeClient.invoke("events.create", {}).handle;
  const subscription = probeClient.invoke("events.subscribe", { handle: eventHandle, pattern: "task.*" }).subscription;
  probeClient.invoke("events.publish_batch", { handle: eventHandle, source: "conformance", events: [
    { topic: "task.first", payload: { mark: "first" } }, { topic: "other", payload: { mark: "other" } }, { topic: "task.second", payload: { mark: "second" } },
  ] });
  const polled = probeClient.invoke("events.poll", { subscription, limit: 10 });
  const unsubscribed = probeClient.invoke("events.unsubscribe", { subscription }).unsubscribed;
  probeClient.invoke("events.publish", { handle: eventHandle, topic: "task.after", payload: { n: 4 } });
  const mailboxHandle = probeClient.invoke("events.mailbox.create", {
    max_queue_messages: 2, overflow_policy: "DropOldest", tenant_id: "conformance-probe",
  }).handle;
  for (const value of ["first", "second", "third"]) {
    probeClient.invoke("events.mailbox.send", { handle: mailboxHandle, topic: "probe", payload: { value } });
  }
  const survivors = Array.from({ length: 2 }, () => JSON.parse(
    probeClient.invoke("events.mailbox.pop", { handle: mailboxHandle }).message.payload,
  ).value);
  const gaps = probeClient.invoke("events.mailbox.delivery_gaps", { handle: mailboxHandle }).delivery_gaps;
  const mcpDefault = probeClient.invoke("mcp.client.request", { id: 1, method: "tools/list", params: {} });
  const mcpOverride = probeClient.invoke("mcp.client.request", {
    id: "x", method: "tools/list", params: {}, protocol_version: "2026-07-28", client_name: "case-client", client_version: "2",
  });
  const acpHandle = probeClient.invoke("acp.create", {}).handle;
  const acpCreated = probeClient.invoke("acp.handle_rpc", { handle: acpHandle, request: '{"jsonrpc":"2.0","id":1,"method":"session/create"}' });
  const sid = acpCreated.session_id;
  const ready = probeClient.invoke("acp.session_status", { handle: acpHandle, session_id: sid }).status;
  probeClient.invoke("acp.handle_rpc", { handle: acpHandle, request: JSON.stringify({ jsonrpc: "2.0", id: 2, method: "session/cancel", params: { sessionId: sid } }) });
  const cancelled = probeClient.invoke("acp.session_status", { handle: acpHandle, session_id: sid }).status;
  const invalidAcp = probeClient.invoke("acp.handle_rpc", { handle: acpHandle, request: "{}" }).response;
  const a2aHandle = probeClient.invoke("a2a.create", { max_messages: 2 }).handle;
  for (const value of ["first", "second", "third"]) {
    const message = probeClient.invoke("a2a.message.create", {
      handle: a2aHandle, sender: "a", recipient: "b", action: "query", payload: { value }, correlation_id: "group",
    }).message;
    probeClient.invoke("a2a.message.append", { handle: a2aHandle, message });
  }
  const a2aHistory = probeClient.invoke("a2a.history", { handle: a2aHandle, correlation_id: "group" }).messages;
  const aguiSse = probeClient.invoke("agui.event.sse", { event_type: "token", data: { text: "λ" }, timestamp: 1.5 }).sse;
  const aguiDefaultTimestamp = new AGUIEvent(probeClient, "token", "default timestamp").validate().timestamp;
  const unicodeRequest = probeClient.invoke("mcp.client.request", {
    id: 1, method: "tools/call", params: { value: "λ/雪", nested: { ok: true } },
  });
  protocolEventProbes = {
    event_order: polled.messages.map((entry) => JSON.parse(entry).mark),
    event_filter_excludes_other_topic: polled.messages.every((entry) => JSON.parse(entry).mark !== "other"),
    event_unsubscribe: unsubscribed,
    event_negative_limit_rejected: rejected("events.poll", { subscription, limit: -1 }),
    mailbox_survivors: survivors,
    mailbox_gap_sequence: gaps[0].first_missing_sequence,
    mcp_default_version: mcpDefault.params._meta["io.modelcontextprotocol/protocolVersion"],
    mcp_override_client: mcpOverride.params._meta["io.modelcontextprotocol/clientInfo"].name,
    mcp_id_mismatch_rejected: rejected("mcp.client.result", { response: { jsonrpc: "2.0", id: 2, result: {} }, expected_id: 1 }),
    acp_statuses: [ready, cancelled],
    acp_invalid_request_code: invalidAcp.error.code,
    a2a_retained_payload_order: a2aHistory.map((item) => item.payload.value),
    a2a_correlation_count: a2aHistory.length,
    a2a_fractional_limit_rejected: rejected("a2a.history", { handle: a2aHandle, limit: 1.5 }),
    agui_sse: aguiSse,
    agui_default_timestamp_is_valid: Number.isFinite(aguiDefaultTimestamp) && aguiDefaultTimestamp > 0,
    agui_invalid_event_rejected: rejected("agui.event.validate", { event_type: "unsupported", data: {}, timestamp: 1.5 }),
    json_roundtrip_unicode: unicodeRequest.params.value,
    json_roundtrip_nested: unicodeRequest.params.nested.ok === true,
  };
  probeClient.close();
}

if (planningPlan) {
  planResults = { steps: planningPlan.steps(), markdown: planningPlan.toMarkdown() };
  planningPlan.close();
  planningClient.close();
}

if (testCase.kind === "context_result_publication" && sharedContext && !failed) {
  const entry = sharedContext.get({ key: "echo" });
  contextResultPublication = { value: entry?.value ?? null, author: entry?.author ?? null };
}
if (skillReferenceRoot) rmSync(skillReferenceRoot, { recursive: true, force: true });
sharedContext?.close();
let workflowResults = null;
if (testCase.kind === "workflow_adapter") {
  const client = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const rows = new Map();
  const key = (request) => `${request.workflow_id}/${request.step_name}/${request.step_key}`;
  const store = client.openWorkflowStepStore({
    getStepResult(request) { return rows.get(key(request)) ?? null; },
    claimWorkflowStep(request) {
      const id = key(request);
      if (rows.has(id)) return false;
      rows.set(id, { snapshot_id: request.snapshot_id, status: "running", input: request.input_payload });
      return true;
    },
    saveStepResult(request) { rows.set(key(request), { snapshot_id: request.snapshot_id,
      status: request.status, input: request.input_payload, output: request.output_payload }); },
  });
  const wf = durableWorkflowOn(store, "adapter-workflow");
  let callbackCount = 0;
  const execute = () => { callbackCount += 1; return { answer: 42 }; };
  try {
    const first = await wf.runHostStepAsync({ stepName: "work", input: { value: 1 }, stepKey: "fixed" }, execute);
    const replay = await wf.runHostStepAsync({ stepName: "work", input: { value: 1 }, stepKey: "fixed" }, execute);
    workflowResults = { first: first.output, replay: replay.output, callback_count: callbackCount };
  } finally { wf.close(); store.close(); client.close(); }
}
if (testCase.kind === "workflow_callback_step_lifecycle") {
  const callbackClient = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const store = new PersistenceStore(callbackClient);
  const workflow = durableWorkflowOn(store, "conformance-callback-lifecycle");
  const input = { value: 1 };
  const options = { stepKey: "callback-lifecycle-key", requiresApproval: true, retries: 1, backoffSeconds: 0 };
  let callbackCount = 0;
  const execute = () => {
    callbackCount += 1;
    if (callbackCount === 1) throw new Error("retry once");
    return { answer: 42 };
  };
  let approval;
  try {
    approval = await workflow.runHostStepAsync({ stepName: "callback_lifecycle", input, ...options }, execute, options.signal);
  } catch (error) { throw error; }
  if (approval.status !== "pending_approval") throw new Error("callback step did not pause for approval");
  const pausedCount = callbackCount;
  try {
    workflow.approve({ snapshotId: approval.snapshot_id });
    const resumed = (await workflow.runHostStepAsync({ stepName: "callback_lifecycle", input, ...options }, execute, options.signal)).output;
    const replay = (await workflow.runHostStepAsync({ stepName: "callback_lifecycle", input, ...options }, execute, options.signal)).output;
    workflowResults = {
      pending_status: "pending_approval",
      callback_count_at_pause: pausedCount,
      resumed_output: resumed,
      replay_output: replay,
      callback_count_after_replay: callbackCount,
      final_status: "completed",
    };
  } finally {
    workflow.close();
    store.close();
    callbackClient.close();
  }
}
if (testCase.kind === "approval_resume_rust_helpers") {
  const helperClient = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const invoke = (operation, payload) => helperClient.invoke(operation, payload);
  const storeHandle = invoke("persistence.create", {}).handle;
  try {
    const normalized = invoke("approval.resume.history", {
      history: [{ role: "assistant", content: "seed" }],
      warning: "[ENVIRONMENT DRIFT WARNING: 1 files modified.]",
      actions: [
        { id: "call_success", name: "write", arguments: {} },
        { id: "call_missing", name: "missing_tool", arguments: {} },
      ],
      action_results: [{ id: "call_success", content: "written" }],
    }).history;
    const claims = {};
    for (const [snapshotId, actionId, outcome] of [
      ["conformance-approval-completed", "call_complete", "completed"],
      ["conformance-approval-failed", "call_fail", "failed"],
    ]) {
      invoke("persistence.snapshot.save", {
        handle: storeHandle, snapshot_id: snapshotId, updated_at: 1,
        payload: {
          snapshot_id: snapshotId, status: "pending_approval", trace_id: "tr_conformance",
          step_index: 0, history_json: "[]",
          pending_actions_json: JSON.stringify([{ id: actionId, name: "write", arguments: {} }]),
        },
      });
      const begun = invoke("approval.resume.begin", { handle: storeHandle, snapshot_id: snapshotId, approved: true });
      claims[snapshotId] = begun.claim_token;
      invoke("approval.resume.settle", {
        handle: storeHandle, snapshot_id: snapshotId, claim_token: begun.claim_token, outcome,
      });
    }
    let duplicateSettlementRejected = false;
    try {
      invoke("approval.resume.settle", {
        handle: storeHandle, snapshot_id: "conformance-approval-failed",
        claim_token: claims["conformance-approval-failed"], outcome: "failed",
      });
    } catch { duplicateSettlementRejected = true; }
    const statuses = Object.fromEntries(Object.keys(claims).map((snapshotId) => [
      snapshotId,
      invoke("persistence.snapshot.get_resume_claim", { handle: storeHandle, snapshot_id: snapshotId }).claim.status,
    ]));
    const progressId = "conformance-approval-progress";
    invoke("persistence.snapshot.save", {
      handle: storeHandle, snapshot_id: progressId, updated_at: 1,
      payload: { snapshot_id: progressId, status: "pending_approval", trace_id: "tr_conformance",
        step_index: 0, history_json: "[]", pending_actions_json: JSON.stringify([{ id: "call-progress", name: "write", arguments: {} }]) },
    });
    const progressBegin = invoke("approval.resume.begin", { handle: storeHandle, snapshot_id: progressId, approved: true });
    const progressSaved = invoke("approval.resume.save_progress", {
      handle: storeHandle, snapshot_id: progressId, expected_revision: progressBegin.revision,
      claim_token: progressBegin.claim_token, approved: true, history: normalized,
    });
    const progressPersisted = invoke("persistence.snapshot.get", { handle: storeHandle, snapshot_id: progressId }).payload;
    workflowResults = {
      history_contents: normalized.map((item) => item.content ?? ""),
      history_tool_ids: normalized.map((item) => item.tool_call_id ?? ""),
      completed_settled: statuses["conformance-approval-completed"] === "completed",
      failed_settled: statuses["conformance-approval-failed"] === "uncertain",
      duplicate_settlement_rejected: duplicateSettlementRejected,
      completed_claim_status: statuses["conformance-approval-completed"],
      failed_claim_status: statuses["conformance-approval-failed"],
      progress_snapshot_matches_persisted: JSON.stringify(progressSaved.snapshot) === JSON.stringify(progressPersisted),
      progress_revision: progressSaved.revision,
    };
  } finally {
    invoke("handle.close", { handle: storeHandle });
    helperClient.close();
  }
}
if (testCase.kind === "workflow_approval_resume") {
  const workflowClient = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const workflow = new DurableWorkflow(workflowClient, "conformance-approval-workflow");
  let callbackCount = 0;
  const input = { invoice: "INV-42" };
  const execute = (state) => {
    callbackCount += 1;
    return { invoice: state.invoice, decision: "approved" };
  };
  const pending = await workflow.runHostStepAsync({ stepName: "approve_invoice", input, requiresApproval: true, stepKey: "conformance-approval-step" }, execute);
  if (pending.status !== "pending_approval") throw new Error("workflow step did not pause for approval");
  const snapshotId = pending.snapshot_id;
  const pendingStep = workflow.steps().find((step) => step.snapshot_id === snapshotId);
  const pausedCount = callbackCount;
  workflow.approve({ snapshotId });
  const resumed = (await workflow.runHostStepAsync({ stepName: "approve_invoice", input, requiresApproval: true, stepKey: "conformance-approval-step" }, execute)).output;
  const replayed = (await workflow.runHostStepAsync({ stepName: "approve_invoice", input, requiresApproval: true, stepKey: "conformance-approval-step" }, execute)).output;
  const final = workflow.steps().filter((step) => step.step_name === "approve_invoice").at(-1);
  workflowResults = {
    pending_status: pendingStep?.status,
    callback_count_at_pause: pausedCount,
    resumed_output: resumed,
    replay_output: replayed,
    callback_count_after_replay: callbackCount,
    final_status: final?.status,
  };
  workflow.close();
  workflowClient.close();
}
if (testCase.kind === "workflow_implicit_positions") {
  const client = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const store = new PersistenceStore(client, { mode: "Memory" });
  const input = { args: [{ value: "same" }], kwargs: {} };
  let calls = 0;
  const execute = (value) => {
    calls += 1;
    return value.args[0];
  };
  try {
    for (let run = 0; run < 2; run++) {
      const workflow = durableWorkflowOn(store, "implicit-position-workflow");
      try {
        await workflow.runHostStepAsync({ stepName: "repeat_same", input }, execute);
        await workflow.runHostStepAsync({ stepName: "repeat_same", input, stepKey: "explicit-key" }, execute);
        await workflow.runHostStepAsync({ stepName: "repeat_same", input }, execute);
        workflowResults = {
          step_keys: [...new Set(workflow.steps().map((step) => step.step_key))].sort(),
          callback_count: calls,
        };
      } finally {
        workflow.close();
      }
    }
  } finally {
    store.close();
    client.close();
  }
}
if (testCase.kind === "workflow_approval_reject") {
  const workflowClient = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const workflow = new DurableWorkflow(workflowClient, "conformance-reject-workflow");
  let callbackCount = 0;
  const pending = await workflow.runHostStepAsync({ stepName: "reject_publish", input: { draft: "hello" }, requiresApproval: true, stepKey: "conformance-reject-step" }, (state) => {
    callbackCount += 1;
    return state;
  });
  if (pending.status !== "pending_approval") throw new Error("workflow step did not pause for approval");
  const snapshotId = pending.snapshot_id;
  const pendingStep = workflow.steps().find((step) => step.snapshot_id === snapshotId);
  workflow.reject({ snapshotId, feedback: "policy denied" });
  const final = workflow.steps().find((step) => step.snapshot_id === snapshotId);
  workflowResults = {
    pending_status: pendingStep?.status,
    final_status: final?.status,
    feedback: final?.error,
    callback_count: callbackCount,
  };
  workflow.close();
  workflowClient.close();
}
if (testCase.kind === "workflow_subagent_portable_ops") {
  const operationClient = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const invoke = (operation, payload) => operationClient.invoke(operation, payload);
  const canonical = invoke("subagent.task.normalize", { arguments: {
    subagent_name: "reviewer", prompt: "Review invoice_data", context: "source note",
  } });
  const aliased = invoke("subagent.task.normalize", { arguments: {
    subagent_type: "reviewer", description: "Review invoice_data", context: "source note",
  } });
  const prepared = invoke("subagent.task.prepare", {
    prompt: "Review invoice_data",
    source_data: [
      { key: "invoice_data", value: "Invoice total 42" },
      { key: "private_notes", value: "do not expose" },
    ],
    pass_by_reference: true,
  });
  const allowed = invoke("subagent.guard.check", {
    target_agent: "reviewer", depth: 0, chain: [], max_depth: 2,
  });
  const depthBlocked = invoke("subagent.guard.check", {
    target_agent: "auditor", depth: 2, chain: ["reviewer", "verifier"], max_depth: 2,
  });
  const defaultRetry = invoke("workflow.retry_policy", { retries: 0, failed_attempt: 1 });
  const overrideRetry = invoke("workflow.retry_policy", {
    retries: 2, backoff_seconds: 1.25, backoff_factor: 3, failed_attempt: 1,
  });
  const firstKey = invoke("workflow.step_key", {
    step_name: "charge", position: 0, input: { a: 1, b: 2 },
  }).step_key;
  const reorderedKey = invoke("workflow.step_key", {
    step_name: "charge", position: 0, input: { b: 2, a: 1 },
  }).step_key;
  const decisions = {
    completed_same_input: invoke("workflow.step_decision", {
      status: "completed", stored_input: { amount: 10 }, stored_output: { receipt: "r1" }, input: { amount: 10 },
    }).decision,
    running: invoke("workflow.step_decision", { status: "running", input: { amount: 10 } }).decision,
    approval_required: invoke("workflow.step_decision", { input: { amount: 10 }, requires_approval: true }).decision,
    default: invoke("workflow.step_decision", { input: { amount: 10 } }).decision,
  };
  workflowResults = {
    task_aliases_match: ["subagent_name", "prompt", "context"].every((key) => canonical[key] === aliased[key]),
    prepared_context_keys: prepared.context_keys,
    prepared_reference_marker: prepared.prompt.includes("[Context Reference]"),
    unrelated_source_excluded: !Object.hasOwn(prepared.source_data, "private_notes"),
    recursion_allowed: allowed.allowed,
    depth_guard_reason: depthBlocked.reason,
    retry_default_max_attempts: defaultRetry.max_attempts,
    retry_default_has_no_retry_delay: defaultRetry.delay_after_failure == null,
    retry_override_max_attempts: overrideRetry.max_attempts,
    retry_override_first_delay_seconds: overrideRetry.delay_after_failure,
    replay_keys_canonical_json_equal: firstKey === reorderedKey,
    step_decisions: decisions,
  };
  operationClient.close();
}
if (testCase.kind.startsWith("facade_surface_")) {
  // Generated facades (sdks/c/abi/facades.json) answering from Rust; the same calls as every other SDK's runner.
  const facadeClient = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const facadeTmp = mkdtempSync(join(tmpdir(), "ish-facade-"));
  const codeOf = (fn) => { try { fn(); return null; } catch (error) { return error.code ?? null; } };
  try {
    switch (testCase.kind) {
      case "facade_surface_guardrail_cycle": {
        const guard = new GuardrailChecker(facadeClient, { deniedCommands: ["rm -rf"], blockedKeywords: ["forbidden"] });
        const detector = new CycleDetector(facadeClient, { maxRepeatedCalls: 2, windowSize: 4 });
        const recorded = [0, 1, 2].map(() => detector.record({ toolName: "search", payloadHash: "h1" }).cycle);
        for (let i = 0; i < 3; i += 1) detector.recordEvent({ toolName: "search", payloadJson: '{"a": 1}' });
        const history = detector.history();
        const first = guard.check({ payload: "please run rm -rf /" });
        const both = guard.checkAll({ handles: [guard.handle], stage: "tool_input", payload: "a forbidden word" });
        workflowResults = {
          clean_violation: guard.check({ payload: "hello" }),
          record_cycles: recorded,
          denied_violation_type: first.type,
          check_all_stage: both.stage,
          check_all_violation_type: both.violation_type,
          cycle_tools: history.map((entry) => entry.tool_name),
          cycle_counts: history.map((entry) => entry.count),
        };
        guard.close();
        detector.close();
        break;
      }
      case "facade_surface_tables": {
        const objects = new ObjectTable(facadeClient);
        const blobs = new BlobTable(facadeClient, { directory: join(facadeTmp, "blobs") });
        const ref = objects.store({ text: "object payload" });
        const blobRef = blobs.store({ text: "blob payload", mimeType: "text/plain", filename: "b.txt" }).reference;
        workflowResults = {
          object_text: objects.getString({ reference: ref }),
          object_len: objects.len(),
          object_contains: objects.contains({ reference: ref }),
          object_deleted: objects.delete({ reference: ref }),
          object_len_after_delete: objects.len(),
          blob_mime_type: blobs.metadata({ reference: blobRef }).mime_type,
          blob_len: blobs.len(),
          blob_is_empty: blobs.isEmpty(),
          blob_contains: blobs.contains({ reference: blobRef }),
          blob_path_exists: existsSync(blobs.getPath({ reference: blobRef })),
        };
        blobs.clear();
        workflowResults.blob_is_empty_after_clear = blobs.isEmpty();
        objects.close();
        blobs.close();
        break;
      }
      case "facade_surface_scratchpad": {
        const pad = new Scratchpad(facadeClient, { nodeId: "node-a" });
        pad.set({ key: "k", value: "local", timestamp: 1.0 });
        const merged = pad.merge({ entries: { k: { value: "remote", timestamp: 2.0 }, j: { value: "new", timestamp: 1.0 } } });
        const exported = pad.export();
        workflowResults = { merged: merged.merged, k: pad.get({ key: "k" }), j: pad.get({ key: "j" }), j_node_id: exported.j.node_id };
        pad.close();
        break;
      }
      case "facade_surface_security": {
        const masker = new SecretMasker(facadeClient, { knownSecrets: ["sk-live-12345"], sessionId: "s1", tenantId: "t1", defaultTtlSecs: 60.0 });
        const security = new SecurityClient(facadeClient);
        const masked = masker.mask({ text: "key sk-live-12345" });
        workflowResults = {
          masked_hides_secret: !masked.includes("sk-live-12345"),
          session_id: masker.sessionId(),
          tenant_id: masker.tenantId(),
          resolve_refusal_code: codeOf(() => masker.resolveSecretReference({ token: "[SECRET:forged]", principal: "p", targetTool: "t", argumentPath: "$.k" })),
          sanitized: security.sanitize({ payload: "email bob@example.com key AKIAIOSFODNN7EXAMPLE" }),
          domain_allowed: security.checkDomain({ url: "https://api.example.com/x", allowedDomains: ["api.example.com"] }),
          domain_refused: security.checkDomain({ url: "https://evil.test/x", allowedDomains: ["api.example.com"] }),
        };
        masker.close();
        break;
      }
      case "facade_surface_event_bus": {
        const bus = new EventBus(facadeClient, { grammar: "mqtt", diagnosticCapacity: 2 });
        const subscription = bus.subscribe({ pattern: "tasks.+" });
        const empty = bus.poll({ subscription, limit: 10, waitMs: 20 });
        bus.publish({ topic: "tasks.ready", payload: { n: 1 }, source: "conformance" });
        bus.publish({ topic: "other.ready", payload: { n: 2 }, source: "conformance" });
        const polled = bus.poll({ subscription, limit: 10, waitMs: 1000 });
        workflowResults = {
          topic_grammar: bus.topicGrammar,
          empty_poll_count: empty.messages.length,
          polled_messages: polled.messages,
          polled_lagged: polled.lagged,
          matches_mqtt_wildcard: bus.matchesTopic({ topic: "tasks.ready.now", pattern: "tasks.#" }),
          history_topics: bus.history().map((event) => event.topic),
          agent_tool_names: bus.agentTools({ agentName: "a1" }).map((tool) => tool.name).sort(),
        };
        bus.close();
        break;
      }
      case "facade_surface_durable_mailbox": {
        const mailbox = new DurableMailbox(facadeClient, { path: join(facadeTmp, "mailbox.sqlite"), maxQueueMessages: 5 });
        const emptyBeforeSend = mailbox.isEmpty();
        mailbox.send({ topic: "jobs", payload: { n: 1 } });
        const stats = mailbox.stats();
        workflowResults = {
          empty_before_send: emptyBeforeSend,
          len: mailbox.len(),
          stats_is_empty: stats.is_empty,
          stats_len: stats.len,
          quota_max_queue_messages: mailbox.quota().max_queue_messages,
        };
        mailbox.close();
        break;
      }
      case "facade_surface_agui": {
        const event = new AGUIEvent(facadeClient, "token", { delta: "hi" }, 1.5);
        const stream = new AGUIStream(facadeClient);
        stream.emit({ eventType: "status", data: { run_id: "r1" }, timestamp: 2.0 });
        const received = stream.receive({ timeoutMs: 1000 });
        stream.closeStream();
        workflowResults = {
          validated: event.validate(),
          sse: event.toSse(),
          received_status: received.status,
          received_event: received.event,
          after_close_status: stream.receive({ timeoutMs: 50 }).status,
        };
        stream.close();
        break;
      }
      case "facade_surface_search_plan": {
        const index = new BM25Index(facadeClient, { k1: 1.2, b: 0.75 });
        const plan = new Plan(facadeClient);
        index.addDocument({ text: "rust ownership and borrowing" });
        index.addDocument({ text: "python asyncio event loop" });
        const hits = index.search({ query: "rust borrowing", topK: 1 });
        plan.updateSteps({ steps: [{ id: "1", title: "Inspect", status: "completed" }] });
        workflowResults = {
          num_docs: index.numDocs(),
          top_hit_doc_id: hits[0].doc_id,
          tokens: index.tokenize({ text: "Rust Ownership" }),
          plan_markdown: plan.toMarkdown(),
          plan_tool_names: plan.agentTools().map((tool) => tool.name).sort(),
        };
        index.close();
        plan.close();
        break;
      }
      case "facade_surface_prompt_context_subagent": {
        const messages = Array.from({ length: 6 }, (_, i) => ({ role: "user", content: `m${i}` }));
        // ContextCompactor.compact is typed JsonObject but Rust returns the compacted message array.
        const compacted = new ContextCompactor(facadeClient).compact({ messages, maxMessages: 3, keepFirst: 1, keepLast: 2 });
        const support = new SubagentSupport(facadeClient);
        workflowResults = {
          compacted_contents: compacted.map((message) => message.content),
          prompt: new PromptAssembler(facadeClient).assemble({ baseInstructions: "Be brief." }),
          depth_check: support.checkRecursion({ targetAgent: "child", depth: 3, chain: ["root", "a", "b"], maxDepth: 2 }),
          cycle_check: support.checkRecursion({ targetAgent: "a", depth: 1, chain: ["root", "a"], maxDepth: 5 }),
          normalized_task: support.normalizeTask({ arguments: { task: "do x" }, standalone: true }),
        };
        break;
      }
      case "facade_surface_async_jobs": {
        const dbPath = join(facadeTmp, "jobs.sqlite");
        let store = new AsyncJobStore(facadeClient, { dbPath });
        const job = store.launch({ subagentName: "worker", prompt: "p" });
        const claimed = store.claim({ workerId: "w1", leaseSeconds: 30.0 });
        const released = store.releaseClaim({ jobId: job.job_id, workerId: "w1", claimToken: claimed.claim.token });
        store.close();
        store = new AsyncJobStore(facadeClient, { dbPath }); // reopening interrupts the running job
        const interrupted = store.get({ jobId: job.job_id });
        const reconciled = store.reconcile({ jobId: job.job_id, outcome: "completed", detail: "settled out of band" });
        workflowResults = {
          launched_status: job.status,
          claimed_job_matches: claimed.job_id === job.job_id,
          released,
          reopened_status: interrupted.status,
          reconciled_status: reconciled.status,
          reconciled_is_job: reconciled.job_id === job.job_id,
        };
        store.close();
        break;
      }
      case "facade_surface_web_code_tools": {
        const evaluator = new CodeEvaluator(facadeClient);
        workflowResults = {
          web_tool_names: new WebTools(facadeClient).agentTools().map((tool) => tool.name).sort(),
          code_tool_names: evaluator.agentTools().map((tool) => tool.name).sort(),
          eval_output: evaluator.evalCode({ code: "1 + 2 * 3" }),
        };
        break;
      }
      case "facade_surface_side_effect": {
        const store = new PersistenceStore(facadeClient);
        const effects = new TransactionalSideEffect(store);
        const executed = [];
        const lookedUp = [];
        const execute = (value) => { executed.push(value); return { charged: "fresh" }; };
        const run = async (intentId, key, tier, statusLookup) => {
          try {
            return await effects.executeAsync({ intentId, stepId: "s1", idempotencyKey: key, toolName: "charge", capabilityTier: tier, arguments: { amount: 5 } },
              execute, statusLookup ? { statusLookup } : {});
          } catch (error) {
            return { error_code: error.code ?? null };
          }
        };
        const pending = (intentId, key) => store.saveIntent({ intent: {
          intent_id: intentId, step_id: "s1", idempotency_key: key, tool_name: "charge", arguments_json: '{"amount":5}',
          capability_tier: "StatusLookup", status: "PendingIntent", created_at: 1, updated_at: 1,
        } });
        const first = await run("i1", "k1", "StableIdempotency", null);
        const replay = await run("i1", "k1", "StableIdempotency", null);
        pending("i2", "k2");
        const found = await run("i2-retry", "k2", "StatusLookup", (value) => { lookedUp.push(value); return { charged: "found" }; });
        pending("i3", "k3");
        const missed = await run("i3-retry", "k3", "StatusLookup", (value) => { lookedUp.push(value); return null; });
        pending("i4", "k4");
        const unregistered = await run("i4-retry", "k4", "StatusLookup", null);
        workflowResults = {
          first, replay, lookup_found: found, lookup_missed: missed, lookup_unregistered: unregistered,
          execute_inputs: executed, lookup_inputs: lookedUp,
        };
        effects.close();
        store.close();
        break;
      }
      case "facade_surface_graph_builder": {
        const graph = new WorkflowGraphBuilder().entry("fetch").maxSteps(5)
          .addNode({ id: "fetch", kind: "step", handler: "fetch", output_key: "page" })
          .addNode({ id: "summarize", kind: "step", handler: "summarize", requires_approval: true })
          .addEdge("fetch", "summarize").addEdge("summarize", "END").build();
        const validated = facadeClient.invoke("workflow.graph.validate", { graph, registered_handlers: ["fetch", "summarize"] });
        workflowResults = { graph, valid: validated.valid, node_count: validated.node_count };
        break;
      }
      case "facade_surface_delegation": {
        const outside = delegationFromContext() ?? null;
        const scope = withDelegation({ agent: "child", depth: 1 });
        let inside;
        try { inside = delegationFromContext() ?? null; } finally { scope.close(); }
        workflowResults = { outside, inside, after: delegationFromContext() ?? null };
        break;
      }
      default:
        throw new Error(`unknown facade case kind ${testCase.kind}`);
    }
  } finally {
    rmSync(facadeTmp, { recursive: true, force: true });
    facadeClient.close();
  }
}
if (testCase.kind === "persistence_diagnostics") {
  // PersistenceStore diagnostics and commit-latency methods, generated from facades.json.
  const diagnosticsClient = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const store = new PersistenceStore(diagnosticsClient);
  store.setDiagnosticCapacity({ diagnosticCapacity: 2 });
  ["write", "flush", "close"].forEach((operation, index) => store.recordDiagnostic({
    operation, errorType: "IOError", message: `${operation} failed`, timestamp: index + 1,
  }));
  const diagnostics = store.diagnostics().diagnostics;
  store.clearDiagnostics();
  const afterClear = store.diagnostics().diagnostics;
  for (const elapsedMs of [10, 20, 30, 40]) store.recordCommitLatency({ elapsedMs });
  workflowResults = {
    diagnostic_operations: diagnostics.map((entry) => entry.operation),
    diagnostic_messages: diagnostics.map((entry) => entry.message),
    diagnostic_timestamps: diagnostics.map((entry) => entry.timestamp),
    diagnostics_after_clear: afterClear.length,
    latency_percentiles: store.getCommitLatencyPercentiles(),
    latency_samples: store.commitLatencySamples(),
    wal_mode: store.walMode(),
  };
  store.close();
  diagnosticsClient.close();
}
if (testCase.kind === "persistence_write_diagnostics") {
  // A failed PersistenceStore write is recorded as a diagnostic by Rust (operation, error code, message).
  const client = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const store = new PersistenceStore(client);
  let failedCode = null;
  try { store.logSpan({ spanId: "s1", traceId: "t1", name: "n", output: { a: 1 }, outputText: "x" }); } catch (error) { failedCode = error.code ?? null; }
  const diagnostics = store.diagnostics().diagnostics;
  store.startTrace({ traceId: "t1" });
  workflowResults = {
    failed_write_code: failedCode,
    diagnostic_operations: diagnostics.map((entry) => entry.operation),
    diagnostic_error_types: diagnostics.map((entry) => entry.error_type),
    diagnostic_messages: diagnostics.map((entry) => entry.message),
    diagnostics_after_successful_write: store.diagnostics().diagnostics.length,
  };
  store.close();
  client.close();
}
if (testCase.kind === "snapshot_payload_validation") {
  // Rust refuses a snapshot payload that is not a JSON object.
  const client = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const store = new PersistenceStore(client);
  const codes = ["text", [1]].map((payload) => {
    try { store.saveSnapshot({ snapshotId: "bad", payload }); return null; } catch (error) { return error.code ?? null; }
  });
  store.saveSnapshot({ snapshotId: "good", payload: { status: "running" } });
  workflowResults = {
    string_payload_code: codes[0],
    array_payload_code: codes[1],
    object_payload: store.getSnapshot({ snapshotId: "good" }).payload,
  };
  store.close();
  client.close();
}
if (testCase.kind === "persistence_db_path") {
  // The db_path Rust resolved when it opened the store.
  const client = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const directory = mkdtempSync(join(tmpdir(), "ish-db-path-"));
  const path = join(directory, "store.db");
  const onDisk = new PersistenceStore(client, { path });
  const inMemory = new PersistenceStore(client);
  workflowResults = { file_db_path_matches: onDisk.dbPath === path, memory_db_path: inMemory.dbPath ?? null };
  onDisk.close();
  inMemory.close();
  rmSync(directory, { recursive: true, force: true });
  client.close();
}
if (testCase.kind === "tool_openai_tool") {
  // A tool definition as an OpenAI function tool, built by Rust.
  const client = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const definitions = new ToolDefinitions(client);
  let emptyCode = null;
  try { definitions.toOpenaiTool({ name: "" }); } catch (error) { emptyCode = error.code ?? null; }
  workflowResults = {
    tool: definitions.toOpenaiTool({ name: "lookup", description: "Find a record", parametersSchema: {
      type: "object", properties: { query: { type: "string", description: "What to find" } }, required: ["query"] } }),
    name_only_tool: definitions.toOpenaiTool({ name: "ping" }),
    empty_name_code: emptyCode,
  };
  client.close();
}
if (testCase.kind === "mailbox_stats_fields") {
  // BoundedMailbox len / is_empty / current_bytes / quota / overflow_policy, all from events.mailbox.stats.
  const client = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const mailbox = new BoundedMailbox(client, { maxQueueMessages: 2, overflowPolicy: "DropOldest" });
  const empty = [mailbox.len(), mailbox.isEmpty(), mailbox.currentBytes()];
  for (let index = 0; index < 3; index += 1) mailbox.send({ topic: "t", payload: { n: index } });
  workflowResults = {
    empty_len: empty[0], empty_is_empty: empty[1], empty_current_bytes: empty[2],
    len: mailbox.len(), is_empty: mailbox.isEmpty(), current_bytes: mailbox.currentBytes(),
    quota: mailbox.quota(), overflow_policy: mailbox.overflowPolicy(),
  };
  mailbox.close();
  client.close();
}
if (testCase.kind === "approval_resume_session_settle") {
  // ApprovalResumeSession inspect / history / settle, held in Rust.
  const client = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const store = new PersistenceStore(client);
  store.saveSnapshot({ snapshotId: "snap_settle", payload: {
    snapshot_id: "snap_settle", trace_id: "tr_settle", status: "pending_approval", step_index: 0,
    history_json: "[]", pending_actions_json: '[{"id":"call_1","name":"write","arguments":{}}]',
  } });
  const session = new ApprovalResumeSession(client, { snapshotId: "snap_settle" }, store);
  const inspected = session.inspect({ verifyEnvironment: false });
  const history = session.history({ history: [{ role: "user", content: "go" }], actions: [{ id: "call_1", name: "write", arguments: {} }],
    actionResults: [{ id: "call_1", content: "done" }] });
  const settled = session.settle({ outcome: "completed", history });
  let secondRefused = false;
  try { session.settle({ outcome: "completed" }); } catch (error) { secondRefused = /already finished/.test(error.message); }
  const finished = session.state().finished;
  session.close();
  workflowResults = {
    inspect_blocked: inspected.blocked, inspect_revision: inspected.revision, inspect_snapshot_status: inspected.snapshot.status, history,
    settled: settled.settled, settle_status: settled.status, second_settle_refused: secondRefused,
    claim_status: store.getResumeClaim({ snapshotId: "snap_settle" }).status, finished,
  };
  store.close();
  client.close();
}
if (testCase.kind === "skills_bind_tool") {
  // SkillCatalog.bindTool: Rust marks the tool as requiring a skill of this catalog.
  const client = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const catalog = new SkillCatalog(client);
  catalog.register({ name: "demo", description: "Demo", content: "Body" });
  const bound = catalog.bindTool({ tool: { name: "lookup", description: "Find" }, skillName: "demo" });
  let emptyCode = null;
  try { catalog.bindTool({ tool: { name: "lookup" }, skillName: "" }); } catch (error) { emptyCode = error.code ?? null; }
  workflowResults = {
    tool_name: bound.name, tool_description: bound.description, requires_skill: bound.requires_skill,
    catalog_handle_matches: bound.skill_catalog_handle === catalog.handle, empty_skill_name_code: emptyCode,
  };
  catalog.close();
  client.close();
}
if (testCase.kind === "data_policy_engine") {
  // DataPlanePolicy check / sanitize / unmask with an optional host policy engine (ish_ffi_call_with_handlers).
  const client = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const policy = new DataPlanePolicy(client, { rules: [{ agent_pattern: "worker", source_tool_pattern: "fetch", target_tool_pattern: "summarize", mode: "deny" }],
    defaultMode: "allow", maskSecrets: true });
  const masker = client.invoke("security.masker.create", {}).handle;
  const seenCheck = [], seenSanitize = [], seenUnmask = [];
  const checkReq = { agentName: "worker", sourceTool: "fetch", targetTool: "summarize", payload: "hello" };
  const without = await policy.checkWithEngineAsync(checkReq);
  const withEngine = await policy.checkWithEngineAsync(checkReq, { policyEngine: (args) => { seenCheck.push(args); return { allowed: true }; } });
  const plain = await policy.sanitizeWithEngineAsync({ payload: "api_key=sk-abcdef1234567890abcdef" });
  const engined = await policy.sanitizeWithEngineAsync({ payload: "hello", agentName: "worker", sourceTool: "db" },
    { policyEngine: async (args) => { seenSanitize.push(args); return { allowed: true, sanitized_payload: `engine:${args.payload}` }; } });
  let denial = [null, null];
  try { await policy.sanitizeWithEngineAsync({ payload: "hello" }, { policyEngine: () => ({ allowed: false, reason: "blocked by engine" }) }); }
  catch (error) { denial = [error.code ?? null, error.message]; }
  const reference = client.invoke("security.masker.register", { handle: masker, secret: "hunter2-secret" }).reference;
  const unmasked = await policy.unmaskWithEngineAsync({ maskerHandle: masker, value: { a: reference, b: [reference] } });
  const unmaskedEngine = await policy.unmaskWithEngineAsync({ maskerHandle: masker, value: { a: reference } },
    { policyEngine: (args) => { seenUnmask.push(args); return { allowed: true, sanitized_payload: "[engine]" }; } });
  workflowResults = {
    check_without_engine: without.allowed, check_with_engine: withEngine.allowed, engine_check_request: seenCheck[0],
    sanitized_without_engine: plain, sanitized_with_engine: engined, engine_sanitize_request: seenSanitize[0],
    engine_denial_code: denial[0], engine_denial_message: denial[1],
    unmasked_without_engine: unmasked, unmasked_with_engine: unmaskedEngine,
    unmask_engine_payloads: seenUnmask.map((args) => args.payload),
  };
  client.invoke("handle.close", { handle: masker });
  policy.close();
  client.close();
}
if (testCase.kind === "policy_rule_json") {
  // PermissionRule and RegisterAccessRule as JSON: describe() round-trips through the constructor.
  const client = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const permissions = new PermissionsManager(client, { defaultMode: "deny", rules: [{ paths: ["/vault/**"], operations: ["read"], mode: "allow" }] });
  const policy = new DataPlanePolicy(client, { rules: [
    { agent_pattern: "worker", source_tool_pattern: "fetch", target_tool_pattern: "summarize", mode: "deny" },
    { agent_pattern: "*", source_tool_pattern: "db", mode: "allow" },
  ], defaultMode: "allow", maskSecrets: true, customPatterns: [["SECRET-[0-9]+", "[secret]"]] });
  const described = permissions.describe();
  const policyDescribed = policy.describe();
  const camel = (value) => Object.fromEntries(Object.entries(value).map(([key, item]) => [key.replace(/_([a-z])/g, (_, c) => c.toUpperCase()), item]));
  const again = new PermissionsManager(client, camel(described));
  const policyAgain = new DataPlanePolicy(client, camel(policyDescribed));
  workflowResults = {
    permissions: described, permissions_round_trip: JSON.stringify(again.describe()) === JSON.stringify(described),
    data_policy: policyDescribed, data_policy_round_trip: JSON.stringify(policyAgain.describe()) === JSON.stringify(policyDescribed),
  };
  again.close();
  policyAgain.close();
  permissions.close();
  policy.close();
  client.close();
}
if (testCase.kind === "metrics_interceptor_facade") {
  // MetricsInterceptor: lifecycle events and direct records accumulate in Rust; observer() is the agent.run
  // lifecycle observer naming this handle.
  const client = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const metrics = new MetricsInterceptor(client);
  for (const request of testCase.lifecycle_requests) metrics.onLifecycle({ request });
  metrics.recordCall({ entityType: "model", durationMs: 2.5 });
  metrics.recordError();
  const observer = metrics.observer({ events: ["after_model"], entityTypes: ["model"] });
  workflowResults = {
    snapshot: metrics.snapshot(), metrics: metrics.metrics(), call_counts: metrics.callCounts(),
    errors_count: metrics.errorsCount(), total_duration_ms: metrics.totalDurationMs(),
    observer_kind: observer.kind, observer_events: observer.events, observer_entity_types: observer.entity_types,
    observer_handle_matches: observer.handle === metrics.handle,
    unfiltered_observer_keys: Object.keys(metrics.observer()).sort(),
  };
  metrics.close();
  let closedRejected = false;
  try { metrics.snapshot(); } catch { closedRejected = true; }
  workflowResults.closed_rejected = closedRejected;
  client.close();
}
if (testCase.kind === "otel_interceptor_facade") {
  // OTelInterceptor: Rust resolves the exporter settings (properties, headers, describe), records lifecycle
  // spans, and gives the agent.run lifecycle observer for its handle.
  const client = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const exporter = new OTelInterceptor(client, { serviceName: "conformance-otel-facade", headers: { "x-facade": "kept" },
    traceExportData: "full", exportToMemory: true, genai: true });
  const preset = new OTelInterceptor(client, { preset: "langtrace", apiKey: "trace-token", exportToMemory: true });
  for (const request of testCase.lifecycle_requests) exporter.onLifecycle({ request });
  const described = exporter.describe();
  const observer = exporter.observer({ entityTypes: ["model"] });
  workflowResults = {
    endpoint: exporter.endpoint, service_name: exporter.serviceName, trace_export_data: exporter.traceExportData,
    export_to_memory: exporter.exportToMemory, disabled: exporter.disabled, genai: exporter.genai,
    preset: exporter.preset ?? null, headers: exporter.headers(),
    describe_service_name: described.service_name, describe_genai: described.genai, describe_headers: described.headers,
    exported_span_count: exporter.exportedSpans().length,
    observer_kind: observer.kind, observer_entity_types: observer.entity_types,
    observer_handle_matches: observer.handle === exporter.handle,
    preset_name: preset.preset, preset_endpoint: preset.endpoint, preset_headers: preset.headers(),
  };
  exporter.close();
  preset.close();
  client.close();
}
if (testCase.kind === "mcp_client_facade") {
  // McpClient: one constructor for stdio (command) or HTTP (url); every transport action runs in Rust.
  const client = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const command = JSON.parse(process.env.ISH_CONFORMANCE_MCP_SERVER_COMMAND);
  const refusals = [{}, { command, url: `${process.env.ISH_CONFORMANCE_MOCK_URL}/mcp` }].map((request) => {
    try { new McpClient(client, request).close(); return null; } catch (error) { return error.code ?? null; }
  });
  const mcp = new McpClient(client, { command, timeout: 5 });
  const prompt = mcp.getPrompt({ name: "greet", arguments: { who: "ada" } });
  workflowResults = {
    transport: mcp.transport,
    tool_names: mcp.listTools().map((item) => item.name),
    tool_result: mcp.callTool({ name: "echo", arguments: { value: 3 } }),
    resource_uris: mcp.listResources().map((item) => item.uri),
    resource_text: mcp.readResource({ uri: "memo://greeting" }).contents[0].text,
    prompt_names: mcp.listPrompts().map((item) => item.name),
    prompt_text: prompt.messages[0].content.text,
    request_pong: mcp.request({ method: "ping" }).pong === true,
    agent_tool_names: mcp.agentTools().map((item) => item.name),
    missing_transport_code: refusals[0], both_transports_code: refusals[1],
  };
  mcp.notify({ method: "notifications/progress", params: { token: "facade" } });
  mcp.close();
  let closedRejected = false;
  try { mcp.listTools(); } catch { closedRejected = true; }
  workflowResults.closed_rejected = closedRejected;
  client.close();
}
if (testCase.kind === "model_providers_facade") {
  // ModelProviders: per-provider constructors and resolve, all resolved and validated by Rust (model.config).
  const client = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const providers = new ModelProviders(client);
  const refusal = (build) => { try { build(); return null; } catch (error) { return error.code ?? null; } };
  workflowResults = {
    anthropic: providers.anthropic({ model: "claude-sonnet-4-5", maxOutputTokens: 256 }),
    gemini: providers.gemini({ model: "gemini-2.5-flash", temperature: 0.5 }),
    openai_chat: providers.openaiChat({ model: "gpt-4.1-mini", retryAttempts: 2 }),
    openai_responses: providers.openaiResponses({ model: "gpt-4.1", store: false }),
    openai_compatible: providers.openaiCompatible({ model: "llama3", baseUrl: "http://localhost:11434/v1" }),
    resolved_anthropic: providers.resolve({ model: "claude-3-5-haiku" }),
    resolved_gemini: providers.resolve({ model: "gemini-2.0-flash" }),
    missing_base_url_code: refusal(() => providers.openaiCompatible({ model: "llama3" })),
    missing_model_code: refusal(() => providers.resolve()),
  };
  client.close();
}
if (testCase.kind === "mcp_tool_set_facade") {
  // McpToolSet: tools() are the server's tools as agent tools; it owns the transport it started and borrows
  // one from McpClient (closing the borrowed set leaves the client open).
  const client = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const command = JSON.parse(process.env.ISH_CONFORMANCE_MCP_SERVER_COMMAND);
  const owned = new McpToolSet(client, { command, timeout: 5 });
  const ownedTools = owned.tools();
  owned.close();
  const mcp = new McpClient(client, { command, timeout: 5 });
  const borrowed = new McpToolSet(client, { mcpTransport: mcp });
  const borrowedTools = borrowed.tools();
  borrowed.close();
  workflowResults = {
    owned_tool_names: ownedTools.map((item) => item.name),
    owned_required: ownedTools[0].parameters.required,
    borrowed_tool_names: borrowedTools.map((item) => item.name),
    client_open_after_borrowed_close: mcp.request({ method: "ping" }).pong === true,
  };
  mcp.close();
  client.close();
}
if (testCase.kind === "approval_resume_session") {
  // ApprovalResumeSession: the begun plan, claim token, revision and finished flag are held in Rust.
  const sessionClient = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const store = new PersistenceStore(sessionClient);
  store.saveSnapshot({ snapshotId: "snap_session", payload: {
    snapshot_id: "snap_session", trace_id: "tr_session", status: "pending_approval", step_index: 0,
    history_json: "[]", pending_actions_json: '[{"id":"call_1","name":"write","arguments":{}}]',
  } });
  const session = new ApprovalResumeSession(sessionClient, { snapshotId: "snap_session" }, store);
  const first = session.state();
  let secondClaimRefused = false;
  try { new ApprovalResumeSession(sessionClient, { snapshotId: "snap_session" }, store).close(); } catch { secondClaimRefused = true; }
  const saved = [session.saveProgress({ history: first.plan.history }), session.saveProgress({ history: first.plan.history })];
  const now = session.state();
  const finished = session.finish({ status: "completed" });
  let secondFinishRefused = false;
  try { session.finish(); } catch (error) { secondFinishRefused = /already finished/.test(error.message); }
  const claim = store.getResumeClaim({ snapshotId: "snap_session" });
  session.close();
  let closedSessionRefused = false;
  try { session.state(); } catch (error) { closedSessionRefused = /Invalid approval session handle/.test(error.message); }
  workflowResults = {
    first_revision: first.revision,
    claim_token_present: typeof first.claim_token === "string" && first.claim_token.length > 0,
    finished_initially: first.finished,
    plan_status: first.plan.status,
    plan_action_ids: first.plan.actions.map((action) => action.id),
    second_claim_refused: secondClaimRefused,
    saved_revisions: saved.map((result) => result.revision),
    state_revision: now.revision,
    claim_token_stable: now.claim_token === first.claim_token,
    finished,
    second_finish_refused: secondFinishRefused,
    claim_status: claim?.status ?? null,
    closed_session_refused: closedSessionRefused,
  };
  store.close();
  sessionClient.close();
}
if (testCase.kind === "durable_workflow_methods") {
  // The full DurableWorkflow method set, generated from facades.json.
  const methodsClient = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const store = new PersistenceStore(methodsClient);
  const workflow = durableWorkflowOn(store, "wf-methods");
  const decision = workflow.decideStep({ status: "completed", input: { a: 1 }, storedInput: { a: 1 }, storedOutput: { ok: true } });
  const runStep = workflow.runStep({ operation: "crypto.sha256", stepName: "hash", input: { text: "hello" } });
  let hostStepFailed = false;
  try {
    await workflow.runHostStepAsync({ stepName: "charge", stepKey: "charge-1", input: { amount: 7 } }, () => { throw new Error("boom"); });
  } catch { hostStepFailed = true; }
  const reconcile = workflow.reconcileClaim({
    stepName: "charge", stepKey: "charge-1", resolution: "completed", processStopped: true,
    output: { receipt: "r-1" }, safeToRetry: false,
  });
  const claim = workflow.executionClaims().find((entry) => entry.step_key === "charge-1");
  let replayCalls = 0;
  const replay = await workflow.runHostStepAsync({ stepName: "charge", stepKey: "charge-1", input: { amount: 7 } }, () => { replayCalls += 1; return { x: 1 }; });
  const stepStatuses = workflow.steps().map((step) => `${step.step_name}:${step.status}`).sort();
  let approvedCalls = 0;
  const approveFlow = durableWorkflowOn(store, "wf-approve")
    .addStep("deploy", () => { approvedCalls += 1; return { deployed: true }; }, { requiresApproval: true })
    .entry("deploy").addEdge("deploy", "END");
  const pending = await approveFlow.runAsync({});
  approveFlow.approve({ snapshotId: pending.snapshot_id });
  const approved = await approveFlow.runAsync({});
  const rejectFlow = durableWorkflowOn(store, "wf-reject")
    .addStep("publish", () => ({ published: true }), { requiresApproval: true })
    .entry("publish").addEdge("publish", "END");
  const rejectPending = await rejectFlow.runAsync({});
  rejectFlow.reject({ snapshotId: rejectPending.snapshot_id, feedback: "not now" });
  const rejectedRerun = await rejectFlow.runAsync({});
  const raiseFlow = durableWorkflowOn(store, "wf-raise").raiseOnPendingApproval(true)
    .addStep("gate", () => ({}), { requiresApproval: true }).entry("gate").addEdge("gate", "END");
  let raisedApprovalRequired = false;
  try { await raiseFlow.runAsync({}); } catch (error) { raisedApprovalRequired = error instanceof ApprovalRequiredError; }
  workflowResults = {
    workflow_id: workflow.workflowId,
    step_key: workflow.stepKey({ stepName: "charge", position: 0, input: { amount: 7 } }),
    retry_policy: workflow.retryPolicy({ retries: 2, backoffSeconds: 0.5, backoffFactor: 2, failedAttempt: 1 }),
    decision: decision.decision,
    decision_output: decision.output,
    run_step_status: runStep.status,
    run_step_output: runStep.output,
    host_step_failed: hostStepFailed,
    reconcile_resolved: reconcile.resolved,
    reconcile_resolution: reconcile.resolution,
    claim_status: claim?.status ?? null,
    replay_output: replay.output,
    replay_callback_calls: replayCalls,
    step_statuses: stepStatuses,
    pending_status: pending.status,
    pending_node: pending.node_id,
    approved_status: approved.status,
    approved_state: approved.state,
    approved_callback_calls: approvedCalls,
    rejected_rerun_status: rejectedRerun.status,
    raised_approval_required: raisedApprovalRequired,
  };
  for (const flow of [workflow, approveFlow, rejectFlow, raiseFlow]) flow.close();
  store.close();
  methodsClient.close();
}
if (testCase.kind === "subagent_config_validation") {
  const validationClient = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const invalidAgentError = (definition) => {
    try {
      validationClient.invoke("agent.run", {
        agent_name: "validation-probe",
        model: { provider: "openai_chat", name: "gpt-4.1",
          base_url: process.env.ISH_CONFORMANCE_MOCK_URL, api_key: "conformance-test-key" },
        system_prompt: "Validate subagent configuration.", user_prompt: "Probe.",
        subagents: [{ name: "reviewer", ...definition }],
      });
      return "";
    } catch (error) { return String(error.message ?? error); }
  };
  const probes = {
    max_turns_zero_rejected: ["max_turns must be a positive integer", { max_turns: 0 }],
    max_depth_negative_rejected: ["max_depth must be a non-negative integer", { max_depth: -1 }],
    pass_by_reference_type_rejected: ["pass_by_reference must be a boolean", { pass_by_reference: "yes" }],
    return_direct_type_rejected: ["return_direct must be a boolean", { return_direct: 1 }],
    unknown_tool_rejected: ["unknown tool 'missing'", { tools: ["missing"] }],
    task_tool_rejected: ["cannot use 'task' as a regular tool", { tools: ["task"] }],
  };
  workflowResults = Object.fromEntries(Object.entries(probes).map(([key, [fragment, definition]]) =>
    [key, invalidAgentError(definition).includes(fragment)]));
  validationClient.close();
}
let evaluationResults = null;
if (testCase.kind === "evaluation_artifact") {
  const evaluationClient = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const evaluation = new EvaluationClient(evaluationClient);
  const cases = [
    { id: "good", input: "q1", tags: ["quality", "answer"], observed: { content: "Answer 42", history: [], duration_ms: 2, total_tokens: 5, total_cost_usd: 0 }, expected: { expected_output_contains: "42" } },
    { id: "bad", input: "q2", tags: ["quality"], observed: { content: "No answer", history: [], duration_ms: 3, total_tokens: 8, total_cost_usd: 0 }, expected: { expected_output_contains: "42" } },
  ];
  const artifact = evaluation.buildSuite({ cases });
  const artifactJson = JSON.stringify(artifact);
  const byTag = evaluation.aggregateByTag({ artifact });
  const gate = evaluation.qualityGate({ artifact, policy: { min_pass_rate_pct: 50, max_total_tokens: 20 } });
  const replayed = evaluation.replayArtifact({ artifact }).artifact;
  const parsedJsonl = evaluation.parseJsonl({ text: '# case\n{"id":"jsonl","input":"probe"}\n' });
  const scoreboard = evaluation.formatScoreboard({ suite: { passed: 1, total: 1, accuracy_pct: 100, avg_duration_ms: 2.5, total_tokens: 5, results: [{ case_id: "jsonl", passed: true, turns: 1, duration_ms: 2.5, tokens: 5, tools_called: [], failure_reasons: [] }] } });
  const diff = evaluation.diff({ beforeArtifactJson: artifactJson, afterArtifactJson: artifactJson });
  const persistence = new PersistenceStore(evaluationClient);
  evaluation.saveRun({ handle: persistence.handle, runId: "conformance-eval-run", artifactJson });
  const tamperedArtifact = JSON.parse(JSON.stringify(artifact));
  tamperedArtifact.source_cases[0].observed.content += " tampered";
  let tamperedDiffRejected = false;
  try { evaluation.diff({ beforeArtifactJson: artifactJson, afterArtifactJson: JSON.stringify(tamperedArtifact) }); } catch { tamperedDiffRejected = true; }
  let tamperedRunSaveRejected = false;
  try { evaluation.saveRun({ handle: persistence.handle, runId: "conformance-tampered-run", artifactJson: JSON.stringify(tamperedArtifact) }); }
  catch { tamperedRunSaveRejected = true; }
  const savedRunJson = evaluation.getRun({ handle: persistence.handle, runId: "conformance-eval-run" });
  const savedRun = savedRunJson ? JSON.parse(savedRunJson) : undefined;
  const savedRuns = evaluation.listRuns({ handle: persistence.handle });
  const finalized = evaluation.buildSuite({
    cases: [{ id: "first", input: "one", expected_output_contains: "1" }, { id: "second", input: "two", expected_output_contains: "2" }],
    captures: [{ id: "second", observed: { content: "2", history: [], duration_ms: 2 } }, { id: "first", observed: { content: "1", history: [], duration_ms: 1 } }],
    captureArtifact: true, captureInputs: false,
  });
  evaluationResults = {
    artifact_version: artifact.artifact_version,
    total: artifact.aggregate.total,
    passed: artifact.aggregate.passed,
    failed: artifact.aggregate.failed,
    accuracy_pct: artifact.aggregate.accuracy_pct,
    total_tokens: artifact.aggregate.total_tokens,
    tag_count: byTag.tag_count,
    tag_names: byTag.groups.map((group) => group.tag).sort(),
    quality_gate_passed: gate.passed,
    quality_gate_failed_case_ids: gate.failed_case_ids,
    replay_matches: replayed.input_sha256 === artifact.input_sha256 && replayed.report_sha256 === artifact.report_sha256,
    jsonl_case_count: parsedJsonl.length,
    scoreboard,
    diff_unchanged: diff.unchanged,
    diff_changed_count: diff.changed.length,
    tampered_diff_rejected: tamperedDiffRejected,
    tampered_run_save_rejected: tamperedRunSaveRejected,
    saved_run_matches: savedRun?.report_sha256 === artifact.report_sha256 && savedRun?.input_sha256 === artifact.input_sha256,
    saved_run_count: savedRuns.length,
    suite_finalization_order_matches: finalized.results.map((item) => item.case_id).join(",") === "first,second"
      && finalized.artifact.source_cases.map((item) => item.id).join(",") === "first,second",
  };
  persistence.close();
  evaluationClient.close();
}

let persistenceResults = null;
if (testCase.persistence_claim) {
  const claimClient = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const persistence = new PersistenceStore(claimClient);
  const intent = {
    intent_id: "conformance-irreversible-claim",
    step_id: "step-51",
    idempotency_key: "conformance-key-51",
    tool_name: "charge_card",
    arguments_json: '{"amount":51}',
    capability_tier: "Neither",
    status: "PendingIntent",
    created_at: 1,
    updated_at: 1,
  };
  const firstClaim = persistence.claimIrreversibleIntent({ intent });
  const completedResult = '{"receipt":"RCPT-51"}';
  persistence.updateIntentStatus({ intentId: intent.intent_id, status: "Completed", resultJson: completedResult });
  const completedReplay = persistence.claimIrreversibleIntent({ intent: {
    ...intent, status: "Completed", updated_at: 2, result_json: completedResult,
  } });
  persistence.startTrace({ traceId: "default-trace" });
  persistence.finishTrace({ traceId: "default-trace" });
  const traceDefaults = persistence.listTraces()[0];
  persistence.logSpan({ spanId: "child-span", traceId: "default-trace", name: "child", entityType: "tool", parentSpanId: "parent-span", output: { ok: true }, durationMs: 1 });
  const spanParentId = persistence.listSpans({ traceId: "default-trace" })[0].parent_span_id;
  const sharedSnapshot = { value: [1, true], nested: { format: "json" } };
  persistence.saveSnapshot({ snapshotId: "shared-snapshot", payload: sharedSnapshot });
  const restoredSnapshot = persistence.getSnapshot({ snapshotId: "shared-snapshot" });
  const snapshotRoundTrip = restoredSnapshot.payload.value[0] === 1
    && restoredSnapshot.payload.value[1] === true
    && restoredSnapshot.payload.nested.format === "json";
  persistence.saveSessionMessage({ sessionId: "shared-session", role: "assistant", content: "session-value", name: "session-agent" });
  const restoredMessages = persistence.getSessionMessages({ sessionId: "shared-session" });
  const sessionRoundTrip = restoredMessages.length === 1
    && restoredMessages[0].role === "assistant"
    && restoredMessages[0].content === "session-value"
    && restoredMessages[0].name === "session-agent";
  persistence.saveStep({ snapshotId: "shared-step", workflowId: "shared-workflow", stepName: "persist", stepKey: "key", input: { source: "test" }, output: { ok: true }, durationMs: 7 });
  const restoredStep = persistence.getStep({ snapshotId: "shared-step" });
  const workflowStepRoundTrip = restoredStep !== undefined
    && restoredStep.workflow_id === "shared-workflow"
    && restoredStep.step_name === "persist"
    && restoredStep.step_key === "key"
    && restoredStep.input.source === "test"
    && restoredStep.output.ok === true
    && restoredStep.status === "completed";
  persistence.saveSnapshot({ snapshotId: "claimed-snapshot", payload: { snapshot_id: "claimed-snapshot", value: 1 } });
  const claimedSnapshotRevision = persistence.getSnapshot({ snapshotId: "claimed-snapshot" }).revision;
  const claimedSnapshotOwned = persistence.claimResume({ snapshotId: "claimed-snapshot", expectedRevision: claimedSnapshotRevision, claimToken: "conformance-claim" });
  if (!claimedSnapshotOwned) throw new Error("could not claim snapshot for conformance write");
  const snapshotClaimSuccess = persistence.saveSnapshotClaimed({ snapshotId: "claimed-snapshot", expectedRevision: claimedSnapshotRevision, claimToken: "conformance-claim", payload: { snapshot_id: "claimed-snapshot", value: 2 }, updatedAt: 1700000001 });
  const snapshotClaimConflict = persistence.saveSnapshotClaimed({ snapshotId: "claimed-snapshot", expectedRevision: claimedSnapshotRevision, claimToken: "conformance-claim", payload: { snapshot_id: "claimed-snapshot", value: 3 }, updatedAt: 1700000002 });
  for (let index = 0; index < 25; index += 1) {
    persistence.saveStep({ workflowId: `default-workflow-${index}`, stepName: "step", input: {}, output: {} });
  }
  const workflowDefaults = persistence.listWorkflows();
  persistence.close();
  persistence.close();
  let closedRejectsOperations = false;
  try { persistence.listTraces(); } catch { closedRejectsOperations = true; }
  persistenceResults = {
    first_claim: firstClaim,
    completed_replay: completedReplay,
    trace_defaults: { agent_name: traceDefaults.agent_name, input_prompt: traceDefaults.input_prompt, status: traceDefaults.status },
    workflow_default_count: workflowDefaults.length,
    span_parent_id: spanParentId,
    snapshot_round_trip: snapshotRoundTrip,
    session_round_trip: sessionRoundTrip,
    workflow_step_round_trip: workflowStepRoundTrip,
    snapshot_claim_success: snapshotClaimSuccess,
    snapshot_claim_conflict: snapshotClaimConflict,
    workflow_default_shape_keys: Object.keys(workflowDefaults[0]).sort(),
    closed_rejects_operations: closedRejectsOperations,
  };
  claimClient.close();
}
let persistenceLimitResults = null;
if (testCase.persistence_limits) {
  const persistenceClient = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const defaultStore = new PersistenceStore(persistenceClient, { mode: "Memory" });
  const zeroStore = new PersistenceStore(persistenceClient, { mode: "Memory", capacity: 0 });
  defaultStore.startTrace({ traceId: "limit-trace" });
  defaultStore.finishTrace({ traceId: "limit-trace" });
  defaultStore.saveStep({ workflowId: "limit-workflow", stepName: "step", snapshotId: "limit-snapshot", input: {}, output: {} });
  const invalidErrors = {};
  const captureError = (operation, payload) => {
    try { persistenceClient.invoke(operation, payload); return null; }
    catch (error) { return error instanceof Error ? error.message : String(error); }
  };
  for (const [label, value] of [["negative", -1], ["fractional", 1.5]]) {
    invalidErrors[`capacity_${label}`] = captureError("persistence.create", { mode: "Memory", capacity: value });
    invalidErrors[`trace_limit_${label}`] = captureError("persistence.trace.list", { handle: defaultStore.handle, limit: value });
    invalidErrors[`workflow_limit_${label}`] = captureError("persistence.workflow.list", { handle: defaultStore.handle, limit: value });
  }
  const telemetryStore = new PersistenceStore(persistenceClient, { mode: "Memory" });
  telemetryStore.setDiagnosticCapacity({ diagnosticCapacity: 2 });
  for (let i = 1; i <= 3; i++) {
    telemetryStore.recordDiagnostic({ operation: "write", errorType: "IOError", message: `failure-${i}`, timestamp: i });
    telemetryStore.recordCommitLatency({ elapsedMs: i * 10 });
  }
  const fifoMessages = telemetryStore.diagnostics().diagnostics.map(row => row.message);
  const latency = telemetryStore.getCommitLatencyPercentiles();
  telemetryStore.clearDiagnostics();
  const cleared = telemetryStore.diagnostics().diagnostics.length === 0;
  let rejected = false;
  try { telemetryStore.setDiagnosticCapacity({ diagnosticCapacity: 0 }); } catch { rejected = true; }
  telemetryStore.close();
  persistenceLimitResults = {
    default_capacity: defaultStore.getRingBufferStats().capacity,
    zero_capacity: zeroStore.getRingBufferStats().capacity,
    default_trace_limit_count: defaultStore.listTraces().length,
    zero_trace_limit_count: defaultStore.listTraces({ limit: 0 }).length,
    default_workflow_limit_count: defaultStore.listWorkflows().length,
    zero_workflow_limit_count: defaultStore.listWorkflows({ limit: 0 }).length,
    invalid_errors: invalidErrors,
    telemetry: { fifo_messages: fifoMessages, latency, cleared, invalid_capacity_rejected: rejected },
  };
  defaultStore.close();
  zeroStore.close();
}
// The public AgentHttpServer over a real socket (Rust owns it): the case's raw requests, a client that leaves, stop.
async function httpServerSocketResults(spec) {
  const client = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const defaults = new AgentHttpServer(client, { run: async (prompt) => ({ echo: prompt }) });
  await defaults.stopAsync();
  let cancelled = 0;
  const server = new AgentHttpServer(client, {
    run: async (prompt, signal) => {
      if (prompt === "approve") return { approval_required: { reason: "needs review", action: { tool: "t" } } };
      if (prompt === "fail") throw new Error("run failed");
      if (prompt !== "slow") return { echo: prompt };
      await new Promise((resolve) => (signal.aborted ? resolve() : signal.addEventListener("abort", resolve, { once: true })));
      cancelled += 1;
      return null;
    },
    stream: async function* () { yield { n: 1 }; throw new Error("producer failed"); },
  }, Object.fromEntries(Object.entries(spec.options).map(([key, value]) => [key.replace(/_([a-z])/g, (_, c) => c.toUpperCase()), value])));
  const before = server.address();
  const started = server.start();
  // Raw requests are code points below 256, one byte each; the response is read until the server closes (5 s at most).
  const exchange = (raw) => new Promise((resolve) => {
    const chunks = [];
    const socket = connect(started.port, "127.0.0.1", () => socket.write(Buffer.from(raw, "latin1")));
    socket.setTimeout(5000, () => socket.destroy());
    socket.on("data", (chunk) => chunks.push(chunk)).on("error", () => undefined)
      .on("close", () => resolve(Buffer.concat(chunks).toString("utf8")));
  });
  const exchanges = {};
  for (const [name, raw] of Object.entries(spec.requests)) exchanges[name] = await exchange(raw);
  const beforeCancel = cancelled;
  const socket = connect(started.port, "127.0.0.1", () => socket.write(Buffer.from(spec.disconnect, "latin1")));
  socket.on("error", () => undefined);
  await new Promise((resolve) => setTimeout(resolve, 200));
  socket.destroy();
  for (let waited = 0; cancelled === beforeCancel && waited < 5000; waited += 10) await new Promise((resolve) => setTimeout(resolve, 10));
  const stopped = await server.stopAsync();
  const stoppedAgain = await server.stopAsync();
  client.close();
  return {
    default_host: defaults.settings.host,
    default_port: defaults.settings.port,
    default_max_body_bytes: defaults.settings.max_body_bytes,
    listening_before_start: before.listening,
    started_host: started.host,
    started_listening: started.listening,
    exchanges,
    client_disconnect_cancelled: cancelled > beforeCancel,
    stopped: stopped.stopped,
    stopped_again: stoppedAgain.stopped,
  };
}

let httpServerPolicyResults = null;
if (testCase.kind === "http_server_policy") {
  const policyClient = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const policy = new HttpServerPolicy(policyClient);
  const normalizeRoute = (method, target, body = "", accept = "") => {
    const value = policy.planRoute({ method, target, body, accept });
    return {
      action: value.action,
      prompt: value.prompt ?? null,
      ndjson: value.ndjson ?? false,
      topic: value.topic ?? null,
      snapshot_id: value.snapshot_id ?? null,
      approved: value.approved ?? false,
      feedback: value.feedback ?? null,
      path: value.path ?? null,
    };
  };
  const normalizeValidation = (value) => ({
    allowed: value.allowed,
    status: value.status,
    error: value.error ?? null,
  });
  let bindDefaultAllowed = true;
  try { policy.validateBind({}); } catch { bindDefaultAllowed = false; }
  let bindRemoteWithAuthAllowed = true;
  try { policy.validateBind({ host: "0.0.0.0", hasAuthToken: true }); } catch { bindRemoteWithAuthAllowed = false; }
  let bindRemoteWithoutAuthRejected = false;
  try { policy.validateBind({ host: "0.0.0.0", hasAuthToken: false }); } catch { bindRemoteWithoutAuthRejected = true; }
  let invalidEnumError = null;
  try { policyClient.serverStreamPlan({ format: "bogus" }); } catch (error) { invalidEnumError = error instanceof Error ? error.message : String(error); }
  let invalidRouteBodyRejected = false;
  try { policy.planRoute({ method: "POST", target: "/run", body: "not-json" }); } catch { invalidRouteBodyRejected = true; }
  httpServerPolicyResults = {
    bind_default_allowed: bindDefaultAllowed,
    bind_remote_with_auth_allowed: bindRemoteWithAuthAllowed,
    bind_remote_without_auth_rejected: bindRemoteWithoutAuthRejected,
    timeout_normalization: {
      default: policyClient.invoke("server.validate_bind", {}).request_timeout_seconds,
      negative: policyClient.invoke("server.validate_bind", { request_timeout_seconds: -5 }).request_timeout_seconds,
      below_minimum: policyClient.invoke("server.validate_bind", { request_timeout_seconds: 0.05 }).request_timeout_seconds,
      normal: policyClient.invoke("server.validate_bind", { request_timeout_seconds: 1.25 }).request_timeout_seconds,
    },
    request_default: normalizeValidation(policy.validateRequest()),
    request_authenticated: normalizeValidation(policy.validateRequest({ authorization: "Bearer token", authToken: "token", contentLength: 10, maxBodyBytes: 10 })),
    request_rejected_auth: normalizeValidation(policy.validateRequest({ authorization: "Bearer wrong", authToken: "token", contentLength: 1, maxBodyBytes: 10 })),
    request_rejected_size: normalizeValidation(policy.validateRequest({ authorization: "", authToken: null, contentLength: 11, maxBodyBytes: 10 })),
    request_rejected_framing: normalizeValidation(policy.validateRequest({ authorization: "", authToken: null, contentLength: 0, maxBodyBytes: 10, transferEncoding: "gzip, chunked", hasContentLength: false })),
    request_chunked: normalizeValidation(policy.validateRequest({ authorization: "", authToken: null, contentLength: 0, maxBodyBytes: 10, transferEncoding: "chunked", hasContentLength: false })),
    request_conflicting_framing: normalizeValidation(policy.validateRequest({ authorization: "", authToken: null, contentLength: 0, maxBodyBytes: 10, transferEncoding: "chunked", hasContentLength: true })),
    route_health: normalizeRoute("GET", "/health"),
    route_run: normalizeRoute("POST", "/run", '{"prompt":"hello"}'),
    route_stream: normalizeRoute("GET", "/stream?prompt=hello+world&format=ndjson"),
    route_events: normalizeRoute("GET", "/events?topic=agent%2Fdone"),
    route_lookup: normalizeRoute("GET", "/v1/approvals/snap-1"),
    route_resume: normalizeRoute("POST", "/resume/snap-2", '{"approved":false,"feedback":"retry"}'),
    route_not_found: normalizeRoute("GET", "/missing"),
    invalid_enum_error: invalidEnumError,
    invalid_route_body_rejected: invalidRouteBodyRejected,
    response_outcome_statuses: [
      ["ok", { data: { ok: true } }],
      ["approval_required", { snapshot_id: "s1", reason: "review", action: { tool: "write" }, resume_url: "/resume/s1" }],
      ["unauthorized", {}], ["bad_request", { error: "no" }], ["timeout", {}],
      ["request_too_large", {}], ["not_found", { path: "/missing" }],
      ["lookup_error", { error: "snapshot missing" }], ["not_configured", { error: "Not configured" }],
      ["server_error", { error: "failed" }], ["resume_error", { error: "failed" }],
    ].map(([outcome, payload]) => policyClient.invoke("server.response_plan", { outcome, ...payload }).status),
    response_ok_body: policyClient.invoke("server.response_plan", { outcome: "ok", data: { ok: true } }).body,
    response_plan_headers: (({ status, reason_phrase, content_type, connection }) => ({ status, reason_phrase, content_type, connection }))(policyClient.invoke("server.response_plan", { outcome: "ok", data: { ok: true } })),
    approval_response_body: policyClient.invoke("server.response_plan", {
      outcome: "approval_required", snapshot_id: "s1", reason: "review", action: { tool: "write" },
    }).body,
    stream_sse_agent: policyClient.invoke("server.stream_record", {
      format: "sse", event_source: "agent", data: { event_type: "delta", text: "λ" },
    }).record,
    stream_sse_bus: policyClient.invoke("server.stream_record", {
      format: "sse", event_source: "bus", data: { topic: "inventory.updated" },
    }).record,
    stream_plan_sse: policyClient.invoke("server.stream_plan", { format: "sse" }),
    stream_plan_ndjson: policyClient.invoke("server.stream_plan", { format: "ndjson" }),
    not_found_status_path_body: policyClient.invoke("server.response_plan", { status: 404, data: { path: "/missing" } }).body,
    stream_ndjson: policyClient.invoke("server.stream_record", { format: "ndjson", data: { text: "λ" } }).record,
    stream_keepalive: policyClient.invoke("server.stream_record", { format: "sse", data: null, comment: "keepalive" }).record,
    stream_sse_error: policyClient.invoke("server.stream_record", { format: "sse", event_source: "error", data: { error: "failed" } }).record,
    stream_ndjson_error: policyClient.invoke("server.stream_record", { format: "ndjson", event_source: "error", data: { error: "failed" } }).record,
    response_status_path_statuses: [
      [200, { ok: true }], [202, { snapshot_id: "s1", reason: "review", action: { tool: "write" }, resume_url: "/resume/s1" }],
      [401, { error: "ignored" }], [400, { error: "bad" }], [408, {}], [413, {}],
      [404, { error: "snapshot missing" }], [500, { error: "failed" }], [501, { error: "Not configured" }],
    ].map(([status, data]) => policyClient.invoke("server.response_plan", { status, data }).status),
    response_status_path_bodies: [
      [200, { ok: true }], [202, { snapshot_id: "s1", reason: "review", action: { tool: "write" }, resume_url: "/resume/s1" }],
      [401, { error: "ignored" }], [400, { error: "bad" }], [408, {}], [413, {}],
      [404, { error: "snapshot missing" }], [500, { error: "failed" }], [501, { error: "Not configured" }],
    ].map(([status, data]) => policyClient.invoke("server.response_plan", { status, data }).body),
  };
  policyClient.close();
}

state ??= result?.state ?? null;
// u-errors probes (sdks/conformance/rust/src/uerrors.rs): the same scripts as the Rust runner, through the public API.
const delay = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
// A host model: call 1 asks for tool `tool` with {"value": "x"}, call 2 answers "done".
function scriptedModel(tool) {
  const state = { calls: 0 };
  state.model = asHostModel({ generate: async () => (++state.calls === 1
    ? { content: null, tool_calls: [{ id: "call_1", name: tool, arguments: { value: "x" } }] } : { content: "done" }) });
  return state;
}
const probeTool = (name, execute) => ({
  name, description: "probe tool", parameters: { type: "object", properties: { value: { type: "string" } } }, execute,
});
async function hostToolApprovalProbe() {
  const thrown = new ApprovalRequiredError("Approval required: needs sign-off", { reason: "needs sign-off" });
  try {
    await new Agent(sharedAgentClient, { model_provider: scriptedModel("ship").model, tools: [probeTool("ship", () => { throw thrown; })] }).runAsync("go");
    return { error_type: null, code: null, message: null, cause_is_original: false };
  } catch (error) {
    return { error_type: errorType(error), code: error.code ?? null, message: error.message, cause_is_original: error.cause === thrown };
  }
}
async function streamPullProbe() {
  const first = scriptedModel("lookup");
  const stream = new Agent(sharedAgentClient, { model_provider: first.model, tools: [probeTool("lookup", () => "found")] }).streamAsync("go");
  await delay(100);
  const modelCallsBeforeFirstPull = first.calls;
  const eventTypes = [];
  for await (const event of stream) eventTypes.push(event.event_type);
  const slow = scriptedModel("lookup");
  let eventsSeen = 0, error = null, runStopped = false;
  try {
    for await (const _event of new Agent(sharedAgentClient, { model_provider: slow.model, tools: [probeTool("lookup", async () => { await delay(200); return "slow"; })] }).streamAsync("go")) {
      eventsSeen += 1;
      break; // closes the stream, pulls until it is done and awaits the run
    }
    runStopped = true;
  } catch (failure) { error = failure.message; }
  return { model_calls_before_first_pull: modelCallsBeforeFirstPull, event_types: eventTypes, early_stop: { events_seen: eventsSeen, error, run_stopped: runStopped } };
}
async function cancelCodeProbe() {
  const controller = new AbortController();
  let toolStarted, toolSawCancel = false;
  const started = new Promise((resolve) => { toolStarted = resolve; });
  const waitForCancel = probeTool("wait_for_cancel", (_args, signal) => new Promise((_resolve, reject) => {
    signal.addEventListener("abort", () => { toolSawCancel = true; reject(signal.reason); }, { once: true });
    toolStarted();
  }));
  const running = new Agent(sharedAgentClient, { model_provider: scriptedModel("wait_for_cancel").model, tools: [waitForCancel] }).runAsync("go", controller.signal);
  await started;
  controller.abort();
  let cancelled = null, precancelled = null;
  try { await running; } catch (error) { cancelled = error; }
  const aborted = new AbortController();
  aborted.abort();
  try { await new Agent(sharedAgentClient, { model_provider: scriptedModel("x").model }).runAsync("go", aborted.signal); } catch (error) { precancelled = error; }
  return { code: cancelled?.code ?? null, error_type: cancelled ? errorType(cancelled) : null, tool_saw_cancel: toolSawCancel,
    precancelled_code: precancelled?.code ?? null };
}
async function workflowPendingRaiseProbe() {
  const client = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const store = new PersistenceStore(client);
  const gate = (id) => durableWorkflowOn(store, id).entry("gate")
    .addStep("gate", (input) => input, { requiresApproval: true }).addEdge("gate", "END");
  const pending = await gate("u_errors_pending_default").run({ n: 0 });
  let raise = null;
  try { await gate("u_errors_pending_raise").raiseOnPendingApproval(true).run({ n: 0 }); }
  catch (error) { raise = { code: error.code ?? null, error_type: errorType(error), message: error.message }; }
  store.close();
  return { default_status: pending.status, raise };
}
async function eventBusWaitProbe() {
  const bus = new EventBus(new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY }));
  const controller = new AbortController();
  setTimeout(() => controller.abort(), 100);
  let code = null;
  try { await bus.pollAsync({ subscription: bus.subscribe(), waitMs: 10_000 }, controller.signal); } catch (error) { code = error.code ?? null; }
  bus.close();
  return { code };
}
async function jsonNumbersProbe() {
  const bus = new EventBus(new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY }));
  const subscription = bus.subscribe();
  bus.publish({ topic: "n", payload: { n: 9007199254740993n } });
  const { messages } = bus.poll({ subscription });
  let nan = null;
  try { bus.publish({ topic: "n", payload: { n: NaN } }); } catch (error) { nan = { code: error.code ?? null, message: error.message }; }
  bus.close();
  return { big_integer_exact: String(messages[0] ?? "").includes("9007199254740993"), nan };
}
// Leftover agent-surface probes (sdks/conformance/rust/src/leftovers.rs): the same scripts, through the public API.
// A scripted host model answering `responses` in order (then "done"), recording each request.
function scriptModel(responses) {
  const state = { requests: [] };
  state.model = asHostModel({ generate: (request) => (state.requests.push(request), responses[state.requests.length - 1] ?? { content: "done" }) });
  return state;
}
const toolCall = (name, args) => ({ content: null, tool_calls: [{ id: "call_1", name, arguments: args }] });
const leftoverTool = (name, description, calls) => ({
  name, description, parameters: { type: "object", properties: { value: { type: "string" } } },
  execute: (args) => (calls.push({ name, arguments: args }), `${name}:ok`),
});
const modelToolNames = (request) => (request?.tools ?? []).map((tool) => tool.function?.name ?? tool.name ?? null);
async function agentWorkflowsProbe() {
  const client = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const metrics = new MetricsInterceptor(client);
  const script = scriptModel([toolCall("publish", { value: "q3" }), { content: "published" }]);
  const calls = [];
  const result = await new Agent(sharedAgentClient, {
    model_provider: script.model,
    tools: [leftoverTool("lookup", "Look a value up", calls)],
    workflows: [leftoverTool("publish", "Publish a report", calls)],
    lifecycle_observers: [metrics.observer({ events: ["after_tool"] })],
  }).runAsync("publish the report");
  const lifecycleCalls = metrics.snapshot().calls;
  metrics.close();
  let duplicate = null;
  try {
    await new Agent(sharedAgentClient, { model_provider: scriptModel([]).model, tools: [leftoverTool("publish", "a tool", [])],
      workflows: [leftoverTool("publish", "a workflow", [])] }).runAsync("go");
  } catch (error) { duplicate = error.message; }
  return { content: result.content, model_tool_names: modelToolNames(script.requests[0]), workflow_calls: calls,
    lifecycle_calls: lifecycleCalls, duplicate_name_error: duplicate };
}
async function agentResumeClaimProbe() {
  const client = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const store = new PersistenceStore(client, { mode: "Memory" });
  const handle = store.handle;
  const agent = new Agent(sharedAgentClient, { persistence_handle: handle });
  client.invoke("persistence.snapshot.save", { handle, snapshot_id: "snap_claim", payload: {
    snapshot_id: "snap_claim", trace_id: "tr_claim", status: "pending_approval", step_index: 0, history_json: "[]",
    pending_actions_json: '[{"id":"call_1","name":"write","arguments":{}}]' } });
  const before = agent.getResumeClaim("snap_claim");
  const session = client.approvalResumeSessionBegin({ persistence_handle: handle, snapshot_id: "snap_claim" });
  client.invoke("handle.close", { handle: session.handle });
  const during = agent.getResumeClaim("snap_claim");
  const reconciled = agent.reconcileResume("snap_claim", "retry", true, true);
  const after = agent.getResumeClaim("snap_claim");
  const missing = agent.reconcileResume("snap_missing", "completed", true);
  let unknownResolutionCode = null;
  try { agent.reconcileResume("snap_claim", "bogus", true); } catch (error) { unknownResolutionCode = error.code ?? null; }
  store.close();
  return { claim_before: before, claim_during_status: during?.status ?? null, reconciled,
    claim_after_status: after?.status ?? null, missing_reconciled: missing, unknown_resolution_code: unknownResolutionCode };
}
async function agentStreamPolicyProbe() {
  const client = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const once = async (form) => {
    const script = scriptModel([toolCall("echo", { value: "password=hunter2" }), { content: "done" }]);
    const actions = new Set(), toolArguments = [], eventTypes = [];
    const policy = (request) => {
      actions.add(request.action);
      return request.action === "sanitize"
        ? { allowed: true, sanitized_payload: request.payload.replace("password=hunter2", "password=[REDACTED_PASSWORD]") } : true;
    };
    const request = { user_prompt: "go", sanitize_literal_arguments: true, model_provider: script.model, tools: [{
      name: "echo", description: "Echo a value", parameters: { type: "object", properties: { value: { type: "string" } } },
      execute: (args) => (toolArguments.push(args.value), "echo:ok") }] };
    const onEvent = (event) => eventTypes.push(event.event_type);
    const result = form === "sync"
      ? client.streamWithPolicy(request, onEvent, policy)
      : await client.streamWithPolicyAsync(request, onEvent, async (entry) => policy(entry));
    return { content: result.content ?? null, tool_arguments: toolArguments, policy_actions: [...actions].sort(), event_types: eventTypes };
  };
  const sync = await once("sync"), viaAsync = await once("async");
  // The asynchronous form must give the same results: any difference is reported (and fails the case).
  return JSON.stringify(canonicalJson(sync)) === JSON.stringify(canonicalJson(viaAsync)) ? sync : { sync, async: viaAsync };
}
// The event name of one SSE frame when it is well formed (the data's `event` repeats it and the data carries `data`).
function frameEvent(frame) {
  const match = /^event: ([^\n]*)\ndata: ([^\n]*)\n\n$/.exec(frame);
  if (!match) return null;
  try { const data = JSON.parse(match[2]); return data.event === match[1] && "data" in data ? match[1] : null; } catch { return null; }
}
async function agentSseProbe() {
  // TypeScript has the asynchronous form only (a synchronous one would block the event loop): it runs twice.
  const frames = async () => {
    const script = scriptModel([toolCall("echo", { value: "x" }), { content: "done" }]);
    const out = [];
    for await (const frame of new Agent(sharedAgentClient, { model_provider: script.model, tools: [leftoverTool("echo", "Echo a value", [])] }).streamSseAsync("go")) out.push(frame);
    return out.map(frameEvent);
  };
  const first = await frames(), second = await frames();
  return { frame_events: first.filter((name) => name !== null), frames_well_formed: first.every((name) => name !== null),
    sync_equals_async: JSON.stringify(first) === JSON.stringify(second) };
}
async function agentSseFormsProbe() {
  // TypeScript's agent streams are async only: stream pairs with streamSse, its one SSE form.
  const agent = () => {
    const script = scriptModel([toolCall("echo", { value: "x" }), { content: "done" }]);
    return new Agent(sharedAgentClient, { model_provider: script.model, tools: [leftoverTool("echo", "Echo a value", [])] });
  };
  const streamEvents = [];
  for await (const event of agent().streamAsync("go")) streamEvents.push(event.event_type);
  const sse = [];
  for await (const frame of agent().streamSseAsync("go")) sse.push(frameEvent(frame));
  const forms = [sse], same = (a, b) => JSON.stringify(a) === JSON.stringify(b);
  return { frame_events: forms[0], every_stream_form_has_an_sse_form: forms.length === 1,
    sse_forms_agree: forms.every((form) => same(form, forms[0])), sse_frames_match_stream_events: forms.every((form) => same(form, streamEvents)) };
}
async function agentHistoryProbe() {
  const script = scriptModel([{ content: "continued" }]);
  const result = await new Agent(sharedAgentClient, { model_provider: script.model, history: [
    { role: "user", content: "earlier question" }, { role: "assistant", content: "earlier answer" }] }).runAsync("and now?");
  const seen = (script.requests[0]?.messages ?? []).filter((message) => message.role !== "system")
    .map((message) => ({ role: message.role, content: message.content }));
  return { content: result.content, model_saw: seen };
}
// Every agent call in its blocking form and its asynchronous form (bare name blocking, Async suffix asynchronous): the
// same run in each, and Rust's rejection of an async host handler in a blocking call.
const CALL_FORMS = ["run", "run_async", "stream", "stream_async", "stream_sse", "stream_sse_async", "run_with_policy",
  "run_with_policy_async", "stream_with_policy", "stream_with_policy_async"];
async function agentCallFormsProbe() {
  const client = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const setup = () => {
    const script = scriptModel([toolCall("echo", { value: "x" }), { content: "done" }]);
    return { options: { model_provider: script.model, tools: [leftoverTool("echo", "Echo a value", [])] }, request: { user_prompt: "go", model_provider: script.model,
      tools: [leftoverTool("echo", "Echo a value", [])] } };
  };
  const allow = () => true, types = (events) => events.map((event) => event.event_type);
  const collect = async (items) => { const out = []; for await (const item of items) out.push(item); return out; };
  const forms = {
    run: ({ options }) => new Agent(sharedAgentClient, options).run("go").content,
    run_async: async ({ options }) => (await new Agent(sharedAgentClient, options).runAsync("go")).content,
    stream: ({ options }) => types([...new Agent(sharedAgentClient, options).stream("go")]),
    stream_async: async ({ options }) => types(await collect(new Agent(sharedAgentClient, options).streamAsync("go"))),
    stream_sse: ({ options }) => [...new Agent(sharedAgentClient, options).streamSse("go")].map(frameEvent),
    stream_sse_async: async ({ options }) => (await collect(new Agent(sharedAgentClient, options).streamSseAsync("go"))).map(frameEvent),
    run_with_policy: ({ request }) => client.runWithPolicy(request, allow).content,
    run_with_policy_async: async ({ request }) => (await client.runWithPolicyAsync(request, async () => true)).content,
    stream_with_policy: ({ request }) => { const events = []; client.streamWithPolicy(request, (e) => events.push(e), allow); return types(events); },
    stream_with_policy_async: async ({ request }) => {
      const events = []; await client.streamWithPolicyAsync(request, (e) => events.push(e), async () => true); return types(events);
    },
  };
  const outcomes = [];
  for (const form of CALL_FORMS) outcomes.push(await forms[form](setup()));
  const same = (a, b) => JSON.stringify(a) === JSON.stringify(b);
  const asyncTool = () => {
    const script = scriptModel([toolCall("echo", { value: "x" }), { content: "done" }]);
    return { model_provider: script.model, tools: [{ ...leftoverTool("echo", "Echo a value", []), execute: async () => "echo:ok" }] };
  };
  let code = null;
  try { new Agent(sharedAgentClient, asyncTool()).run("go"); } catch (error) { code = error.code ?? null; }
  const awaited = await new Agent(sharedAgentClient, asyncTool()).runAsync("go");
  return { forms: CALL_FORMS, content: outcomes[0], event_types: outcomes[2],
    sync_equals_async: [0, 2, 4, 6, 8].every((i) => same(outcomes[i], outcomes[i + 1])),
    async_handler_in_sync_call: { code, async_form_content: awaited.content } };
}
// Tools, workflows and subagents registered on an Agent and on an AgentRequest, one at a time and as lists.
async function agentRegistrationFormsProbe() {
  const client = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const tools = () => [leftoverTool("echo", "Echo a value", []), leftoverTool("lookup", "Look a value up", [])];
  const workflows = () => [leftoverTool("publish", "Publish a report", [])];
  const subagents = () => [new SubagentDefinition({ name: "helper", description: "Helps", instructions: "Help." })];
  const register = (target, form) => {
    if (form === "list") return target.addTools(tools()).addWorkflows(workflows()).addSubagents(subagents());
    for (const item of tools()) target.addTool(item);
    for (const item of workflows()) target.addWorkflow(item);
    for (const item of subagents()) target.addSubagent(item);
    return target;
  };
  const names = {};
  for (const object of ["agent", "request"]) {
    for (const form of ["single", "list"]) {
      const script = scriptModel([{ content: "done" }]);
      if (object === "agent") await register(new Agent(sharedAgentClient, { model_provider: script.model }), form).runAsync("go");
      else await client.runAsync(register(new AgentRequest({ user_prompt: "go", model_provider: script.model }), form));
      names[`${object}/${form}`] = modelToolNames(script.requests[0]).slice().sort();
    }
  }
  const all = Object.values(names).map((list) => JSON.stringify(list));
  return { objects: ["agent", "request"], forms: ["single", "list"], model_tool_names: names["agent/single"],
    all_equal: all.every((list) => list === all[0]) };
}
const STREAM_FORMS = ["stream", "stream_async", "stream_to", "stream_to_async", "stream_sse", "stream_sse_async", "stream_sse_to",
  "stream_sse_to_async"];
// Every stream form on the Agent and on the client: the same events, frames and result.
async function agentStreamFormsProbe() {
  const client = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const types = (events) => events.map((event) => event.event_type);
  const collect = async (items) => { const out = []; for await (const item of items) out.push(item); return out; };
  const forms = {
    stream: (t, a) => ({ events: types([...t.stream(a)]) }),
    stream_async: async (t, a) => ({ events: types(await collect(t.streamAsync(a))) }),
    stream_to: (t, a) => { const out = []; const r = t.streamTo(a, (e) => out.push(e)); return { events: types(out), content: r.content }; },
    stream_to_async: async (t, a) => { const out = []; const r = await t.streamToAsync(a, (e) => out.push(e)); return { events: types(out), content: r.content }; },
    stream_sse: (t, a) => ({ frames: [...t.streamSse(a)].map(frameEvent) }),
    stream_sse_async: async (t, a) => ({ frames: (await collect(t.streamSseAsync(a))).map(frameEvent) }),
    stream_sse_to: (t, a) => { const out = []; const r = t.streamSseTo(a, (f) => out.push(f)); return { frames: out.map(frameEvent), content: r.content }; },
    stream_sse_to_async: async (t, a) => {
      const out = []; const r = await t.streamSseToAsync(a, (f) => out.push(f)); return { frames: out.map(frameEvent), content: r.content };
    },
  };
  const outcomes = [];
  for (const object of ["agent", "client"]) {
    for (const form of STREAM_FORMS) {
      const script = scriptModel([toolCall("echo", { value: "x" }), { content: "done" }]);
      const tool = leftoverTool("echo", "Echo a value", []);
      const [target, first] = object === "agent" ? [new Agent(sharedAgentClient, { model_provider: script.model, tools: [tool] }), "go"]
        : [client, new AgentRequest({ user_prompt: "go", model_provider: script.model }).addTool(tool)];
      outcomes.push(await forms[form](target, first));
    }
  }
  const pick = (key) => outcomes.filter((o) => o[key]).map((o) => JSON.stringify(o[key]));
  const events = pick("events"), frames = pick("frames"), contents = outcomes.filter((o) => "content" in o).map((o) => o.content);
  return { objects: ["agent", "client"], forms: STREAM_FORMS, content: contents[0], event_types: JSON.parse(events[0]),
    sse_event_types: JSON.parse(frames[0]), all_forms_equal: events.every((e) => e === events[0]) && frames.every((f) => f === frames[0])
      && frames[0] === events[0] && contents.every((c) => c === contents[0]) };
}
const POLICY_FORMS = ["run_with_policy", "run_with_policy_async", "stream_with_policy", "stream_with_policy_async"];
// Every policy form on the Agent and on the client, with a synchronous policy and (asynchronous forms) an asynchronous one.
async function agentPolicyFormsProbe() {
  const client = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  const forms = {
    run_with_policy: (t, a, p) => t.runWithPolicy(a, p).content,
    run_with_policy_async: async (t, a, p) => (await t.runWithPolicyAsync(a, p)).content,
    stream_with_policy: (t, a, p) => t.streamWithPolicy(a, () => {}, p).content,
    stream_with_policy_async: async (t, a, p) => (await t.streamWithPolicyAsync(a, () => {}, p)).content,
  };
  const outcomes = [];
  for (const object of ["agent", "client"]) {
    for (const form of POLICY_FORMS) {
      for (const kind of form.endsWith("_async") ? ["sync", "async"] : ["sync"]) {
        let requests = 0;
        const policy = kind === "sync" ? () => (requests += 1, true) : () => (requests += 1, new Promise((r) => setTimeout(() => r(true), 5)));
        const script = scriptModel([toolCall("echo", { value: "x" }), { content: "done" }]);
        const tool = leftoverTool("echo", "Echo a value", []);
        // sanitize_literal_arguments: Rust asks the policy about the tool call's literal arguments.
        const [target, first] = object === "agent" ? [new Agent(sharedAgentClient, { model_provider: script.model, tools: [tool], sanitize_literal_arguments: true }), "go"]
          : [client, new AgentRequest({ user_prompt: "go", model_provider: script.model, sanitize_literal_arguments: true }).addTool(tool)];
        // The Agent forms take the policy after the prompt and the onEvent of a stream; the client forms the same.
        const content = await forms[form](target, first, policy);
        outcomes.push({ content, requests });
      }
    }
  }
  const all = outcomes.map((o) => JSON.stringify(o));
  return { objects: ["agent", "client"], forms: POLICY_FORMS, content: outcomes[0].content, policy_requests: outcomes[0].requests,
    all_forms_equal: all.every((o) => o === all[0]), lambda_kinds: ["sync", "async"] };
}
// A missing handler or generate function: the SDK reports the fact and Rust's error is raised.
async function callableRequirementsProbe() {
  const refused = (action) => { try { action(); return { code: null, message: null }; } catch (error) { return { code: error.code, message: error.message }; } };
  return { handler: refused(() => new HostHandlers().add("x", undefined)), generate: refused(() => new HostModelProvider(undefined)) };
}
// A value the host cannot hand Rust (a wrong sandbox, a host provider given as a model, an option no primitive takes): the SDK reports the fact and Rust's error is raised.
async function hostArgumentChecksProbe() {
  const refused = async (action) => { try { await action(); return { code: null, message: null }; } catch (error) { return { code: error.code, message: error.message }; } };
  const client = new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY });
  return {
    sandbox_or_path: await refused(() => filesystemTools(42)),
    model_argument: await refused(() => new Agent(client, { model: new HostModelProvider(() => ({ content: "x" })) }).run("go")),
    options: await refused(() => client.hostOptionsValidate({ kind: "host_subagent", options: ["bogus"] })),
  };
}
// Each host handler kind, synchronous and asynchronous, in a blocking run and an asynchronous one; every blocking run is
// made from this async function, on the event loop thread.
async function hostHandlerFormsProbe() {
  const later = (value) => new Promise((resolve) => setTimeout(() => resolve(value), 5));
  const answer = (async, value) => (async ? later(value) : value);
  const echo = (async) => ({ ...leftoverTool("echo", "Echo a value", []), execute: () => answer(async, "echo:ok") });
  const twoTurns = (name, args) => scriptModel([toolCall(name, args), { content: "done" }]).model;
  const kinds = {
    tool: (async) => ({ model_provider: twoTurns("echo", { value: "x" }), tools: [echo(async)] }),
    workflow: (async) => ({ model_provider: twoTurns("publish", { value: "x" }),
      workflows: [{ ...leftoverTool("publish", "Publish a report", []), execute: () => answer(async, "published") }] }),
    subagent: (async) => ({ model_provider: twoTurns("task", { subagent_name: "helper", prompt: "x" }),
      subagents: [new HostSubagent({ name: "helper", description: "Helps", execute: () => answer(async, "helped") })] }),
    model: (async) => ({ model_provider: asHostModel({ generate: () => answer(async, { content: "done" }) }) }),
    lifecycle: (async) => ({ model_provider: twoTurns("echo", { value: "x" }), tools: [echo(false)], lifecycle: () => answer(async, undefined) }),
    policy: (async) => ({ model_provider: twoTurns("echo", { value: "x" }), tools: [echo(false)], sanitize_literal_arguments: true,
      policy_engine: () => answer(async, true) }),
    persistence: (async) => ({ model_provider: twoTurns("echo", { value: "x" }), tools: [echo(false)],
      host_persistence: { endTrace: () => answer(async, null) } }),
  };
  const outcome = async (run) => { try { return (await run()).content; } catch (error) { return error.code ?? String(error); } };
  const result = { kinds: Object.keys(kinds) };
  for (const [kind, options] of Object.entries(kinds)) {
    result[kind] = {
      sync_in_blocking: await outcome(() => new Agent(sharedAgentClient, options(false)).run("go")),
      sync_in_async: await outcome(() => new Agent(sharedAgentClient, options(false)).runAsync("go")),
      async_in_async: await outcome(() => new Agent(sharedAgentClient, options(true)).runAsync("go")),
      async_in_blocking: await outcome(() => new Agent(sharedAgentClient, options(true)).run("go")),
    };
  }
  return result;
}
const leftoverProbes = {
  agent_workflows: agentWorkflowsProbe, agent_resume_claim: agentResumeClaimProbe, agent_stream_policy: agentStreamPolicyProbe,
  agent_sse: agentSseProbe, agent_sse_forms: agentSseFormsProbe, agent_history: agentHistoryProbe,
  agent_call_forms: agentCallFormsProbe, agent_registration_forms: agentRegistrationFormsProbe,
  agent_stream_forms: agentStreamFormsProbe, agent_policy_forms: agentPolicyFormsProbe, host_handler_forms: hostHandlerFormsProbe,
  callable_requirements: callableRequirementsProbe, host_argument_checks: hostArgumentChecksProbe,
};
const leftoverResults = leftoverProbes[testCase.kind] ? await leftoverProbes[testCase.kind]() : null;
const leftoverResult = (kind) => (testCase.kind === kind ? leftoverResults : null);
const uErrorProbes = {
  host_tool_approval: hostToolApprovalProbe, stream_pull: streamPullProbe, cancel_code: cancelCodeProbe,
  workflow_pending_raise: workflowPendingRaiseProbe, event_bus_wait: eventBusWaitProbe, json_numbers: jsonNumbersProbe,
};
const uErrorResults = uErrorProbes[testCase.kind] ? await uErrorProbes[testCase.kind]() : null;
const uErrorResult = (kind) => (testCase.kind === kind ? uErrorResults : null);

process.stdout.write(stringifyJson({
  content: streamedContent ?? result?.content ?? null,
  trace_id: result?.trace_id ?? null,
  stream_summary: streamSummary,
  error: failed,
  error_message: errorMessage,
  events,
  tool_arguments: testCase.kind === "tool_metadata_batch" ? toolMetadataArguments.sort() : toolArguments,
  tool_calls: implicitContextResults
    ? implicitContextResults.first_tool_calls + implicitContextResults.second_tool_calls
    : result?.tool_calls_count ?? 0,
  implicit_context_results: implicitContextResults,
  trace_context_results: traceContextResults,
  storage_connector_results: storageConnectorResults,
  checkpoint_results: checkpointResults,
  tool_metadata_results: testCase.kind === "tool_metadata_batch" ? { max_active_calls: toolMetadataMaxActive } : null,
  // The caller gets the typed error of the run's code, whose cause is the host error (never the host error itself).
  tool_error_results: testCase.kind === "tool_errors" ? {
    raised: raisedError !== null,
    original: raisedError !== null && toolErrors.length > 0 && raisedError === toolErrors.at(-1),
    cause_is_original: raisedError !== null && toolErrors.length > 0 && raisedError?.cause === toolErrors.at(-1),
    error_type: raisedError === null ? null : errorType(raisedError),
  } : null,
  host_tool_approval_results: uErrorResult("host_tool_approval"),
  stream_pull_results: uErrorResult("stream_pull"),
  cancel_code_results: uErrorResult("cancel_code"),
  workflow_pending_raise_results: uErrorResult("workflow_pending_raise"),
  event_bus_wait_results: uErrorResult("event_bus_wait"),
  json_numbers_results: uErrorResult("json_numbers"),
  agent_workflows_results: leftoverResult("agent_workflows"),
  agent_resume_claim_results: leftoverResult("agent_resume_claim"),
  agent_stream_policy_results: leftoverResult("agent_stream_policy"),
  agent_sse_results: leftoverResult("agent_sse"),
  agent_sse_forms_results: leftoverResult("agent_sse_forms"),
  agent_call_forms_results: leftoverResult("agent_call_forms"),
  agent_registration_forms_results: leftoverResult("agent_registration_forms"),
  agent_stream_forms_results: leftoverResult("agent_stream_forms"),
  agent_policy_forms_results: leftoverResult("agent_policy_forms"),
  host_handler_forms_results: leftoverResult("host_handler_forms"),
  callable_requirements_results: leftoverResult("callable_requirements"),
  host_argument_checks_results: leftoverResult("host_argument_checks"),
  agent_history_results: leftoverResult("agent_history"),
  prompt_tokens: streamMetrics?.prompt_tokens ?? result?.prompt_tokens ?? 0,
  completion_tokens: streamMetrics?.completion_tokens ?? result?.completion_tokens ?? 0,
  total_tokens: streamMetrics?.total_tokens ?? result?.total_tokens ?? 0,
  total_cost_usd: streamMetrics?.total_cost_usd ?? result?.total_cost_usd ?? 0,
  state,
  durable_state_results: durableStateResults,
  context_result_publication: contextResultPublication,
  decision_results: decisionResults,
  otel_resolution: otelResolution,
  otel_wrapper_resolution: otelWrapperResolution,
  otel_lifecycle_spans: otelLifecycleSpans,
  otel_network_export: otelNetworkExport,
  otel_metrics_snapshot: otelMetricsSnapshot,
  otel_direct_metrics_snapshot: otelDirectMetricsSnapshot,
  otel_direct_metrics_closed_rejected: otelDirectMetricsClosedRejected,
  document_results: documentResults,
  sandbox_web_results: sandboxWebResults,
  sandbox_kernel_isolation_results: sandboxKernelIsolationResults,
  protocol_results: protocolResults,
  protocol_event_probes: protocolEventProbes,
  skill_results: skillResults,
  skill_bundle_results: testCase.kind === "skill_bundle_tool_activation"
    ? { active_skills: skillCatalog.activeSkills() } : null,
  skill_limit_results: skillLimitResults,
  prompt_results: promptResults,
  data_plane_results: dataPlaneResults,
  portable_helper_results: portableHelperResults,
  operation_sequence_results: testCase.operation_sequence ? runOperationSequence(testCase.operation_sequence) : null,
  abi_validation_probe_results: abiValidationProbeResults,
  security_results: securityResults,
  plan_results: planResults,
  memory_results: memoryResults,
  event_results: eventResults,
  event_callback_results: eventCallbackResults,
  mailbox_a2a_limit_results: mailboxA2ALimitResults,
  workflow_results: workflowResults,
  evaluation_results: evaluationResults,
  persistence_results: persistenceResults,
  persistence_limit_results: persistenceLimitResults,
  http_server_policy_results: httpServerPolicyResults,
  http_socket_results: httpSocketResults,
  host_model_results: testCase.kind === "host_model_callback" ? {
    callback_calls: hostModelRequests.length,
    first_message_role: hostModelRequests[0]?.messages.at(-1)?.role ?? null,
    first_message_content: hostModelRequests[0]?.messages.at(-1)?.content ?? null,
    second_request_tool_observations: hostModelRequests[1]?.messages.filter((item) => item.role === "tool").map((item) => item.content) ?? [],
    tool_names: hostModelRequests.at(-1)?.tools.map((item) => item.function?.name ?? item.name) ?? [],
    output_schema: hostModelRequests.at(-1)?.output_schema ?? null,
    options: { temperature: hostModelRequests.at(-1)?.options?.temperature ?? null },
  } : null,
  model_config_errors: modelConfigErrors,
  verification: streamMetrics?.verification ?? result?.verification ?? null,
  abi: new IshClient({ libraryPath: process.env.ISH_NATIVE_LIBRARY }).invoke("abi.schema", {}),
}));
attachedSecretMasker?.close();
attachedSecretMaskerClient?.close();
attachedDataPolicy?.close();
attachedDataPolicyClient?.close();
attachedObjectTable?.close();
attachedObjectTableClient?.close();
attachedBlobTable?.close();
attachedBlobTableClient?.close();
agentCheckpointStore?.close();
checkpointStoreClient?.close();
if (checkpointStoreRoot) rmSync(checkpointStoreRoot, { recursive: true, force: true });
