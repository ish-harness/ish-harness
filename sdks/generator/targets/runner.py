"""Runner, RunnerOptions, RunnerRunRequest and AgentResult in Go, C#, Java, TypeScript (and the Python spec).

One class description (below) is rendered by every target. A Runner is a facade over the one agent.run path every SDK
shares (the same request, host callbacks and stream the Agent and IshClient use): it holds the typed agent.run
configuration its options set (Rust's `agent.host_runner.prepare` calls it the runner's configuration: "Base agent.run
request"), the host objects it serves, and runs one agent.run per call with the per-run request fields on top of it.
The options are typed: their members are the properties of the Rust agent.run request schema (never an untyped map);
the host objects the schema cannot carry (model, primitives, persistence, context store, tables, policy, secret
masker, workflows, host subagents) are named members of the same options type.
"""

from __future__ import annotations

from spec import camel, pascal

# agent.run request properties a Runner is configured with, in order (Rust owns every default).
CONFIG = ["max_turns", "artifact_barrier", "expected_artifacts", "max_artifact_retries", "auto_virtualize",
          "virtualize_threshold", "tombstone_observations", "tombstone_threshold", "max_unfolded_calls", "context_window_tokens",
          "timeout", "resolve_source_data_in_rust", "skip_rust_deref", "structured_output_schema", "structured_output_retries",
          "context_offload", "sanitize_literal_arguments", "lifecycle_observers", "max_cost_usd", "max_total_tokens",
          "on_budget_exceeded", "tool_errors", "enable_circuit_breaker", "circuit_breaker_threshold",
          "prompt_cost_per_million_tokens", "completion_cost_per_million_tokens", "cached_prompt_cost_per_million_tokens",
          "cache_write_cost_per_million_tokens", "cost_rate_provenance", "guardrails", "reasoning_effort", "max_depth",
          "pass_by_reference", "preset", "sovereign", "known_secrets", "speculative_draft_model", "speculative_gate",
          "context_compaction", "compaction_turn_threshold", "agent_name"]
# Host objects of the options, in order: (member, doc).
HOST = [("model", "The model: a provider configuration or a model cascade (Rust runs it)."),
        ("model_provider", "The model the host serves (a HostModelProvider); used instead of a Rust-side provider."),
        ("primitives", "The tools and subagents the runner serves, by name."),
        ("persistence", "A Rust persistence store, or a host persistence object."),
        ("context_store", "Rust-backed context the runs mount."),
        ("blob_table", "The blob table the runs resolve handles in."),
        ("object_table", "The object table the runs resolve handles in."),
        ("data_plane_policy", "The data-plane policy the runs obey."),
        ("secret_masker", "The secret masker the runs use."),
        ("policy_engine", "The host policy engine every run consults (a run's own policy engine replaces it)."),
        ("lifecycle", "The host lifecycle hook every run calls (sync or async): it returns an updated context or nothing."),
        ("workflows", "The agent-callable workflows, by name."),
        ("host_subagents", "The subagents the host serves.")]
# Options agent.host_runner.prepare reads as its own top-level fields (not from its `config`).
TOP = ["max_turns", "artifact_barrier", "expected_artifacts", "max_artifact_retries"]
# The handle fields agent.host_runner.prepare reads (its `handles`).
HANDLES = ["persistence_handle", "blob_table_handle", "object_table_handle", "data_policy_handle", "secret_masker_handle"]
# agent.run request properties of one run, in order (the per-run fields on top of the configuration).
RUN = ["agent_name", "system_prompt", "user_prompt", "trace_id", "history", "session_id", "expected_artifacts",
       "artifact_barrier", "checkpoint_run_id", "resume_checkpoint", "execution_fingerprint", "trace_context", "worker_id",
       "approved_actions", "structured_output_schema", "structured_output_retries", "timeout", "known_secrets", "delegation"]
RUN_HOST = [("policy_engine", "A host policy engine for this run (replaces the runner's).")]
# The AgentResult members, in order: (member, kind, default) with kind in str/int/num/bool/messages/usages/object.
RESULT = [("trace_id", "str", None), ("content", "str", None), ("history", "messages", None), ("tool_calls_count", "int", 0),
          ("duration_ms", "num", 0), ("total_tokens", "int", 0), ("prompt_tokens", "int", 0), ("completion_tokens", "int", 0),
          ("total_cost_usd", "num", 0), ("cost_is_estimate", "bool", True), ("model_usages", "usages", None),
          ("verification", "object", None), ("cost_estimate_complete", "bool", True), ("reasoning_tokens", "int", 0)]


def check(spec) -> dict:
    """The agent.run request properties, after checking the lists above against the Rust schema."""
    props = spec.schemas["agent.run"]["request_schema"]["properties"]
    for name in CONFIG + RUN:
        assert name in props, f"agent.run has no property {name}"
    return props


# ---------------------------------------------------------------------------------------------------------------------
# Go
# ---------------------------------------------------------------------------------------------------------------------

GO_HOST = {"model": "*ModelConfig", "model_provider": "*HostModelProvider", "primitives": "map[string]any", "persistence": "any", "context_store": "*ContextStore",
           "blob_table": "*BlobTable", "object_table": "*ObjectTable", "data_plane_policy": "*DataPlanePolicy",
           "secret_masker": "*SecretMasker", "policy_engine": "PolicyDecisionHandler", "workflows": "map[string]Tool",
           "host_subagents": "[]any", "lifecycle": "LifecycleFunc"}
GO_RESULT = {"str": "string", "int": "int64", "num": "float64", "bool": "bool", "messages": "[]ChatMessage",
             "usages": "[]map[string]any", "object": "map[string]any"}


