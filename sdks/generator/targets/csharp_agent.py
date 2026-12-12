"""C# host-side agent adapter (Gen1, Gen1b, Gen2, Gen5): the code that used to live in the conformance shim.

Emitted into sdks/csharp/ish/Agent.g.cs (namespace Ish.Harness):
  * the typed request: AgentRunRequest (tools carry executors, subagents carry host handlers; its model is the generated ModelConfig), AgentTool,
    AgentSubagent, ContextOffloadOptions (lifecycle observers are the schema-generated LifecycleObserver). Members come from the `agent.run` request schema (a
    scalar maps to its C# type, an open object or list of objects stays a JsonElement);
  * AgentToolTable: the tool table, `registered_tools`, and the reserved host-subagent dispatch (names and error
    wording from the `agent_run` family of host-callbacks.json);
  * IshClient.Run / RunAsync / Stream / StreamAsync (IAsyncEnumerable) and the *WithPolicy variants, over the
    completion entry point ish_ffi_agent_run_completion_v2;
  * Agent and ModelCascade;
  * the data-plane policy engine binding (partial of the generated DataPlanePolicy facade).

Nothing here decides anything Rust decides: Rust plans the request (context tools, skill prompt, host subagents) and
validates it. This code moves members to schema names, routes each callback to the delegate the host supplied,
propagates delegation to nested runs and encodes results.
"""

from __future__ import annotations

from spec import BANNER, pascal

NS = "Ish.Harness"

# Members that stay JsonElement because their schema is an open object or a list of objects. Everything else maps
# by type: string/enum -> string, integer -> long, number -> double, boolean -> bool, array of strings -> IReadOnlyList<string>.
RUN_SKIP = {"host_subagents", "registered_tools", "host_persistence"}  # computed from the tool table / IHostPersistence, never set raw
RUN_TYPES = {
    "tools": "IReadOnlyList<AgentTool>",
    # agent-callable workflows: host tools Rust plans after `tools` and reports with entity_type "workflow"
    "workflows": "IReadOnlyList<AgentTool>",
    "subagents": "IReadOnlyList<AgentSubagent>",
    # the schema-generated $defs/ModelConfig type, the same type ModelProviders returns
    "model": "ModelConfig",
    "speculative_draft_model": "ModelConfig",
    # the schema-generated $defs/LifecycleObserver type, the same type metrics.observer and otel.exporter.observer return
    "lifecycle_observers": "IReadOnlyList<LifecycleObserver>",
    "context_offload": "ContextOffloadOptions",
}
NAME_OVERRIDES = {"offload_dir": "OffloadDirectory"}
# Members the old SDK exposed that the schema does not list (the schema object is open there).

# Types the Rust schema owns the shape of, but that the host record names itself.
HOST_NAMES = ["AgentRunRequest", "AgentTool", "AgentSubagent", "ContextOffloadOptions", "Agent",
              "ModelCascade", "IAgentContext", "AgentToolTable", "HostJson", "DataPlanePolicyError", "LifecycleHook", "AsyncLifecycleHook", "HostModelProvider",
              "AgentDelegation", "IHostPersistence", "HostPersistenceCall", "HostPersistenceHooks"]


def host_type(schema) -> str:
    t = schema.get("type") if isinstance(schema, dict) else None
    ts = [t] if isinstance(t, str) else list(t or [])
    nonnull = [x for x in ts if x != "null"]
    if len(nonnull) == 1:
        k = nonnull[0]
        if k == "string":
            return "string"
        if k == "integer":
            return "long"
        if k == "number":
            return "double"
        if k == "boolean":
            return "bool"
        if k == "array" and (schema.get("items") or {}).get("type") == "string":
            return "IReadOnlyList<string>"
    return "JsonElement"


def record(name, props, required, types=None, extras=(), skip=(), doc="", open_=True, trailer=()):
    """A host record: one init member per schema property, wire name pinned with JsonPropertyName."""
    types = types or {}
    rows, used = [], set()
    for pname in sorted(props):
        if pname in skip:
            continue
        cname = NAME_OVERRIDES.get(pname, pascal(pname))
        used.add(cname)
        ct = types.get(pname) or host_type(props[pname])
        req = pname in required
        if req:
            rows.append(f'    [JsonPropertyName("{pname}")]\n    public required {ct} {cname} {{ get; init; }}')
        else:
            rows.append(f'    [JsonPropertyName("{pname}"), JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]\n'
                        f'    public {ct}? {cname} {{ get; init; }}')
    for pname, ct in extras:
        cname = pascal(pname)
        if cname in used or pname in props:
            raise SystemExit(f"{name}: extra member {pname} is already in the schema")
        rows.append(f'    [JsonPropertyName("{pname}"), JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]\n'
                    f'    public {ct} {cname} {{ get; init; }}')
    if open_:
        rows.append("    /// <summary>Members the schema does not name; they are sent as given.</summary>\n"
                    "    [JsonExtensionData]\n    public IDictionary<string, JsonElement>? AdditionalProperties { get; init; }")
    rows += list(trailer)
    return [f"/// <summary>{doc}</summary>", f"public sealed record {name}", "{", "\n\n".join(rows), "}", ""]


