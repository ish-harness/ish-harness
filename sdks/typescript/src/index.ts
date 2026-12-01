import koffi from "koffi";
import { existsSync } from "node:fs";
import { readFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import { Buffer } from "node:buffer";
import { randomBytes } from "node:crypto";
import { createInterface } from "node:readline";
import {
  createServer,
  type IncomingMessage,
  type Server,
  type ServerResponse,
} from "node:http";
import type { Readable, Writable } from "node:stream";
import { delimiter, join } from "node:path";

export type JsonPrimitive = string | number | boolean | null;
export type JsonValue =
  | JsonPrimitive
  | JsonValue[]
  | { [key: string]: JsonValue };
export type JsonObject = { [key: string]: JsonValue };

/** Exact JSON integer forms used by StorageConnector for Rust u64/usize values. */
export type StorageInteger = number | bigint | string;
export type StorageJsonValue = JsonPrimitive | bigint | StorageJsonValue[] | { [key: string]: StorageJsonValue };
export type StorageJsonObject = { [key: string]: StorageJsonValue };

function parseStorageJson(text: string): unknown {
  type ParseWithSource = (text: string, reviver?: (this: unknown, key: string, value: unknown, context?: { source?: string }) => unknown) => unknown;
  const parseWithSource = JSON.parse as ParseWithSource;
  return parseWithSource(text, function (_key, value, context) {
    if (typeof value === "number" && !Number.isSafeInteger(value)) {
      const source = context?.source;
      if (source === undefined && Number.isInteger(value)) {
        throw new Error(
          "This Node.js version cannot losslessly parse large StorageConnector integers; use Node.js with JSON.parse reviver source support",
        );
      }
      if (/^-?\d+$/.test(source ?? "")) return BigInt(source!);
    }
    return value;
  });
}

function stringifyStorageJson(value: unknown, rejectUnsafeNumbers = false): string {
  const rawJSON = (JSON as unknown as { rawJSON?: (text: string) => unknown }).rawJSON;
  const encoded = JSON.stringify(value, (_key, item: unknown) => {
    if (rejectUnsafeNumbers && typeof item === "number" && Number.isInteger(item) && !Number.isSafeInteger(item)) {
      throw new RangeError("StorageConnector integer numbers must be safe integers; use bigint or a decimal string");
    }
    if (typeof item === "bigint") {
      if (item < -(1n << 63n) || item > (1n << 64n) - 1n) {
        throw new RangeError("StorageConnector integers must fit Rust JSON's signed or unsigned 64-bit range");
      }
      if (!rawJSON) throw new Error("This Node.js version cannot serialize exact StorageConnector integers");
      return rawJSON(item.toString());
    }
    return item;
  });
  if (encoded === undefined) throw new TypeError("StorageConnector callback result is not JSON serializable");
  return encoded;
}

function storageInteger(value: unknown, field: string): StorageInteger | undefined {
  if (value == null) return undefined;
  if (typeof value === "bigint") {
    if (value < 0n || value > (1n << 64n) - 1n) throw new RangeError(`${field} must be an unsigned 64-bit integer`);
    return value;
  }
  if (typeof value === "string" && /^\d+$/.test(value)) {
    const parsed = BigInt(value);
    if (parsed > (1n << 64n) - 1n) throw new RangeError(`${field} must be an unsigned 64-bit integer`);
    return parsed;
  }
  if (typeof value === "number" && Number.isSafeInteger(value) && value >= 0) return value;
  throw new RangeError(`${field} must be a non-negative safe integer, bigint, or decimal string`);
}

/** Thread-safe host record store; putIf must compare revisions atomically. */
export interface StorageConnector {
  get(collection: string, key: string): StorageJsonObject | null | Promise<StorageJsonObject | null>;
  put(collection: string, key: string, record: StorageJsonObject): void | Promise<void>;
  putIf(collection: string, key: string, record: StorageJsonObject, expectedRevision?: StorageInteger): boolean | Promise<boolean>;
  query(collection: string, filters: StorageJsonObject, orderBy?: string, descending?: boolean, limit?: StorageInteger): StorageJsonObject[] | Promise<StorageJsonObject[]>;
  delete(collection: string, key: string): boolean | Promise<boolean>;
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

async function awaitPolicyCallback(
  callback: (
    request: JsonObject,
  ) => boolean | PolicyDecision | Promise<boolean | PolicyDecision>,
  request: JsonObject,
  signal?: AbortSignal,
): Promise<boolean | PolicyDecision> {
  if (!signal) return callback(request);
  if (signal.aborted) {
    throw new Error("StreamCancelled: execution cancelled", {
      cause: signal.reason,
    });
  }
  let onAbort: (() => void) | undefined;
  const aborted = new Promise<never>((_, reject) => {
    onAbort = () =>
      reject(
        signal.reason ??
          new DOMException("The operation was aborted", "AbortError"),
      );
    signal.addEventListener("abort", onAbort, { once: true });
  });
  try {
    return await Promise.race([Promise.resolve(callback(request)), aborted]);
  } catch (error) {
    if (signal.aborted) {
      throw new Error("StreamCancelled: execution cancelled", {
        cause: signal.reason,
      });
    }
    throw error;
  } finally {
    if (onAbort) signal.removeEventListener("abort", onAbort);
  }
}

export interface AbiValidation extends JsonObject {
  operation: string;
  schema_available: boolean;
  valid: boolean;
  errors: JsonValue[];
}

export interface IshError extends Error {
  code?: string;
  details?: JsonValue;
}

export interface StreamEvent {
  event_type: string;
  data: JsonValue;
  event_id?: string;
  trace_id?: string;
  session_id?: string;
  sequence?: number;
  tool_call_id?: string;
}

export interface NativeOptions {
  /** Absolute path to libish_core. Defaults to ISH_CORE_LIBRARY or common build paths. */
  libraryPath?: string;
  /** Permit ABI minor differences while requiring the same major. Defaults to true. */
  allowNewerMinor?: boolean;
}

export interface ModelProviderFields {
  provider?: "openai_chat" | "openai_responses" | "anthropic" | "gemini";
  base_url?: string;
  api_key?: string;
  temperature?: number;
  timeout?: number;
  max_output_tokens?: number;
  retry_attempts?: number;
  reasoning_effort?: string;
  store?: boolean;
  extra_headers?: JsonObject | null;
  extra_body?: JsonObject | null;
  stream_options_include_usage?: boolean | null;
  anthropic_prompt_caching?: boolean;
  prompt_cost_per_million_tokens?: number | null;
  completion_cost_per_million_tokens?: number | null;
  cached_prompt_cost_per_million_tokens?: number | null;
  cache_write_cost_per_million_tokens?: number | null;
  cost_rate_provenance?: JsonObject | null;
  [key: string]: JsonValue | ModelProviderConfig[] | undefined;
}

export interface ModelOptions extends ModelProviderFields {
  name?: string;
  providers?: ModelProviderConfig[];
}

/** Common request delivered to a host-defined model by the Rust agent loop. */
export interface HostModelRequest {
  messages: Array<{
    role: string;
    content?: string | null;
    name?: string | null;
    tool_call_id?: string | null;
    tool_calls?: Array<{ id: string; name: string; arguments: JsonValue }>;
  }>;
  tools: JsonValue[];
  output_schema?: JsonValue;
  options: JsonValue;
}

/** A language-hosted model implementation. Agent orchestration remains in Rust. */
export interface HostModelProvider {
  options?: ModelOptions;
  generate(
    request: HostModelRequest,
  ): HostModelResponse | Promise<HostModelResponse>;
}

/** JSON response contract returned by a host-defined model implementation. */
export interface HostModelResponse {
  content?: string | null;
  tool_calls?: Array<{ id: string; name: string; arguments: JsonValue }>;
  prompt_tokens?: number;
  cached_prompt_tokens?: number;
  cache_write_tokens?: number;
  completion_tokens?: number;
  reasoning_tokens?: number;
  total_tokens?: number;
  latency_ms?: number;
  provider?: string;
  model?: string;
  estimated_cost_usd?: number | null;
  cost_rate_provenance?: JsonObject;
}

/** Typed provider entry consumed by the Rust ordered-fallback model cascade. */
export interface ModelProviderConfig extends ModelProviderFields {
  model: string;
}

/** Ordered provider fallback; request execution and fallback policy are Rust-owned. */
export class ModelCascade {
  readonly providers: readonly ModelProviderConfig[];

  constructor(providers: readonly (ModelOptions | ModelProviderConfig)[]) {
    const normalized = invokeRustOperation<{ providers: ModelProviderConfig[] }>(
      "model.cascade.normalize", { providers: providers as JsonObject[] },
    );
    this.providers = normalized.providers;
  }

  toModelOptions(): ModelOptions {
    return { providers: this.providers.map((provider) => ({ ...provider })) };
  }
}

export interface ToolDefinition {
  name: string;
  description?: string;
  parameters?: JsonObject;
  /** Rust operation to execute inside the shared runner, when applicable. */
  operation?: string;
  /** Return this string property from a Rust operation as the tool result. */
  result_text_field?: string;
  /** Fixed Rust-operation payload merged with model-provided arguments. */
  base_payload?: JsonObject;
  /** Host callback; Rust-generated descriptors may use it to route an operation
   * through the IshClient that owns the operation's handles. */
  /** The run's cancellation signal is supplied when the host callback starts. */
  execute?: (
    arguments_: JsonValue,
    signal?: AbortSignal,
  ) => unknown | Promise<unknown>;
  read_only?: boolean;
  return_direct?: boolean;
  exposed_to_model?: boolean;
  requires_approval?: boolean;
  secret_inputs?: string[];
  raw_handles?: boolean;
  parallel_safe?: boolean;
  mutates?: boolean;
  unfoldable?: boolean;
  unfold_strategy?: "zip" | "cartesian_product";
  /** Skill name that must be active before Rust exposes or executes this tool. */
  requires_skill?: string;
  /** Rust catalog handle that owns this tool's skill activation state. */
  skill_catalog_handle?: string;
}

export type HostSubagentHandler = (
  task: string,
  context?: string,
  signal?: AbortSignal,
) => unknown | Promise<unknown>;

/** A process-local child-agent callback exposed as an ordinary host tool. */
export class HostSubagent {
  readonly name: string;
  readonly description: string;
  readonly returnDirect: boolean;
  readonly requiresApproval: boolean;
  private readonly execute: HostSubagentHandler;

  constructor(options: {
    name: string;
    description: string;
    execute: HostSubagentHandler;
    returnDirect?: boolean;
    requiresApproval?: boolean;
  }) {
    this.name = options.name;
    this.description = options.description;
    this.execute = options.execute;
    this.returnDirect = options.returnDirect ?? false;
    this.requiresApproval = options.requiresApproval ?? false;
  }

  static forAgent(
    name: string,
    description: string,
    child: {
      run(
        prompt: string,
        options?: Partial<AgentOptions>,
        signal?: AbortSignal,
      ): Promise<{ content: string }>;
    },
    options: { returnDirect?: boolean; requiresApproval?: boolean } = {},
  ): HostSubagent {
    return new HostSubagent({
      name,
      description,
      execute: async (task, context, signal) => {
        const prompt = context ? `${task}\n\n[Context Data]:\n${context}` : task;
        return (await child.run(prompt, {}, signal)).content;
      },
      ...options,
    });
  }

  toToolDefinition(): ToolDefinition {
    const { tool } = invokeRustOperation<{ tool: ToolDefinition }>("subagent.task.schema", {
      standalone: true,
      host_subagents: [{
        name: this.name,
        description: this.description,
        return_direct: this.returnDirect,
        requires_approval: this.requiresApproval,
      }],
    });
    return {
      ...tool,
      execute: (arguments_, signal) => {
        const { prompt, context } = invokeRustOperation<{ prompt: string; context: string | null }>(
          "subagent.task.normalize",
          { standalone: true, arguments: arguments_ },
        );
        return this.execute(prompt, context ?? undefined, signal);
      },
    };
  }

  invokeTask(task: string, context?: string, signal?: AbortSignal): unknown | Promise<unknown> {
    return this.execute(task, context, signal);
  }
}

function invokeRustOperation<T>(operation: string, payload: JsonObject = {}): T {
  return parseEnvelope<T>(
    loadNativeAgentAddon().invokeJson(operation, JSON.stringify(payload)),
  );
}

function hostSubagentTaskTool(subagents: HostSubagent[]): ToolDefinition {
  const byName = new Map(subagents.map((subagent) => [subagent.name, subagent]));
  const hostDescriptors = subagents.map((subagent) => ({
    name: subagent.name,
    description: subagent.description,
    return_direct: subagent.returnDirect,
    requires_approval: subagent.requiresApproval,
  }));
  const { tool } = invokeRustOperation<{ tool: ToolDefinition }>(
    "subagent.task.schema",
    { host_subagents: hostDescriptors, include_description: true },
  );
  return {
    ...tool,
    execute: (arguments_, signal) => {
      if (typeof arguments_ !== "object" || arguments_ === null || Array.isArray(arguments_))
        throw new TypeError("Subagent task arguments must be an object");
      const normalized = invokeRustOperation<{
        subagent_name: string;
        prompt: string;
        context?: string;
      }>("subagent.task.normalize", { arguments: arguments_ as JsonObject });
      const target = byName.get(normalized.subagent_name);
      if (!target)
        return invokeRustOperation<{ unknown_message: string }>("subagent.task.schema", {
          host_subagents: hostDescriptors, unknown_name: normalized.subagent_name,
        }).unknown_message;
      return target.invokeTask(normalized.prompt, normalized.context, signal);
    },
  };
}

/** Portable child-agent definition executed by the Rust runner. */
export interface SubagentDefinition {
  name: string;
  description?: string;
  instructions?: string;
  /** Optional provider/model configuration; omitted means inherit the parent model. */
  model?: ModelOptions | JsonObject;
  /** Names of parent tools the child may use; omitted means inherit all tools except `task`. */
  tools?: string[];
  max_turns?: number;
  max_depth?: number;
  pass_by_reference?: boolean;
  /** Return the child result directly when it is the only configured child. */
  return_direct?: boolean;
  subagents?: Array<SubagentDefinition | HostSubagent>;
}

export interface AgentOptions {
  name?: string;
  /** Attach Rust-backed context and mount its shared Blackboard tools. */
  context?: ContextStore;
  /** Apply shared Rust preset defaults. Currently supported: "nano". */
  preset?: string;
  /** Keep persistence local and enable default secret masking when no handles are supplied. */
  sovereign?: boolean;
  /** Provider-backed draft model used for one speculative read-only tool prefetch. */
  speculative_draft_model?: ModelOptions;
  /** Only read-only tools without approval requirements may be prefetched. */
  speculative_gate?: "read_only";
  model?: string | ModelOptions | ModelCascade | HostModelProvider;
  instructions?: string;
  tools?: ToolDefinition[];
  /** Rust skill catalog whose activation state gates tools marked with requires_skill. */
  skill_catalog?: SkillCatalog;
  max_active_skills?: number;
  subagents?: Array<SubagentDefinition | HostSubagent>;
  max_depth?: number;
  pass_by_reference?: boolean;
  /** Include these Rust ContextStore values as prompt projections. */
  context_keys?: string[];
  max_turns?: number;
  max_unfolded_calls?: number;
  max_total_tokens?: number;
  max_cost_usd?: number;
  prompt_cost_per_million_tokens?: number;
  completion_cost_per_million_tokens?: number;
  cached_prompt_cost_per_million_tokens?: number;
  cache_write_cost_per_million_tokens?: number;
  cost_rate_provenance?: JsonObject;
  on_budget_exceeded?: "raise" | "summarize_and_exit";
  enable_circuit_breaker?: boolean;
  auto_virtualize?: boolean;
  virtualize_threshold?: number;
  /** Replace oversized tool observations with a Rust-written artifact and preview. */
  context_offload?:
    | boolean
    | { max_bytes?: number; offload_dir?: string; preview_chars?: number };
  tombstone_observations?: boolean;
  tombstone_threshold?: number;
  context_compaction?: boolean;
  compaction_turn_threshold?: number;
  context_window_tokens?: number;
  structured_output_schema?: JsonObject;
  structured_output_retries?: number;
  guardrails?: JsonObject;
  artifact_barrier?: boolean;
  expected_artifacts?: string[];
  max_artifact_retries?: number;
  timeout?: number;
  history?: JsonValue[];
  trace_id?: string;
  trace_context?: JsonObject;
  session_id?: string;
  /** Shared Rust lifecycle hook. Awaitable for lifecycle events; model_chunk is a non-blocking notification. Return a replacement context to apply mutations. */
  lifecycle?: (
    request: LifecycleRequest,
  ) => LifecycleContext | void | Promise<LifecycleContext | void>;
  /** Host policy callback for async Rust agent runs; decision and sanitization results are normalized in Rust. */
  policy_engine?: (
    request: JsonObject,
  ) => boolean | PolicyDecision | Promise<boolean | PolicyDecision>;
  /** Apply the custom policy sanitizer to literal string tool arguments in the shared Rust runner. */
  sanitize_literal_arguments?: boolean;
  persistence_handle?: string;
  checkpoint_run_id?: string;
  resume_checkpoint?: boolean;
  execution_fingerprint?: string;
  worker_id?: number;
  initial_source_data?: JsonObject;
  inherited_source_data?: JsonObject;
  known_secrets?: string[];
  approved_actions?: JsonValue[];
  data_plane_policy?: JsonObject;
  data_policy_handle?: string;
  secret_masker_handle?: string;
  object_table_handle?: string;
  blob_table_handle?: string;
  skip_rust_deref?: boolean;
  resolve_source_data_in_rust?: boolean;
  [key: string]:
    | JsonValue
    | ToolDefinition[]
    | SubagentDefinition[]
    | ModelOptions
    | ModelCascade
    | HostModelProvider
    | ContextStore
    | SkillCatalog
    | ((
        request: LifecycleRequest,
      ) => LifecycleContext | void | Promise<LifecycleContext | void>)
    | ((
        request: JsonObject,
      ) => boolean | PolicyDecision | Promise<boolean | PolicyDecision>)
    | undefined;
}

export interface LifecycleRequest {
  event:
    | "before_model"
    | "after_model"
    | "model_error"
    | "model_chunk"
    | "before_tool"
    | "after_tool"
    | "tool_error";
  context: LifecycleContext;
  chunk?: string | null;
}

export interface LifecycleContext {
  trace_id: string;
  entity_type: "agent" | "model" | "tool" | "subagent" | "workflow";
  entity_name: string;
  span_id: string;
  parent_span_id?: string | null;
  input_payload?: JsonValue | null;
  output_payload?: JsonValue | null;
  error?: string | null;
  started_at_unix_ms: number;
  ended_at_unix_ms?: number | null;
  duration_ms?: number | null;
  metadata: JsonValue;
}

export interface AgentResult extends JsonObject {
  trace_id: string;
  content: string;
  history: JsonValue[];
  tool_calls_count: number;
  duration_ms: number;
  total_tokens: number;
  prompt_tokens: number;
  completion_tokens: number;
  total_cost_usd: number;
  model_usages: JsonValue[];
}

export interface ApprovalResumeSession {
  snapshot: JsonObject;
  plan: JsonObject;
  revision: number;
  claim_token: string;
}

export interface ApprovalResumeAction extends JsonObject {
  id: string;
  name: string;
  arguments: JsonObject;
  intent_id: string;
  idempotency_key: string;
}

export interface ApprovalResumeContext {
  snapshot: JsonObject;
  plan: JsonObject;
  history: JsonValue[];
  environmentDrift: Record<string, [string, string]>;
  environmentWarning: string | null;
}

export interface ApprovalRequestAction extends JsonObject {
  id: string;
  name: string;
  arguments: JsonObject;
}

/** Typed signal for a continuation that pauses again for human approval. */
export class ApprovalRequiredError extends Error {
  readonly sourceData: JsonObject;
  readonly inheritedSourceData: JsonObject;

  constructor(
    readonly reason: string,
    readonly action: ApprovalRequestAction,
    readonly snapshotId?: string,
    readonly history?: JsonValue[],
    sourceData: JsonObject = {},
    inheritedSourceData: JsonObject = {},
  ) {
    super(`Approval required: ${reason}`);
    this.name = "ApprovalRequiredError";
    this.sourceData = sourceData;
    this.inheritedSourceData = inheritedSourceData;
  }
}

export type SideEffectCapabilityTier =
  | "StableIdempotency"
  | "StatusLookup"
  | "Neither";

export interface TransactionalSideEffectRequest {
  intent_id: string;
  step_id: string;
  idempotency_key: string;
  tool_name: string;
  arguments: JsonValue;
  capability_tier: SideEffectCapabilityTier;
}

/** Runs host callbacks around the shared Rust side-effect state machine. */
export class TransactionalSideEffectSupport {
  constructor(
    private readonly client: IshClient,
    private readonly persistenceHandle: string,
  ) {
    if (!persistenceHandle.trim())
      throw new Error("persistenceHandle is required");
  }

  async execute<T extends JsonValue>(
    request: TransactionalSideEffectRequest,
    execute: (
      toolName: string,
      arguments_: JsonValue,
      idempotencyKey: string,
    ) => T | Promise<T>,
    statusLookup?: (
      idempotencyKey: string,
    ) => JsonValue | undefined | null | Promise<JsonValue | undefined | null>,
  ): Promise<T> {
    const requestJson = JSON.stringify({
      handle: this.persistenceHandle,
      intent_id: request.intent_id,
      step_id: request.step_id,
      idempotency_key: request.idempotency_key,
      tool_name: request.tool_name,
      arguments: request.arguments,
      capability_tier: request.capability_tier,
    });
    const raw = await loadNativeAgentAddon().runTransactionalSideEffectJson(
      requestJson,
      async (invocationJson) => {
        const invocation = JSON.parse(invocationJson) as {
          name: string;
          arguments: JsonValue;
        };
        if (invocation.name === "__ish_status_lookup") {
          if (!statusLookup)
            throw new Error("Status lookup required but not provided");
          return JSON.stringify(
            (await statusLookup(request.idempotency_key)) ?? null,
          );
        }
        if (invocation.name !== request.tool_name)
          throw new Error(`Unexpected side-effect callback '${invocation.name}'`);
        return JSON.stringify(
          (await execute(
            invocation.name,
            invocation.arguments,
            request.idempotency_key,
          )) ?? null,
        );
      },
    );
    return parseEnvelope<T>(raw);
  }
}

export class ApprovalEnvironmentDriftError extends Error {
  constructor(public readonly drift: Record<string, [string, string]>) {
    super(`Environmental drift: ${Object.keys(drift).length} files modified.`);
    this.name = "ApprovalEnvironmentDriftError";
  }
}

interface NativeAgentAddon {
  abiVersion(): number;
  invokeJson(operation: string, payloadJson: string): string;
  createStorageConnector(optionsJson: string,
    asyncCallback: (requestJson: string) => Promise<string>): string;
  runWorkflowGraphJson(graphJson: string, workflowId: string, initialStateJson: string,
    persistenceHandle: string, callback: (invocationJson: string) => Promise<string>): Promise<string>;
  runWorkflowCallbackStepJson(requestJson: string,
    callback: (invocationJson: string) => Promise<string>, signal?: AbortSignal): Promise<string>;
  runTransactionalSideEffectJson(requestJson: string,
    callback: (invocationJson: string) => Promise<string>): Promise<string>;
  invokeJsonWithStorageCallback(operation: string, payloadJson: string, storageHandle: string,
    syncCallback: (requestJson: string) => string): string;
  createCancellationToken(): bigint;
  cancelCancellationToken(token: bigint): void;
  freeCancellationToken(token: bigint): void;
  streamAgentSyncJson(
    requestJson: string,
    eventCallback: (eventJson: string) => void,
  ): string;
  streamAgentSyncCancelableJson(
    requestJson: string,
    eventCallback: (eventJson: string) => void,
    token: bigint,
  ): string;
  runAgentSyncWithPolicyJson(
    requestJson: string,
    policyCallback: (requestJson: string) => string,
  ): string;
  streamAgentSyncWithPolicyJson(
    requestJson: string,
    eventCallback: (eventJson: string) => void,
    policyCallback: (requestJson: string) => string,
  ): string;
  streamAgentSyncCancelableWithPolicyJson(
    requestJson: string,
    eventCallback: (eventJson: string) => void,
    policyCallback: (requestJson: string) => string,
    token: bigint,
  ): string;
  runAgentJson(
    requestJson: string,
    toolCallback: (invocationJson: string) => string | Promise<string>,
    signal?: AbortSignal,
  ): Promise<string>;
  streamAgentJson(
    requestJson: string,
    toolCallback: (invocationJson: string) => string | Promise<string>,
    eventCallback: (eventJson: string) => void,
    signal?: AbortSignal,
  ): Promise<string>;
  runAgentJsonWithLifecycle(
    requestJson: string,
    toolCallback: (invocationJson: string) => string | Promise<string>,
    lifecycleCallback: (requestJson: string) => string | Promise<string>,
    signal?: AbortSignal,
  ): Promise<string>;
  streamAgentJsonWithLifecycle(
    requestJson: string,
    toolCallback: (invocationJson: string) => string | Promise<string>,
    eventCallback: (eventJson: string) => void,
    lifecycleCallback: (requestJson: string) => string | Promise<string>,
    signal?: AbortSignal,
  ): Promise<string>;
  runAgentJsonWithCallbacks(
    requestJson: string,
    toolCallback: (invocationJson: string) => string | Promise<string>,
    policyCallback:
      | ((requestJson: string) => string | Promise<string>)
      | undefined,
    lifecycleCallback:
      | ((requestJson: string) => string | Promise<string>)
      | undefined,
    signal?: AbortSignal,
  ): Promise<string>;
  runAgentJsonWithModelCallback(
    requestJson: string,
    modelCallback: (requestJson: string) => string | Promise<string>,
    toolCallback:
      | ((invocationJson: string) => string | Promise<string>)
      | undefined,
    policyCallback:
      | ((requestJson: string) => string | Promise<string>)
      | undefined,
    lifecycleCallback:
      | ((requestJson: string) => string | Promise<string>)
      | undefined,
    signal?: AbortSignal,
  ): Promise<string>;
  streamAgentJsonWithModelCallback(
    requestJson: string,
    modelCallback: (requestJson: string) => string | Promise<string>,
    toolCallback:
      | ((invocationJson: string) => string | Promise<string>)
      | undefined,
    eventCallback: (eventJson: string) => void,
    policyCallback:
      | ((requestJson: string) => string | Promise<string>)
      | undefined,
    lifecycleCallback:
      | ((requestJson: string) => string | Promise<string>)
      | undefined,
    signal?: AbortSignal,
  ): Promise<string>;
  streamAgentJsonWithCallbacks(
    requestJson: string,
    toolCallback: (invocationJson: string) => string | Promise<string>,
    eventCallback: (eventJson: string) => void,
    policyCallback:
      | ((requestJson: string) => string | Promise<string>)
      | undefined,
    lifecycleCallback:
      | ((requestJson: string) => string | Promise<string>)
      | undefined,
    signal?: AbortSignal,
  ): Promise<string>;
}

type Envelope<T> =
  | { ok: true; data: T }
  | { ok: false; error: string; code?: string; details?: JsonValue };
// Koffi functions are dynamically typed at runtime; keep the unsafe boundary localized here.
type NativeFn = (...args: any[]) => any;

function candidateLibraries(): string[] {
  const filename =
    process.platform === "win32"
      ? "ish_core.dll"
      : process.platform === "darwin"
        ? "libish_core.dylib"
        : "libish_core.so";
  const roots = (process.env["ISH_LIBRARY_PATH"] ?? "")
    .split(delimiter)
    .filter(Boolean);
  const packageNativeDirectory = fileURLToPath(
    new URL(`../native/${process.platform}-${process.arch}/`, import.meta.url),
  );
  return [
    ...(process.env["ISH_CORE_LIBRARY"]
      ? [process.env["ISH_CORE_LIBRARY"]]
      : []),
    ...roots.map((root) => join(root, filename)),
    join(packageNativeDirectory, filename),
    join(process.cwd(), "target", "release", filename),
    join(process.cwd(), "target", "debug", filename),
  ];
}

function resolveLibrary(path?: string): string {
  if (path) return path;
  const found = candidateLibraries().find(existsSync);
  if (!found) {
    throw new Error(
      "Could not locate libish_core. Build it with `cargo build -p ish-core --release --locked` " +
        "and set ISH_CORE_LIBRARY to the resulting shared-library path.",
    );
  }
  return found;
}

function parseEnvelope<T>(json: string): T {
  let envelope: Envelope<T>;
  try {
    envelope = JSON.parse(json) as Envelope<T>;
  } catch (cause) {
    throw new Error("ISH returned invalid JSON", { cause });
  }
  if (
    envelope === null ||
    typeof envelope !== "object" ||
    !("ok" in envelope)
  ) {
    throw new Error("ISH returned an invalid response envelope");
  }
  if (!envelope.ok) {
    const error = new Error(envelope.error) as IshError;
    if (envelope.code !== undefined) error.code = envelope.code;
    if (envelope.details !== undefined) error.details = envelope.details;
    throw error;
  }
  return envelope.data;
}

/** Synchronous Rust operation wrapper; C ABI streaming helpers block the caller. */
export class IshClient {
  private readonly lib: ReturnType<typeof koffi.load>;
  private readonly versionNative: NativeFn;
  private readonly options: Required<Pick<NativeOptions, "allowNewerMinor">>;

  constructor(options: NativeOptions = {}) {
    const path = resolveLibrary(options.libraryPath);
    this.lib = koffi.load(path);
    this.versionNative = this.lib.func(
      "ish_ffi_abi_version",
      "uint32_t",
      [],
    ) as NativeFn;
    this.options = { allowNewerMinor: options.allowNewerMinor ?? true };
    this.assertCompatibleAbi();
  }

  get abiVersion(): { major: number; minor: number } {
    const encoded = this.versionNative() as number;
    return { major: encoded >>> 16, minor: encoded & 0xffff };
  }

  /** Invoke any operation listed by `abi.schema` / the C ABI operation inventory. */
  invoke<T = JsonValue>(operation: string, payload: StorageJsonObject = {}): T {
    const handle = payload.handle ?? payload.persistence_handle;
    if (typeof handle === "string") {
      const callback = storageCallbacks.get(this)?.get(handle);
      if (callback) return this.invokeWithStorageCallback<T>(operation, payload, handle, callback);
    }
    const raw = loadNativeAgentAddon().invokeJson(
      operation,
      stringifyStorageJson(payload),
    );
    return parseEnvelope<T>(raw);
  }

  invokeWithStorageCallback<T = JsonValue>(operation: string, payload: StorageJsonObject,
    storageHandle: string, callback: (requestJson: string) => string): T {
    const raw = loadNativeAgentAddon().invokeJsonWithStorageCallback(
      operation, stringifyStorageJson(payload), storageHandle, callback,
    );
    return parseEnvelope<T>(raw);
  }

  /** Read the Rust ABI schema catalog, optionally for one operation. */
  schema<T = JsonObject>(operation?: string): T {
    return this.invoke<T>(
      "abi.schema",
      operation === undefined ? {} : { operation },
    );
  }

  /** Validate an operation payload against its Rust-published schema. */
  validate(operation: string, payload: JsonValue): AbiValidation {
    return this.invoke<AbiValidation>("abi.validate", { operation, payload });
  }

  /** Run the Rust-owned agent loop. Tool definitions must target Rust JSON operations. */
  run<T = JsonObject>(request: JsonObject): T {
    return this.invoke<T>("agent.run", request);
  }

  /** Create a native cancellation token. Keep it alive until the stream call returns. */
  createCancellationToken(): bigint {
    return loadNativeAgentAddon().createCancellationToken();
  }

  /** Request cancellation from another Node worker/thread while a cancellable stream is running. */
  cancel(token: bigint): void {
    loadNativeAgentAddon().cancelCancellationToken(token);
  }

  /** Release a token after all stream and cancellation calls using it have returned. */
  freeCancellationToken(token: bigint): void {
    loadNativeAgentAddon().freeCancellationToken(token);
  }

  /** Stream events synchronously. Callback exceptions are rethrown after native execution returns. */
  stream(
    request: JsonObject,
    onEvent: (event: StreamEvent) => void,
  ): JsonObject {
    const resultJson = loadNativeAgentAddon().streamAgentSyncJson(
      JSON.stringify(request),
      (eventJson) => onEvent(JSON.parse(eventJson) as StreamEvent),
    );
    return JSON.parse(resultJson) as JsonObject;
  }

  /** Stream with native cooperative cancellation. Cancel from another thread while this call blocks. */
  streamCancelable(
    request: JsonObject,
    onEvent: (event: StreamEvent) => void,
    token: bigint,
  ): JsonObject {
    const resultJson = loadNativeAgentAddon().streamAgentSyncCancelableJson(
      JSON.stringify(request),
      (eventJson) => onEvent(JSON.parse(eventJson) as StreamEvent),
      token,
    );
    return JSON.parse(resultJson) as JsonObject;
  }

  /** Run with a host authorization callback; callback errors fail closed. */
  runWithPolicy(
    request: JsonObject,
    policy: DataPlanePolicy | DataPlanePolicyEngine,
  ): JsonObject {
    return JSON.parse(
      loadNativeAgentAddon().runAgentSyncWithPolicyJson(
        JSON.stringify(request),
        (requestJson) => {
          const policyRequest = JSON.parse(requestJson) as JsonObject;
          const result =
            typeof policy === "function"
              ? policy(policyRequest)
              : policy.evaluateHostCallback(policyRequest);
          return JSON.stringify(result) ?? "null";
        },
      ),
    ) as JsonObject;
  }

  streamWithPolicy(
    request: JsonObject,
    onEvent: (event: StreamEvent) => void,
    policy: DataPlanePolicy | DataPlanePolicyEngine,
  ): JsonObject {
    const resultJson = loadNativeAgentAddon().streamAgentSyncWithPolicyJson(
      JSON.stringify(request),
      (eventJson) => onEvent(JSON.parse(eventJson) as StreamEvent),
      (requestJson) => {
        const policyRequest = JSON.parse(requestJson) as JsonObject;
        const result =
          typeof policy === "function"
            ? policy(policyRequest)
            : policy.evaluateHostCallback(policyRequest);
        return JSON.stringify(result) ?? "null";
      },
    );
    return JSON.parse(resultJson) as JsonObject;
  }

  streamWithPolicyCancelable(
    request: JsonObject,
    onEvent: (event: StreamEvent) => void,
    policy: DataPlanePolicy | DataPlanePolicyEngine,
    token: bigint,
  ): JsonObject {
    const resultJson =
      loadNativeAgentAddon().streamAgentSyncCancelableWithPolicyJson(
        JSON.stringify(request),
        (eventJson) => onEvent(JSON.parse(eventJson) as StreamEvent),
        (requestJson) => {
          const policyRequest = JSON.parse(requestJson) as JsonObject;
          const result =
            typeof policy === "function"
              ? policy(policyRequest)
              : policy.evaluateHostCallback(policyRequest);
          return JSON.stringify(result) ?? "null";
        },
        token,
      );
    return JSON.parse(resultJson) as JsonObject;
  }

  close(): void {
    this.lib.unload();
  }

  private assertCompatibleAbi(): void {
    const { major, minor } = this.abiVersion;
    const addonVersion = loadNativeAgentAddon().abiVersion();
    const addonMajor = addonVersion >>> 16;
    const addonMinor = addonVersion & 0xffff;
    if (
      major !== addonMajor ||
      minor < addonMinor ||
      (!this.options.allowNewerMinor && minor > addonMinor)
    ) {
      throw new Error(
        `Incompatible ISH ABI ${major}.${minor}; native addon expects major ${addonMajor}, minor ${addonMinor}`,
      );
    }
  }
}

const storageCallbacks = new WeakMap<IshClient, Map<string, (requestJson: string) => string>>();

function registerStorageCallback(client: IshClient, handle: string, callback: (requestJson: string) => string): void {
  let callbacks = storageCallbacks.get(client);
  if (!callbacks) { callbacks = new Map(); storageCallbacks.set(client, callbacks); }
  callbacks.set(handle, callback);
}

function unregisterStorageCallback(client: IshClient, handle: string): void {
  const callbacks = storageCallbacks.get(client);
  callbacks?.delete(handle);
  if (callbacks?.size === 0) storageCallbacks.delete(client);
}

/**
 * High-level async agent facade. Tools may be ordinary TypeScript functions or
 * functions returning promises; Rust owns model/tool orchestration.
 */
interface PlannedAgentRequest {
  request: JsonObject;
  tools: Map<string, ToolDefinition>;
  hostModel?: HostModelProvider;
}

/** Build portable request metadata once in Rust, retaining only host callbacks here. */
function planAgentRequest(
  prompt: string,
  merged: AgentOptions,
  fallbackTools: ToolDefinition[],
): PlannedAgentRequest {
  const {
    name,
    instructions,
    model,
    tools: optionTools,
    skill_catalog: skillCatalog,
    max_active_skills: maxActiveSkills,
    context: explicitContext,
    subagents,
    speculative_draft_model,
    lifecycle: _lifecycle,
    policy_engine: _policyEngine,
    context_keys,
    ...requestOptions
  } = merged;
  const hostModel =
    model !== null &&
    typeof model === "object" &&
    "generate" in model &&
    typeof model.generate === "function"
      ? (model as HostModelProvider)
      : undefined;
  const context = explicitContext;
  const configuredSubagents = subagents ?? [];
  const hostSubagents = configuredSubagents.filter(
    (subagent): subagent is HostSubagent => subagent instanceof HostSubagent,
  );
  const rustSubagents = configuredSubagents.filter(
    (subagent): subagent is SubagentDefinition => !(subagent instanceof HostSubagent),
  );
  const userTools = (optionTools ?? fallbackTools).filter(
    (tool) => hostSubagents.length === 0 || tool.name !== "task",
  );
  const contextKeys = Array.isArray(context_keys)
    ? context_keys.filter((key): key is string => typeof key === "string")
    : [];
  const plannerPayload: JsonObject = {
    ...(name === undefined ? {} : { agent_name: name }),
    ...(instructions === undefined ? {} : { instructions }),
    tools: serializePlannerTools(userTools),
    ...(rustSubagents.length === 0
      ? {}
      : { subagents: rustSubagents as unknown as JsonValue }),
    ...(hostSubagents.length === 0
      ? {}
      : {
          host_subagents: hostSubagents.map((subagent) => ({
            name: subagent.name,
            description: subagent.description,
            return_direct: subagent.returnDirect,
            requires_approval: subagent.requiresApproval,
          })),
        }),
    context_keys: contextKeys,
    ...(context === undefined
      ? {}
      : {
          context_handle: contextHandleForAgent(context),
          ...contextRequestPlanMetadata(context, contextKeys),
        }),
    ...(skillCatalog === undefined
      ? {}
      : {
          skill_catalog_handle: skillCatalog.handleForAgent(),
          ...(maxActiveSkills === undefined
            ? {}
            : { max_active_skills: maxActiveSkills }),
        }),
  };
  const planned = invokeRustOperation<{
    system_prompt: string;
    tools: ToolDefinition[];
  }>("agent.request.plan", plannerPayload);
  const callbacks = new Map(userTools.map((tool) => [tool.name, tool]));
  const hostTaskCallback = hostSubagents.length === 0
    ? undefined
    : hostSubagentTaskCallback(hostSubagents);
  const plannedTools = planned.tools.map((definition) => {
    if (definition.operation) {
      return bindRustOperationTools(
        {
          invoke: <T>(operation: string, payload?: JsonObject) =>
            invokeRustOperation<T>(operation, payload),
        },
        [definition],
      )[0]!;
    }
    if (definition.name === "task" && hostTaskCallback)
      return { ...definition, execute: hostTaskCallback };
    const original = callbacks.get(definition.name);
    return original?.execute
      ? { ...definition, execute: original.execute }
      : definition;
  });
  const tools = new Map(
    plannedTools
      .filter((definition) => typeof definition.execute === "function")
      .map((definition) => [definition.name, definition]),
  );
  const request: JsonObject = {
    ...requestOptions,
    ...(speculative_draft_model
      ? { speculative_draft_model: normalizeModel(speculative_draft_model) }
      : {}),
    ...(rustSubagents.length > 0
      ? { subagents: rustSubagents as unknown as JsonValue }
      : {}),
    ...(context === undefined
      ? {}
      : { context_handle: contextHandleForAgent(context) }),
    ...(name === undefined ? {} : { agent_name: name }),
    ...(skillCatalog === undefined
      ? {}
      : { skill_catalog_handle: skillCatalog.handleForAgent() }),
    system_prompt: planned.system_prompt,
    user_prompt: prompt,
    ...(model === undefined
      ? {}
      : {
          model: normalizeModel(
            hostModel
              ? hostModel.options ?? {}
              : (model as string | ModelOptions | ModelCascade),
          ),
        }),
    ...(plannedTools.length === 0
      ? {}
      : { tools: serializePlannerTools(plannedTools) }),
  };
  return {
    request,
    tools,
    ...(hostModel === undefined ? {} : { hostModel }),
  };
}

function hostSubagentTaskCallback(
  subagents: HostSubagent[],
): ToolDefinition["execute"] {
  const byName = new Map(subagents.map((subagent) => [subagent.name, subagent]));
  const descriptors = subagents.map((subagent) => ({
    name: subagent.name,
    description: subagent.description,
    return_direct: subagent.returnDirect,
    requires_approval: subagent.requiresApproval,
  }));
  return (arguments_, signal) => {
    if (typeof arguments_ !== "object" || arguments_ === null || Array.isArray(arguments_))
      throw new TypeError("Subagent arguments must be an object");
    const normalized = invokeRustOperation<{
      subagent_name: string;
      prompt: string;
      context?: string;
    }>("subagent.task.normalize", { arguments: arguments_ as JsonObject });
    const target = byName.get(normalized.subagent_name);
    if (!target)
      return invokeRustOperation<{ unknown_message: string }>("subagent.task.schema", {
        host_subagents: descriptors,
        unknown_name: normalized.subagent_name,
      }).unknown_message;
    return target.invokeTask(normalized.prompt, normalized.context, signal);
  };
}

export class Agent {
  private readonly options: AgentOptions;
  private addon?: NativeAgentAddon;
  private implicitContext?: ContextStore;
  private closed = false;

  constructor(options: AgentOptions = {}) {
    this.options = { ...options };
    for (const definition of options.tools ?? []) {
      if (!definition.name.trim())
        throw new TypeError("Tool name must not be empty");
      if (!definition.operation && !definition.execute) {
        throw new TypeError(
          `Tool '${definition.name}' requires either a Rust operation or an execute callback`,
        );
      }
    }
  }

  async run(
    prompt: string,
    options: Partial<AgentOptions> = {},
    signal?: AbortSignal,
  ): Promise<AgentResult> {
    this.ensureOpen();
    if (signal?.aborted)
      throw (
        signal.reason ??
        new DOMException("The operation was aborted", "AbortError")
      );
    const merged = { ...this.options, ...options } as AgentOptions;
    const resolvedContext = this.resolveContext(
      merged.context,
      merged.pass_by_reference ?? false,
    );
    if (resolvedContext === undefined) delete merged.context;
    else merged.context = resolvedContext;
    const planned = planAgentRequest(
      prompt,
      merged,
      options.tools ?? this.options.tools ?? [],
    );
    const { request, tools, hostModel } = planned;
    const addon = this.getAddon();
    const lifecycle = options.lifecycle ?? this.options.lifecycle;
    const policyEngine = options.policy_engine ?? this.options.policy_engine;
    const lifecycleDispatcher = lifecycle
      ? async (json: string) => {
          const request = JSON.parse(json) as LifecycleRequest;
          if (request.event === "model_chunk") {
            try {
              const notification = lifecycle(request);
              if (
                notification != null &&
                typeof (notification as Promise<unknown>).then === "function"
              ) {
                void Promise.resolve(notification).catch(() => undefined);
              }
            } catch {
              // Rust chunk notifications are best-effort and cannot fail a run.
            }
            return "null";
          }
          const changed = await lifecycle(request);
          return changed == null ? "null" : JSON.stringify(changed);
        }
      : undefined;
    const policyDispatcher = policyEngine
      ? async (json: string) => {
          try {
            const decision = await awaitPolicyCallback(
              policyEngine,
              JSON.parse(json) as JsonObject,
              signal,
            );
            return JSON.stringify(decision) ?? "null";
          } catch (error) {
            if (signal?.aborted)
              throw new Error("StreamCancelled: execution cancelled", {
                cause: signal.reason,
              });
            throw new DataPlanePolicyError("Custom policy callback failed", {
              cause: error,
            });
          }
        }
      : undefined;
    const modelDispatcher = hostModel
      ? createHostModelDispatcher(hostModel)
      : undefined;
    const resultJson =
      modelDispatcher
        ? await addon.runAgentJsonWithModelCallback(
            JSON.stringify(request),
            modelDispatcher,
            tools.size === 0 ? undefined : createToolDispatcher(tools, signal),
            policyDispatcher,
            lifecycleDispatcher,
            signal,
          )
        : lifecycleDispatcher || policyDispatcher
        ? await addon.runAgentJsonWithCallbacks(
            JSON.stringify(request),
            createToolDispatcher(tools, signal),
            policyDispatcher,
            lifecycleDispatcher,
            signal,
          )
        : await addon.runAgentJson(
            JSON.stringify(request),
            createToolDispatcher(tools, signal),
            signal,
          );
    return JSON.parse(resultJson) as AgentResult;
  }

  /** Stream native runner events as an async iterable. Pass an AbortSignal to cancel cooperatively. */
  stream(
    prompt: string,
    options: Partial<AgentOptions> = {},
    signal?: AbortSignal,
  ): AsyncIterable<StreamEvent> {
    this.ensureOpen();
    if (signal?.aborted) {
      const cancelledQueue = new AsyncEventQueue<StreamEvent>();
      cancelledQueue.fail(
        signal.reason ??
          new DOMException("The operation was aborted", "AbortError"),
      );
      return cancelledQueue;
    }
    const merged = { ...this.options, ...options } as AgentOptions;
    const resolvedContext = this.resolveContext(
      merged.context,
      merged.pass_by_reference ?? false,
    );
    if (resolvedContext === undefined) delete merged.context;
    else merged.context = resolvedContext;
    const planned = planAgentRequest(
      prompt,
      merged,
      options.tools ?? this.options.tools ?? [],
    );
    const { request, tools, hostModel } = planned;
    const queue = new AsyncEventQueue<StreamEvent>();
    if (signal?.aborted) {
      queue.fail(
        signal.reason ??
          new DOMException("The operation was aborted", "AbortError"),
      );
    } else {
      const addon = this.getAddon();
      const lifecycle = options.lifecycle ?? this.options.lifecycle;
      const policyEngine = options.policy_engine ?? this.options.policy_engine;
      const onEvent = (eventJson: string) => {
        try {
          queue.push(JSON.parse(eventJson) as StreamEvent);
        } catch (error) {
          queue.fail(error);
        }
      };
      const lifecycleDispatcher = lifecycle
        ? async (json: string) => {
            const request = JSON.parse(json) as LifecycleRequest;
            if (request.event === "model_chunk") {
              try {
                const notification = lifecycle(request);
                if (
                  notification != null &&
                  typeof (notification as Promise<unknown>).then === "function"
                ) {
                  void Promise.resolve(notification).catch(() => undefined);
                }
              } catch {
                // Rust chunk notifications are best-effort and cannot fail a run.
              }
              return "null";
            }
            const changed = await lifecycle(request);
            return changed == null ? "null" : JSON.stringify(changed);
          }
        : undefined;
      const policyDispatcher = policyEngine
        ? async (json: string) => {
            try {
              const decision = await awaitPolicyCallback(
                policyEngine,
                JSON.parse(json) as JsonObject,
                signal,
              );
              return JSON.stringify(decision) ?? "null";
            } catch (error) {
              if (signal?.aborted)
                throw new Error("StreamCancelled: execution cancelled", {
                  cause: signal.reason,
                });
              throw new DataPlanePolicyError("Custom policy callback failed", {
                cause: error,
              });
            }
          }
        : undefined;
      const modelDispatcher = hostModel
        ? createHostModelDispatcher(hostModel)
        : undefined;
      const running = modelDispatcher
        ? addon.streamAgentJsonWithModelCallback(
            JSON.stringify(request),
            modelDispatcher,
            tools.size === 0 ? undefined : createToolDispatcher(tools, signal),
            onEvent,
            policyDispatcher,
            lifecycleDispatcher,
            signal,
          )
        : lifecycleDispatcher || policyDispatcher
          ? addon.streamAgentJsonWithCallbacks(
              JSON.stringify(request),
              createToolDispatcher(tools, signal),
              onEvent,
              policyDispatcher,
              lifecycleDispatcher,
              signal,
            )
          : addon.streamAgentJson(
              JSON.stringify(request),
              createToolDispatcher(tools, signal),
              onEvent,
              signal,
            );
      void running.then(
        () => queue.close(),
        (error: unknown) => queue.fail(error),
      );
    }
    return queue;
  }

  /** Release the Agent-owned implicit context, if one was created. Explicit contexts remain caller-owned. */
  close(): void {
    if (this.closed) return;
    this.implicitContext?.close();
    this.closed = true;
  }

  private resolveContext(
    explicitContext: ContextStore | undefined,
    passByReference: boolean,
  ): ContextStore | undefined {
    if (explicitContext) return explicitContext;
    if (!passByReference) return undefined;
    if (!this.implicitContext) {
      const client: Pick<IshClient, "invoke"> = {
        invoke: <T = JsonValue>(operation: string, payload: JsonObject = {}) =>
          parseEnvelope<T>(
            loadNativeAgentAddon().invokeJson(
              operation,
              JSON.stringify(payload),
            ),
          ),
      };
      this.implicitContext = new ContextStore(client);
    }
    return this.implicitContext;
  }

  private ensureOpen(): void {
    if (this.closed) throw new Error("Agent is closed");
  }

  private getAddon(): NativeAgentAddon {
    if (this.addon) return this.addon;
    this.addon = loadNativeAgentAddon();
    return this.addon;
  }
}

let sharedNativeAgentAddon: NativeAgentAddon | undefined;

function loadNativeAgentAddon(): NativeAgentAddon {
  if (sharedNativeAgentAddon) return sharedNativeAgentAddon;
  try {
    const require = createRequire(import.meta.url);
    const platformAddon = fileURLToPath(
      new URL(`../native/${process.platform}-${process.arch}/ish_node.node`, import.meta.url),
    );
    if (!existsSync(platformAddon)) {
      throw new Error(`No native Agent addon was packaged for ${process.platform}-${process.arch}`);
    }
    sharedNativeAgentAddon = require(platformAddon) as NativeAgentAddon;
    return sharedNativeAgentAddon;
  } catch (cause) {
    throw new Error(
      "The native async Agent addon is unavailable for this platform. Install a package with its native artifacts or run `npm run build:native` in the source workspace.",
      { cause },
    );
  }
}

/** Shared Rust-backed snapshot planning and claim helpers for approval resume. */
export class ApprovalResumeSupport {
  private readonly sideEffects: TransactionalSideEffectSupport;

  constructor(
    private readonly client: IshClient,
    private readonly persistenceHandle: string,
  ) {
    if (!persistenceHandle.trim())
      throw new Error("persistenceHandle is required");
    this.sideEffects = new TransactionalSideEffectSupport(
      client,
      persistenceHandle,
    );
  }

  begin(
    snapshotId: string,
    options: {
      expectedRevision?: number;
      approved?: boolean;
      feedback?: string;
    } = {},
  ): ApprovalResumeSession {
    return this.client.invoke<ApprovalResumeSession>("approval.resume.begin", {
      handle: this.persistenceHandle,
      snapshot_id: snapshotId,
      ...(options.expectedRevision === undefined
        ? {}
        : { expected_revision: options.expectedRevision }),
      ...(options.approved === undefined ? {} : { approved: options.approved }),
      ...(options.feedback === undefined ? {} : { feedback: options.feedback }),
    });
  }

  saveProgress(session: ApprovalResumeSession, history: JsonValue[]): void {
    const result = this.client.invoke<{
      saved: boolean;
      revision?: number;
      snapshot?: JsonObject | null;
    }>(
      "approval.resume.save_progress",
      {
        handle: this.persistenceHandle,
        snapshot_id: session.plan["snapshot_id"] as string,
        expected_revision: session.revision,
        claim_token: session.claim_token,
        approved: session.plan["approved"] !== false,
        history,
      },
    );
    if (!result.saved || result.revision === undefined)
      throw new Error("Approval snapshot changed or resume claim was lost");
    if (!result.snapshot)
      throw new Error("Rust approval progress response omitted the saved snapshot");
    session.revision = result.revision;
    session.snapshot = result.snapshot;
  }

  finish(
    session: ApprovalResumeSession,
    status: "completed" | "uncertain" = "completed",
  ): void {
    this.settle(session, status === "completed" ? "completed" : "failed");
  }

  private executeIrreversibleAction(
    action: ApprovalResumeAction,
    execute: (action: ApprovalResumeAction) => unknown | Promise<unknown>,
  ): Promise<string> {
    return this.sideEffects.execute<string>(
      {
        intent_id: action.intent_id,
        step_id: action.id,
        idempotency_key: action.idempotency_key,
        tool_name: action.name,
        arguments: action.arguments,
        capability_tier: "Neither",
      },
      async () => String(await execute(action)),
    );
  }

  private settle(
    session: ApprovalResumeSession,
    outcome: "completed" | "failed" | "approval_required",
    extra: JsonObject = {},
  ): void {
    this.client.invoke("approval.resume.settle", {
      handle: this.persistenceHandle,
      snapshot_id: session.plan["snapshot_id"] as string,
      claim_token: session.claim_token,
      outcome,
      ...extra,
    });
  }

  /** Resume a paused run, using host callbacks only for approved tool actions and continuation. */
  async resume<T>(
    snapshotId: string,
    options: {
      expectedRevision?: number;
      approved?: boolean;
      feedback?: string;
      executeAction?: (
        action: ApprovalResumeAction,
      ) => unknown | Promise<unknown>;
      continueRun: (context: ApprovalResumeContext) => T | Promise<T>;
      verifyEnvironment?: boolean;
      onDrift?: "warn" | "ignore" | "raise";
      baseDir?: string;
    },
  ): Promise<T> {
    const inspection = this.client.invoke<{
      snapshot: JsonObject;
      revision: number;
      drift: Record<string, [string, string]>;
      warning: string | null;
      blocked: boolean;
    }>("approval.resume.inspect", {
      handle: this.persistenceHandle,
      snapshot_id: snapshotId,
      ...(options.verifyEnvironment === undefined
        ? {}
        : { verify_environment: options.verifyEnvironment }),
      ...(options.onDrift === undefined ? {} : { on_drift: options.onDrift }),
      ...(options.baseDir === undefined ? {} : { base_dir: options.baseDir }),
    });
    if (inspection.blocked)
      throw new ApprovalEnvironmentDriftError(inspection.drift);
    const session = this.begin(snapshotId, {
      expectedRevision: options.expectedRevision ?? inspection.revision,
      ...(options.approved === undefined ? {} : { approved: options.approved }),
      ...(options.feedback === undefined ? {} : { feedback: options.feedback }),
    });
    let history: JsonValue[] | undefined;
    try {
      const actionResults: JsonValue[] = [];
      for (const actionValue of (session.plan["actions"] ??
        []) as JsonValue[]) {
        const action = actionValue as ApprovalResumeAction;
        if (options.executeAction) {
          actionResults.push({
            id: action.id,
            content: await this.executeIrreversibleAction(
              action,
              options.executeAction,
            ),
          });
        }
      }
      const historyResult = this.client.invoke<{ history: JsonValue[] }>(
        "approval.resume.history",
        {
          history: session.plan["history"] ?? [],
          ...(inspection.warning ? { warning: inspection.warning } : {}),
          actions: session.plan["actions"] ?? [],
          action_results: actionResults,
        },
      );
      history = historyResult.history;
      this.saveProgress(session, history);
      const result = await options.continueRun({
        snapshot: session.snapshot,
        plan: session.plan,
        history,
        environmentDrift: inspection.drift,
        environmentWarning: inspection.warning,
      });
      this.settle(session, "completed");
      return result;
    } catch (error) {
      if (error instanceof ApprovalRequiredError) {
        try {
          this.settle(session, "approval_required", {
            previous_snapshot_id: snapshotId,
            ...(error.snapshotId
              ? { next_snapshot_id: error.snapshotId }
              : {}),
            trace_id:
              (session.plan["trace_id"] as string | undefined) ?? "tr_default",
            history: error.history ?? history ?? [],
            action: error.action,
            source_data: error.sourceData,
            inherited_source_data: error.inheritedSourceData,
          });
        } catch (persistError) {
          try {
            this.settle(session, "failed");
          } catch {
            /* Preserve the persistence failure. */
          }
          throw persistError;
        }
        throw error;
      }
      try {
        this.settle(session, "failed");
      } catch {
        /* Preserve the original callback or continuation failure. */
      }
      throw error;
    }
  }
}

export interface SubagentTaskPreparation {
  prompt: string;
  source_data: JsonObject;
  context_keys: string[];
}

/** Shared Rust-backed task schema, argument normalization, and context scoping. */
export class SubagentSupport {
  constructor(private readonly client: IshClient) {}

  taskSchema(subagents: Record<string, string>): JsonObject {
    return this.client.invoke<JsonObject>("subagent.task.schema", { subagents })
      .parameters as JsonObject;
  }

  normalizeTask(arguments_: JsonObject): JsonObject {
    return this.client.invoke<JsonObject>("subagent.task.normalize", {
      arguments: arguments_,
    });
  }

  checkRecursion(
    targetAgent: string,
    depth: number,
    chain: string[],
    maxDepth: number,
  ): JsonObject {
    return this.client.invoke<JsonObject>("subagent.guard.check", {
      target_agent: targetAgent,
      depth,
      chain,
      max_depth: maxDepth,
    });
  }

  prepareTask(
    prompt: string,
    sourceData: Record<string, string>,
    options: { passByReference?: boolean; subagentInstructions?: string } = {},
  ): SubagentTaskPreparation {
    return this.client.invoke<SubagentTaskPreparation>(
      "subagent.task.prepare",
      {
        prompt,
        source_data: Object.entries(sourceData).map(([key, value]) => ({
          key,
          value,
        })),
        ...(options.passByReference === undefined
          ? {}
          : { pass_by_reference: options.passByReference }),
        ...(options.subagentInstructions === undefined
          ? {}
          : { subagent_instructions: options.subagentInstructions }),
      },
    );
  }
}

/** Rust-owned skill catalog with shared progressive-disclosure operations. */
export interface SkillActivation {
  name: string;
  description: string;
  content: string;
  active_skills: string[];
  evicted: string[];
}

export class SkillCatalog {
  private readonly handle: string;
  private closed = false;

  constructor(private readonly client: IshClient) {
    const created = client.invoke<{ handle: string }>("skills.create");
    this.handle = created.handle;
  }

  register(name: string, description: string, content: string): void {
    this.ensureOpen();
    this.client.invoke("skills.register", {
      handle: this.handle,
      name,
      description,
      content,
    });
  }

  addSearchPath(path: string): {
    loaded: string[];
    diagnostics: Array<[string, string]>;
  } {
    this.ensureOpen();
    return this.client.invoke("skills.add_search_path", {
      handle: this.handle,
      path,
    });
  }

  remove(name: string): boolean {
    this.ensureOpen();
    return this.client.invoke<{ removed: boolean }>("skills.remove", {
      handle: this.handle,
      name,
    }).removed;
  }

  get(name: string): string | undefined {
    this.ensureOpen();
    const result = this.client.invoke<{ content?: string | null }>(
      "skills.get",
      { handle: this.handle, name },
    );
    return result.content ?? undefined;
  }

  list(): Array<[string, string]> {
    this.ensureOpen();
    return this.client.invoke<{ skills: Array<[string, string]> }>(
      "skills.list",
      { handle: this.handle },
    ).skills;
  }

  search(query: string, limit?: number): string[] {
    this.ensureOpen();
    return this.client.invoke<{ skills: string[] }>("skills.search", {
      handle: this.handle,
      query,
      ...(limit === undefined ? {} : { limit }),
    }).skills;
  }

  catalogPrompt(maxItems?: number, catalogFormat?: string): string {
    this.ensureOpen();
    return this.client.invoke<{ prompt: string }>("skills.prompt", {
      handle: this.handle,
      ...(maxItems === undefined ? {} : { max_items: maxItems }),
      ...(catalogFormat === undefined ? {} : { catalog_format: catalogFormat }),
    }).prompt;
  }

  agentTools(options: { maxActive?: number | null } = {}): ToolDefinition[] {
    this.ensureOpen();
    return bindRustOperationTools(
      this.client,
      this.client.invoke<{ tools: ToolDefinition[] }>("skills.agent_tools", {
        handle: this.handle,
        ...(options.maxActive === undefined ? {} : { max_active: options.maxActive }),
      }).tools,
    );
  }

  /** Internal run binding used by Agent to share this catalog with Rust. */
  handleForAgent(): string {
    this.ensureOpen();
    return this.handle;
  }

  /** Bind a Rust or host callback tool to this catalog's progressive activation state. */
  bindTool(tool: ToolDefinition, skillName: string): ToolDefinition {
    this.ensureOpen();
    if (!skillName.trim()) throw new TypeError("skillName must not be blank");
    if (this.get(skillName) === undefined) throw new Error(`Skill '${skillName}' not found`);
    return { ...tool, requires_skill: skillName, skill_catalog_handle: this.handle };
  }

  activateCurrent(name: string, maxActive?: number | null): SkillActivation {
    this.ensureOpen();
    return this.client.invoke("skills.activate", {
      handle: this.handle,
      name,
      ...(maxActive === undefined ? {} : { max_active: maxActive }),
    });
  }

  activeSkills(): string[] {
    this.ensureOpen();
    return this.client.invoke<{ active_skills: string[] }>("skills.active", {
      handle: this.handle,
    }).active_skills;
  }

  deactivateCurrent(name: string): string[] {
    this.ensureOpen();
    return this.client.invoke<{ active_skills: string[] }>(
      "skills.deactivate",
      {
        handle: this.handle,
        name,
      },
    ).active_skills;
  }

  activationTransition(
    activeSkills: string[],
    skillName: string,
    options: {
      action?: "activate" | "deactivate";
      maxActive?: number | null;
    } = {},
  ): { active_skills: string[]; evicted: string[] } {
    this.ensureOpen();
    return this.client.invoke("skills.activation.transition", {
      active_skills: activeSkills,
      skill_name: skillName,
      ...(options.action === undefined ? {} : { action: options.action }),
      ...(options.maxActive === undefined ? {} : { max_active: options.maxActive }),
    });
  }

  /** Resolve a skill and apply the shared Rust activation/capacity transition. */
  activate(
    name: string,
    activeSkills: string[],
    maxActive?: number | null,
  ): SkillActivation {
    this.ensureOpen();
    return this.client.invoke<SkillActivation>("skills.activate_stateless", {
      handle: this.handle,
      name,
      active_skills: activeSkills,
      ...(maxActive === undefined ? {} : { max_active: maxActive }),
    });
  }

  formatActivation(name: string, content: string, options: { includeContent?: boolean; tools?: string[]; subagents?: string[]; memory?: boolean } = {}): JsonObject {
    return this.client.invoke("skills.activation.format", {
      name,
      content,
      ...(options.includeContent === undefined ? {} : { include_content: options.includeContent }),
      ...(options.tools === undefined ? {} : { tools: options.tools }),
      ...(options.subagents === undefined ? {} : { subagents: options.subagents }),
      ...(options.memory === undefined ? {} : { memory: options.memory }),
    });
  }

  listFiles(skillDirectory: string, subdirectory = "references"): string[] {
    this.ensureOpen();
    return this.client.invoke<{ files: string[] }>("skills.list_files", {
      skill_dir: skillDirectory,
      subdir: subdirectory,
    }).files;
  }

  readReference(
    skillDirectory: string,
    skillName: string,
    relativePath: string,
  ): string {
    this.ensureOpen();
    return this.client.invoke<{ content: string }>("skills.read_reference", {
      skill_dir: skillDirectory,
      skill_name: skillName,
      relative_path: relativePath,
    }).content;
  }

  parseMarkdown(content: string): { frontmatter: JsonObject; body: string } {
    this.ensureOpen();
    return this.client.invoke<{ frontmatter: JsonObject; body: string }>(
      "skills.parse_markdown",
      { content },
    );
  }

  close(): void {
    if (this.closed) return;
    this.client.invoke("handle.close", { handle: this.handle });
    this.closed = true;
  }

  private ensureOpen(): void {
    if (this.closed) throw new Error("SkillCatalog is closed");
  }
}

export interface MemoryEntry extends JsonObject {
  scope: string;
  key: string;
  content: string;
}

export interface PersistentStateOptions {
  persistence?: PersistenceStore;
  namespace?: string;
}

function persistentStatePayload(options?: PersistentStateOptions): JsonObject {
  const persistence = options?.persistence;
  const namespace = options?.namespace;
  return {
    ...(persistence === undefined ? {} : { persistence_handle: persistence.handle }),
    ...(namespace === undefined ? {} : { namespace }),
  };
}

/** Rust-owned scoped memory store. */
export class MemoryStore {
  private readonly handle: string;
  private closed = false;

  constructor(
    private readonly client: IshClient,
    defaultScope?: string,
    options?: PersistentStateOptions,
  ) {
    this.handle = client.invoke<{ handle: string }>(
      "memory.create",
      {
        ...(defaultScope === undefined ? {} : { default_scope: defaultScope }),
        ...persistentStatePayload(options),
      },
    ).handle;
  }

  store(key: string, content: string, scope?: string): void {
    this.ensureOpen();
    this.client.invoke("memory.store", {
      handle: this.handle,
      key,
      content,
      ...(scope === undefined ? {} : { scope }),
    });
  }

  get(key: string, scope?: string): string | undefined {
    this.ensureOpen();
    const result = this.client.invoke<{ value?: string | null }>("memory.get", {
      handle: this.handle,
      key,
      ...(scope === undefined ? {} : { scope }),
    });
    return result.value ?? undefined;
  }

  search(
    query: string,
    scope?: string,
  ): { entries: MemoryEntry[]; promptBlock: string } {
    this.ensureOpen();
    const result = this.client.invoke<{
      results: MemoryEntry[];
      prompt_block: string;
    }>("memory.search", {
      handle: this.handle,
      query,
      ...(scope === undefined ? {} : { scope }),
    });
    return { entries: result.results, promptBlock: result.prompt_block };
  }

  recallFormatted(query: string, scope?: string): string {
    this.ensureOpen();
    return this.client.invoke<{ text: string }>("memory.recall", {
      handle: this.handle,
      query,
      ...(scope === undefined ? {} : { scope }),
    }).text;
  }

  systemPromptBlock(): string {
    this.ensureOpen();
    return this.client.invoke<{ prompt_block: string }>("memory.prompt", {
      handle: this.handle,
    }).prompt_block;
  }

  agentTools(): ToolDefinition[] {
    this.ensureOpen();
    return bindRustOperationTools(
      this.client,
      this.client.invoke<{ tools: ToolDefinition[] }>("memory.agent_tools", {
        handle: this.handle,
      }).tools,
    );
  }

  clear(): void {
    this.ensureOpen();
    this.client.invoke("memory.clear", { handle: this.handle });
  }

  close(): void {
    if (this.closed) return;
    this.client.invoke("handle.close", { handle: this.handle });
    this.closed = true;
  }

  private ensureOpen(): void {
    if (this.closed) throw new Error("MemoryStore is closed");
  }
}

/** Context storage and progressive document retrieval backed by Rust. */
const contextStoreHandles = new WeakMap<object, string>();
const contextStoreAgentMetadata = new WeakMap<ContextStore, (keys: string[]) => JsonObject>();

export interface ContextEntry {
  key: string;
  value: unknown;
  author: string;
  description: string;
  timestamp: number;
  revision: number;
}

function isPortableContextValue(value: unknown, ancestors = new Set<object>()): value is JsonValue {
  if (value === null || typeof value === "string" || typeof value === "boolean")
    return true;
  if (typeof value === "number") return Number.isFinite(value);
  if (typeof value !== "object") return false;
  if (ancestors.has(value)) return false;
  const prototype = Object.getPrototypeOf(value);
  if (!Array.isArray(value) && prototype !== Object.prototype && prototype !== null)
    return false;
  ancestors.add(value);
  const values = Array.isArray(value) ? value : Object.values(value);
  const portable = values.every((item) => isPortableContextValue(item, ancestors));
  ancestors.delete(value);
  return portable;
}

export class ContextStore {
  private readonly handle: string;
  private readonly storageDirectory: string | undefined;
  private readonly hostEntries = new Map<string, ContextEntry>();
  private closed = false;

  constructor(
    private readonly client: Pick<IshClient, "invoke">,
    storageDirectory?: string,
    options?: PersistentStateOptions,
  ) {
    this.storageDirectory =
      storageDirectory === undefined
        ? undefined
        : client.invoke<{ path: string }>("context.storage.create", {
            storage_dir: storageDirectory,
          }).path;
    this.handle = client.invoke<{ handle: string }>("context.create", persistentStatePayload(options)).handle;
    contextStoreHandles.set(this, this.handle);
    contextStoreAgentMetadata.set(this, (keys) => ({
      ...(this.storageDirectory === undefined
        ? {}
        : { context_storage_dir: this.storageDirectory }),
      context_host_entries: keys.flatMap((key) => {
        const entry = this.hostEntries.get(key);
        return entry === undefined
          ? []
          : [{ key, text: String(entry.value) }];
      }),
    }));
  }

  set(
    key: string,
    value: unknown,
    options: {
      author?: string;
      description?: string;
      timestamp?: number;
      expectedRev?: number;
    } = {},
  ): number {
    this.ensureOpen();
    if (!isPortableContextValue(value)) return this.setHostValue(key, value, options);
    this.hostEntries.delete(key);
    return this.client.invoke<{ revision: number }>("context.set", {
      handle: this.handle,
      key,
      value,
      ...(options.author === undefined ? {} : { author: options.author }),
      ...(options.description === undefined
        ? {}
        : { description: options.description }),
      ...(options.timestamp === undefined
        ? {}
        : { timestamp: options.timestamp }),
      ...(options.expectedRev === undefined
        ? {}
        : { expected_rev: options.expectedRev }),
    }).revision;
  }

  setHostValue(
    key: string,
    value: unknown,
    options: { author?: string; description?: string } = {},
  ): number {
    this.ensureOpen();
    this.client.invoke("context.delete", { handle: this.handle, key });
    this.hostEntries.set(key, {
      key,
      value,
      author: options.author ?? "system",
      description: options.description ?? "",
      timestamp: Date.now() / 1000,
      revision: 1,
    });
    return 1;
  }

  getHostValue<T = unknown>(key: string): T | undefined {
    this.ensureOpen();
    const hostEntry = this.hostEntries.get(key);
    if (hostEntry) return hostEntry.value as T;
    return this.get(key)?.value as T | undefined;
  }

  get(key: string): ContextEntry | undefined {
    this.ensureOpen();
    const hostEntry = this.hostEntries.get(key);
    if (hostEntry) return hostEntry;
    const entry = this.client.invoke<{ entry?: JsonObject | null }>(
      "context.get",
      { handle: this.handle, key },
    ).entry;
    return entry as ContextEntry | undefined;
  }

  has(key: string): boolean {
    this.ensureOpen();
    return this.hostEntries.has(key) || this.client.invoke<{ exists: boolean }>("context.has", {
      handle: this.handle,
      key,
    }).exists;
  }

  delete(key: string, expectedRev?: number): boolean {
    this.ensureOpen();
    if (this.hostEntries.delete(key)) return true;
    return this.client.invoke<{ deleted: boolean }>("context.delete", {
      handle: this.handle,
      key,
      ...(expectedRev === undefined ? {} : { expected_rev: expectedRev }),
    }).deleted;
  }

  list(): ContextEntry[] {
    this.ensureOpen();
    const entries = this.client.invoke<{ entries: ContextEntry[] }>("context.list", {
      handle: this.handle,
    }).entries;
    const hostEntries = [...this.hostEntries.values()];
    const previews = this.client.invoke<{ entries: Array<{ key: string; preview: string }> }>(
      "context.format_host_entries",
      { prompt: "", entries: hostEntries.map((entry) => ({ key: entry.key, text: String(entry.value) })) },
    ).entries;
    const byKey = new Map(previews.map((entry) => [entry.key, entry.preview]));
    return [...entries, ...hostEntries.map((entry) => ({ ...entry, preview: byKey.get(entry.key) ?? "" }))];
  }

  prompt(): string {
    this.ensureOpen();
    const prompt = this.client.invoke<{ prompt: string }>("context.prompt", {
      handle: this.handle,
    }).prompt;
    if (this.hostEntries.size === 0) return prompt;
    return this.client.invoke<{ prompt: string }>("context.format_host_entries", {
      prompt,
      entries: [...this.hostEntries.values()].map((entry) => ({ key: entry.key, text: String(entry.value) })),
    }).prompt;
  }

  inspectDocument(key: string): string {
    this.ensureOpen();
    return this.client.invoke<{ output: string }>("context.document.inspect", {
      handle: this.handle,
      key,
    }).output;
  }

  searchDocument(key: string, query: string, limit?: number): string {
    this.ensureOpen();
    return this.client.invoke<{ output: string }>("context.document.search", {
      handle: this.handle,
      key,
      query,
      ...(limit === undefined ? {} : { limit }),
    }).output;
  }

  compareDocument(
    key: string,
    queries: Array<{ label: string; query: string }>,
    limitEach?: number,
  ): string {
    this.ensureOpen();
    return this.client.invoke<{ output: string }>("context.document.compare", {
      handle: this.handle,
      key,
      queries,
      ...(limitEach === undefined ? {} : { limit_each: limitEach }),
    }).output;
  }

  readDocument(
    key: string,
    options: {
      start_line?: number;
      end_line?: number;
      path?: string;
      full?: boolean;
    } = {},
  ): string {
    this.ensureOpen();
    return this.client.invoke<{ output: string }>("context.document.read", {
      handle: this.handle,
      key,
      ...options,
    }).output;
  }

  documentStats(key: string): JsonObject {
    this.ensureOpen();
    return this.client.invoke<JsonObject>("context.document.stats", {
      handle: this.handle,
      key,
    });
  }

  readLines(
    key: string,
    startLine?: number,
    endLine?: number,
  ): JsonObject | undefined {
    this.ensureOpen();
    return (
      this.client.invoke<{ slice: JsonObject | null }>("context.read_lines", {
        handle: this.handle,
        key,
        ...(startLine === undefined ? {} : { start_line: startLine }),
        ...(endLine === undefined ? {} : { end_line: endLine }),
      }).slice ?? undefined
    );
  }

  readBytes(
    key: string,
    offset?: number,
    limit?: number,
  ): JsonObject | undefined {
    this.ensureOpen();
    return (
      this.client.invoke<{ slice: JsonObject | null }>("context.read_bytes", {
        handle: this.handle,
        key,
        ...(offset === undefined ? {} : { offset }),
        ...(limit === undefined ? {} : { limit }),
      }).slice ?? undefined
    );
  }

  readFormattedSlice(key: string, startLine?: number, endLine?: number): string {
    this.ensureOpen();
    return this.client.invoke<{ output: string }>("context.read_formatted", {
      handle: this.handle,
      key,
      ...(startLine === undefined ? {} : { start_line: startLine }),
      ...(endLine === undefined ? {} : { end_line: endLine }),
    }).output;
  }

  searchFormatted(
    key: string,
    query: string,
    useRegex?: boolean,
    maxMatches?: number,
  ): string {
    this.ensureOpen();
    return this.client.invoke<{ output: string }>("context.search_formatted", {
      handle: this.handle,
      key,
      query,
      ...(useRegex === undefined ? {} : { use_regex: useRegex }),
      ...(maxMatches === undefined ? {} : { max_matches: maxMatches }),
    }).output;
  }

  listFormatted(): string {
    this.ensureOpen();
    return this.client.invoke<{ output: string }>("context.list_formatted", {
      handle: this.handle,
    }).output;
  }

  agentTools(agentName?: string, defaultKey?: string): ToolDefinition[] {
    return this.agentToolsInternal(agentName, defaultKey, false);
  }

  private agentToolsInternal(agentName?: string, defaultKey?: string, blackboardOnly = false): ToolDefinition[] {
    this.ensureOpen();
    const tools = this.client.invoke<{ tools: ToolDefinition[] }>(
      "context.agent_tools",
      {
        handle: this.handle,
        ...(agentName === undefined ? {} : { agent_name: agentName }),
        ...(defaultKey === undefined ? {} : { default_key: defaultKey }),
        ...(blackboardOnly ? { blackboard_only: true } : {}),
        ...(this.storageDirectory === undefined
          ? {}
          : { storage_dir: this.storageDirectory }),
      },
    ).tools;
    return bindRustOperationTools(this.client, tools);
  }

  /** Return the Rust-defined progressive Blackboard tool without the other context utilities. */
  blackboardTool(
    agentName?: string,
    defaultKey?: string,
  ): ToolDefinition {
    const tool = this.agentToolsInternal(agentName, defaultKey, true)[0];
    if (!tool)
      throw new Error("Rust did not return the progressive Blackboard tool.");
    return tool;
  }

  checkStoragePath(filename: string): string {
    this.ensureOpen();
    return this.client.invoke<{ path: string }>("context.check_storage_path", {
      storage_dir: this.requireStorageDirectory(),
      filename,
    }).path;
  }

  writeFile(filename: string, content: string): string {
    this.ensureOpen();
    return this.client.invoke<{ path: string }>("context.file.write", {
      storage_dir: this.requireStorageDirectory(),
      filename,
      content,
    }).path;
  }

  readFile(filename: string): string {
    this.ensureOpen();
    return this.client.invoke<{ content: string }>("context.file.read", {
      storage_dir: this.requireStorageDirectory(),
      filename,
    }).content;
  }

  listFiles(): string[] {
    this.ensureOpen();
    return this.client.invoke<{ files: string[] }>("skills.list_files", {
      skill_dir: this.requireStorageDirectory(),
      subdir: ".",
    }).files;
  }

  grep(
    key: string,
    pattern: string,
    options: { context_lines?: number; max_matches?: number } = {},
  ): JsonValue[] {
    this.ensureOpen();
    return this.client.invoke<{ matches: JsonValue[] }>("context.grep", {
      handle: this.handle,
      key,
      pattern,
      ...options,
    }).matches;
  }

  append(
    key: string,
    content: string,
    author = "system",
    expectedRev?: number,
  ): number {
    this.ensureOpen();
    return this.client.invoke<{ revision: number }>("context.append", {
      handle: this.handle,
      key,
      content,
      author,
      ...(expectedRev === undefined ? {} : { expected_rev: expectedRev }),
    }).revision;
  }

  replaceLines(
    key: string,
    startLine: number,
    endLine: number,
    replacement: string,
    author = "system",
    expectedRev?: number,
  ): number {
    this.ensureOpen();
    return this.client.invoke<{ revision: number }>("context.replace_lines", {
      handle: this.handle,
      key,
      start_line: startLine,
      end_line: endLine,
      replacement,
      author,
      ...(expectedRev === undefined ? {} : { expected_rev: expectedRev }),
    }).revision;
  }

  listSections(key: string): string {
    return this.documentAction("context.sections", { key });
  }
  section(
    key: string,
    heading = "",
    maxDepth?: number,
    index?: number,
  ): string {
    return this.documentAction("context.section", {
      key,
      heading,
      ...(maxDepth === undefined ? {} : { max_depth: maxDepth }),
      ...(index === undefined ? {} : { index }),
    });
  }
  project(key: string, path: string): string {
    return this.documentAction("context.project", { key, path });
  }
  patch(
    key: string,
    path: string,
    content: JsonValue,
    author = "system",
    expectedRev?: number,
  ): number {
    this.ensureOpen();
    return this.client.invoke<{ revision: number }>("context.patch", {
      handle: this.handle,
      key,
      path,
      content,
      author,
      ...(expectedRev === undefined ? {} : { expected_rev: expectedRev }),
    }).revision;
  }

  clear(): void {
    this.ensureOpen();
    this.hostEntries.clear();
    this.client.invoke("context.clear", { handle: this.handle });
  }

  private documentAction(operation: string, payload: JsonObject): string {
    this.ensureOpen();
    return this.client.invoke<{ output: string }>(operation, {
      handle: this.handle,
      ...payload,
    }).output;
  }

  close(): void {
    if (this.closed) return;
    this.hostEntries.clear();
    this.client.invoke("handle.close", { handle: this.handle });
    this.closed = true;
  }

  private ensureOpen(): void {
    if (this.closed) throw new Error("ContextStore is closed");
  }

  private requireStorageDirectory(): string {
    if (!this.storageDirectory)
      throw new Error("ContextStore has no storage directory configured");
    return this.storageDirectory;
  }
}

function contextHandleForAgent(context: ContextStore): string {
  const handle = contextStoreHandles.get(context);
  if (!handle)
    throw new Error("ContextStore is not registered for agent execution.");
  return handle;
}

function contextRequestPlanMetadata(context: ContextStore, keys: string[]): JsonObject {
  return contextStoreAgentMetadata.get(context)?.(keys) ?? {};
}

/** Python ProgressiveContext-equivalent convenience over the shared Rust ContextStore. */
export class ProgressiveContext {
  constructor(
    readonly context: ContextStore,
    readonly defaultKey?: string,
  ) {}

  getTools(agentName?: string): ToolDefinition[] {
    return [this.context.blackboardTool(agentName, this.defaultKey)];
  }
}

/** Standalone Rust-backed progressive index for one document. */
export class DocumentIndex {
  private readonly context: ContextStore;
  readonly key: string;

  constructor(client: IshClient, source: string) {
    this.context = new ContextStore(client);
    this.key = "document";
    this.context.set(this.key, source);
  }

  inspect(): string {
    return this.context.inspectDocument(this.key);
  }
  search(query: string, limit?: number): string {
    return this.context.searchDocument(this.key, query, limit);
  }
  compare(
    queries: Array<{ label: string; query: string }>,
    limitEach?: number,
  ): string {
    return this.context.compareDocument(this.key, queries, limitEach);
  }
  read(
    options: {
      start_line?: number;
      end_line?: number;
      path?: string;
      full?: boolean;
    } = {},
  ): string {
    return this.context.readDocument(this.key, options);
  }
  stats(): JsonObject {
    return this.context.documentStats(this.key);
  }
  close(): void {
    this.context.close();
  }
}

/** Shared Rust message compaction used by Python's ContextCompactor. */
export class ContextCompactor {
  static compact<T extends JsonObject>(
    client: IshClient,
    messages: T[],
    options: {
      max_messages?: number;
      keep_first?: number;
      keep_last?: number;
    } = {},
  ): T[] {
    return client.invoke<T[]>("context.compact_messages", {
      messages,
      ...options,
    });
  }
}

/** Offloads oversized tool output using the shared Rust artifact routine. */
export class ContextOffloader {
  static offload(
    client: IshClient,
    output: string,
    options: {
      max_bytes?: number;
      directory?: string;
      entity_name?: string;
      span_id?: string;
      preview_chars?: number;
    } = {},
  ): string | null {
    return client.invoke<{ offloaded: string | null }>(
      "context.offload_output",
      { output, ...options },
    ).offloaded;
  }
}

/** Creates a Rust-defined text block marked for ephemeral prompt caching. */
/** Assembles model instructions using the shared Rust prompt policy. */
export class PromptAssembler {
  constructor(private readonly client: IshClient) {}

  assemble(
    baseInstructions = "",
    subagents: Array<{ name: string; description: string }> = [],
    contextProjections: Array<{ key: string; value: string }> = [],
    contextBlock?: string | null,
  ): string {
    return this.client.invoke<{ prompt: string }>("prompt.assemble", {
      base_instructions: baseInstructions,
      subagents,
      context_projections: contextProjections,
      context_block: contextBlock ?? null,
    }).prompt;
  }
}

export function markPromptCacheable(
  client: IshClient,
  content: string,
): JsonObject {
  return client.invoke<{ block: JsonObject }>("model.cacheable_text", {
    content,
  }).block;
}

/** Rust BM25 index with document metadata stored beside the Rust-owned corpus. */
export class BM25Index<M = JsonValue> {
  private readonly handle: string;
  private closed = false;

  constructor(
    private readonly client: IshClient,
    k1?: number,
    b?: number,
  ) {
    this.handle = client.invoke<{ handle: string }>("bm25.create", {
      ...(k1 === undefined ? {} : { k1 }),
      ...(b === undefined ? {} : { b }),
    }).handle;
  }

  addDocument(text: string, metadata?: M): number {
    this.ensureOpen();
    const id = this.client.invoke<{ doc_id: number }>("bm25.add", {
      handle: this.handle,
      text,
      metadata: metadata ?? null,
    }).doc_id;
    return id;
  }

  get documentCount(): number {
    this.ensureOpen();
    return this.client.invoke<{ num_docs: number }>("bm25.num_docs", {
      handle: this.handle,
    }).num_docs;
  }

  tokenize(text: string): string[] {
    this.ensureOpen();
    return this.client.invoke<{ tokens: string[] }>("bm25.tokenize", { text }).tokens;
  }

  search(
    query: string,
    topK?: number,
  ): Array<{ doc_id: number; score: number; metadata: M | undefined }> {
    this.ensureOpen();
    return this.client
      .invoke<{ results: Array<{ doc_id: number; score: number; metadata: M | null }> }>(
        "bm25.search",
        {
          handle: this.handle,
          query,
          ...(topK === undefined ? {} : { top_k: topK }),
        },
      )
      .results.map((hit) => ({ ...hit, metadata: hit.metadata ?? undefined }));
  }

  close(): void {
    if (this.closed) return;
    this.client.invoke("handle.close", { handle: this.handle });
    this.closed = true;
  }

  private ensureOpen(): void {
    if (this.closed) throw new Error("BM25Index is closed");
  }
}

/** Shared Rust plan state and markdown rendering. */
export type PlanStep = {
  id: string;
  title: string;
  status: "pending" | "in_progress" | "completed";
  notes: string | null;
};

export class Plan {
  private readonly handle: string;
  private closed = false;
  constructor(private readonly client: IshClient) {
    this.handle = client.invoke<{ handle: string }>("plan.create").handle;
  }
  update(steps: JsonValue[]): string {
    this.ensureOpen();
    return this.client.invoke<{ markdown: string }>("plan.update", {
      handle: this.handle,
      steps,
    }).markdown;
  }
  steps(): PlanStep[] {
    this.ensureOpen();
    return this.client.invoke<{ steps: PlanStep[] }>("plan.steps", {
      handle: this.handle,
    }).steps;
  }
  toMarkdown(): string {
    this.ensureOpen();
    return this.client.invoke<{ markdown: string }>("plan.markdown", {
      handle: this.handle,
    }).markdown;
  }
  /** Returns the shared Rust operation tool for adding plan updates to an agent. */
  agentTools(): ToolDefinition[] {
    this.ensureOpen();
    return bindRustOperationTools(
      this.client,
      this.client.invoke<{ tools: ToolDefinition[] }>("plan.markdown", {
        handle: this.handle,
      }).tools,
    );
  }
  close(): void {
    if (this.closed) return;
    this.client.invoke("handle.close", { handle: this.handle });
    this.closed = true;
  }
  private ensureOpen(): void {
    if (this.closed) throw new Error("Plan is closed");
  }
}

/** Rust cycle detection for repeated tool/payload pairs. */
export class CycleDetector {
  private readonly handle: string;
  private closed = false;
  constructor(
    private readonly client: IshClient,
    options: { max_repeated_calls?: number; window_size?: number } = {},
  ) {
    this.handle = client.invoke<{ handle: string }>(
      "cycle_detector.create",
      options,
    ).handle;
  }
  record(
    toolName: string,
    payloadHash: string,
  ): { cycle: boolean; repeated_calls: number } {
    this.ensureOpen();
    return this.client.invoke("cycle_detector.record", {
      handle: this.handle,
      tool_name: toolName,
      payload_hash: payloadHash,
    });
  }
  recordEvent(toolName: string, payload: JsonValue): JsonObject {
    this.ensureOpen();
    return this.client.invoke("cycle_detector.record_event", {
      handle: this.handle,
      tool_name: toolName,
      payload_json: JSON.stringify(payload),
    });
  }
  beforeTool(toolName: string, payload: JsonValue, action = "raise"): JsonObject {
    this.ensureOpen();
    return this.client.invoke("cycle_detector.before_tool", {
      handle: this.handle,
      tool_name: toolName,
      payload,
      action,
    });
  }
  history(): JsonValue[] {
    this.ensureOpen();
    return this.client.invoke<{ cycles: JsonValue[] }>(
      "cycle_detector.history",
      { handle: this.handle },
    ).cycles;
  }
  close(): void {
    if (this.closed) return;
    this.client.invoke("handle.close", { handle: this.handle });
    this.closed = true;
  }
  private ensureOpen(): void {
    if (this.closed) throw new Error("CycleDetector is closed");
  }
}

/** Rust metrics accumulator used by Python's MetricsInterceptor. */
export class Metrics {
  private readonly handle: string;
  private closed = false;
  constructor(private readonly client: IshClient) {
    this.handle = client.invoke<{ handle: string }>("metrics.create").handle;
  }
  recordCall(entityType: string, durationMs?: number): void {
    this.ensureOpen();
    this.client.invoke("metrics.record_call", {
      handle: this.handle,
      entity_type: entityType,
      ...(durationMs === undefined ? {} : { duration_ms: durationMs }),
    });
  }
  recordError(): void {
    this.ensureOpen();
    this.client.invoke("metrics.record_error", { handle: this.handle });
  }
  onLifecycle(request: LifecycleRequest): void {
    this.ensureOpen();
    this.client.invoke("metrics.on_lifecycle", { handle: this.handle, request: request as unknown as JsonObject });
  }
  snapshot(): JsonObject {
    this.ensureOpen();
    return this.client.invoke("metrics.snapshot", { handle: this.handle });
  }
  close(): void {
    if (this.closed) return;
    this.client.invoke("handle.close", { handle: this.handle });
    this.closed = true;
  }
  private ensureOpen(): void {
    if (this.closed) throw new Error("Metrics is closed");
  }
}

/** Lifecycle adapter backed by the shared Rust metrics accumulator. */
export class MetricsInterceptor {
  private readonly accumulator: Metrics;

  constructor(client: IshClient) {
    this.accumulator = new Metrics(client);
  }

  onLifecycle(request: LifecycleRequest): void {
    this.accumulator.onLifecycle(request);
  }

  snapshot(): JsonObject {
    return this.accumulator.snapshot();
  }

  close(): void {
    this.accumulator.close();
  }
}

/** Rust command and keyword guardrail checker. */
export class GuardrailChecker {
  private readonly handle: string;
  private closed = false;
  constructor(
    private readonly client: IshClient,
    deniedCommands: string[] = [],
    blockedKeywords: string[] = [],
  ) {
    this.handle = client.invoke<{ handle: string }>("guardrail.create", {
      denied_commands: deniedCommands,
      blocked_keywords: blockedKeywords,
    }).handle;
  }
  check(payload: string): JsonObject | undefined {
    this.ensureOpen();
    const violation = this.client.invoke<{ violation: JsonObject | null }>(
      "guardrail.check",
      { handle: this.handle, payload },
    ).violation;
    return violation ?? undefined;
  }
  close(): void {
    if (this.closed) return;
    this.client.invoke("handle.close", { handle: this.handle });
    this.closed = true;
  }
  private ensureOpen(): void {
    if (this.closed) throw new Error("GuardrailChecker is closed");
  }
}

/** Rust-backed AGENTS.md memory helper. */
export class AgentsMdMemory {
  private readonly handle: string;
  private closed = false;

  constructor(
    private readonly client: IshClient,
    path?: string,
  ) {
    this.handle = client.invoke<{ handle: string }>("agents_md.create", {
      ...(path === undefined ? {} : { path }),
    }).handle;
  }

  load(): string {
    this.ensureOpen();
    return this.client.invoke<{ content: string }>("agents_md.load", {
      handle: this.handle,
    }).content;
  }

  append(content: string): void {
    this.ensureOpen();
    this.client.invoke("agents_md.append", { handle: this.handle, content });
  }

  appendPitfall(pitfall: string, context = ""): void {
    this.ensureOpen();
    this.client.invoke("agents_md.append_pitfall", {
      handle: this.handle,
      pitfall,
      context,
    });
  }

  close(): void {
    if (this.closed) return;
    this.client.invoke("handle.close", { handle: this.handle });
    this.closed = true;
  }

  private ensureOpen(): void {
    if (this.closed) throw new Error("AgentsMdMemory is closed");
  }
}

/** Content-addressed object storage backed by the shared Rust table. */
export class ObjectTable {
  private readonly handle: string;
  private closed = false;

  constructor(private readonly client: IshClient) {
    this.handle = client.invoke<{ handle: string }>(
      "data.object.create",
    ).handle;
  }

  getHandle(): string {
    this.ensureOpen();
    return this.handle;
  }

  get size(): number {
    this.ensureOpen();
    return this.client.invoke<{ count: number }>("data.object.len", {
      handle: this.handle,
    }).count;
  }

  store(data: string | Uint8Array): string {
    this.ensureOpen();
    const payload =
      typeof data === "string" ? { text: data } : { bytes: Array.from(data) };
    return this.client.invoke<{ reference: string }>("data.object.store", {
      handle: this.handle,
      ...payload,
    }).reference;
  }

  get(reference: string): Uint8Array | null {
    this.ensureOpen();
    const bytes = this.client.invoke<{ bytes: number[] | null }>("data.object.get", {
      handle: this.handle,
      reference,
    }).bytes;
    return bytes === null ? null : Uint8Array.from(bytes);
  }

  getString(reference: string): string | null {
    this.ensureOpen();
    return this.client.invoke<{ text: string | null }>("data.object.get_str", {
      handle: this.handle,
      reference,
    }).text;
  }

  contains(reference: string): boolean {
    this.ensureOpen();
    return this.client.invoke<{ contains: boolean }>("data.object.contains", {
      handle: this.handle,
      reference,
    }).contains;
  }

  clear(): void {
    this.ensureOpen();
    this.client.invoke("data.object.clear", { handle: this.handle });
  }

  delete(reference: string): boolean {
    this.ensureOpen();
    return this.client.invoke<{ deleted: boolean }>("data.object.delete", {
      handle: this.handle,
      reference,
    }).deleted;
  }

  close(): void {
    if (this.closed) return;
    this.client.invoke("handle.close", { handle: this.handle });
    this.closed = true;
  }

  private ensureOpen(): void {
    if (this.closed) throw new Error("ObjectTable is closed");
  }
}

/** Process-local object identity store. Values stay in the TypeScript host and
 * are never serialized or passed through Rust. */
export class HostObjectTable {
  private readonly values = new Map<string, unknown>();

  get size(): number {
    return this.values.size;
  }

  store(value: unknown, refId?: string): string {
    const id = refId
      ? refId.startsWith("$REF:") ? refId.slice(5) : refId
      : randomBytes(16).toString("hex");
    this.values.set(id, value);
    return `$REF:${id}`;
  }

  get<T = unknown>(reference: string, defaultValue: T | null = null): T | null {
    const id = this.normalize(reference);
    return (this.values.has(id) ? this.values.get(id) : defaultValue) as T | null;
  }

  contains(reference: string): boolean {
    return this.values.has(this.normalize(reference));
  }

  delete(reference: string): boolean {
    return this.values.delete(this.normalize(reference));
  }

  clear(): void {
    this.values.clear();
  }

  private normalize(reference: string): string {
    return reference.startsWith("$REF:") ? reference.slice(5) : reference;
  }
}

/** Content-addressed blob storage with metadata, backed by Rust. */
export class BlobTable {
  private readonly handle: string;
  private closed = false;

  constructor(
    private readonly client: IshClient,
    directory?: string,
    cacheCapacityBytes?: number,
  ) {
    this.handle = client.invoke<{ handle: string }>("data.blob.create", {
      ...(directory === undefined ? {} : { directory }),
      ...(cacheCapacityBytes === undefined
        ? {}
        : { cache_capacity_bytes: cacheCapacityBytes }),
    }).handle;
  }

  /** Returns the Rust handle for sharing this table with an Agent run. */
  getHandle(): string {
    this.ensureOpen();
    return this.handle;
  }

  store(
    data: string | Uint8Array,
    metadata: { mime_type?: string; filename?: string } = {},
  ): { reference: string; metadata: JsonObject } {
    this.ensureOpen();
    const bytes =
      typeof data === "string" ? { text: data } : { bytes: Array.from(data) };
    return this.client.invoke<{ reference: string; metadata: JsonObject }>(
      "data.blob.store",
      { handle: this.handle, ...bytes, ...metadata },
    );
  }

  get(reference: string): Uint8Array {
    this.ensureOpen();
    const bytes = this.client.invoke<{ bytes: number[] }>("data.blob.get", {
      handle: this.handle,
      reference,
    }).bytes;
    return Uint8Array.from(bytes);
  }

  metadata(reference: string): JsonObject {
    this.ensureOpen();
    return this.client.invoke<{ metadata: JsonObject }>("data.blob.metadata", {
      handle: this.handle,
      reference,
    }).metadata;
  }

  contains(reference: string): boolean {
    this.ensureOpen();
    return this.client.invoke<{ contains: boolean }>("data.blob.contains", {
      handle: this.handle,
      reference,
    }).contains;
  }

  getPath(reference: string): string {
    this.ensureOpen();
    return this.client.invoke<{ path: string }>("data.blob.path", {
      handle: this.handle,
      reference,
    }).path;
  }

  resolve(reference: string): Uint8Array {
    return this.get(reference);
  }

  cacheStats(): { cached_bytes: number; cache_capacity_bytes: number } {
    this.ensureOpen();
    return this.client.invoke("data.blob.cache_stats", { handle: this.handle });
  }

  clear(): void {
    this.ensureOpen();
    this.client.invoke("data.blob.clear", { handle: this.handle });
  }

  static isBlobHandle(reference: unknown): reference is string {
    return typeof reference === "string" && reference.startsWith("$BLOB:");
  }

  delete(reference: string): boolean {
    this.ensureOpen();
    return this.client.invoke<{ deleted: boolean }>("data.blob.delete", {
      handle: this.handle,
      reference,
    }).deleted;
  }

  close(): void {
    if (this.closed) return;
    this.client.invoke("handle.close", { handle: this.handle });
    this.closed = true;
  }

  private ensureOpen(): void {
    if (this.closed) throw new Error("BlobTable is closed");
  }
}

/** Last-write-wins shared scratchpad backed by Rust. */
export class LwwScratchpad {
  private readonly handle: string;
  private closed = false;

  constructor(
    private readonly client: IshClient,
    nodeId = "default",
  ) {
    this.handle = client.invoke<{ handle: string }>("scratchpad.create", {
      node_id: nodeId,
    }).handle;
  }

  set(key: string, value: JsonValue, timestamp?: number): void {
    this.ensureOpen();
    this.client.invoke("scratchpad.set", {
      handle: this.handle,
      key,
      value,
      ...(timestamp === undefined ? {} : { timestamp }),
    });
  }

  get(key: string): JsonValue | undefined {
    this.ensureOpen();
    const value = this.client.invoke<{ value?: JsonValue | null }>(
      "scratchpad.get",
      { handle: this.handle, key },
    ).value;
    return value ?? undefined;
  }

  export(): JsonObject {
    this.ensureOpen();
    return this.client.invoke<JsonObject>("scratchpad.export", {
      handle: this.handle,
    });
  }

  merge(entries: JsonObject): number {
    this.ensureOpen();
    return this.client.invoke<{ merged: number }>("scratchpad.merge", {
      handle: this.handle,
      entries,
    }).merged;
  }

  close(): void {
    if (this.closed) return;
    this.client.invoke("handle.close", { handle: this.handle });
    this.closed = true;
  }

  private ensureOpen(): void {
    if (this.closed) throw new Error("LwwScratchpad is closed");
  }
}

function createToolDispatcher(
  tools: Map<string, ToolDefinition>,
  signal?: AbortSignal,
) {
  return async (invocationJson: string): Promise<string> => {
    const invocation = JSON.parse(invocationJson) as {
      name: string;
      arguments: JsonValue;
    };
    const definition = tools.get(invocation.name);
    if (!definition)
      throw new Error(
        `No TypeScript tool is registered as '${invocation.name}'`,
      );
    if (!definition.execute)
      throw new Error(
        `Tool '${invocation.name}' is Rust-operation-backed, not a host callback`,
      );
    const value = await definition.execute(invocation.arguments, signal);
    return typeof value === "string" ? value : JSON.stringify(value ?? null);
  };
}

/** Bind Rust-generated operation descriptors to this SDK client's Rust runtime. */
const boundRustOperationTools = new WeakSet<ToolDefinition>();

function bindRustOperationTools(
  client: Pick<IshClient, "invoke">,
  tools: ToolDefinition[],
): ToolDefinition[] {
  return tools.map((tool) => {
    if (!tool.operation) return tool;
    const bound: ToolDefinition = {
      ...tool,
      execute: (arguments_: JsonValue): string => {
        const args =
          arguments_ !== null &&
          typeof arguments_ === "object" &&
          !Array.isArray(arguments_)
            ? (arguments_ as JsonObject)
            : {};
        const result = client.invoke<JsonObject>(tool.operation!, {
          ...args,
          ...(tool.base_payload ?? {}),
        });
        if (tool.result_text_field !== undefined) {
          const text = result[tool.result_text_field];
          if (typeof text !== "string") {
            throw new Error(
              `Core tool operation omitted text result field '${tool.result_text_field}'`,
            );
          }
          return text;
        }
        return JSON.stringify(result);
      },
    };
    boundRustOperationTools.add(bound);
    return bound;
  });
}

function serializeAgentTools(tools: ToolDefinition[]): JsonValue[] {
  return tools.map((tool) => {
    const { execute: _execute, ...definition } = tool;
    if (boundRustOperationTools.has(tool)) {
      const {
        operation: _operation,
        base_payload: _basePayload,
        result_text_field: _resultField,
        ...callbackTool
      } = definition;
      return callbackTool as unknown as JsonValue;
    }
    return definition as unknown as JsonValue;
  });
}

function serializePlannerTools(tools: ToolDefinition[]): JsonValue[] {
  return tools.map(({ execute: _execute, ...definition }) => definition as unknown as JsonValue);
}

class AsyncEventQueue<T> implements AsyncIterable<T>, AsyncIterator<T> {
  private readonly values: T[] = [];
  private readonly waiters: Array<{
    resolve: (result: IteratorResult<T>) => void;
    reject: (error: unknown) => void;
  }> = [];
  private done = false;
  private failure: unknown;

  [Symbol.asyncIterator](): AsyncIterator<T> {
    return this;
  }

  next(): Promise<IteratorResult<T>> {
    const value = this.values.shift();
    if (value !== undefined) return Promise.resolve({ value, done: false });
    if (this.failure !== undefined) return Promise.reject(this.failure);
    if (this.done) return Promise.resolve({ value: undefined, done: true });
    return new Promise((resolve, reject) =>
      this.waiters.push({ resolve, reject }),
    );
  }

  push(value: T): void {
    if (this.done || this.failure !== undefined) return;
    const waiter = this.waiters.shift();
    if (waiter) waiter.resolve({ value, done: false });
    else this.values.push(value);
  }

  close(): void {
    this.done = true;
    for (const waiter of this.waiters.splice(0))
      waiter.resolve({ value: undefined, done: true });
  }

  fail(error: unknown): void {
    this.failure = error;
    for (const waiter of this.waiters.splice(0)) waiter.reject(error);
  }
}

function normalizeModel(
  model: string | ModelOptions | ModelCascade | undefined,
): JsonObject {
  if (typeof model === "string") return { name: model };
  const normalized =
    model instanceof ModelCascade
      ? (model.toModelOptions() as unknown as JsonObject)
      : ((model ?? {}) as JsonObject);
  const checkTemperature = (provider: ModelProviderFields): void => {
    if (
      provider.temperature !== undefined &&
      !Number.isFinite(provider.temperature)
    ) {
      throw new TypeError("temperature must be finite");
    }
  };
  if (Array.isArray(normalized.providers)) {
    for (const provider of normalized.providers) {
      if (provider !== null && typeof provider === "object")
        checkTemperature(provider as ModelProviderFields);
    }
  } else {
    checkTemperature(normalized as ModelProviderFields);
  }
  return normalized;
}

function createHostModelDispatcher(
  provider: HostModelProvider,
): (requestJson: string) => Promise<string> {
  return async (requestJson: string) => {
    const request = JSON.parse(requestJson) as HostModelRequest;
    const response = await provider.generate(request);
    return JSON.stringify(response);
  };
}

/** Rust-owned durable delegation job state machine. Host SDKs may schedule workers around it. */
export class AsyncJobStore {
  private readonly handle: string;
  private closed = false;

  constructor(
    private readonly client: IshClient,
    databasePath?: string,
  ) {
    this.handle = client.invoke<{ handle: string }>("async_jobs.create", {
      ...(databasePath === undefined ? {} : { db_path: databasePath }),
    }).handle;
    asyncJobStoreState.set(this, { client, handle: this.handle });
  }

  launch(subagentName: string, prompt: string): JsonObject {
    this.ensureOpen();
    return this.client.invoke<{ job: JsonObject }>("async_jobs.launch", {
      handle: this.handle,
      subagent_name: subagentName,
      prompt,
    }).job;
  }

  get(jobId: string): JsonObject | undefined {
    this.ensureOpen();
    return (
      this.client.invoke<{ job?: JsonObject | null }>("async_jobs.get", {
        handle: this.handle,
        job_id: jobId,
      }).job ?? undefined
    );
  }

  list(): JsonObject[] {
    this.ensureOpen();
    return this.client.invoke<{ jobs: JsonObject[] }>("async_jobs.list", {
      handle: this.handle,
    }).jobs;
  }

  update(jobId: string, message: string): JsonObject {
    return this.jobOperation("async_jobs.update", { job_id: jobId, message });
  }

  complete(jobId: string, result: string): JsonObject {
    return this.jobOperation("async_jobs.complete", { job_id: jobId, result });
  }

  fail(jobId: string, error: string): JsonObject {
    return this.jobOperation("async_jobs.fail", { job_id: jobId, error });
  }

  cancel(jobId: string): JsonObject {
    return this.jobOperation("async_jobs.cancel", { job_id: jobId });
  }

  reconcile(
    jobId: string,
    outcome: "completed" | "failed" | "cancelled",
    detail: string,
  ): JsonObject {
    return this.jobOperation("async_jobs.reconcile", {
      job_id: jobId,
      outcome,
      detail,
    });
  }

  claim(workerId: string, leaseSeconds?: number): JsonObject | undefined {
    this.ensureOpen();
    return (
      this.client.invoke<{ job?: JsonObject | null }>("async_jobs.claim", {
        handle: this.handle,
        worker_id: workerId,
        ...(leaseSeconds === undefined ? {} : { lease_seconds: leaseSeconds }),
      }).job ?? undefined
    );
  }

  renew(
    jobId: string,
    workerId: string,
    claimToken: string,
    leaseSeconds?: number,
  ): JsonObject {
    return this.jobOperation("async_jobs.renew", {
      job_id: jobId,
      worker_id: workerId,
      claim_token: claimToken,
      ...(leaseSeconds === undefined ? {} : { lease_seconds: leaseSeconds }),
    });
  }

  release(jobId: string, workerId: string, claimToken: string): void {
    this.ensureOpen();
    this.client.invoke("async_jobs.release", {
      handle: this.handle,
      job_id: jobId,
      worker_id: workerId,
      claim_token: claimToken,
    });
  }

  completeClaimed(
    jobId: string,
    workerId: string,
    claimToken: string,
    result: string,
  ): JsonObject {
    return this.jobOperation("async_jobs.complete_claimed", {
      job_id: jobId,
      worker_id: workerId,
      claim_token: claimToken,
      result,
    });
  }

  failClaimed(
    jobId: string,
    workerId: string,
    claimToken: string,
    error: string,
  ): JsonObject {
    return this.jobOperation("async_jobs.fail_claimed", {
      job_id: jobId,
      worker_id: workerId,
      claim_token: claimToken,
      error,
    });
  }

  cancelClaimed(
    jobId: string,
    workerId: string,
    claimToken: string,
  ): JsonObject {
    return this.jobOperation("async_jobs.cancel_claimed", {
      job_id: jobId,
      worker_id: workerId,
      claim_token: claimToken,
    });
  }

  updateClaimed(
    jobId: string,
    workerId: string,
    claimToken: string,
    message: string,
  ): JsonObject {
    return this.jobOperation("async_jobs.update_claimed", {
      job_id: jobId,
      worker_id: workerId,
      claim_token: claimToken,
      message,
    });
  }

  close(): void {
    if (this.closed) return;
    this.client.invoke("handle.close", { handle: this.handle });
    this.closed = true;
    asyncJobStoreState.delete(this);
  }

  private jobOperation(operation: string, payload: JsonObject): JsonObject {
    this.ensureOpen();
    return this.client.invoke<{ job: JsonObject }>(operation, {
      handle: this.handle,
      ...payload,
    }).job;
  }

  private ensureOpen(): void {
    if (this.closed) throw new Error("AsyncJobStore is closed");
  }
}

const asyncJobStoreState = new WeakMap<AsyncJobStore, { client: IshClient; handle: string }>();

function recordAsyncJobCallbackResult(
  store: AsyncJobStore,
  jobId: string,
  result: string,
  error: string | undefined,
  cancelled: boolean,
): JsonObject {
  const state = asyncJobStoreState.get(store);
  if (!state) throw new Error("AsyncJobStore is closed");
  return state.client.invoke("async_jobs.callback_result", {
    handle: state.handle,
    job_id: jobId,
    cancelled,
    ...(cancelled ? {} : error === undefined ? { result } : { error }),
  });
}

export type SubagentExecutor = (
  prompt: string,
  signal: AbortSignal,
) => unknown | Promise<unknown>;

/** Host-language async scheduler over the shared Rust durable delegation store. */
export class AsyncDelegationFleet {
  private readonly client: IshClient;
  private readonly jobs: AsyncJobStore;
  private readonly subagents = new Map<string, SubagentExecutor>();
  private readonly tasks = new Map<
    string,
    { controller: AbortController; task: Promise<void> }
  >();
  private closed = false;
  private transitionFailure: Error | undefined;

  constructor(
    client: IshClient,
    subagents: Record<string, SubagentExecutor> = {},
    databasePath?: string,
  ) {
    this.client = client;
    this.jobs = new AsyncJobStore(client, databasePath);
    for (const [name, execute] of Object.entries(subagents))
      this.registerSubagent(name, execute);
  }

  registerSubagent(name: string, execute: SubagentExecutor): void {
    this.ensureOpen();
    if (typeof execute !== "function")
      throw new TypeError("Subagent executor must be callable");
    this.client.invoke("async_job.format", {
      action: "validate_name",
      subagent_name: name,
    });
    this.subagents.set(name, execute);
  }

  launch(subagentName: string, prompt: string): string {
    this.ensureOpen();
    const execute = this.subagents.get(subagentName);
    if (!execute)
      return this.format("unknown_subagent", { subagent_name: subagentName, available: [...this.subagents.keys()] });
    const job = this.jobs.launch(subagentName, prompt);
    const controller = new AbortController();
    const task = Promise.resolve().then(async () => {
      let result = "";
      let callbackError: string | undefined;
      let cancelled = false;
      try {
        const outcome = await execute(job.prompt as string, controller.signal);
        result = this.resultText(outcome);
      } catch (error) {
        cancelled = controller.signal.aborted;
        if (!cancelled)
          callbackError = error instanceof Error ? error.message : String(error);
      }
      try {
        recordAsyncJobCallbackResult(
          this.jobs,
          job.job_id as string,
          result,
          callbackError,
          cancelled,
        );
      } catch (transitionError) {
        this.transitionFailure ??= transitionError instanceof Error
          ? transitionError
          : new Error(String(transitionError));
      } finally {
        this.tasks.delete(job.job_id as string);
      }
    });
    this.tasks.set(job.job_id as string, { controller, task });
    return this.format("launch", { subagent_name: subagentName, job_id: String(job.job_id) });
  }

  get(jobId: string): JsonObject | undefined {
    this.ensureOpen();
    return this.jobs.get(jobId);
  }
  list(): JsonObject[] {
    this.ensureOpen();
    return this.jobs.list();
  }
  update(jobId: string, message: string): JsonObject {
    this.ensureOpen();
    return this.jobs.update(jobId, message);
  }
  reconcile(
    jobId: string,
    outcome: "completed" | "failed" | "cancelled",
    detail: string,
  ): JsonObject {
    this.ensureOpen();
    return this.jobs.reconcile(jobId, outcome, detail);
  }
  cancel(jobId: string): string {
    this.ensureOpen();
    const transition = recordAsyncJobCallbackResult(this.jobs, jobId, "", undefined, true);
    if (!transition.job) return this.format("describe", { job_id: jobId, job: null });
    const running = this.tasks.get(jobId);
    if (transition.updated !== true || !running)
      return this.format("already_finished", { job_id: jobId, status: String(transition.status) });
    running.controller.abort();
    return this.format("cancelled", { job_id: jobId });
  }

  tools(): ToolDefinition[] {
    this.ensureOpen();
    const sharedTools = this.client.invoke<{ tools: Array<{name:string;description:string;parameters:JsonObject}> }>("async_job.tool_definitions").tools;
    const execute: Record<string, ToolDefinition["execute"]> = {
      launch_subagent: async (args) => this.launch(
        String((args as JsonObject).subagent_name),
        String((args as JsonObject).prompt),
      ),
      check_subagent: (args) => this.describe(String((args as JsonObject).job_id)),
      update_subagent: (args) => this.update(
        String((args as JsonObject).job_id),
        String((args as JsonObject).message),
      ),
      cancel_subagent: (args) => this.cancel(String((args as JsonObject).job_id)),
      list_subagents: () => this.describeAll(),
      reconcile_subagent: (args) => {
        const value = args as JsonObject;
        return this.reconcile(
          String(value.job_id),
          value.outcome as "completed" | "failed" | "cancelled",
          String(value.detail),
        );
      },
    };
    return sharedTools.map((tool) => {
      const callback = execute[tool.name];
      if (!callback) throw new Error(`Rust returned an unsupported async-job tool: ${tool.name}`);
      return {
        name: tool.name,
        description: tool.description,
        parameters: tool.parameters ?? {},
        execute: callback,
      };
    });
  }

  async close(): Promise<void> {
    if (this.closed) return;
    this.closed = true;
    const tasks = [...this.tasks.entries()];
    for (const [jobId, running] of tasks) {
      try {
        const transition = recordAsyncJobCallbackResult(this.jobs, jobId, "", undefined, true);
        if (transition.updated === true) running.controller.abort();
      } catch (error) {
        this.transitionFailure ??= error instanceof Error ? error : new Error(String(error));
        running.controller.abort();
      }
    }
    await Promise.allSettled(tasks.map(([, running]) => running.task));
    this.tasks.clear();
    this.jobs.close();
    if (this.transitionFailure)
      throw new Error("Failed to persist an async subagent callback transition.", { cause: this.transitionFailure });
  }

  private describe(jobId: string): string {
    const job = this.jobs.get(jobId);
    return this.format("describe", { job_id: jobId, job: job ?? null, now: Date.now() / 1000 });
  }
  private describeAll(): string {
    const jobs = this.jobs.list();
    return this.format("describe_all", { jobs, now: Date.now() / 1000 });
  }
  private format(action: string, payload: JsonObject): string {
    return this.client.invoke<{text:string}>("async_job.format", { action, ...payload }).text;
  }
  private resultText(outcome: unknown): string {
    if (typeof outcome === "string") return outcome;
    if (outcome && typeof outcome === "object" && "content" in outcome)
      return String((outcome as { content: unknown }).content);
    return String(outcome);
  }
  private ensureOpen(): void {
    if (this.closed) throw new Error("AsyncDelegationFleet is closed");
  }
}

export interface DurableStepOptions {
  stepName: string;
  operation: string;
  input: JsonValue;
  position?: number;
  stepKey?: string;
  basePayload?: JsonObject;
  requiresApproval?: boolean;
  retries?: number;
  backoffSeconds?: number;
  backoffFactor?: number;
}

export interface HostDurableStepOptions {
  position?: number;
  stepKey?: string;
  requiresApproval?: boolean;
  retries?: number;
  backoffSeconds?: number;
  backoffFactor?: number;
  signal?: AbortSignal;
}

export class WorkflowStepApprovalRequiredError extends Error {
  constructor(
    readonly snapshotId: string,
    readonly stepName: string,
  ) {
    super(
      `Workflow step '${stepName}' requires approval (snapshot ${snapshotId})`,
    );
    this.name = "WorkflowStepApprovalRequiredError";
  }
}

/** Durable Rust workflow adapter for steps backed by registered Rust operations. */
export class DurableWorkflow {
  private readonly persistenceHandle: string;
  private readonly ownsPersistence: boolean;
  private positionsHandle?: string;
  private graphEntry?: string;
  private readonly graphNodes: JsonObject[] = [];
  private readonly graphEdges: Record<string, string[]> = {};
  private readonly graphParallel: Record<string, string[]> = {};
  private readonly graphConditional: Record<string, JsonObject> = {};
  private readonly graphReducers: Record<string, string> = {};
  private readonly graphHandlers = new Map<string, (input: JsonObject) => unknown | Promise<unknown>>();
  private graphMaxSteps?: number;
  private graphCompensate = false;
  private closed = false;

  constructor(
    private readonly client: IshClient,
    private readonly workflowId: string,
    databasePath?: string | PersistenceStore,
  ) {
    if (databasePath instanceof PersistenceStore) {
      this.persistenceHandle = databasePath.handle;
      this.ownsPersistence = false;
    } else {
      this.persistenceHandle = client.invoke<{ handle: string }>("persistence.create", {
        ...(databasePath === undefined ? {} : { path: databasePath }),
      }).handle;
      this.ownsPersistence = true;
    }
  }

  entry(stepId: string): this { this.graphEntry = stepId; return this; }
  addStep(stepId: string, handler: string | ((input: JsonObject) => unknown | Promise<unknown>), options: JsonObject = {}): this {
    const name = typeof handler === "string" ? handler : stepId;
    if (typeof handler !== "string") this.graphHandlers.set(name, handler);
    this.graphNodes.push({ id: stepId, kind: "step", handler: name, ...options }); return this;
  }
  addNode(stepId: string, handler: string, options: JsonObject = {}): this { return this.addStep(stepId, handler, options); }
  addJoinStep(stepId: string, handler: string | ((input: JsonObject) => unknown | Promise<unknown>), options: JsonObject = {}): this {
    return this.addStep(stepId, handler, { ...options, join: true });
  }
  addJoinNode(stepId: string, handler: string): this { return this.addJoinStep(stepId, handler); }
  addMapStep(stepId: string, handler: string | ((input: JsonObject) => unknown | Promise<unknown>), itemsPath: string, outputKey: string, maxConcurrency?: number, options: JsonObject = {}): this {
    const name = typeof handler === "string" ? handler : stepId;
    if (typeof handler !== "string") this.graphHandlers.set(name, handler);
    this.graphNodes.push({ id: stepId, kind: "map_fan_out", handler: name, items_path: itemsPath,
      output_key: outputKey, ...(maxConcurrency === undefined ? {} : { max_concurrency: maxConcurrency }), ...options }); return this;
  }
  addMapNode(stepId: string, handler: string, itemsPath: string, outputKey: string, maxConcurrency?: number): this {
    return this.addMapStep(stepId, handler, itemsPath, outputKey, maxConcurrency);
  }
  addEdge(from: string, to: string): this { (this.graphEdges[from] ??= []).push(to); return this; }
  addParallel(from: string, ...targets: string[]): this { this.graphParallel[from] = [...targets]; return this; }
  addParallelEdges(from: string, ...targets: string[]): this { return this.addParallel(from, ...targets); }
  addConditional(from: string, branches: WorkflowBranch[], defaultTo: string): this {
    this.graphConditional[from] = { branches: branches as unknown as JsonValue, default: defaultTo }; return this;
  }
  addConditionalEdges(from: string, branches: WorkflowBranch[], defaultTo: string): this { return this.addConditional(from, branches, defaultTo); }
  setReducer(field: string, reducer: string): this { this.graphReducers[field] = reducer; return this; }
  maxSteps(value: number): this { this.graphMaxSteps = value; return this; }
  withMaxSteps(value: number): this { return this.maxSteps(value); }
  compensateOnFailure(enabled = true): this { this.graphCompensate = enabled; return this; }
  private graphSpec(): JsonObject {
    if (!this.graphEntry) throw new Error("workflow entry step is required");
    return { entry: this.graphEntry, nodes: this.graphNodes, edges: this.graphEdges,
      parallel_edges: this.graphParallel, conditional_edges: this.graphConditional,
      reducers: this.graphReducers,
      ...(this.graphCompensate ? { compensate_on_failure: true } : {}),
      ...(this.graphMaxSteps === undefined ? {} : { max_steps: this.graphMaxSteps }) };
  }
  validate(): { valid: boolean; node_count: number; max_steps: number } {
    this.ensureOpen(); return this.client.invoke("workflow.graph.validate", { graph: this.graphSpec() });
  }
  async run(initialState: JsonObject, handler?: (stepName: string, input: JsonObject) => unknown | Promise<unknown>): Promise<JsonObject> {
    this.ensureOpen(); const spec = this.graphSpec();
    const raw = await loadNativeAgentAddon().runWorkflowGraphJson(JSON.stringify(spec), this.workflowId,
      JSON.stringify(initialState), this.persistenceHandle, async (requestJson) => {
        const request = JSON.parse(requestJson) as { name: string; arguments: JsonObject };
        const execute = this.graphHandlers.get(request.name) ?? handler;
        if (!execute) throw new Error(`No callback registered for workflow step '${request.name}'`);
        return JSON.stringify((await (this.graphHandlers.has(request.name)
          ? (execute as (input: JsonObject) => unknown | Promise<unknown>)(request.arguments)
          : handler!(request.name, request.arguments))) ?? null);
      });
    return JSON.parse(raw) as JsonObject;
  }

  runStep(options: DurableStepOptions): JsonObject {
    this.ensureOpen();
    let position = options.position;
    if (position === undefined && options.stepKey === undefined) {
      position = this.nextStepPosition(options.stepName);
    }
    return this.client.invoke<JsonObject>("workflow.run_step", {
      handle: this.persistenceHandle,
      workflow_id: this.workflowId,
      step_name: options.stepName,
      ...(position === undefined ? {} : { position }),
      ...(options.stepKey === undefined ? {} : { step_key: options.stepKey }),
      operation: options.operation,
      input: options.input,
      ...(options.basePayload === undefined
        ? {}
        : { base_payload: options.basePayload }),
      ...(options.requiresApproval === undefined
        ? {}
        : { requires_approval: options.requiresApproval }),
      ...(options.retries === undefined ? {} : { retries: options.retries }),
      ...(options.backoffSeconds === undefined
        ? {}
        : { backoff_seconds: options.backoffSeconds }),
      ...(options.backoffFactor === undefined
        ? {}
        : { backoff_factor: options.backoffFactor }),
    });
  }

  /** Execute a language callback under the same Rust replay, approval, retry, and persistence rules. */
  async runHostStep(
    stepName: string,
    input: JsonValue,
    execute: (
      input: JsonValue,
      signal?: AbortSignal,
    ) => JsonValue | Promise<JsonValue>,
    options: HostDurableStepOptions = {},
  ): Promise<JsonValue> {
    this.ensureOpen();
    if (typeof execute !== "function")
      throw new TypeError("execute callback is required");
    if (options.signal?.aborted) throw this.hostStepAbortError(options.signal);
    let stepKey = options.stepKey;
    if (stepKey === undefined) {
      const position = options.position ?? this.nextStepPosition(stepName);
      stepKey = this.stepKey(stepName, position, input);
    }
    const request = {
      handle: this.persistenceHandle,
      workflow_id: this.workflowId,
      step_name: stepName,
      step_key: stepKey,
      input,
      requires_approval: options.requiresApproval,
      retries: options.retries,
      backoff_seconds: options.backoffSeconds,
      backoff_factor: options.backoffFactor,
    };
    let raw: string;
    try {
      raw = await loadNativeAgentAddon().runWorkflowCallbackStepJson(
        JSON.stringify(request),
        async (invocationJson) => {
          const invocation = JSON.parse(invocationJson) as { name: string; arguments: JsonValue };
          if (options.signal?.aborted) throw this.hostStepAbortError(options.signal);
          return JSON.stringify(
            (await this.awaitHostStepCallback(
              execute,
              invocation.arguments,
              options.signal,
            )) ?? null,
          );
        },
        options.signal,
      );
    } catch (error) {
      if (options.signal?.aborted)
        throw this.hostStepAbortError(options.signal);
      throw error;
    }
    const outcome = JSON.parse(raw) as JsonObject;
    if (outcome.status === "replay")
      return (outcome.output as JsonValue | null | undefined) ?? null;
    if (outcome.status === "pending_approval") {
      throw new WorkflowStepApprovalRequiredError(
        String(outcome.snapshot_id ?? ""),
        stepName,
      );
    }
    if (outcome.status !== "completed")
      throw new Error(
        `Unknown durable step state '${String(outcome.status)}'`,
      );
    return (outcome.output as JsonValue | null | undefined) ?? null;
  }

  private awaitHostStepCallback(
    execute: (
      input: JsonValue,
      signal?: AbortSignal,
    ) => JsonValue | Promise<JsonValue>,
    input: JsonValue,
    signal?: AbortSignal,
  ): Promise<JsonValue> {
    const pending = Promise.resolve().then(() => {
      if (signal?.aborted) throw this.hostStepAbortError(signal);
      return execute(input, signal);
    });
    if (!signal) return pending;
    return new Promise((resolve, reject) => {
      const onAbort = () => reject(this.hostStepAbortError(signal));
      signal.addEventListener("abort", onAbort, { once: true });
      pending.then(
        (value) => {
          signal.removeEventListener("abort", onAbort);
          resolve(value);
        },
        (error: unknown) => {
          signal.removeEventListener("abort", onAbort);
          reject(error);
        },
      );
      if (signal.aborted) onAbort();
    });
  }

  private hostStepAbortError(signal: AbortSignal): unknown {
    return (
      signal.reason ??
      new DOMException("Durable workflow step was aborted", "AbortError")
    );
  }

  stepKey(stepName: string, position: number, input: JsonValue): string {
    this.ensureOpen();
    return this.client.invoke<{ step_key: string }>("workflow.step_key", {
      step_name: stepName,
      position,
      input,
    }).step_key;
  }

  decideStep(
    status: string | undefined,
    storedInput: JsonValue | undefined,
    storedOutput: JsonValue | undefined,
    input: JsonValue,
    requiresApproval?: boolean,
  ): JsonObject {
    this.ensureOpen();
    return this.client.invoke("workflow.step_decision", {
      ...(status === undefined ? {} : { status }),
      ...(storedInput === undefined ? {} : { stored_input: storedInput }),
      ...(storedOutput === undefined ? {} : { stored_output: storedOutput }),
      input,
      ...(requiresApproval === undefined ? {} : { requires_approval: requiresApproval }),
    });
  }

  retryPolicy(
    retries: number,
    backoffSeconds?: number,
    backoffFactor?: number,
    failedAttempt?: number,
  ): JsonObject {
    this.ensureOpen();
    return this.client.invoke("workflow.retry_policy", {
      retries,
      ...(backoffSeconds === undefined ? {} : { backoff_seconds: backoffSeconds }),
      ...(backoffFactor === undefined ? {} : { backoff_factor: backoffFactor }),
      ...(failedAttempt === undefined ? {} : { failed_attempt: failedAttempt }),
    });
  }

  approve(snapshotId: string): void {
    this.ensureOpen();
    this.client.invoke("workflow.approve", {
      handle: this.persistenceHandle,
      snapshot_id: snapshotId,
    });
  }

  reject(snapshotId: string, feedback?: string): void {
    this.ensureOpen();
    this.client.invoke("workflow.reject", {
      handle: this.persistenceHandle,
      snapshot_id: snapshotId,
      ...(feedback === undefined ? {} : { feedback }),
    });
  }

  reconcileClaim(request: {
    workflowId: string;
    stepName: string;
    stepKey: string;
    resolution: string;
    output?: JsonValue;
    processStopped?: boolean;
    safeToRetry?: boolean;
  }): JsonObject {
    this.ensureOpen();
    return this.client.invoke("workflow.reconcile_claim", {
      handle: this.persistenceHandle,
      workflow_id: request.workflowId,
      step_name: request.stepName,
      step_key: request.stepKey,
      resolution: request.resolution,
      ...(request.output === undefined ? {} : { output: request.output }),
      ...(request.processStopped === undefined
        ? {}
        : { process_stopped: request.processStopped }),
      ...(request.safeToRetry === undefined
        ? {}
        : { safe_to_retry: request.safeToRetry }),
    });
  }

  steps(): JsonObject[] {
    this.ensureOpen();
    return this.client.invoke<{ steps: JsonObject[] }>(
      "persistence.workflow.steps",
      {
        handle: this.persistenceHandle,
        workflow_id: this.workflowId,
      },
    ).steps;
  }

  executionClaims(): JsonObject[] {
    this.ensureOpen();
    return this.client.invoke<{ execution_claims: JsonObject[] }>(
      "persistence.workflow.steps",
      {
        handle: this.persistenceHandle,
        workflow_id: this.workflowId,
      },
    ).execution_claims;
  }

  close(): void {
    if (this.closed) return;
    if (this.ownsPersistence) this.client.invoke("handle.close", { handle: this.persistenceHandle });
    if (this.positionsHandle !== undefined)
      this.client.invoke("handle.close", { handle: this.positionsHandle });
    this.closed = true;
  }

  private nextStepPosition(stepName: string): number {
    this.positionsHandle ??= this.client.invoke<{ handle: string }>("workflow.positions.create").handle;
    return this.client.invoke<{ position: number }>("workflow.positions.next", {
      handle: this.positionsHandle,
      step_name: stepName,
    }).position;
  }

  private ensureOpen(): void {
    if (this.closed) throw new Error("DurableWorkflow is closed");
  }
}

/** Shared Rust evaluation, artifact, gate, and run-history operations. */
export interface EvalCase {
  input: string;
  id?: string;
  expected_tools?: string[];
  forbidden_tools?: string[];
  expected_output_contains?: string;
  expected_regex?: string;
  max_turns?: number;
  max_tokens?: number;
  expected_output_schema?: JsonObject;
  expected_tool_sequence?: string[];
  expected_tool_calls?: JsonObject[];
}

/** Captured source case used to build or replay a Rust evaluation artifact. */
export interface EvalArtifactCase {
  id: string;
  observed: JsonObject;
  expected: JsonObject;
  input?: string;
  tags?: string[];
}

export interface EvalCaseResult extends JsonObject {
  case_id: string;
  passed: boolean;
  turns: number;
  duration_ms: number;
  tokens: number;
  cost_usd: number;
  tools_called: string[];
  failure_reasons: string[];
  output: string;
}

export class EvaluationClient {
  constructor(private readonly client: IshClient) {}

  caseId(input: string): string {
    return this.client.invoke<{ id: string }>("eval.case_id", { input }).id;
  }

  normalizeConcurrency(concurrency?: number): number {
    return this.client.invoke<{ concurrency: number }>(
      "eval.normalize_concurrency",
      concurrency === undefined ? {} : { concurrency },
    ).concurrency;
  }

  validateCases(cases: EvalCase[]): EvalCase[] {
    const validated = this.client.invoke<{ cases: EvalCase[] }>(
      "eval.validate_cases",
      { cases: cases as unknown as JsonValue[] },
    );
    return validated.cases;
  }

  parseJsonl(text: string): EvalCase[] {
    return this.client.invoke<{ cases: EvalCase[] }>("eval.parse_jsonl", { text }).cases;
  }

  formatScoreboard(suite: JsonObject): string {
    return this.client.invoke<{ scoreboard: string }>("eval.format_scoreboard", { suite }).scoreboard;
  }

  evaluateCase(request: EvalCase | JsonObject): JsonObject {
    return this.client.invoke("eval.case", request as JsonObject);
  }

  assertCase(request: JsonObject): JsonObject {
    return this.client.invoke("eval.assert", request);
  }

  aggregate(results: JsonValue[]): JsonObject {
    return this.client.invoke("eval.aggregate", { results });
  }

  buildArtifact(cases: EvalArtifactCase[]): JsonObject {
    return this.client.invoke("eval.suite", {
      cases: cases as unknown as JsonValue[],
    });
  }

  finalizeRun(
    cases: EvalCase[],
    captures: Array<{ id: string; observed: JsonObject }>,
    captureArtifact: boolean,
    captureInputs: boolean,
    handle?: string,
    runId?: string,
  ): JsonObject {
    if ((handle === undefined) !== (runId === undefined)) {
      throw new TypeError("handle and runId must be provided together");
    }
    return this.client.invoke("eval.suite", {
      cases: cases as unknown as JsonValue[], captures: captures as unknown as JsonValue[],
      capture_artifact: captureArtifact, capture_inputs: captureInputs,
      ...(handle === undefined || runId === undefined ? {} : { handle, run_id: runId }),
    });
  }

  prepareRun(
    cases: EvalCase[],
    options: {
      concurrency?: number;
      captureArtifact?: boolean;
      captureInputs?: boolean;
      handle?: string;
      runId?: string;
    } = {},
  ): JsonObject {
    return this.client.invoke("eval.run.prepare", {
      cases: cases as unknown as JsonValue[],
      ...(options.concurrency === undefined ? {} : { concurrency: options.concurrency }),
      ...(options.captureArtifact === undefined ? {} : { capture_artifact: options.captureArtifact }),
      ...(options.captureInputs === undefined ? {} : { capture_inputs: options.captureInputs }),
      ...(options.handle === undefined ? {} : { handle: options.handle }),
      ...(options.runId === undefined ? {} : { run_id: options.runId }),
    });
  }

  private prepareScheduledRun(
    cases: EvalCase[],
    options: { concurrency?: number; captureArtifact?: boolean; captureInputs?: boolean; handle?: string; runId?: string },
  ): JsonObject {
    return this.client.invoke("eval.run.prepare", {
      cases: cases as unknown as JsonValue[], scheduler: true,
      ...(options.concurrency === undefined ? {} : { concurrency: options.concurrency }),
      ...(options.captureArtifact === undefined ? {} : { capture_artifact: options.captureArtifact }),
      ...(options.captureInputs === undefined ? {} : { capture_inputs: options.captureInputs }),
      ...(options.handle === undefined ? {} : { handle: options.handle }),
      ...(options.runId === undefined ? {} : { run_id: options.runId }),
    });
  }

  private finishScheduledRun(runHandle: string, status: "completed" | "failed" | "cancelled" = "completed"): JsonObject {
    return this.client.invoke("eval.run.finish", { run_handle: runHandle, status });
  }

  recordRunCase(
    request: EvalCase,
    agentResult: JsonObject,
    durationMs: number,
  ): JsonObject {
    return this.client.invoke("eval.run.record_case", {
      case: request as unknown as JsonObject,
      agent_result: { ...agentResult, duration_ms: durationMs },
      duration_ms: durationMs,
    });
  }

  private recordRunCaseWithTimer(
    request: EvalCase,
    agentResult: JsonObject,
    timerHandle: string,
    runHandle?: string,
    assignmentId?: string,
  ): JsonObject {
    return this.client.invoke("eval.run.record_case", {
      case: request as unknown as JsonObject,
      agent_result: agentResult,
      timer_handle: timerHandle,
      ...(runHandle === undefined ? {} : { run_handle: runHandle }),
      ...(assignmentId === undefined ? {} : { assignment_id: assignmentId }),
    });
  }

  private startRunCaseTimer(): string {
    return this.client.invoke<{ timer_handle: string }>("eval.run.record_case", {
      start_timer: true,
    }).timer_handle;
  }

  finishRun(options: {
    status?: "completed" | "failed" | "cancelled";
    cases?: EvalCase[];
    captures?: Array<{ id: string; observed: JsonObject }>;
    captureArtifact?: boolean;
    captureInputs?: boolean;
    handle?: string;
    runId?: string;
  }): JsonObject {
    return this.client.invoke("eval.run.finish", {
      ...(options.status === undefined ? {} : { status: options.status }),
      ...(options.cases === undefined ? {} : { cases: options.cases as unknown as JsonValue[] }),
      ...(options.captures === undefined ? {} : { captures: options.captures as unknown as JsonValue[] }),
      ...(options.captureArtifact === undefined ? {} : { capture_artifact: options.captureArtifact }),
      ...(options.captureInputs === undefined ? {} : { capture_inputs: options.captureInputs }),
      ...(options.handle === undefined ? {} : { handle: options.handle }),
      ...(options.runId === undefined ? {} : { run_id: options.runId }),
    });
  }

  replayArtifact(artifact: JsonObject): JsonObject {
    return this.client.invoke<{ artifact: JsonObject }>("eval.replay_artifact", { artifact }).artifact;
  }

  replayCases(artifact: JsonObject): { artifact: JsonObject; replayable: boolean; cases: EvalCase[] } {
    return this.client.invoke("eval.replay_artifact", { artifact });
  }

  aggregateByTag(artifact: JsonValue): JsonObject {
    return this.client.invoke("eval.aggregate_by_tag", { artifact });
  }

  qualityGate(artifact: JsonValue, policy: JsonValue): JsonObject {
    return this.client.invoke("eval.quality_gate", { artifact, policy });
  }

  diff(beforeArtifact: JsonObject, afterArtifact: JsonObject): JsonObject {
    return this.client.invoke("eval.diff", {
      before_artifact_json: JSON.stringify(beforeArtifact),
      after_artifact_json: JSON.stringify(afterArtifact),
    });
  }

  saveRun(
    persistenceHandle: string,
    runId: string,
    artifact: JsonObject,
  ): JsonObject {
    this.client.invoke("eval.run.save", {
      handle: persistenceHandle,
      run_id: runId,
      artifact_json: JSON.stringify(artifact),
    });
    return artifact;
  }

  claimRun(persistenceHandle: string, runId: string): JsonObject {
    return this.client.invoke("eval.run.claim", {
      handle: persistenceHandle,
      run_id: runId,
    });
  }

  releaseRunClaim(persistenceHandle: string, runId: string): boolean {
    return this.client.invoke<{ released: boolean }>("eval.run.release", {
      handle: persistenceHandle,
      run_id: runId,
    }).released;
  }

  saveClaimedRun(
    persistenceHandle: string,
    runId: string,
    artifact: JsonObject,
  ): JsonObject {
    const saved = this.client.invoke<{ artifact_json: string }>(
      "eval.run.save_claimed",
      {
        handle: persistenceHandle,
        run_id: runId,
        artifact_json: JSON.stringify(artifact),
      },
    );
    return JSON.parse(saved.artifact_json) as JsonObject;
  }

  getRun(persistenceHandle: string, runId: string): JsonObject | undefined {
    const result = this.client.invoke<{ artifact_json?: string | null }>(
      "eval.run.get",
      {
        handle: persistenceHandle,
        run_id: runId,
      },
    );
    return result.artifact_json
      ? (JSON.parse(result.artifact_json) as JsonObject)
      : undefined;
  }

  listRuns(persistenceHandle: string, limit = 100): JsonObject[] {
    return this.client.invoke<{ runs: JsonObject[] }>("eval.run.list", {
      handle: persistenceHandle,
      limit,
    }).runs;
  }
}

/** Runs agent cases in the host runtime while delegating scoring and artifacts to Rust. */
export class AgentEvaluator {
  constructor(
    private readonly agent: Agent,
    private readonly evaluation: EvaluationClient,
  ) {}

  async runCase(
    request: EvalCase,
    signal?: AbortSignal,
  ): Promise<EvalCaseResult> {
    return (await this.runCaseCapture(request, signal)).result;
  }

  private async runCaseCapture(
    request: EvalCase,
    signal?: AbortSignal,
    scheduler?: { runHandle: string; assignmentId: string },
  ): Promise<{ result: EvalCaseResult; capture: { id: string; observed: JsonObject }; nextAssignment: JsonObject | null }> {
    const id = request.id ?? this.evaluation.caseId(request.input);
    const timerHandle = this.evaluation["startRunCaseTimer"]();
    let agentResult: AgentResult;
    try {
      agentResult = await this.agent.run(request.input, {}, signal);
    } catch (error) {
      if (signal?.aborted) {
        this.evaluation["recordRunCaseWithTimer"](
          { ...request, id }, { cancelled: true }, timerHandle,
          scheduler?.runHandle, scheduler?.assignmentId,
        );
        throw signal.reason ?? error;
      }
      const message = error instanceof Error ? error.message : String(error);
      const evaluated = this.evaluation["recordRunCaseWithTimer"](
        { ...request, id },
        { execution_error: message },
        timerHandle,
        scheduler?.runHandle, scheduler?.assignmentId,
      );
      return {
        result: evaluated.result as EvalCaseResult,
        capture: evaluated.capture as { id: string; observed: JsonObject },
        nextAssignment: (evaluated.next_assignment as JsonObject | null | undefined) ?? null,
      };
    }
    const evaluated = this.evaluation["recordRunCaseWithTimer"](
      { ...request, id },
      agentResult as unknown as JsonObject,
      timerHandle,
      scheduler?.runHandle, scheduler?.assignmentId,
    );
    return {
      result: evaluated.result as unknown as EvalCaseResult,
      capture: evaluated.capture as { id: string; observed: JsonObject },
      nextAssignment: (evaluated.next_assignment as JsonObject | null | undefined) ?? null,
    };
  }

  async runCases(
    requests: EvalCase[],
    options: {
      concurrency?: number;
      captureArtifact?: boolean;
      captureInputs?: boolean;
      persistenceHandle?: string;
      runId?: string;
      signal?: AbortSignal;
    } = {},
  ): Promise<JsonObject> {
    const prepared = this.evaluation["prepareScheduledRun"](requests, {
      ...(options.concurrency === undefined ? {} : { concurrency: options.concurrency }),
      ...(options.captureArtifact === undefined ? {} : { captureArtifact: options.captureArtifact }),
      ...(options.captureInputs === undefined ? {} : { captureInputs: options.captureInputs }),
      ...(options.persistenceHandle === undefined ? {} : { handle: options.persistenceHandle }),
      ...(options.runId === undefined ? {} : { runId: options.runId }),
    });
    const runHandle = prepared.run_handle as string;
    type Assignment = { assignment_id: string; case: EvalCase };
    const assignments = prepared.assignments as unknown as Assignment[];
    const workerController = new AbortController();
    const forwardAbort = (): void => workerController.abort(options.signal?.reason);
    if (options.signal?.aborted) forwardAbort();
    else options.signal?.addEventListener("abort", forwardAbort, { once: true });
    try {
      const worker = async (initial: { assignment_id: string; case: EvalCase }): Promise<void> => {
        let assignment: { assignment_id: string; case: EvalCase } | null = initial;
        while (assignment !== null) {
          const captured = await this.runCaseCapture(assignment.case, workerController.signal, {
            runHandle, assignmentId: assignment.assignment_id,
          });
          assignment = captured.nextAssignment === null
            ? null
            : captured.nextAssignment as unknown as Assignment;
        }
      };
      const workers = assignments.map(worker);
      try {
        await Promise.all(workers);
      } catch (error) {
        workerController.abort(error);
        // Drain all callbacks before closing the Rust run handle so a worker
        // cannot report against a terminal run.
        await Promise.allSettled(workers);
        throw error;
      }
      return (this.evaluation["finishScheduledRun"](runHandle).result ?? {}) as JsonObject;
    } catch (error) {
      try {
        this.evaluation["finishScheduledRun"](runHandle, options.signal?.aborted ? "cancelled" : "failed");
      } catch (terminalizationError) {
        if (error !== null && (typeof error === "object" || typeof error === "function")) {
          try {
            Object.defineProperty(error, "terminalizationError", {
              value: terminalizationError, configurable: true,
            });
          } catch {
            throw new AggregateError(
              [error, terminalizationError],
              "Evaluation failed and Rust could not terminalize the run",
            );
          }
        } else {
          throw new AggregateError(
            [error, terminalizationError],
            "Evaluation failed and Rust could not terminalize the run",
          );
        }
      }
      throw error;
    } finally {
      options.signal?.removeEventListener("abort", forwardAbort);
    }
  }

  async reexecuteArtifact(
    artifact: JsonObject,
    options: {
      concurrency?: number;
      persistenceHandle?: string;
      runId?: string;
    } = {},
  ): Promise<JsonObject> {
    const replay = this.evaluation.replayCases(artifact);
    if (!replay.replayable) throw new TypeError("re-execution requires an artifact created with input capture");
    const { artifact: validated, cases } = replay;
    return this.runCases(cases, {
      ...options,
      captureArtifact: true,
      captureInputs: true,
    });
  }

  async runJsonl(
    path: string,
    options: {
      concurrency?: number;
      captureArtifact?: boolean;
      captureInputs?: boolean;
      persistenceHandle?: string;
      runId?: string;
    } = {},
  ): Promise<JsonObject> {
    const contents = await readFile(path, "utf8");
    const cases = this.evaluation.parseJsonl(contents);
    return this.runCases(cases, options);
  }

  formatScoreboard(suite: JsonObject): string {
    return this.evaluation.formatScoreboard(suite);
  }
}

/** Pollable event bus backed by the shared Rust event runtime. */
export interface EventBusEvent {
  event_id: string;
  topic: string;
  source: string;
  payload: JsonValue;
  timestamp: number;
}

export interface EventDeliveryFailure {
  event_id: string;
  topic: string;
  handler: string;
  error_type: "CallbackError";
  timestamp: number;
}

export type EventBusHandler = (
  event: EventBusEvent,
) => void | Promise<void>;

interface EventBusCallbackRegistration {
  callbackId: string;
  handler: EventBusHandler;
}

export class EventBus {
  readonly handle: string;
  private closed = false;
  private readonly callbackRegistrations = new Map<string, EventBusCallbackRegistration>();
  private readonly callbackIdsByHandler = new WeakMap<EventBusHandler, string>();
  private nextCallbackId = 1;

  constructor(
    private readonly client: IshClient,
    topicGrammar?: "fnmatch" | "mqtt",
    diagnosticCapacity = 128,
  ) {
    this.handle = client.invoke<{ handle: string }>(
      "events.create",
      {
        ...(topicGrammar === undefined ? {} : { grammar: topicGrammar }),
        ...(diagnosticCapacity === 128 ? {} : { diagnostic_capacity: diagnosticCapacity }),
      },
    ).handle;
  }

  publish(topic: string, payload: JsonValue, source?: string): JsonObject {
    this.ensureOpen();
    const event = this.client.invoke<{ event: JsonObject }>("events.publish", {
      handle: this.handle,
      topic,
      payload,
      ...(source === undefined ? {} : { source }),
    }).event;
    this.deliverCallbacks([event as unknown as EventBusEvent]);
    return event;
  }

  publishBatch(
    events: { topic: string; payload: JsonValue }[],
    source?: string,
  ): JsonObject[] {
    this.ensureOpen();
    const published = this.client.invoke<{ events: JsonObject[] }>(
      "events.publish_batch",
      {
        handle: this.handle,
        events,
        ...(source === undefined ? {} : { source }),
      },
    ).events;
    this.deliverCallbacks(published as unknown as EventBusEvent[]);
    return published;
  }

  subscribe(pattern?: string): string;
  subscribe(pattern: string | undefined, handler: EventBusHandler): () => void;
  subscribe(
    pattern?: string,
    handler?: EventBusHandler,
  ): string | (() => void) {
    this.ensureOpen();
    if (handler === undefined) return this.client.invoke<{ subscription: string }>("events.subscribe", {
      handle: this.handle,
      ...(pattern === undefined ? {} : { pattern }),
    }).subscription;
    let callbackId = this.callbackIdsByHandler.get(handler);
    if (callbackId === undefined) {
      callbackId = `typescript-event-callback-${this.nextCallbackId++}`;
      this.callbackIdsByHandler.set(handler, callbackId);
    }
    const registrationId = this.client.invoke<{ registration_id: string }>(
      "events.callback.register",
      {
        handle: this.handle,
        callback_id: callbackId,
        ...(pattern === undefined ? {} : { pattern }),
      },
    ).registration_id;
    this.callbackRegistrations.set(registrationId, { callbackId, handler });
    return () => {
      if (!this.callbackRegistrations.delete(registrationId)) return;
      this.client.invoke("events.callback.unregister", {
        handle: this.handle,
        registration_id: registrationId,
      });
    };
  }

  get deliveryFailures(): readonly EventDeliveryFailure[] {
    return this.client.invoke<{ failures: EventDeliveryFailure[] }>("events.failures", { handle: this.handle }).failures;
  }

  clearDeliveryFailures(): void {
    this.client.invoke("events.clear_failures", { handle: this.handle });
  }

  /** Return Rust-owned EventBus agent tool schemas. */
  getTools(agentName?: string): JsonObject[] {
    this.ensureOpen();
    return this.client.invoke<{ tools: JsonObject[] }>("events.agent_tools", {
      ...(agentName === undefined ? {} : { agent_name: agentName }),
    }).tools;
  }

  /** Execute a Rust-defined EventBus agent tool action. */
  runTool(name: string, arguments_: JsonObject, agentName?: string): string {
    this.ensureOpen();
    return this.client.invoke<{ text: string }>("events.tool_action", {
      handle: this.handle, name, arguments: arguments_,
      ...(agentName === undefined ? {} : { agent_name: agentName }),
    }).text;
  }

  poll(
    subscription: string,
    limit?: number,
  ): { messages: string[]; lagged: number } {
    this.ensureOpen();
    return this.client.invoke("events.poll", {
      subscription,
      ...(limit === undefined ? {} : { limit }),
    });
  }

  history(): JsonObject[] {
    this.ensureOpen();
    return this.client.invoke<{ events: JsonObject[] }>("events.history", {
      handle: this.handle,
    }).events;
  }

  inbox(
    agent: string,
    unreadOnly?: boolean,
    sinceTimestamp?: number,
  ): JsonObject[] {
    this.ensureOpen();
    return this.client.invoke<{ events: JsonObject[] }>("events.inbox", {
      handle: this.handle,
      agent,
      ...(unreadOnly === undefined ? {} : { unread_only: unreadOnly }),
      ...(sinceTimestamp === undefined
        ? {}
        : { since_timestamp: sinceTimestamp }),
    }).events;
  }

  unsubscribe(subscription: string): boolean {
    this.ensureOpen();
    return this.client.invoke<{ unsubscribed: boolean }>("events.unsubscribe", {
      subscription,
    }).unsubscribed;
  }

  clearHistory(): void {
    this.ensureOpen();
    this.client.invoke("events.clear_history", { handle: this.handle });
  }

  close(): void {
    if (this.closed) return;
    this.callbackRegistrations.clear();
    this.client.invoke("handle.close", { handle: this.handle });
    this.closed = true;
  }

  private ensureOpen(): void {
    if (this.closed) throw new Error("EventBus is closed");
  }

  private deliverCallbacks(events: EventBusEvent[]): void {
    for (const rawEvent of events) {
      const payload = typeof rawEvent.payload === "string" ? (() => { try { return JSON.parse(rawEvent.payload as string) as JsonValue; } catch { return rawEvent.payload; } })() : rawEvent.payload;
      const event = { ...rawEvent, payload };
      const callbacks = this.client.invoke<{
        callbacks: Array<{ callback_id: string; handler_label: string }>;
      }>("events.callback.plan", { handle: this.handle, topic: event.topic }).callbacks;
      for (const callback of callbacks) {
        const registration = [...this.callbackRegistrations.values()].find(
          (entry) => entry.callbackId === callback.callback_id,
        );
        if (registration === undefined) continue;
        try {
          const pending = registration.handler(event);
          if (pending instanceof Promise) {
            pending.catch(() => this.recordDeliveryFailure(event, callback.handler_label));
          }
        } catch {
          this.recordDeliveryFailure(event, callback.handler_label);
        }
      }
    }
  }

  private recordDeliveryFailure(
    event: EventBusEvent,
    handlerLabel: string,
  ): void {
    this.client.invoke("events.callback.failure", {
      handle: this.handle,
      event_id: event.event_id,
      topic: event.topic,
      handler_label: handlerLabel,
    });
  }
}

/** SQLite-backed mailbox with Rust-managed leases and acknowledgements. */
export class DurableMailbox {
  readonly handle: string;
  private closed = false;

  constructor(
    private readonly client: IshClient,
    path: string,
    options: {
      maxQueueMessages?: number;
      maxQueueBytes?: number;
      maxMessageBytes?: number;
      maxTenantBacklogBytes?: number;
      tenantId?: string;
    } = {},
  ) {
    this.handle = client.invoke<{ handle: string }>(
      "events.durable_mailbox.open",
      {
        path,
        ...(options.maxQueueMessages === undefined
          ? {}
          : { max_queue_messages: options.maxQueueMessages }),
        ...(options.maxQueueBytes === undefined
          ? {}
          : { max_queue_bytes: options.maxQueueBytes }),
        ...(options.maxMessageBytes === undefined
          ? {}
          : { max_message_bytes: options.maxMessageBytes }),
        ...(options.maxTenantBacklogBytes === undefined
          ? {}
          : { max_tenant_backlog_bytes: options.maxTenantBacklogBytes }),
        ...(options.tenantId === undefined
          ? {}
          : { tenant_id: options.tenantId }),
      },
    ).handle;
  }

  send(topic: string, payload: JsonValue): number {
    this.ensureOpen();
    return this.client.invoke<{ sequence: number }>(
      "events.durable_mailbox.send",
      {
        handle: this.handle,
        topic,
        payload,
      },
    ).sequence;
  }

  pop(): JsonObject | null {
    this.ensureOpen();
    return this.client.invoke<{ message: JsonObject | null }>(
      "events.durable_mailbox.pop",
      { handle: this.handle },
    ).message;
  }

  claim(leaseSeconds?: number): JsonObject | null {
    this.ensureOpen();
    return this.client.invoke<{ claim: JsonObject | null }>(
      "events.durable_mailbox.claim",
      {
        handle: this.handle,
        ...(leaseSeconds === undefined ? {} : { lease_seconds: leaseSeconds }),
      },
    ).claim;
  }

  ack(sequence: number, leaseToken: string): boolean {
    this.ensureOpen();
    return this.client.invoke<{ acknowledged: boolean }>(
      "events.durable_mailbox.ack",
      {
        handle: this.handle,
        seq: sequence,
        lease_token: leaseToken,
      },
    ).acknowledged;
  }

  stats(): JsonObject {
    this.ensureOpen();
    return this.client.invoke("events.durable_mailbox.stats", {
      handle: this.handle,
    });
  }

  close(): void {
    if (this.closed) return;
    this.client.invoke("events.durable_mailbox.close", { handle: this.handle });
    this.closed = true;
  }

  private ensureOpen(): void {
    if (this.closed) throw new Error("DurableMailbox is closed");
  }
}

/** Bounded in-memory mailbox with Rust quota and overflow-policy enforcement. */
export class BoundedMailbox {
  readonly handle: string;
  private closed = false;

  constructor(
    private readonly client: IshClient,
    options: {
      maxQueueMessages?: number;
      maxQueueBytes?: number;
      maxMessageBytes?: number;
      maxTenantBacklogBytes?: number;
      overflowPolicy?: "DropOldest" | "DropNewest" | "Reject" | "Block";
      tenantId?: string;
    } = {},
  ) {
    this.handle = client.invoke<{ handle: string }>("events.mailbox.create", {
      ...(options.maxQueueMessages === undefined
        ? {}
        : { max_queue_messages: options.maxQueueMessages }),
      ...(options.maxQueueBytes === undefined
        ? {}
        : { max_queue_bytes: options.maxQueueBytes }),
      ...(options.maxMessageBytes === undefined
        ? {}
        : { max_message_bytes: options.maxMessageBytes }),
      ...(options.maxTenantBacklogBytes === undefined
        ? {}
        : { max_tenant_backlog_bytes: options.maxTenantBacklogBytes }),
      ...(options.overflowPolicy === undefined
        ? {}
        : { overflow_policy: options.overflowPolicy }),
      ...(options.tenantId === undefined
        ? {}
        : { tenant_id: options.tenantId }),
    }).handle;
  }

  send(
    topic: string,
    payload: JsonValue,
    messageClass?: string,
  ): number {
    this.ensureOpen();
    return this.client.invoke<{ sequence: number }>("events.mailbox.send", {
      handle: this.handle,
      topic,
      payload,
      ...(messageClass === undefined ? {} : { message_class: messageClass }),
    }).sequence;
  }
  pop(): JsonObject | null {
    this.ensureOpen();
    return this.client.invoke<{ message: JsonObject | null }>(
      "events.mailbox.pop",
      { handle: this.handle },
    ).message;
  }
  stats(): JsonObject {
    this.ensureOpen();
    return this.client.invoke("events.mailbox.stats", { handle: this.handle });
  }
  deliveryGaps(): JsonValue[] {
    this.ensureOpen();
    return this.client.invoke<{ delivery_gaps: JsonValue[] }>(
      "events.mailbox.delivery_gaps",
      { handle: this.handle },
    ).delivery_gaps;
  }
  staticTelemetryTags(
    messageClass: string,
    status: string,
  ): { event_class: string; status: string } {
    this.ensureOpen();
    return this.client.invoke<{
      tags: { event_class: string; status: string };
    }>("events.mailbox.telemetry_tags", {
      message_class: messageClass,
      status,
    }).tags;
  }
  close(): void {
    if (this.closed) return;
    this.client.invoke("handle.close", { handle: this.handle });
    this.closed = true;
  }
  private ensureOpen(): void {
    if (this.closed) throw new Error("BoundedMailbox is closed");
  }
}

/** Typed access to Rust-owned traces, spans, sessions, and workflow persistence. */
/** Host storage callbacks; Rust owns replay, claims and completion decisions. */
export interface WorkflowPersistenceAdapter {
  getStepResult(request: JsonObject): JsonObject | null | Promise<JsonObject | null>;
  claimWorkflowStep(request: JsonObject): boolean | Promise<boolean>;
  saveStepResult(request: JsonObject): void | Promise<void>;
}

export class PersistenceStore {
  readonly handle: string;
  private closed = false;
  awaitDurableAck(seq: number, timeoutMs?: number): void {
    this.ensureOpen();
    this.invoke("persistence.await_durable_ack", {
      handle: this.handle,
      seq,
      ...(timeoutMs === undefined ? {} : { timeout_ms: timeoutMs }),
    });
  }
  ringBufferStats(): {
    head: number;
    durable_seq: number;
    buffered: number;
    capacity: number;
  } {
    this.ensureOpen();
    return this.invoke("persistence.ring_buffer_stats", {
      handle: this.handle,
    });
  }

  constructor(
    private readonly client: IshClient,
    options: {
      path?: string;
      mode?: "Memory" | "DiskSync" | "Tiered";
      capacity?: number;
      overflowPolicy?: "Reject" | "ForceFlush" | "Block";
    } = {},
    registeredHandle?: string,
    private readonly connectorSyncCallback?: (requestJson: string) => string,
  ) {
    this.handle = registeredHandle ?? client.invoke<{ handle: string }>("persistence.create", {
      ...(options.path ? { path: options.path } : {}),
      ...(options.mode === undefined ? {} : { mode: options.mode }),
      ...(options.capacity === undefined ? {} : { capacity: options.capacity }),
      ...(options.overflowPolicy
        ? { overflow_policy: options.overflowPolicy }
        : {}),
    }).handle;
  }

  static fromConnector(client: IshClient, connector: StorageConnector, options: {
    mode?: "Memory" | "DiskSync" | "Tiered";
    capacity?: number;
    overflowPolicy?: "Reject" | "ForceFlush" | "Block";
  } = {}): PersistenceStore {
    const dispatch = (requestJson: string, allowAsync: boolean): string | Promise<string> => {
      const request = parseStorageJson(requestJson) as StorageJsonObject;
      const collection = String(request.collection ?? "");
      const key = String(request.key ?? "");
      const operation = String(request.op ?? "");
      const invoke = () => {
        switch (operation) {
          case "get": return connector.get(collection, key);
          case "put": return connector.put(collection, key, request.record as StorageJsonObject);
          case "put_if": return connector.putIf(collection, key, request.record as StorageJsonObject,
            storageInteger(request.expected_revision, "expected_revision"));
          case "query": return connector.query(collection, request.filters as StorageJsonObject,
            request.order_by == null ? undefined : String(request.order_by), Boolean(request.descending),
            storageInteger(request.limit, "limit"));
          case "delete": return connector.delete(collection, key);
          default: throw new Error(`Unknown storage connector operation '${operation}'`);
        }
      };
      const value = invoke();
      if (value && typeof (value as Promise<unknown>).then === "function") {
        if (!allowAsync) throw new Error("Promise-returning StorageConnector methods are supported only during async agent/workflow runs");
        return Promise.resolve(value).then((result) => stringifyStorageJson(result ?? null, true));
      }
      return stringifyStorageJson(value ?? null, true);
    };
    const syncCallback = (request: string) => dispatch(request, false) as string;
    const asyncCallback = async (request: string) => await dispatch(request, true) as string;
    const handle = loadNativeAgentAddon().createStorageConnector(JSON.stringify({
      ...(options.mode === undefined ? {} : { mode: options.mode }),
      ...(options.capacity === undefined ? {} : { capacity: options.capacity }),
      ...(options.overflowPolicy === undefined
        ? {}
        : { overflow_policy: options.overflowPolicy }),
    }), asyncCallback);
    const store = new PersistenceStore(client, {}, handle, syncCallback);
    registerStorageCallback(client, handle, syncCallback);
    return store;
  }

  /** Register the three workflow-storage callbacks for host callback steps. */
  static fromWorkflowAdapter(client: IshClient, adapter: WorkflowPersistenceAdapter): PersistenceStore {
    const dispatch = (requestJson: string, allowAsync: boolean): string | Promise<string> => {
      const request = JSON.parse(requestJson);
      let result: unknown;
      switch (request.method) {
        case "get_step_result": result = adapter.getStepResult(request.arguments); break;
        case "claim_workflow_step": result = adapter.claimWorkflowStep(request.arguments); break;
        case "save_step_result": result = adapter.saveStepResult(request.arguments); break;
        default: throw new Error(`Unknown workflow persistence callback '${request.method}'`);
      }
      if (result && typeof (result as Promise<unknown>).then === "function") {
        if (!allowAsync) throw new Error("Promise-returning workflow persistence callbacks require an async workflow run");
        return Promise.resolve(result).then(value => JSON.stringify(value ?? null));
      }
      return JSON.stringify(result ?? null);
    };
    const syncCallback = (request: string) => dispatch(request, false) as string;
    const handle = loadNativeAgentAddon().createStorageConnector(JSON.stringify({ workflow_adapter: true }),
      async (request: string) => await dispatch(request, true));
    const store = new PersistenceStore(client, {}, handle, syncCallback);
    registerStorageCallback(client, handle, syncCallback);
    return store;
  }

  startTrace(
    traceId: string,
    agentName = "agent",
    inputPrompt = "",
    startTime?: number,
  ): void {
    this.ensureOpen();
    this.invoke("persistence.trace.start", {
      handle: this.handle,
      trace_id: traceId,
      agent_name: agentName,
      input_prompt: inputPrompt,
      ...(startTime === undefined ? {} : { start_time: startTime }),
    });
  }
  finishTrace(traceId: string, status = "completed", endTime?: number): void {
    this.ensureOpen();
    this.invoke("persistence.trace.finish", {
      handle: this.handle,
      trace_id: traceId,
      status,
      ...(endTime === undefined ? {} : { end_time: endTime }),
    });
  }
  listTraces(limit: StorageInteger = 100): JsonObject[] {
    this.ensureOpen();
    return this.invoke<{ traces: JsonObject[] }>(
      "persistence.trace.list",
      { handle: this.handle, limit: storageInteger(limit, "limit")! },
    ).traces;
  }
  logSpan(span: {
    spanId: string;
    traceId: string;
    name: string;
    entityType: string;
    parentSpanId?: string;
    output?: JsonValue;
    durationMs?: number;
  }): void {
    this.ensureOpen();
    this.invoke("persistence.span.log", {
      handle: this.handle,
      span_id: span.spanId,
      trace_id: span.traceId,
      name: span.name,
      entity_type: span.entityType,
      ...(span.parentSpanId === undefined
        ? {}
        : { parent_span_id: span.parentSpanId }),
      ...(span.output === undefined ? {} : { output: span.output }),
      ...(span.durationMs === undefined
        ? {}
        : { duration_ms: span.durationMs }),
    });
  }
  listSpans(traceId: string): JsonObject[] {
    this.ensureOpen();
    return this.invoke<{ spans: JsonObject[] }>(
      "persistence.span.list",
      { handle: this.handle, trace_id: traceId },
    ).spans;
  }
  saveSessionMessage(
    sessionId: string,
    role: string,
    content?: string,
    options: {
      toolCalls?: JsonValue;
      toolCallId?: string;
      name?: string;
      createdAt?: number;
    } = {},
  ): void {
    this.ensureOpen();
    this.invoke("persistence.session.save_message", {
      handle: this.handle,
      session_id: sessionId,
      role,
      ...(content === undefined ? {} : { content }),
      ...(options.toolCalls === undefined
        ? {}
        : { tool_calls: options.toolCalls }),
      ...(options.toolCallId === undefined
        ? {}
        : { tool_call_id: options.toolCallId }),
      ...(options.name === undefined ? {} : { name: options.name }),
      ...(options.createdAt === undefined
        ? {}
        : { created_at: options.createdAt }),
    });
  }
  getSessionMessages(sessionId: string): JsonObject[] {
    this.ensureOpen();
    return this.invoke<{ messages: JsonObject[] }>(
      "persistence.session.get_messages",
      { handle: this.handle, session_id: sessionId },
    ).messages;
  }
  saveStep(step: {
    snapshotId?: string;
    workflowId: string;
    stepName: string;
    stepKey?: string;
    status?: string;
    input?: JsonValue;
    output?: JsonValue;
    error?: string;
    durationMs?: number;
  }): string {
    this.ensureOpen();
    return this.invoke<{ snapshot_id: string }>(
      "persistence.step.save",
      {
        handle: this.handle,
        ...(step.snapshotId ? { snapshot_id: step.snapshotId } : {}),
        workflow_id: step.workflowId,
        step_name: step.stepName,
        ...(step.stepKey === undefined ? {} : { step_key: step.stepKey }),
        ...(step.status === undefined ? {} : { status: step.status }),
        ...(step.input === undefined ? {} : { input: step.input }),
        ...(step.output === undefined ? {} : { output: step.output }),
        ...(step.error === undefined ? {} : { error: step.error }),
        ...(step.durationMs === undefined
          ? {}
          : { duration_ms: step.durationMs }),
      },
    ).snapshot_id;
  }
  getStep(snapshotId: string): JsonObject | undefined {
    this.ensureOpen();
    return (
      this.invoke<{ step: JsonObject | null }>("persistence.step.get", {
        handle: this.handle,
        snapshot_id: snapshotId,
      }).step ?? undefined
    );
  }
  getWorkflowSteps(workflowId: string): JsonObject[] {
    this.ensureOpen();
    return this.invoke<{ steps: JsonObject[] }>(
      "persistence.workflow.steps",
      { handle: this.handle, workflow_id: workflowId },
    ).steps;
  }
  listWorkflows(limit = 100): JsonObject[] {
    this.ensureOpen();
    return this.invoke<{ workflows: JsonObject[] }>(
      "persistence.workflow.list",
      { handle: this.handle, limit },
    ).workflows;
  }
  saveIntent(intent: SideEffectIntent): number {
    this.ensureOpen();
    return this.invoke<{ sequence: number }>("persistence.intent.save", {
      handle: this.handle,
      intent: intent as unknown as JsonObject,
    }).sequence;
  }
  claimIrreversibleIntent(intent: SideEffectIntent): {
    claimed: boolean;
    completed_result_json: string | null;
  } {
    this.ensureOpen();
    return this.invoke("persistence.intent.claim_irreversible", {
      handle: this.handle,
      intent: intent as unknown as JsonObject,
    });
  }
  getIntent(intentId: string): JsonObject | undefined {
    this.ensureOpen();
    return (
      this.invoke<{ intent: JsonObject | null }>(
        "persistence.intent.get",
        {
          handle: this.handle,
          intent_id: intentId,
        },
      ).intent ?? undefined
    );
  }
  getIntentByIdempotencyKey(idempotencyKey: string): JsonObject | undefined {
    this.ensureOpen();
    return (
      this.invoke<{ intent: JsonObject | null }>(
        "persistence.intent.get_by_key",
        {
          handle: this.handle,
          idempotency_key: idempotencyKey,
        },
      ).intent ?? undefined
    );
  }
  updateIntentStatus(
    intentId: string,
    status: SideEffectStatus,
    resultJson?: string,
    error?: string,
  ): number {
    this.ensureOpen();
    return this.invoke<{ sequence: number }>(
      "persistence.intent.update",
      {
        handle: this.handle,
        intent_id: intentId,
        status,
        ...(resultJson === undefined ? {} : { result_json: resultJson }),
        ...(error === undefined ? {} : { error }),
      },
    ).sequence;
  }
  saveSnapshot(
    snapshotId: string,
    payload: JsonValue,
    updatedAt?: number,
  ): void {
    this.ensureOpen();
    this.invoke("persistence.snapshot.save", {
      handle: this.handle,
      snapshot_id: snapshotId,
      payload,
      ...(updatedAt === undefined ? {} : { updated_at: updatedAt }),
    });
  }
  getSnapshot(snapshotId: string): {
    payload: JsonValue | null;
    revision: number | null;
  } {
    this.ensureOpen();
    return this.invoke("persistence.snapshot.get", {
      handle: this.handle,
      snapshot_id: snapshotId,
    });
  }
  saveSnapshotClaimed(
    snapshotId: string,
    expectedRevision: number,
    claimToken: string,
    payload: JsonValue,
    updatedAt?: number,
  ): { saved: boolean; revision: number | null } {
    this.ensureOpen();
    return this.invoke("persistence.snapshot.save_claimed", {
      handle: this.handle,
      snapshot_id: snapshotId,
      expected_revision: expectedRevision,
      claim_token: claimToken,
      payload,
      ...(updatedAt === undefined ? {} : { updated_at: updatedAt }),
    });
  }
  claimResume(
    snapshotId: string,
    expectedRevision: number,
    claimToken: string,
  ): boolean {
    this.ensureOpen();
    return this.invoke<{ claimed: boolean }>(
      "persistence.snapshot.claim_resume",
      {
        handle: this.handle,
        snapshot_id: snapshotId,
        expected_revision: expectedRevision,
        claim_token: claimToken,
      },
    ).claimed;
  }
  finishResume(
    snapshotId: string,
    claimToken: string,
    status: "completed" | "uncertain",
  ): boolean {
    this.ensureOpen();
    return this.invoke<{ finished: boolean }>(
      "persistence.snapshot.finish_resume",
      {
        handle: this.handle,
        snapshot_id: snapshotId,
        claim_token: claimToken,
        status,
      },
    ).finished;
  }
  getResumeClaim(snapshotId: string): JsonObject | undefined {
    this.ensureOpen();
    return (
      this.invoke<{ claim: JsonObject | null }>(
        "persistence.snapshot.get_resume_claim",
        {
          handle: this.handle,
          snapshot_id: snapshotId,
        },
      ).claim ?? undefined
    );
  }
  reconcileResume(
    snapshotId: string,
    resolution: "retry" | "completed",
    processStopped: boolean,
    safeToRetry = false,
  ): boolean {
    this.ensureOpen();
    return this.invoke<{ reconciled: boolean }>(
      "persistence.snapshot.reconcile_resume",
      {
        handle: this.handle,
        snapshot_id: snapshotId,
        resolution,
        process_stopped: processStopped,
        safe_to_retry: safeToRetry,
      },
    ).reconciled;
  }
  setDiagnosticCapacity(capacity: number): void {
    this.ensureOpen();
    this.invoke("persistence.telemetry", { handle: this.handle, action: "configure", diagnostic_capacity: capacity });
  }
  diagnostics(): JsonObject[] {
    this.ensureOpen();
    return this.invoke<{ diagnostics: JsonObject[] }>("persistence.telemetry", { handle: this.handle, action: "diagnostics" }).diagnostics;
  }
  clearDiagnostics(): void {
    this.ensureOpen();
    this.invoke("persistence.telemetry", { handle: this.handle, action: "clear_diagnostics" });
  }
  recordDiagnostic(operation: string, errorType: string, message: string, timestamp?: number): void {
    this.ensureOpen();
    this.invoke("persistence.telemetry", { handle: this.handle, action: "record_diagnostic", operation, error_type: errorType, message, ...(timestamp === undefined ? {} : { timestamp }) });
  }
  recordCommitLatency(elapsedMs: number): void {
    this.ensureOpen();
    this.invoke("persistence.telemetry", { handle: this.handle, action: "record_latency", elapsed_ms: elapsedMs });
  }
  getCommitLatencyPercentiles(): { count: number; p50: number; p95: number; p99: number } {
    this.ensureOpen();
    return this.invoke("persistence.telemetry", { handle: this.handle, action: "latency_percentiles" });
  }
  flush(): void {
    this.ensureOpen();
    this.invoke("persistence.flush", { handle: this.handle });
  }
  close(): void {
    if (this.closed) return;
    this.invoke("handle.close", { handle: this.handle });
    unregisterStorageCallback(this.client, this.handle);
    this.closed = true;
  }
  private invoke<T = JsonValue>(operation: string, payload: StorageJsonObject): T {
    if (this.connectorSyncCallback) {
      return this.client.invokeWithStorageCallback<T>(operation, payload, this.handle, this.connectorSyncCallback);
    }
    return this.client.invoke<T>(operation, payload);
  }
  private ensureOpen(): void {
    if (this.closed) throw new Error("PersistenceStore is closed");
  }
}

export type WorkflowCondition = JsonObject;
export interface WorkflowBranch { when: WorkflowCondition; to: string }

/** Constructors for the predicates evaluated by the shared Rust graph engine. */
export const workflowCondition = {
  eq: (path: string, value: JsonValue): WorkflowCondition => ({ op: "eq", path, value }),
  ne: (path: string, value: JsonValue): WorkflowCondition => ({ op: "ne", path, value }),
  gt: (path: string, value: JsonValue): WorkflowCondition => ({ op: "gt", path, value }),
  gte: (path: string, value: JsonValue): WorkflowCondition => ({ op: "gte", path, value }),
  lt: (path: string, value: JsonValue): WorkflowCondition => ({ op: "lt", path, value }),
  lte: (path: string, value: JsonValue): WorkflowCondition => ({ op: "lte", path, value }),
  contains: (path: string, value: JsonValue): WorkflowCondition => ({ op: "contains", path, value }),
  in: (path: string, values: JsonValue): WorkflowCondition => ({ op: "in", path, value: values }),
  notIn: (path: string, values: JsonValue): WorkflowCondition => ({ op: "not_in", path, value: values }),
  startsWith: (path: string, value: JsonValue): WorkflowCondition => ({ op: "starts_with", path, value }),
  exists: (path: string): WorkflowCondition => ({ op: "exists", path }),
  isEmpty: (path: string): WorkflowCondition => ({ op: "is_empty", path }),
  all: (...conditions: WorkflowCondition[]): WorkflowCondition => ({ all: conditions as unknown as JsonValue }),
  any: (...conditions: WorkflowCondition[]): WorkflowCondition => ({ any: conditions as unknown as JsonValue }),
  not: (condition: WorkflowCondition): WorkflowCondition => ({ not: condition as unknown as JsonValue }),
};

export type SideEffectStatus =
  | "PendingIntent"
  | "CommittedIntent"
  | "Executed"
  | "Completed"
  | "Failed"
  | "ManualReconciliationRequired";
export interface SideEffectIntent extends JsonObject {
  intent_id: string;
  step_id: string;
  idempotency_key: string;
  tool_name: string;
  arguments_json: string;
  capability_tier: SideEffectCapabilityTier;
  status: SideEffectStatus;
  created_at: number;
  updated_at: number;
  result_json?: string | null;
  error_message?: string | null;
}

/** Inspect and explicitly reconcile durable checkpoints using shared Rust storage. */
export class RunnerCheckpointStore {
  readonly handle: string;
  private closed = false;

  constructor(
    private readonly client: IshClient,
    databasePath: string,
  ) {
    if (!databasePath.trim()) throw new TypeError("databasePath is required");
    this.handle = client.invoke<{ handle: string }>("persistence.create", {
      path: databasePath,
      mode: "DiskSync",
    }).handle;
  }

  get(runId: string): JsonObject | undefined {
    this.ensureOpen();
    return (
      this.client.invoke<{ checkpoint: JsonObject | null }>(
        "runner.checkpoint.get",
        {
          handle: this.handle,
          run_id: runId,
        },
      ).checkpoint ?? undefined
    );
  }

  reconcile(
    runId: string,
    expectedRevision: number,
    sequence: number,
    state: JsonObject,
  ): JsonObject {
    this.ensureOpen();
    return this.client.invoke<{ checkpoint: JsonObject }>(
      "runner.checkpoint.reconcile",
      {
        handle: this.handle,
        run_id: runId,
        expected_revision: expectedRevision,
        sequence,
        state,
      },
    ).checkpoint;
  }

  flush(): void {
    this.ensureOpen();
    this.client.invoke("persistence.flush", { handle: this.handle });
  }

  close(): void {
    if (this.closed) return;
    this.client.invoke("handle.close", { handle: this.handle });
    this.closed = true;
  }

  private ensureOpen(): void {
    if (this.closed) throw new Error("RunnerCheckpointStore is closed");
  }
}

export interface WasiResult {
  exit_code: number;
  timed_out: boolean;
  output_truncated: boolean;
  stdout: Uint8Array;
  stderr: Uint8Array;
}

export interface ProcessExecution {
  stdout: string;
  stderr: string;
  exit_code: number | null;
  timed_out: boolean;
  isolation_backend?: string;
}

export interface HttpRequestValidation extends JsonObject {
  allowed: boolean;
  status: number;
  error?: string;
}

export interface HttpRoutePlan extends JsonObject {
  action:
    | "health"
    | "run"
    | "stream"
    | "events"
    | "approval_lookup"
    | "approval_resume"
    | "not_found";
  prompt?: string;
  ndjson?: boolean;
  topic?: string;
  snapshot_id?: string;
  approved?: boolean;
  feedback?: JsonValue;
  path?: string;
}

/** Rust-owned bind-address and HTTP request security policy. */
export class HttpServerPolicy {
  constructor(private readonly client: IshClient) {}

  validateBind(
    host?: string,
    hasAuthToken?: boolean,
  ): { request_timeout_seconds: number; max_body_bytes: number } {
    return this.client.invoke("server.validate_bind", {
      ...(host === undefined ? {} : { host }),
      ...(hasAuthToken === undefined ? {} : { has_auth_token: hasAuthToken }),
    });
  }

  validateRequest(
    authorization?: string,
    authToken?: string | null,
    contentLength?: number,
    maxBodyBytes?: number,
    transferEncoding?: string,
    hasContentLength?: boolean,
  ): HttpRequestValidation {
    return this.client.invoke<HttpRequestValidation>(
      "server.validate_request",
      {
        ...(authorization === undefined ? {} : { authorization }),
        ...(authToken === undefined ? {} : { auth_token: authToken }),
        ...(contentLength === undefined ? {} : { content_length: contentLength }),
        ...(maxBodyBytes === undefined ? {} : { max_body_bytes: maxBodyBytes }),
        ...(transferEncoding === undefined ? {} : { transfer_encoding: transferEncoding }),
        ...(hasContentLength === undefined ? {} : { has_content_length: hasContentLength }),
      },
    );
  }

  planRoute(
    method: string,
    target: string,
    body = "",
    accept = "",
  ): HttpRoutePlan {
    return this.client.invoke<HttpRoutePlan>("server.route", {
      method,
      target,
      body,
      accept,
    });
  }
}

/** Host callbacks consumed by the Rust-routed agent HTTP server adapter. */
export interface HttpAgentAdapter {
  name: string;
  run(prompt: string): JsonValue | Promise<JsonValue>;
  stream?(prompt: string, signal: AbortSignal): AsyncIterable<JsonValue>;
  events?(topic: string, signal: AbortSignal): AsyncIterable<JsonObject>;
  lookupApproval?(snapshotId: string): JsonValue | Promise<JsonValue>;
  resume?(
    snapshotId: string,
    approved: boolean,
    feedback: JsonValue | null,
  ): JsonValue | Promise<JsonValue>;
  onApprovalRequired?(error: ApprovalRequiredError): void | Promise<void>;
}

export interface HttpServerOptions {
  host?: string;
  port?: number;
  authToken?: string;
  maxBodyBytes?: number;
  requestTimeoutMs?: number;
  webhookUrl?: string;
  publicBaseUrl?: string;
  webhookTimeoutMs?: number;
}

/** Node HTTP transport adapter. Rust owns bind/auth/body policy and route planning. */
export class AgentHttpServer {
  private readonly policy: HttpServerPolicy;
  private readonly server: Server;
  private readonly host: string;
  private readonly port: number;
  private readonly authToken: string | null;
  private readonly maxBodyBytes: number;
  private readonly requestTimeoutMs: number;
  private readonly webhookUrl: string | null;
  private readonly publicBaseUrl: string | null;
  private readonly webhookTimeoutMs: number | undefined;
  private readonly activeStreams = new Set<AbortController>();

  constructor(
    private readonly client: IshClient,
    private readonly agent: HttpAgentAdapter,
    options: HttpServerOptions = {},
  ) {
    this.policy = new HttpServerPolicy(client);
    this.host = options.host ?? "127.0.0.1";
    this.port = options.port ?? 8000;
    this.authToken = options.authToken ?? null;
    this.webhookUrl = options.webhookUrl ?? null;
    this.publicBaseUrl = options.publicBaseUrl || null;
    this.webhookTimeoutMs = options.webhookTimeoutMs;
    const bindPlan = this.client.invoke<{ request_timeout_seconds: number; max_body_bytes: number }>("server.validate_bind", {
      host: this.host,
      has_auth_token: this.authToken !== null,
      request_timeout_seconds: options.requestTimeoutMs === undefined ? null : options.requestTimeoutMs / 1000,
    });
    this.maxBodyBytes = options.maxBodyBytes ?? bindPlan.max_body_bytes;
    this.requestTimeoutMs = bindPlan.request_timeout_seconds * 1000;
    this.server = createServer((request, response) => {
      void this.handle(request, response).catch((error: unknown) => {
        if (!response.headersSent)
          this.sendJson(response, 500, { error: errorMessage(error) });
        else response.destroy(error instanceof Error ? error : undefined);
      });
    });
    this.server.requestTimeout = this.requestTimeoutMs;
  }

  async listen(): Promise<{ host: string; port: number }> {
    await new Promise<void>((resolve, reject) => {
      const onError = (error: Error) => {
        this.server.off("listening", onListening);
        reject(error);
      };
      const onListening = () => {
        this.server.off("error", onError);
        resolve();
      };
      this.server.once("error", onError);
      this.server.once("listening", onListening);
      this.server.listen(this.port, this.host);
    });
    const address = this.server.address();
    if (!address || typeof address === "string")
      throw new Error("HTTP server did not bind a TCP address");
    return { host: this.host, port: address.port };
  }

  async close(): Promise<void> {
    if (!this.server.listening) return;
    for (const stream of this.activeStreams)
      stream.abort(new Error("HTTP server is closing"));
    await new Promise<void>((resolve, reject) =>
      this.server.close((error) => (error ? reject(error) : resolve())),
    );
  }

  private streamController(response: ServerResponse): AbortController {
    const controller = new AbortController();
    this.activeStreams.add(controller);
    response.on("close", () => {
      controller.abort();
      this.activeStreams.delete(controller);
    });
    return controller;
  }

  private async handle(
    request: IncomingMessage,
    response: ServerResponse,
  ): Promise<void> {
    const contentLengthHeader = request.headers["content-length"];
    const contentLength =
      contentLengthHeader === undefined ? 0 : Number(contentLengthHeader);
    if (!Number.isSafeInteger(contentLength) || contentLength < 0) {
      this.sendJson(response, 400, { error: "Invalid Content-Length" });
      request.destroy();
      return;
    }
    const transferEncoding = request.headers["transfer-encoding"] ?? "";
    const hasContentLength = contentLengthHeader !== undefined;
    const validation = this.policy.validateRequest(
      request.headers.authorization ?? "",
      this.authToken,
      contentLength,
      this.maxBodyBytes,
      transferEncoding,
      hasContentLength,
    );
    if (!validation.allowed) {
      this.sendJson(response, validation.status, {
        error: validation.error ?? "Request rejected",
      });
      request.destroy();
      return;
    }
    const chunks: Buffer[] = [];
    let bytes = 0;
    let timeout: ReturnType<typeof setTimeout> | undefined;
    try {
      await Promise.race([
        (async () => {
          for await (const chunk of request) {
            const data = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk);
            bytes += data.length;
            if (bytes > this.maxBodyBytes)
              throw new RangeError("Request body too large");
            chunks.push(data);
          }
        })(),
        new Promise<never>((_, reject) => {
          timeout = setTimeout(
            () => reject(new Error("ISH_HTTP_REQUEST_TIMEOUT")),
            this.requestTimeoutMs,
          );
        }),
      ]);
    } catch (error) {
      if (
        error instanceof RangeError &&
        error.message === "Request body too large"
      ) {
        this.sendJson(response, 413, { error: "Request body too large" });
        request.resume();
        response.once("finish", () => request.socket?.destroy());
      } else if (
        error instanceof Error &&
        error.message === "ISH_HTTP_REQUEST_TIMEOUT"
      ) {
        this.sendJson(response, 408, { error: "Request timed out" });
        request.resume();
        response.once("finish", () => request.socket?.destroy());
      } else {
        throw error;
      }
      return;
    } finally {
      if (timeout !== undefined) clearTimeout(timeout);
    }
    const body = Buffer.concat(chunks).toString("utf8");
    const route = this.policy.planRoute(
      request.method ?? "GET",
      request.url ?? "/",
      body,
      request.headers.accept ?? "",
    );
    switch (route.action) {
      case "health":
        this.sendJson(response, 200, { status: "ok" });
        return;
      case "run":
        try {
          this.sendJson(
            response,
            200,
            await this.agent.run(route.prompt ?? ""),
          );
        } catch (error) {
          if (error instanceof ApprovalRequiredError) {
            await this.agent.onApprovalRequired?.(error);
            const publicBase = this.publicBaseUrl === null ? {} : { public_base_url: this.publicBaseUrl };
            const approvalPlan = this.client.invoke<{
              status: number;
              data: JsonValue;
            }>("server.response_plan", {
              outcome: "approval_required",
              snapshot_id: error.snapshotId ?? "",
              reason: error.reason,
              action: error.action,
              ...publicBase,
            });
            if (this.webhookUrl) {
              try {
                this.client.invoke("server.notify_webhook", {
                  url: this.webhookUrl, host: this.host, port: response.socket?.localPort ?? this.port,
                  ...publicBase,
                  snapshot_id: error.snapshotId ?? "", reason: error.reason,
                  action: error.action,
                  timeout_seconds: this.webhookTimeoutMs === undefined ? null : this.webhookTimeoutMs / 1000,
                });
              } catch { /* best-effort callback */ }
            }
            this.sendJson(response, approvalPlan.status, approvalPlan.data);
          } else this.sendJson(response, 500, { error: errorMessage(error) });
        }
        return;
      case "stream":
        await this.streamResponse(
          response,
          route.prompt ?? "",
          route.ndjson ?? false,
        );
        return;
      case "events":
        await this.eventResponse(response, route.topic ?? "*");
        return;
      case "approval_lookup":
        if (!this.agent.lookupApproval) {
          this.sendJson(response, 501, {
            error: "Approval lookup is not configured",
          });
          return;
        }
        try {
          this.sendJson(
            response,
            200,
            await this.agent.lookupApproval(route.snapshot_id ?? ""),
          );
        } catch (error) {
          this.sendJson(response, 404, { error: errorMessage(error) });
        }
        return;
      case "approval_resume":
        if (!this.agent.resume) {
          this.sendJson(response, 501, {
            error: "Approval resume is not configured",
          });
          return;
        }
        try {
          this.sendJson(
            response,
            200,
            await this.agent.resume(
              route.snapshot_id ?? "",
              route.approved ?? true,
              route.feedback ?? null,
            ),
          );
        } catch (error) {
          this.sendJson(response, 500, { error: errorMessage(error) });
        }
        return;
      default:
        this.sendJson(response, 404, { path: route.path ?? request.url ?? "/" });
    }
  }

  private async streamResponse(
    response: ServerResponse,
    prompt: string,
    ndjson: boolean,
  ): Promise<void> {
    if (!this.agent.stream) {
      this.sendJson(response, 501, {
        error: "Agent streaming is not configured",
      });
      return;
    }
    const abort = this.streamController(response);
    const plan = this.client.invoke<{
      status: number; content_type: string; cache_control: string; connection: string;
    }>("server.stream_plan", { format: ndjson ? "ndjson" : "sse" });
    response.writeHead(plan.status, {
      "Content-Type": plan.content_type,
      "Cache-Control": plan.cache_control,
      Connection: plan.connection,
    });
    try {
      for await (const event of this.agent.stream(prompt, abort.signal)) {
        const frame = this.client.invoke<{ record: string }>("server.stream_record", {
          format: ndjson ? "ndjson" : "sse",
          event_source: ndjson ? null : "agent",
          data: event,
        }).record;
        response.write(frame);
      }
      response.end();
    } catch (error) {
      if (!abort.signal.aborted)
        response.write(
          this.client.invoke<{ record: string }>("server.stream_record", {
            format: ndjson ? "ndjson" : "sse",
            event_source: "error",
            data: { error: errorMessage(error) },
          }).record,
        );
      response.end();
    } finally {
      this.activeStreams.delete(abort);
    }
  }

  private async eventResponse(
    response: ServerResponse,
    topic: string,
  ): Promise<void> {
    if (!this.agent.events) {
      this.sendJson(response, 501, {
        error: "Agent event stream is not configured",
      });
      return;
    }
    const abort = this.streamController(response);
    const plan = this.client.invoke<{
      status: number; content_type: string; cache_control: string; connection: string;
    }>("server.stream_plan", { format: "sse" });
    response.writeHead(plan.status, {
      "Content-Type": plan.content_type,
      "Cache-Control": plan.cache_control,
      Connection: plan.connection,
    });
    try {
      for await (const event of this.agent.events(topic, abort.signal)) {
        response.write(this.client.invoke<{ record: string }>("server.stream_record", {
          format: "sse",
          event_source: "bus",
          data: event,
        }).record);
      }
    } catch {
      /* A disconnected event-stream client ends its subscription. */
    } finally {
      this.activeStreams.delete(abort);
      if (!response.destroyed) response.end();
    }
  }

  private sendJson(
    response: ServerResponse,
    status: number,
    value: unknown,
  ): void {
    const normalized =
      value === undefined
        ? null
        : (JSON.parse(JSON.stringify(value)) as JsonValue);
    const plan = this.client.invoke<{
      status: number;
      body: string;
      content_type: string;
      connection: string;
    }>("server.response_plan", { status, data: normalized });
    const body = plan.body;
    response.writeHead(plan.status, {
      "Content-Type": plan.content_type,
      "Content-Length": Buffer.byteLength(body),
      Connection: plan.connection,
    });
    response.end(body);
  }
}

/** Rust-backed filesystem sandbox, capability assessment, and WASI execution. */
export class Sandbox {
  readonly handle: string;
  readonly kernelIsolationBackend: string | null;
  private closed = false;

  constructor(
    private readonly client: IshClient,
    rootDir?: string,
  ) {
    const created = client.invoke<{
      handle: string;
      kernel_isolation_backend?: string | null;
    }>("sandbox.create", {
      ...(rootDir === undefined ? {} : { root_dir: rootDir }),
    });
    this.handle = created.handle;
    this.kernelIsolationBackend = created.kernel_isolation_backend ?? null;
  }

  readFile(path: string, offset?: number, limit?: number): string {
    this.ensureOpen();
    return this.client.invoke<{ output: string }>("sandbox.read_file", {
      handle: this.handle,
      path,
      ...(offset === undefined ? {} : { offset }),
      ...(limit === undefined ? {} : { limit }),
    }).output;
  }
  evaluateExpression(code: string): string {
    this.ensureOpen();
    return this.client.invoke<{ output: string }>("sandbox.eval_expression", { code }).output;
  }
  processOptions(options: JsonObject = {}): JsonObject {
    this.ensureOpen();
    return this.client.invoke("sandbox.process.options", options);
  }
  formatProcessOutput(options: JsonObject): string {
    this.ensureOpen();
    return this.client.invoke<{ text: string }>("sandbox.process.format", options).text;
  }
  writeFile(path: string, content: string): string {
    this.ensureOpen();
    return this.client.invoke<{ output: string }>("sandbox.write_file", {
      handle: this.handle,
      path,
      content,
    }).output;
  }
  editFile(path: string, target: string, replacement: string): string {
    this.ensureOpen();
    return this.client.invoke<{ output: string }>("sandbox.edit_file", {
      handle: this.handle,
      path,
      target,
      replacement,
    }).output;
  }
  delete(path: string, recursive?: boolean): string {
    this.ensureOpen();
    return this.client.invoke<{ output: string }>("sandbox.delete", {
      handle: this.handle,
      path,
      ...(recursive === undefined ? {} : { recursive }),
    }).output;
  }
  list(path?: string): string {
    this.ensureOpen();
    return this.client.invoke<{ output: string }>("sandbox.ls", {
      handle: this.handle,
      ...(path === undefined ? {} : { path }),
    }).output;
  }
  glob(pattern?: string, path?: string): string {
    this.ensureOpen();
    return this.client.invoke<{ output: string }>("sandbox.glob", {
      handle: this.handle,
      ...(pattern === undefined ? {} : { pattern }),
      ...(path === undefined ? {} : { path }),
    }).output;
  }
  grep(query: string, path?: string, caseSensitive?: boolean): string {
    this.ensureOpen();
    return this.client.invoke<{ output: string }>("sandbox.grep", {
      handle: this.handle,
      query,
      ...(path === undefined ? {} : { path }),
      ...(caseSensitive === undefined ? {} : { case_sensitive: caseSensitive }),
    }).output;
  }
  /** Rust-generated portable agent tool descriptors for this sandbox. */
  agentTools(): ToolDefinition[] {
    this.ensureOpen();
    const tools = this.client.invoke<{ tools: ToolDefinition[] }>(
      "sandbox.tools",
      {},
    ).tools;
    return bindRustOperationTools(
      this.client,
      tools.map((tool) => ({
        ...tool,
        base_payload: { ...(tool.base_payload ?? {}), handle: this.handle },
      })),
    );
  }
  executeProcess(
    command: string,
    options: {
      timeoutMs?: number;
      cpuTimeSeconds?: number;
      memoryBytes?: number;
    } = {},
  ): ProcessExecution {
    this.ensureOpen();
    return this.client.invoke<ProcessExecution>("sandbox.process.execute", {
      handle: this.handle,
      command,
      ...(options.timeoutMs === undefined ? {} : { timeout_ms: options.timeoutMs }),
      ...(options.cpuTimeSeconds === undefined
        ? {}
        : { cpu_time_seconds: options.cpuTimeSeconds }),
      ...(options.memoryBytes === undefined
        ? {}
        : { memory_bytes: options.memoryBytes }),
    });
  }
  executeProcessSandbox(
    command: string,
    options: {
      timeoutMs?: number;
      cpuTimeSeconds?: number;
      memoryBytes?: number;
    } = {},
  ): ProcessExecution {
    this.ensureOpen();
    return this.client.invoke<ProcessExecution>("sandbox.process.execute", {
      handle: this.handle,
      command,
      ...(options.timeoutMs === undefined ? {} : { timeout_ms: options.timeoutMs }),
      process_sandbox: true,
      ...(options.cpuTimeSeconds === undefined || options.cpuTimeSeconds === 0
        ? {}
        : { cpu_time_seconds: options.cpuTimeSeconds }),
      ...(options.memoryBytes === undefined || options.memoryBytes === 0
        ? {}
        : { memory_bytes: options.memoryBytes }),
      ...(options.cpuTimeSeconds === 0 ? { disable_cpu_limit: true } : {}),
      ...(options.memoryBytes === 0 ? { disable_memory_limit: true } : {}),
    });
  }
  executeKernelProcess(
    command: string,
    options: {
      timeoutMs?: number;
      cpuTimeSeconds?: number;
      memoryBytes?: number;
      network?: boolean;
      processSandbox?: boolean;
    } = {},
  ): ProcessExecution {
    this.ensureOpen();
    return this.client.invoke<ProcessExecution>("sandbox.process.execute", {
      handle: this.handle,
      command,
      ...(options.timeoutMs === undefined ? {} : { timeout_ms: options.timeoutMs }),
      kernel_isolation: true,
      network: options.network ?? true,
      process_sandbox: options.processSandbox ?? false,
      ...(options.cpuTimeSeconds === undefined
        ? {}
        : { cpu_time_seconds: options.cpuTimeSeconds }),
      ...(options.memoryBytes === undefined
        ? {}
        : { memory_bytes: options.memoryBytes }),
    });
  }
  assessProfile(profile: JsonValue, capabilities: JsonValue): JsonObject {
    this.ensureOpen();
    return this.client.invoke("sandbox.assess", { profile, capabilities });
  }
  runWasiModule(
    module: Uint8Array,
    options: {
      profile?: JsonValue;
      args?: string[];
      env?: Record<string, string>;
      stdin?: Uint8Array;
      fuelLimit?: number;
    } = {},
  ): WasiResult {
    this.ensureOpen();
    const result = this.client.invoke<{
      exit_code: number;
      timed_out: boolean;
      output_truncated: boolean;
      stdout_b64: string;
      stderr_b64: string;
    }>("sandbox.wasm.execute", {
      ...(options.profile == null ? {} : { profile: options.profile }),
      module_b64: Buffer.from(module).toString("base64"),
      args: options.args ?? [],
      env: options.env ?? {},
      stdin_b64: Buffer.from(options.stdin ?? new Uint8Array()).toString(
        "base64",
      ),
      ...(options.fuelLimit === undefined
        ? {}
        : { fuel_limit: options.fuelLimit }),
    });
    return {
      exit_code: result.exit_code,
      timed_out: result.timed_out,
      output_truncated: result.output_truncated,
      stdout: Buffer.from(result.stdout_b64, "base64"),
      stderr: Buffer.from(result.stderr_b64, "base64"),
    };
  }
  close(): void {
    if (this.closed) return;
    this.client.invoke("handle.close", { handle: this.handle });
    this.closed = true;
  }
  private ensureOpen(): void {
    if (this.closed) throw new Error("Sandbox is closed");
  }
}

/** Typed wrapper for Rust's provider-neutral decision operation. */
export class DecisionsClient {
  constructor(private readonly client: IshClient) {}
  decide(request: JsonObject): JsonObject { return this.client.invoke("model.decide", request); }
}

/** Executes a remote ISH endpoint through the shared Rust HTTP client. */
export class RemoteAgent {
  constructor(private readonly client: IshClient, readonly url: string, readonly name = "remote_agent",
              readonly apiKey?: string, readonly timeout?: number) {}
  async run(prompt: string): Promise<AgentResult> {
    const response = this.client.invoke<{ result: AgentResult }>("remote_agent.run", {
      url: this.url, prompt, api_key: this.apiKey ?? null,
      ...(this.timeout === undefined ? {} : { timeout: this.timeout }),
    });
    return response.result;
  }
  async call(task: string): Promise<string> { return (await this.run(task)).content; }
}

/** Fetch and extract a web page through the shared Rust implementation. */
export function fetchPage(
  client: IshClient,
  url: string,
  maxChars?: number,
  options: {
    timeoutSeconds?: number;
    maxRedirects?: number;
    userAgent?: string;
    maxResponseBytes?: number;
  } = {},
): string {
  return client.invoke<{ output: string }>("web.fetch_page", {
    url,
    ...(maxChars === undefined ? {} : { max_chars: maxChars }),
    ...(options.timeoutSeconds === undefined
      ? {}
      : { timeout_seconds: options.timeoutSeconds }),
    ...(options.maxRedirects === undefined
      ? {}
      : { max_redirects: options.maxRedirects }),
    ...(options.userAgent === undefined ? {} : { user_agent: options.userAgent }),
    ...(options.maxResponseBytes === undefined
      ? {}
      : { max_response_bytes: options.maxResponseBytes }),
  }).output;
}

/** Rust-generated, operation-backed web tools for an Agent configuration. */
export function webAgentTools(client: IshClient): ToolDefinition[] {
  const tools = client.invoke<{ tools: ToolDefinition[] }>(
    "web.tools",
    {},
  ).tools;
  return bindRustOperationTools(client, tools);
}

export interface PermissionRule {
  paths: string[];
  operations?: string[];
  mode?: "allow" | "deny";
}
export interface RegisterAccessRule {
  agent_pattern?: string;
  source_tool_pattern?: string;
  target_tool_pattern?: string | null;
  mode?: "allow" | "deny";
}
export interface PolicyDecision {
  allowed: boolean;
  reason?: string;
  sanitized_payload?: string | null;
}
export type DataPlanePolicyEngine = (
  request: JsonObject,
) => boolean | PolicyDecision;
export class DataPlanePolicyError extends Error {}
export class DataPlanePolicyViolationError extends Error {
  constructor(
    message: string,
    readonly agentName = "agent",
    readonly sourceTool = "unknown",
  ) {
    super(message);
  }
}

/** Rust-owned filesystem permission manager. */
export class PermissionsManager {
  readonly handle: string;
  private closed = false;
  constructor(
    private readonly client: IshClient,
    rules?: PermissionRule[],
    defaultMode?: "allow" | "deny",
  ) {
    this.handle = client.invoke<{ handle: string }>("permissions.create", {
      ...(rules === undefined ? {} : { rules: rules.map((rule) => ({ ...rule })) }),
      ...(defaultMode === undefined ? {} : { default_mode: defaultMode }),
    }).handle;
  }
  explain(operation: string, path: string): JsonObject {
    this.ensureOpen();
    return this.client.invoke("permissions.check", {
      handle: this.handle,
      operation,
      path,
    });
  }
  check(operation: string, path: string): boolean {
    return Boolean(this.explain(operation, path).allowed);
  }
  explainFileTool(toolName: string, path: string): JsonObject | null {
    this.ensureOpen();
    return this.client.invoke<{ decision?: JsonObject | null }>("permissions.explain_file_tool", {
      handle: this.handle,
      tool_name: toolName,
      path,
    }).decision ?? null;
  }
  checkFileTool(toolName: string, path: string): boolean | null {
    this.ensureOpen();
    return this.client.invoke<{ allowed?: boolean | null }>("permissions.check_file_tool", {
      handle: this.handle,
      tool_name: toolName,
      path,
    }).allowed ?? null;
  }
  checkToolCall(toolName: string, inputPayload: JsonObject): JsonObject {
    this.ensureOpen();
    return this.client.invoke("permissions.check_tool_call", { handle: this.handle, tool_name: toolName, input_payload: inputPayload });
  }
  close(): void {
    if (this.closed) return;
    this.client.invoke("permissions.remove", { handle: this.handle });
    this.closed = true;
  }
  private ensureOpen(): void {
    if (this.closed) throw new Error("PermissionsManager is closed");
  }
}

/** Rust-owned register access and data sanitization policy. */
export class DataPlanePolicy {
  readonly handle: string;
  private closed = false;
  private readonly policyEngine: DataPlanePolicyEngine | undefined;
  constructor(
    private readonly client: IshClient,
    options: {
      rules?: RegisterAccessRule[];
      defaultMode?: "allow" | "deny";
      maskSecrets?: boolean;
      maskPii?: boolean;
      customPatterns?: [string, string][];
      policyEngine?: DataPlanePolicyEngine;
    } = {},
  ) {
    this.policyEngine = options.policyEngine;
    this.handle = client.invoke<{ handle: string }>("data_policy.create", {
      ...(options.rules === undefined
        ? {}
        : { rules: options.rules.map((rule) => ({ ...rule })) }),
      ...(options.defaultMode === undefined
        ? {}
        : { default_mode: options.defaultMode }),
      ...(options.maskSecrets === undefined ? {} : { mask_secrets: options.maskSecrets }),
      ...(options.maskPii === undefined ? {} : { mask_pii: options.maskPii }),
      ...(options.customPatterns === undefined ? {} : { custom_patterns: options.customPatterns }),
    }).handle;
  }
  check(
    agentName: string,
    sourceTool: string,
    targetTool: string,
    payload?: string,
  ): boolean {
    this.ensureOpen();
    if (this.policyEngine) {
      try {
        const { payload_length } = this.client.invoke<{ payload_length: number }>(
          "data_policy.payload_length",
          payload === undefined ? {} : { payload },
        );
        return this.normalizeCallbackResult(
          "authorize",
          this.policyEngine({
            calling_agent: agentName,
            source_tool: sourceTool,
            target_tool: targetTool,
            payload_length,
          }),
        ).allowed;
      } catch {
        return false;
      }
    }
    return this.client.invoke<{ allowed: boolean }>("data_policy.check", {
      handle: this.handle,
      agent_name: agentName,
      source_tool: sourceTool,
      target_tool: targetTool,
    }).allowed;
  }
  /** Callback for IshClient.runWithPolicy; invalid callback results fail closed. */
  authorize(request: JsonObject): boolean {
    this.ensureOpen();
    if (!this.policyEngine)
      throw new DataPlanePolicyError("No custom policy engine is configured");
    try {
      return this.normalizeCallbackResult(
        "authorize",
        this.policyEngine(request),
      ).allowed;
    } catch {
      return false;
    }
  }
  /** Return the host decision for Rust to normalize inside an agent run. */
  evaluateHostCallback(request: JsonObject): boolean | PolicyDecision {
    this.ensureOpen();
    if (!this.policyEngine)
      throw new DataPlanePolicyError("No custom policy engine is configured");
    try {
      return this.policyEngine(request);
    } catch (error) {
      if (request.action === "authorize") return false;
      throw new DataPlanePolicyError("Custom policy callback failed", {
        cause: error,
      });
    }
  }
  sanitize(
    payload: string,
    context: {
      callingAgent?: string;
      sourceTool?: string;
      targetTool?: string;
    } = {},
  ): string {
    this.ensureOpen();
    if (this.policyEngine) {
      let result: boolean | PolicyDecision;
      try {
        result = this.policyEngine({
          action: "sanitize",
          calling_agent: context.callingAgent ?? null,
          source_tool: context.sourceTool ?? null,
          target_tool: context.targetTool ?? null,
          payload,
        });
      } catch (error) {
        throw new DataPlanePolicyError("Custom sanitization callback failed", {
          cause: error,
        });
      }
      const decision = this.normalizeCallbackResult("sanitize", result);
      if (!decision.allowed) {
        throw new DataPlanePolicyViolationError(
          decision.reason || "Custom policy denied sanitization",
          context.callingAgent ?? "agent",
          context.sourceTool ?? "unknown",
        );
      }
      if (decision.sanitized_payload != null) return decision.sanitized_payload;
    }
    return this.client.invoke<{ sanitized: string }>("data_policy.sanitize", {
      handle: this.handle,
      payload,
    }).sanitized;
  }
  private normalizeCallbackResult(
    action: "authorize" | "sanitize",
    result: boolean | PolicyDecision,
  ): PolicyDecision {
    const callbackResult: boolean | JsonObject =
      typeof result === "boolean"
        ? result
        : {
            allowed: result.allowed,
            ...(result.reason === undefined ? {} : { reason: result.reason }),
            ...(result.sanitized_payload === undefined
              ? {}
              : { sanitized_payload: result.sanitized_payload }),
          };
    try {
      return this.client.invoke<PolicyDecision>(
        "data_policy.normalize_callback_result",
        { action, result: callbackResult },
      );
    } catch (error) {
      throw new DataPlanePolicyError("Invalid custom policy callback result", {
        cause: error,
      });
    }
  }
  close(): void {
    if (this.closed) return;
    this.client.invoke("handle.close", { handle: this.handle });
    this.closed = true;
  }
  private ensureOpen(): void {
    if (this.closed) throw new Error("DataPlanePolicy is closed");
  }
}

/** Rust-owned string secret masker for portable masking and reference operations. */
export class SecretMasker {
  readonly handle: string;
  private closed = false;
  constructor(
    private readonly client: IshClient,
    knownSecrets: string[] = [],
    options: {
      sessionId?: string;
      tenantId?: string;
      defaultTtlSecs?: number;
    } = {},
  ) {
    this.handle = client.invoke<{ handle: string }>("security.masker.create", {
      known_secrets: knownSecrets,
      ...(options.sessionId === undefined
        ? {}
        : { session_id: options.sessionId }),
      ...(options.tenantId === undefined
        ? {}
        : { tenant_id: options.tenantId }),
      ...(options.defaultTtlSecs === undefined
        ? {}
        : { default_ttl_secs: options.defaultTtlSecs }),
    }).handle;
  }
  get sessionId(): string {
    this.ensureOpen();
    return this.client.invoke<{ session_id: string }>("security.masker.info", {
      handle: this.handle,
    }).session_id;
  }
  get tenantId(): string {
    this.ensureOpen();
    return this.client.invoke<{ tenant_id: string }>("security.masker.info", {
      handle: this.handle,
    }).tenant_id;
  }
  get defaultTtlSecs(): number {
    this.ensureOpen();
    return this.client.invoke<{ default_ttl_secs: number }>(
      "security.masker.info",
      { handle: this.handle },
    ).default_ttl_secs;
  }
  hasToken(token: string): boolean {
    this.ensureOpen();
    return this.client.invoke<{ has_token: boolean }>("security.masker.has", {
      handle: this.handle,
      token,
    }).has_token;
  }
  isValidToken(token: string): boolean {
    this.ensureOpen();
    return this.client.invoke<{ valid: boolean }>("security.masker.valid", {
      handle: this.handle,
      token,
    }).valid;
  }
  register(secret: string, provenance?: string): string {
    this.ensureOpen();
    return this.client.invoke<{ reference: string }>(
      "security.masker.register",
      {
        handle: this.handle,
        secret,
        ...(provenance === undefined ? {} : { provenance }),
      },
    ).reference;
  }
  registerCapability(
    secret: string,
    options: {
      provenance?: string;
      callingPrincipal?: string;
      allowedTargets?: string[];
      allowedArgumentPaths?: string[];
      ttlSecs?: number;
    } = {},
  ): string {
    this.ensureOpen();
    return this.client.invoke<{ reference: string }>(
      "security.masker.register_capability",
      {
        handle: this.handle,
        secret,
        ...(options.provenance === undefined ? {} : { provenance: options.provenance }),
        ...(options.callingPrincipal === undefined ? {} : { calling_principal: options.callingPrincipal }),
        ...(options.allowedTargets === undefined ? {} : { allowed_targets: options.allowedTargets }),
        ...(options.allowedArgumentPaths === undefined ? {} : { allowed_argument_paths: options.allowedArgumentPaths }),
        ...(options.ttlSecs === undefined ? {} : { ttl_secs: options.ttlSecs }),
      },
    ).reference;
  }
  mask(text: string, provenance?: string): string {
    this.ensureOpen();
    return this.client.invoke<{ text: string }>("security.masker.mask", {
      handle: this.handle,
      text,
      ...(provenance === undefined ? {} : { provenance }),
    }).text;
  }
  unmask(
    text: string,
    options: {
      principal?: string;
      targetTool?: string;
      policyHandle?: string;
    } = {},
  ): string {
    this.ensureOpen();
    return this.client.invoke<{ text: string }>("security.masker.unmask", {
      handle: this.handle,
      text,
      ...(options.principal === undefined ? {} : { principal: options.principal }),
      ...(options.targetTool === undefined ? {} : { target_tool: options.targetTool }),
      ...(options.policyHandle === undefined
        ? {}
        : { policy_handle: options.policyHandle }),
    }).text;
  }
  resolveSecretReference(
    token: string,
    options: {
      principal?: string;
      targetTool?: string;
      argumentPath?: string;
      policyHandle?: string;
    } = {},
  ): string {
    this.ensureOpen();
    return this.client.invoke<{ secret: string }>("security.masker.resolve", {
      handle: this.handle,
      token,
      ...(options.principal === undefined ? {} : { principal: options.principal }),
      ...(options.targetTool === undefined ? {} : { target_tool: options.targetTool }),
      ...(options.argumentPath === undefined ? {} : { argument_path: options.argumentPath }),
      ...(options.policyHandle === undefined
        ? {}
        : { policy_handle: options.policyHandle }),
    }).secret;
  }
  unmaskNested(
    value: JsonValue,
    options: {
      principal?: string;
      targetTool?: string;
      argumentPath?: string;
      policyHandle?: string;
      failClosed?: boolean;
    } = {},
  ): JsonValue {
    this.ensureOpen();
    return this.client.invoke<JsonValue>("security.masker.unmask_nested", {
      handle: this.handle,
      value,
      ...(options.principal === undefined ? {} : { principal: options.principal }),
      ...(options.targetTool === undefined ? {} : { target_tool: options.targetTool }),
      ...(options.argumentPath === undefined ? {} : { argument_path: options.argumentPath }),
      ...(options.failClosed === undefined ? {} : { fail_closed: options.failClosed }),
      ...(options.policyHandle === undefined
        ? {}
        : { policy_handle: options.policyHandle }),
    });
  }
  revoke(token: string): boolean {
    this.ensureOpen();
    return this.client.invoke<{ revoked: boolean }>("security.masker.revoke", {
      handle: this.handle,
      token,
    }).revoked;
  }
  close(): void {
    if (this.closed) return;
    this.client.invoke("handle.close", { handle: this.handle });
    this.closed = true;
  }
  private ensureOpen(): void {
    if (this.closed) throw new Error("SecretMasker is closed");
  }
}

export class SecurityClient {
  constructor(private readonly client: IshClient) {}
  sanitize(payload: string, maskSecrets?: boolean, maskPii?: boolean): string {
    return this.client.invoke<{ sanitized: string }>("security.sanitize", {
      payload,
      ...(maskSecrets === undefined ? {} : { mask_secrets: maskSecrets }),
      ...(maskPii === undefined ? {} : { mask_pii: maskPii }),
    }).sanitized;
  }
  checkDomain(
    url: string,
    allowedDomains?: string[],
    defaultAllow?: boolean,
  ): boolean {
    return this.client.invoke<{ allowed: boolean }>("security.check_domain", {
      url,
      ...(allowedDomains === undefined ? {} : { allowed_domains: allowedDomains }),
      ...(defaultAllow === undefined ? {} : { default_allow: defaultAllow }),
    }).allowed;
  }
}

/** Transport-independent MCP JSON-RPC encoding, catalog, and dispatch helpers owned by Rust. */
export class McpProtocol {
  constructor(private readonly client: IshClient) {}
  clientRequest(
    id: number | string,
    method: string,
    params?: JsonObject,
    options: {
      protocolVersion?: string;
      clientName?: string;
      clientVersion?: string;
    } = {},
  ): JsonObject {
    return this.client.invoke("mcp.client.request", {
      id,
      method,
      ...(params === undefined ? {} : { params }),
      ...(options.protocolVersion === undefined
        ? {}
        : { protocol_version: options.protocolVersion }),
      ...(options.clientName === undefined ? {} : { client_name: options.clientName }),
      ...(options.clientVersion === undefined
        ? {}
        : { client_version: options.clientVersion }),
    });
  }
  clientNotification(method: string, params?: JsonObject): JsonObject {
    return this.client.invoke("mcp.client.notification", {
      method,
      ...(params === undefined ? {} : { params }),
    });
  }
  clientResult(response: JsonValue, expectedId?: JsonValue): JsonObject {
    return this.client.invoke("mcp.client.result", {
      response,
      ...(expectedId === undefined ? {} : { expected_id: expectedId }),
    });
  }
  routeResponse(responseJson: string): JsonObject {
    return this.client.invoke("mcp.client.route_response", {
      response_json: responseJson,
    });
  }
  tools(result: JsonValue): JsonValue[] {
    return this.client.invoke<{ tools: JsonValue[] }>("mcp.client.tools", {
      result,
    }).tools;
  }
  catalog(result: JsonValue, kind: string): JsonValue[] {
    return this.client.invoke<{ items: JsonValue[] }>("mcp.client.catalog", {
      result,
      kind,
    }).items;
  }
  catalogPage(
    result: JsonValue,
    kind: string,
  ): { items: JsonValue[]; next_cursor: string | null } {
    return this.client.invoke("mcp.client.catalog_page", { result, kind });
  }
  catalogContinue(
    nextCursor: string | null,
    seenCursors: string[],
    pagesReturned: number,
  ): boolean {
    return this.client.invoke<{ continue: boolean }>(
      "mcp.client.catalog_continue",
      {
        next_cursor: nextCursor,
        seen_cursors: seenCursors,
        pages_returned: pagesReturned,
      },
    ).continue;
  }
  toolText(result: JsonValue): string {
    return this.client.invoke<{ text: string }>("mcp.client.tool_text", {
      result,
    }).text;
  }
  serverDispatch(
    request: JsonValue,
    options: {
      serverName?: string;
      serverVersion?: string;
      tools?: JsonValue[];
      resources?: JsonValue[];
      resourceTemplates?: JsonValue[];
      prompts?: JsonValue[];
      instructions?: string;
    } = {},
  ): JsonObject {
    return this.client.invoke("mcp.server.dispatch", {
      request,
      ...(options.serverName === undefined ? {} : { server_name: options.serverName }),
      ...(options.serverVersion === undefined
        ? {}
        : { server_version: options.serverVersion }),
      ...(options.tools === undefined ? {} : { tools: options.tools }),
      ...(options.resources === undefined ? {} : { resources: options.resources }),
      ...(options.resourceTemplates === undefined
        ? {}
        : { resource_templates: options.resourceTemplates }),
      ...(options.prompts === undefined ? {} : { prompts: options.prompts }),
      ...(options.instructions === undefined
        ? {}
        : { instructions: options.instructions }),
    });
  }
  completeTool(
    id: JsonValue,
    text: string,
    options: { isError?: boolean; modern?: boolean; serverName?: string } = {},
  ): JsonObject {
    return this.client.invoke("mcp.server.complete_tool", {
      id,
      text,
      ...(options.isError === undefined ? {} : { is_error: options.isError }),
      ...(options.modern === undefined ? {} : { modern: options.modern }),
      ...(options.serverName === undefined ? {} : { server_name: options.serverName }),
    });
  }
  completeToolResult(
    id: JsonValue,
    toolResult: JsonObject,
    options: {
      outputSchema?: JsonObject;
      isError?: boolean;
      modern?: boolean;
      serverName?: string;
      serverVersion?: string;
    } = {},
  ): JsonObject {
    return this.client.invoke("mcp.server.complete_tool", {
      id,
      tool_result: toolResult,
      ...(options.outputSchema === undefined
        ? {}
        : { output_schema: options.outputSchema }),
      ...(options.isError === undefined ? {} : { is_error: options.isError }),
      ...(options.modern === undefined ? {} : { modern: options.modern }),
      ...(options.serverName === undefined ? {} : { server_name: options.serverName }),
      ...(options.serverVersion === undefined
        ? {}
        : { server_version: options.serverVersion }),
    });
  }
  completeToolValue(
    id: JsonValue,
    toolValue: JsonValue,
    options: {
      outputSchema?: JsonObject;
      isError?: boolean;
      modern?: boolean;
      serverName?: string;
      serverVersion?: string;
    } = {},
  ): JsonObject {
    return this.client.invoke("mcp.server.complete_tool", {
      id,
      tool_value: toolValue,
      ...(options.outputSchema === undefined
        ? {}
        : { output_schema: options.outputSchema }),
      ...(options.isError === undefined ? {} : { is_error: options.isError }),
      ...(options.modern === undefined ? {} : { modern: options.modern }),
      ...(options.serverName === undefined ? {} : { server_name: options.serverName }),
      ...(options.serverVersion === undefined
        ? {}
        : { server_version: options.serverVersion }),
    });
  }
  completeResult(
    id: JsonValue,
    result: JsonValue,
    kind?: string,
    modern?: boolean,
    options: {
      resourceUri?: string;
      promptDescription?: string;
      cacheable?: boolean;
      serverName?: string;
      serverVersion?: string;
    } = {},
  ): JsonObject {
    return this.client.invoke("mcp.server.complete_result", {
      id,
      result,
      ...(kind === undefined ? {} : { kind }),
      ...(modern === undefined ? {} : { modern }),
      ...(options.cacheable === undefined ? {} : { cacheable: options.cacheable }),
      ...(options.serverName === undefined ? {} : { server_name: options.serverName }),
      ...(options.resourceUri === undefined
        ? {}
        : { resource_uri: options.resourceUri }),
      ...(options.promptDescription === undefined
        ? {}
        : { prompt_description: options.promptDescription }),
      ...(options.serverVersion === undefined
        ? {}
        : { server_version: options.serverVersion }),
    });
  }
  serverError(id: JsonValue, code: number, message: string): JsonObject {
    return this.client.invoke("mcp.server.error", { id, code, message });
  }
}

export interface McpServerTool {
  name: string;
  handler: (arguments_: JsonObject) => JsonValue | Promise<JsonValue>;
  description?: string;
  inputSchema?: JsonObject;
  outputSchema?: JsonObject;
}
export interface McpServerResource {
  uri: string;
  name: string;
  read: (
    uri: string,
  ) => JsonValue | Uint8Array | Promise<JsonValue | Uint8Array>;
  description?: string;
  mimeType?: string;
}
export interface McpServerResourceTemplate {
  uriTemplate: string;
  name: string;
  read: (
    arguments_: JsonObject,
  ) => JsonValue | Uint8Array | Promise<JsonValue | Uint8Array>;
  description?: string;
  mimeType?: string;
}
export interface McpServerPrompt {
  name: string;
  handler: (arguments_: JsonObject) => JsonValue | Promise<JsonValue>;
  description?: string;
  arguments?: JsonValue[];
}
export interface McpServerOptions {
  name?: string;
  version?: string;
  instructions?: string;
  tools?: McpServerTool[];
  resources?: McpServerResource[];
  resourceTemplates?: McpServerResourceTemplate[];
  prompts?: McpServerPrompt[];
  completionHandler?: (request: {
    reference: JsonObject;
    argument: JsonObject;
    context: JsonObject;
  }) => JsonValue | Promise<JsonValue>;
}

/** MCP server callback adapter; Rust owns request dispatch and response envelopes. */
export class McpServer {
  private readonly client: IshClient;
  private readonly protocol: McpProtocol;
  private readonly options: McpServerOptions;
  private readonly toolByName: Map<string, McpServerTool>;
  private readonly resourceByUri: Map<string, McpServerResource>;
  private readonly templateByUri: Map<string, McpServerResourceTemplate>;
  private readonly promptByName: Map<string, McpServerPrompt>;

  constructor(client: IshClient, options: McpServerOptions = {}) {
    this.client = client;
    this.protocol = new McpProtocol(client);
    this.options = options;
    this.toolByName = new Map(
      (options.tools ?? []).map((tool) => [tool.name, tool]),
    );
    this.resourceByUri = new Map(
      (options.resources ?? []).map((resource) => [resource.uri, resource]),
    );
    this.templateByUri = new Map(
      (options.resourceTemplates ?? []).map((resource) => [
        resource.uriTemplate,
        resource,
      ]),
    );
    this.promptByName = new Map(
      (options.prompts ?? []).map((prompt) => [prompt.name, prompt]),
    );
  }

  async handleRequest(request: JsonValue): Promise<JsonObject | null> {
    const action = this.protocol.serverDispatch(request, {
      ...(this.options.name === undefined ? {} : { serverName: this.options.name }),
      ...(this.options.version === undefined ? {} : { serverVersion: this.options.version }),
      ...(this.options.instructions === undefined
        ? {}
        : { instructions: this.options.instructions }),
      tools: (this.options.tools ?? []).map(
        ({ handler: _handler, ...tool }) => ({
          name: tool.name,
          ...(tool.description === undefined ? {} : { description: tool.description }),
          ...(tool.inputSchema === undefined ? {} : { inputSchema: tool.inputSchema }),
          ...(tool.outputSchema === undefined
            ? {}
            : { outputSchema: tool.outputSchema }),
        }),
      ),
      resources: (this.options.resources ?? []).map(
        ({ read: _read, ...resource }) => ({
          uri: resource.uri,
          name: resource.name,
          ...(resource.description === undefined
            ? {}
            : { description: resource.description }),
          ...(resource.mimeType === undefined
            ? {}
            : { mimeType: resource.mimeType }),
        }),
      ),
      resourceTemplates: (this.options.resourceTemplates ?? []).map(
        ({ read: _read, ...resource }) => ({
          uriTemplate: resource.uriTemplate,
          name: resource.name,
          ...(resource.description === undefined
            ? {}
            : { description: resource.description }),
          ...(resource.mimeType === undefined
            ? {}
            : { mimeType: resource.mimeType }),
        }),
      ),
      prompts: (this.options.prompts ?? []).map(
        ({ handler: _handler, ...prompt }) => ({
          name: prompt.name,
          arguments: prompt.arguments ?? [],
          ...(prompt.description === undefined
            ? {}
            : { description: prompt.description }),
        }),
      ),
    });
    const actionName = action.action;
    if (actionName === "ignore") return null;
    if (actionName === "respond") return action.response as JsonObject;
    const id = action.id as JsonValue;
    const modern = action.modern === true;
    const serverName = this.options.name;
    const serverNameOption = serverName === undefined ? {} : { serverName };
    const serverNamePayload = serverName === undefined ? {} : { server_name: serverName };
    const serverVersion = this.options.version;
    const serverVersionOption = serverVersion === undefined ? {} : { serverVersion };
    const serverVersionPayload = serverVersion === undefined ? {} : { server_version: serverVersion };
    if (actionName === "complete") {
      try {
        const result = this.options.completionHandler
          ? await this.options.completionHandler({
              reference: action.reference as JsonObject,
              argument: action.argument as JsonObject,
              context: action.context as JsonObject,
            })
          : { completion: { values: [] } };
        return this.protocol.completeResult(id, result, "completion", modern, {
          ...serverNameOption,
          ...serverVersionOption,
        });
      } catch {
        return this.client.invoke("mcp.server.error", {
          id, failure_kind: "completion",
        });
      }
    }
    if (actionName === "read_resource" || actionName === "get_prompt") {
      try {
        if (actionName === "read_resource") {
          const uri = String(action.uri);
          const templateUri =
            typeof action.template_uri === "string"
              ? action.template_uri
              : undefined;
          let value: JsonValue | Uint8Array;
          let mimeType: string | undefined;
          if (templateUri !== undefined) {
            const template = this.templateByUri.get(templateUri);
            if (!template) throw new Error("Unknown resource template");
            value = await template.read(action.arguments as JsonObject);
            mimeType = template.mimeType;
          } else {
            const resource = this.resourceByUri.get(uri);
            if (!resource) throw new Error("Unknown resource");
            value = await resource.read(uri);
            mimeType = resource.mimeType;
          }
          const result: JsonValue =
            value instanceof Uint8Array
              ? { bytes: Array.from(value), mime_type: mimeType ?? "application/octet-stream" }
              : value;
          return this.protocol.completeResult(id, result, "resource", modern, {
            resourceUri: uri,
            ...serverNameOption,
            ...serverVersionOption,
          });
        }
        const name = String(action.name);
        const prompt = this.promptByName.get(name);
        if (!prompt) throw new Error("Unknown prompt");
        const result = await prompt.handler(action.arguments as JsonObject);
        return this.protocol.completeResult(id, result, "prompt", modern, {
          ...(prompt.description === undefined
            ? {}
            : { promptDescription: prompt.description }),
          ...serverNameOption,
          ...serverVersionOption,
        });
      } catch {
        return this.client.invoke("mcp.server.error", {
          id,
          failure_kind: actionName === "read_resource" ? "resource" : "prompt",
        });
      }
    }
    const tool = this.toolByName.get(String(action.name));
    if (!tool) {
      return this.client.invoke("mcp.server.complete_tool", {
        id,
        tool_error: { kind: "unknown_tool", message: String(action.name) },
        modern,
        ...serverNamePayload,
        ...serverVersionPayload,
      });
    }
    try {
      const result = await tool.handler(action.arguments as JsonObject);
      const schema = action.output_schema as JsonObject | null;
      return this.protocol.completeToolValue(id, result, {
        ...(schema === null ? {} : { outputSchema: schema }),
        modern,
        ...serverNameOption,
        ...serverVersionOption,
      });
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      return this.client.invoke("mcp.server.complete_tool", {
        id,
        tool_error: { kind: "execution", message },
        modern,
        ...serverNamePayload,
        ...serverVersionPayload,
      });
    }
  }

  async runStdio(
    input: Readable = process.stdin,
    output: Writable = process.stdout,
  ): Promise<void> {
    const lines = createInterface({ input, crlfDelay: Infinity });
    for await (const line of lines) {
      const response = await this.handleRequest(line);
      if (response !== null) output.write(`${JSON.stringify(response)}\n`);
    }
  }
}

/** Rust-owned stdio/HTTP MCP client transport with typed catalog and request calls. */
export class McpTransportClient {
  private readonly handle: string;
  private closed = false;

  private constructor(
    private readonly client: IshClient,
    handle: string,
  ) {
    this.handle = handle;
  }

  static stdio(
    client: IshClient,
    command: string[],
    options: {
      cwd?: string;
      env?: Record<string, string>;
      timeout?: number;
      clientName?: string;
      clientVersion?: string;
    } = {},
  ): McpTransportClient {
    const handle = client.invoke<{ handle: string }>(
      "mcp.transport.start_stdio",
      {
        command,
        ...(options.cwd === undefined ? {} : { cwd: options.cwd }),
        ...(options.env === undefined ? {} : { env: options.env }),
        ...(options.timeout === undefined ? {} : { timeout: options.timeout }),
        ...(options.clientName === undefined ? {} : { client_name: options.clientName }),
        ...(options.clientVersion === undefined ? {} : { client_version: options.clientVersion }),
      },
    ).handle;
    return new McpTransportClient(client, handle);
  }

  static http(
    client: IshClient,
    url: string,
    options: {
      headers?: Record<string, string>;
      timeout?: number;
      clientName?: string;
      clientVersion?: string;
    } = {},
  ): McpTransportClient {
    const handle = client.invoke<{ handle: string }>(
      "mcp.transport.start_http",
      {
        url,
        ...(options.headers === undefined ? {} : { headers: options.headers }),
        ...(options.timeout === undefined ? {} : { timeout: options.timeout }),
        ...(options.clientName === undefined ? {} : { client_name: options.clientName }),
        ...(options.clientVersion === undefined ? {} : { client_version: options.clientVersion }),
      },
    ).handle;
    return new McpTransportClient(client, handle);
  }

  listTools(): JsonObject[] {
    return this.call<{ tools: JsonObject[] }>("list_tools").tools;
  }
  callTool(name: string, arguments_: JsonObject = {}): string {
    return this.call<{ text: string }>("call_tool", {
      name,
      arguments: arguments_,
    }).text;
  }
  listResources(): JsonObject[] {
    return this.call<{ resources: JsonObject[] }>("list_resources").resources;
  }
  readResource(uri: string): JsonValue {
    return this.call<{ resource: JsonValue }>("read_resource", { uri })
      .resource;
  }
  listPrompts(): JsonObject[] {
    return this.call<{ prompts: JsonObject[] }>("list_prompts").prompts;
  }
  getPrompt(name: string, arguments_: JsonObject = {}): JsonValue {
    return this.call<{ prompt: JsonValue }>("get_prompt", {
      name,
      arguments: arguments_,
    }).prompt;
  }
  request(method: string, params: JsonObject = {}): JsonValue {
    return this.call<{ result: JsonValue }>("request", { method, params })
      .result;
  }
  notify(method: string, params: JsonObject = {}): void {
    this.ensureOpen();
    this.client.invoke("mcp.transport.notify", {
      handle: this.handle,
      method,
      params,
    });
  }
  close(): void {
    if (this.closed) return;
    this.client.invoke("mcp.transport.close", { handle: this.handle });
    this.closed = true;
  }

  private call<T>(action: string, params: JsonObject = {}): T {
    this.ensureOpen();
    return this.client.invoke<T>("mcp.transport.call", {
      handle: this.handle,
      action,
      params,
    });
  }
  private ensureOpen(): void {
    if (this.closed) throw new Error("MCP transport client is closed");
  }
}

export interface A2AMessage extends JsonObject {
  sender: string;
  recipient: string;
  action: "query" | "delegate" | "handoff" | "response" | "event";
  payload: JsonValue;
  message_id: string;
  timestamp: number;
  correlation_id?: string | null;
}

/** Rust-backed A2A message history with host-language endpoint callbacks. */
export class A2ARouter {
  private readonly handle: string;
  private readonly endpoints = new Map<
    string,
    (message: A2AMessage) => unknown | Promise<unknown>
  >();
  private closed = false;
  constructor(
    private readonly client: IshClient,
    options: { maxMessages?: number; maxBytes?: number } = {},
  ) {
    this.handle = client.invoke<{ handle: string }>("a2a.create", {
      ...(options.maxMessages === undefined
        ? {}
        : { max_messages: options.maxMessages }),
      ...(options.maxBytes === undefined
        ? {}
        : { max_bytes: options.maxBytes }),
    }).handle;
  }
  registerEndpoint(
    name: string,
    handler: (message: A2AMessage) => unknown | Promise<unknown>,
  ): void {
    this.ensureOpen();
    this.client.invoke("a2a.endpoint.register", { handle: this.handle, name });
    this.endpoints.set(name, handler);
  }
  createMessage(
    sender: string,
    recipient: string,
    action: A2AMessage["action"],
    payload: JsonValue,
    correlationId?: string,
  ): A2AMessage {
    this.ensureOpen();
    return this.client.invoke<{ message: A2AMessage }>("a2a.message.create", {
      handle: this.handle,
      sender,
      recipient,
      action,
      payload,
      ...(correlationId === undefined ? {} : { correlation_id: correlationId }),
    }).message;
  }
  async send(message: A2AMessage): Promise<unknown> {
    this.ensureOpen();
    const handler = this.endpoints.get(message.recipient);
    const route = this.client.invoke<{
      status: "dispatched" | "unknown_recipient" | "history_full";
      error?: string;
    }>(
      "a2a.message.route",
      { handle: this.handle, message },
    );
    if (route.status !== "dispatched") throw new Error(route.error);
    if (!handler)
      throw new Error("Rust A2A routing accepted an endpoint without a callback");
    return await handler(message);
  }
  async request(
    sender: string,
    recipient: string,
    action: A2AMessage["action"],
    payload: JsonValue,
  ): Promise<unknown> {
    return this.send(this.createMessage(sender, recipient, action, payload));
  }
  history(correlationId?: string, limit?: number): A2AMessage[] {
    this.ensureOpen();
    return this.client.invoke<{ messages: A2AMessage[] }>("a2a.history", {
      handle: this.handle,
      ...(correlationId === undefined ? {} : { correlation_id: correlationId }),
      ...(limit === undefined ? {} : { limit }),
    }).messages;
  }
  clear(): void {
    this.ensureOpen();
    this.client.invoke("a2a.clear", { handle: this.handle });
  }
  close(): void {
    if (this.closed) return;
    this.client.invoke("handle.close", { handle: this.handle });
    this.endpoints.clear();
    this.closed = true;
  }
  private ensureOpen(): void {
    if (this.closed) throw new Error("A2ARouter is closed");
  }
}

/** ACP JSON-RPC session state is owned by Rust; execution stays in a host callback. */
export class ACPServer {
  private readonly handle: string;
  private closed = false;
  constructor(
    private readonly client: IshClient,
    private readonly runAgent: (prompt: string) => unknown | Promise<unknown>,
  ) {
    this.handle = client.invoke<{ handle: string }>("acp.create").handle;
  }
  async handleMessage(line: string): Promise<JsonValue> {
    this.ensureOpen();
    const dispatch = this.client.invoke<{
      needs_agent_prompt: boolean;
      response: JsonValue;
      id: JsonValue;
      session_id: string | null;
      prompt: string;
    }>("acp.handle_rpc", { handle: this.handle, request: line });
    if (!dispatch.needs_agent_prompt) return dispatch.response;
    const result = await this.runAgent(dispatch.prompt);
    const content =
      typeof result === "string"
        ? result
        : result !== null && typeof result === "object" && "content" in result
          ? String((result as { content: unknown }).content)
          : String(result);
    return this.client.invoke("acp.complete_turn", {
      id: dispatch.id,
      response: content,
      session_id: dispatch.session_id,
    });
  }
  sessionStatus(sessionId: string): string | undefined {
    this.ensureOpen();
    return (
      this.client.invoke<{ status: string | null }>("acp.session_status", {
        handle: this.handle,
        session_id: sessionId,
      }).status ?? undefined
    );
  }
  close(): void {
    if (this.closed) return;
    this.client.invoke("handle.close", { handle: this.handle });
    this.closed = true;
  }
  private ensureOpen(): void {
    if (this.closed) throw new Error("ACPServer is closed");
  }
}

export type AGUIEventType =
  | "thought"
  | "token"
  | "tool_call"
  | "tool_result"
  | "todos_updated"
  | "subagent_event"
  | "approval_required"
  | "widget"
  | "status"
  | "done";

/** AG-UI event validation and SSE encoding are implemented by Rust. */
export class AGUIEvent {
  readonly timestamp: number;
  constructor(
    private readonly client: IshClient,
    readonly eventType: AGUIEventType,
    readonly data: JsonValue,
    timestamp?: number,
  ) {
    const validated = client.invoke<{ timestamp: number }>("agui.event.validate", {
      event_type: eventType,
      data,
      ...(timestamp === undefined ? {} : { timestamp }),
    });
    this.timestamp = validated.timestamp;
  }
  toSse(): string {
    return this.client.invoke<{ sse: string }>("agui.event.sse", {
      event_type: this.eventType,
      data: this.data,
      timestamp: this.timestamp,
    }).sse;
  }
}

/** Queue/lifecycle adapter for AG-UI events; event semantics stay in Rust. */
export class AGUIStream implements AsyncIterable<AGUIEvent> {
  private readonly queue = new AsyncEventQueue<AGUIEvent>();
  private closed = false;
  constructor(private readonly client: IshClient) {}
  emit(eventType: AGUIEventType, data: JsonValue): void {
    if (this.closed) throw new Error("AG-UI stream is closed");
    this.queue.push(new AGUIEvent(this.client, eventType, data));
  }
  close(): void {
    if (this.closed) return;
    this.closed = true;
    this.queue.close();
  }
  [Symbol.asyncIterator](): AsyncIterator<AGUIEvent> {
    return this.queue;
  }
  async *sseStream(): AsyncIterable<string> {
    for await (const event of this) yield event.toSse();
  }
}

export function createClient(options?: NativeOptions): IshClient {
  return new IshClient(options);
}

/** Result of hashing a bounded set of files with the Rust environment scanner. */
export interface EnvironmentFingerprint extends JsonObject {
  file_hashes: { [path: string]: string };
  timestamp: number;
}

/** Capture a deterministic file-hash snapshot using Rust's shared scanner. */
export function captureEnvironmentFingerprint(
  client: IshClient,
  baseDir?: string,
  maxFiles?: number,
): EnvironmentFingerprint {
  const request: JsonObject = {};
  if (baseDir !== undefined) request.base_dir = baseDir;
  if (maxFiles !== undefined) request.max_files = maxFiles;
  return client.invoke<EnvironmentFingerprint>("env.fingerprint", request);
}

/** Compare a saved Rust environment fingerprint with the current tree. */
export function verifyEnvironmentIntegrity(
  client: IshClient,
  fingerprint:
    | EnvironmentFingerprint
    | { file_hashes: { [path: string]: string } },
  baseDir?: string,
): Record<string, { expected: string; current: string }> {
  const result = client.invoke<{ drift: Record<string, [string, string]> }>(
    "env.verify",
    {
      base_dir: baseDir ?? ".",
      file_hashes: fingerprint.file_hashes,
    },
  ).drift;
  return Object.fromEntries(
    Object.entries(result).map(([path, [expected, current]]) => [
      path,
      { expected, current },
    ]),
  );
}

/** Ask the Rust tool-schema validator whether a path is declared secret input. */
export function acceptsSecretPath(
  client: IshClient,
  secretInputPaths: string[],
  schema: JsonValue | undefined,
  path: string,
): boolean {
  return client.invoke<{ accepted: boolean }>("tool.accepts_secret_path", {
    secret_input_paths: secretInputPaths,
    schema: schema ?? null,
    path,
  }).accepted;
}

/** Parse W3C traceparent/tracestate through the shared Rust trace-context code. */
export function parseTraceContext(
  client: IshClient,
  traceparent: string,
  tracestate?: string,
): JsonValue {
  return client.invoke<JsonValue>("trace.context.parse", {
    traceparent,
    ...(tracestate === undefined ? {} : { tracestate }),
  });
}

/** Format a validated W3C traceparent value in Rust. */
export function formatTraceparent(
  client: IshClient,
  traceId: string,
  parentId: string,
  traceFlags = "01",
): string {
  return client.invoke<{ traceparent: string }>("trace.context.format", {
    trace_id: traceId,
    parent_id: parentId,
    trace_flags: traceFlags,
  }).traceparent;
}

/** Derive a child W3C trace context using the Rust implementation. */
export function deriveChildTraceContext(
  client: IshClient,
  traceparent: string,
  childSpanId: string,
  tracestate?: string,
): JsonValue {
  return client.invoke<JsonValue>("trace.context.child", {
    traceparent,
    child_span_id: childSpanId,
    ...(tracestate === undefined ? {} : { tracestate }),
  });
}

/** Apply the shared OpenTelemetry privacy projection to arbitrary JSON data. */
export function projectOtelValue(
  client: IshClient,
  value: JsonValue,
  mode = "digest",
): JsonValue {
  return client.invoke<{ projected: JsonValue }>("otel.project", {
    value,
    mode,
  }).projected;
}

/** Build an OTLP span payload using the shared Rust serializer and privacy policy. */
export function buildOtlpSpan(
  client: IshClient,
  options: {
    serviceName?: string;
    mode?: string;
    traceId: string;
    spanId: string;
    parentSpanId?: string;
    entityType?: string;
    entityName?: string;
    durationMs?: number;
    error?: string;
    attributes?: JsonObject;
    nowNs?: number;
  },
): JsonValue {
  return client.invoke<JsonValue>("otel.build_span", {
    ...(options.serviceName === undefined ? {} : { service_name: options.serviceName }),
    ...(options.mode === undefined ? {} : { mode: options.mode }),
    trace_id: options.traceId,
    span_id: options.spanId,
    ...(options.parentSpanId === undefined ? {} : { parent_span_id: options.parentSpanId }),
    ...(options.entityType === undefined ? {} : { entity_type: options.entityType }),
    ...(options.entityName === undefined ? {} : { entity_name: options.entityName }),
    ...(options.durationMs === undefined ? {} : { duration_ms: options.durationMs }),
    ...(options.error === undefined ? {} : { error: options.error }),
    ...(options.attributes === undefined ? {} : { attributes: options.attributes }),
    ...(options.nowNs === undefined ? {} : { now_ns: options.nowNs }),
  });
}

export interface OTelInterceptorOptions {
  endpoint?: string;
  serviceName?: string;
  headers?: Record<string, string>;
  traceExportData?: string;
  exportToMemory?: boolean;
  disabled?: boolean;
  exportTimeoutMs?: number;
  genai?: boolean;
  preset?: "langfuse" | "langtrace" | "phoenix";
  apiKey?: string;
  secretKey?: string;
}

/** Lifecycle adapter that builds privacy-projected OTLP spans in Rust and exports over HTTP. */
export class OTelInterceptor {
  private readonly exporterHandle: string;
  readonly endpoint: string;
  readonly headers: Record<string, string>;

  constructor(
    private readonly client: IshClient,
    private readonly options: OTelInterceptorOptions = {},
  ) {
    const resolved = client.invoke<{ handle: string; endpoint: string; headers: Record<string, string> }>(
      "otel.exporter.create",
      {
        ...(options.preset === undefined ? {} : { preset: options.preset }),
        ...(options.endpoint === undefined ? {} : { endpoint: options.endpoint }),
        ...(options.headers === undefined ? {} : { headers: options.headers }),
        ...(options.apiKey === undefined ? {} : { api_key: options.apiKey }),
        ...(options.secretKey === undefined ? {} : { secret_key: options.secretKey }),
        ...(options.serviceName === undefined ? {} : { service_name: options.serviceName }),
        ...(options.traceExportData === undefined ? {} : { trace_export_data: options.traceExportData }),
        ...(options.exportToMemory === undefined ? {} : { export_to_memory: options.exportToMemory }),
        ...(options.disabled === undefined ? {} : { disabled: options.disabled }),
        ...(options.exportTimeoutMs === undefined ? {} : { export_timeout: options.exportTimeoutMs / 1000 }),
        ...(options.genai === undefined ? {} : { genai: options.genai }),
      },
    );
    this.exporterHandle = resolved.handle;
    this.endpoint = resolved.endpoint;
    this.headers = resolved.headers;
  }

  get exportedSpans(): JsonObject[] {
    return this.client.invoke<{ spans: JsonObject[] }>("otel.exporter.spans", { handle: this.exporterHandle }).spans;
  }

  /** Pass this function as `AgentOptions.lifecycle`. Export failures are best-effort. */
  onLifecycle = (request: LifecycleRequest): void => {
    try {
      this.client.invoke("otel.exporter.on_lifecycle", {
        handle: this.exporterHandle,
        request: request as unknown as JsonObject,
      });
    } catch {
      /* Tracing must not fail or replace an agent run. */
    }
  };

  close(): void {
    this.client.invoke("handle.close", { handle: this.exporterHandle });
  }
}

/** OpenLLMetry-compatible GenAI conventions, using the same Rust span builder/exporter. */
export class OTelGenAIInterceptor extends OTelInterceptor {
  constructor(
    client: IshClient,
    options: OTelInterceptorOptions & {
      preset?: "langfuse" | "langtrace" | "phoenix";
      apiKey?: string;
      secretKey?: string;
    } = {},
  ) {
    super(client, {
      ...options,
      genai: true,
    });
  }
}

/** Generate a prefixed identifier using the shared Rust generator. */
export function generateId(
  client: IshClient,
  prefix = "",
  hexChars = 32,
): string {
  return client.invoke<{ id: string }>("id.generate", {
    prefix,
    hex_chars: hexChars,
  }).id;
}

/** Shared Rust crypto backend and CPU feature report. */
export function cryptoInfo(client: IshClient): JsonObject {
  return client.invoke<JsonObject>("crypto.info");
}

/** Compute a hexadecimal SHA-256 digest in the Rust runtime. */
export function sha256(client: IshClient, text: string): string {
  return client.invoke<{ sha256: string }>("crypto.sha256", { text }).sha256;
}

/** Query Rust's provider/model metadata for temperature support. */
export function modelSupportsTemperature(
  client: IshClient,
  model: string,
): boolean {
  return client.invoke<{ supported: boolean }>("model.supports_temperature", {
    model,
  }).supported;
}