def go(spec, T, banner: str) -> str:
    check(spec)
    fields = T.fields["AgentRunRequest"]

    def member(prop):
        return fields[prop]

    cfg_w = max(len(member(p)[0]) for p in CONFIG + RUN)
    out = [banner, "", "package ish", "", "import (", '\t"context"', '\t"errors"', '\t"fmt"', '\t"sort"', '\t"sync"', ")", ""]
    # AgentResult
    out += ["// AgentResult is the result of one Runner run: Rust's agent.run response. An absent cost flag is true.",
            "type AgentResult struct"]
    rows = [(pascal(n), GO_RESULT[k], n) for n, k, _ in RESULT]
    w = max(len(r[0]) for r in rows)
    tw = max(len(r[1]) for r in rows)
    out[-1] += " {"
    out += [f'\t{a.ljust(w)} {b.ljust(tw)} `json:"{c}"`' for a, b, c in rows]
    out += ["}", "",
            "func decodeAgentResult(raw []byte) (*AgentResult, error) {",
            "\tout := AgentResult{CostIsEstimate: true, CostEstimateComplete: true}",
            "\tif err := decodeJSON(raw, &out); err != nil {",
            '\t\treturn nil, fmt.Errorf("agent.run returned an unexpected response: %w", err)', "\t}", "\treturn &out, nil", "}", ""]
    # options
    out += ["// RunnerOptions configures a Runner: the agent.run request fields its runs start from, and the host objects it serves.",
            "// An unset (nil) option keeps Rust's default.", "type RunnerOptions struct {"]
    for m, doc in HOST:
        out += [f"\t// {doc}", f"\t{pascal(m)} {GO_HOST[m]}"]
        if m == "lifecycle":
            out += ["\t// The asynchronous lifecycle hook (serves instead of Lifecycle when both are set).",
                    "\tLifecycleAsync AsyncLifecycleFunc"]
    for p in CONFIG:
        gf, gt = member(p)
        out += [f"\t{gf} {gt}"]
    out += ["}", "", "// RunnerRunRequest is one Runner run: the agent.run request fields of the run, over the runner's configuration.",
            "// An unset (nil) field keeps the runner's value, else Rust's default.", "type RunnerRunRequest struct {"]
    for p in RUN:
        gf, gt = member(p)
        out += [f"\t{gf} {gt}"]
    for m, doc in RUN_HOST:
        out += [f"\t// {doc}", f"\t{pascal(m)} {GO_HOST[m]}"]
    out += ["}", ""]
    # Runner
    out += ["// Runner runs agents over one configuration: it holds the agent.run request its options set and the host objects it",
            "// serves, and each run sends one agent.run (the same path as Agent and Client.Run) with the run's fields on top.",
            "// AgentName, CurrentHistory, InheritedSourceData and SourceData are the state a run reads and writes: the agent name",
            "// the runs use, the history of the last finished run, and the register data the runs start from.",
            "type Runner struct {",
            "\tAgentName           string", "\tCurrentHistory      []ChatMessage", "\tInheritedSourceData map[string]string",
            "\tSourceData          map[string]string", "\tclient              *Client", "\tdefaults            AgentRequest",
            "\tmu                  sync.Mutex", "\tinFlight            sync.WaitGroup", "\tclosed              bool", "}", "",
            "// NewRunner builds a runner on the process-wide native library from its options.",
            "func NewRunner(options RunnerOptions) (*Runner, error) {",
            "\tif wrappedNil(options.PolicyEngine) {", '\t\treturn nil, nilHandler("PolicyEngine")', "\t}",
            "\tfor name, workflow := range options.Workflows {", "\t\tif wrappedNil(workflow.Execute) {",
            '\t\t\treturn nil, nilHandler("the Execute of workflow " + name)', "\t\t}", "\t}",
            "\tc, err := processClient()", "\tif err != nil {", "\t\treturn nil, err", "\t}",
            "\t// Rust's agent.host_runner.prepare builds the configuration (the base agent.run request) from the plain options",
            "\t// and handles; the runner keeps only the host objects it serves.",
            "\tconfig, err := toMap(AgentRunRequest{"]
    for p in CONFIG:
        gf = member(p)[0]
        out += [f"\t\t{(gf + ':').ljust(cfg_w + 1)} options.{gf},"]
    out += ["\t})", "\tif err != nil {", "\t\treturn nil, err", "\t}",
            "\texpected, _ := config[\"expected_artifacts\"].([]any)",
            "\tprepare := AgentHostRunnerPrepareRequest{Config: config, ModelConfig: options.Model, MaxTurns: config[\"max_turns\"],",
            "\t\tArtifactBarrier: options.ArtifactBarrier, ExpectedArtifacts: expected, MaxArtifactRetries: config[\"max_artifact_retries\"],",
            "\t\tHandles: &AgentHostRunnerPrepareRequestHandles{}}",
            "\tfor _, key := range []string{" + ", ".join(f'\"{k}\"' for k in TOP) + "} {", "\t\tdelete(config, key)", "\t}",
            "\tr := &Runner{client: c}",
            "\tif options.AgentName != nil {", "\t\tr.AgentName = *options.AgentName", "\t}",
            "\tr.defaults.ModelProvider = options.ModelProvider",
            "\tswitch p := options.Persistence.(type) {", "\tcase nil:", "\tcase *PersistenceStore:",
            "\t\tprepare.Handles.PersistenceHandle = &p.Handle", "\tdefault:", "\t\tr.defaults.HostPersistence = p", "\t}",
            "\tr.defaults.Context = options.ContextStore",
            "\tif options.BlobTable != nil {", "\t\tprepare.Handles.BlobTableHandle = &options.BlobTable.Handle", "\t}",
            "\tif options.ObjectTable != nil {", "\t\tprepare.Handles.ObjectTableHandle = &options.ObjectTable.Handle", "\t}",
            "\tif options.DataPlanePolicy != nil {", "\t\tprepare.Handles.DataPolicyHandle = &options.DataPlanePolicy.Handle", "\t}",
            "\tif options.SecretMasker != nil {", "\t\tprepare.Handles.SecretMaskerHandle = &options.SecretMasker.Handle", "\t}",
            "\tprepared, err := c.AgentHostRunnerPrepare(prepare)", "\tif err != nil {", "\t\treturn nil, err", "\t}",
            "\tr.defaults.Extra = prepared.Request",
            "\tr.defaults.PolicyEngine = options.PolicyEngine",
            "\tr.defaults.Lifecycle = options.Lifecycle", "\tr.defaults.LifecycleAsync = options.LifecycleAsync",
            "\tnames := make([]string, 0, len(options.Primitives))", "\tfor name := range options.Primitives {",
            "\t\tnames = append(names, name)", "\t}", "\tsort.Strings(names)", "\tfor _, name := range names {",
            "\t\tswitch p := options.Primitives[name].(type) {", "\t\tcase Tool:", "\t\t\tr.defaults.Tools = append(r.defaults.Tools, p)",
            "\t\tcase *Tool:", "\t\t\tr.defaults.Tools = append(r.defaults.Tools, *p)", "\t\tcase subagentSpec:",
            "\t\t\tr.defaults.Subagents = append(r.defaults.Subagents, p)", "\t\tdefault:",
            '\t\t\treturn nil, fmt.Errorf("primitive %q is a Tool, *SubagentDefinition, *HostSubagent or *Subagent, not %T", name, p)',
            "\t\t}", "\t}",
            "\tnames = names[:0]", "\tfor name := range options.Workflows {", "\t\tnames = append(names, name)", "\t}", "\tsort.Strings(names)",
            "\tfor _, name := range names {", "\t\tr.defaults.Workflows = append(r.defaults.Workflows, options.Workflows[name])", "\t}",
            "\tr.defaults.Subagents = append(r.defaults.Subagents, options.HostSubagents...)",
            "\treturn r, nil", "}", "",
            "// request is the agent.run request of one run: the configuration, the runner's state and the run's own fields.",
            "func (r *Runner) request(run RunnerRunRequest) AgentRequest {", "\treq := r.defaults",
            "\tif r.AgentName != \"\" {", "\t\treq.AgentName = &r.AgentName", "\t}",
            "\tif len(r.SourceData) > 0 {", "\t\treq.InitialSourceData = r.SourceData", "\t}",
            "\tif len(r.InheritedSourceData) > 0 {", "\t\treq.InheritedSourceData = r.InheritedSourceData", "\t}"]
    for p in RUN:
        gf = member(p)[0]
        out += [f"\tif run.{gf} != nil {{", f"\t\treq.{gf} = run.{gf}", "\t}"]
    out += ["\tif run.PolicyEngine != nil {", "\t\treq.PolicyEngine = run.PolicyEngine", "\t}", "\treturn req", "}", "",
            "// begin registers one in-flight run; it fails once the runner is closed.",
            "func (r *Runner) begin() error {", "\tr.mu.Lock()", "\tdefer r.mu.Unlock()", "\tif r.closed {",
            '\t\treturn errors.New("the runner is closed")', "\t}", "\tr.inFlight.Add(1)", "\treturn nil", "}", "",
            "// Run executes one agent.run, blocking: the runner's host handlers are served synchronously. Cancel ctx to cancel it.",
            "func (r *Runner) Run(ctx context.Context, request RunnerRunRequest) (*AgentResult, error) {",
            "\tif err := r.begin(); err != nil {", "\t\treturn nil, err", "\t}", "\tdefer r.inFlight.Done()",
            "\treturn r.run(ctx, request)", "}", "",
            "func (r *Runner) run(ctx context.Context, request RunnerRunRequest) (*AgentResult, error) {",
            "\traw, err := r.client.runRaw(ctx, r.request(request))", "\tif err != nil {", "\t\treturn nil, err", "\t}",
            "\tresult, err := decodeAgentResult(raw)", "\tif err != nil {", "\t\treturn nil, err", "\t}",
            "\tr.CurrentHistory = result.History", "\treturn result, nil", "}", "",
            "// RunAsync is the asynchronous form of Run: its host handlers may return futures.",
            "func (r *Runner) RunAsync(ctx context.Context, request RunnerRunRequest) *Future[*AgentResult] {",
            "\tif err := r.begin(); err != nil {", "\t\tfuture, resolve := NewFuture[*AgentResult]()", "\t\tresolve(nil, err)", "\t\treturn future", "\t}",
            "\tctx = asyncCall(ctx)", "\treturn Go(func() (*AgentResult, error) {", "\t\tdefer r.inFlight.Done()",
            "\t\treturn r.run(ctx, request)", "\t})", "}", "",
            "// Stream returns the lazy pull stream of one run; nothing runs until the first Next. Cancelling ctx cancels the run.",
            "func (r *Runner) Stream(ctx context.Context, request RunnerRunRequest) *AgentStream {",
            "\treturn r.client.Stream(ctx, r.request(request))", "}", "",
            "// StreamAsync is the asynchronous pull form of Stream.",
            "func (r *Runner) StreamAsync(ctx context.Context, request RunnerRunRequest) *AsyncAgentStream {",
            "\treturn r.client.StreamAsync(ctx, r.request(request))", "}", "",
            "// Close stops new runs; with wait it also waits for the asynchronous runs in flight. Later calls do nothing.",
            "func (r *Runner) Close(wait bool) error {", "\tr.mu.Lock()", "\tr.closed = true", "\tr.mu.Unlock()",
            "\tif wait {", "\t\tr.inFlight.Wait()", "\t}", "\treturn nil", "}", ""]
    return "\n".join(out)