RUNTIME = '''\
/// <summary>The reserved tool-callback name Rust uses for one host subagent invocation (host-callbacks.json).</summary>
/// <summary>The delegation state (Rust's delegation object) of the host subagent call running on this flow. An agent run
/// started under it forwards it to Rust, which enforces the depth and cycle rules.</summary>
public static class AgentDelegation
{
    internal const string HostSubagentCallbackName = "@HOST@";
    internal const string SubagentSelector = "@SELECTOR@";
    internal const string DelegationMember = "delegation";
    internal const string HostPersistenceCallbackName = "@PERSIST@";
    internal const string HostPersistenceMember = "@PERSIST_MEMBER@";

    /// <summary>Delegation of the host subagent invocation running on this flow; a nested run forwards it unchanged.</summary>
    internal static readonly AsyncLocal<JsonNode?> Current = new();

    /// <summary>Runs this flow with delegation until the result is disposed, which restores the previous one.</summary>
    public static IDisposable WithDelegation(JsonNode? delegation)
    {
        var previous = Current.Value;
        Current.Value = delegation?.DeepClone();
        return new Scope(previous);
    }

    /// <summary>The delegation in effect on this flow (set by a host subagent call or WithDelegation), or null.</summary>
    public static JsonNode? DelegationFromContext() => Current.Value?.DeepClone();

    private sealed class Scope(JsonNode? previous) : IDisposable
    {
        private int _disposed;

        public void Dispose()
        {
            if (Interlocked.Exchange(ref _disposed, 1) == 0) Current.Value = previous;
        }
    }
}

/// <summary>JSON encoding of values the host returns to Rust: snake_case member names, null members omitted.</summary>
internal static class HostJson
{
    public static readonly JsonSerializerOptions Options = new()
    {
        DefaultIgnoreCondition = JsonIgnoreCondition.WhenWritingNull,
        PropertyNamingPolicy = JsonNamingPolicy.SnakeCaseLower,
        Encoder = System.Text.Encodings.Web.JavaScriptEncoder.UnsafeRelaxedJsonEscaping,
        Converters = { new NonFiniteDouble() },
    };

    /// <summary>A tool result as the text Rust receives: strings travel as they are, anything else as JSON.</summary>
    public static string Text(object? value) => value as string ?? JsonSerializer.Serialize(value, Options);

    public static JsonElement Element(object? value) => JsonSerializer.SerializeToElement(value, Options);
}

/// <summary>Anything that can be mounted as the run's context: its Rust handle, and the directory it persists to.</summary>
public interface IAgentContext
{
    /// <summary>The Rust context handle (Rust resolves the storage directory from it).</summary>
    string Handle { get; }
}

public sealed partial class ContextStore : IAgentContext;

/// <summary>The tool table of one run: the host executors by tool name, the host subagent handlers by name, and
/// the dispatch Rust's tool callback goes through.</summary>
public sealed class AgentToolTable
{
    private readonly Dictionary<string, Func<JsonElement, CancellationToken, ValueTask<object?>>> _tools = new(StringComparer.Ordinal);
    private readonly Dictionary<string, Func<JsonElement, CancellationToken, ValueTask<object?>>> _hostSubagents = new(StringComparer.Ordinal);
    private readonly IHostPersistence? _persistence;

    /// <summary>Collects the executors and handlers of a request (tools, then workflows). The first declaration of a
    /// name wins (Rust rejects duplicates).</summary>
    public AgentToolTable(AgentRunRequest request)
    {
        ArgumentNullException.ThrowIfNull(request);
        foreach (var tool in (request.Tools ?? []).Concat(request.Workflows ?? []))
            if (HostCallback.Either(tool.Execute, tool.ExecuteAsync) is { } execute) _tools.TryAdd(tool.Name, execute);
        foreach (var subagent in request.Subagents ?? [])
            if (HostCallback.Either(subagent.HostExecute, subagent.HostExecuteAsync) is { } execute) _hostSubagents.TryAdd(subagent.Name, execute);
        _persistence = request.HostPersistence;
    }

    /// <summary>The tool names Rust must route to the host (the `@REGISTERED@` member of the request).</summary>
    public IReadOnlyList<string> RegisteredTools => [.. _tools.Keys];

    /// <summary>The host subagents, in declaration order of the request.</summary>
    public IReadOnlyCollection<string> HostSubagents => _hostSubagents.Keys;

    /// <summary>True when Rust has nothing to call back for tools.</summary>
    public bool IsEmpty => _tools.Count == 0 && _hostSubagents.Count == 0 && _persistence is null;

    /// <summary>Runs one tool request and returns the result text. A host subagent invocation (the reserved name)
    /// is routed by its `@SELECTOR@` and its delegation is made ambient for nested runs while the handler runs; a host
    /// persistence hook call (the other reserved name) goes to the matching method of the request's IHostPersistence.
    /// cancellationToken fires when Rust abandons the request or the run is cancelled. In a blocking call (blocking true)
    /// a handler must answer synchronously: one whose task is still pending when it returns fails the call with Rust's
    /// async_handler_in_sync_call.</summary>
    public async Task<string> DispatchAsync(string name, JsonElement arguments, CancellationToken cancellationToken, bool blocking = false)
    {
        if (name == AgentDelegation.HostPersistenceCallbackName)
        {
            var call = arguments.Deserialize<HostPersistenceCall>(IshJson.Options) ?? throw new IshException("invalid host persistence call");
            var persistence = _persistence ?? throw new IshException($"no host persistence object for hook '{call.Hook}'");
            return HostJson.Text(await AgentCompletion.Settled(call.Hook switch
            {
@PERSIST_SWITCH@
                _ => throw new IshException($"unknown host persistence hook '{call.Hook}'"),
            }, blocking).ConfigureAwait(false));
        }
        Func<JsonElement, CancellationToken, ValueTask<object?>>? execute;
        var reserved = name == AgentDelegation.HostSubagentCallbackName;
        if (reserved)
        {
            var subagent = arguments.TryGetProperty(AgentDelegation.SubagentSelector, out var selected) ? selected.GetString() ?? "" : "";
            if (!_hostSubagents.TryGetValue(subagent, out execute)) throw new IshException($"host subagent '{subagent}' is not registered");
        }
        else if (!_tools.TryGetValue(name, out execute)) throw new IshException(@MISSING@);
        // An async method restores the ambient delegation when it returns.
        if (reserved && arguments.TryGetProperty(AgentDelegation.DelegationMember, out var delegation) && delegation.ValueKind == JsonValueKind.Object)
            AgentDelegation.Current.Value = JsonNode.Parse(delegation.GetRawText());
        return HostJson.Text(await AgentCompletion.Settled(execute(arguments, cancellationToken), blocking).ConfigureAwait(false));
    }
}

/// <summary>Every host handler kind takes a synchronous delegate and an asynchronous one; the run serves both through one
/// asynchronous form (a synchronous answer is an already completed task). When both are set the asynchronous one serves.</summary>
public static class HostCallback
{
    /// <summary>A synchronous decision delegate as the asynchronous form.</summary>
    public static Func<JsonElement, CancellationToken, ValueTask<object?>> Lift(Func<JsonElement, object?> decide) =>
        (request, _) => ValueTask.FromResult(decide(request));

    /// <summary>A synchronous handler as the asynchronous form.</summary>
    public static Func<JsonElement, CancellationToken, ValueTask<object?>> Lift(Func<JsonElement, CancellationToken, object?> handler) =>
        (request, token) => ValueTask.FromResult(handler(request, token));

    /// <summary>The handler of a pair: the asynchronous one, or the synchronous one lifted, or null.</summary>
    public static Func<JsonElement, CancellationToken, ValueTask<object?>>? Either(Func<JsonElement, CancellationToken, object?>? handler,
        Func<JsonElement, CancellationToken, ValueTask<object?>>? asyncHandler) =>
        asyncHandler ?? (handler is null ? null : Lift(handler));

    internal static Func<JsonElement, CancellationToken, ValueTask<object?>>? Model(HostModelProvider? model, AsyncHostModelProvider? asyncModel) =>
        asyncModel is not null ? (request, token) => asyncModel(request, token) : model is null ? null : (request, token) => ValueTask.FromResult(model(request, token));
}

/// <summary>The completion-mode handler names and kind bits of ish_ffi_agent_run_completion_v2 (ish.h): the tool
/// requests arrive under their tool names, the others under these reserved names.</summary>
internal static class AgentCompletion
{
    public const string PolicyDecision = "__ish_policy_decision", Lifecycle = "__ish_lifecycle", Model = "__ish_model", DraftModel = "__ish_draft_model";
    public const uint PolicyDecisionBit = 1, LifecycleBit = 2, ModelBit = 4, DraftModelBit = 16;

    /// <summary>A handler's task: in a blocking call a pending one is refused (the kernel then calls
    /// ish_ffi_callback_reject_async and Rust ends the call with async_handler_in_sync_call).</summary>
    internal static ValueTask<T> Settled<T>(ValueTask<T> task, bool blocking) =>
        blocking && !task.IsCompleted ? throw new Kernel.AsyncHandlerInSyncCall() : task;
}

public sealed partial class IshClient
{
@CLIENT_FORMS@
    // One run through ish_ffi_agent_run_completion_v2: every host request (tools, host subagents, host persistence,
    // policy decisions, lifecycle events, model calls) is served asynchronously by the kernel's completion dispatcher with
    // its own token, which Rust's `__ish_cancel` notice and cancellationToken cancel. A token already cancelled is
    // refused by Rust (stream_cancelled).
    private JsonElement Execute(AgentRunRequest request, Func<JsonElement, CancellationToken, ValueTask<object?>>? policy, bool blocking,
        CancellationToken cancellationToken)
    {
        ArgumentNullException.ThrowIfNull(request);
        var payload = IshJson.Bytes(AgentPayload(request));
        var table = new AgentToolTable(request);
        var lifecycle = request.LifecycleAsync is { } asyncHook ? (Func<JsonElement, CancellationToken, ValueTask<JsonElement?>>)((input, _) => asyncHook(input))
            : request.Lifecycle is { } hook ? (input, _) => ValueTask.FromResult(hook(input)) : null;
        var model = HostCallback.Model(request.ModelCallback, request.ModelCallbackAsync);
        var draft = HostCallback.Model(request.DraftModelCallback, request.DraftModelCallbackAsync);
        var bits = (policy is null ? 0 : AgentCompletion.PolicyDecisionBit) | (lifecycle is null ? 0 : AgentCompletion.LifecycleBit)
            | (model is null ? 0 : AgentCompletion.ModelBit) | (draft is null ? 0 : AgentCompletion.DraftModelBit);
        async Task<string?> Serve(string name, string args, CancellationToken token)
        {
            var input = IshJson.Parse(args);
            return name switch
            {
                AgentCompletion.PolicyDecision when policy is not null => HostJson.Text(await AgentCompletion.Settled(policy(input, token), blocking).ConfigureAwait(false)),
                AgentCompletion.Lifecycle when lifecycle is not null => (await AgentCompletion.Settled(lifecycle(input, token), blocking).ConfigureAwait(false))?.GetRawText(),
                AgentCompletion.Model when model is not null => HostJson.Text(await AgentCompletion.Settled(model(input, token), blocking).ConfigureAwait(false)),
                AgentCompletion.DraftModel when draft is not null => HostJson.Text(await AgentCompletion.Settled(draft(input, token), blocking).ConfigureAwait(false)),
                _ => await table.DispatchAsync(name, input, token, blocking).ConfigureAwait(false),
            };
        }
        return Complete(Serve, cancellationToken, (user, token) => K.Lib.AgentRunCompletionV2(payload, user, token, 0, bits));
    }

    /// <summary>The raw `agent.run` payload: the request's members under their schema names. Subagents with a host
    /// handler are declared in `host_subagents` (Rust dispatches them through the tool callback), an attached context
    /// is declared by handle (Rust mounts its tools and prompt), and the ambient delegation is forwarded to a nested run.</summary>
    public static JsonObject AgentPayload(AgentRunRequest request)
    {
        ArgumentNullException.ThrowIfNull(request);
        var payload = JsonSerializer.SerializeToNode(request, IshJson.Options)?.AsObject() ?? throw new IshException("could not serialize the agent request");
        var subagents = request.Subagents ?? [];
        var host = subagents.Where(subagent => subagent.IsHost).ToArray();
        if (host.Length > 0)
        {
            var native = subagents.Where(subagent => !subagent.IsHost).ToArray();
            if (native.Length == 0) payload.Remove("subagents");
            else payload["subagents"] = JsonSerializer.SerializeToNode(native, IshJson.Options);
            payload["host_subagents"] = new JsonArray(host.Select(subagent =>
            {
                var descriptor = new JsonObject { ["name"] = subagent.Name };
                if (subagent.Description is not null) descriptor["description"] = subagent.Description;
                if (subagent.ReturnDirect.HasValue) descriptor["return_direct"] = subagent.ReturnDirect.Value;
                if (subagent.RequiresApproval.HasValue) descriptor["requires_approval"] = subagent.RequiresApproval.Value;
                return (JsonNode?)descriptor;
            }).ToArray());
        }
        if (request.DraftModelCallback is not null || request.DraftModelCallbackAsync is not null)
            payload["speculative_draft_model"] = new JsonObject { ["host"] = true };
        if (request.HostPersistence is { } persistence)
            payload[AgentDelegation.HostPersistenceMember] =
                new JsonObject { ["hooks"] = new JsonArray(HostPersistenceHooks.Implemented(persistence).Select(hook => (JsonNode?)JsonValue.Create(hook)).ToArray()) };
        if (request.Context is { } context)
        {
            if (!payload.ContainsKey("context_handle")) payload["context_handle"] = context.Handle;
        }
        // Rust rejects a model call to a tool without a host callback before it reaches the host.
        payload["@REGISTERED@"] = new JsonArray(new AgentToolTable(request).RegisteredTools.Select(tool => (JsonNode?)JsonValue.Create(tool)).ToArray());
        if (!payload.ContainsKey(AgentDelegation.DelegationMember) && AgentDelegation.Current.Value is { } delegation)
            payload[AgentDelegation.DelegationMember] = delegation.DeepClone();
        return payload;
    }

}

@AGENT_CLASS@
    /// <summary>The resume claim of a snapshot in the agent's persistence store (`persistence.snapshot.get_resume_claim`
    /// on PersistenceHandle), or null when none is recorded.</summary>
    public PersistenceSnapshotGetResumeClaimResponseClaim? GetResumeClaim(string snapshotId) =>
        _client.PersistenceSnapshotGetResumeClaim(new PersistenceSnapshotGetResumeClaimRequest { Handle = _request.PersistenceHandle!, SnapshotId = snapshotId }).Claim;

    /// <summary>Reconciles an interrupted resume of a snapshot in the agent's persistence store
    /// (`persistence.snapshot.reconcile_resume` on PersistenceHandle): resolution "retry" or "completed", as Rust validates
    /// it; safeToRetry is omitted when null. Returns whether Rust reconciled a claim.</summary>
    public bool ReconcileResume(string snapshotId, string resolution, bool processStopped, bool? safeToRetry = null) => _client.Invoke(Ops.PersistenceSnapshotReconcileResume,
        HostJson.Element(new { handle = _request.PersistenceHandle, snapshotId, resolution, processStopped, safeToRetry })).Deserialize<PersistenceSnapshotReconcileResumeResponse>(IshJson.Options)!.Reconciled;

}

/// <summary>Ordered provider fallback: Rust normalizes the provider list once (`model.cascade.normalize`).</summary>
public sealed class ModelCascade
{
    private readonly JsonElement _providers;

    /// <summary>Normalizes the providers with a client the cascade opens and closes itself.</summary>
    public ModelCascade(IEnumerable<ModelConfig> providers) : this(null, providers)
    {
    }

    /// <summary>Normalizes the providers with the given client, or with a temporary one when null.</summary>
    public ModelCascade(IshClient? client, IEnumerable<ModelConfig> providers)
    {
        ArgumentNullException.ThrowIfNull(providers);
        var own = client is null ? new IshClient() : null;
        try
        {
            var normalized = (client ?? own!).ModelCascadeNormalize(new ModelCascadeNormalizeRequest
            {
                Providers = providers.Select(provider => JsonSerializer.SerializeToElement(provider ?? throw new ArgumentNullException(nameof(providers)), IshJson.Options)
                    .Deserialize<Dictionary<string, object?>>(IshJson.Options)!).ToArray(),
            });
            _providers = JsonSerializer.SerializeToElement(normalized.Providers, IshJson.Options);
        }
        finally { own?.Dispose(); }
    }

    /// <summary>A model whose `providers` are the normalized cascade.</summary>
    public ModelConfig ToModelConfig() => new() { Providers = _providers.Deserialize<ModelConfigProvidersItem[]>(IshJson.Options) };
}

/// <summary>Raised when a data-plane policy has no host decision engine to ask.</summary>
public sealed class DataPlanePolicyError(string message, Exception? inner = null) : Exception(message, inner);

public sealed partial class DataPlanePolicy
{
    private Func<JsonElement, CancellationToken, ValueTask<object?>>? _engine;

    /// <summary>Creates the Rust policy and registers a synchronous host decision engine for agent runs.</summary>
    public DataPlanePolicy(IshClient client, DataPolicyCreateRequest? req, Func<JsonElement, object?> policyEngine)
        : this(client, req)
    {
        ArgumentNullException.ThrowIfNull(policyEngine);
        _engine = (request, _) => ValueTask.FromResult(policyEngine(request));
    }

    /// <summary>Creates the Rust policy and registers a host decision engine that may complete asynchronously.</summary>
    public static DataPlanePolicy WithAsyncPolicy(IshClient client, Func<JsonElement, CancellationToken, ValueTask<object?>> policyEngine,
        DataPolicyCreateRequest? req = null) =>
        new(client, req) { _engine = policyEngine ?? throw new ArgumentNullException(nameof(policyEngine)) };

    /// <summary>True when a host decision engine is registered.</summary>
    public bool HasPolicyEngine => _engine is not null;

    /// <summary>The raw host decision for a policy request (a bool or {allowed, reason, sanitized_payload}); Rust normalizes it.</summary>
    public JsonElement EvaluateHostCallback(JsonElement request, CancellationToken cancellationToken = default)
    {
        if (_engine is null) throw new DataPlanePolicyError("No custom policy engine is configured");
        return Decide(_engine, request, cancellationToken);
    }

    // The decision of an agent run's policy request (the run's completion dispatcher awaits it).
    internal ValueTask<object?> DecideAsync(JsonElement request, CancellationToken cancellationToken) =>
        (_engine ?? throw new DataPlanePolicyError("No custom policy engine is configured"))(request, cancellationToken);

    private static JsonElement Decide(Func<JsonElement, CancellationToken, ValueTask<object?>> engine, JsonElement request, CancellationToken cancellationToken)
    {
        cancellationToken.ThrowIfCancellationRequested();
        var result = engine(request, cancellationToken).AsTask().WaitAsync(cancellationToken).GetAwaiter().GetResult();
        cancellationToken.ThrowIfCancellationRequested();
        return HostJson.Element(result);
    }
}
'''



