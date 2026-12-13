"""C# host-side agent adapter (Gen1, Gen1b, Gen2, Gen5): the code that used to live in the conformance shim.

Emitted into sdks/csharp/ish/Agent.g.cs (namespace Ish.Harness):
  * the typed request: AgentRunRequest (tools carry executors, subagents carry host handlers; its model is the generated ModelConfig), Tool,
    AgentSubagent, ContextOffloadOptions (lifecycle observers are the schema-generated LifecycleObserver). Members come from the `agent.run` request schema (a
    scalar maps to its C# type, an open object or list of objects stays a JsonElement);
  * ToolTable: the tool table, `registered_tools`, and the reserved host-subagent dispatch (names and error
    wording from the `agent_run` family of host-callbacks.json);
  * IshClient.Run / RunAsync / Stream / StreamAsync (AsyncAgentStream) and the *WithPolicy variants, over the
    completion entry point ish_ffi_agent_run_completion_v2;
  * Agent and ModelCascade;
  * the data-plane policy engine binding (partial of the generated DataPlanePolicy facade).

Nothing here decides anything Rust decides: Rust plans the request (context tools, skill prompt, host subagents) and
validates it. This code moves members to schema names, routes each callback to the delegate the host supplied,
propagates delegation to nested runs and encodes results.
"""

from __future__ import annotations

import json
import re
from pathlib import Path

from spec import BANNER, pascal
from targets import callbacks

NS = "Ish.Harness"

# Members that stay JsonElement because their schema is an open object or a list of objects. Everything else maps
# by type: string/enum -> string, integer -> long, number -> double, boolean -> bool, array of strings -> IReadOnlyList<string>.
RUN_SKIP = {"host_persistence", "subagents"}  # computed from HostPersistence
RUN_TYPES = {
    "tools": "IReadOnlyList<Tool>",
    # agent-callable workflows: host tools Rust plans after `tools` and reports with entity_type "workflow"
    "workflows": "IReadOnlyList<Tool>",
    # the schema-generated $defs/ModelConfig type, the same type ModelProviders returns
    "model": "ModelConfig",
    "speculative_draft_model": "ModelConfig",
    # the schema-generated $defs/LifecycleObserver type, the same type metrics.observer and otel.exporter.observer return
    "lifecycle_observers": "IReadOnlyList<LifecycleObserver>",
}
NAME_OVERRIDES = {"offload_dir": "OffloadDirectory"}
# Members the old SDK exposed that the schema does not list (the schema object is open there).

# Types the Rust schema owns the shape of, but that the host record names itself.
HOST_NAMES = ["AgentRequest", "Tool", "SubagentDefinition", "HostSubagent", "Subagent", "BasePrimitive", "PrimitiveOptions", "SubagentKinds", "Agent",
              "ModelCascade", "ToolTable", "HostJson", "LifecycleHook", "AsyncLifecycleHook", "HostModelProvider",
              "AgentDelegation", "HostPersistence", "HostPersistenceRequest", "HostPersistenceRequestHook", "HostPersistenceRequestEntityType", "HostPersistenceHooks"]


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


def record(name, props, required, types=None, extras=(), skip=(), doc="", open_=True, trailer=(), copy_ctor=False):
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
                    "    [JsonExtensionData]\n    public IDictionary<string, JsonElement>? Extra { get; init; }")
    rows += list(trailer)
    if copy_ctor:  # the record's construction with every member as an option: an empty one, and a copy (`with` uses it)
        members = re.findall(r"public (?:required )?\S+ (\w+) \{ get; init; \}", "\n".join(rows))
        rows += [f"    /// <summary>An empty {name}: every member unset (Rust owns the defaults).</summary>\n    public {name}() {{ }}",
                 f"    /// <summary>A copy of fields: its members and host callbacks.</summary>\n    public {name}({name} fields)\n    {{\n"
                 "        ArgumentNullException.ThrowIfNull(fields);\n" + "".join(f"        {m} = fields.{m};\n" for m in members) + "    }"]
    return [f"/// <summary>{doc}</summary>", f"public sealed record {name}", "{", "\n\n".join(rows), "}", ""]


SUBAGENTS_CS = (Path(__file__).parent / "csharp_subagents.cs.txt").read_text()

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

    /// <summary>Makes delegation (Rust's delegation object) the one of this flow until the scope is disposed: agent runs
    /// started there forward it to Rust, which enforces the depth and cycle rules.</summary>
    public static DelegationScope WithDelegation(JsonNode? delegation)
    {
        var previous = Current.Value;
        Current.Value = delegation?.DeepClone();
        return new DelegationScope(previous);
    }

    /// <summary>The delegation in effect on this flow (set by a host subagent call or WithDelegation), or null.</summary>
    public static JsonNode? DelegationFromContext() => Current.Value?.DeepClone();

@DELEGATION_SCOPE@}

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

/// <summary>The tool table of one run: the host executors by tool name, the host subagent handlers by name, and
/// the dispatch Rust's tool callback goes through.</summary>
internal sealed class ToolTable
{
    private readonly Dictionary<string, Func<JsonElement, CancellationToken, ValueTask<object?>>> _tools = new(StringComparer.Ordinal);
    private readonly Dictionary<string, Func<JsonElement, CancellationToken, ValueTask<object?>>> _hostSubagents = new(StringComparer.Ordinal);
    private readonly HostPersistence? _persistence;