# ---------------------------------------------------------------------------------------------------------------------
# TypeScript
# ---------------------------------------------------------------------------------------------------------------------

TS_HOST = {"model": 'string | ops.ModelConfig | ModelCascade | null', "model_provider": "HostModelProvider",
           "primitives": "Record<string, Tool | SubagentDefinition | HostSubagent | Subagent>",
           "persistence": "PersistenceStore | HostPersistence | null", "context_store": "ContextStore | null",
           "blob_table": "BlobTable | null", "object_table": "ObjectTable | null", "data_plane_policy": "DataPlanePolicy | null",
           "secret_masker": "SecretMasker | null", "policy_engine": "DataPlanePolicyEngine", "workflows": "Record<string, Tool>",
           "host_subagents": "HostSubagent[]",
           "lifecycle": "(request: ops.LifecycleRequest) => ops.LifecycleContext | void | Promise<ops.LifecycleContext | void>"}


def typescript(spec) -> str:
    check(spec)
    out = ["/** An option or request member of an agent.run property has that property's type. */",
           "export interface RunnerOptions {"]
    for m, doc in HOST:
        out += [f"  /** {doc} */", f"  {m}?: {TS_HOST[m]};"]
    out += [f'  {p}?: ops.AgentRunRequest["{p}"];' for p in CONFIG]
    out += ["}", "", "/** One Runner run: the agent.run request fields of the run, over the runner's configuration. */",
            "export interface RunnerRunRequest {"]
    out += [f'  {p}?: ops.AgentRunRequest["{p}"];' for p in RUN]
    for m, doc in RUN_HOST:
        out += [f"  /** {doc} */", f"  {m}?: {TS_HOST[m]};"]
    out += ["}", "",
            "/** Runs agents over one configuration: it holds the agent.run request its options set and the host objects it serves,",
            " * and each run sends one agent.run (the path Agent and IshClient use) with the run's fields on top. `agentName`,",
            " * `currentHistory`, `inheritedSourceData` and `sourceData` are the state a run reads and writes. */",
            "export class Runner {",
            "  agentName: string | undefined;", "  currentHistory: JsonValue[] = [];",
            "  inheritedSourceData: Record<string, string> = {};", "  sourceData: Record<string, string> = {};",
            "  private readonly client: IshClient;", "  private readonly base: JsonObject;", "  private readonly host: Record<string, unknown>;",
            "  private readonly inFlight = new Set<Promise<unknown>>();", "  private closed = false;", "",
            "  /** Builds a runner on the process-wide native library from its options; an omitted option keeps Rust's default. Rust's",
            "   * agent.host_runner.prepare builds the configuration (the base agent.run request) from the plain options and handles;",
            "   * the runner keeps only the host objects it serves. */",
            "  constructor(options: RunnerOptions = {}) {", "    this.client = new IshClient();",
            "    const { model, model_provider, primitives, persistence, context_store, blob_table, object_table, data_plane_policy, secret_masker,",
            f"      policy_engine, lifecycle, workflows, host_subagents, {', '.join(TOP)}, ...config }} = options;",
            "    const store = persistence instanceof PersistenceStore ? persistence : undefined;",
            "    this.base = this.client.agentHostRunnerPrepare({",
            f"      config: config as JsonObject, model_config: normalizeModel(model ?? undefined), {', '.join(TOP)},",
            "      handles: { persistence_handle: store?.handle, blob_table_handle: blob_table?.handle,",
            "        object_table_handle: object_table?.handle, data_policy_handle: data_plane_policy?.handle, secret_masker_handle: secret_masker?.handle },",
            "    } as ops.AgentHostRunnerPrepareRequest).request;",
            "    const [tools, subagents] = runnerPrimitives(primitives ?? {}, host_subagents ?? []);",
            "    this.host = { model_provider, host_persistence: store ? undefined : persistence, context: context_store, policy_engine, lifecycle, tools,",
            "      workflows: Object.values(workflows ?? {}), subagents };",
            "    this.agentName = options.agent_name ?? undefined;",
            "  }", "",
            "  /** The agent.run request of one run: the configuration, the host objects, the runner's state and the run's own fields. */",
            "  private request(run: RunnerRunRequest): Partial<AgentRequest> {",
            "    return omitUndefined({ ...this.base, ...this.host, agent_name: this.agentName, initial_source_data: { ...this.sourceData },",
            "      inherited_source_data: { ...this.inheritedSourceData }, ...omitUndefined({ ...run }) }) as Partial<AgentRequest>;",
            "  }", "",
            "  /** One run's AgentCall: Rust's agent.request.compose plans it when it starts (the path Agent and IshClient use). */",
            "  private call(run: RunnerRunRequest): AgentCall {",
            "    if (this.closed) throw new Error(\"the runner is closed\");",
            "    const request = this.request(run);",
            "    return new AgentCall(() => composeAgentRequest(request), { lifecycle: request.lifecycle, policy_engine: request.policy_engine });",
            "  }", "",
            "  /** The result of a finished run, whose history becomes `currentHistory`. */",
            "  private finish(result: AgentResult): AgentResult {",
            "    this.currentHistory = result.history;", "    return result;", "  }", "",
            "  /** Tracks an asynchronous run until it settles (`close` waits for it). */",
            "  private track(pending: Promise<JsonObject>): Promise<AgentResult> {",
            "    const run = pending.then((result) => this.finish(result as AgentResult));", "    this.inFlight.add(run);",
            "    const done = () => this.inFlight.delete(run);", "    run.then(done, done);", "    return run;", "  }", "",
            "  /** One agent.run, blocking: its host callbacks run on this thread. `token` (IshClient.createCancellationToken) cancels it. */",
            "  run(request: RunnerRunRequest, token?: bigint): AgentResult {",
            "    return this.finish(this.call(request).run(token));", "  }", "",
            "  /** The same run as `run`, asynchronous: host callbacks may return promises. `signal` cancels it. */",
            "  runAsync(request: RunnerRunRequest, signal?: AbortSignal): Promise<AgentResult> {",
            "    return this.track(this.call(request).runAsync(signal));", "  }", "",
            "  /** The run's events, blocking: an iterable over Rust's pull stream (the run starts at the first iteration). */",
            "  stream(request: RunnerRunRequest, token?: bigint): AgentStream {",
            "    return this.call(request).stream(token);", "  }", "",
            "  /** The run's events, asynchronously: host callbacks may return promises. `signal` cancels the run. */",
            "  streamAsync(request: RunnerRunRequest, signal?: AbortSignal): AsyncAgentStream {",
            "    return this.call(request).streamAsync(signal);", "  }", "",
            "  /** Stops new runs; with `wait` (the default) it resolves once the asynchronous runs in flight have finished. */",
            "  async close(wait = true): Promise<void> {", "    this.closed = true;",
            "    if (wait) for (const run of [...this.inFlight]) await run.catch(() => undefined);", "  }", "}", "",
            "/** A runner's primitives: its tools, and its subagents after the host subagents. */",
            "function runnerPrimitives(primitives: NonNullable<RunnerOptions[\"primitives\"]>, hostSubagents: HostSubagent[]): [Tool[], Array<SubagentDefinition | HostSubagent | Subagent>] {",
            "  const tools: Tool[] = [];", "  const subagents: Array<SubagentDefinition | HostSubagent | Subagent> = [...hostSubagents];",
            "  for (const [name, primitive] of Object.entries(primitives)) {",
            "    if (primitive instanceof Tool) tools.push(primitive);",
            "    else if (primitive instanceof SubagentDefinition || primitive instanceof HostSubagent || primitive instanceof Subagent) subagents.push(primitive);",
            "    else throw new TypeError(`primitive '${name}' is a Tool, SubagentDefinition, HostSubagent or Subagent`);",
            "  }", "  return [tools, subagents];", "}", ""]
    return "\n".join(out)