README = """\
# ISH .NET SDK

.NET 10 bindings for the ISH Rust runtime. Agents, tools, workflows, storage and policy all run in Rust through the stable C ABI (`sdks/c/include/ish.h`), called with P/Invoke; you write tools and callbacks as ordinary C# delegates.

## Install

```sh
dotnet add package Ish.Harness
```

- Requires .NET 10.
- The `Ish.Harness` package includes the matching Rust native library for Linux x86-64, Linux ARM64, macOS ARM64 and Windows x86-64. NuGet selects and copies the native runtime asset for the application's runtime identifier.
- No Rust toolchain or separate native download is needed for those targets. On other platforms, [build the library from source](#building-from-source).

## Quick start

Call any Rust operation through its typed method. This needs no model provider:

```csharp
using Ish.Harness;

using var ish = new IshClient();
var digest = ish.CryptoSha256(new CryptoSha256Request { Text = "hello" });
Console.WriteLine(digest.Sha256);
```

Run an agent. This needs a configured model provider (here OpenAI):

```csharp
using Ish.Harness;

using var ish = new IshClient();

var result = ish.Run(new AgentRunRequest
{
    Model = new ModelProviders(ish).OpenaiChat(new ModelConfigRequest { Model = "gpt-4o-mini" }),
    SystemPrompt = "Answer concisely.",
    UserPrompt = "What is 2 + 2?",
});
Console.WriteLine(result);
```

## How it works

The SDK is generated from the specs the Rust core publishes: `operations.json`, the operation and host-callback JSON Schemas, and `facades.json`. Every Rust operation has a typed request, a typed response and one method on `IshClient`.

A small hand-written kernel loads the native library and carries bytes; everything else is generated.

## Host tools, host subagents, cancellation

Tools carry host executors; subagents carry host handlers. Rust plans the request and calls back only for:

- tools without a Rust operation (`registered_tools` is filled from the executors);
- host subagents (the reserved `__ish_host_subagent` callback).

`Workflows` takes agent-callable workflows as `AgentTool`s with executors: Rust plans them after `Tools` as model tools and reports their lifecycle events with `entity_type` `"workflow"`. `Agent.GetResumeClaim(snapshotId)` and `Agent.ReconcileResume(snapshotId, resolution, processStopped, safeToRetry)` read and reconcile a snapshot's resume claim in the agent's `PersistenceHandle` store.

A handler's delegation is forwarded automatically to nested runs on the same flow. `AgentDelegation.WithDelegation(delegation)` (dispose to restore) and `AgentDelegation.DelegationFromContext()` set and read it.

Tool errors (`AgentRunRequest.ToolErrors = "raise"`: `tool_errors`, the same setting in every SDK): by default (`"report"`, Rust's default) a failed host tool becomes the tool result the model sees, and the run continues; an unfolded call counts the child as a failed call. With `"raise"`, the first failed host tool ends the run and you get the error your tool raised, as for any failed callback (an `IshException` whose `InnerException` is it). In both modes Rust still ends the run for a fatal failure, such as a policy or approval error.

```csharp
using Ish.Harness;

using var ish = new IshClient();
var request = new AgentRunRequest
{
    Model = new ModelProviders(ish).OpenaiChat(new ModelConfigRequest { Model = "gpt-4o-mini" }),
    UserPrompt = "Look up the key.",
    Tools = [new AgentTool
    {
        Name = "lookup",
        Description = "Look a key up.",
        Execute = (arguments, cancellationToken) => new { value = "42" },
    }],
    Subagents = [new AgentSubagent
    {
        Name = "reviewer",
        Description = "Reviews the evidence.",
        HostExecuteAsync = async (invocation, cancellationToken) =>
        {
            await Task.Delay(10, cancellationToken);
            return $"reviewed: {invocation.GetProperty("prompt").GetString()}";
        },
    }],
};
using var cancellation = new CancellationTokenSource(TimeSpan.FromMinutes(2));
var result = await ish.RunAsync(request, cancellation.Token);
await foreach (var item in ish.StreamAsync(request, cancellation.Token))
    Console.WriteLine(item);
```

### Synchronous and asynchronous callbacks

Every host handler kind has a synchronous and an asynchronous form; set either (the asynchronous one serves when both are set):

- tools and workflows: `Execute` / `ExecuteAsync`;
- host subagents: `HostExecute` / `HostExecuteAsync`;
- the lifecycle hook: `Lifecycle` / `LifecycleAsync`;
- the host model provider: `ModelCallback` / `ModelCallbackAsync`, and the host draft model of speculative decoding: `DraftModelCallback` / `DraftModelCallbackAsync`;
- policy decisions: a `DataPlanePolicy`, a `Func<JsonElement, object?>` or a `Func<JsonElement, CancellationToken, ValueTask<object?>>`;
- host persistence hooks: `EndTrace` / `EndTraceAsync` and so on.

Rust sends each request through a completion entry point and the SDK serves it on the thread pool, so several requests of one run are served concurrently and may await one another.

Every agent call has a blocking and an asynchronous form with the same overloads:

- `Run`/`RunAsync`;
- `Stream`/`StreamAsync` without a callback: a pull of the events (`IEnumerable<JsonElement>` / `IAsyncEnumerable<JsonElement>`);
- `Stream`/`StreamAsync` with an `Action<JsonElement>`: each event to the callback, then the run's result;
- `StreamSse`/`StreamSseAsync`: the same four forms over Server-Sent Events frames (`string`);
- `RunWithPolicy`/`RunWithPolicyAsync` and `StreamWithPolicy`/`StreamWithPolicyAsync`, each with any of the three policy forms.

`IshClient` takes the request; `Agent` takes an optional prompt and runs its own request. Every form takes a `CancellationToken`.

The asynchronous forms await these callbacks. A blocking form serves them synchronously: a callback whose task is still pending when it returns ends the call with `AsyncHandlerInSyncCallException`. Its `Code` is `"async_handler_in_sync_call"`, Rust's code and message, the same in every SDK. Use the asynchronous form for callbacks that really await.

### Registering tools, workflows and subagents

`Tools`, `Workflows` and `Subagents` of `AgentRunRequest` take lists. `AddTool`, `AddWorkflow` and `AddSubagent` add one, and `AddTools`, `AddWorkflows` and `AddSubagents` add several in order: on `AgentRunRequest` each returns a new request, on `Agent` each adds to the agent's request and returns the agent. Every form sends the same request to Rust.

### Cancellation

Cancelling the run's token cancels the run in Rust, which ends it with `CancelledException` (`Code` `"stream_cancelled"`), also for a token cancelled before the call.

Each host callback (model provider, tool executor, policy, lifecycle) gets its own token, cancelled by the run's token or when Rust abandons the request, so an awaited model call or tool sees it fire.

The pull forms are lazy pulls over Rust's stream: nothing runs before the first `MoveNext`/`MoveNextAsync`, and stopping the enumeration early closes the stream and awaits the run. Rust stops waiting for an in-flight read-only, unstaged tool (`ReadOnly = true`) at once; staged and mutating tools are awaited.

### MCP tools

`transport.AgentTools()` on an `McpTransportHandle` returns the server's tools as agent tools: pass `AgentTool.FromDescriptors(transport.AgentTools().Tools)` in `Tools` and Rust calls the MCP server itself (no host callback).

## Host persistence

Set `HostPersistence` to an `IHostPersistence` to keep traces and sessions in your own store. Rust decides when each hook runs, the trace and span ids, the order, and which failures fail the run; the hooks only store what they are given.

- The hooks are `StartTrace`, `GetSessionHistory`, `LogSpan`, `EndTrace` and `SaveSessionMessage`, each also as `...Async`. Each takes a `HostPersistenceCall` (the hook's fields); implement either form (the asynchronous default answers with the synchronous one, whose default does nothing).
- The run declares the hooks the object's type implements (`HostPersistenceHooks.Implemented`); the others are never called, and Rust refuses an object that implements none.
- `GetSessionHistoryAsync` returns the session's earlier messages (`[{ role, content, ... }]`) or null; they come before the request's `History`. The other results are ignored.
- An exception from `get_session_history`, `log_span` or `save_session_message` fails the run; `start_trace` and `end_trace` failures are ignored. A stream stopped early ends the trace with `Status` `"cancelled"`.
- Not combinable with `PersistenceHandle`. To open a Rust store instead, `ish.PersistenceResolve(new PersistenceResolveRequest { Path = path })` creates a SQLite store, or returns a given `Handle` unchanged.

```csharp
sealed class TraceLog : IHostPersistence
{
    public object? LogSpan(HostPersistenceCall call)
    {
        Console.WriteLine($"{call.TraceId} {call.SpanId} {call.EntityType} {call.EntityName}");
        return null;
    }

    public ValueTask<object?> EndTraceAsync(HostPersistenceCall call)
    {
        Console.WriteLine($"{call.TraceId} ended {call.Status ?? "completed"}");
        return ValueTask.FromResult<object?>(null);
    }
}

var result = await ish.RunAsync(request with { SessionId = "s1", HostPersistence = new TraceLog() });
```

## Data-plane policy

`DataPlanePolicy` owns a Rust policy handle. Give it a decision engine (synchronous, or `DataPlanePolicy.WithAsyncPolicy`), then either:

- run with `ish.RunWithPolicy(request, policy)` (also `RunWithPolicyAsync`, `StreamWithPolicy`, `StreamWithPolicyAsync`), or
- call `policy.EvaluateHostCallback(request)` for one raw decision.

A decision is a `bool` or an object with `allowed`, `reason` and `sanitized_payload`.

## Transactional side effects

`new TransactionalSideEffect(persistenceStore).Execute(request, execute, statusLookup)` (also `ExecuteAsync`) runs one tool call through Rust's side-effect state machine (`ish_ffi_transactional_side_effect_run`).

The tool callback is dispatched to `execute`, or to `statusLookup` for the reserved `__ish_status_lookup` name (null: Rust runs without a lookup).

## Control plane

`ControlPlaneServer` starts the `ish-server` control plane inside the process (Rust-owned threads, operation `control_plane.start`). `Status()` and `Dispose()` (`control_plane.stop`) follow.

- Admin API key (at least 32 characters): set `AdminApiKey` on the request or `ISH_ADMIN_API_KEY`. With neither, Rust generates a random 64-character key for this server and returns it in `server.AdminApiKey` (null when you supplied the key).
- Port 0 binds a free port; the facade reports the bound `url` and `address`.
- A library built without the `server` feature throws `IshException` with `Code` `feature_disabled`.

```csharp
using Ish.Harness;

using var ish = new IshClient();
using var server = new ControlPlaneServer(ish, new ControlPlaneStartRequest { Port = 0 });
Console.WriteLine($"{server.Url} running={server.Status().Running}");
```

## API overview

| Surface | What it is |
|---|---|
| Operations | Every operation in `Ops.All` has a typed method (`IshClient.<Operation>` and `<Operation>Async`). `IshClient.Invoke` takes an operation name and an untyped payload; `IshClient.CallWithHandlers(Async)` takes an operation name, a payload and a `HostHandlers` table for an operation that calls host handlers. Facade calls that take a host handler (`CheckWithEngine`, ...) and facade waits (`EventBus.Poll`) have `...Async` forms. |
| Errors | Rust failures throw `IshException` (`Code`, `Details`, `ResponseJson`, `CallbackId`/`CallbackKind`/`CallbackName`), as the typed subclass of the envelope's code (`ApprovalRequiredException`, `BudgetExceededException`, ... one per type of `crates/ish-core/schemas/error-codes.json`, with typed detail properties). When a host callback caused the failure, `InnerException` is exactly the exception it threw. Throw a typed error from a callback (`new ApprovalRequiredException(message, details)`) and Rust uses its code and details. The message is always Rust's. |
| Host classes | Generated from `facades.json` (`ContextStore`, `PersistenceStore`, `MemoryStore`, `SkillCatalog`, `Sandbox`, `DataPlanePolicy`, `BoundedMailbox`, ...); each owns a Rust handle and releases it on `Dispose`. `DurableWorkflow`, `RunnerCheckpointStore` and `ProgressiveContext` use a handle another facade owns (or create and own one); `ContextOffloader`, `PromptCache` and `RemoteAgent` hold none. |
| Durable workflows | `DurableWorkflow` runs durable steps (`RunStep`, `RunHostStep(Async)`, `Approve`, `Reject`, `ReconcileClaim`, `Steps`, `ExecutionClaims`) and builds and runs a Rust graph (`Entry`, `AddStep`, `AddEdge`, ..., `Validate`, `Run`/`RunAsync` with a `CancellationToken` that stops the run in Rust). A run paused for approval returns `pending_approval`; with `RaiseOnPendingApproval = true` it throws `ApprovalRequiredException`. |
| Protocol hosts | `McpServer` (`AddTool`, `AddResource`, `AddTemplate`, `AddPrompt`, `SetCompletion`, `HandleRequest(Async)`, `ServeStdio(Async)`; every handler is a `HostHandler` receiving the arguments object, `{"uri"}` for a resource or `{"reference", "argument", "context"}` for completion, and a `byte[]` resource result is binary content; `ServeStdio` runs Rust's `mcp.server.serve_stdio`), `A2ARouter` (`RegisterEndpoint`, `Send(Async)` and `Request(Async)` returning `A2aMessageSendResponse` `{Status, Result}`, `Route`), `ACPServer` (`HandleRPC(Async)`); `AsyncDelegationFleet` for delegated subagents (synchronous or asynchronous handlers). |
| Workflows | `WorkflowGraphBuilder`, `Condition`, `IWorkflowStepStore` / `IAsyncWorkflowStepStore`, `IStorageConnector` / `IAsyncStorageConnector` (and `IStorageQuerier` / `IAsyncStorageQuerier`); steps (`AddStep`, `AddMapStep`, `AddJoinStep`) take a synchronous or an asynchronous handler; `WorkflowGraphRunHandlers`, `WorkflowSequenceRunHandlers` and `WorkflowCallbackStepRunHandler` serve steps, each with its request's own `CancellationToken`. |
| HTTP server | `AgentHttpServer(client, HttpAgentAdapter, HttpServerOptions?)`: a handle over the Rust HTTP server (Rust owns the socket); `Start`, `Address`, `Stop`, `Settings`. Each adapter callback has a synchronous (`Run`, `Stream`, ...) and an asynchronous (`RunAsync`, `StreamAsync`, ...) form. |

## Native library and ABI

### Library lookup

The lookup is the same in every ISH SDK:

1. the path passed to `new IshClient(path)`, loaded as given;
2. the `ISH_NATIVE_LIBRARY` environment variable, which must name an existing file;
3. the library bundled in the application directory (`AppContext.BaseDirectory`);
4. the bare library name for the system loader.

One library is loaded per process: the first client decides, and a later path naming another file fails.

### ABI version check

The `IshClient` constructor throws `NotSupportedException` when the library's ABI major differs or its minor is below @ABI@ (the ABI this SDK was generated against).

## Building from source

For development from a source checkout, or for a platform the package does not cover, build the native library from the repository root:

```sh
cargo build -p ish-core --release --locked
```

Then set `ISH_NATIVE_LIBRARY` to the built library, or pass its path to `new IshClient(path)`.

## Development

These files are generated: `ish/*.g.cs`, `native/NativeLib.g.cs`, `Ish.Harness.csproj` and this README.

- To change them, change the generator under `sdks/generator` and run `python3 sdks/generator/generate.py`.
- Hand-written C# lives only in `kernel/`, `tests/` and `conformance/`.

With the native library built, run the tests:

```sh
dotnet run --project sdks/csharp/tests/Ish.Harness.Tests.csproj -c Release
```

## Links

- [Upgrading from 0.1.2: renamed and removed names](https://ish-harness.github.io/docs/changelog)
- [C ABI specification](https://github.com/ish-harness/ish-harness/blob/main/sdks/c/README.md)
"""


