import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { ACPServer, A2ARouter, AGUIEvent, AGUIStream, Agent, AgentsMdMemory, AsyncDelegationFleet, AsyncJobStore, BlobTable, BM25Index, BoundedMailbox, captureEnvironmentFingerprint, ContextOffloader, ContextStore, DataPlanePolicy, DecisionsClient, DocumentIndex, DurableWorkflow, EvaluationClient, EventBus, HostObjectTable, HostSubagent, HttpServerPolicy, IshClient, LwwScratchpad, McpServer, McpTransportClient, MemoryStore, Metrics, MetricsInterceptor, ModelCascade, ObjectTable, OTelGenAIInterceptor, OTelInterceptor, PermissionsManager, PersistenceStore, RunnerCheckpointStore, Plan, PromptAssembler, Sandbox, SecretMasker, SecurityClient, SkillCatalog, verifyEnvironmentIntegrity, WorkflowStepApprovalRequiredError, fetchPage, markPromptCacheable, webAgentTools } from "../../typescript/dist/index.js";

const testCase = JSON.parse(process.env.ISH_CONFORMANCE_CASE_FILE
  ? readFileSync(process.env.ISH_CONFORMANCE_CASE_FILE, "utf8")
  : process.env.ISH_CONFORMANCE_CASE_JSON);
const canonicalJson = (value) => Array.isArray(value)
  ? value.map(canonicalJson)
  : value && typeof value === "object"
    ? Object.fromEntries(Object.keys(value).sort().map((key) => [key, canonicalJson(value[key])]))
    : value;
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
const model = testCase.kind === "host_model_callback"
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
if (!testCase.providers && testCase.temperature !== null) model.temperature = testCase.temperature;
let sharedContext = null;
if (["portable_subagent_nested", "portable_subagent_depth", "context_result_publication"].includes(testCase.kind)) {
  const contextClient = new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY });
  sharedContext = new ContextStore(contextClient);
  for (const [key, value] of Object.entries(testCase.initial_source_data ?? {})) sharedContext.set(key, value);
}
const traceStoreClient = testCase.kind === "agent_trace_context"
  ? new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY }) : null;
const agentTraceConnector = testCase.storage_connector_test ? createConformanceStorageConnector() : null;
const agentTraceStore = traceStoreClient
  ? agentTraceConnector
    ? PersistenceStore.fromConnector(traceStoreClient, agentTraceConnector, { mode: "Memory" })
    : new PersistenceStore(traceStoreClient, { mode: "Memory" })
  : null;
const checkpointStoreClient = ["agent_checkpoint", "agent_checkpoint_stream"].includes(testCase.kind) || testCase.agent_checkpoint_reconcile
  ? new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY }) : null;
const checkpointStoreRoot = checkpointStoreClient ? mkdtempSync(join(tmpdir(), "ish-conformance-checkpoint-store-")) : null;
const agentCheckpointStore = checkpointStoreClient
  ? new RunnerCheckpointStore(checkpointStoreClient, join(checkpointStoreRoot, "runner-checkpoint.sqlite"))
  : null;

const asyncFleet = testCase.kind === "async_delegation"
  ? new AsyncDelegationFleet(new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY }), {
    worker: async (prompt) => `done:${prompt}`,
  })
  : null;
const planningClient = testCase.kind === "plan_agent_tool"
  ? new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY })
  : null;
const planningPlan = planningClient ? new Plan(planningClient) : null;
const portableMemoryClient = testCase.memory_store
  ? new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY })
  : null;
const durableMemoryRoot = testCase.durable_memory ? mkdtempSync(join(tmpdir(), "ish-conformance-memory-db-")) : null;
const durableMemoryPersistence = testCase.durable_memory && portableMemoryClient
  ? new PersistenceStore(portableMemoryClient, { path: join(durableMemoryRoot, "memory.sqlite3"), mode: "DiskSync" })
  : null;
const skillClient = ["skill_tool_activation", "skill_tool_roundtrip", "skill_bundle_tool_activation"].includes(testCase.kind)
  ? new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY })
  : null;
const skillCatalog = skillClient ? new SkillCatalog(skillClient) : null;
if (skillCatalog) skillCatalog.register("incident-review", "Review incident evidence", "Use the timestamped source notes.");
const skillReferenceRoot = testCase.kind === "skill_tool_roundtrip"
  ? mkdtempSync(join(tmpdir(), "ish-conformance-agent-skill-")) : null;
if (skillCatalog && skillReferenceRoot) {
  const skillDir = join(skillReferenceRoot, "field-guide");
  const referenceDir = join(skillDir, "references");
  mkdirSync(referenceDir, { recursive: true });
  writeFileSync(join(skillDir, "SKILL.md"), "---\nname: field-guide\ndescription: Read trace detail\n---\n# Field Guide\nUse trace ids.\n", "utf8");
  writeFileSync(join(referenceDir, "trace.md"), "trace-id: span-7\n", "utf8");
  skillCatalog.addSearchPath(skillReferenceRoot);
}
const virtualizationClient = testCase.kind === "auto_virtualize_large_tool_output"
  ? new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY })
  : null;
const virtualizationBlobTable = virtualizationClient ? new BlobTable(virtualizationClient) : null;
const portableMemory = portableMemoryClient ? new MemoryStore(
  portableMemoryClient, "team",
  durableMemoryPersistence ? { persistence: durableMemoryPersistence, namespace: "conformance-memory-user-a" } : undefined,
) : null;
if (portableMemory) {
  portableMemory.store("default-note", "Remember the shared API.");
  portableMemory.store("invoice", "Quartz ledger invoice INV-42.", "project");
  portableMemory.store("empty-scope-note", "A deliberate empty scope.", "");
}
const configuredTools = [
  ...(testCase.kind === "skill_bundle_tool_activation" ? [skillCatalog.bindTool({
    name: "review_document",
    description: "Review a case document.",
    parameters: { type: "object", properties: { case_id: { type: "string" } }, required: ["case_id"] },
    execute: ({ case_id }) => { toolArguments.push(case_id); return "bundle-tool-result"; },
  }, "incident-review")] : []),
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
  ...(asyncFleet?.tools() ?? []),
  ...(portableMemory?.agentTools() ?? []),
  ...(planningPlan?.agentTools() ?? []),
];
if (testCase.kind === "duplicate_tool_names") {
  let errorMessage = null;
  let duplicateAgent;
  try {
    duplicateAgent = new Agent({ model, tools: [
      { name: "duplicate_lookup", execute: ({ value }) => value },
      { name: "duplicate_lookup", execute: ({ value }) => value },
    ] });
    await duplicateAgent.run("validate tool declarations");
  } catch (error) {
    errorMessage = error instanceof Error ? error.message : String(error);
  } finally {
    duplicateAgent?.close();
  }
  const abi = new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY }).invoke("abi.schema", {});
  await new Promise((resolve) => process.stdout.write(JSON.stringify({
    content: null, stream_summary: null, error: errorMessage !== null, error_message: errorMessage,
    events: [], tool_arguments: [], tool_calls: 0, abi,
  }), resolve));
  process.exit(0);
}
const agentInstructions = testCase.omit_system_prompt
  ? undefined
  : [
    "Follow the user instruction exactly.",
    portableMemory?.systemPromptBlock(),
  ]
    .filter(Boolean).join("\n\n");
const attachedSecretMaskerClient = testCase.kind === "secret_masker_attachment"
  ? new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY }) : null;
const attachedSecretMasker = attachedSecretMaskerClient
  ? new SecretMasker(attachedSecretMaskerClient, ["private-token-456"]) : null;
const attachedDataPolicyClient = testCase.kind === "data_policy_handle_attachment"
  ? new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY }) : null;
const attachedDataPolicy = attachedDataPolicyClient
  ? new DataPlanePolicy(attachedDataPolicyClient, { maskSecrets: true, maskPii: true }) : null;
const attachedObjectTableClient = ["object_table_handle_resolution", "object_table_binary_reference_resolution"].includes(testCase.kind)
  ? new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY }) : null;
const attachedObjectTable = attachedObjectTableClient ? new ObjectTable(attachedObjectTableClient) : null;
if (attachedObjectTable) {
  const payload = testCase.object_table_payload_bytes ? Uint8Array.from(testCase.object_table_payload_bytes) : testCase.object_table_payload;
  const reference = attachedObjectTable.store(payload);
  if (reference !== testCase.object_table_reference) throw new Error(`object table reference mismatch: ${reference}`);
}
const attachedBlobTableClient = testCase.kind === "blob_table_reference_resolution"
  ? new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY }) : null;
const attachedBlobTable = attachedBlobTableClient
  ? new BlobTable(attachedBlobTableClient, testCase.storage_path) : null;
if (attachedBlobTable) {
  const payload = testCase.blob_payload_bytes ? Uint8Array.from(testCase.blob_payload_bytes) : testCase.blob_payload;
  const reference = attachedBlobTable.store(payload).reference;
  if (reference !== testCase.blob_reference) throw new Error(`blob table reference mismatch: ${reference}`);
}
let agent = new Agent({
  name: testCase.agent_name ?? "agent",
  model,
  speculative_draft_model: testCase.kind === "speculative_prefetch" ? {
    provider: "openai_chat", name: "draft-model", base_url: process.env.ISH_CONFORMANCE_MOCK_URL,
    api_key: "conformance-test-key", retry_attempts: 0, temperature: 0,
  } : undefined,
  speculative_gate: "read_only",
  sanitize_literal_arguments: testCase.sanitize_literal_arguments,
  known_secrets: testCase.known_secrets,
  secret_masker_handle: attachedSecretMasker?.handle,
  data_policy_handle: attachedDataPolicy?.handle,
  object_table_handle: attachedObjectTable?.getHandle(),
  blob_table_handle: attachedBlobTable?.getHandle(),
  sanitize_literal_arguments: testCase.sanitize_literal_arguments,
  sovereign: testCase.sovereign,
  policy_engine: testCase.kind === "literal_argument_sanitization"
    ? (request) => request.action === "sanitize"
      ? { allowed: true, sanitized_payload: String(request.payload ?? "").replace("password=hunter2", "password=[REDACTED_PASSWORD]") }
      : { allowed: true }
    : undefined,
  approved_actions: testCase.agent_options?.approved_actions,
  context: sharedContext ?? undefined,
  skill_catalog: skillCatalog ?? undefined,
  max_active_skills: skillCatalog ? 1 : undefined,
  persistence_handle: agentTraceStore?.handle ?? agentCheckpointStore?.handle,
  ...(agentInstructions === undefined ? {} : { instructions: agentInstructions }),
  max_turns: testCase.max_turns,
  timeout: testCase.timeout,
  context_window_tokens: testCase.context_window_tokens,
  max_unfolded_calls: testCase.max_unfolded_calls,
  max_depth: testCase.max_depth,
  pass_by_reference: testCase.pass_by_reference,
  auto_virtualize: testCase.auto_virtualize,
  virtualize_threshold: testCase.virtualize_threshold,
  context_offload: testCase.context_offload,
  blob_table_handle: attachedBlobTable?.getHandle() ?? virtualizationBlobTable?.getHandle(),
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
});