# ---------------------------------------------------------------------------------------------------------------------
# C#
# ---------------------------------------------------------------------------------------------------------------------

CS_HOST = {"model": "ModelConfig", "model_provider": "HostModelProvider", "primitives": "IReadOnlyDictionary<string, object>", "persistence": "object",
           "context_store": "ContextStore", "blob_table": "BlobTable", "object_table": "ObjectTable",
           "data_plane_policy": "DataPlanePolicy", "secret_masker": "SecretMasker",
           "workflows": "IReadOnlyDictionary<string, Tool>", "host_subagents": "IReadOnlyList<HostSubagent>"}
CS_POLICY = [("PolicyEngine", "Func<JsonElement, object?>", "The host policy engine (blocking) answering Rust policy decisions."),
             ("PolicyEngineAsync", "Func<JsonElement, CancellationToken, ValueTask<object?>>",
              "The asynchronous host policy engine (serves instead of PolicyEngine when both are set).")]
CS_RESULT = {"str": "string", "int": "long", "num": "double", "bool": "bool", "messages": "IReadOnlyList<ChatMessage>",
             "usages": "IReadOnlyList<JsonElement>", "object": "JsonElement"}


def _cs_members(spec, props_list):
    from targets import csharp_agent
    props = check(spec)
    rows = []
    for p in props_list:
        t = csharp_agent.RUN_TYPES.get(p) or csharp_agent.host_type(props[p])
        rows.append((p, pascal(p), t))
    return rows