# The policy kinds every policy call takes: a DataPlanePolicy (its registered engine), an asynchronous decision delegate and
# a synchronous one. A decision is a bool or {allowed, reason, sanitized_payload}; Rust normalizes it.
POLICY_KINDS = [
    ("DataPlanePolicy policy", "(policy ?? throw new ArgumentNullException(nameof(policy))).DecideAsync"),
    ("Func<JsonElement, CancellationToken, ValueTask<object?>> evaluate", "evaluate ?? throw new ArgumentNullException(nameof(evaluate))"),
    ("Func<JsonElement, object?> decide", "HostCallback.Lift(decide ?? throw new ArgumentNullException(nameof(decide)))"),
]

CLIENT_FORMS = """\
    /// <summary>Runs an agent and returns Rust's result. Cancelling the token cancels the run in Rust, nested subagents
    /// included, and the token of every host request in flight; the call returns once Rust has stopped and throws
    /// CancelledException (stream_cancelled), also for a token cancelled before the call.
    /// A blocking call serves its host handlers synchronously: a handler whose task is still pending when it returns ends
    /// the call with AsyncHandlerInSyncCallException (async_handler_in_sync_call); use RunAsync for asynchronous handlers.</summary>
    public JsonElement Run(AgentRunRequest request, CancellationToken cancellationToken = default) =>
        Execute(request, null, true, cancellationToken);

    /// <summary>Run on a worker thread, so asynchronous host delegates never block the caller; their tasks are awaited.</summary>
    public Task<JsonElement> RunAsync(AgentRunRequest request, CancellationToken cancellationToken = default) =>
        Task.Run(() => Execute(request, null, false, cancellationToken), CancellationToken.None);

    /// <summary>The run's events, blocking: a lazy pull over Rust's stream (`agent.stream.*`). Nothing starts until the first
    /// MoveNext; the run's host handlers are served synchronously (see Run). A failed run throws after the last event;
    /// disposing the enumerator early closes the stream (Rust cancels the run) and waits for the run to end.</summary>
    public IEnumerable<JsonElement> Stream(AgentRunRequest request, CancellationToken cancellationToken = default) =>
        Pull(request ?? throw new ArgumentNullException(nameof(request)), null, cancellationToken);

    /// <summary>Runs and hands each stream event to onEvent, in order, on the calling thread: a loop over the Rust pull
    /// stream. An exception from onEvent closes the stream with that failure; the run then ends with
    /// stream_handler_failed, thrown as StreamHandlerFailedException whose InnerException is that exception.</summary>
    public JsonElement Stream(AgentRunRequest request, Action<JsonElement> onEvent, CancellationToken cancellationToken = default) =>
        Pump(request, onEvent, null, true, cancellationToken);

    /// <summary>Streams the events of a run from the Rust pull stream (`agent.stream.*`), verbatim. Nothing starts until
    /// the first MoveNextAsync: then the stream is opened, the run starts in the background (the request of Run plus
    /// `stream_handle`) and Rust starts it at the first pull; Rust's bounded buffer applies back-pressure. A failed run
    /// throws after the last event. Stopping the enumeration early closes the stream (Rust cancels the run), drains it
    /// and waits for the run to end; the resulting cancellation is not thrown.</summary>
    public async IAsyncEnumerable<JsonElement> StreamAsync(AgentRunRequest request,
        [EnumeratorCancellation] CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(request);
        var stream = (await Task.Run(() => AgentStreamOpen(), CancellationToken.None).ConfigureAwait(false)).Stream;
        var run = Task.Run(() => Execute(request with { StreamHandle = stream }, null, false, cancellationToken), CancellationToken.None);
        var done = false;
        try
        {
            while (!done)
            {
                var page = await Task.Run(() => AgentStreamNext(new AgentStreamNextRequest { Stream = stream }), CancellationToken.None).ConfigureAwait(false);
                done = page.Done;
                foreach (var item in page.Events) yield return (JsonElement)item!;
            }
            await run.ConfigureAwait(false);
        }
        finally
        {
            if (!done)
            {
                await Task.Run(() => Stop(stream, null), CancellationToken.None).ConfigureAwait(false);
                try { await run.ConfigureAwait(false); } catch (CancelledException) { }
            }
            CloseHandle(stream);
        }
    }

    /// <summary>Stream with onEvent on a worker thread; asynchronous host handlers are awaited. Completes with the run's result.</summary>
    public Task<JsonElement> StreamAsync(AgentRunRequest request, Action<JsonElement> onEvent, CancellationToken cancellationToken = default) =>
        Task.Run(() => Pump(request, onEvent, null, false, cancellationToken), CancellationToken.None);

    /// <summary>The run's events as the Server-Sent Events frames Rust builds for them (`server.stream_record`, event source
    /// stream_event), blocking: a lazy pull (see Stream).</summary>
    public IEnumerable<string> StreamSse(AgentRunRequest request, CancellationToken cancellationToken = default) =>
        Stream(request, cancellationToken).Select(SseRecord);

    /// <summary>The frames of StreamSse handed to onFrame on this thread; returns the run's result.</summary>
    public JsonElement StreamSse(AgentRunRequest request, Action<string> onFrame, CancellationToken cancellationToken = default) =>
        Stream(request, SseFrame(onFrame), cancellationToken);

    /// <summary>The frames of StreamSse as an asynchronous stream (see StreamAsync).</summary>
    public IAsyncEnumerable<string> StreamSseAsync(AgentRunRequest request, CancellationToken cancellationToken = default) =>
        StreamAsync(request, cancellationToken).Select(SseRecord);

    /// <summary>The frames of StreamSse handed to onFrame, on a worker thread; completes with the run's result.</summary>
    public Task<JsonElement> StreamSseAsync(AgentRunRequest request, Action<string> onFrame, CancellationToken cancellationToken = default) =>
        StreamAsync(request, SseFrame(onFrame), cancellationToken);

    // The SSE frame Rust builds for one stream event.
    internal string SseRecord(JsonElement item) => ServerStreamRecord(new ServerStreamRecordRequest
    {
        Format = ServerStreamRecordRequestFormat.Sse, EventSource = ServerStreamRecordRequestEventSource.StreamEvent, Data = item,
    }).Record;

    private Action<JsonElement> SseFrame(Action<string> onFrame)
    {
        ArgumentNullException.ThrowIfNull(onFrame);
        return item => onFrame(SseRecord(item));
    }

    // Closes a pull stream (with a consumer failure, if any) and pulls until Rust reports the run ended.
    private void Stop(string stream, Exception? failure)
    {
        AgentStreamClose(new AgentStreamCloseRequest { Stream = stream, Failure = failure is null ? null : new AgentStreamCloseRequestFailure { Type = failure.GetType().Name, Message = failure.Message } });
        while (!AgentStreamNext(new AgentStreamNextRequest { Stream = stream }).Done) { }
    }

    // The blocking pull form: the run's handlers are served synchronously (blocking), the events pulled on this thread.
    private IEnumerable<JsonElement> Pull(AgentRunRequest request, Func<JsonElement, CancellationToken, ValueTask<object?>>? policy, CancellationToken cancellationToken)
    {
        var stream = AgentStreamOpen().Stream;
        var run = Task.Run(() => Execute(request with { StreamHandle = stream }, policy, true, cancellationToken), CancellationToken.None);
        var done = false;
        try
        {
            while (!done)
            {
                var page = AgentStreamNext(new AgentStreamNextRequest { Stream = stream });
                done = page.Done;
                foreach (var item in page.Events) yield return (JsonElement)item!;
            }
            run.GetAwaiter().GetResult();
        }
        finally
        {
            if (!done)
            {
                Stop(stream, null);
                try { run.GetAwaiter().GetResult(); } catch (CancelledException) { }
            }
            CloseHandle(stream);
        }
    }

    // The push form: a loop over the pull stream on the calling thread (blocking: the run's handlers must answer synchronously).
    private JsonElement Pump(AgentRunRequest request, Action<JsonElement> onEvent, Func<JsonElement, CancellationToken, ValueTask<object?>>? policy,
        bool blocking, CancellationToken cancellationToken)
    {
        ArgumentNullException.ThrowIfNull(request); ArgumentNullException.ThrowIfNull(onEvent);
        var stream = AgentStreamOpen().Stream;
        try
        {
            var run = Task.Run(() => Execute(request with { StreamHandle = stream }, policy, blocking, cancellationToken), CancellationToken.None);
            for (var done = false; !done;)
            {
                var page = AgentStreamNext(new AgentStreamNextRequest { Stream = stream });
                done = page.Done;
                foreach (var item in page.Events)
                {
                    try { onEvent((JsonElement)item!); }
                    catch (Exception error)
                    {
                        Stop(stream, error);
                        try { run.GetAwaiter().GetResult(); }
                        catch (StreamHandlerFailedException failed) when (failed.ResponseJson is { } raw) { throw IshException.FromEnvelope(IshJson.Parse(raw), raw, error); }
                        System.Runtime.ExceptionServices.ExceptionDispatchInfo.Throw(error);
                    }
                }
            }
            return run.GetAwaiter().GetResult();
        }
        finally { CloseHandle(stream); }
    }
"""