    /// <summary>Collects the executors and handlers of a request (tools, then workflows). The first declaration of a
    /// name wins (Rust rejects duplicates).</summary>
    public ToolTable(AgentRequest request)
    {
        ArgumentNullException.ThrowIfNull(request);
        foreach (var tool in (request.Tools ?? []).Concat(request.Workflows ?? []))
            if (HostCallback.Either(tool.Execute, tool.ExecuteAsync) is { } execute) _tools.TryAdd(tool.Name, execute);
        foreach (var subagent in request.Subagents ?? [])
            if (SubagentKinds.HostOf(subagent) is { } host) _hostSubagents.TryAdd(host.Name, host.Serve);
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
    /// persistence hook call (the other reserved name) goes to the matching hook of the request's HostPersistence.
    /// cancellationToken fires when Rust abandons the request or the run is cancelled. In a blocking call (blocking true)
    /// a handler must answer synchronously: one whose task is still pending when it returns fails the call with Rust's
    /// async_handler_in_sync_call.</summary>
    public async Task<string> DispatchAsync(string name, JsonElement arguments, CancellationToken cancellationToken, bool blocking = false)
    {
        if (name == AgentDelegation.HostPersistenceCallbackName)
        {
            var call = arguments.Deserialize<HostPersistenceRequest>(IshJson.Options) ?? throw new IshException("invalid host persistence call");
            var persistence = _persistence ?? throw new IshException($"no host persistence object for hook '{call.Hook}'");
            return HostJson.Text(await AgentCompletion.Settled(HostPersistenceHooks.Call(persistence, call), blocking).ConfigureAwait(false));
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
internal static class HostCallback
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

    internal static Func<JsonElement, CancellationToken, ValueTask<object?>>? Policy(Func<JsonElement, object?>? policy,
        Func<JsonElement, CancellationToken, ValueTask<object?>>? asyncPolicy) =>
        asyncPolicy ?? (policy is null ? null : Lift(policy));
}

/// <summary>The completion-mode handler names and kind bits of ish_ffi_agent_run_completion_v2 (ish.h): the tool
/// requests arrive under their tool names, the others under these reserved names.</summary>
internal static class AgentCompletion
{
    public const string PolicyDecision = "__ish_policy_decision", Lifecycle = "__ish_lifecycle", Model = "__ish_model", DraftModel = "__ish_draft_model", Event = "__ish_event";
    public const uint PolicyDecisionBit = 1, LifecycleBit = 2, ModelBit = 4, DraftModelBit = 16, EventBit = 32;

    /// <summary>A handler's task: in a blocking call a pending one is refused (the kernel then calls
    /// ish_ffi_callback_reject_async and Rust ends the call with async_handler_in_sync_call).</summary>
    internal static ValueTask<T> Settled<T>(ValueTask<T> task, bool blocking) =>
        blocking && !task.IsCompleted ? throw new Kernel.AsyncHandlerInSyncCall() : task;

    /// <summary>A stream event handed to the run's event handler: its answer is JSON null.</summary>
    internal static async Task<string?> Notify(ValueTask task, bool blocking)
    {
        if (blocking && !task.IsCompleted) throw new Kernel.AsyncHandlerInSyncCall();
        await task.ConfigureAwait(false);
        return "null";
    }
}

public sealed partial class IshClient
{
@CLIENT_FORMS@
    // One run through ish_ffi_agent_run_completion_v2: every host request (tools, host subagents, host persistence,
    // policy decisions, lifecycle events, model calls) is served asynchronously by the kernel's completion dispatcher with
    // its own token, which Rust's `__ish_cancel` notice and cancellationToken cancel. A token already cancelled is
    // refused by Rust (stream_cancelled).
    // With onEvent, Rust hands it each stream event of the run (`__ish_event`, one at a time); a failing onEvent ends the run
    // with stream_handler_failed, whose cause is its exception.
    internal JsonElement Execute(AgentRequest request, Func<JsonElement, CancellationToken, ValueTask<object?>>? policy, bool blocking,
        CancellationToken cancellationToken, Func<StreamEvent, ValueTask>? onEvent = null)
    {
        ArgumentNullException.ThrowIfNull(request);
        var raw = AgentPayload(request);
        var composed = AgentRequestCompose(new AgentRequestComposeRequest { Request = raw.Deserialize<Dictionary<string, object?>>(IshJson.Options)! });
        var payload = IshJson.Bytes(composed.Request);
        var table = new ToolTable(request);
        policy ??= HostCallback.Policy(request.PolicyEngine, request.PolicyEngineAsync);
        var lifecycle = request.LifecycleAsync is { } asyncHook ? (Func<JsonElement, CancellationToken, ValueTask<JsonElement?>>)((input, _) => asyncHook(input))
            : request.Lifecycle is { } hook ? (input, _) => ValueTask.FromResult(hook(input)) : null;
        var model = HostModelProvider.Handler(request.ModelProvider);
        var draft = HostModelProvider.Handler(request.DraftModelProvider);
        var bits = (policy is null ? 0 : AgentCompletion.PolicyDecisionBit) | (lifecycle is null ? 0 : AgentCompletion.LifecycleBit)
            | (model is null ? 0 : AgentCompletion.ModelBit) | (draft is null ? 0 : AgentCompletion.DraftModelBit) | (onEvent is null ? 0 : AgentCompletion.EventBit);
        async Task<string?> Serve(string name, string args, CancellationToken token)
        {
            var input = IshJson.Parse(args);
            return name switch
            {
                AgentCompletion.PolicyDecision when policy is not null => HostJson.Text(await AgentCompletion.Settled(policy(input, token), blocking).ConfigureAwait(false)),
                AgentCompletion.Lifecycle when lifecycle is not null => (await AgentCompletion.Settled(lifecycle(input, token), blocking).ConfigureAwait(false))?.GetRawText(),
                AgentCompletion.Model when model is not null => HostJson.Text(await AgentCompletion.Settled(model(input, token), blocking).ConfigureAwait(false)),
                AgentCompletion.DraftModel when draft is not null => HostJson.Text(await AgentCompletion.Settled(draft(input, token), blocking).ConfigureAwait(false)),
                AgentCompletion.Event when onEvent is not null => await AgentCompletion.Notify(onEvent(StreamEvent.Of(input)), blocking).ConfigureAwait(false),
                _ => await table.DispatchAsync(name, input, token, blocking).ConfigureAwait(false),
            };
        }
        return Complete(Serve, cancellationToken, (user, token) => K.Lib.AgentRunCompletionV2(payload, user, token, 0, bits));
    }

    /// <summary>The raw `agent.run` payload: the request's members under their schema names. Subagents with a host
    /// handler are declared in `host_subagents` (Rust dispatches them through the tool callback), an attached context
    /// is declared by handle (Rust mounts its tools and prompt), and the ambient delegation is forwarded to a nested run.</summary>
    internal static JsonObject AgentPayload(AgentRequest request)
    {
        ArgumentNullException.ThrowIfNull(request);
        var payload = JsonSerializer.SerializeToNode(request, IshJson.Options)?.AsObject() ?? throw new IshException("could not serialize the agent request");
        var subagents = request.Subagents ?? [];
        var host = subagents.Select(SubagentKinds.HostOf).Where(subagent => subagent is not null).Select(subagent => subagent!).ToArray();
        var native = subagents.OfType<SubagentDefinition>().ToArray();
        if (native.Length > 0) payload["subagents"] = new JsonArray(native.Select(definition => JsonSerializer.SerializeToNode(definition.ToDict(), IshJson.Options)).ToArray());
        if (host.Length > 0) payload["host_subagents"] = new JsonArray(host.Select(subagent => (JsonNode?)subagent.Descriptor()).ToArray());
        if (request.ModelProvider?.Options is { } options) payload["model"] = JsonSerializer.SerializeToNode(options, IshJson.Options);
        if (request.DraftModelProvider is not null) payload["speculative_draft_model"] = new JsonObject { ["host"] = true };
        if (request.HostPersistence is { } persistence)
            payload[AgentDelegation.HostPersistenceMember] =
                new JsonObject { ["hooks"] = new JsonArray(HostPersistenceHooks.Implemented(persistence).Select(hook => (JsonNode?)JsonValue.Create(hook)).ToArray()) };
        if (request.Context is { } context)
        {
            if (!payload.ContainsKey("context_handle")) payload["context_handle"] = context.Handle;
        }
        // Rust rejects a model call to a tool without a host callback before it reaches the host.
        payload["@REGISTERED@"] = new JsonArray(new ToolTable(request).RegisteredTools.Select(tool => (JsonNode?)JsonValue.Create(tool)).ToArray());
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

    /// <summary>Rust's normalized provider objects (the `providers` of the model configuration).</summary>
    public IReadOnlyList<ModelConfigProvidersItem> Providers => _providers.Deserialize<ModelConfigProvidersItem[]>(IshJson.Options)!;

    /// <summary>Normalizes the providers (Rust `model.cascade.normalize`, on the process-wide native library).</summary>
    public ModelCascade(IEnumerable<ModelConfig> providers)
    {
        ArgumentNullException.ThrowIfNull(providers);
        var normalized = Functions.NormalizeModelCascade(new ModelCascadeNormalizeRequest
        {
            Providers = providers.Select(provider => JsonSerializer.SerializeToElement(provider ?? throw new ArgumentNullException(nameof(providers)), IshJson.Options)
                .Deserialize<Dictionary<string, object?>>(IshJson.Options)!).ToArray(),
        });
        _providers = JsonSerializer.SerializeToElement(normalized, IshJson.Options);
    }

    /// <summary>A model whose `providers` are the normalized cascade.</summary>
    public ModelConfig ToModelConfig() => new() { Providers = _providers.Deserialize<ModelConfigProvidersItem[]>(IshJson.Options) };
}

public sealed partial class DataPlanePolicy
{
    /// <summary>Installs a synchronous host decision engine: Rust keeps it on this handle (ish_ffi_host_callback_open); the
    /// *WithEngine methods and runs that take this policy ask it. Returns this policy.</summary>
    public DataPlanePolicy WithEngine(Func<JsonElement, object?> engine)
    {
        ArgumentNullException.ThrowIfNull(engine);
        return WithEngine((request, _) => ValueTask.FromResult(engine(request)));
    }

    /// <summary>Installs a host decision engine that may complete asynchronously (see the synchronous form). Returns this policy.</summary>
    public DataPlanePolicy WithEngine(Func<JsonElement, CancellationToken, ValueTask<object?>> engine)
    {
        ArgumentNullException.ThrowIfNull(engine);
        var payload = IshJson.Bytes(new HostCallbackOpenRequest { Owner = Handle, Handler = "policy_engine" });
        client.Retain<HostCallbackOpenResponse>(async (_, args, token) => JsonSerializer.Serialize(await engine(IshJson.Parse(args), token).ConfigureAwait(false), HostJson.Options),
            user => client.K.Lib.HostCallbackOpenCompletion(payload, user, 0));
        return this;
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

`Workflows` takes agent-callable workflows as `Tool`s with executors: Rust plans them after `Tools` as model tools and reports their lifecycle events with `entity_type` `"workflow"`. `Agent.GetResumeClaim(snapshotId)` and `Agent.ReconcileResume(snapshotId, resolution, processStopped, safeToRetry)` read and reconcile a snapshot's resume claim in the agent's `PersistenceHandle` store.

A handler's delegation is forwarded automatically to nested runs on the same flow. `AgentDelegation.WithDelegation(delegation)` (dispose to restore) and `AgentDelegation.DelegationFromContext()` set and read it.

Tool errors (`AgentRunRequest.ToolErrors = "raise"`: `tool_errors`, the same setting in every SDK): by default (`"report"`, Rust's default) a failed host tool becomes the tool result the model sees, and the run continues; an unfolded call counts the child as a failed call. With `"raise"`, the first failed host tool ends the run and you get the error your tool raised, as for any failed callback (an `IshException` whose `InnerException` is it). In both modes Rust still ends the run for a fatal failure, such as a policy or approval error.

```csharp
using Ish.Harness;

using var ish = new IshClient();
var request = new AgentRunRequest
{
    Model = new ModelProviders(ish).OpenaiChat(new ModelConfigRequest { Model = "gpt-4o-mini" }),
    UserPrompt = "Look up the key.",
    Tools = [new Tool
    {
        Name = "lookup",
        Description = "Look a key up.",
        Execute = (arguments, cancellationToken) => new { value = "42" },
    }],
    Subagents = [new HostSubagent("reviewer", "Reviews the evidence.", async (task, context, cancellationToken) =>
    {
        await Task.Delay(10, cancellationToken);
        return (object?)$"reviewed: {task}";
    })],
};
using var cancellation = new CancellationTokenSource(TimeSpan.FromMinutes(2));
var result = await ish.RunAsync(request, cancellation.Token);
await foreach (var item in ish.StreamAsync(request, cancellation.Token))
    Console.WriteLine(item);
```

### Synchronous and asynchronous callbacks

Every host handler kind has a synchronous and an asynchronous form; set either (the asynchronous one serves when both are set):

- tools and workflows: `Execute` / `ExecuteAsync`;
- host subagents: a `HostSubagent` (or `Subagent`) is built from a synchronous or an asynchronous handler `(task, context, cancellationToken)`;
- the lifecycle hook: `Lifecycle` / `LifecycleAsync`;
- the host model provider: `ModelCallback` / `ModelCallbackAsync`, and the host draft model of speculative decoding: `DraftModelCallback` / `DraftModelCallbackAsync`;
- policy decisions: a `Func<JsonElement, object?>` or a `Func<JsonElement, CancellationToken, ValueTask<object?>>`;
- host persistence hooks: `EndTrace` / `EndTraceAsync` and so on.

Rust sends each request through a completion entry point and the SDK serves it on the thread pool, so several requests of one run are served concurrently and may await one another.

Every agent call has a blocking and an asynchronous form with the same overloads:

- `Run`/`RunAsync`;
- `Stream`/`StreamAsync` without a callback: a pull of the events (`AgentStream` / `AsyncAgentStream`, over `StreamEvent`);
- `Stream`/`StreamAsync` with an `Action<StreamEvent>`: each event to the callback, then the run's result;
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

`transport.Tools()` on an `McpTransportHandle` returns the server's tools as agent tools: pass `Tool.FromDescriptors(transport.Tools().Tools)` in `Tools` and Rust calls the MCP server itself (no host callback).

## Host persistence

Set `HostPersistence` to a `HostPersistence` to keep traces and sessions in your own store. Rust decides when each hook runs, the trace and span ids, the order, and which failures fail the run; the hooks only store what they are given.

- The hooks are the `StartTrace`, `GetSessionHistory`, `LogSpan`, `EndTrace` and `SaveSessionMessage` properties, each also as `...Async` returning a `ValueTask` (it serves when both are set); each takes a `HostPersistenceRequest` (the hook's fields).
- The run declares the hooks that are set; the others are never called, and Rust refuses an object with none.
- `GetSessionHistory` returns the session's earlier messages (`[{ role, content, ... }]`) or null; they come before the request's `History`. The other results are ignored.
- An exception from `get_session_history`, `log_span` or `save_session_message` fails the run; `start_trace` and `end_trace` failures are ignored. A hook whose task is still pending in a blocking run ends it with `async_handler_in_sync_call`, whichever hook it is. A stream stopped early ends the trace with `Status` `"cancelled"`.
- Not combinable with `PersistenceHandle`. To open a Rust store instead, `ish.PersistenceResolve(new PersistenceResolveRequest { Path = path })` creates a SQLite store, or returns a given `Handle` unchanged.

```csharp
var traceLog = new HostPersistence
{
    LogSpanAsync = request =>
    {
        Console.WriteLine($"{request.TraceId} {request.SpanId} {request.EntityType} {request.EntityName}");
        return ValueTask.CompletedTask;
    },
    EndTraceAsync = request =>
    {
        Console.WriteLine($"{request.TraceId} ended {request.Status ?? "completed"}");
        return ValueTask.CompletedTask;
    },
};

var result = await ish.RunAsync(request with { SessionId = "s1", HostPersistence = traceLog });
```

## Data-plane policy

`DataPlanePolicy` owns a Rust policy handle. Give it a decision engine with `WithEngine` (synchronous or asynchronous): `CheckWithEngine`, `SanitizeWithEngine` and `UnmaskWithEngine` use it when given no handler. Then either:

- run with the policy as the request's `DataPolicyHandle` (`request with { DataPolicyHandle = policy.Handle }`): Rust asks the engine it keeps for each of the run's policy requests, unless the run is given a policy callback (`RunWithPolicy`), or
- call `policy.CheckWithEngine(request)` for one decision.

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
| Errors | Rust failures throw `IshException` (`Code`, `Details`, `CallbackId`/`CallbackKind`/`CallbackName`; `new IshException(message, code, details, cause)`), as the typed subclass of the envelope's code (`ApprovalRequiredException`, `BudgetExceededException`, ... one per type of `crates/ish-core/schemas/error-codes.json`, with typed detail properties; a detail named `message` is `DetailMessage`). When a host callback caused the failure, `InnerException` is exactly the exception it threw. Throw a typed error from a callback (`new ApprovalRequiredException(message, details, cause)`) and Rust uses its code and details. The message is always Rust's. |
| Host classes | Generated from `facades.json` (`ContextStore`, `PersistenceStore`, `MemoryStore`, `SkillCatalog`, `Sandbox`, `DataPlanePolicy`, `BoundedMailbox`, ...); each owns a Rust handle and releases it on `Dispose`. `DurableWorkflow`, `RunnerCheckpointStore` and `ProgressiveContext` use a handle another facade owns (or create and own one); `ContextOffloader`, `PromptCache` and `RemoteAgent` hold none. |
| Durable workflows | `DurableWorkflow` runs durable steps (`RunStep`, `RunHostStep(Async)`, `Approve`, `Reject`, `ReconcileClaim`, `Steps`, `ExecutionClaims`) and builds and runs a Rust graph (`Entry`, `AddStep`, `AddEdge`, ..., `Validate`, `Run`/`RunAsync` with a `CancellationToken` that stops the run in Rust). A run paused for approval returns `pending_approval`; after `RaiseOnPendingApproval(true)` it throws `ApprovalRequiredException`. |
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


# The policy kinds every policy call takes: an asynchronous decision delegate and a synchronous one. A decision is a bool
# or {allowed, reason, sanitized_payload}; Rust normalizes it. (A DataPlanePolicy with an engine is the request's
# DataPolicyHandle: Rust asks the engine it keeps.)
POLICY_KINDS = [
    ("Func<JsonElement, CancellationToken, ValueTask<object?>> policy", "policy ?? throw new ArgumentNullException(nameof(policy))"),
    ("Func<JsonElement, object?> policy", "HostCallback.Lift(policy ?? throw new ArgumentNullException(nameof(policy)))"),
]

EVENT_KINDS = [
    ("Action<StreamEvent> onEvent", "LiftEvent(onEvent)"),
    ("Func<StreamEvent, ValueTask> onEvent", "onEvent ?? throw new ArgumentNullException(nameof(onEvent))"),
]

FRAME_KINDS = [
    ("Action<string> onFrame", "SseFrame(onFrame)"),
    ("Func<string, ValueTask> onFrame", "SseFrameAsync(onFrame)"),
]

CLIENT_FORMS = """\
    // schema-derived:begin
    /// <summary>Runs an agent and returns Rust's result. Cancelling the token cancels the run in Rust.</summary>
    public JsonElement Run(AgentRequest request, CancellationToken cancellationToken = default) =>
        Execute(request, null, true, cancellationToken);

    /// <summary>Run on a worker thread, so asynchronous host delegates never block the caller; their tasks are awaited.</summary>
    public Task<JsonElement> RunAsync(AgentRequest request, CancellationToken cancellationToken = default) =>
        Task.Run(() => Execute(request, null, false, cancellationToken), CancellationToken.None);

    /// <summary>The run's events, blocking: a pull over Rust's stream (`agent.stream.*`); Rust holds the run until the first Next.</summary>
    public AgentStream Stream(AgentRequest request, CancellationToken cancellationToken = default) =>
        new(this, StartStream(request, true, cancellationToken));

    /// <summary>The run's events as an asynchronous pull stream; the run's handlers may complete asynchronously.</summary>
    public AsyncAgentStream StreamAsync(AgentRequest request, CancellationToken cancellationToken = default) =>
        new(this, StartStream(request, false, cancellationToken));

    /// <summary>Runs and hands each stream event to onEvent, in order, on the calling thread.</summary>
    public JsonElement StreamTo(AgentRequest request, Action<StreamEvent> onEvent, CancellationToken cancellationToken = default) =>
        Pump(request, LiftEvent(onEvent), null, true, cancellationToken);

    /// <summary>Runs and hands each stream event to an async onEvent (pending tasks fail with async_handler_in_sync_call in blocking calls).</summary>
    public JsonElement StreamTo(AgentRequest request, Func<StreamEvent, ValueTask> onEvent, CancellationToken cancellationToken = default) =>
        Pump(request, onEvent, null, true, cancellationToken);

    /// <summary>StreamTo with Action on a worker thread; completes with the run's result.</summary>
    public Task<JsonElement> StreamToAsync(AgentRequest request, Action<StreamEvent> onEvent, CancellationToken cancellationToken = default) =>
        Task.Run(() => Pump(request, LiftEvent(onEvent), null, false, cancellationToken), CancellationToken.None);

    /// <summary>StreamTo with an async event handler on a worker thread; completes with the run's result.</summary>
    public Task<JsonElement> StreamToAsync(AgentRequest request, Func<StreamEvent, ValueTask> onEvent, CancellationToken cancellationToken = default) =>
        Task.Run(() => Pump(request, onEvent ?? throw new ArgumentNullException(nameof(onEvent)), null, false, cancellationToken), CancellationToken.None);

    /// <summary>The run's events as Server-Sent Events frames (`server.stream_record`), blocking: a lazy pull.</summary>
    public SseStream StreamSse(AgentRequest request, CancellationToken cancellationToken = default) =>
        new(this, Stream(request, cancellationToken));

    /// <summary>The frames of StreamSse handed to onFrame on this thread; returns the run's result.</summary>
    public JsonElement StreamSseTo(AgentRequest request, Action<string> onFrame, CancellationToken cancellationToken = default) =>
        StreamTo(request, SseFrame(onFrame), cancellationToken);

    /// <summary>The frames of StreamSse handed to an async onFrame on this thread; returns the run's result.</summary>
    public JsonElement StreamSseTo(AgentRequest request, Func<string, ValueTask> onFrame, CancellationToken cancellationToken = default) =>
        StreamTo(request, SseFrameAsync(onFrame), cancellationToken);

    /// <summary>The frames of StreamSse as an asynchronous pull stream.</summary>
    public AsyncSseStream StreamSseAsync(AgentRequest request, CancellationToken cancellationToken = default) =>
        new(this, StartStream(request, false, cancellationToken));

    /// <summary>The frames of StreamSse handed to onFrame on a worker thread; completes with the run's result.</summary>
    public Task<JsonElement> StreamSseToAsync(AgentRequest request, Action<string> onFrame, CancellationToken cancellationToken = default) =>
        StreamToAsync(request, SseFrame(onFrame), cancellationToken);

    /// <summary>The frames of StreamSse handed to an async onFrame on a worker thread; completes with the run's result.</summary>
    public Task<JsonElement> StreamSseToAsync(AgentRequest request, Func<string, ValueTask> onFrame, CancellationToken cancellationToken = default) =>
        StreamToAsync(request, SseFrameAsync(onFrame), cancellationToken);
    // schema-derived:end

    private static Func<StreamEvent, ValueTask> LiftEvent(Action<StreamEvent> onEvent)
    {
        ArgumentNullException.ThrowIfNull(onEvent);
        return item => { onEvent(item); return ValueTask.CompletedTask; };
    }

    private Func<StreamEvent, ValueTask> SseFrame(Action<string> onFrame)
    {
        ArgumentNullException.ThrowIfNull(onFrame);
        return item => { onFrame(SseRecord(item)); return ValueTask.CompletedTask; };
    }

    private Func<StreamEvent, ValueTask> SseFrameAsync(Func<string, ValueTask> onFrame)
    {
        ArgumentNullException.ThrowIfNull(onFrame);
        return item => onFrame(SseRecord(item));
    }

    // Opens a Rust agent stream (agent.stream.open) and starts the run on it (stream_handle) on a worker thread; Rust
    // records the run's outcome on the stream.
    private AgentStreamHandle StartStream(AgentRequest request, bool blocking, CancellationToken cancellationToken)
    {
        ArgumentNullException.ThrowIfNull(request);
        var stream = new AgentStreamHandle(this, AgentStreamOpen().Stream);
        _ = Task.Run(() => Execute(request with { StreamHandle = stream.Id }, null, blocking, cancellationToken), CancellationToken.None);
        return stream;
    }

    // The push form: one run whose stream events Rust hands to onEvent (blocking: the run's handlers must answer synchronously).
    private JsonElement Pump(AgentRequest request, Func<StreamEvent, ValueTask> onEvent, Func<JsonElement, CancellationToken, ValueTask<object?>>? policy,
        bool blocking, CancellationToken cancellationToken) =>
        Execute(request, policy, blocking, cancellationToken, onEvent ?? throw new ArgumentNullException(nameof(onEvent)));
"""


def client_policy_forms() -> str:
    """RunWithPolicy / RunWithPolicyAsync / StreamWithPolicy / StreamWithPolicyAsync, one overload per policy kind."""
    L = ["    // schema-derived:begin"]
    for param, adapt in POLICY_KINDS:
        L += ["    /// <summary>Runs with the policy answering Rust's data-plane policy requests (blocking: see Run).</summary>",
              f"    public JsonElement RunWithPolicy(AgentRequest request, {param}, CancellationToken cancellationToken = default) =>",
              f"        Execute(request, {adapt}, true, cancellationToken);", "",
              "    /// <summary>RunWithPolicy on a worker thread; asynchronous handlers are awaited.</summary>",
              f"    public Task<JsonElement> RunWithPolicyAsync(AgentRequest request, {param}, CancellationToken cancellationToken = default)",
              "    {", f"        var engine = {adapt};",
              "        return Task.Run(() => Execute(request, engine, false, cancellationToken), CancellationToken.None);", "    }", ""]
        for ev_param, ev_adapt in EVENT_KINDS:
            L += ["    /// <summary>Stream with the policy; events reach onEvent in order (blocking: see Run).</summary>",
                  f"    public JsonElement StreamWithPolicy(AgentRequest request, {ev_param}, {param}, CancellationToken cancellationToken = default) =>",
                  f"        Pump(request, {ev_adapt}, {adapt}, true, cancellationToken);", "",
                  "    /// <summary>StreamWithPolicy on a worker thread; asynchronous handlers are awaited.</summary>",
                  f"    public Task<JsonElement> StreamWithPolicyAsync(AgentRequest request, {ev_param}, {param}, CancellationToken cancellationToken = default)",
                  "    {", f"        var handler = {ev_adapt}; var engine = {adapt};",
                  "        return Task.Run(() => Pump(request, handler, engine, false, cancellationToken), CancellationToken.None);", "    }", ""]
    L.append("    // schema-derived:end")
    return "\n".join(L)


def _agent_forms(spec) -> list[tuple[str, str, list[str], str]]:
    """Canonical Agent call forms driven by SurfaceSpec.agent_contract.call_forms."""
    out: list[tuple[str, str, list[str], str]] = []
    for cf in spec.surface.agent_contract.call_forms:
        sync_name = cf.blocking_name("csharp")
        async_name = cf.async_name("csharp")
        if cf.mode == "run" and not cf.policy:
            out += [("JsonElement", sync_name, [], cf.doc), ("Task<JsonElement>", async_name, [], f"{cf.doc} (async)")]
        elif cf.mode == "stream_pull":
            out += [("AgentStream", sync_name, [], cf.doc), ("AsyncAgentStream", async_name, [], f"{cf.doc} (async)")]
        elif cf.mode == "sse_pull":
            out += [("SseStream", sync_name, [], cf.doc), ("AsyncSseStream", async_name, [], f"{cf.doc} (async)")]
        elif cf.mode == "stream_callback" and not cf.policy:
            for ev_param, _ in EVENT_KINDS:
                out += [("JsonElement", sync_name, [ev_param], cf.doc), ("Task<JsonElement>", async_name, [ev_param], f"{cf.doc} (async)")]
        elif cf.mode == "sse_callback":
            for fr_param, _ in FRAME_KINDS:
                out += [("JsonElement", sync_name, [fr_param], cf.doc), ("Task<JsonElement>", async_name, [fr_param], f"{cf.doc} (async)")]
        elif cf.mode == "run" and cf.policy:
            for p_param, _ in POLICY_KINDS:
                out += [("JsonElement", sync_name, [p_param], cf.doc), ("Task<JsonElement>", async_name, [p_param], f"{cf.doc} (async)")]
        elif cf.mode == "stream_callback" and cf.policy:
            for p_param, _ in POLICY_KINDS:
                for ev_param, _ in EVENT_KINDS:
                    out += [("JsonElement", sync_name, [ev_param, p_param], cf.doc),
                            ("Task<JsonElement>", async_name, [ev_param, p_param], f"{cf.doc} (async)")]
    return out


_REG_TYPES = {"tool": ("Tool", "Tools"), "workflow": ("Tool", "Workflows"), "subagent": ("SubagentDefinition", "Subagents")}
# an agent takes subagents of three kinds: one at a time by overload, as a list of any mix
_SUBAGENT_KINDS = ["SubagentDefinition", "HostSubagent", "Subagent"]


def reg_forms(reg):
    """(single-argument types, list element type) of one registration."""
    ptype, _ = _REG_TYPES[reg.singular]
    return (_SUBAGENT_KINDS, "object") if reg.singular == "subagent" else ([ptype], ptype)


def request_registration(spec) -> list[str]:
    """AgentRequest.AddTool/AddTools/AddWorkflow/AddWorkflows/AddSubagent/AddSubagents from SurfaceSpec."""
    L = []
    for reg in spec.surface.agent_contract.registrations:
        _, member = _REG_TYPES[reg.singular]
        singles, elem = reg_forms(reg)
        one, many = reg.add_one("csharp"), reg.add_many("csharp")
        arg, args = reg.singular, reg.plural
        for ptype in singles:
            L.append(f'    /// <summary>This request with one more {arg} (the list form is {many}).</summary>\n'
                     f'    public AgentRequest {one}({ptype} {arg}) => this with {{ {member} = [.. {member} ?? [], {arg} ?? throw new ArgumentNullException(nameof({arg}))] }};')
        sel = ("Select(item => { SubagentKinds.HostOf(item ?? throw new ArgumentNullException(nameof(" + args + "))); return item; })"
               if reg.singular == "subagent" else f"Select(item => item ?? throw new ArgumentNullException(nameof({args})))")
        L.append(f'    /// <summary>This request with the given {args} appended, in order.</summary>\n'
                 f'    public AgentRequest {many}(IEnumerable<{elem}> {args}) => this with {{ {member} = [.. {member} ?? [], .. ({args} ?? throw new ArgumentNullException(nameof({args}))).{sel}] }};')
        if reg.singular == "workflow":
            L.append(f'    /// <summary>This request with one more workflow, a host function served as a Workflow.</summary>\n'
                     f'    public AgentRequest {one}(Workflow {arg}) => {one}(({arg} ?? throw new ArgumentNullException(nameof({arg}))).ToTool());')
    return L


def agent_class(spec) -> str:
    L = ["// schema-derived:begin",
         "/// <summary>A reusable agent: a client and a request (the agent's registered tools, workflows, subagents and",
         "/// handlers), run with or without a prompt. Every call of IshClient has the same form here.</summary>",
         "public sealed class Agent", "{", "    private readonly IshClient _client;", "    private AgentRequest _request;", "",
         "    /// <summary>Binds a request to a client.</summary>", "    public Agent(IshClient client, AgentRequest request)", "    {",
         "        _client = client ?? throw new ArgumentNullException(nameof(client));",
         "        _request = request ?? throw new ArgumentNullException(nameof(request));", "    }", "",
         "    /// <summary>The agent's name (its request's agent_name), when it has one.</summary>",
         "    internal string? AgentName => _request.AgentName;", ""]
    for reg in spec.surface.agent_contract.registrations:
        singles, elem = reg_forms(reg)
        one, many = reg.add_one("csharp"), reg.add_many("csharp")
        arg, args = reg.singular, reg.plural
        for ptype in singles:
            L += [f"    /// <summary>Registers one {arg} (AgentRequest.{one}); returns this agent.</summary>",
                  f"    public Agent {one}({ptype} {arg}) {{ _request = _request.{one}({arg}); return this; }}", ""]
        L += [f"    /// <summary>Registers {args} in order (AgentRequest.{many}); returns this agent.</summary>",
              f"    public Agent {many}(IEnumerable<{elem}> {args}) {{ _request = _request.{many}({args}); return this; }}", ""]
        if reg.singular == "workflow":
            L += [f"    /// <summary>Registers one workflow, a host function served as a Workflow (AgentRequest.{one}); returns this agent.</summary>",
                  f"    public Agent {one}(Workflow {arg}) {{ _request = _request.{one}({arg}); return this; }}", ""]
    for ret, name, params, doc in _agent_forms(spec):
        names = [p.split()[-1] for p in params]
        extra = "".join(p + ", " for p in params)
        call = "".join(", " + n for n in names)
        L += [f"    /// <summary>{doc} With the given user prompt.</summary>",
              f"    public {ret} {name}(string prompt, {extra}CancellationToken cancellationToken = default) => _client.{name}(_request with {{ UserPrompt = prompt }}{call}, cancellationToken);",
              f"    /// <summary>{doc} The request as it is.</summary>",
              f"    public {ret} {name}({extra}CancellationToken cancellationToken = default) => _client.{name}(_request{call}, cancellationToken);"]
    L.append("// schema-derived:end")
    return "\n".join(L)


def host_persistence_file(schema, hooks) -> str:
    """HostPersistence.g.cs: the typed hook request (with its hook and entity-type enums), the HostPersistence record of hooks and the internal hook dispatch, all from host-callbacks.json
    callbacks.host_persistence (one interface method per `hook` enum value)."""
    props = schema["properties"]
    enums = {"hook": "HostPersistenceRequestHook", "entity_type": "HostPersistenceRequestEntityType"}

    def enum(name, values):
        rows = [f"    [JsonStringEnumMemberName({json.dumps(v)})] {pascal(v)}" + (" = 1," if i == 0 else ",") for i, v in enumerate(values)]
        return [f"/// <summary>The values of {name} (a string the Rust schema restricts to these).</summary>", f"public enum {name}", "{", *rows, "}", ""]

    # Only `hook` is always present: Rust omits trace_id for the session hooks (get_session_history, save_session_message).
    rec = record("HostPersistenceRequest", props, {"hook"}, types=enums, open_=False,
                 doc="One hook call of a host persistence object: the hook and that hook's fields "
                     "(host-callbacks.json callbacks.host_persistence). Times are seconds since the Unix epoch.")
    # get_session_history answers the session's messages; every other hook's result is ignored.
    history = "get_session_history"
    props_cs, impl, call = [], [], []
    for h in hooks:
        m = pascal(h)
        if h == history:
            props_cs.append(f"    /// <summary>The `{h}` hook: the session's earlier chat messages (a list of {{role, content, ...}}) or null; the run continues them.</summary>\n"
                            f"    public Func<HostPersistenceRequest, object?>? {m} {{ get; init; }}\n\n"
                            f"    /// <summary>The `{h}` hook, asynchronously (serves instead of {m} when both are set).</summary>\n"
                            f"    public Func<HostPersistenceRequest, ValueTask<object?>>? {m}Async {{ get; init; }}")
            call.append(f"            HostPersistenceRequestHook.{m} when persistence.{m}Async is {{ }} hook => hook(request),\n"
                        f"            HostPersistenceRequestHook.{m} when persistence.{m} is {{ }} hook => ValueTask.FromResult(hook(request)),")
        else:
            props_cs.append(f"    /// <summary>The `{h}` hook.</summary>\n"
                            f"    public Action<HostPersistenceRequest>? {m} {{ get; init; }}\n\n"
                            f"    /// <summary>The `{h}` hook, asynchronously (serves instead of {m} when both are set).</summary>\n"
                            f"    public Func<HostPersistenceRequest, ValueTask>? {m}Async {{ get; init; }}")
            call.append(f"            HostPersistenceRequestHook.{m} when persistence.{m}Async is {{ }} hook => Await(hook(request)),\n"
                        f"            HostPersistenceRequestHook.{m} when persistence.{m} is {{ }} hook => Run(hook, request),")
        impl.append(f'        if (persistence.{m} is not null || persistence.{m}Async is not null) hooks.Add("{h}");')
    L = [BANNER, "#nullable enable", "", "using System.Text.Json;", "using System.Text.Json.Serialization;", "", f"namespace {NS};", ""]
    for key, name in enums.items():
        L += enum(name, props[key]["enum"])
    L += rec
    L += ["/// <summary>A persistence object implemented by the host, set as AgentRequest.HostPersistence. Rust decides when each",
          "/// hook runs, the trace and span ids, the order and which failures fail the run; the host only stores what it is",
          "/// given. Each hook has a blocking property and an asynchronous one (<c>...Async</c>; it serves when both are set).",
          "/// The run declares the hooks that are set (a hook with neither is never called), and Rust refuses an object with",
          "/// none. Each hook takes the HostPersistenceRequest Rust sent; a thrown exception is the hook's failure.</summary>",
          "public sealed record HostPersistence", "{"]
    L += ["\n\n".join(props_cs), "}", ""]
    L += ["internal static class HostPersistenceHooks", "{",
          "    /// <summary>The hooks persistence implements (those with a blocking or an asynchronous form set), by their wire names.</summary>",
          "    public static IReadOnlyList<string> Implemented(HostPersistence persistence)", "    {",
          "        var hooks = new List<string>();", *impl, "        return hooks;", "    }", "",
          "    public static ValueTask<object?> Call(HostPersistence persistence, HostPersistenceRequest request) =>",
          "        request.Hook switch", "        {", *call,
          "            _ => throw new IshException($\"host persistence does not implement {request.Hook}\"),", "        };", "",
          "    private static ValueTask<object?> Run(Action<HostPersistenceRequest> hook, HostPersistenceRequest request)", "    {", "        hook(request);",
          "        return ValueTask.FromResult<object?>(null);", "    }", "",
          "    private static async ValueTask<object?> Await(ValueTask hook)", "    {", "        await hook.ConfigureAwait(false);", "        return null;", "    }", "}", ""]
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
    tools_items = props["tools"]["items"]

    L = [BANNER, "#nullable enable", "",
         "using System.Runtime.CompilerServices;", "using System.Text.Json;", "using System.Text.Json.Nodes;",
         "using System.Text.Json.Serialization;", f"using {NS}.Kernel;", "", f"namespace {NS};", "",
         "// schema-derived:begin",
         "/// <summary>Receives a Rust lifecycle request and may return an updated context JSON value.</summary>",
         "public delegate JsonElement? LifecycleHook(JsonElement request);",
         "/// <summary>Asynchronous lifecycle callback.</summary>",
         "public delegate ValueTask<JsonElement?> AsyncLifecycleHook(JsonElement request);",
         *callbacks.csharp_model_types().splitlines(), ""]
    tool_copy = [NAME_OVERRIDES.get(n, pascal(n)) for n in sorted(tools_items["properties"])] + ["OutputSchema", "Extra"]
    tool_ctor = (
        '    /// <summary>An empty tool: set its members with an object initializer.</summary>\n'
        '    public Tool() { }\n\n'
        '    /// <summary>A tool by name. The host executors run it (set Execute or ExecuteAsync, not both); without one Rust runs its\n'
        '    /// operation. `options` are further descriptor members by wire name (for example "description" or "read_only"), read\n'
        '    /// as the schema reads them.</summary>\n'
        '    [System.Diagnostics.CodeAnalysis.SetsRequiredMembers]\n'
        '    public Tool(string name, Func<JsonElement, CancellationToken, object?>? execute = null,\n'
        '        Func<JsonElement, CancellationToken, ValueTask<object?>>? executeAsync = null,\n'
        '        IReadOnlyDictionary<string, object?>? options = null)\n'
        '    {\n'
        '        var fields = new Dictionary<string, object?>(options ?? new Dictionary<string, object?>()) { ["name"] = name };\n'
        '        var read = FromDescriptors(new object?[] { fields })[0];\n'
        + "".join(f'        {c} = read.{c};\n' for c in tool_copy) +
        '        Execute = execute;\n'
        '        ExecuteAsync = executeAsync;\n'
        '    }')
    L += record("Tool", tools_items["properties"], set(tools_items.get("required", [])),
                doc="A tool of the run. Without an Operation the tool is a host tool and Execute runs it.",
                trailer=[tool_ctor,
                         '    /// <summary>The host function that runs the tool, synchronously: (arguments, cancellation) to result. Not sent to Rust.</summary>\n'
                         '    [JsonIgnore]\n    public Func<JsonElement, CancellationToken, object?>? Execute { get; init; }',
                         '    /// <summary>The host function that runs the tool, asynchronously (serves instead of Execute when both are set).</summary>\n'
                         '    [JsonIgnore]\n    public Func<JsonElement, CancellationToken, ValueTask<object?>>? ExecuteAsync { get; init; }',
                         '    /// <summary>Rust tool descriptors (as a generated response returns them) as tools.</summary>\n'
                         '    public static IReadOnlyList<Tool> FromDescriptors(object? descriptors) =>\n'
                         '        JsonSerializer.SerializeToElement(Functions.ReadToolDescriptors(new ToolFromDescriptorsRequest\n'
                         '            { Descriptors = JsonSerializer.SerializeToElement(descriptors, IshJson.Options).Deserialize<ToolFromDescriptorsRequestDescriptorsItem[]>(IshJson.Options) ?? [] }), IshJson.Options)\n'
                         '            .Deserialize<Tool[]>(IshJson.Options)\n'
                         '            ?? throw new IshException("Rust returned an invalid tool catalog.");',
                         '    /// <summary>JSON Schema of the tool\'s structured result, when it declares one.</summary>\n'
                         '    [JsonPropertyName("output_schema")]\n    public IReadOnlyDictionary<string, object?>? OutputSchema { get; init; }',
                         '    /// <summary>The tool in the model-facing function-tool form, minified unless minify is false (Rust tool.openai_tool).</summary>\n'
                         '    public ToolOpenaiToolResponseTool ToOpenaiTool(bool minify = true) =>\n'
                         '        Functions.OpenaiTool(new ToolOpenaiToolRequest { Name = Name, Description = Description, ParametersSchema = Parameters?.Deserialize<Dictionary<string, object?>>(IshJson.Options), Minify = minify });',
                         '    /// <summary>Whether the tool accepts a secret at the argument path (Rust tool.accepts_secret_path).</summary>\n'
                         '    public bool AcceptsSecretAtPath(string path) =>\n'
                         '        Functions.AcceptsSecretPath(new ToolAcceptsSecretPathRequest { Path = path, Schema = Parameters, SecretInputPaths = SecretInputs });'])
    L += (SUBAGENTS_CS.splitlines() + [""])
    run_types = {k: v for k, v in RUN_TYPES.items() if k in props}
    L += record("AgentRequest", props, set(), types=run_types, skip=RUN_SKIP,
                doc="A typed agent run. Tools carry host executors, subagents carry host handlers, and Lifecycle/ModelProvider/PolicyEngine bind host callbacks.",
                trailer=['    /// <summary>A context to mount: its tools and prompt are planned by Rust. Not sent as a member.</summary>\n'
                         '    [JsonIgnore]\n    public ContextStore? Context { get; init; }',
                         '    /// <summary>Lifecycle hook; may return a replacement context.</summary>\n    [JsonIgnore]\n    public LifecycleHook? Lifecycle { get; init; }',
                         '    /// <summary>Asynchronous lifecycle hook (serves instead of Lifecycle when both are set).</summary>\n    [JsonIgnore]\n    public AsyncLifecycleHook? LifecycleAsync { get; init; }',
                         '    /// <summary>The model the host serves, used instead of a Rust-side provider (its Options are the run\'s model).</summary>\n    [JsonIgnore]\n    public HostModelProvider? ModelProvider { get; init; }',
                         '    /// <summary>Host draft model of speculative decoding (sent as speculative_draft_model {host: true}; Rust calls it as __ish_draft_model).</summary>\n    [JsonIgnore]\n    public HostModelProvider? DraftModelProvider { get; init; }',
                         '    /// <summary>Host policy callback answering Rust policy decisions.</summary>\n    [JsonIgnore]\n    public Func<JsonElement, object?>? PolicyEngine { get; init; }',
                         '    /// <summary>Asynchronous host policy callback (serves instead of PolicyEngine when both are set).</summary>\n    [JsonIgnore]\n    public Func<JsonElement, CancellationToken, ValueTask<object?>>? PolicyEngineAsync { get; init; }',
                         '    /// <summary>A persistence object implemented by the host: sent as `host_persistence` (its declared hooks) and\n'
                         '    /// called through the reserved `@PERSIST@` tool callback. Each hook has a blocking and an asynchronous form\n'
                         '    /// (<c>...Async</c>). Not with PersistenceHandle.</summary>\n'
                         '    [JsonIgnore]\n    public HostPersistence? HostPersistence { get; init; }',
                         '    /// <summary>Subagents: SubagentDefinition (Rust runs it), HostSubagent or Subagent (Rust calls back). Not sent as a member.</summary>\n'
                         '    [JsonPropertyName("subagents"), JsonIgnore]\n    public IReadOnlyList<object>? Subagents { get; init; }',
                         *request_registration(spec)], copy_ctor=True)
    L.append("// schema-derived:end")
    text = "\n".join(L)
    runtime = (RUNTIME.replace("@DELEGATION_SCOPE@", callbacks.csharp_delegation_scope()).replace("@CLIENT_FORMS@", CLIENT_FORMS + client_policy_forms()).replace("@AGENT_CLASS@", agent_class(spec))
               .replace("@HOST@", reserved).replace("@SELECTOR@", selector).replace("@REGISTERED@", registered)
               .replace("@MISSING@", missing_cs).replace("@PERSIST_MEMBER@", persist_member)
               .replace("@PERSIST@", persist_name))
    text = text.replace("@PERSIST@", persist_name)
    files = {"ish/Agent.g.cs": text + "\n" + runtime, "ish/HostPersistence.g.cs": host_persistence_file(persist_schema, hooks)}

    header = spec.header_text
    for needle in ('"__ish_policy_decision", "__ish_lifecycle", "__ish_model"', "1 policy decision, 2 lifecycle, 4 model"):
        if needle not in " ".join(header.replace("*", " ").split()):
            raise SystemExit("ish.h no longer documents the agent completion handler names and bits AgentCompletion uses")
    files["README.md"] = README.replace("@ABI@", f"{spec.ops_doc['abi_version']['major']}.{spec.ops_doc['abi_version']['minor']}")
    return files