def csharp(spec, banner: str) -> str:
    cfg, run = _cs_members(spec, CONFIG), _cs_members(spec, RUN)
    out = [banner, "#nullable enable", "", "using System;", "using System.Collections.Generic;", "using System.Linq;", "using System.Text.Json;",
           "using System.Text.Json.Serialization;", "using System.Threading;", "using System.Threading.Tasks;", "", "namespace Ish.Harness;", "",
           "/// <summary>The result of one Runner run: Rust's agent.run response. An absent cost flag is true.</summary>",
           "public sealed record AgentResult", "{"]
    for n, k, d in RESULT:
        t = CS_RESULT[k]
        init = {"str": ' = "";', "messages": " = [];", "usages": " = [];", "object": ""}.get(k, "")
        if k == "bool":
            init = " = true;"
        out += [f'    [JsonPropertyName("{n}")]', f"    public {t} {pascal(n)} {{ get; init; }}{init}", ""]
    out[-1:] = ["}", ""]
    out += ["/// <summary>Configures a Runner: the agent.run request fields its runs start from, and the host objects it serves.",
             "/// An unset (null) option keeps Rust's default.</summary>", "public sealed record RunnerOptions", "{"]
    for m, doc in HOST:
        if m == "lifecycle":
            out += [f"    /// <summary>{doc}</summary>", "    public LifecycleHook? Lifecycle { get; init; }", "",
                    "    /// <summary>The asynchronous lifecycle hook (serves instead of Lifecycle when both are set).</summary>",
                    "    public AsyncLifecycleHook? LifecycleAsync { get; init; }", ""]
            continue
        if m == "policy_engine":
            for name, t, d in CS_POLICY:
                out += [f"    /// <summary>{d}</summary>", f"    public {t}? {name} {{ get; init; }}", ""]
            continue
        out += [f"    /// <summary>{doc}</summary>", f"    public {CS_HOST[m]}? {pascal(m)} {{ get; init; }}", ""]
    for p, n, t in cfg:
        out += [f"    public {t}? {n} {{ get; init; }}", ""]
    out[-1:] = ["}", ""]
    out += ["/// <summary>One Runner run: the agent.run request fields of the run, over the runner's configuration. An unset (null) field",
            "/// keeps the runner's value, else Rust's default.</summary>", "public sealed record RunnerRunRequest", "{"]
    for p, n, t in run:
        out += [f"    public {t}? {n} {{ get; init; }}", ""]
    for name, t, d in CS_POLICY:
        out += [f"    /// <summary>{d}</summary>", f"    public {t}? {name} {{ get; init; }}", ""]
    out[-1:] = ["}", ""]
    out += ["/// <summary>Runs agents over one configuration: it holds the agent.run request its options set and the host objects it",
            "/// serves, and each run sends one agent.run (the path Agent and IshClient use) with the run's fields on top.",
            "/// AgentName, CurrentHistory, InheritedSourceData and SourceData are the state a run reads and writes.</summary>",
            "public sealed class Runner : IDisposable", "{",
            "    /// <summary>The agent name the runs use.</summary>", "    public string? AgentName { get; set; }",
            "    /// <summary>The history of the last finished run.</summary>",
            "    public IReadOnlyList<ChatMessage> CurrentHistory { get; set; } = [];",
            "    /// <summary>The inherited register data the runs start from.</summary>",
            "    public IReadOnlyDictionary<string, string> InheritedSourceData { get; set; } = new Dictionary<string, string>();",
            "    /// <summary>The register data the runs start from.</summary>",
            "    public IReadOnlyDictionary<string, string> SourceData { get; set; } = new Dictionary<string, string>();",
            "    private readonly IshClient client;", "    private readonly AgentRequest defaults;",
            "    private readonly object gate = new();", "    private readonly List<Task> inFlight = [];", "    private bool closed;", "",
            "    /// <summary>Builds a runner on the process-wide native library from its options.</summary>",
            "    public Runner(RunnerOptions? options = null)", "    {", "        options ??= new RunnerOptions();",
            "        client = Functions.ProcessClient;",
            "        // Rust's agent.host_runner.prepare builds the configuration (the base agent.run request) from the plain options",
            "        // and handles; the runner keeps only the host objects it serves.",
            "        var config = JsonSerializer.Deserialize<Dictionary<string, object?>>(JsonSerializer.Serialize(new AgentRequest",
            "        {"]
    out += [f"            {n} = options.{n}," for p, n, _ in cfg if p not in TOP]
    out += ["        }, IshJson.Options), IshJson.Options);",
            "        var prepared = client.AgentHostRunnerPrepare(new AgentHostRunnerPrepareRequest",
            "        {", "            Config = config,", "            ModelConfig = options.Model,"]
    out += [f"            {n} = options.{n}," for p, n, _ in cfg if p in TOP and p != "expected_artifacts"]
    out += ["            ExpectedArtifacts = options.ExpectedArtifacts?.Cast<object?>().ToList(),",
            "            Handles = new AgentHostRunnerPrepareRequestHandles",
            "            {", "                PersistenceHandle = (options.Persistence as PersistenceStore)?.Handle,",
            "                BlobTableHandle = options.BlobTable?.Handle, ObjectTableHandle = options.ObjectTable?.Handle,",
            "                DataPolicyHandle = options.DataPlanePolicy?.Handle, SecretMaskerHandle = options.SecretMasker?.Handle,",
            "            },", "        });",
            "        var request = JsonSerializer.Deserialize<AgentRequest>(JsonSerializer.Serialize(prepared.Request, IshJson.Options), IshJson.Options)! with",
            "        {", "            PolicyEngine = options.PolicyEngine,", "            PolicyEngineAsync = options.PolicyEngineAsync,",
            "            Lifecycle = options.Lifecycle,", "            LifecycleAsync = options.LifecycleAsync,",
            "            Context = options.ContextStore,", "            ModelProvider = options.ModelProvider,",
            "        };", "        request = options.Persistence switch", "        {", "            null => request,",
            "            PersistenceStore => request,",
            "            HostPersistence host => request with { HostPersistence = host },",
            '            var other => throw new ArgumentException($"runner persistence is a PersistenceStore or HostPersistence, not {other.GetType().Name}"),',
            "        };", "        var tools = new List<Tool>();", "        var subagents = new List<object>();",
            "        foreach (var (name, primitive) in (options.Primitives ?? new Dictionary<string, object>()).OrderBy(item => item.Key, StringComparer.Ordinal))",
            "        {", "            switch (primitive)", "            {", "                case Tool tool: tools.Add(tool); break;",
            "                case SubagentDefinition or HostSubagent or Subagent: subagents.Add(primitive); break;",
            '                default: throw new ArgumentException($"primitive \'{name}\' is a Tool, SubagentDefinition, HostSubagent or Subagent, not {primitive.GetType().Name}");',
            "            }", "        }", "        subagents.AddRange(options.HostSubagents ?? []);",
            "        defaults = request with",
            "        {", "            Tools = tools.Count > 0 ? tools : null,",
            "            Workflows = options.Workflows is { Count: > 0 } ? options.Workflows.OrderBy(item => item.Key, StringComparer.Ordinal).Select(item => item.Value).ToList() : null,",
            "            Subagents = subagents.Count > 0 ? subagents : null,", "        };", "        AgentName = options.AgentName;", "    }", "",
            "    private AgentRequest Request(RunnerRunRequest run)", "    {", "        var request = defaults with",
            "        {"]
    out += [f"            {n} = run.{n} ?? defaults.{n}," for _, n, _ in run if n != "AgentName"]
    out += ["            AgentName = run.AgentName ?? AgentName ?? defaults.AgentName,",
            "            PolicyEngine = run.PolicyEngine ?? defaults.PolicyEngine,",
            "            PolicyEngineAsync = run.PolicyEngineAsync ?? defaults.PolicyEngineAsync,", "        };",
            "        if (SourceData.Count > 0) request = request with { InitialSourceData = JsonSerializer.SerializeToElement(SourceData) };",
            "        if (InheritedSourceData.Count > 0) request = request with { InheritedSourceData = JsonSerializer.SerializeToElement(InheritedSourceData) };",
            "        return request;", "    }", "",
            "    private void Begin()", "    {", "        lock (gate)", "        {",
            '            if (closed) throw new InvalidOperationException("the runner is closed");', "        }", "    }", "",
            "    private AgentResult Finish(JsonElement raw)", "    {",
            "        var result = JsonSerializer.Deserialize<AgentResult>(raw.GetRawText(), IshJson.Options)",
            '            ?? throw new IshException("agent.run returned an unexpected response.");',
            "        CurrentHistory = result.History;", "        return result;", "    }", "",
            "    /// <summary>One agent.run, blocking: the runner's host handlers are served synchronously.</summary>",
            "    public AgentResult Run(RunnerRunRequest request, CancellationToken cancellationToken = default)", "    {", "        Begin();",
            "        return Finish(client.Run(Request(request), cancellationToken));", "    }", "",
            "    /// <summary>The same run as Run, asynchronous: its host handlers may be asynchronous.</summary>",
            "    public Task<AgentResult> RunAsync(RunnerRunRequest request, CancellationToken cancellationToken = default)", "    {",
            "        Begin();", "        var pending = client.RunAsync(Request(request), cancellationToken).ContinueWith(task => Finish(task.GetAwaiter().GetResult()),",
            "            CancellationToken.None, TaskContinuationOptions.ExecuteSynchronously, TaskScheduler.Default);",
            "        lock (gate) inFlight.Add(pending);", "        return pending;", "    }", "",
            "    /// <summary>The run's events, blocking: an enumerable over Rust's pull stream (the run starts at the first iteration).</summary>",
            "    public AgentStream Stream(RunnerRunRequest request, CancellationToken cancellationToken = default)", "    {",
            "        Begin();", "        return client.Stream(Request(request), cancellationToken);", "    }", "",
            "    /// <summary>The run's events, asynchronously: its host handlers may be asynchronous.</summary>",
            "    public AsyncAgentStream StreamAsync(RunnerRunRequest request, CancellationToken cancellationToken = default)", "    {",
            "        Begin();", "        return client.StreamAsync(Request(request), cancellationToken);", "    }", "",
            "    /// <summary>Stops new runs; with wait it also waits for the asynchronous runs in flight. Later calls do nothing.</summary>",
            "    public void Close(bool wait = true)", "    {", "        Task[] pending;", "        lock (gate)", "        {",
            "            closed = true;", "            pending = inFlight.ToArray();", "        }",
            "        if (wait) Task.WhenAll(pending.Select(task => task.ContinueWith(_ => { }, TaskScheduler.Default))).GetAwaiter().GetResult();", "    }", "",
            "    /// <summary>Close with wait.</summary>", "    public void Dispose() => Close(true);", "}", ""]
    return "\n".join(out)