def client_policy_forms() -> str:
    """RunWithPolicy / RunWithPolicyAsync / StreamWithPolicy / StreamWithPolicyAsync, one overload per policy kind."""
    L = []
    for param, adapt in POLICY_KINDS:
        L += ["    /// <summary>Runs with the policy answering Rust's data-plane policy requests (blocking: see Run).</summary>",
              f"    public JsonElement RunWithPolicy(AgentRunRequest request, {param}, CancellationToken cancellationToken = default) =>",
              f"        Execute(request, {adapt}, true, cancellationToken);", "",
              "    /// <summary>RunWithPolicy on a worker thread; asynchronous handlers are awaited.</summary>",
              f"    public Task<JsonElement> RunWithPolicyAsync(AgentRunRequest request, {param}, CancellationToken cancellationToken = default)",
              "    {", f"        var engine = {adapt};",
              "        return Task.Run(() => Execute(request, engine, false, cancellationToken), CancellationToken.None);", "    }", "",
              "    /// <summary>Stream with the policy; events reach onEvent in order (blocking: see Run).</summary>",
              f"    public JsonElement StreamWithPolicy(AgentRunRequest request, Action<JsonElement> onEvent, {param}, CancellationToken cancellationToken = default) =>",
              f"        Pump(request, onEvent, {adapt}, true, cancellationToken);", "",
              "    /// <summary>StreamWithPolicy on a worker thread; asynchronous handlers are awaited.</summary>",
              f"    public Task<JsonElement> StreamWithPolicyAsync(AgentRunRequest request, Action<JsonElement> onEvent, {param}, CancellationToken cancellationToken = default)",
              "    {", f"        var engine = {adapt};",
              "        return Task.Run(() => Pump(request, onEvent, engine, false, cancellationToken), CancellationToken.None);", "    }", ""]
    return "\n".join(L)