let result;
let failed = false;
let errorMessage = null;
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
if (["fractional_model_options", "model_option_probes"].includes(testCase.kind)) {
  const configClient = new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY });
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
  const configClient = new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY });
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
    result = await agent.run(testCase.user_prompt ?? "Return the expected response.", testCase.agent_options);
    failed = false;
    errorMessage = "provider failure was expected";
  } catch (error) {
    failed = true;
    errorMessage = error instanceof Error ? error.message : String(error);
  }
  const before = agentCheckpointStore.get(runId);
  if (!before) throw new Error("provider failure did not persist a runner checkpoint");
  const sequence = before.sequence + 1;
  const state = {
    checkpoint_version: 1,
    sequence,
    conformance: "verified",
    details: { mode: "explicit-reconciliation" },
  };
  const after = agentCheckpointStore.reconcile(runId, before.revision, sequence, state);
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
    for await (const event of agent.stream(prompt, options))
      if (event.event_type === "done") firstContent = event.data?.content;
    for await (const event of agent.stream(prompt, { ...options, resume_checkpoint: true }))
      if (event.event_type === "done") {
        resumedContent = event.data?.content;
        result = event.data;
      }
    result ??= { content: resumedContent, tool_calls_count: 0 };
  } else {
    const firstResult = await agent.run(prompt, options);
    result = await agent.run(prompt, { ...options, resume_checkpoint: true });
    firstContent = firstResult.content;
    resumedContent = result.content;
  }
  const checkpoint = agentCheckpointStore.get(options.checkpoint_run_id);
  agentCheckpointStore.flush();
  const missingGetIsNull = agentCheckpointStore.get("missing-conformance-run") === undefined;
  let missingReconcileError = "";
  try {
    agentCheckpointStore.reconcile("missing-conformance-run", 1, 0, { checkpoint_version: 1 });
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
    const otelClient = new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY });
    try {
      otelResolution = testCase.otel_requests.map((request) =>
        otelClient.invoke("otel.resolve_exporter", request));
      const interceptor = new OTelInterceptor(otelClient, {
        preset: "langtrace", apiKey: "trace-token", headers: { "x-custom": "kept" },
      });
      const host = interceptor;
      otelWrapperResolution = {
        endpoint: host.endpoint,
        headers: Object.fromEntries(Object.entries(host.headers).filter(([key]) => key.toLowerCase() !== "content-type")),
      };
      const standard = new OTelInterceptor(otelClient, {
        serviceName: "conformance-otel",
        traceExportData: "full",
        exportToMemory: true,
      });
      const genai = new OTelGenAIInterceptor(otelClient, {
        serviceName: "conformance-otel",
        traceExportData: "full",
        exportToMemory: true,
      });
      const firstContext = testCase.otel_lifecycle_contexts[0].context;
      standard.onLifecycle({ event: "before_model", context: firstContext });
      standard.onLifecycle({ event: "model_chunk", context: firstContext, chunk: "ignored-stream-chunk" });
      genai.onLifecycle({ event: "before_tool", context: firstContext });
      genai.onLifecycle({ event: "model_chunk", context: firstContext, chunk: "ignored-stream-chunk" });
      for (const entry of testCase.otel_lifecycle_contexts) {
        standard.onLifecycle(entry);
        genai.onLifecycle(entry);
      }
      otelLifecycleSpans = {
        standard: standard.exportedSpans,
        genai: genai.exportedSpans,
      };
      const networked = new OTelInterceptor(otelClient, {
        endpoint: `${process.env.ISH_CONFORMANCE_MOCK_URL}/traces`,
        serviceName: "conformance-otel-network",
        headers: { "x-conformance-export": "kept" },
      });
      networked.onLifecycle({ event: "after_model", context: firstContext });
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
      metrics.onLifecycle({ event: "before_model", context: firstContext });
      for (const entry of testCase.otel_lifecycle_contexts) {
        metrics.onLifecycle({ phase: entry.metrics_phase, context: entry.context });
      }
      otelMetricsSnapshot = metrics.snapshot();
      metrics.close();
      const directMetrics = new Metrics(otelClient);
      directMetrics.recordCall("model", 125);
      directMetrics.recordCall("tool", 21);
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
    const decisionClient = new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY });
    const response = new DecisionsClient(decisionClient).decide({
      provider: testCase.provider, model: testCase.model,
      base_url: process.env.ISH_CONFORMANCE_MOCK_URL, api_key: "conformance-test-key",
      input: testCase.input, questions: testCase.questions,
      ...(testCase.timeout == null ? {} : { timeout: testCase.timeout }),
      ...(testCase.retry_attempts == null ? {} : { retry_attempts: testCase.retry_attempts }),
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
    for await (const event of agent.stream(testCase.user_prompt ?? "Return the expected response.")) {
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
    const firstRun = await agent.run(testCase.user_prompt ?? "Write the shared value.");
    const secondRun = await agent.run(testCase.second_prompt ?? "Read the shared value.");
    result = secondRun;
    implicitContextResults = {
      first_content: firstRun.content,
      second_content: secondRun.content,
      first_tool_calls: firstRun.tool_calls_count,
      second_tool_calls: secondRun.tool_calls_count,
    };
} else {
  const runOptions = { ...(testCase.agent_options ?? {}) };
  if (testCase.kind === "agent_trace_context") runOptions.trace_context = testCase.trace_context;
  result = await agent.run(testCase.user_prompt ?? "Return the expected response.", runOptions);
  if (testCase.kind === "agent_trace_context") {
    const traceId = testCase.trace_context.traceparent.split("-")[1];
    const spans = agentTraceStore.listSpans(traceId);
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
      sessionMessages = agentTraceStore.getSessionMessages(sessionId);
      traceContextResults.session_message_roles = sessionMessages.map((message) => message.role);
      traceContextResults.session_user_content = sessionMessages.find((message) => message.role === "user")?.content ?? null;
      traceContextResults.session_assistant_content = sessionMessages.find((message) => message.role === "assistant")?.content ?? null;
    }
    if (testCase.storage_connector_test) {
      agentTraceStore.saveSnapshot("connector-cas", { value: 1 }, 1);
      const approvalClaimed = agentTraceStore.claimResume("connector-cas", 1, "connector-owner");
      const firstClaim = agentTraceStore.saveSnapshotClaimed("connector-cas", 1, "connector-owner", { value: 2 }, 2);
      const staleClaim = agentTraceStore.saveSnapshotClaimed("connector-cas", 1, "stale-owner", { value: 3 }, 3);
      const approvalDuplicate = agentTraceStore.claimResume("connector-cas", 2, "approval-duplicate");
      const approvalFinished = agentTraceStore.finishResume("connector-cas", "connector-owner", "completed");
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
  if (testCase.kind === "provider_streaming" && streamSummary?.length === 0) streamSummary = null;
}
}
if (testCase.kind === "context_result_publication" && sharedContext && !failed) {
  const entry = sharedContext.get("echo");
  contextResultPublication = { value: entry?.value ?? null, author: entry?.author ?? null };
}
if (skillReferenceRoot) rmSync(skillReferenceRoot, { recursive: true, force: true });
sharedContext?.close();
if (testCase.kind === "implicit_context") agent.close();
let asyncDelegationResults = null;
if (asyncFleet && !failed) {
  let invalidNameRejected = false;
  try { asyncFleet.registerSubagent(" ", async (prompt) => prompt); }
  catch { invalidNameRejected = true; }
  let jobs = [];
  for (let attempt = 0; attempt < 100; attempt += 1) {
    jobs = asyncFleet.list();
    if (jobs.length && jobs[0].status !== "running") break;
    await new Promise((resolve) => setTimeout(resolve, 10));
  }
  asyncDelegationResults = {
    tool_names: asyncFleet.tools().map((definition) => definition.name),
    status: jobs[0]?.status ?? null,
    result: jobs[0]?.result ?? null,
    invalid_name_rejected: invalidNameRejected,
  };
  const storeClient = new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY });
  const storeDbDir = mkdtempSync(join(tmpdir(), "ish-conformance-job-store-"));
  const store = new AsyncJobStore(storeClient, join(storeDbDir, "jobs.sqlite"));
  const created = store.launch("store-worker", "initial");
  const jobId = created.job_id;
  const listed = store.list().some((job) => job.job_id === jobId);
  const updated = store.update(jobId, "updated");
  const launchGetListUpdate = store.get(jobId)?.prompt.endsWith("[Updated Guidance]: updated") && listed && updated.prompt.endsWith("[Updated Guidance]: updated");
  const firstClaim = store.claim("worker-a");
  const claimDefault = firstClaim?.claim?.worker_id === "worker-a";
  const firstToken = firstClaim.claim.token;
  const renewed = store.renew(jobId, "worker-a", firstToken);
  const renewDefault = renewed.claim.worker_id === "worker-a";
  store.release(jobId, "worker-a", firstToken);
  const secondClaim = store.claim("worker-b");
  const releaseReclaim = secondClaim?.claim?.worker_id === "worker-b";
  const secondToken = secondClaim.claim.token;
  let staleClaimRejected = false;
  try { store.completeClaimed(jobId, "worker-a", firstToken, "stale"); }
  catch { staleClaimRejected = true; }
  const completed = store.completeClaimed(jobId, "worker-b", secondToken, "done");
  const unclaimedCompleted = store.complete(store.launch("store-worker", "complete").job_id, "plain done");
  const unclaimedFailed = store.fail(store.launch("store-worker", "fail").job_id, "plain failure");
  const unclaimedCancelled = store.cancel(store.launch("store-worker", "cancel").job_id);
  const callbackClient = new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY });
  const callbackHandle = callbackClient.invoke("async_jobs.create", {}).handle;
  const callbackJobId = callbackClient.invoke("async_jobs.launch", { handle: callbackHandle, subagent_name: "worker", prompt: "callback-result" }).job.job_id;
  const callbackTransition = callbackClient.invoke("async_jobs.callback_result", { handle: callbackHandle, job_id: callbackJobId, result: "callback done" });
  const callbackDuplicate = callbackClient.invoke("async_jobs.callback_result", { handle: callbackHandle, job_id: callbackJobId, result: "late" });
  const callbackCancelJobId = callbackClient.invoke("async_jobs.launch", { handle: callbackHandle, subagent_name: "worker", prompt: "callback-cancel" }).job.job_id;
  const callbackCancel = callbackClient.invoke("async_jobs.callback_result", { handle: callbackHandle, job_id: callbackCancelJobId, cancelled: true });
  callbackClient.invoke("handle.close", { handle: callbackHandle });
  const updateClaimJob = store.launch("store-worker", "claimed update");
  const updateClaim = store.claim("worker-update");
  const claimedUpdate = store.updateClaimed(updateClaimJob.job_id, "worker-update", updateClaim.claim.token, "more guidance");
  const claimedPromptUpdate = claimedUpdate.prompt.endsWith("[Updated Guidance]: more guidance");
  store.cancel(updateClaimJob.job_id);
  const failureJob = store.launch("store-worker", "claimed fail");
  const failureClaim = store.claim("worker-fail");
  const claimedFailure = store.failClaimed(failureJob.job_id, "worker-fail", failureClaim.claim.token, "claimed failure");
  const cancelJob = store.launch("store-worker", "claimed cancel");
  const cancelClaim = store.claim("worker-cancel");
  const claimedCancellation = store.cancelClaimed(cancelJob.job_id, "worker-cancel", cancelClaim.claim.token);
  const interruptedJob = store.launch("store-worker", "recover me");
  const interruptedId = interruptedJob.job_id;
  store.close();
  const reopenedStore = new AsyncJobStore(storeClient, join(storeDbDir, "jobs.sqlite"));
  const interrupted = reopenedStore.get(interruptedId);
  const storeCloseInterruptsJob = interrupted?.status === "interrupted";
  let invalidReconciliationRejected = false;
  try { reopenedStore.reconcile(interruptedId, "invalid", "test"); }
  catch { invalidReconciliationRejected = true; }
  const reconciled = reopenedStore.reconcile(interruptedId, "completed", "operator verified");
  const reconciliationCompletesInterruptedJob = reconciled.status === "completed" && reconciled.result === "operator verified";
  asyncDelegationResults.store_contract = {
    launch_get_list_update: launchGetListUpdate,
    claim_default: claimDefault,
    renew_default: renewDefault,
    release_reclaim: releaseReclaim,
    stale_claim_rejected: staleClaimRejected,
    claimed_completion: completed.status === "completed" && completed.result === "done",
    unclaimed_completion: unclaimedCompleted.status === "completed" && unclaimedCompleted.result === "plain done",
    unclaimed_failure: unclaimedFailed.status === "failed" && unclaimedFailed.error === "plain failure",
    unclaimed_cancellation: unclaimedCancelled.status === "cancelled",
    callback_result_completion: callbackTransition.updated === true && callbackTransition.status === "completed" && callbackTransition.job.result === "callback done",
    callback_result_duplicate_ignored: callbackDuplicate.updated === false && callbackDuplicate.job.result === "callback done",
    callback_result_cancellation: callbackCancel.updated === true && callbackCancel.status === "cancelled",
    claimed_prompt_update: claimedPromptUpdate,
    claimed_failure: claimedFailure.status === "failed" && claimedFailure.error === "claimed failure",
    claimed_cancellation: claimedCancellation.status === "cancelled",
    store_close_interrupts_job: storeCloseInterruptsJob,
    reconciliation_completes_interrupted_job: reconciliationCompletesInterruptedJob,
    invalid_reconciliation_rejected: invalidReconciliationRejected,
  };
  reopenedStore.close();
  rmSync(storeDbDir, { recursive: true, force: true });
  await asyncFleet.close();
}
let state = null;
let durableStateResults = null;
let hostContextResults = null;
if (testCase.context_state) {
  const contextClient = new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY });
  const context = new ContextStore(contextClient);
  const revision = context.set("conformance", testCase.context_value);
  const entry = context.get("conformance");
  const existed = context.has("conformance");
  const deleted = context.delete("conformance");
  state = { revision, value: entry?.value, existed, deleted, exists_after_delete: context.has("conformance") };
  context.close();
  if (testCase.durable_state) {
    const durableContextRoot = mkdtempSync(join(tmpdir(), "ish-conformance-context-db-"));
    const persistence = new PersistenceStore(contextClient, { path: join(durableContextRoot, "context.sqlite3"), mode: "DiskSync" });
    const options = { persistence, namespace: "conformance-context-user-a" };
    const first = new ContextStore(contextClient, undefined, options);
    const second = new ContextStore(contextClient, undefined, options);
    first.set("profile", { scope: "user", theme: "dark" });
    second.set("locale", "en-US");
    const reopened = new ContextStore(contextClient, undefined, options);
    const isolated = new ContextStore(contextClient, undefined, {
      persistence, namespace: "conformance-context-user-b",
    });
    durableStateResults = {
      context_reopened_value: reopened.get("profile")?.value ?? null,
      context_namespace_isolated: !isolated.has("profile"),
      context_multi_handle_shared_entries:
        first.get("profile")?.value && first.get("locale")?.value === "en-US"
        && second.get("profile")?.value !== undefined,
    };
    first.close(); second.close(); reopened.close(); isolated.close(); persistence.close();
    rmSync(durableContextRoot, { recursive: true, force: true });
  }
}
let documentResults = null;
if (testCase.context_document) {
  const documentClient = new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY });
  const documentContext = new ContextStore(documentClient, process.env.ISH_CONFORMANCE_STORAGE_DIR);
  const documentSource = "# Ledger Manual\n\nThe quartz ledger uses a rotating cipher.\nAster protocol differs from the quartz ledger.\n";
  documentContext.set("manual", documentSource);
  const documentIndex = new DocumentIndex(documentClient, documentSource);
  documentResults = {
    search: documentContext.searchDocument("manual", "quartz rotating cipher", 2),
    read: documentContext.readDocument("manual", { start_line: 4, end_line: 4 }),
    sections: documentContext.listSections("manual"),
    section: documentContext.section("manual", "Ledger Manual"),
    index_inspect: documentIndex.inspect(),
    index_search: documentIndex.search("rotating cipher", 2),
    index_compare: documentIndex.compare([{ label: "Quartz", query: "quartz" }, { label: "Aster", query: "aster" }], 1),
    index_full_read: documentIndex.read({ full: true }),
    index_stats: documentIndex.stats(),
  };
  documentContext.set("json-config", { service: { name: "ledger", port: 8123 } });
  Object.assign(documentResults, {
    lines: documentContext.readLines("manual", 3, 4),
    bytes: documentContext.readBytes("manual", 0, 18),
    formatted_slice: documentContext.readFormattedSlice("manual", 3, 4),
    formatted_search: documentContext.searchFormatted("manual", "Aster", false, 1),
    grep: documentContext.grep("manual", "quartz|Aster", { context_lines: 0, max_matches: 1 }),
    list_formatted: documentContext.listFormatted(),
    project: documentContext.project("json-config", "service.name"),
  });
  const patchRevision = documentContext.patch("json-config", "service.name", "catalog", "system", 1);
  documentContext.set("editable", "alpha\nbeta\n");
  const appendRevision = documentContext.append("editable", "gamma\n", "auditor", 1);
  const replaceRevision = documentContext.replaceLines("editable", 2, 2, "BETA", "auditor", 2);
  documentContext.writeFile("notes.txt", "shared storage note\n");
  const contextTools = documentContext.agentTools("conformance", "manual");
  const blackboardTool = contextTools.find((item) => item.name === "blackboard");
  if (!blackboardTool?.execute) throw new Error("Context initialization omitted the Rust Blackboard tool");
  blackboardTool.execute({ action: "write", key: "blackboard-note", content: "shared working note" });
  const blackboardRead = blackboardTool.execute({ action: "read", key: "blackboard-note" });
  documentContext.set("revision-conflict", "initial");
  let conflictDetected = false;
  try { documentContext.set("revision-conflict", "stale", { expectedRev: 0 }); }
  catch (error) { conflictDetected = String(error).includes("Conflict on key"); }
  Object.assign(documentResults, {
    patch_revision: patchRevision,
    patched_project: documentContext.project("json-config", "service.name"),
    append_revision: appendRevision,
    replace_revision: replaceRevision,
    edited_text: documentContext.get("editable")?.value,
    storage_file_content: documentContext.readFile("notes.txt"),
    context_tool_names: contextTools.map((item) => item.name),
    blackboard_read: blackboardRead,
    revision_conflict_detected: conflictDetected,
  });
  const queries = [{ label: "Quartz", query: "quartz" }, { label: "Aster", query: "aster" }];
  documentContext.set("default-lines", "alpha\nbeta\n");
  const defaultReplaceRevision = documentContext.replaceLines("default-lines", 2, 2, "BETA");
  documentContext.set("default-json", { service: { name: "before" } });
  const defaultPatchRevision = documentContext.patch("default-json", "service.name", "after");
  documentContext.set("explicit-default-json", { service: { name: "before" } });
  const explicitDefaultPatchRevision = documentContext.patch("explicit-default-json", "service.name", "after", "system", undefined);
  const defaultOverloadsMatchExplicit = {
    document_search: documentContext.searchDocument("manual", "quartz rotating cipher") === documentContext.searchDocument("manual", "quartz rotating cipher", 6),
    document_read: documentContext.readDocument("manual") === documentContext.readDocument("manual", { start_line: 1, end_line: undefined, path: undefined, full: false }),
    document_compare: documentContext.compareDocument("manual", queries) === documentContext.compareDocument("manual", queries, 1),
    grep: JSON.stringify(documentContext.grep("manual", "quartz|Aster")) === JSON.stringify(documentContext.grep("manual", "quartz|Aster", { context_lines: 2, max_matches: 20 })),
    document_index_search: documentIndex.search("rotating cipher") === documentIndex.search("rotating cipher", 6),
    document_index_compare: documentIndex.compare(queries) === documentIndex.compare(queries, 1),
    document_index_read: documentIndex.read() === documentIndex.read({ start_line: 1, end_line: undefined, path: undefined, full: false }),
    replace_lines: defaultReplaceRevision === 2 && documentContext.get("default-lines")?.value === "alpha\nBETA",
    patch: defaultPatchRevision === explicitDefaultPatchRevision && defaultPatchRevision === 2
      && JSON.stringify(documentContext.get("default-json")?.value) === JSON.stringify(documentContext.get("explicit-default-json")?.value),
    section: documentContext.section("manual") === documentContext.section("manual", "", undefined, undefined),
  };
  const errorText = (operation) => {
    try { operation(); }
    catch (error) { return error?.message ?? String(error); }
    return null;
  };
  documentResults.default_overloads_match_explicit = defaultOverloadsMatchExplicit;
  documentResults.negative_limit_errors = {
    read_lines: errorText(() => documentContext.readLines("manual", -1, 1)),
    read_bytes: errorText(() => documentContext.readBytes("manual", 0, -1)),
    grep: errorText(() => documentContext.grep("manual", "quartz", { context_lines: -1 })),
    search_formatted: errorText(() => documentContext.searchFormatted("manual", "quartz", false, -1)),
    document_search: errorText(() => documentContext.searchDocument("manual", "quartz", -1)),
    document_compare: errorText(() => documentContext.compareDocument("manual", queries, -1)),
    document_read: errorText(() => documentContext.readDocument("manual", { start_line: -1 })),
    section: errorText(() => documentContext.section("manual", "Ledger Manual", -1)),
  };
  documentResults.list_formatted = documentContext.listFormatted();
  documentIndex.close();
  let indexCloseIdempotent = true;
  try { documentIndex.close(); } catch { indexCloseIdempotent = false; }
  documentResults.index_close_idempotent = indexCloseIdempotent;
  documentResults.index_post_close_rejected = errorText(() => documentIndex.search("quartz")) !== null;
  documentContext.close();
}
let sandboxWebResults = null;
let sandboxKernelIsolationResults = null;
if (testCase.kernel_isolation) {
  const kernelClient = new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY });
  const kernelSandbox = new Sandbox(kernelClient, ".");
  const backend = kernelSandbox.kernelIsolationBackend;
  let safeOutcome = false;
  try {
    const result = kernelSandbox.executeKernelProcess("printf 'kernel-parity-ok'", {
      timeoutMs: 5_000,
      network: false,
    });
    safeOutcome = backend !== null
      && result.isolation_backend === backend
      && result.exit_code === 0
      && !result.timed_out
      && result.stdout.includes("kernel-parity-ok");
  } catch (error) {
    safeOutcome = backend === null
      && String(error).includes("Kernel isolation is unavailable; refusing to run unrestricted.");
  }
  if (!safeOutcome) throw new Error("kernel isolation did not execute or fail closed");
  sandboxKernelIsolationResults = { safe_outcome_verified: true };
  kernelSandbox.close();
  kernelClient.close();
}
if (testCase.sandbox_web) {
  const sandboxClient = new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY });
  const sandbox = new Sandbox(sandboxClient, ".");
  sandboxWebResults = {
    filesystem_tool_names: sandbox.agentTools().map((item) => item.name),
    web_tool_names: webAgentTools(sandboxClient).map((item) => item.name),
    file_url_error: fetchPage(sandboxClient, "file:///tmp/blocked", 64),
  };
  const wasiResult = sandbox.runWasiModule(Buffer.from("AGFzbQEAAAABBAFgAAADAgEABwoBBl9zdGFydAAACgQBAgAL", "base64"));
  sandboxWebResults.wasi_execution = {
    exit_code_zero: wasiResult.exit_code === 0,
    timed_out_false: wasiResult.timed_out === false,
    output_truncated_false: wasiResult.output_truncated === false,
    stdout_bytes: wasiResult.stdout.length,
    stderr_bytes: wasiResult.stderr.length,
  };
  const networkPolicy = new SecurityClient(sandboxClient);
  sandboxWebResults.network_domain_checks = {
    allowed_subdomain: networkPolicy.checkDomain("https://api.example.com/v1", ["*.example.com"]),
    blocked_domain: networkPolicy.checkDomain("https://blocked.test/v1", ["*.example.com"]),
    default_allow: networkPolicy.checkDomain("https://any.test/v1", [], true),
  };
  const boundaryRoot = mkdtempSync(join(tmpdir(), "ish-conformance-sandbox-"));
  const boundarySandbox = new Sandbox(sandboxClient, boundaryRoot);
  boundarySandbox.writeFile("bounds.txt", "first\nsecond\n");
  const zeroLimitOutput = boundarySandbox.readFile("bounds.txt", 1, 0);
  const offsetOnlyOutput = boundarySandbox.readFile("bounds.txt", 2);
  const limitOnlyOutput = boundarySandbox.readFile("bounds.txt", 1, 1);
  boundarySandbox.writeFile("nonempty/child.txt", "payload\n");
  const nonrecursiveDeleteOutput = boundarySandbox.delete("nonempty");
  const recursiveDeleteOutput = boundarySandbox.delete("nonempty", true);
  const deleteDescriptor = sandbox.agentTools().find((item) => item.name === "delete");
  boundarySandbox.writeFile("tool-default-delete/child.txt", "payload\n");
  const toolRecursiveDefault = deleteDescriptor?.base_payload?.recursive === true;
  const toolDefaultDeleteOutput = boundarySandbox.delete("tool-default-delete", toolRecursiveDefault);
  let negativeReadLimitRejected = false;
  try { boundarySandbox.readFile("bounds.txt", 1, -1); } catch { negativeReadLimitRejected = true; }
  let zeroTimeoutRejected = false;
  try { boundarySandbox.executeProcess("true", { timeoutMs: 0 }); }
  catch (error) { zeroTimeoutRejected = String(error).toLowerCase().includes("timeout must be greater than zero"); }
  let invalidProcessOptionRejected = false;
  try { boundarySandbox.executeProcess("true", { cpuTimeSeconds: -1 }); }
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
  const writeOutput = boundarySandbox.writeFile(
    "operations/docs/readme.txt",
    "alpha beta\nsecond line\n",
  );
  const editOutput = boundarySandbox.editFile(
    "operations/docs/readme.txt",
    "alpha",
    "gamma",
  );
  const editedContent = boundarySandbox.readFile("operations/docs/readme.txt");
  const listing = boundarySandbox.list("operations/docs");
  const globResults = boundarySandbox.glob("*.txt", "operations/docs");
  const grepResults = boundarySandbox.grep("gamma", "operations/docs");
  const processResult = boundarySandbox.executeProcess("printf sandbox-process-ok", { timeoutMs: 5_000 });
  const processSandboxResult = boundarySandbox.executeProcessSandbox("printf sandbox-mode-parity-ok", { timeoutMs: 5_000 });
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
let protocolResults = null;
let protocolEventProbes = null;
if (testCase.protocol_adapters) {
  const protocolClient = new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY });
  const mcp = new McpServer(protocolClient, { name: "conformance", version: "1.0.0", tools: [{
    name: "increment", description: "Increment a value",
    inputSchema: { type: "object", properties: { value: { type: "integer" } }, required: ["value"] },
    handler: ({ value }) => `incremented:${value + 1}`,
  }] });
  const listed = await mcp.handleRequest({ jsonrpc: "2.0", id: 1, method: "tools/list" });
  const toolCall = await mcp.handleRequest({ jsonrpc: "2.0", id: 2, method: "tools/call", params: { name: "increment", arguments: { value: 4 } } });
  const router = new A2ARouter(protocolClient);
  router.registerEndpoint("worker", (message) => `received: ${message.payload.task}`);
  const a2aAnswer = await router.request("client", "worker", "delegate", { task: "review" });
  let a2aUnknownRecipientRejected = false;
  try {
    await router.request("client", "missing", "delegate", { task: "review" });
  } catch {
    a2aUnknownRecipientRejected = router.history().length === 1;
  }
  const limitedRouter = new A2ARouter(protocolClient, { maxMessages: 1 });
  limitedRouter.registerEndpoint("worker", () => "accepted");
  await limitedRouter.request("client", "worker", "delegate", { task: "first" });
  await limitedRouter.request("client", "worker", "delegate", { task: "second" });
  const limitedHistory = limitedRouter.history();
  const a2aSingleCapacityOverrideEnforced = limitedHistory.length === 1 && limitedHistory[0].payload.task === "second";
  const acp = new ACPServer(protocolClient, async (prompt) => `handled: ${prompt}`);
  await acp.handleMessage('{"jsonrpc":"2.0","id":3,"method":"initialize"}');
  const created = await acp.handleMessage('{"jsonrpc":"2.0","id":4,"method":"session/create"}');
  const sessionId = created.result.sessionId;
  const prompted = await acp.handleMessage(JSON.stringify({ jsonrpc: "2.0", id: 5, method: "session/prompt", params: { sessionId, prompt: "check build" } }));
  const toolError = protocolClient.invoke("mcp.server.complete_tool", {
    id: 3,
    tool_error: { kind: "execution", message: "fixture failed" },
    modern: true,
    server_name: "conformance",
    server_version: "1.0.0",
  });
  const stream = new AGUIStream(protocolClient);
  stream.emit("thought", "Analyzing");
  stream.emit("token", "ok");
  stream.close();
  const aguiEvents = [];
  for await (const event of stream) aguiEvents.push([event.eventType, event.data]);
  protocolResults = {
    mcp_tool_names: listed.result.tools.map((item) => item.name),
    mcp_tool_result: toolCall.result.content[0].text,
    mcp_tool_error: toolError.result.content[0].text,
    a2a_answer: a2aAnswer,
    a2a_history_count: router.history().length,
    a2a_unknown_recipient_rejected: a2aUnknownRecipientRejected,
    a2a_single_capacity_override_enforced: a2aSingleCapacityOverrideEnforced,
    acp_answer: prompted.result.response,
    acp_status: acp.sessionStatus(sessionId),
    agui_events: aguiEvents,
  };
  const callbackValidationCalls = { resource: false, prompt: false, completion: false };
  const validationServer = new McpServer(protocolClient, {
    name: "conformance", version: "1.0.0",
    resources: [{
      uri: "conformance://invalid-result", name: "invalid",
      read: (uri) => {
        callbackValidationCalls.resource = true;
        return { contents: [{ uri, text: "invalid", blob: "aW52YWxpZA==" }] };
      },
    }],
    prompts: [{
      name: "search", arguments: [{ name: "query" }],
      handler: () => {
        callbackValidationCalls.prompt = true;
        return { messages: [{ role: "system", content: "invalid" }] };
      },
    }],
    completionHandler: () => {
      callbackValidationCalls.completion = true;
      return { completion: { values: [1] } };
    },
  });
  const resourceValidation = await validationServer.handleRequest({
    jsonrpc: "2.0", id: 6, method: "resources/read", params: { uri: "conformance://invalid-result" },
  });
  const promptValidation = await validationServer.handleRequest({
    jsonrpc: "2.0", id: 7, method: "prompts/get", params: { name: "search", arguments: {} },
  });
  const completionValidation = await validationServer.handleRequest({
    jsonrpc: "2.0", id: 8, method: "completion/complete",
    params: { ref: { type: "ref/prompt", name: "search" }, argument: { name: "query", value: "x" } },
  });
  const callbackErrorSummary = (response) => ({
    code: response?.error?.code, message: response?.error?.message, exceptional: false,
  });
  protocolResults.callback_result_validation = {
    resource: callbackErrorSummary(resourceValidation),
    prompt: callbackErrorSummary(promptValidation),
    completion: callbackErrorSummary(completionValidation),
    callbacks_invoked: callbackValidationCalls,
  };
  const transportCommand = JSON.parse(process.env.ISH_CONFORMANCE_MCP_SERVER_COMMAND);
  const transportClient = McpTransportClient.stdio(protocolClient, transportCommand, { timeout: 5 });
  const genericRequest = transportClient.request("ping");
  const transportTools = transportClient.listTools();
  const transportResult = transportClient.callTool("echo", { value: 7 });
  transportClient.notify("notifications/progress", { token: "step-1" });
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
  const httpTransport = McpTransportClient.http(
    protocolClient,
    `${process.env.ISH_CONFORMANCE_MOCK_URL}/mcp`,
    { headers: { "X-ISH-Conformance": "mcp-http" }, timeout: 5 },
  );
  const httpPong = httpTransport.request("ping");
  const httpTools = httpTransport.listTools();
  const httpToolResult = httpTransport.callTool("echo", { value: 9 });
  httpTransport.notify("notifications/progress", { token: "http-step-1" });
  const httpAfterNotify = httpTransport.request("ping");
  httpTransport.close();
  httpTransport.close();
  let httpClosedOperationRejected = false;
  try { httpTransport.request("ping"); } catch { httpClosedOperationRejected = true; }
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
let skillResults = null;
if (testCase.skill_catalog) {
  const skillClient = new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY });
  const skills = new SkillCatalog(skillClient);
  skills.register("incident-review", "Review incident evidence", "Check the timeline and preserve supporting evidence.");
  skills.register("deployment", "Deploy changes safely", "Confirm rollback steps before deployment.");
  const catalogPrompt = skills.catalogPrompt(10);
  const catalogCompactPrompt = skills.catalogPrompt(10, "compact");
  let invalidCatalogFormatRejected = false;
  try { skills.catalogPrompt(10, "unsupported"); } catch { invalidCatalogFormatRejected = true; }
  const searchNames = skills.search("incident", 5);
  const activation = skills.activateCurrent("incident-review", 1);
  const secondActivation = skills.activateCurrent("deployment", 1);
  const skillRoot = mkdtempSync(join(tmpdir(), "ish-conformance-skill-"));
  const skillDir = join(skillRoot, "field-guide");
  const referenceDir = join(skillDir, "references");
  mkdirSync(referenceDir, { recursive: true });
  const referenceMarkdown = "---\nname: field-guide\ndescription: Read trace detail\n---\n# Field Guide\nUse trace ids.\n";
  writeFileSync(join(skillDir, "SKILL.md"), referenceMarkdown, "utf8");
  writeFileSync(join(referenceDir, "trace.md"), "trace-id: span-7\n", "utf8");
  const loadResult = skills.addSearchPath(skillRoot);
  const duplicateLoadResult = skills.addSearchPath(skillRoot);
  const referenceParsed = skills.parseMarkdown(referenceMarkdown);
  skills.register("retire-me", "Temporary", "Remove this skill");
  const removed = skills.remove("retire-me");
  const removedAgain = skills.remove("retire-me");
  skillResults = {
    catalog_prompt: catalogPrompt,
    catalog_compact_prompt: catalogCompactPrompt,
    invalid_catalog_format_rejected: invalidCatalogFormatRejected,
    search_names: searchNames,
    activation_content: activation.content,
    second_activation_content: secondActivation.content,
    active_skills: skills.activeSkills(),
    evicted: secondActivation.evicted,
    reference_files: skills.listFiles(skillDir),
    reference_text: skills.readReference(skillDir, "field-guide", "references/trace.md"),
    reference_frontmatter: referenceParsed.frontmatter,
    reference_body: referenceParsed.body,
    loaded_skills: loadResult.loaded,
    load_diagnostic_count: loadResult.diagnostics.length,
    duplicate_loaded_skills: duplicateLoadResult.loaded,
    removed,
    removed_again: removedAgain,
    removed_skill_is_missing: skills.get("retire-me") === undefined,
  };
  rmSync(skillRoot, { recursive: true, force: true });
  skills.close();
}
let skillLimitResults = null;
if (testCase.skill_catalog_limits) {
  const limitClient = new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY });
  const skills = new SkillCatalog(limitClient);
  for (let index = 0; index < 41; index += 1) {
    const suffix = String(index).padStart(2, "0");
    skills.register(`limit-probe-${suffix}`, `Description ${index}`, `Skill content ${index}`);
  }
  let negativeSearchError = "";
  try { skills.search("limit-probe", -1); } catch (error) { negativeSearchError = error.message; }
  let negativePromptError = "";
  try { skills.catalogPrompt(-1); } catch (error) { negativePromptError = error.message; }
  skillLimitResults = {
    default_search_names: skills.search("limit-probe"),
    zero_search_names: skills.search("limit-probe", 0),
    default_prompt: skills.catalogPrompt(),
    zero_prompt: skills.catalogPrompt(0),
    explicit_prompt_contains_last_skill: skills.catalogPrompt(41).includes("- **limit-probe-40**: Description 40"),
    negative_search_error: negativeSearchError,
    negative_prompt_error: negativePromptError,
  };
  skills.close();
  limitClient.close();
}
let promptResults = null;
if (testCase.prompt_helpers) {
  const promptClient = new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY });
  promptResults = {
    assembled_prompt: new PromptAssembler(promptClient).assemble(
      "Base rules", [{ name: "researcher", description: "Find sources" }],
      [{ key: "ticket", value: "T-42" }], "Context tools available",
    ),
    cacheable_block: markPromptCacheable(promptClient, "stable instructions"),
  };
}
let dataPlaneResults = null;
let securityResults = null;
let portableHelperResults = null;
let abiValidationProbeResults = null;
let hostObjectTableResults = null;
if (testCase.security_policy) {
  const securityClient = new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY });
  const defaultPermissions = new PermissionsManager(securityClient);
  const permissions = new PermissionsManager(securityClient,
    [{ paths: ["/safe/*"], operations: ["read"], mode: "allow" }], "deny");
  const policy = new DataPlanePolicy(securityClient, {
    rules: [{ agent_pattern: "worker", source_tool_pattern: "fetch", target_tool_pattern: "summarize", mode: "allow" }],
    defaultMode: "deny", maskSecrets: true, maskPii: true,
  });
  const defaultPolicy = new DataPlanePolicy(securityClient);
  let sanitizerContextWasNull = false;
  let callbackPayloadLength = null;
  const callbackPolicy = new DataPlanePolicy(securityClient, { policyEngine: (request) => {
    if (request.action === "sanitize") {
      sanitizerContextWasNull = [request.calling_agent, request.source_tool, request.target_tool].every((value) => value == null);
      return { allowed: true, sanitized_payload: "sanitized" };
    }
    if (callbackPayloadLength === null) callbackPayloadLength = request.payload_length;
    return { allowed: request.payload_length === 6 };
  } });
  const decision = permissions.explain("read", "/safe/config");
  const masker = new SecretMasker(securityClient, [], { sessionId: "session-a", tenantId: "tenant-a", defaultTtlSecs: 60 });
  const secretReference = masker.register("secret-value", "conformance");
  securityResults = {
    permissions_default_allow: defaultPermissions.check("read", "/unmatched"),
    permissions_explicit_allow: permissions.check("read", "/safe/config"),
    permissions_default_deny: permissions.check("write", "/unmatched"),
    permissions_explain_source: decision.source,
    permissions_matched_pattern: decision.matched_pattern,
    policy_explicit_allow: policy.check("worker", "fetch", "summarize"),
    policy_default_deny: policy.check("worker", "other", "summarize"),
    policy_omitted_default_allow: defaultPolicy.check("worker", "source", "target"),
    policy_callback_payload_allowed: callbackPolicy.check("worker", "source", "target", "é🙂"),
    policy_callback_payload_denied: callbackPolicy.check("worker", "source", "target", "123"),
    policy_callback_payload_length_utf8: callbackPayloadLength,
    policy_callback_sanitized: callbackPolicy.sanitize("input"),
    policy_callback_missing_context_is_null: sanitizerContextWasNull,
    sanitized: policy.sanitize("password=hunter2 alice@example.com"),
    masker_session_id: masker.sessionId,
    masker_tenant_id: masker.tenantId,
    masker_default_ttl_secs: masker.defaultTtlSecs,
    masker_token_present: masker.hasToken(secretReference),
    masker_token_valid: masker.isValidToken(secretReference),
    masker_resolved_secret: masker.resolveSecretReference(secretReference),
  };
  defaultPermissions.close(); permissions.close(); policy.close(); defaultPolicy.close(); callbackPolicy.close(); masker.close();
  securityClient.close();
}
if (testCase.data_plane_tables) {
  const dataClient = new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY });
  const objects = new ObjectTable(dataClient);
  const objectReference = objects.store("portable object payload");
  const objectText = objects.getString(objectReference);
  const objectMissingIsNull = objects.get("missing-object-reference") === null;
  const objectContains = objects.contains(objectReference);
  const objectCountBeforeDelete = objects.size;
  const binaryObjectReference = objects.store(new Uint8Array([255, 0]));
  const binaryObjectIsNotText = objects.getString(binaryObjectReference) === null;
  const objectBinaryDeleted = objects.delete(binaryObjectReference);
  const objectCountAfterDelete = objects.size;
  objects.clear();
  const objectCountAfterClear = objects.size;
  const blobDirectory = mkdtempSync(join(tmpdir(), "ish-conformance-blob-"));
  const blobs = new BlobTable(dataClient, blobDirectory);
  const blob = blobs.store("portable blob payload", { mime_type: "text/plain", filename: "conformance.txt" });
  const cacheBefore = blobs.cacheStats();
  const defaultMimeBlob = blobs.store("default mime payload");
  const blobMetadata = blobs.metadata(blob.reference);
  const pathMatches = blobs.getPath(blob.reference) === blobMetadata.path && existsSync(blobMetadata.path);
  const blobContains = blobs.contains(blob.reference);
  const blobHandle = BlobTable.isBlobHandle(blob.reference);
  blobs.clear();
  const cacheAfterClear = blobs.cacheStats();
  const containsAfterClear = blobs.contains(blob.reference);
  const uncached = new BlobTable(dataClient, join(blobDirectory, "zero-cache"), 0);
  const uncachedBlob = uncached.store("uncached blob", { mime_type: "text/plain" });
  const overrideStats = uncached.cacheStats();
  const overrideText = new TextDecoder().decode(uncached.get(uncachedBlob.reference));
  const maxCapacityTable = new BlobTable(dataClient, join(blobDirectory, "max-cache"), Number.MAX_SAFE_INTEGER);
  const maxCapacity = maxCapacityTable.cacheStats().cache_capacity_bytes;
  let rejectsNegativeCapacity = false;
  try { new BlobTable(dataClient, join(blobDirectory, "negative-cache"), -1); } catch { rejectsNegativeCapacity = true; }
  let rejectsUnsafeCapacity = false;
  try { new BlobTable(dataClient, join(blobDirectory, "unsafe-cache"), Number.MAX_SAFE_INTEGER + 1); } catch { rejectsUnsafeCapacity = true; }
  const scratchpad = new LwwScratchpad(dataClient, "node-a");
  scratchpad.set("task", { phase: 1 }, 10);
  scratchpad.merge({ task: { value: { phase: 0 }, timestamp: 9, node_id: "node-b" } });
  scratchpad.merge({ task: { value: { phase: 2 }, timestamp: 10, node_id: "node-z" } });
  scratchpad.merge({ task: { value: { phase: 3 }, timestamp: 10, node_id: "node-y" } });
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
    blob_text: new TextDecoder().decode(blobs.get(blob.reference)),
    blob_mime_type: blobMetadata.mime_type,
    blob_default_mime_type: blobs.metadata(defaultMimeBlob.reference).mime_type,
    blob_cache_capacity_bytes: cacheBefore.cache_capacity_bytes,
    blob_cached_bytes_before_clear: cacheBefore.cached_bytes,
    blob_path_matches_metadata: pathMatches,
    blob_contains: blobContains,
    blob_is_handle: blobHandle,
    blob_cached_bytes_after_clear: cacheAfterClear.cached_bytes,
    blob_contains_after_clear: containsAfterClear,
    blob_override_capacity_bytes: overrideStats.cache_capacity_bytes,
    blob_override_cached_bytes: overrideStats.cached_bytes,
    blob_override_text: overrideText,
    blob_max_capacity_bytes: maxCapacity,
    blob_rejects_negative_capacity: rejectsNegativeCapacity,
    blob_rejects_unsafe_capacity: rejectsUnsafeCapacity,
    scratchpad_value: scratchpad.get("task"),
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
if (testCase.kind === "portable_rust_helpers") {
  const helperClient = new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY });
  abiValidationProbeResults = testCase.abi_validation_probes.map((probe) => ({
    operation: probe.operation,
    probe_id: probe.probe_id,
    validation: helperClient.invoke("abi.validate", {
      operation: probe.operation,
      payload: probe.payload,
    }),
  }));
  const bm25 = new BM25Index(helperClient, 1.2, 0.4);
  const permissions = new PermissionsManager(helperClient,
    [{ paths: ["secret/**"], operations: ["read"], mode: "deny" }], "allow");
  try {
    const environmentDirectory = mkdtempSync(join(tmpdir(), "ish-conformance-env-"));
    const sourcePath = join(environmentDirectory, "source.txt");
    writeFileSync(sourcePath, "environment baseline", "utf8");
    const fingerprint = captureEnvironmentFingerprint(helperClient, environmentDirectory, 1);
    const emptyFingerprint = captureEnvironmentFingerprint(helperClient, environmentDirectory, 0);
    const maxSafeFingerprint = captureEnvironmentFingerprint(helperClient, environmentDirectory, Number.MAX_SAFE_INTEGER);
    const unchangedDrift = verifyEnvironmentIntegrity(helperClient, fingerprint, environmentDirectory);
    writeFileSync(sourcePath, "environment changed", "utf8");
    const modifiedDrift = verifyEnvironmentIntegrity(helperClient, fingerprint, environmentDirectory);
    rmSync(sourcePath);
    const deletedDrift = verifyEnvironmentIntegrity(helperClient, fingerprint, environmentDirectory);
    let abiGenericUnknownError = null;
    try { helperClient.invoke("not.a.real.operation", {}); }
    catch (error) { abiGenericUnknownError = error instanceof Error ? error.message : String(error); }
    let rejectsNegativeMaxFiles = false;
    try { captureEnvironmentFingerprint(helperClient, environmentDirectory, -1); } catch { rejectsNegativeMaxFiles = true; }
    let rejectsUnsafeMaxFiles = false;
    try { captureEnvironmentFingerprint(helperClient, environmentDirectory, Number.MAX_SAFE_INTEGER + 1); } catch { rejectsUnsafeMaxFiles = true; }
    const offloadDirectory = mkdtempSync(join(tmpdir(), "ish-conformance-offload-"));
    const atLimit = ContextOffloader.offload(helperClient, "0123456789", { max_bytes: 10, directory: offloadDirectory });
    const offloaded = ContextOffloader.offload(helperClient, "0123456789", {
      max_bytes: 4, directory: offloadDirectory, entity_name: "parity", span_id: "probe", preview_chars: 3,
    });
    const artifactUrl = offloaded.split("file://", 2)[1].split("]", 1)[0];
    const artifactMatches = readFileSync(new URL(`file://${artifactUrl}`), "utf8") === "0123456789";
    const previewMatches = offloaded.includes("10 bytes offloaded") && offloaded.includes("Preview:\n012...");
    let rejectsNegativeOffloadMaxBytes = false;
    try { ContextOffloader.offload(helperClient, "x", { max_bytes: -1, directory: offloadDirectory }); } catch { rejectsNegativeOffloadMaxBytes = true; }
    let rejectsNegativePreviewChars = false;
    try { ContextOffloader.offload(helperClient, "x", { max_bytes: 0, directory: offloadDirectory, preview_chars: -1 }); } catch { rejectsNegativePreviewChars = true; }
    let invalidOutputError = null;
    try { ContextOffloader.offload(helperClient, 3, { directory: offloadDirectory }); }
    catch (error) { invalidOutputError = error instanceof Error ? error.message : String(error); }
    rmSync(offloadDirectory, { recursive: true, force: true });
    rmSync(environmentDirectory, { recursive: true, force: true });
    const firstId = bm25.addDocument("Aster deployment rollback", { tag: "ops" });
    bm25.addDocument("Beta incident");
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
      bm25_tokens: bm25.tokenize("Aster BETA_2"),
      bm25_doc_count: bm25.documentCount,
      bm25_first_id: firstId,
      bm25_search_ids: bm25.search("aster").map((hit) => hit.doc_id),
      bm25_search_metadata: bm25.search("aster")[0]?.metadata ?? null,
      permission_file_tool_allowed: permissions.checkFileTool("read_file", "secret/api-key"),
      permission_explanation: permissions.explainFileTool("read_file", "secret/api-key"),
      permission_write_tool_allowed: permissions.checkFileTool("write_file", "secret/config"),
      permission_unknown_tool_allowed: permissions.checkFileTool("custom_tool", "secret/api-key"),
      permission_unknown_tool_explanation: permissions.explainFileTool("custom_tool", "secret/api-key"),
      environment_max_files_one_count: Object.keys(fingerprint.file_hashes).length,
      environment_max_files_zero_count: Object.keys(emptyFingerprint.file_hashes).length,
      environment_max_files_safe_boundary_count: Object.keys(maxSafeFingerprint.file_hashes).length,
      environment_unchanged_empty: Object.keys(unchangedDrift).length === 0,
      environment_detects_modification: Boolean(modifiedDrift["source.txt"] && modifiedDrift["source.txt"].current !== fingerprint.file_hashes["source.txt"]),
      environment_detects_deletion: deletedDrift["source.txt"]?.current === "DELETED",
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
      const graphStore = PersistenceStore.fromConnector(helperClient, graphConnector, { mode: "Memory" });
      const graph = new DurableWorkflow(helperClient, "conformance-graph-run", graphStore).entry("start")
        .addNode("start", "noop")
        .addMapNode("map", "map_item", "items", "mapped", 2)
        .addNode("fork", "noop")
        .addNode("branch_a", "branch_a").addNode("branch_b", "branch_b")
        .addJoinNode("join", "noop").addNode("draft", "draft", { max_visits: 2 }).addNode("verify", "noop")
        .addEdge("start", "map").addEdge("map", "fork")
        .addParallelEdges("fork", "branch_a", "branch_b")
        .addEdge("branch_a", "join").addEdge("branch_b", "join")
        .addEdge("join", "draft").addEdge("draft", "verify")
        .addConditionalEdges("verify", [{ when: { all: [
          { op: "lt", path: "score", value: 0.8 },
          { op: "gte", path: "score", value: 0 },
        ] }, to: "draft" }], "END")
        .setReducer("ordered", "append").setReducer("sum", "sum").withMaxSteps(24);
      const graphCalls = [];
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
        const graphResult = await graph.run(initialGraphState, graphStep);
        const callsAfterFirst = graphCalls.length;
        const replayResult = await graph.run(initialGraphState, graphStep);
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
            const approvalGraph = new DurableWorkflow(helperClient, workflowId, store).entry("prepare")
              .addNode("prepare", "prepare")
              .addNode("deploy", "deploy", { requires_approval: true })
              .addEdge("prepare", "deploy").addEdge("deploy", "END");
            const callbacks = [];
            const step = async (name) => { callbacks.push(name); return name === "prepare" ? { prepared: true } : { deployed: true }; };
            const pending = await approvalGraph.run({}, step);
            const snapshot = store.getStep(pending.snapshot_id);
            if (!snapshot) throw new Error("approval graph snapshot was not persisted");
            store.saveStep({ snapshotId: pending.snapshot_id, workflowId, stepName: "deploy",
              stepKey: snapshot.step_key, status: "approved", input: snapshot.input,
              output: snapshot.output, error: snapshot.error, durationMs: snapshot.duration_ms });
            const resumed = await approvalGraph.run({}, step);
            const afterResume = callbacks.length;
            const replayed = await approvalGraph.run({}, step);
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
if (testCase.kind === "host_object_table") {
  const table = new HostObjectTable();
  const value = { value: "identity" };
  const reference = table.store(value);
  const fallback = {};
  table.store(value, "$REF:fixed");
  table.store(null, "$REF:null-value");
  const nullDelete = table.delete("$REF:null-value");
  hostObjectTableResults = {
    reference_prefix: reference.startsWith("$REF:"),
    identity_preserved: table.get(reference) === value,
    bare_reference_resolves: table.get("fixed") === value,
    contains_prefixed: table.contains("$REF:fixed"),
    missing_returns_default: table.get("missing", fallback) === fallback,
    null_value_deletes: nullDelete,
    count_before_clear: table.size,
  };
  table.clear();
  hostObjectTableResults.count_after_clear = table.size;
}
if (testCase.kind === "host_context_non_json_value") {
  const contextClient = new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY });
  const context = new ContextStore(contextClient);
  const value = { self: null, toString: () => "host-value-preview" };
  value.self = value;
  const revision = context.set("opaque", value);
  const nullValueRevision = context.setHostValue("null-value", null);
  const nullValuePresent = context.has("null-value");
  const nullValueDeleted = context.delete("null-value");
  hostContextResults = {
    revision,
    identity_preserved: context.getHostValue("opaque") === value,
    has_after_set: context.has("opaque"),
    prompt_contains_preview: context.prompt().includes("host-value-preview"),
    deleted: context.delete("opaque"),
    absent_after_delete: !context.has("opaque"),
    null_value_revision: nullValueRevision,
    null_value_present: nullValuePresent,
    null_value_deleted: nullValueDeleted,
    null_value_absent_after_delete: !context.has("null-value"),
  };
  context.close();
  contextClient.close();
}
let planResults = null;
if (planningPlan) {
  planResults = { steps: planningPlan.steps(), markdown: planningPlan.toMarkdown() };
  planningPlan.close();
  planningClient.close();
}
if (testCase.plan_state) {
  const planClient = new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY });
  const plan = new Plan(planClient);
  plan.update([
    { title: "Inspect", status: "completed", notes: "evidence collected" },
    { id: "custom", title: "Implement", status: "in_progress", notes: "patch pending" },
  ]);
  planResults = { steps: plan.steps(), markdown: plan.toMarkdown() };
  plan.close();
}
let memoryResults = null;
if (testCase.agents_md_memory) {
  const directory = mkdtempSync(join(tmpdir(), "ish-conformance-agents-md-"));
  const path = join(directory, "AGENTS.md");
  writeFileSync(path, "# Project Notes\nExisting guidance.\n", "utf8");
  const memoryClient = new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY });
  const memory = new AgentsMdMemory(memoryClient, path);
  const initial = memory.load();
  memory.append("Use the shared API.");
  memory.appendPitfall("Avoid stale state", "cross-SDK");
  memoryResults = { initial, final: memory.load() };
  memory.close();
  rmSync(directory, { recursive: true, force: true });
}
if (testCase.memory_store) {
  const factoryScopeProbe = new MemoryStore(portableMemoryClient);
  factoryScopeProbe.store("default-scope-probe", "Default scope is Rust-owned.");
  const factoryScopeEntry = factoryScopeProbe.search("Default scope is Rust-owned.").entries[0];
  const emptyDefaultScopeProbe = new MemoryStore(portableMemoryClient, "");
  emptyDefaultScopeProbe.store("empty-default-scope-probe", "Empty default scope is Rust-owned.");
  const emptyDefaultScopeEntry = emptyDefaultScopeProbe.search("Empty default scope is Rust-owned.").entries[0];
  const search = portableMemory.search("quartz ledger invoice", "project");
  const defaultScopeEntry = portableMemory.search("Remember the shared API.").entries[0];
  const emptyScopeEntry = portableMemory.search("A deliberate empty scope.").entries[0];
  memoryResults = {
    default_scope_name: defaultScopeEntry.scope,
    factory_default_scope_name: factoryScopeEntry.scope,
    empty_default_scope_name: emptyDefaultScopeEntry.scope,
    empty_scope_name: emptyScopeEntry.scope,
    default_scope_value: portableMemory.get("default-note"),
    override_scope_value: portableMemory.get("invoice", "project"),
    search_entries: search.entries,
    recall_contains: portableMemory.recallFormatted("quartz ledger invoice", "project"),
    prompt_contains: portableMemory.systemPromptBlock(),
    tool_names: portableMemory.agentTools().map((item) => item.name),
    persisted_value: portableMemory.get("model-note"),
  };
  factoryScopeProbe.close();
  emptyDefaultScopeProbe.close();
  if (testCase.durable_memory) {
    portableMemory.store("durable-pref", "reusable preference", "user");
    const reopened = new MemoryStore(portableMemoryClient, "team", {
      persistence: durableMemoryPersistence, namespace: "conformance-memory-user-a",
    });
    const isolated = new MemoryStore(portableMemoryClient, "team", {
      persistence: durableMemoryPersistence, namespace: "conformance-memory-user-b",
    });
    memoryResults.durable_reopened_value = reopened.get("durable-pref", "user") ?? null;
    memoryResults.durable_search_count = reopened.search("reusable preference", "user").entries.length;
    memoryResults.durable_namespace_isolated = isolated.get("durable-pref", "user") === undefined;
    reopened.close(); isolated.close();
  }
  portableMemory.store("async-adapter-probe", "Stored through async API", "async");
  const asyncAdapterMatches = portableMemory.search("Stored through async API", "async").entries;
  const asyncAdapterValue = portableMemory.get("async-adapter-probe", "async");
  memoryResults.store_get_search_roundtrip = asyncAdapterValue === "Stored through async API"
    && asyncAdapterMatches.length === 1
    && asyncAdapterMatches[0].scope === "async"
    && asyncAdapterMatches[0].key === "async-adapter-probe"
    && asyncAdapterMatches[0].content === "Stored through async API";
  portableMemory.store("shared-config", "Alpha deployment target", "team");
  portableMemory.store("shared-config", "Beta deployment target", "project");
  portableMemory.store("shared-config", "Gamma deployment target", "team");
  memoryResults.duplicate_scope_project_value = portableMemory.get("shared-config", "project");
  memoryResults.duplicate_scope_unscoped_value = portableMemory.get("shared-config");
  memoryResults.old_terms_removed_after_overwrite = portableMemory.search("Alpha deployment target").entries.length === 0;
  const updatedSearch = portableMemory.search("Gamma deployment target").entries;
  memoryResults.new_terms_searchable_after_overwrite = updatedSearch.length === 1
    && updatedSearch[0].scope === "team"
    && updatedSearch[0].key === "shared-config"
    && updatedSearch[0].content === "Gamma deployment target";
  portableMemory.clear();
  memoryResults.cleared_value = portableMemory.get("invoice", "project") ?? null;
  portableMemory.close();
  durableMemoryPersistence?.close();
  if (durableMemoryRoot) rmSync(durableMemoryRoot, { recursive: true, force: true });
  factoryScopeProbe.close();
  portableMemoryClient.close();
}
let eventResults = null;
if (testCase.event_bus) {
  const eventClient = new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY });
  const bus = new EventBus(eventClient);
  const mailbox = new BoundedMailbox(eventClient);
  const subscription = bus.subscribe("tasks.ready");
  bus.publish("tasks.ready", { task: "inspect", attempt: 2 }, "conformance");
  const poll = bus.poll(subscription);
  const event = bus.history()[0];
  const defaultLimitSubscription = bus.subscribe("limit.default");
  for (let index = 0; index < 102; index++) bus.publish("limit.default", { sequence: index }, "conformance");
  const defaultLimitPoll = bus.poll(defaultLimitSubscription);
  const zeroLimitSubscription = bus.subscribe("limit.zero");
  for (let index = 0; index < 2; index++) bus.publish("limit.zero", { sequence: index }, "conformance");
  const zeroLimitPoll = bus.poll(zeroLimitSubscription, 0);
  let negativeLimitError = null;
  try { bus.poll(zeroLimitSubscription, -1); }
  catch (error) { negativeLimitError = error.message; }
  bus.publish("inbox.worker", { message: "timestamp probe" }, "conformance");
  const inboxSinceZero = bus.inbox("worker", undefined, 0);
  const inboxSinceFuture = bus.inbox("worker", undefined, 4102444800);
  mailbox.send("stats.probe", { sequence: 1 });
  const mailboxStats = mailbox.stats();
  const overrideMailbox = new BoundedMailbox(eventClient, { maxQueueMessages: 1 });
  overrideMailbox.send("override.probe", { sequence: 1 });
  overrideMailbox.send("override.probe", { sequence: 2 });
  const overrideStats = overrideMailbox.stats();
  eventResults = { topic: event.topic, source: event.source, payload: JSON.parse(poll.messages[0]), lagged: poll.lagged, count: poll.messages.length,
    default_limit_count: defaultLimitPoll.messages.length, zero_limit_count: zeroLimitPoll.messages.length,
    negative_limit_error: negativeLimitError,
    telemetry_tags: mailbox.staticTelemetryTags("WorkflowStateTransitions", "success"),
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
let eventCallbackResults = null;
if (testCase.kind === "host_event_bus_callbacks") {
  const callbackClient = new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY });
  const bus = new EventBus(callbackClient, undefined, 1);
  const received = [];
  const unmatched = [];
  const batchReceived = [];
  const removeGood = bus.subscribe("callbacks.ok", (event) => {
    received.push({ topic: event.topic, source: event.source, payload: event.payload });
  });
  bus.subscribe("callbacks.unmatched", (event) => unmatched.push(event.topic));
  bus.publish("callbacks.ok", { value: 1 }, "conformance");
  removeGood();
  bus.publish("callbacks.ok", { value: 2 }, "conformance");
  bus.subscribe("callbacks.batch", (event) => batchReceived.push(event.payload));
  bus.publishBatch([
    { topic: "callbacks.batch", payload: { sequence: 1 } },
    { topic: "callbacks.batch", payload: { sequence: 2 } },
  ], "conformance");
  const dedupReceived = [];
  const dedupHandler = (event) => dedupReceived.push(event.payload);
  bus.subscribe("callbacks.dedup.*", dedupHandler);
  bus.subscribe("callbacks.dedup.p0", dedupHandler);
  bus.subscribe("callbacks.dedup*", dedupHandler);
  bus.publish("callbacks.dedup.p0", { sequence: 1 }, "conformance");
  bus.subscribe("callbacks.fail.sync", () => { throw new Error("callback failure"); });
  bus.publish("callbacks.fail.sync", { sequence: 1 }, "conformance");
  bus.subscribe("callbacks.fail.async", async () => { throw new Error("async callback failure"); });
  bus.publish("callbacks.fail.async", { sequence: 2 }, "conformance");
  await Promise.resolve();
  await Promise.resolve();
  const failures = bus.deliveryFailures;
  eventCallbackResults = {
    received,
    unmatched_count: unmatched.length,
    batch_payloads: batchReceived,
    dedup_callback_count: dedupReceived.length,
    failure_count_before_clear: failures.length,
    last_failure_topic: failures.at(-1)?.topic ?? null,
    last_failure_type: failures.at(-1)?.error_type ?? null,
    failure_timestamp_present: (failures.at(-1)?.timestamp ?? 0) > 0,
  };
  bus.clearDeliveryFailures();
  eventCallbackResults.failure_count_after_clear = bus.deliveryFailures.length;
  bus.close();
  callbackClient.close();
}
let mailboxA2ALimitResults = null;
if (testCase.mailbox_a2a_limit_probes) {
  const limitClient = new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY });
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
  };
  defaultMailbox.close(); zeroMailbox.close(); defaultRouter.close(); zeroCapacityRouter.close();
  zeroHistoryRouter.close(); limitClient.close();
}
if (testCase.id === "protocol_event_wire_state_boundaries" || testCase.protocol_event_wire_state_probes) {
  const probeClient = new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY });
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
  const aguiDefaultTimestamp = new AGUIEvent(probeClient, "token", "default timestamp").timestamp;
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
let workflowResults = null;
if (testCase.kind === "workflow_adapter") {
  const client = new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY });
  const rows = new Map();
  const key = (request) => `${request.workflow_id}/${request.step_name}/${request.step_key}`;
  const store = PersistenceStore.fromWorkflowAdapter(client, {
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
  const wf = new DurableWorkflow(client, "adapter-workflow", store);
  let callbackCount = 0;
  const execute = () => { callbackCount += 1; return { answer: 42 }; };
  try {
    const first = await wf.runHostStep("work", { value: 1 }, execute, { stepKey: "fixed" });
    const replay = await wf.runHostStep("work", { value: 1 }, execute, { stepKey: "fixed" });
    workflowResults = { first, replay, callback_count: callbackCount };
  } finally { wf.close(); store.close(); client.close(); }
}
if (testCase.kind === "workflow_callback_step_lifecycle") {
  const callbackClient = new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY });
  const store = new PersistenceStore(callbackClient);
  const workflow = new DurableWorkflow(callbackClient, "conformance-callback-lifecycle", store);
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
    await workflow.runHostStep("callback_lifecycle", input, execute, options);
    throw new Error("callback step did not pause for approval");
  } catch (error) {
    if (!(error instanceof WorkflowStepApprovalRequiredError)) throw error;
    approval = error;
  }
  const pausedCount = callbackCount;
  try {
    workflow.approve(approval.snapshotId);
    const resumed = await workflow.runHostStep("callback_lifecycle", input, execute, options);
    const replay = await workflow.runHostStep("callback_lifecycle", input, execute, options);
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
  const helperClient = new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY });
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
  const workflowClient = new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY });
  const workflow = new DurableWorkflow(workflowClient, "conformance-approval-workflow");
  let callbackCount = 0;
  const input = { invoice: "INV-42" };
  const execute = (state) => {
    callbackCount += 1;
    return { invoice: state.invoice, decision: "approved" };
  };
  let snapshotId;
  try {
    await workflow.runHostStep("approve_invoice", input, execute, { requiresApproval: true, stepKey: "conformance-approval-step" });
    throw new Error("workflow step did not pause for approval");
  } catch (error) {
    if (!(error instanceof WorkflowStepApprovalRequiredError)) throw error;
    snapshotId = error.snapshotId;
  }
  const pending = workflow.steps().find((step) => step.snapshot_id === snapshotId);
  const pausedCount = callbackCount;
  workflow.approve(snapshotId);
  const resumed = await workflow.runHostStep("approve_invoice", input, execute, { requiresApproval: true, stepKey: "conformance-approval-step" });
  const replayed = await workflow.runHostStep("approve_invoice", input, execute, { requiresApproval: true, stepKey: "conformance-approval-step" });
  const final = workflow.steps().filter((step) => step.step_name === "approve_invoice").at(-1);
  workflowResults = {
    pending_status: pending?.status,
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
  const client = new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY });
  const store = new PersistenceStore(client, { mode: "Memory" });
  const input = { args: [{ value: "same" }], kwargs: {} };
  let calls = 0;
  const execute = (value) => {
    calls += 1;
    return value.args[0];
  };
  try {
    for (let run = 0; run < 2; run++) {
      const workflow = new DurableWorkflow(client, "implicit-position-workflow", store);
      try {
        await workflow.runHostStep("repeat_same", input, execute);
        await workflow.runHostStep("repeat_same", input, execute, { stepKey: "explicit-key" });
        await workflow.runHostStep("repeat_same", input, execute);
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
  const workflowClient = new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY });
  const workflow = new DurableWorkflow(workflowClient, "conformance-reject-workflow");
  let callbackCount = 0;
  let snapshotId;
  try {
    await workflow.runHostStep("reject_publish", { draft: "hello" }, (state) => {
      callbackCount += 1;
      return state;
    }, { requiresApproval: true, stepKey: "conformance-reject-step" });
    throw new Error("workflow step did not pause for approval");
  } catch (error) {
    if (!(error instanceof WorkflowStepApprovalRequiredError)) throw error;
    snapshotId = error.snapshotId;
  }
  const pending = workflow.steps().find((step) => step.snapshot_id === snapshotId);
  workflow.reject(snapshotId, "policy denied");
  const final = workflow.steps().find((step) => step.snapshot_id === snapshotId);
  workflowResults = {
    pending_status: pending?.status,
    final_status: final?.status,
    feedback: final?.error,
    callback_count: callbackCount,
  };
  workflow.close();
  workflowClient.close();
}
if (testCase.kind === "workflow_subagent_portable_ops") {
  const operationClient = new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY });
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
if (testCase.kind === "subagent_config_validation") {
  const validationClient = new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY });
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
  const evaluationClient = new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY });
  const evaluation = new EvaluationClient(evaluationClient);
  const cases = [
    { id: "good", input: "q1", tags: ["quality", "answer"], observed: { content: "Answer 42", history: [], duration_ms: 2, total_tokens: 5, total_cost_usd: 0 }, expected: { expected_output_contains: "42" } },
    { id: "bad", input: "q2", tags: ["quality"], observed: { content: "No answer", history: [], duration_ms: 3, total_tokens: 8, total_cost_usd: 0 }, expected: { expected_output_contains: "42" } },
  ];
  const artifact = evaluation.buildArtifact(cases);
  const byTag = evaluation.aggregateByTag(artifact);
  const gate = evaluation.qualityGate(artifact, { min_pass_rate_pct: 50, max_total_tokens: 20 });
  const replayed = evaluation.replayArtifact(artifact);
  const parsedJsonl = evaluation.parseJsonl('# case\n{"id":"jsonl","input":"probe"}\n');
  const scoreboard = evaluation.formatScoreboard({ passed: 1, total: 1, accuracy_pct: 100, avg_duration_ms: 2.5, total_tokens: 5, results: [{ case_id: "jsonl", passed: true, turns: 1, duration_ms: 2.5, tokens: 5, tools_called: [], failure_reasons: [] }] });
  const diff = evaluation.diff(artifact, artifact);
  const persistence = new PersistenceStore(evaluationClient);
  evaluation.saveRun(persistence.handle, "conformance-eval-run", artifact);
  const tamperedArtifact = JSON.parse(JSON.stringify(artifact));
  tamperedArtifact.source_cases[0].observed.content += " tampered";
  let tamperedDiffRejected = false;
  try { evaluation.diff(artifact, tamperedArtifact); } catch { tamperedDiffRejected = true; }
  let tamperedRunSaveRejected = false;
  try { evaluation.saveRun(persistence.handle, "conformance-tampered-run", tamperedArtifact); }
  catch { tamperedRunSaveRejected = true; }
  const savedRun = evaluation.getRun(persistence.handle, "conformance-eval-run");
  const savedRuns = evaluation.listRuns(persistence.handle);
  const finalized = evaluation.finalizeRun(
    [{ id: "first", input: "one", expected_output_contains: "1" }, { id: "second", input: "two", expected_output_contains: "2" }],
    [{ id: "second", observed: { content: "2", history: [], duration_ms: 2 } }, { id: "first", observed: { content: "1", history: [], duration_ms: 1 } }],
    true, false,
  );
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
  const claimClient = new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY });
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
  const firstClaim = persistence.claimIrreversibleIntent(intent);
  const completedResult = '{"receipt":"RCPT-51"}';
  persistence.updateIntentStatus(intent.intent_id, "Completed", completedResult);
  const completedReplay = persistence.claimIrreversibleIntent({
    ...intent, status: "Completed", updated_at: 2, result_json: completedResult,
  });
  persistence.startTrace("default-trace");
  persistence.finishTrace("default-trace");
  const traceDefaults = persistence.listTraces()[0];
  persistence.logSpan({ spanId: "child-span", traceId: "default-trace", name: "child", entityType: "tool", parentSpanId: "parent-span", output: { ok: true }, durationMs: 1 });
  const spanParentId = persistence.listSpans("default-trace")[0].parent_span_id;
  const sharedSnapshot = { value: [1, true], nested: { format: "json" } };
  persistence.saveSnapshot("shared-snapshot", sharedSnapshot);
  const restoredSnapshot = persistence.getSnapshot("shared-snapshot");
  const snapshotRoundTrip = restoredSnapshot.payload.value[0] === 1
    && restoredSnapshot.payload.value[1] === true
    && restoredSnapshot.payload.nested.format === "json";
  persistence.saveSessionMessage("shared-session", "assistant", "session-value", { name: "session-agent" });
  const restoredMessages = persistence.getSessionMessages("shared-session");
  const sessionRoundTrip = restoredMessages.length === 1
    && restoredMessages[0].role === "assistant"
    && restoredMessages[0].content === "session-value"
    && restoredMessages[0].name === "session-agent";
  persistence.saveStep({ snapshotId: "shared-step", workflowId: "shared-workflow", stepName: "persist", stepKey: "key", input: { source: "test" }, output: { ok: true }, durationMs: 7 });
  const restoredStep = persistence.getStep("shared-step");
  const workflowStepRoundTrip = restoredStep !== undefined
    && restoredStep.workflow_id === "shared-workflow"
    && restoredStep.step_name === "persist"
    && restoredStep.step_key === "key"
    && restoredStep.input.source === "test"
    && restoredStep.output.ok === true
    && restoredStep.status === "completed";
  persistence.saveSnapshot("claimed-snapshot", { snapshot_id: "claimed-snapshot", value: 1 });
  const claimedSnapshotRevision = persistence.getSnapshot("claimed-snapshot").revision;
  const claimedSnapshotOwned = persistence.claimResume("claimed-snapshot", claimedSnapshotRevision, "conformance-claim");
  if (!claimedSnapshotOwned) throw new Error("could not claim snapshot for conformance write");
  const snapshotClaimSuccess = persistence.saveSnapshotClaimed(
    "claimed-snapshot", claimedSnapshotRevision, "conformance-claim",
    { snapshot_id: "claimed-snapshot", value: 2 }, 1700000001,
  );
  const snapshotClaimConflict = persistence.saveSnapshotClaimed(
    "claimed-snapshot", claimedSnapshotRevision, "conformance-claim",
    { snapshot_id: "claimed-snapshot", value: 3 }, 1700000002,
  );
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
  const persistenceClient = new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY });
  const defaultStore = new PersistenceStore(persistenceClient, { mode: "Memory" });
  const zeroStore = new PersistenceStore(persistenceClient, { mode: "Memory", capacity: 0 });
  defaultStore.startTrace("limit-trace");
  defaultStore.finishTrace("limit-trace");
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
  telemetryStore.setDiagnosticCapacity(2);
  for (let i = 1; i <= 3; i++) {
    telemetryStore.recordDiagnostic("write", "IOError", `failure-${i}`, i);
    telemetryStore.recordCommitLatency(i * 10);
  }
  const fifoMessages = telemetryStore.diagnostics().map(row => row.message);
  const latency = telemetryStore.getCommitLatencyPercentiles();
  telemetryStore.clearDiagnostics();
  const cleared = telemetryStore.diagnostics().length === 0;
  let rejected = false;
  try { telemetryStore.setDiagnosticCapacity(0); } catch { rejected = true; }
  telemetryStore.close();
  persistenceLimitResults = {
    default_capacity: defaultStore.ringBufferStats().capacity,
    zero_capacity: zeroStore.ringBufferStats().capacity,
    default_trace_limit_count: defaultStore.listTraces().length,
    zero_trace_limit_count: defaultStore.listTraces(0).length,
    default_workflow_limit_count: defaultStore.listWorkflows().length,
    zero_workflow_limit_count: defaultStore.listWorkflows(0).length,
    invalid_errors: invalidErrors,
    telemetry: { fifo_messages: fifoMessages, latency, cleared, invalid_capacity_rejected: rejected },
  };
  defaultStore.close();
  zeroStore.close();
}
let httpServerPolicyResults = null;
if (testCase.kind === "http_server_policy") {
  const policyClient = new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY });
  const policy = new HttpServerPolicy(policyClient);
  const normalizeRoute = (method, target, body = "", accept = "") => {
    const value = policy.planRoute(method, target, body, accept);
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
  try { policy.validateBind(); } catch { bindDefaultAllowed = false; }
  let bindRemoteWithAuthAllowed = true;
  try { policy.validateBind("0.0.0.0", true); } catch { bindRemoteWithAuthAllowed = false; }
  let bindRemoteWithoutAuthRejected = false;
  try { policy.validateBind("0.0.0.0", false); } catch { bindRemoteWithoutAuthRejected = true; }
  let invalidRouteBodyRejected = false;
  try { policy.planRoute("POST", "/run", "not-json"); } catch { invalidRouteBodyRejected = true; }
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
    request_authenticated: normalizeValidation(policy.validateRequest("Bearer token", "token", 10, 10)),
    request_rejected_auth: normalizeValidation(policy.validateRequest("Bearer wrong", "token", 1, 10)),
    request_rejected_size: normalizeValidation(policy.validateRequest("", null, 11, 10)),
    request_rejected_framing: normalizeValidation(policy.validateRequest("", null, 0, 10, "gzip, chunked", false)),
    request_chunked: normalizeValidation(policy.validateRequest("", null, 0, 10, "chunked", false)),
    request_conflicting_framing: normalizeValidation(policy.validateRequest("", null, 0, 10, "chunked", true)),
    route_health: normalizeRoute("GET", "/health"),
    route_run: normalizeRoute("POST", "/run", '{"prompt":"hello"}'),
    route_stream: normalizeRoute("GET", "/stream?prompt=hello+world&format=ndjson"),
    route_events: normalizeRoute("GET", "/events?topic=agent%2Fdone"),
    route_lookup: normalizeRoute("GET", "/v1/approvals/snap-1"),
    route_resume: normalizeRoute("POST", "/resume/snap-2", '{"approved":false,"feedback":"retry"}'),
    route_not_found: normalizeRoute("GET", "/missing"),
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

process.stdout.write(JSON.stringify({
  content: streamedContent ?? result?.content ?? null,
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
  prompt_tokens: streamMetrics?.prompt_tokens ?? result?.prompt_tokens ?? 0,
  completion_tokens: streamMetrics?.completion_tokens ?? result?.completion_tokens ?? 0,
  total_tokens: streamMetrics?.total_tokens ?? result?.total_tokens ?? 0,
  total_cost_usd: streamMetrics?.total_cost_usd ?? result?.total_cost_usd ?? 0,
  state,
  durable_state_results: durableStateResults,
  host_context_results: hostContextResults,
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
  abi_validation_probe_results: abiValidationProbeResults,
  host_object_table_results: hostObjectTableResults,
  security_results: securityResults,
  plan_results: planResults,
  memory_results: memoryResults,
  event_results: eventResults,
  event_callback_results: eventCallbackResults,
  mailbox_a2a_limit_results: mailboxA2ALimitResults,
  async_delegation_results: asyncDelegationResults,
  workflow_results: workflowResults,
  evaluation_results: evaluationResults,
  persistence_results: persistenceResults,
  persistence_limit_results: persistenceLimitResults,
  http_server_policy_results: httpServerPolicyResults,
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
  abi: new IshClient({ libraryPath: process.env.ISH_CORE_LIBRARY }).invoke("abi.schema", {}),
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