# ---------------------------------------------------------------------------------------------------------------------
# Java
# ---------------------------------------------------------------------------------------------------------------------

def _java_members(spec, names):
    from targets import java_agent
    props = check(spec)
    out = []
    defs = spec.schemas["agent.run"]["request_schema"].get("$defs", {})
    for p in names:
        ref = props[p].get("$ref", "").removeprefix("#/$defs/")
        member = defs.get(ref, {}).get("x-ish-string-shorthand")
        # a value type with a string shorthand takes the type, a JSON node or the bare string (IshClient.AgentRequest's overloads)
        jt = f"{ref}|JsonNode|String {member}" if member else java_agent.java_kind(p, props[p])[0]
        out.append((p, java_agent.camel_key(p), jt))
    return out


def _java_setters(cls, members, extra_body=None, target="request"):
    out = []
    for p, m, jt in members:
        body = f"      {target}.{m}(value);" + (extra_body.get(p, "") if extra_body else "")
        for t in ([jt, "JsonNode"] if jt == "java.util.Collection<JsonNode>" else jt.split("|")):
            arg = t.split(" ")[-1] if " " in t else "value"
            t = t.split(" ")[0]
            out += [f"  /** Sets {p}{' by ' + arg if arg != 'value' else ''}. */", f"  public {cls} {m}({t} {arg}) {{",
                    body.replace("(value)", f"({arg})")[2:], "    return this;", "  }", ""]
    return out