# Agent forms: (return type, name, client call parameters after the request, argument names). Each is emitted with and
# without a prompt; the agent's request is the client request.
AGENT_FORMS = [
    ("JsonElement", "Run", [], "Runs the agent's request (blocking: see IshClient.Run)."),
    ("Task<JsonElement>", "RunAsync", [], "Run on a worker thread; asynchronous handlers are awaited."),
    ("IEnumerable<JsonElement>", "Stream", [], "The run's events, blocking pull (see IshClient.Stream)."),
    ("IAsyncEnumerable<JsonElement>", "StreamAsync", [], "The run's events, asynchronous pull."),
    ("JsonElement", "Stream", ["Action<JsonElement> onEvent"], "The run's events handed to onEvent on this thread; returns the result."),
    ("Task<JsonElement>", "StreamAsync", ["Action<JsonElement> onEvent"], "Stream with onEvent on a worker thread; completes with the result."),
    ("IEnumerable<string>", "StreamSse", [], "The run's SSE frames, blocking pull."),
    ("IAsyncEnumerable<string>", "StreamSseAsync", [], "The run's SSE frames, asynchronous pull."),
    ("JsonElement", "StreamSse", ["Action<string> onFrame"], "The run's SSE frames handed to onFrame on this thread; returns the result."),
    ("Task<JsonElement>", "StreamSseAsync", ["Action<string> onFrame"], "StreamSse with onFrame on a worker thread; completes with the result."),
]
for _param, _ in POLICY_KINDS:
    AGENT_FORMS += [
        ("JsonElement", "RunWithPolicy", [_param], "Runs with the policy (blocking: see IshClient.RunWithPolicy)."),
        ("Task<JsonElement>", "RunWithPolicyAsync", [_param], "RunWithPolicy on a worker thread."),
        ("JsonElement", "StreamWithPolicy", ["Action<JsonElement> onEvent", _param], "Stream with the policy; events reach onEvent."),
        ("Task<JsonElement>", "StreamWithPolicyAsync", ["Action<JsonElement> onEvent", _param], "StreamWithPolicy on a worker thread."),
    ]