def java(spec, banner: str) -> dict[str, str]:
    cfg, run = _java_members(spec, CONFIG), _java_members(spec, RUN)
    head = [banner, "package io.github.ishharness;", "", "import com.fasterxml.jackson.databind.JsonNode;", "import com.fasterxml.jackson.databind.node.ObjectNode;", "import java.util.*;",
            "import java.util.concurrent.CompletableFuture;", ""]
    files = {}
    # AgentResult
    comps = {"str": "String", "int": "long", "num": "double", "bool": "boolean", "messages": "List<ChatMessage>",
             "usages": "List<JsonNode>", "object": "JsonNode"}
    from targets.java_agent import camel_key
    fields = ",\n".join(f"    {comps[k]} {camel_key(n)}" for n, k, _ in RESULT)
    reads = []
    for n, k, d in RESULT:
        node = f'run.path("{n}")'
        reads.append({"str": f'{node}.asText("")', "int": f"{node}.asLong(0)", "num": f"{node}.asDouble(0)",
                      "bool": f"{node}.asBoolean(true)",
                      "messages": f'messages(run.path("{n}"))',
                      "usages": f'nodes(run.path("{n}"))',
                      "object": f'run.has("{n}") ? run.get("{n}").deepCopy() : IshJson.MAPPER.createObjectNode()'}[k])
    files["AgentResult.java"] = "\n".join(head + [
        "/**", " * The result of one Runner run: Rust's agent.run response. An absent cost flag is true.", " *"]
        + [f" * @param {camel_key(n)} the response's {n}" for n, _, _ in RESULT] + [" */",
        "public record AgentResult(", fields, ") {",
        "  static AgentResult of(JsonNode run) {", "    return new AgentResult(", ",\n".join("        " + r for r in reads), "    );", "  }", "",
        "  private static List<ChatMessage> messages(JsonNode items) {", "    List<ChatMessage> out = new ArrayList<>();",
        "    for (JsonNode item : items) out.add(IshJson.MAPPER.convertValue(item, ChatMessage.class));", "    return List.copyOf(out);", "  }", "",
        "  private static List<JsonNode> nodes(JsonNode items) {", "    List<JsonNode> out = new ArrayList<>();",
        "    for (JsonNode item : items) out.add(item.deepCopy());", "    return List.copyOf(out);", "  }", "}", ""])
    # RunnerOptions
    o = head + ["/** Configures a Runner: the agent.run request fields its runs start from, and the host objects it serves. A member left",
                " * unset keeps Rust's default. */", "public final class RunnerOptions {",
                "  private final IshClient.AgentRequest request = new IshClient.AgentRequest();",
                "  private final IshClient.AgentRequest config = new IshClient.AgentRequest();", "  private String agentName;", "",
                "  /** The host objects the runner serves. */", "  IshClient.AgentRequest request() {", "    return request;", "  }", "",
                "  /** The plain options and handles Rust's agent.host_runner.prepare reads. */", "  IshClient.AgentRequest config() {", "    return config;", "  }", "",
                "  String agentName() {", "    return agentName;", "  }", ""]
    o += ["  /** The model: a provider configuration (Rust runs it). */",
          "  public RunnerOptions model(ModelConfig value) {", "    config.model(value);", "    return this;", "  }", "",
          "  /** The model the host serves (a HostModelProvider); used instead of a Rust-side provider. */",
          "  public RunnerOptions modelProvider(HostModelProvider value) {", "    request.modelProvider(value);", "    return this;", "  }", "",
          "  /** The tools and subagents the runner serves, by name. */",
          "  public RunnerOptions primitives(Map<String, ?> value) {",
          "    new TreeMap<String, Object>(value).forEach((name, primitive) -> {", "      switch (primitive) {",
          "        case IshClient.Tool tool -> request.addTool(tool);",
          "        case IshClient.SubagentDefinition subagent -> request.addSubagent(subagent);",
          "        case IshClient.HostSubagent subagent -> request.addSubagent(subagent);",
          "        case IshClient.Subagent subagent -> request.addSubagent(subagent);",
          '        default -> throw new IllegalArgumentException("primitive \'" + name + "\' is a Tool, SubagentDefinition, HostSubagent or Subagent");',
          "      }", "    });", "    return this;", "  }", "",
          "  /** A Rust persistence store. */",
          "  public RunnerOptions persistence(PersistenceStore value) {", "    config.persistenceHandle(value.handle());", "    return this;", "  }", "",
          "  /** A host persistence object. */",
          "  public RunnerOptions persistence(IshClient.HostPersistence value) {", "    request.hostPersistence(value);", "    return this;", "  }", "",
          ]
    for m, cls, call in [("contextStore", "ContextStore", "context(value)"), ("blobTable", "BlobTable", "blobTableHandle(value.handle())"),
                         ("objectTable", "ObjectTable", "objectTableHandle(value.handle())"),
                         ("dataPlanePolicy", "DataPlanePolicy", "dataPolicyHandle(value.handle())"),
                         ("secretMasker", "SecretMasker", "secretMaskerHandle(value.handle())")]:
        target = "request" if m == "contextStore" else "config"
        o += [f"  /** The {cls} the runs use. */", f"  public RunnerOptions {m}({cls} value) {{", f"    {target}.{call};", "    return this;", "  }", ""]
    o += ["  /** The host policy engine every run consults (sync or PolicyEvaluator.Async). */",
          "  public RunnerOptions policyEngine(IshClient.PolicyEvaluator value) {", "    request.policyEngine(value);", "    return this;", "  }", "",
          "  /** The host lifecycle hook every run calls (sync or LifecycleHook.Async): it returns an updated context or null. */",
          "  public RunnerOptions lifecycle(IshClient.LifecycleHook value) {", "    request.lifecycle(value);", "    return this;", "  }", "",
          "  /** The agent-callable workflows, by name. */", "  public RunnerOptions workflows(Map<String, IshClient.Tool> value) {",
          "    request.addWorkflows(new TreeMap<>(value).values());", "    return this;", "  }", "",
          "  /** The subagents the host serves. */", "  public RunnerOptions hostSubagents(Collection<IshClient.HostSubagent> value) {",
          "    request.addSubagents(value);", "    return this;", "  }", ""]
    o += _java_setters("RunnerOptions", cfg, {"agent_name": "\n      this.agentName = value;"}, "config")
    o[-1:] = ["}", ""]
    files["RunnerOptions.java"] = "\n".join(o)
    # RunnerRunRequest
    r = head + ["/** One Runner run: the agent.run request fields of the run, over the runner's configuration. A member left unset keeps",
                " * the runner's value, else Rust's default. */", "public final class RunnerRunRequest {",
                "  private final IshClient.AgentRequest request = new IshClient.AgentRequest();", "",
                "  IshClient.AgentRequest request() {", "    return request;", "  }", ""]
    r += _java_setters("RunnerRunRequest", run)
    r += ["  /** A host policy engine for this run (replaces the runner's; sync or PolicyEvaluator.Async). */",
          "  public RunnerRunRequest policyEngine(IshClient.PolicyEvaluator value) {", "    request.policyEngine(value);", "    return this;", "  }", "}", ""]
    files["RunnerRunRequest.java"] = "\n".join(r)
    # Runner
    n = head + [
        "/** Runs agents over one configuration: it holds the agent.run request its options set and the host objects it serves, and each",
        " * run sends one agent.run (the path Agent and IshClient use) with the run's fields on top. agentName, currentHistory,",
        " * inheritedSourceData and sourceData are the state a run reads and writes. */",
        "public final class Runner implements AutoCloseable {", "  private final IshClient client;", "  private final IshClient.AgentRequest defaults;",
        "  private final Set<CompletableFuture<?>> inFlight = new HashSet<>();", "  private boolean closed;",
        "  private String agentName;", "  private List<ChatMessage> currentHistory = List.of();",
        "  private Map<String, String> inheritedSourceData = Map.of();", "  private Map<String, String> sourceData = Map.of();", "",
        "  /** Builds a runner on the process-wide native library from its options. */", "  public Runner(RunnerOptions options) {",
        "    this.client = Functions.processClient();",
        "    // Rust's agent.host_runner.prepare builds the configuration (the base agent.run request) from the plain options and",
        "    // handles; the runner keeps only the host objects it serves.",
        "    ObjectNode config = options.config().members();", "    ObjectNode prepare = config.deepCopy().retain(" + ", ".join(f'\"{k}\"' for k in TOP) + ");",
        "    prepare.set(\"handles\", config.deepCopy().retain(" + ", ".join(f'\"{k}\"' for k in HANDLES) + "));",
        "    prepare.set(\"model_config\", config.remove(\"model\"));",
        "    config.remove(List.of(" + ", ".join(f'\"{k}\"' for k in TOP + HANDLES) + "));", "    prepare.set(\"config\", config);",
        "    AgentHostRunnerPrepareResponse prepared = client.agentHostRunnerPrepare(IshJson.MAPPER.convertValue(prepare, AgentHostRunnerPrepareRequest.class));",
        "    this.defaults = new IshClient.AgentRequest().extra(prepared.request());", "    this.defaults.overlay(options.request());",
        "    this.agentName = options.agentName();", "  }", "",
        "  /** A runner with every option left to Rust. */", "  public Runner() {", "    this(new RunnerOptions());", "  }", "",
        "  /** The agent name the runs use. */", "  public String agentName() {", "    return agentName;", "  }", "",
        "  /** Sets the agent name the runs use. */", "  public Runner agentName(String value) {", "    this.agentName = value;", "    return this;", "  }", "",
        "  /** The history of the last finished run. */", "  public List<ChatMessage> currentHistory() {", "    return currentHistory;", "  }", "",
        "  /** Sets the history of the last finished run. */", "  public Runner currentHistory(List<ChatMessage> value) {",
        "    this.currentHistory = List.copyOf(value);", "    return this;", "  }", "",
        "  /** The inherited register data the runs start from. */", "  public Map<String, String> inheritedSourceData() {", "    return inheritedSourceData;", "  }", "",
        "  /** Sets the inherited register data the runs start from. */", "  public Runner inheritedSourceData(Map<String, String> value) {",
        "    this.inheritedSourceData = Map.copyOf(value);", "    return this;", "  }", "",
        "  /** The register data the runs start from. */", "  public Map<String, String> sourceData() {", "    return sourceData;", "  }", "",
        "  /** Sets the register data the runs start from. */", "  public Runner sourceData(Map<String, String> value) {",
        "    this.sourceData = Map.copyOf(value);", "    return this;", "  }", "",
        "  private IshClient.AgentRequest request(RunnerRunRequest run) {", "    IshClient.AgentRequest request = defaults.copy();",
        "    if (agentName != null) request.agentName(agentName);",
        "    if (!sourceData.isEmpty()) request.initialSourceData(IshJson.MAPPER.valueToTree(sourceData));",
        "    if (!inheritedSourceData.isEmpty()) request.inheritedSourceData(IshJson.MAPPER.valueToTree(inheritedSourceData));",
        "    request.overlay(run.request());", "    return request;", "  }", "",
        "  private synchronized void begin() {", '    if (closed) throw new IllegalStateException("the runner is closed");', "  }", "",
        "  private AgentResult finish(JsonNode run) {", "    AgentResult result = AgentResult.of(run);", "    currentHistory = result.history();",
        "    return result;", "  }", "",
        "  /** One agent.run, blocking: the runner's host handlers are served synchronously. */",
        "  public AgentResult run(RunnerRunRequest request) {", "    begin();", "    return finish(client.run(request(request)));", "  }", "",
        "  /** run with a cancellation token. */",
        "  public AgentResult run(RunnerRunRequest request, IshClient.CancellationToken token) {", "    begin();",
        "    return finish(client.run(request(request), token));", "  }", "",
        "  /** The same run as run, asynchronous: its host handlers may be asynchronous. */",
        "  public CompletableFuture<AgentResult> runAsync(RunnerRunRequest request) {", "    begin();",
        "    return track(client.runAsync(request(request)).thenApply(this::finish));", "  }", "",
        "  /** runAsync with a cancellation token. */",
        "  public CompletableFuture<AgentResult> runAsync(RunnerRunRequest request, IshClient.CancellationToken token) {", "    begin();",
        "    return track(client.runAsync(request(request), token).thenApply(this::finish));", "  }", "",
        "  private CompletableFuture<AgentResult> track(CompletableFuture<AgentResult> pending) {", "    synchronized (this) {", "      inFlight.add(pending);", "    }",
        "    pending.whenComplete((result, error) -> {", "      synchronized (this) {", "        inFlight.remove(pending);", "      }", "    });", "    return pending;", "  }", "",
        "  /** The run's events, blocking: a pull stream over Rust's agent stream (the run starts at the first read). */",
        "  public IshClient.AgentStream stream(RunnerRunRequest request) {", "    begin();", "    return client.stream(request(request));", "  }", "",
        "  /** stream with a cancellation token. */",
        "  public IshClient.AgentStream stream(RunnerRunRequest request, IshClient.CancellationToken token) {", "    begin();",
        "    return client.stream(request(request), token);", "  }", "",
        "  /** The run's events, asynchronously: its host handlers may be asynchronous. */",
        "  public AsyncAgentStream streamAsync(RunnerRunRequest request) {", "    begin();", "    return client.streamAsync(request(request));", "  }", "",
        "  /** streamAsync with a cancellation token. */",
        "  public AsyncAgentStream streamAsync(RunnerRunRequest request, IshClient.CancellationToken token) {", "    begin();",
        "    return client.streamAsync(request(request), token);", "  }", "",
        "  /** Stops new runs; with wait it also waits for the asynchronous runs in flight. Later calls do nothing. */",
        "  public void close(boolean wait) {", "    List<CompletableFuture<?>> pending;", "    synchronized (this) {", "      closed = true;",
        "      pending = new ArrayList<>(inFlight);", "    }", "    if (wait) pending.forEach(future -> future.handle((result, error) -> null).join());", "  }", "",
        "  /** close with wait. */", "  @Override", "  public void close() {", "    close(true);", "  }", "}", ""]
    files["Runner.java"] = "\n".join(n)
    return files


# ---------------------------------------------------------------------------------------------------------------------
# Python (the spec item {"generated": "runner_types"} of python_spec/api/ish.primitives.runner.json)
# ---------------------------------------------------------------------------------------------------------------------

PY_HOST = {"model": "Any", "model_provider": "Optional[HostModelProvider]", "primitives": "Optional[dict[str, Any]]", "persistence": "Optional[Any]",
           "context_store": "Optional[Any]", "blob_table": "Optional[Any]", "object_table": "Optional[Any]",
           "data_plane_policy": "Optional[Any]", "secret_masker": "Optional[Any]",
           "policy_engine": "Optional[Callable[[dict[str, Any]], Any]]", "workflows": "Optional[dict[str, Any]]",
           "host_subagents": "Optional[list[Any]]", "lifecycle": "Optional[Callable[[dict[str, Any]], Any]]"}


def _py_annotation(schema: dict) -> str:
    t = schema.get("type")
    kinds = [t] if isinstance(t, str) else list(t or [])
    kinds = [k for k in kinds if k != "null"]
    if len(kinds) != 1:
        return "Optional[Any]"
    kind = kinds[0]
    if kind == "array":
        return "Optional[list[str]]" if (schema.get("items") or {}).get("type") == "string" else "Optional[list[Any]]"
    return {"string": "Optional[str]", "integer": "Optional[int]", "number": "Optional[float]", "boolean": "Optional[bool]",
            "object": "Optional[dict[str, Any]]"}[kind]


def python_types(spec) -> list[str]:
    props = check(spec)
    out = ["@dataclass(slots=True)", "class RunnerOptions:",
           '    """Configures a Runner: the agent.run request fields its runs start from, and the host objects it serves.',
           '    An unset (None) option keeps Rust\'s default."""', ""]
    out += [f"    {m}: {PY_HOST[m]} = None" for m, _ in HOST]
    out += [f"    {p}: {_py_annotation(props[p])} = None" for p in CONFIG]
    out += ["", "", "@dataclass(slots=True)", "class RunnerRunRequest:",
            '    """One Runner run: the agent.run request fields of the run, over the runner\'s configuration. An unset (None)',
            '    field keeps the runner\'s value, else Rust\'s default."""', ""]
    out += [f"    {p}: {_py_annotation(props[p])} = None" for p in RUN]
    out += [f"    {m}: {PY_HOST[m]} = None" for m, _ in RUN_HOST]
    names = ", ".join(f"self.{p}" for p in RUN + [m for m, _ in RUN_HOST])
    out += ["", "    def _arguments(self) -> tuple:", '        """The fields in the order of Runner._prepare_run."""', f"        return ({names},)"]
    return out