REGISTRATION = [
    ("Tool", "AgentTool tool", "Tools", "tool"), ("Workflow", "AgentTool workflow", "Workflows", "workflow"),
    ("Subagent", "AgentSubagent subagent", "Subagents", "subagent"),
]


def request_registration() -> list[str]:
    """AgentRunRequest.AddTool/AddTools/AddWorkflow/AddWorkflows/AddSubagent/AddSubagents: a new request each."""
    L = []
    for kind, param, member, arg in REGISTRATION:
        ptype = param.split()[0]
        L += [f'    /// <summary>This request with one more {arg} (the list form is Add{kind}s).</summary>\n'
              f'    public AgentRunRequest Add{kind}({param}) => this with {{ {member} = [.. {member} ?? [], {arg} ?? throw new ArgumentNullException(nameof({arg}))] }};',
              f'    /// <summary>This request with the given {arg}s appended, in order.</summary>\n'
              f'    public AgentRunRequest Add{kind}s(IEnumerable<{ptype}> {arg}s) => this with {{ {member} = [.. {member} ?? [], .. ({arg}s ?? throw new ArgumentNullException(nameof({arg}s))).Select(item => item ?? throw new ArgumentNullException(nameof({arg}s)))] }};']
    return L


def agent_class() -> str:
    L = ["/// <summary>A reusable agent: a client and a request (the agent's registered tools, workflows, subagents and",
         "/// handlers), run with or without a prompt. Every call of IshClient has the same form here.</summary>",
         "public sealed class Agent", "{", "    private readonly IshClient _client;", "    private AgentRunRequest _request;", "",
         "    /// <summary>Binds a request to a client.</summary>", "    public Agent(IshClient client, AgentRunRequest request)", "    {",
         "        _client = client ?? throw new ArgumentNullException(nameof(client));",
         "        _request = request ?? throw new ArgumentNullException(nameof(request));", "    }", "",
         "    /// <summary>The agent's request (with everything registered so far).</summary>",
         "    public AgentRunRequest Request => _request;", ""]
    for kind, param, member, arg in REGISTRATION:
        ptype = param.split()[0]
        L += [f"    /// <summary>Registers one {arg} (AgentRunRequest.Add{kind}); returns this agent.</summary>",
              f"    public Agent Add{kind}({param}) {{ _request = _request.Add{kind}({arg}); return this; }}", "",
              f"    /// <summary>Registers {arg}s in order (AgentRunRequest.Add{kind}s); returns this agent.</summary>",
              f"    public Agent Add{kind}s(IEnumerable<{ptype}> {arg}s) {{ _request = _request.Add{kind}s({arg}s); return this; }}", ""]
    for ret, name, params, doc in AGENT_FORMS:
        names = [p.split()[-1] for p in params]
        extra = "".join(p + ", " for p in params)
        call = "".join(", " + n for n in names)
        L += [f"    /// <summary>{doc} With the given user prompt.</summary>",
              f"    public {ret} {name}(string prompt, {extra}CancellationToken cancellationToken = default) => _client.{name}(_request with {{ UserPrompt = prompt }}{call}, cancellationToken);",
              f"    /// <summary>{doc} The request as it is.</summary>",
              f"    public {ret} {name}({extra}CancellationToken cancellationToken = default) => _client.{name}(_request{call}, cancellationToken);"]
    return "\n".join(L)


def host_persistence_file(schema, hooks) -> str:
    """HostPersistence.g.cs: the hook-call record, the hook names and the IHostPersistence interface, all from
    host-callbacks.json callbacks.host_persistence (one interface method per `hook` enum value)."""
    # Only `hook` is always present: Rust omits trace_id for the session hooks (get_session_history, save_session_message).
    rec = record("HostPersistenceCall", {k: v for k, v in schema["properties"].items()}, {"hook"}, open_=False,
                 doc="One hook call of a host persistence object: the hook name and that hook's fields "
                     "(host-callbacks.json callbacks.host_persistence). Times are seconds since the Unix epoch.")
    consts = [f'    public const string {pascal(h)} = "{h}";' for h in hooks]
    methods = []
    for h in hooks:
        methods.append(f"    /// <summary>The `{h}` hook, synchronously. The default does nothing and returns null.</summary>\n"
                       f"    object? {pascal(h)}(HostPersistenceCall call) => null;\n\n"
                       f"    /// <summary>The `{h}` hook, asynchronously. The default answers with {pascal(h)}.</summary>\n"
                       f"    ValueTask<object?> {pascal(h)}Async(HostPersistenceCall call) => ValueTask.FromResult({pascal(h)}(call));")
    L = [BANNER, "#nullable enable", "", "using System.Text.Json;", "using System.Text.Json.Serialization;", "", f"namespace {NS};", ""]
    L += rec
    L += ["/// <summary>The hook names of a host persistence object.</summary>", "public static class HostPersistenceHooks", "{"]
    L += consts + ["", "    /// <summary>Every hook, in the order Rust documents them.</summary>",
                   "    public static IReadOnlyList<string> All { get; } = [" + ", ".join(pascal(h) for h in hooks) + "];", "",
                   "    /// <summary>The hooks persistence implements: the IHostPersistence methods its type overrides (a default",
                   "    /// method is not implemented; either the synchronous or the asynchronous form counts). Rust refuses an object that",
                   "    /// implements none.</summary>",
                   "    public static IReadOnlyList<string> Implemented(IHostPersistence persistence)", "    {",
                   "        var map = persistence.GetType().GetInterfaceMap(typeof(IHostPersistence));",
                   "        bool Own(string method) => map.TargetMethods[Array.FindIndex(map.InterfaceMethods, m => m.Name == method)].DeclaringType != typeof(IHostPersistence);",
                   "        return [.. All.Where(hook => Own(Method(hook)) || Own(Method(hook) + \"Async\"))];",
                   "    }", "",
                   "    private static string Method(string hook) => string.Concat(hook.Split('_').Select(part => char.ToUpperInvariant(part[0]) + part[1..]));",
                   "}", ""]
    L += ["/// <summary>A persistence object implemented by the host set as",
          "/// AgentRunRequest.HostPersistence. Rust decides when each hook runs, the trace and span ids, the order and which",
          "/// failures fail the run; the host only stores what it is given. Implement the hooks you need: the run declares",
          "/// those the type implements (an unimplemented hook is never called). Each hook has a synchronous and an",
          "/// asynchronous form; implement either (the asynchronous one answers with the synchronous one by default).",
          "/// get_session_history returns the session's earlier chat messages (a list of {role, content, ...}) or null; the",
          "/// other hooks' results are ignored. A thrown exception is the hook's failure.</summary>",
          "public interface IHostPersistence", "{"]
    L += ["\n\n".join(methods), "}", ""]
    return "\n".join(L)


def render(spec, schema_run, host):
    """Return {relative path: text} for Agent.g.cs, HostPersistence.g.cs and README.md."""
    props = schema_run["properties"]
    family = host["entry_point_families"]["agent_run"]
    dispatch = family["dispatch"]
    (reserved, reserved_spec), = [(n, r) for n, r in dispatch["reserved_names"].items() if r.get("selected_by") == "subagent_name"]
    registered = dispatch["registered_field"]
    selector = reserved_spec["selected_by"]
    missing = dispatch["missing_handler_error"]
    declared = reserved_spec["declared_in"]
    args_schema = host["callbacks"][reserved_spec["arguments"]]["request_schema"]["properties"]
    if registered not in props or declared not in props or "delegation" not in props or selector not in args_schema or "delegation" not in args_schema:
        raise SystemExit("agent.run schema and host-callbacks.json no longer agree on the host-subagent dispatch")
    if "<name>" not in missing:
        raise SystemExit(f"unexpected missing_handler_error {missing!r}")
    missing_cs = '$"' + missing.replace("<name>", "{name}") + '"'
    (persist_name, persist_spec), = [(n, r) for n, r in dispatch["reserved_names"].items() if r.get("selected_by") == "hook"]
    persist_member = persist_spec["declared_in"]
    persist_schema = host["callbacks"][persist_spec["arguments"]]["request_schema"]
    hooks = persist_schema["properties"][persist_spec["selected_by"]]["enum"]
    if persist_member not in props or "hooks" not in props[persist_member]["properties"]:
        raise SystemExit("agent.run schema and host-callbacks.json no longer agree on the host persistence dispatch")
    persist_switch = "\n".join(f'                HostPersistenceHooks.{pascal(h)} => persistence.{pascal(h)}Async(call),' for h in hooks)
    tools_items = props["tools"]["items"]
    sub_items = props["subagents"]["items"]

    L = [BANNER, "#nullable enable", "",
         "using System.Runtime.CompilerServices;", "using System.Text.Json;", "using System.Text.Json.Nodes;",
         "using System.Text.Json.Serialization;", f"using {NS}.Kernel;", "", f"namespace {NS};", "",
         "/// <summary>Receives a Rust lifecycle request and may return an updated context JSON value.</summary>",
         "public delegate JsonElement? LifecycleHook(JsonElement request);",
         "/// <summary>Asynchronous lifecycle callback.</summary>",
         "public delegate ValueTask<JsonElement?> AsyncLifecycleHook(JsonElement request);",
         "/// <summary>Host model provider, called with Rust's HostModelRequest; returns a ModelResponse.</summary>",
         "public delegate object? HostModelProvider(JsonElement request, CancellationToken cancellationToken);",
         "/// <summary>Asynchronous host model provider.</summary>",
         "public delegate ValueTask<object?> AsyncHostModelProvider(JsonElement request, CancellationToken cancellationToken);", ""]
    offload = props["context_offload"]
    L += record("ContextOffloadOptions", offload["properties"], set(), doc="Rust-owned automatic offloading of large tool observations.", open_=False)
    L += record("AgentTool", tools_items["properties"], set(tools_items.get("required", [])),
                doc="A tool of the run. Without an Operation the tool is a host tool and Execute runs it.",
                trailer=['    /// <summary>The host function that runs the tool, synchronously: (arguments, cancellation) to result. Not sent to Rust.</summary>\n'
                         '    [JsonIgnore]\n    public Func<JsonElement, CancellationToken, object?>? Execute { get; init; }',
                         '    /// <summary>The host function that runs the tool, asynchronously (serves instead of Execute when both are set).</summary>\n'
                         '    [JsonIgnore]\n    public Func<JsonElement, CancellationToken, ValueTask<object?>>? ExecuteAsync { get; init; }',
                         '    /// <summary>Rust tool descriptors (as a generated response returns them) as tools.</summary>\n'
                         '    public static IReadOnlyList<AgentTool> FromDescriptors(object? descriptors) =>\n'
                         '        JsonSerializer.SerializeToElement(descriptors, IshJson.Options).Deserialize<AgentTool[]>(IshJson.Options)\n'
                         '            ?? throw new IshException("Rust returned an invalid tool catalog.");'])
    L += record("AgentSubagent", sub_items["properties"], set(sub_items.get("required", [])),
                types={"model": "ModelConfig", "subagents": "IReadOnlyList<AgentSubagent>"}, open_=False,
                doc="A child agent. With HostExecute it runs in the host (declared in host_subagents); otherwise Rust runs it.",
                trailer=['    /// <summary>Whether the model-facing task tool needs approval; sent only for a host subagent.</summary>\n'
                         '    [JsonIgnore]\n    public bool? RequiresApproval { get; init; }',
                         '    /// <summary>Runs this subagent in the host, synchronously: (invocation arguments, cancellation) to result. Not sent to Rust.</summary>\n'
                         '    [JsonIgnore]\n    public Func<JsonElement, CancellationToken, object?>? HostExecute { get; init; }',
                         '    /// <summary>Runs this subagent in the host, asynchronously (serves instead of HostExecute when both are set).</summary>\n'
                         '    [JsonIgnore]\n    public Func<JsonElement, CancellationToken, ValueTask<object?>>? HostExecuteAsync { get; init; }',
                         '    /// <summary>True when the host runs this subagent (HostExecute or HostExecuteAsync is set).</summary>\n'
                         '    [JsonIgnore]\n    public bool IsHost => HostExecute is not null || HostExecuteAsync is not null;'])
    run_types = {k: v for k, v in RUN_TYPES.items() if k in props}
    L += record("AgentRunRequest", props, set(), types=run_types, skip=RUN_SKIP,
                doc="A typed agent run. Tools carry host executors, subagents carry host handlers, and Lifecycle/ModelCallback bind the "
                    "host's lifecycle and model providers. Rust plans and validates the request.",
                trailer=['    /// <summary>A context to mount: its tools and prompt are planned by Rust. Not sent as a member.</summary>\n'
                         '    [JsonIgnore]\n    public IAgentContext? Context { get; init; }',
                         '    /// <summary>Lifecycle hook; may return a replacement context.</summary>\n    [JsonIgnore]\n    public LifecycleHook? Lifecycle { get; init; }',
                         '    /// <summary>Asynchronous lifecycle hook (serves instead of Lifecycle when both are set).</summary>\n    [JsonIgnore]\n    public AsyncLifecycleHook? LifecycleAsync { get; init; }',
                         '    /// <summary>Host model provider used instead of a Rust-side provider.</summary>\n    [JsonIgnore]\n    public HostModelProvider? ModelCallback { get; init; }',
                         '    /// <summary>Asynchronous host model provider (serves instead of ModelCallback when both are set).</summary>\n    [JsonIgnore]\n    public AsyncHostModelProvider? ModelCallbackAsync { get; init; }',
                         '    /// <summary>Host draft model of speculative decoding (sent as speculative_draft_model {host: true}; Rust calls it as __ish_draft_model).</summary>\n    [JsonIgnore]\n    public HostModelProvider? DraftModelCallback { get; init; }',
                         '    /// <summary>Asynchronous host draft model (serves instead of DraftModelCallback when both are set).</summary>\n    [JsonIgnore]\n    public AsyncHostModelProvider? DraftModelCallbackAsync { get; init; }',
                         '    /// <summary>A persistence object implemented by the host: sent as `host_persistence` (its declared hooks) and\n'
                         '    /// called through the reserved `@PERSIST@` tool callback. Not with PersistenceHandle.</summary>\n'
                         '    [JsonIgnore]\n    public IHostPersistence? HostPersistence { get; init; }',
                         *request_registration(),
                         '    /// <summary>The request owns no native resource; kept so `using` code keeps compiling.</summary>\n    public void Dispose() { }'])
    text = "\n".join(L).replace("public sealed record AgentRunRequest\n", "public sealed record AgentRunRequest : IDisposable\n")
    runtime = (RUNTIME.replace("@CLIENT_FORMS@", CLIENT_FORMS + client_policy_forms()).replace("@AGENT_CLASS@", agent_class())
               .replace("@HOST@", reserved).replace("@SELECTOR@", selector).replace("@REGISTERED@", registered)
               .replace("@MISSING@", missing_cs).replace("@PERSIST_SWITCH@", persist_switch).replace("@PERSIST_MEMBER@", persist_member)
               .replace("@PERSIST@", persist_name))
    text = text.replace("@PERSIST@", persist_name)
    files = {"ish/Agent.g.cs": text + "\n" + runtime, "ish/HostPersistence.g.cs": host_persistence_file(persist_schema, hooks)}

    header = spec.header_text
    for needle in ('"__ish_policy_decision", "__ish_lifecycle", "__ish_model"', "1 policy decision, 2 lifecycle, 4 model"):
        if needle not in " ".join(header.replace("*", " ").split()):
            raise SystemExit("ish.h no longer documents the agent completion handler names and bits AgentCompletion uses")
    files["README.md"] = README.replace("@ABI@", f"{spec.ops_doc['abi_version']['major']}.{spec.ops_doc['abi_version']['minor']}")
    return files
