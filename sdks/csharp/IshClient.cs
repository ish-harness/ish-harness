using System.Runtime.InteropServices;
using System.Text.Json;
using System.Text.Json.Nodes;
using System.Text.Json.Serialization;
using System.Threading.Channels;

namespace Ish.Harness;

/// <summary>Receives a Rust lifecycle request and may return an updated context JSON value.</summary>
public delegate JsonElement? LifecycleHook(JsonElement request);
/// <summary>Asynchronous Rust lifecycle callback; use an async client entry point.</summary>
public delegate ValueTask<JsonElement?> AsyncLifecycleHook(JsonElement request);
/// <summary>Host model provider invoked with the shared Rust HostModelRequest.</summary>
public delegate ValueTask<object?> HostModelProvider(JsonElement request, CancellationToken cancellationToken);

/// <summary>Options for Rust-owned automatic offloading of large tool observations.</summary>
public sealed class ContextOffloadOptions
{
    [JsonPropertyName("max_bytes")]
    public int MaxBytes { get; init; } = 10_240;

    [JsonPropertyName("offload_dir")]
    public string OffloadDirectory { get; init; } = ".offload";

    [JsonPropertyName("preview_chars")]
    public int PreviewChars { get; init; } = 500;
}

/// <summary>Calls the Rust ISH runtime through its stable C ABI.</summary>
public sealed class IshClient : IDisposable
{
    private const uint RequiredAbiMajor = 1;
    private readonly NativeApi _native;
    private readonly string? _nativeLibraryPath;
    private readonly SemaphoreSlim _lifetime = new(1, 1);
    private bool _disposed;

    public IshClient(string? nativeLibraryPath = null)
    {
        _nativeLibraryPath = nativeLibraryPath;
        _native = new NativeApi(nativeLibraryPath);
        var version = _native.AbiVersion();
        if ((version >> 16) != RequiredAbiMajor)
        {
            _native.Dispose();
            throw new IshException($"Unsupported ISH ABI version 0x{version:X8}; expected major {RequiredAbiMajor}.");
        }
        AbiVersion = version;
    }

    public uint AbiVersion { get; }

    internal IshClient CreateCallbackClient()
    {
        _lifetime.Wait();
        try
        {
            ObjectDisposedException.ThrowIf(_disposed, this);
            return new IshClient(_nativeLibraryPath);
        }
        finally { _lifetime.Release(); }
    }

    /// <summary>Invokes a Rust-owned JSON operation and returns its data value.</summary>
    public JsonElement Call(string operation, object? payload = null)
    {
        _lifetime.Wait();
        try
        {
            ObjectDisposedException.ThrowIf(_disposed, this);
            ArgumentException.ThrowIfNullOrWhiteSpace(operation);
            var json = JsonSerializer.Serialize(payload ?? new { }, JsonDefaults.Options);
            return ParseEnvelope(_native.Call(operation, json));
        }
        finally { _lifetime.Release(); }
    }

    internal string OpenStorageConnector(IStorageConnector connector, string optionsJson) =>
        _native.OpenStorageConnector(connector, optionsJson);
    internal string OpenWorkflowPersistenceAdapter(IWorkflowPersistenceAdapter adapter) =>
        _native.OpenStorageConnector(null, "{\"workflow_adapter\":true}", adapter);

    internal JsonElement RunWorkflowGraph(string graphJson, string workflowId, string initialStateJson,
        string persistenceHandle, Func<string, JsonElement, string> step)
    {
        _lifetime.Wait();
        try
        {
            ObjectDisposedException.ThrowIf(_disposed, this);
            return ParseEnvelope(_native.RunWorkflowGraph(graphJson, workflowId, initialStateJson,
                persistenceHandle, step));
        }
        finally { _lifetime.Release(); }
    }

    internal Task<JsonElement> RunWorkflowCallbackStepAsync(string requestJson,
        Func<string, JsonElement, CancellationToken, Task<JsonElement>> step,
        CancellationToken cancellationToken)
    {
        ObjectDisposedException.ThrowIf(_disposed, this);
        // The native callback can call application code that re-enters this IshClient.
        // Do not hold _lifetime across the callback; the caller must not dispose the
        // client until the returned task completes.
        return Task.Run(() => ParseEnvelope(_native.RunWorkflowCallbackStep(
            requestJson, step, cancellationToken)), CancellationToken.None);
    }

    internal Task<JsonElement> RunTransactionalSideEffectAsync(string requestJson,
        Func<string, JsonElement, string> callback)
    {
        ObjectDisposedException.ThrowIf(_disposed, this);
        // The native runner invokes host callbacks. Do not hold _lifetime while
        // it runs because callbacks may re-enter this client.
        return Task.Run(() => ParseEnvelope(_native.RunTransactionalSideEffect(requestJson, callback)),
            CancellationToken.None);
    }

    /// <summary>Returns the full Rust ABI schema catalog or one operation's schema.</summary>
    public JsonElement Schema(string? operation = null)
    {
        var payload = new Dictionary<string, object?>();
        if (operation is not null) payload["operation"] = operation;
        return Call("abi.schema", payload);
    }

    /// <summary>Validates an operation payload against the Rust-published schema.</summary>
    public JsonElement Validate(string operation, JsonElement payload) =>
        Call("abi.validate", new { operation, payload });

    /// <summary>Runs an agent configured with Rust-operation-backed tools.</summary>
    public JsonElement Run(AgentRunRequest request) => Run(request, CancellationToken.None);

    /// <summary>Runs on a worker thread so async lifecycle callbacks can await without blocking the caller.</summary>
    public Task<JsonElement> RunAsync(AgentRunRequest request, CancellationToken cancellationToken = default) =>
        Task.Run(() => Run(request, cancellationToken), CancellationToken.None);

    /// <summary>Runs an agent and propagates cancellation into Rust, including nested subagents.</summary>
    public JsonElement Run(AgentRunRequest request, CancellationToken cancellationToken)
    {
        ArgumentNullException.ThrowIfNull(request);
        request = PrepareAgentRequest(request);
        var tools = (request.Tools ?? []).Where(tool => tool.Execute is not null).ToDictionary(tool => tool.Name);
        var lifecycle = LifecycleFor(request);
        if (lifecycle is not null || request.ModelCallback is not null)
        {
            _lifetime.Wait(cancellationToken);
            try
            {
                ObjectDisposedException.ThrowIf(_disposed, this);
                var payload = SerializeAgentRequest(request);
                var dispatch = tools.Count == 0 ? null : DispatchTool(tools, cancellationToken);
                return ParseEnvelope(_native.RunCallbacksV2(payload, lifecycle, null,
                    dispatch, cancellationToken, request.ModelCallback));
            }
            finally { _lifetime.Release(); }
        }
        if (!cancellationToken.CanBeCanceled)
        {
            if (tools.Count == 0) return Call("agent.run", request);
            _lifetime.Wait();
            try
            {
                ObjectDisposedException.ThrowIf(_disposed, this);
                var payload = SerializeAgentRequest(request);
                return ParseEnvelope(_native.RunWithTools(payload, DispatchTool(tools, CancellationToken.None)));
            }
            finally { _lifetime.Release(); }
        }
        _lifetime.Wait(cancellationToken);
        try
        {
            ObjectDisposedException.ThrowIf(_disposed, this);
            var payload = SerializeAgentRequest(request);
            var result = tools.Count == 0
                ? _native.RunCancelable(payload, cancellationToken)
                : _native.RunWithToolsCancelable(payload, DispatchTool(tools, cancellationToken), cancellationToken);
            return ParseEnvelope(result);
        }
        finally { _lifetime.Release(); }
    }

    /// <summary>Runs with a host callback for data-plane authorization. Callback failures fail closed.</summary>
    public JsonElement RunWithPolicy(AgentRunRequest request, Func<JsonElement, bool> authorize)
    {
        ArgumentNullException.ThrowIfNull(authorize);
        return RunWithPolicyDecision(request,
            input => JsonSerializer.SerializeToElement(authorize(input)), CancellationToken.None);
    }

    /// <summary>Runs with the configured DataPlanePolicy decision and sanitizer callbacks.</summary>
    public JsonElement RunWithPolicy(AgentRunRequest request, DataPlanePolicy policy) =>
        RunWithPolicyDecision(request, policy.EvaluateHostCallback, default);

    /// <summary>Runs with host authorization and propagates cancellation into Rust subagent calls.</summary>
    public JsonElement RunWithPolicy(AgentRunRequest request, Func<JsonElement, bool> authorize,
        CancellationToken cancellationToken)
    {
        ArgumentNullException.ThrowIfNull(authorize);
        return RunWithPolicyDecision(request,
            input => JsonSerializer.SerializeToElement(authorize(input)), cancellationToken);
    }

    /// <summary>Runs with the configured DataPlanePolicy callback and cancellation.</summary>
    public JsonElement RunWithPolicy(AgentRunRequest request, DataPlanePolicy policy,
        CancellationToken cancellationToken) =>
        RunWithPolicyDecision(request, input => policy.EvaluateHostCallback(input, cancellationToken), cancellationToken);

    /// <summary>Runs with an asynchronous data-plane policy callback on a worker thread.</summary>
    public Task<JsonElement> RunWithPolicyAsync(AgentRunRequest request, DataPlanePolicy policy,
        CancellationToken cancellationToken = default) =>
        Task.Run(() => RunWithPolicy(request, policy, cancellationToken), CancellationToken.None);

    /// <summary>Runs with an asynchronous host policy callback on a worker thread.</summary>
    public Task<JsonElement> RunWithPolicyAsync(AgentRunRequest request,
        Func<JsonElement, ValueTask<JsonElement>> evaluate,
        CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(evaluate);
        return Task.Run(() => RunWithPolicyDecision(request,
            input => evaluate(input).AsTask().WaitAsync(cancellationToken).GetAwaiter().GetResult(), cancellationToken), CancellationToken.None);
    }

    /// <summary>Streams events while authorizing data-plane transfers in the host callback.</summary>
    public JsonElement StreamWithPolicy(AgentRunRequest request, Action<JsonElement> onEvent,
        Func<JsonElement, bool> authorize, CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(authorize);
        return StreamWithPolicyDecision(request, onEvent,
            input => JsonSerializer.SerializeToElement(authorize(input)), cancellationToken);
    }

    /// <summary>Streams with the configured DataPlanePolicy decision and sanitizer callbacks.</summary>
    public JsonElement StreamWithPolicy(AgentRunRequest request, Action<JsonElement> onEvent,
        DataPlanePolicy policy, CancellationToken cancellationToken = default) =>
        StreamWithPolicyDecision(request, onEvent,
            input => policy.EvaluateHostCallback(input, cancellationToken), cancellationToken);

    /// <summary>Streams with an asynchronous policy callback while keeping event delivery synchronous and ordered.</summary>
    public Task<JsonElement> StreamWithPolicyAsync(AgentRunRequest request, Action<JsonElement> onEvent,
        DataPlanePolicy policy, CancellationToken cancellationToken = default) =>
        Task.Run(() => StreamWithPolicy(request, onEvent, policy, cancellationToken), CancellationToken.None);

    /// <summary>Streams with an asynchronous host policy callback while keeping event delivery synchronous and ordered.</summary>
    public Task<JsonElement> StreamWithPolicyAsync(AgentRunRequest request, Action<JsonElement> onEvent,
        Func<JsonElement, ValueTask<JsonElement>> evaluate,
        CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(evaluate);
        return Task.Run(() => StreamWithPolicyDecision(request, onEvent,
            input => evaluate(input).AsTask().WaitAsync(cancellationToken).GetAwaiter().GetResult(), cancellationToken), CancellationToken.None);
    }

    private JsonElement RunWithPolicyDecision(AgentRunRequest request,
        Func<JsonElement, JsonElement> evaluate, CancellationToken cancellationToken)
    {
        ArgumentNullException.ThrowIfNull(request);
        ArgumentNullException.ThrowIfNull(evaluate);
        request = PrepareAgentRequest(request);
        _lifetime.Wait(cancellationToken);
        try
        {
            ObjectDisposedException.ThrowIf(_disposed, this);
            var payload = SerializeAgentRequest(request);
            var tools = (request.Tools ?? []).Where(tool => tool.Execute is not null).ToDictionary(tool => tool.Name);
            var dispatch = tools.Count == 0 ? null : DispatchTool(tools, cancellationToken);
            return ParseEnvelope(_native.RunCallbacksV2(payload, LifecycleFor(request), evaluate,
                dispatch, cancellationToken));
        }
        finally { _lifetime.Release(); }
    }

    private JsonElement StreamWithPolicyDecision(AgentRunRequest request, Action<JsonElement> onEvent,
        Func<JsonElement, JsonElement> evaluate, CancellationToken cancellationToken)
    {
        ArgumentNullException.ThrowIfNull(request);
        ArgumentNullException.ThrowIfNull(onEvent);
        ArgumentNullException.ThrowIfNull(evaluate);
        request = PrepareAgentRequest(request);
        _lifetime.Wait(cancellationToken);
        try
        {
            ObjectDisposedException.ThrowIf(_disposed, this);
            var payload = SerializeAgentRequest(request);
            var tools = (request.Tools ?? []).Where(tool => tool.Execute is not null).ToDictionary(tool => tool.Name);
            var dispatch = tools.Count == 0 ? null : DispatchTool(tools, cancellationToken);
            return ParseEnvelope(_native.StreamCallbacksV2(payload, json =>
            {
                using var parsed = JsonDocument.Parse(json);
                onEvent(parsed.RootElement.Clone());
            }, LifecycleFor(request), evaluate, dispatch, cancellationToken));
        }
        finally { _lifetime.Release(); }
    }

    /// <summary>
    /// Streams agent events as they arrive. Cancellation requests native
    /// cancellation; a callback already running cannot be interrupted.
    /// </summary>
    public async IAsyncEnumerable<JsonElement> StreamAsync(
        AgentRunRequest request,
        [System.Runtime.CompilerServices.EnumeratorCancellation] CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(request);
        request = PrepareAgentRequest(request);
        await _lifetime.WaitAsync(cancellationToken).ConfigureAwait(false);
        using var streamCancellation = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
        var completion = Task.CompletedTask;
        try
        {
            ObjectDisposedException.ThrowIf(_disposed, this);
            var channel = Channel.CreateUnbounded<JsonElement>(new UnboundedChannelOptions { SingleReader = true, SingleWriter = false });
            var payload = SerializeAgentRequest(request);
            var tools = (request.Tools ?? []).Where(tool => tool.Execute is not null).ToDictionary(tool => tool.Name);
            completion = Task.Run(() =>
                {
                    try
                    {
                        Action<string> onEvent = json =>
                        {
                            using var parsed = JsonDocument.Parse(json);
                            channel.Writer.TryWrite(parsed.RootElement.Clone());
                        };
                        var dispatch = tools.Count == 0 ? null : DispatchTool(tools, streamCancellation.Token);
                        var lifecycle = LifecycleFor(request);
                        var response = lifecycle is not null || request.ModelCallback is not null
                            ? _native.StreamCallbacksV2(payload, onEvent, lifecycle, null,
                                dispatch, streamCancellation.Token, request.ModelCallback)
                            : tools.Count == 0
                                ? _native.Stream(payload, onEvent, streamCancellation.Token)
                                : _native.StreamWithTools(payload, onEvent, dispatch!, streamCancellation.Token);
                        _ = ParseEnvelope(response);
                        channel.Writer.TryComplete();
                    }
                    catch (Exception error)
                    {
                        channel.Writer.TryComplete(error);
                    }
                }, CancellationToken.None);

            await foreach (var item in channel.Reader.ReadAllAsync(cancellationToken).ConfigureAwait(false))
                yield return item;
            await completion.ConfigureAwait(false);
        }
        finally
        {
            streamCancellation.Cancel();
            await completion.ConfigureAwait(false);
            _lifetime.Release();
        }
    }

    private static Func<string, JsonElement, string> DispatchTool(
        IReadOnlyDictionary<string, AgentTool> tools, CancellationToken cancellationToken) =>
        (name, arguments) =>
        {
            if (!tools.TryGetValue(name, out var tool) || tool.Execute is null)
                throw new IshException($"No managed tool is registered as '{name}'.");
            var result = tool.Execute(arguments, cancellationToken).AsTask().GetAwaiter().GetResult();
            return result is string text ? text : JsonSerializer.Serialize(result, JsonDefaults.Options);
        };

    public void Dispose()
    {
        _lifetime.Wait();
        try
        {
            if (_disposed) return;
            _disposed = true;
            _native.Dispose();
        }
        finally { _lifetime.Release(); }
    }

    private static JsonElement ParseEnvelope(string json)
    {
        using var document = JsonDocument.Parse(json);
        var root = document.RootElement;
        if (!root.TryGetProperty("ok", out var ok) || ok.ValueKind != JsonValueKind.True)
        {
            var message = root.TryGetProperty("error", out var error) ? error.GetString() : "Unknown ISH error.";
            throw new IshException(message ?? "Unknown ISH error.", json);
        }
        if (!root.TryGetProperty("data", out var data))
            throw new IshException("ISH returned a successful envelope without a data field.", json);
        return data.Clone();
    }

    private static LifecycleHook? LifecycleFor(AgentRunRequest request)
    {
        if (request.Lifecycle is not null) return request.Lifecycle;
        if (request.AsyncLifecycle is null) return null;
        var callback = request.AsyncLifecycle;
        return input => callback(input).AsTask().GetAwaiter().GetResult();
    }

    internal AgentRunRequest PrepareAgentRequest(AgentRunRequest request)
    {
        var context = request.ResolveContext(this);
        var configuredSubagents = request.Subagents ?? [];
        var hostSubagents = configuredSubagents.Where(subagent => subagent.HostExecute is not null).ToArray();
        var rustSubagents = configuredSubagents.Where(subagent => subagent.HostExecute is null).ToArray();
        var hostDescriptors = hostSubagents.Select(subagent => new
        {
            name = subagent.Name,
            description = subagent.Description ?? "",
            return_direct = subagent.ReturnDirect == true,
            requires_approval = subagent.RequiresApproval == true,
        }).ToArray();
        var contextHostEntries = context is null ? [] : (request.ContextKeys ?? [])
            .Select(key => context.TryGetHostValue(key, out var value)
                ? new { key, text = value?.ToString() ?? "" }
                : null)
            .Where(entry => entry is not null)
            .ToArray();
        var toolDescriptors = (request.Tools ?? [])
            .Select(tool => JsonSerializer.SerializeToElement(tool, JsonDefaults.Options))
            .ToArray();
        var nativeSubagentDescriptors = rustSubagents
            .Select(subagent => JsonSerializer.SerializeToElement(subagent, JsonDefaults.Options))
            .ToArray();
        var planned = Call("agent.request.plan", new
        {
            agent_name = request.AgentName,
            system_prompt = request.SystemPrompt,
            tools = toolDescriptors,
            subagents = nativeSubagentDescriptors,
            host_subagents = hostDescriptors,
            skill_catalog_handle = request.SkillCatalogHandle,
            context_handle = context?.Handle,
            context_keys = context is null ? null : request.ContextKeys,
            context_host_entries = contextHostEntries,
            context_storage_dir = context?.StorageDirectory,
        });
        var tools = JsonSerializer.Deserialize<AgentTool[]>(planned.GetProperty("tools").GetRawText(), JsonDefaults.Options)
            ?? throw new IshException("Rust returned invalid planned agent tools.");
        var callbacks = (request.Tools ?? [])
            .Where(tool => tool.Execute is not null)
            .ToDictionary(tool => tool.Name, tool => tool.Execute!, StringComparer.Ordinal);
        for (var index = 0; index < tools.Length; index++)
            if (callbacks.TryGetValue(tools[index].Name, out var callback))
                tools[index] = tools[index] with { Execute = callback };

        if (hostSubagents.Length > 0)
        {
            var hostByName = hostSubagents.ToDictionary(subagent => subagent.Name, StringComparer.Ordinal);
            for (var index = 0; index < tools.Length; index++)
            {
                if (tools[index].Name != "task") continue;
                tools[index] = tools[index] with
                {
                    Execute = async (arguments, cancellationToken) =>
                    {
                        // The current run owns this client's lifetime semaphore while it invokes host
                        // callbacks. Use a short-lived client for the Rust task-argument normalization.
                        using var callbackClient = new IshClient(_nativeLibraryPath);
                        var normalized = callbackClient.Call("subagent.task.normalize", new { arguments });
                        var childName = normalized.GetProperty("subagent_name").GetString() ?? "";
                        if (!hostByName.TryGetValue(childName, out var child) || child.HostExecute is null)
                            return callbackClient.Call("subagent.task.schema", new
                                { host_subagents = hostDescriptors, unknown_name = childName })
                                .GetProperty("unknown_message").GetString() ?? "";
                        return await child.HostExecute(normalized, cancellationToken).ConfigureAwait(false);
                    },
                };
            }
        }

        var plannedSubagents = JsonSerializer.Deserialize<AgentSubagent[]>(planned.GetProperty("subagents").GetRawText(), JsonDefaults.Options)
            ?? rustSubagents;

        return request with
        {
            Context = context,
            Tools = tools,
            Subagents = plannedSubagents,
            SystemPrompt = planned.GetProperty("system_prompt").GetString() ?? "",
        };
    }

    private static string SerializeAgentRequest(AgentRunRequest request)
    {
        return JsonSerializer.Serialize(request, JsonDefaults.Options);
    }

    internal static class JsonDefaults
    {
        public static readonly JsonSerializerOptions Options = new()
        {
            DefaultIgnoreCondition = JsonIgnoreCondition.WhenWritingNull,
            PropertyNamingPolicy = JsonNamingPolicy.SnakeCaseLower
        };
    }

    private sealed class NativeApi : IDisposable
    {
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate uint AbiVersionFn();
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate nint CallFn(nint operation, nint payload);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate void FreeFn(nint response);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate int StorageCallbackFn(nint requestJson, out nint responseJson, nint userData);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate void StorageResultFreeFn(nint responseJson, nint userData);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate void StorageCloseFn(nint userData);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate nint OpenStorageConnectorFn(nint optionsJson, StorageCallbackFn callback, StorageResultFreeFn releaseResult, StorageCloseFn onClose, nint userData);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate nint WorkflowGraphRunFn(nint requestJson, ToolCallback callback, ToolResultFreeCallback releaseResult, nint userData);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate nint WorkflowCallbackStepRunFn(nint requestJson, ToolCallback callback, ToolResultFreeCallback releaseResult, nint userData, nint token);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate nint TransactionalSideEffectRunFn(nint requestJson, ToolCallback callback, ToolResultFreeCallback releaseResult, nint userData);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate void StreamCallback(nint eventJson, nint userData);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate int PolicyCallback(nint requestJson, nint userData);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate int PolicyDecisionCallback(nint requestJson, out nint resultJson, nint userData);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate void PolicyDecisionFreeCallback(nint resultJson, nint userData);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate int LifecycleCallback(nint requestJson, out nint resultJson, nint userData);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate void LifecycleFreeCallback(nint resultJson, nint userData);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate nint RunCallbacksV2Fn(nint payload, nint policy, nint policyDecision, nint freePolicy, nint tool, nint freeTool, nint lifecycle, nint freeLifecycle, nint userData);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate nint RunCallbacksV2CancelableFn(nint payload, nint policy, nint policyDecision, nint freePolicy, nint tool, nint freeTool, nint lifecycle, nint freeLifecycle, nint userData, nint token);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate nint StreamCallbacksV2Fn(nint payload, StreamCallback onEvent, nint policy, nint policyDecision, nint freePolicy, nint tool, nint freeTool, nint lifecycle, nint freeLifecycle, nint userData);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate nint StreamCallbacksV2CancelableFn(nint payload, StreamCallback onEvent, nint policy, nint policyDecision, nint freePolicy, nint tool, nint freeTool, nint lifecycle, nint freeLifecycle, nint userData, nint token);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate nint RunCallbacksV3Fn(nint payload, nint policy, nint policyDecision, nint freePolicy, nint tool, nint freeTool, nint lifecycle, nint freeLifecycle, nint model, nint freeModel, nint userData);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate nint StreamCallbacksV3Fn(nint payload, StreamCallback onEvent, nint policy, nint policyDecision, nint freePolicy, nint tool, nint freeTool, nint lifecycle, nint freeLifecycle, nint model, nint freeModel, nint userData);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate nint RunCallbacksV3CancelableFn(nint payload, nint policy, nint policyDecision, nint freePolicy, nint tool, nint freeTool, nint lifecycle, nint freeLifecycle, nint model, nint freeModel, nint userData, nint token);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate nint StreamCallbacksV3CancelableFn(nint payload, StreamCallback onEvent, nint policy, nint policyDecision, nint freePolicy, nint tool, nint freeTool, nint lifecycle, nint freeLifecycle, nint model, nint freeModel, nint userData, nint token);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate nint RunWithPolicyFn(nint payload, PolicyCallback callback, nint userData);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate nint RunWithPolicyCancelableFn(nint payload, PolicyCallback callback, nint userData, nint token);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate nint StreamWithPolicyFn(nint payload, StreamCallback onEvent, PolicyCallback onPolicy, nint userData);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate nint StreamWithPolicyCancelableFn(nint payload, StreamCallback onEvent, PolicyCallback onPolicy, nint userData, nint token);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate nint RunWithPolicyDecisionFn(nint payload, PolicyDecisionCallback callback, PolicyDecisionFreeCallback freeResult, nint userData);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate nint RunWithPolicyDecisionCancelableFn(nint payload, PolicyDecisionCallback callback, PolicyDecisionFreeCallback freeResult, nint userData, nint token);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate nint RunWithPolicyDecisionAndToolsFn(nint payload, PolicyDecisionCallback policy, PolicyDecisionFreeCallback freePolicy, ToolCallback tool, ToolResultFreeCallback freeTool, nint userData);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate nint RunWithPolicyDecisionAndToolsCancelableFn(nint payload, PolicyDecisionCallback policy, PolicyDecisionFreeCallback freePolicy, ToolCallback tool, ToolResultFreeCallback freeTool, nint userData, nint token);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate nint StreamWithPolicyDecisionFn(nint payload, StreamCallback onEvent, PolicyDecisionCallback onPolicy, PolicyDecisionFreeCallback freeResult, nint userData);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate nint StreamWithPolicyDecisionCancelableFn(nint payload, StreamCallback onEvent, PolicyDecisionCallback onPolicy, PolicyDecisionFreeCallback freeResult, nint userData, nint token);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate nint StreamWithPolicyDecisionAndToolsFn(nint payload, StreamCallback onEvent, PolicyDecisionCallback policy, PolicyDecisionFreeCallback freePolicy, ToolCallback tool, ToolResultFreeCallback freeTool, nint userData);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate nint StreamWithPolicyDecisionAndToolsCancelableFn(nint payload, StreamCallback onEvent, PolicyDecisionCallback policy, PolicyDecisionFreeCallback freePolicy, ToolCallback tool, ToolResultFreeCallback freeTool, nint userData, nint token);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate nint StreamFn(nint payload, StreamCallback callback, nint userData);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate nint CancelNewFn();
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate void CancelFn(nint token);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate void CancelFreeFn(nint token);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate nint CancelableStreamFn(nint payload, StreamCallback callback, nint userData, nint token);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate int ToolCallback(nint toolName, nint argumentsJson, out nint result, nint userData);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate void ToolResultFreeCallback(nint result, nint userData);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate nint RunWithToolsFn(nint payload, ToolCallback callback, ToolResultFreeCallback freeResult, nint userData);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate nint RunWithToolsCancelableFn(nint payload, ToolCallback callback, ToolResultFreeCallback freeResult, nint userData, nint token);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate nint RunCancelableFn(nint payload, nint token);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate nint StreamWithToolsFn(nint payload, StreamCallback onEvent, ToolCallback onTool, ToolResultFreeCallback freeResult, nint userData, nint token);

        private readonly nint _handle;
        private readonly AbiVersionFn _abiVersion;
        private readonly CallFn _call;
        private readonly FreeFn _free;
        private readonly OpenStorageConnectorFn _openStorageConnector;
        private readonly WorkflowGraphRunFn _workflowGraphRun;
        private readonly WorkflowCallbackStepRunFn _workflowCallbackStepRun;
        private readonly TransactionalSideEffectRunFn _transactionalSideEffectRun;
        private readonly StreamFn _stream;
        private readonly RunWithPolicyFn _runWithPolicy;
        private readonly RunWithPolicyCancelableFn _runWithPolicyCancelable;
        private readonly StreamWithPolicyFn _streamWithPolicy;
        private readonly StreamWithPolicyCancelableFn _streamWithPolicyCancelable;
        private readonly RunWithPolicyDecisionFn _runWithPolicyDecision;
        private readonly RunWithPolicyDecisionCancelableFn _runWithPolicyDecisionCancelable;
        private readonly RunWithPolicyDecisionAndToolsFn _runWithPolicyDecisionAndTools;
        private readonly RunWithPolicyDecisionAndToolsCancelableFn _runWithPolicyDecisionAndToolsCancelable;
        private readonly StreamWithPolicyDecisionFn _streamWithPolicyDecision;
        private readonly StreamWithPolicyDecisionCancelableFn _streamWithPolicyDecisionCancelable;
        private readonly StreamWithPolicyDecisionAndToolsFn _streamWithPolicyDecisionAndTools;
        private readonly StreamWithPolicyDecisionAndToolsCancelableFn _streamWithPolicyDecisionAndToolsCancelable;
        private readonly CancelNewFn _cancelNew;
        private readonly CancelFn _cancel;
        private readonly CancelFreeFn _cancelFree;
        private readonly CancelableStreamFn _streamCancelable;
        private readonly RunWithToolsFn _runWithTools;
        private readonly RunWithToolsCancelableFn _runWithToolsCancelable;
        private readonly RunCancelableFn _runCancelable;
        private readonly StreamWithToolsFn _streamWithTools;
        private readonly RunCallbacksV2Fn _runCallbacksV2;
        private readonly RunCallbacksV2CancelableFn _runCallbacksV2Cancelable;
        private readonly StreamCallbacksV2Fn _streamCallbacksV2;
        private readonly StreamCallbacksV2CancelableFn _streamCallbacksV2Cancelable;
        private readonly RunCallbacksV3Fn? _runCallbacksV3;
        private readonly StreamCallbacksV3Fn? _streamCallbacksV3;
        private readonly RunCallbacksV3CancelableFn? _runCallbacksV3Cancelable;
        private readonly StreamCallbacksV3CancelableFn? _streamCallbacksV3Cancelable;

        public NativeApi(string? path)
        {
            _handle = Load(path);
            try
            {
                _abiVersion = Get<AbiVersionFn>("ish_ffi_abi_version");
                _call = Get<CallFn>("ish_ffi_call");
                _free = Get<FreeFn>("ish_ffi_free");
                _openStorageConnector = Get<OpenStorageConnectorFn>("ish_ffi_persistence_open_connector");
                _workflowGraphRun = Get<WorkflowGraphRunFn>("ish_ffi_workflow_graph_run");
                _workflowCallbackStepRun = Get<WorkflowCallbackStepRunFn>("ish_ffi_workflow_callback_step_run");
                _transactionalSideEffectRun = Get<TransactionalSideEffectRunFn>("ish_ffi_transactional_side_effect_run");
                _stream = Get<StreamFn>("ish_ffi_agent_stream");
                _runWithPolicy = Get<RunWithPolicyFn>("ish_ffi_agent_run_with_policy");
                _runWithPolicyCancelable = Get<RunWithPolicyCancelableFn>("ish_ffi_agent_run_with_policy_cancelable");
                _streamWithPolicy = Get<StreamWithPolicyFn>("ish_ffi_agent_stream_with_policy");
                _streamWithPolicyCancelable = Get<StreamWithPolicyCancelableFn>("ish_ffi_agent_stream_with_policy_cancelable");
                _runWithPolicyDecision = Get<RunWithPolicyDecisionFn>("ish_ffi_agent_run_with_policy_decision");
                _runWithPolicyDecisionCancelable = Get<RunWithPolicyDecisionCancelableFn>("ish_ffi_agent_run_with_policy_decision_cancelable");
                _runWithPolicyDecisionAndTools = Get<RunWithPolicyDecisionAndToolsFn>("ish_ffi_agent_run_with_policy_decision_and_tools");
                _runWithPolicyDecisionAndToolsCancelable = Get<RunWithPolicyDecisionAndToolsCancelableFn>("ish_ffi_agent_run_with_policy_decision_and_tools_cancelable");
                _streamWithPolicyDecision = Get<StreamWithPolicyDecisionFn>("ish_ffi_agent_stream_with_policy_decision");
                _streamWithPolicyDecisionCancelable = Get<StreamWithPolicyDecisionCancelableFn>("ish_ffi_agent_stream_with_policy_decision_cancelable");
                _streamWithPolicyDecisionAndTools = Get<StreamWithPolicyDecisionAndToolsFn>("ish_ffi_agent_stream_with_policy_decision_and_tools");
                _streamWithPolicyDecisionAndToolsCancelable = Get<StreamWithPolicyDecisionAndToolsCancelableFn>("ish_ffi_agent_stream_with_policy_decision_and_tools_cancelable");
                _cancelNew = Get<CancelNewFn>("ish_ffi_cancellation_token_new");
                _cancel = Get<CancelFn>("ish_ffi_cancellation_token_cancel");
                _cancelFree = Get<CancelFreeFn>("ish_ffi_cancellation_token_free");
                _streamCancelable = Get<CancelableStreamFn>("ish_ffi_agent_stream_cancelable");
                _runWithTools = Get<RunWithToolsFn>("ish_ffi_agent_run_with_tools");
                _runWithToolsCancelable = Get<RunWithToolsCancelableFn>("ish_ffi_agent_run_with_tools_cancelable");
                _runCancelable = Get<RunCancelableFn>("ish_ffi_agent_run_cancelable");
                _streamWithTools = Get<StreamWithToolsFn>("ish_ffi_agent_stream_with_tools_cancelable");
                _runCallbacksV2 = Get<RunCallbacksV2Fn>("ish_ffi_agent_run_callbacks_v2");
                _runCallbacksV2Cancelable = Get<RunCallbacksV2CancelableFn>("ish_ffi_agent_run_callbacks_v2_cancelable");
                _streamCallbacksV2 = Get<StreamCallbacksV2Fn>("ish_ffi_agent_stream_callbacks_v2");
                _streamCallbacksV2Cancelable = Get<StreamCallbacksV2CancelableFn>("ish_ffi_agent_stream_callbacks_v2_cancelable");
                _runCallbacksV3 = GetOptional<RunCallbacksV3Fn>("ish_ffi_agent_run_callbacks_v3");
                _streamCallbacksV3 = GetOptional<StreamCallbacksV3Fn>("ish_ffi_agent_stream_callbacks_v3");
                _runCallbacksV3Cancelable = GetOptional<RunCallbacksV3CancelableFn>("ish_ffi_agent_run_callbacks_v3_cancelable");
                _streamCallbacksV3Cancelable = GetOptional<StreamCallbacksV3CancelableFn>("ish_ffi_agent_stream_callbacks_v3_cancelable");
            }
            catch { NativeLibrary.Free(_handle); throw; }
        }

        public uint AbiVersion() => _abiVersion();

        public string RunCallbacksV2(string payload, LifecycleHook? lifecycle,
            Func<JsonElement, JsonElement>? evaluate, Func<string, JsonElement, string>? dispatch,
            CancellationToken cancellationToken, HostModelProvider? modelProvider = null)
        {
            using var body = new Utf8(payload);
            Exception? callbackFailure = null;
            LifecycleCallback? onLifecycle = lifecycle is null ? null : (nint request, out nint result, nint _) =>
            {
                result = 0;
                var bestEffortLifecycleFailure = false;
                try
                {
                    using var parsed = JsonDocument.Parse(Marshal.PtrToStringUTF8(request) ?? "{}");
                    bestEffortLifecycleFailure = parsed.RootElement.TryGetProperty("event", out var eventName) &&
                        eventName.GetString() is "model_chunk" or "model_error";
                    var replacement = lifecycle(parsed.RootElement.Clone());
                    if (replacement is null) return 1;
                    result = Marshal.StringToCoTaskMemUTF8(replacement.Value.GetRawText());
                    return 0;
                }
                catch (Exception error)
                {
                    if (!bestEffortLifecycleFailure) callbackFailure = error;
                    return -1;
                }
            };
            LifecycleFreeCallback? freeLifecycle = onLifecycle is null ? null : (result, _) => Marshal.FreeCoTaskMem(result);
            PolicyDecisionCallback? onPolicy = evaluate is null ? null : (nint request, out nint result, nint _) =>
            {
                result = 0;
                try
                {
                    using var parsed = JsonDocument.Parse(Marshal.PtrToStringUTF8(request) ?? "{}");
                    result = Marshal.StringToCoTaskMemUTF8(evaluate(parsed.RootElement.Clone()).GetRawText());
                    return 0;
                }
                catch (Exception error) { callbackFailure = error; return -1; }
            };
            PolicyDecisionFreeCallback? freePolicy = onPolicy is null ? null : (result, _) => Marshal.FreeCoTaskMem(result);
            ToolCallback? onTool = dispatch is null ? null : CreateToolCallback(dispatch);
            ToolResultFreeCallback? freeTool = onTool is null ? null : (result, _) => Marshal.FreeCoTaskMem(result);
            PolicyDecisionCallback? onModel = modelProvider is null ? null : (nint request, out nint result, nint _) =>
            {
                result = 0;
                try
                {
                    using var parsed = JsonDocument.Parse(Marshal.PtrToStringUTF8(request) ?? "{}");
                    var modelResponse = modelProvider(parsed.RootElement.Clone(), cancellationToken)
                        .AsTask().GetAwaiter().GetResult();
                    result = Marshal.StringToCoTaskMemUTF8(JsonSerializer.Serialize(modelResponse, JsonDefaults.Options));
                    return 0;
                }
                catch (Exception error)
                {
                    callbackFailure = error;
                    result = Marshal.StringToCoTaskMemUTF8(error.Message);
                    return -1;
                }
            };
            LifecycleFreeCallback? freeModel = onModel is null ? null : (result, _) => Marshal.FreeCoTaskMem(result);
            nint token = 0;
            CancellationTokenRegistration registration = default;
            try
            {
                var policy = onPolicy is null ? 0 : Marshal.GetFunctionPointerForDelegate(onPolicy);
                var freePolicyPtr = freePolicy is null ? 0 : Marshal.GetFunctionPointerForDelegate(freePolicy);
                var tool = onTool is null ? 0 : Marshal.GetFunctionPointerForDelegate(onTool);
                var freeToolPtr = freeTool is null ? 0 : Marshal.GetFunctionPointerForDelegate(freeTool);
                var lifecyclePtr = onLifecycle is null ? 0 : Marshal.GetFunctionPointerForDelegate(onLifecycle);
                var freeLifecyclePtr = freeLifecycle is null ? 0 : Marshal.GetFunctionPointerForDelegate(freeLifecycle);
                var modelPtr = onModel is null ? 0 : Marshal.GetFunctionPointerForDelegate(onModel);
                var freeModelPtr = freeModel is null ? 0 : Marshal.GetFunctionPointerForDelegate(freeModel);
                nint response;
                if (cancellationToken.CanBeCanceled)
                {
                    token = _cancelNew();
                    if (token == 0) throw new IshException("Could not allocate a native cancellation token.");
                    registration = cancellationToken.Register(() => _cancel(token));
                    response = modelProvider is not null
                        ? (_runCallbacksV3Cancelable ?? throw new NotSupportedException("The loaded Rust library does not support cancellable host model callbacks."))(
                            body.Pointer, 0, policy, freePolicyPtr, tool, freeToolPtr, lifecyclePtr, freeLifecyclePtr,
                            modelPtr, freeModelPtr, 0, token)
                        : _runCallbacksV2Cancelable(body.Pointer, 0, policy, freePolicyPtr,
                            tool, freeToolPtr, lifecyclePtr, freeLifecyclePtr, 0, token);
                }
                else response = modelProvider is not null
                    ? (_runCallbacksV3 ?? throw new NotSupportedException("The loaded Rust library does not support host model callbacks."))(
                        body.Pointer, 0, policy, freePolicyPtr, tool, freeToolPtr, lifecyclePtr, freeLifecyclePtr,
                        modelPtr, freeModelPtr, 0)
                    : _runCallbacksV2(body.Pointer, 0, policy, freePolicyPtr,
                        tool, freeToolPtr, lifecyclePtr, freeLifecyclePtr, 0);
                var result = TakeResponse(response);
                if (callbackFailure is not null) throw PolicyCallbackException(callbackFailure, "ISH callback failed");
                return result;
            }
            finally
            {
                registration.Dispose();
                if (token != 0) _cancelFree(token);
                GC.KeepAlive(onLifecycle); GC.KeepAlive(freeLifecycle); GC.KeepAlive(onPolicy);
                GC.KeepAlive(freePolicy); GC.KeepAlive(onTool); GC.KeepAlive(freeTool);
                GC.KeepAlive(onModel); GC.KeepAlive(freeModel);
            }
        }

        public string StreamCallbacksV2(string payload, Action<string> onEvent,
            LifecycleHook? lifecycle, Func<JsonElement, JsonElement>? evaluate,
            Func<string, JsonElement, string>? dispatch, CancellationToken cancellationToken,
            HostModelProvider? modelProvider = null)
        {
            using var body = new Utf8(payload);
            Exception? callbackFailure = null;
            StreamCallback events = (json, _) =>
            {
                try { onEvent(Marshal.PtrToStringUTF8(json) ?? "null"); }
                catch (Exception error) { callbackFailure ??= error; }
            };
            LifecycleCallback? onLifecycle = lifecycle is null ? null : (nint request, out nint result, nint _) =>
            {
                result = 0;
                var bestEffortLifecycleFailure = false;
                try
                {
                    using var parsed = JsonDocument.Parse(Marshal.PtrToStringUTF8(request) ?? "{}");
                    bestEffortLifecycleFailure = parsed.RootElement.TryGetProperty("event", out var eventName) &&
                        eventName.GetString() is "model_chunk" or "model_error";
                    var replacement = lifecycle(parsed.RootElement.Clone());
                    if (replacement is null) return 1;
                    result = Marshal.StringToCoTaskMemUTF8(replacement.Value.GetRawText());
                    return 0;
                }
                catch (Exception error)
                {
                    if (!bestEffortLifecycleFailure) callbackFailure ??= error;
                    return -1;
                }
            };
            LifecycleFreeCallback? freeLifecycle = onLifecycle is null ? null : (result, _) => Marshal.FreeCoTaskMem(result);
            PolicyDecisionCallback? onPolicy = evaluate is null ? null : (nint request, out nint result, nint _) =>
            {
                result = 0;
                try
                {
                    using var parsed = JsonDocument.Parse(Marshal.PtrToStringUTF8(request) ?? "{}");
                    result = Marshal.StringToCoTaskMemUTF8(evaluate(parsed.RootElement.Clone()).GetRawText());
                    return 0;
                }
                catch (Exception error) { callbackFailure ??= error; return -1; }
            };
            PolicyDecisionFreeCallback? freePolicy = onPolicy is null ? null : (result, _) => Marshal.FreeCoTaskMem(result);
            ToolCallback? onTool = dispatch is null ? null : CreateToolCallback(dispatch);
            ToolResultFreeCallback? freeTool = onTool is null ? null : (result, _) => Marshal.FreeCoTaskMem(result);
            PolicyDecisionCallback? onModel = modelProvider is null ? null : (nint request, out nint result, nint _) =>
            {
                result = 0;
                try
                {
                    using var parsed = JsonDocument.Parse(Marshal.PtrToStringUTF8(request) ?? "{}");
                    var modelResponse = modelProvider(parsed.RootElement.Clone(), cancellationToken)
                        .AsTask().GetAwaiter().GetResult();
                    result = Marshal.StringToCoTaskMemUTF8(JsonSerializer.Serialize(modelResponse, JsonDefaults.Options));
                    return 0;
                }
                catch (Exception error)
                {
                    callbackFailure = error;
                    result = Marshal.StringToCoTaskMemUTF8(error.Message);
                    return -1;
                }
            };
            LifecycleFreeCallback? freeModel = onModel is null ? null : (result, _) => Marshal.FreeCoTaskMem(result);
            nint token = 0;
            CancellationTokenRegistration registration = default;
            try
            {
                var policy = onPolicy is null ? 0 : Marshal.GetFunctionPointerForDelegate(onPolicy);
                var freePolicyPtr = freePolicy is null ? 0 : Marshal.GetFunctionPointerForDelegate(freePolicy);
                var tool = onTool is null ? 0 : Marshal.GetFunctionPointerForDelegate(onTool);
                var freeToolPtr = freeTool is null ? 0 : Marshal.GetFunctionPointerForDelegate(freeTool);
                var lifecyclePtr = onLifecycle is null ? 0 : Marshal.GetFunctionPointerForDelegate(onLifecycle);
                var freeLifecyclePtr = freeLifecycle is null ? 0 : Marshal.GetFunctionPointerForDelegate(freeLifecycle);
                var modelPtr = onModel is null ? 0 : Marshal.GetFunctionPointerForDelegate(onModel);
                var freeModelPtr = freeModel is null ? 0 : Marshal.GetFunctionPointerForDelegate(freeModel);
                nint response;
                if (cancellationToken.CanBeCanceled)
                {
                    token = _cancelNew();
                    if (token == 0) throw new IshException("Could not allocate a native cancellation token.");
                    registration = cancellationToken.Register(() => _cancel(token));
                    response = modelProvider is not null
                        ? (_streamCallbacksV3Cancelable ?? throw new NotSupportedException("The loaded Rust library does not support cancellable host model callbacks."))(
                            body.Pointer, events, 0, policy, freePolicyPtr, tool, freeToolPtr,
                            lifecyclePtr, freeLifecyclePtr, modelPtr, freeModelPtr, 0, token)
                        : _streamCallbacksV2Cancelable(body.Pointer, events, 0, policy,
                            freePolicyPtr, tool, freeToolPtr, lifecyclePtr, freeLifecyclePtr, 0, token);
                }
                else response = modelProvider is not null
                    ? (_streamCallbacksV3 ?? throw new NotSupportedException("The loaded Rust library does not support host model callbacks."))(
                        body.Pointer, events, 0, policy, freePolicyPtr, tool, freeToolPtr,
                        lifecyclePtr, freeLifecyclePtr, modelPtr, freeModelPtr, 0)
                    : _streamCallbacksV2(body.Pointer, events, 0, policy,
                        freePolicyPtr, tool, freeToolPtr, lifecyclePtr, freeLifecyclePtr, 0);
                var result = TakeResponse(response);
                if (callbackFailure is not null) throw new IshException("ISH callback failed", callbackFailure);
                return result;
            }
            finally
            {
                registration.Dispose();
                if (token != 0) _cancelFree(token);
                GC.KeepAlive(events); GC.KeepAlive(onLifecycle); GC.KeepAlive(freeLifecycle);
                GC.KeepAlive(onPolicy); GC.KeepAlive(freePolicy); GC.KeepAlive(onTool); GC.KeepAlive(freeTool);
                GC.KeepAlive(onModel); GC.KeepAlive(freeModel);
            }
        }

        public string RunWithPolicy(string payload, Func<JsonElement, bool> authorize)
        {
            using var body = new Utf8(payload);
            Exception? callbackFailure = null;
            PolicyCallback callback = (request, _) =>
            {
                try
                {
                    using var parsed = JsonDocument.Parse(Marshal.PtrToStringUTF8(request) ?? "{}");
                    return authorize(parsed.RootElement.Clone()) ? 1 : 0;
                }
                catch (Exception error) { callbackFailure = error; return -1; }
            };
            try
            {
                var response = TakeResponse(_runWithPolicy(body.Pointer, callback, 0));
                if (callbackFailure is not null) throw PolicyCallbackException(callbackFailure);
                return response;
            }
            finally { GC.KeepAlive(callback); }
        }

        public string RunWithPolicyCancelable(string payload, Func<JsonElement, bool> authorize,
            CancellationToken cancellationToken)
        {
            using var body = new Utf8(payload);
            Exception? callbackFailure = null;
            PolicyCallback callback = (request, _) =>
            {
                try
                {
                    using var parsed = JsonDocument.Parse(Marshal.PtrToStringUTF8(request) ?? "{}");
                    return authorize(parsed.RootElement.Clone()) ? 1 : 0;
                }
                catch (Exception error) { callbackFailure = error; return -1; }
            };
            var token = _cancelNew();
            if (token == 0) throw new IshException("Could not allocate a native cancellation token.");
            var registration = cancellationToken.Register(() => _cancel(token));
            try
            {
                var result = TakeResponse(_runWithPolicyCancelable(body.Pointer, callback, 0, token));
                if (callbackFailure is not null) throw PolicyCallbackException(callbackFailure);
                return result;
            }
            finally
            {
                registration.Dispose(); _cancelFree(token); GC.KeepAlive(callback);
            }
        }

        public string StreamWithPolicy(string payload, Action<string> onEvent, Func<JsonElement, bool> authorize,
            CancellationToken cancellationToken)
        {
            using var body = new Utf8(payload);
            Exception? callbackFailure = null;
            StreamCallback events = (json, _) =>
            {
                try { onEvent(Marshal.PtrToStringUTF8(json) ?? "null"); }
                catch (Exception error) { callbackFailure ??= error; }
            };
            PolicyCallback policy = (request, _) =>
            {
                try
                {
                    using var parsed = JsonDocument.Parse(Marshal.PtrToStringUTF8(request) ?? "{}");
                    return authorize(parsed.RootElement.Clone()) ? 1 : 0;
                }
                catch (Exception error) { callbackFailure ??= error; return -1; }
            };
            nint token = 0;
            CancellationTokenRegistration registration = default;
            try
            {
                nint response;
                if (cancellationToken.CanBeCanceled)
                {
                    token = _cancelNew();
                    if (token == 0) throw new IshException("Could not allocate a native cancellation token.");
                    registration = cancellationToken.Register(() => _cancel(token));
                    response = _streamWithPolicyCancelable(body.Pointer, events, policy, 0, token);
                }
                else response = _streamWithPolicy(body.Pointer, events, policy, 0);
                var result = TakeResponse(response);
                if (callbackFailure is not null) throw new IshException("ISH callback failed", callbackFailure);
                return result;
            }
            finally
            {
                registration.Dispose();
                if (token != 0) _cancelFree(token);
                GC.KeepAlive(events); GC.KeepAlive(policy);
            }
        }

        public string RunWithPolicyDecision(string payload, Func<JsonElement, JsonElement> evaluate,
            CancellationToken cancellationToken, Func<string, JsonElement, string>? dispatch = null)
        {
            using var body = new Utf8(payload);
            Exception? callbackFailure = null;
            PolicyDecisionCallback callback = (nint request, out nint result, nint _) =>
            {
                result = 0;
                try
                {
                    using var parsed = JsonDocument.Parse(Marshal.PtrToStringUTF8(request) ?? "{}");
                    result = Marshal.StringToCoTaskMemUTF8(evaluate(parsed.RootElement.Clone()).GetRawText());
                    return 0;
                }
                catch (Exception error) { callbackFailure = error; return -1; }
            };
            PolicyDecisionFreeCallback freeResult = (result, _) => Marshal.FreeCoTaskMem(result);
            ToolCallback? toolCallback = dispatch is null ? null : CreateToolCallback(dispatch);
            ToolResultFreeCallback? freeTool = dispatch is null ? null : new ToolResultFreeCallback((result, _) => Marshal.FreeCoTaskMem(result));
            nint token = 0;
            CancellationTokenRegistration registration = default;
            try
            {
                nint response;
                if (cancellationToken.CanBeCanceled)
                {
                    token = _cancelNew();
                    if (token == 0) throw new IshException("Could not allocate a native cancellation token.");
                    registration = cancellationToken.Register(() => _cancel(token));
                    response = toolCallback is null
                        ? _runWithPolicyDecisionCancelable(body.Pointer, callback, freeResult, 0, token)
                        : _runWithPolicyDecisionAndToolsCancelable(body.Pointer, callback, freeResult, toolCallback, freeTool!, 0, token);
                }
                else response = toolCallback is null
                    ? _runWithPolicyDecision(body.Pointer, callback, freeResult, 0)
                    : _runWithPolicyDecisionAndTools(body.Pointer, callback, freeResult, toolCallback, freeTool!, 0);
                var result = TakeResponse(response);
                if (callbackFailure is not null) throw PolicyCallbackException(callbackFailure);
                return result;
            }
            finally
            {
                registration.Dispose();
                if (token != 0) _cancelFree(token);
                GC.KeepAlive(callback); GC.KeepAlive(freeResult); GC.KeepAlive(toolCallback); GC.KeepAlive(freeTool);
            }
        }

        public string StreamWithPolicyDecision(string payload, Action<string> onEvent,
            Func<JsonElement, JsonElement> evaluate, CancellationToken cancellationToken,
            Func<string, JsonElement, string>? dispatch = null)
        {
            using var body = new Utf8(payload);
            Exception? callbackFailure = null;
            StreamCallback events = (json, _) =>
            {
                try { onEvent(Marshal.PtrToStringUTF8(json) ?? "null"); }
                catch (Exception error) { callbackFailure ??= error; }
            };
            PolicyDecisionCallback callback = (nint request, out nint result, nint _) =>
            {
                result = 0;
                try
                {
                    using var parsed = JsonDocument.Parse(Marshal.PtrToStringUTF8(request) ?? "{}");
                    result = Marshal.StringToCoTaskMemUTF8(evaluate(parsed.RootElement.Clone()).GetRawText());
                    return 0;
                }
                catch (Exception error) { callbackFailure ??= error; return -1; }
            };
            PolicyDecisionFreeCallback freeResult = (result, _) => Marshal.FreeCoTaskMem(result);
            ToolCallback? toolCallback = dispatch is null ? null : CreateToolCallback(dispatch);
            ToolResultFreeCallback? freeTool = dispatch is null ? null : new ToolResultFreeCallback((result, _) => Marshal.FreeCoTaskMem(result));
            nint token = 0;
            CancellationTokenRegistration registration = default;
            try
            {
                nint response;
                if (cancellationToken.CanBeCanceled)
                {
                    token = _cancelNew();
                    if (token == 0) throw new IshException("Could not allocate a native cancellation token.");
                    registration = cancellationToken.Register(() => _cancel(token));
                    response = toolCallback is null
                        ? _streamWithPolicyDecisionCancelable(body.Pointer, events, callback, freeResult, 0, token)
                        : _streamWithPolicyDecisionAndToolsCancelable(body.Pointer, events, callback, freeResult, toolCallback, freeTool!, 0, token);
                }
                else response = toolCallback is null
                    ? _streamWithPolicyDecision(body.Pointer, events, callback, freeResult, 0)
                    : _streamWithPolicyDecisionAndTools(body.Pointer, events, callback, freeResult, toolCallback, freeTool!, 0);
                var result = TakeResponse(response);
                if (callbackFailure is not null) throw PolicyCallbackException(callbackFailure);
                return result;
            }
            finally
            {
                registration.Dispose();
                if (token != 0) _cancelFree(token);
                GC.KeepAlive(events); GC.KeepAlive(callback); GC.KeepAlive(freeResult); GC.KeepAlive(toolCallback); GC.KeepAlive(freeTool);
            }
        }

        public string RunWithTools(string payload, Func<string, JsonElement, string> dispatch)
        {
            using var body = new Utf8(payload);
            var callback = CreateToolCallback(dispatch);
            var free = new ToolResultFreeCallback((result, _) => Marshal.FreeCoTaskMem(result));
            try { return TakeResponse(_runWithTools(body.Pointer, callback, free, 0)); }
            finally { GC.KeepAlive(callback); GC.KeepAlive(free); }
        }

        public string RunWithToolsCancelable(string payload, Func<string, JsonElement, string> dispatch,
            CancellationToken cancellationToken)
        {
            using var body = new Utf8(payload);
            var callback = CreateToolCallback(dispatch);
            var free = new ToolResultFreeCallback((result, _) => Marshal.FreeCoTaskMem(result));
            var token = _cancelNew();
            if (token == 0) throw new IshException("Could not allocate a native cancellation token.");
            var registration = cancellationToken.Register(() => _cancel(token));
            try { return TakeResponse(_runWithToolsCancelable(body.Pointer, callback, free, 0, token)); }
            finally
            {
                registration.Dispose(); _cancelFree(token);
                GC.KeepAlive(callback); GC.KeepAlive(free);
            }
        }

        public string RunCancelable(string payload, CancellationToken cancellationToken)
        {
            using var body = new Utf8(payload);
            var token = _cancelNew();
            if (token == 0) throw new IshException("Could not allocate a native cancellation token.");
            var registration = cancellationToken.Register(() => _cancel(token));
            try { return TakeResponse(_runCancelable(body.Pointer, token)); }
            finally { registration.Dispose(); _cancelFree(token); }
        }

        public string StreamWithTools(string payload, Action<string> onEvent, Func<string, JsonElement, string> dispatch, CancellationToken cancellationToken)
        {
            using var body = new Utf8(payload);
            StreamCallback eventCallback = (eventJson, _) =>
            {
                try { onEvent(Marshal.PtrToStringUTF8(eventJson) ?? "null"); } catch { }
            };
            var toolCallback = CreateToolCallback(dispatch);
            var free = new ToolResultFreeCallback((result, _) => Marshal.FreeCoTaskMem(result));
            var token = _cancelNew();
            if (token == 0) throw new IshException("Could not allocate a native cancellation token.");
            var registration = cancellationToken.Register(() => _cancel(token));
            try { return TakeResponse(_streamWithTools(body.Pointer, eventCallback, toolCallback, free, 0, token)); }
            finally
            {
                registration.Dispose();
                _cancelFree(token);
                GC.KeepAlive(eventCallback); GC.KeepAlive(toolCallback); GC.KeepAlive(free);
            }
        }

        private static ToolCallback CreateToolCallback(Func<string, JsonElement, string> dispatch) =>
            (nint toolName, nint argumentsJson, out nint result, nint _) =>
            {
                try
                {
                    var name = Marshal.PtrToStringUTF8(toolName) ?? "";
                    using var argumentsDocument = JsonDocument.Parse(Marshal.PtrToStringUTF8(argumentsJson) ?? "{}");
                    var output = dispatch(name, argumentsDocument.RootElement.Clone());
                    result = Marshal.StringToCoTaskMemUTF8(output);
                    return 0;
                }
                catch (Exception error)
                {
                    result = Marshal.StringToCoTaskMemUTF8(error.Message);
                    return 1;
                }
            };

        public string Call(string operation, string payload)
        {
            using var op = new Utf8(operation);
            using var body = new Utf8(payload);
            return TakeResponse(_call(op.Pointer, body.Pointer));
        }

        public string RunTransactionalSideEffect(string requestJson,
            Func<string, JsonElement, string> dispatch)
        {
            using var body = new Utf8(requestJson);
            var callback = CreateToolCallback(dispatch);
            var release = new ToolResultFreeCallback((result, _) => Marshal.FreeCoTaskMem(result));
            try
            {
                return TakeResponse(_transactionalSideEffectRun(body.Pointer, callback, release, 0));
            }
            finally
            {
                GC.KeepAlive(callback);
                GC.KeepAlive(release);
            }
        }

        private static string DispatchWorkflowAdapter(IWorkflowPersistenceAdapter adapter, JsonElement request)
        {
            var arguments = request.GetProperty("arguments");
            switch (request.GetProperty("method").GetString())
            {
                case "get_step_result": return adapter.GetStepResult(arguments)?.GetRawText() ?? "null";
                case "claim_workflow_step": return JsonSerializer.Serialize(adapter.ClaimWorkflowStep(arguments));
                case "save_step_result": adapter.SaveStepResult(arguments); return "null";
                default: throw new InvalidOperationException("Unknown workflow persistence callback");
            }
        }

        public string OpenStorageConnector(IStorageConnector? connector, string optionsJson, IWorkflowPersistenceAdapter? workflowAdapter = null)
        {
            var state = new StorageCallbackState();
            state.Callback = (nint requestPtr, out nint resultPtr, nint _) =>
            {
                resultPtr = 0;
                try
                {
                    using var request = JsonDocument.Parse(Marshal.PtrToStringUTF8(requestPtr) ?? "{}");
                    var root = request.RootElement;
                    var collection = root.TryGetProperty("collection", out var collectionNode) ? collectionNode.GetString()! : "";
                    var key = root.TryGetProperty("key", out var keyNode) ? keyNode.GetString()! : "";
                    var op = root.GetProperty("op").GetString();
                    string response = op switch
                    {
                        "workflow_adapter" => DispatchWorkflowAdapter(workflowAdapter ?? throw new InvalidOperationException("WorkflowPersistenceAdapter is required"), root),
                        "get" => connector!.Get(collection, key)?.GetRawText() ?? "null",
                        "put" => PutAndNull(connector!, collection, key, root.GetProperty("record")),
                        "put_if" => JsonSerializer.Serialize(connector!.PutIf(collection, key, root.GetProperty("record"), root.TryGetProperty("expected_revision", out var rev) && rev.ValueKind == JsonValueKind.Number ? rev.GetUInt64() : null)),
                        "query" => JsonSerializer.Serialize(connector!.QueryWide(collection, root.GetProperty("filters"), root.TryGetProperty("order_by", out var order) && order.ValueKind == JsonValueKind.String ? order.GetString() : null, root.GetProperty("descending").GetBoolean(), root.TryGetProperty("limit", out var limit) && limit.ValueKind == JsonValueKind.Number ? limit.GetUInt64() : null), JsonDefaults.Options),
                        "delete" => JsonSerializer.Serialize(connector!.Delete(collection, key)),
                        _ => throw new InvalidOperationException($"Unknown storage operation '{op}'.")
                    };
                    resultPtr = Marshal.StringToCoTaskMemUTF8(response);
                    return 0;
                }
                catch (Exception error)
                {
                    resultPtr = Marshal.StringToCoTaskMemUTF8(JsonSerializer.Serialize(new { error = error.Message }));
                    return 1;
                }
            };
            state.Release = (nint response, nint _) => Marshal.FreeCoTaskMem(response);
            state.Close = (nint userData) =>
            {
                try { GCHandle.FromIntPtr(userData).Free(); } catch { }
            };
            var gcHandle = GCHandle.Alloc(state);
            try
            {
                using var options = new Utf8(optionsJson);
                var envelope = TakeResponse(_openStorageConnector(options.Pointer, state.Callback, state.Release, state.Close, GCHandle.ToIntPtr(gcHandle)));
                using var parsed = JsonDocument.Parse(envelope);
                if (!parsed.RootElement.TryGetProperty("ok", out var ok) || !ok.GetBoolean())
                    throw new IshException(parsed.RootElement.TryGetProperty("error", out var error) ? error.GetString() ?? "Storage connector registration failed." : "Storage connector registration failed.");
                return parsed.RootElement.GetProperty("data").GetProperty("handle").GetString()!;
            }
            catch
            {
                if (gcHandle.IsAllocated) gcHandle.Free();
                throw;
            }
        }

        public string RunWorkflowGraph(string graphJson, string workflowId, string initialStateJson,
            string persistenceHandle, Func<string, JsonElement, string> step)
        {
            using var request = new Utf8(JsonSerializer.Serialize(new
            {
                handle = persistenceHandle,
                workflow_id = workflowId,
                graph = JsonNode.Parse(graphJson),
                initial_state = JsonNode.Parse(initialStateJson),
            }, JsonDefaults.Options));
            var callback = CreateToolCallback(step);
            var free = new ToolResultFreeCallback((result, _) => Marshal.FreeCoTaskMem(result));
            try
            {
                return TakeResponse(_workflowGraphRun(request.Pointer, callback, free, 0));
            }
            finally { GC.KeepAlive(callback); GC.KeepAlive(free); }
        }

        public string RunWorkflowCallbackStep(string requestJson,
            Func<string, JsonElement, CancellationToken, Task<JsonElement>> step,
            CancellationToken cancellationToken)
        {
            using var request = new Utf8(requestJson);
            Exception? callbackFailure = null;
            var callback = CreateToolCallback((name, arguments) =>
            {
                try
                {
                    var output = step(name, arguments, cancellationToken).GetAwaiter().GetResult();
                    callbackFailure = null;
                    return output.GetRawText();
                }
                catch (Exception error)
                {
                    callbackFailure = error;
                    throw;
                }
            });
            var free = new ToolResultFreeCallback((result, _) => Marshal.FreeCoTaskMem(result));
            var token = cancellationToken.CanBeCanceled ? _cancelNew() : 0;
            if (cancellationToken.CanBeCanceled && token == 0)
                throw new IshException("Could not allocate native workflow cancellation token.");
            var registration = token == 0
                ? default
                : cancellationToken.Register(() => _cancel(token));
            try
            {
                var response = TakeResponse(_workflowCallbackStepRun(request.Pointer, callback, free, 0, token));
                using var parsed = JsonDocument.Parse(response);
                if (parsed.RootElement.TryGetProperty("ok", out var ok) && !ok.GetBoolean())
                {
                    if (cancellationToken.IsCancellationRequested)
                        throw new OperationCanceledException(cancellationToken);
                    if (callbackFailure is not null) throw callbackFailure;
                }
                return response;
            }
            finally
            {
                registration.Dispose();
                if (token != 0) _cancelFree(token);
                GC.KeepAlive(callback);
                GC.KeepAlive(free);
            }
        }

        private static string PutAndNull(IStorageConnector connector, string collection, string key, JsonElement record)
        { connector.Put(collection, key, record); return "null"; }

        private sealed class StorageCallbackState
        {
            public StorageCallbackFn Callback = null!;
            public StorageResultFreeFn Release = null!;
            public StorageCloseFn Close = null!;
        }

        public string Stream(string payload, Action<string> onEvent, CancellationToken cancellationToken)
        {
            using var body = new Utf8(payload);
            StreamCallback callback = (eventJson, _) =>
            {
                try { onEvent(Marshal.PtrToStringUTF8(eventJson) ?? "null"); }
                catch { /* Managed exceptions must not unwind through native code. */ }
            };
            if (!cancellationToken.CanBeCanceled)
                return TakeResponse(_stream(body.Pointer, callback, 0));

            var token = _cancelNew();
            if (token == 0) throw new IshException("Could not allocate a native cancellation token.");
            var registration = cancellationToken.Register(() => _cancel(token));
            try { return TakeResponse(_streamCancelable(body.Pointer, callback, 0, token)); }
            finally
            {
                registration.Dispose();
                _cancelFree(token);
            }
        }

        public void Dispose() => NativeLibrary.Free(_handle);

        private T Get<T>(string name) where T : Delegate => Marshal.GetDelegateForFunctionPointer<T>(NativeLibrary.GetExport(_handle, name));
        private T? GetOptional<T>(string name) where T : Delegate => NativeLibrary.TryGetExport(_handle, name, out var symbol)
            ? Marshal.GetDelegateForFunctionPointer<T>(symbol)
            : null;

        private string TakeResponse(nint response)
        {
            if (response == 0) throw new IshException("ISH returned a null response pointer.");
            try { return Marshal.PtrToStringUTF8(response) ?? throw new IshException("ISH returned invalid UTF-8."); }
            finally { _free(response); }
        }

        private static IshException PolicyCallbackException(Exception error, string label = "ISH policy callback failed") =>
            error.Message.StartsWith("StreamCancelled:", StringComparison.Ordinal)
                ? new IshException(error.Message)
                : new IshException(label, error);

        private static nint Load(string? explicitPath)
        {
            var candidates = new List<string>();
            if (!string.IsNullOrWhiteSpace(explicitPath)) candidates.Add(explicitPath);
            var configured = Environment.GetEnvironmentVariable("ISH_NATIVE_LIBRARY");
            if (!string.IsNullOrWhiteSpace(configured)) candidates.Add(configured);
            var platformLibrary = OperatingSystem.IsWindows()
                ? "ish_core.dll"
                : OperatingSystem.IsMacOS() ? "libish_core.dylib" : "libish_core.so";
            // NuGet copies RID-selected native assets beside the consuming app.
            // Search that directory explicitly because NativeLibrary.TryLoad(name)
            // alone does not probe the application's deps.json native asset path.
            candidates.Add(Path.Combine(AppContext.BaseDirectory, platformLibrary));
            candidates.Add(platformLibrary);
            candidates.Add("ish_core");
            foreach (var candidate in candidates)
                if (NativeLibrary.TryLoad(candidate, out var handle)) return handle;
            throw new DllNotFoundException("Could not load the ISH native library. Set ISH_NATIVE_LIBRARY or pass its path to IshClient.");
        }

        private sealed class Utf8 : IDisposable
        {
            public Utf8(string value) => Pointer = Marshal.StringToCoTaskMemUTF8(value);
            public nint Pointer { get; }
            public void Dispose() => Marshal.FreeCoTaskMem(Pointer);
        }
    }
}

public sealed class IshException : Exception
{
    public IshException(string message, string? responseJson = null) : base(message) => ResponseJson = responseJson;
    public IshException(string message, Exception innerException) : base(message, innerException) => ResponseJson = null;
    public string? ResponseJson { get; }
}

public sealed record AgentRunRequest : IDisposable
{
    private sealed class ContextLifetime
    {
        public readonly object Gate = new();
        public ContextStore? Store;
        public bool Disposed;
    }

    // Records are copied by `with`; sharing this owner keeps prepared copies
    // tied to the same implicit Rust handle and disposal state.
    private readonly ContextLifetime _contextLifetime = new();

    internal ContextStore? ResolveContext(IshClient client)
    {
        lock (_contextLifetime.Gate)
        {
            ObjectDisposedException.ThrowIf(_contextLifetime.Disposed, this);
            if (Context is not null) return Context;
            if (PassByReference != true) return null;
            return _contextLifetime.Store ??= new ContextStore(client);
        }
    }

    /// <summary>Closes a context store implicitly created for pass-by-reference mode.</summary>
    /// <remarks>Explicitly supplied ContextStore instances remain owned by the caller.</remarks>
    public void Dispose()
    {
        lock (_contextLifetime.Gate)
        {
            if (_contextLifetime.Disposed) return;
            _contextLifetime.Disposed = true;
            _contextLifetime.Store?.Dispose();
            _contextLifetime.Store = null;
        }
    }

    public AgentModel? Model { get; init; }
    public string? SkillCatalogHandle { get; init; }
    /// <summary>Apply shared Rust preset defaults; currently supports "nano".</summary>
    public string? Preset { get; init; }
    /// <summary>Keep persistence local and enable default secret masking when no handles are supplied.</summary>
    public bool? Sovereign { get; init; }
    /// <summary>Provider-backed model used for one speculative read-only tool prefetch.</summary>
    public AgentModel? SpeculativeDraftModel { get; init; }
    /// <summary>Only read-only tools without approval requirements may be prefetched.</summary>
    public string? SpeculativeGate { get; init; }
    public IReadOnlyList<AgentTool>? Tools { get; init; }
    /// <summary>Attach Rust-backed context and automatically mount its shared Blackboard tools.</summary>
    [JsonIgnore]
    public ContextStore? Context { get; init; }
    /// <summary>Project selected Rust-backed context values into the system prompt.</summary>
    [JsonIgnore]
    public IReadOnlyList<string>? ContextKeys { get; init; }
    public IReadOnlyList<AgentSubagent>? Subagents { get; init; }
    public int? MaxDepth { get; init; }
    public bool? PassByReference { get; init; }
    public int? MaxTurns { get; init; }
    public string? AgentName { get; init; }
    public string? TraceId { get; init; }
    public string? SystemPrompt { get; init; }
    public string? UserPrompt { get; init; }
    public JsonElement? History { get; init; }
    public double? Timeout { get; init; }
    public double? MaxCostUsd { get; init; }
    public long? MaxTotalTokens { get; init; }
    public JsonElement? CostRateProvenance { get; init; }
    public double? PromptCostPerMillionTokens { get; init; }
    public double? CompletionCostPerMillionTokens { get; init; }
    public double? CachedPromptCostPerMillionTokens { get; init; }
    public double? CacheWriteCostPerMillionTokens { get; init; }
    public bool? AutoVirtualize { get; init; }
    public int? VirtualizeThreshold { get; init; }
    /// <summary>Rust-owned automatic offloading policy for oversized tool observations.</summary>
    [JsonPropertyName("context_offload")]
    public ContextOffloadOptions? ContextOffload { get; init; }
    /// <summary>Run custom policy sanitizers over literal string tool arguments in Rust.</summary>
    [JsonPropertyName("sanitize_literal_arguments")]
    public bool? SanitizeLiteralArguments { get; init; }
    public bool? TombstoneObservations { get; init; }
    public int? TombstoneThreshold { get; init; }
    public string? OnBudgetExceeded { get; init; }
    public bool? EnableCircuitBreaker { get; init; }
    public bool? SkipRustDeref { get; init; }
    public bool? ResolveSourceDataInRust { get; init; }
    public int? MaxUnfoldedCalls { get; init; }
    public string[]? KnownSecrets { get; init; }
    public string[]? ExpectedArtifacts { get; init; }
    public JsonElement? ArtifactBarrier { get; init; }
    public int? MaxArtifactRetries { get; init; }
    public JsonElement? InitialSourceData { get; init; }
    public JsonElement? InheritedSourceData { get; init; }
    public long? WorkerId { get; init; }
    public int? ContextWindowTokens { get; init; }
    public JsonElement? ContextCompaction { get; init; }
    public int? CompactionTurnThreshold { get; init; }
    public JsonElement? StructuredOutputSchema { get; init; }
    public int? StructuredOutputRetries { get; init; }
    public JsonElement? Guardrails { get; init; }
    public JsonElement? ApprovedActions { get; init; }
    public string? PersistenceHandle { get; init; }
    public string? SessionId { get; init; }
    public string? CheckpointRunId { get; init; }
    public bool? ResumeCheckpoint { get; init; }
    public string? ExecutionFingerprint { get; init; }
    public JsonElement? TraceContext { get; init; }
    public string? BlobTableHandle { get; init; }
    public string? ObjectTableHandle { get; init; }
    public string? DataPolicyHandle { get; init; }
    public string? SecretMaskerHandle { get; init; }
    public JsonElement? DataPlanePolicy { get; init; }
    /// <summary>Optional shared Rust model/tool lifecycle callback.</summary>
    [JsonIgnore]
    public LifecycleHook? Lifecycle { get; init; }
    /// <summary>Optional awaitable shared Rust model/tool lifecycle callback.</summary>
    [JsonIgnore]
    public AsyncLifecycleHook? AsyncLifecycle { get; init; }
    /// <summary>Use a host-defined model while Rust retains agent orchestration.</summary>
    [JsonIgnore]
    public HostModelProvider? ModelCallback { get; init; }
    [JsonExtensionData]
    public IDictionary<string, JsonElement>? AdditionalProperties { get; init; }
}

/// <summary>A portable child agent executed by the Rust runner.</summary>
public sealed record AgentSubagent
{
    public required string Name { get; init; }
    public string? Description { get; init; }
    public string? Instructions { get; init; }
    /// <summary>Optional child model configuration; null inherits the parent model.</summary>
    public AgentModel? Model { get; init; }
    /// <summary>Parent tool names available to this child; null inherits all except task.</summary>
    public IReadOnlyList<string>? Tools { get; init; }
    public int? MaxTurns { get; init; }
    public int? MaxDepth { get; init; }
    public bool? PassByReference { get; init; }
    /// <summary>Return this child result directly when it is the only configured child.</summary>
    public bool? ReturnDirect { get; init; }
    public bool? RequiresApproval { get; init; }
    public IReadOnlyList<AgentSubagent>? Subagents { get; init; }
    /// <summary>Host callback for this child; when present, runs as a host tool instead of a Rust child.</summary>
    [JsonIgnore]
    public Func<JsonElement, CancellationToken, ValueTask<object?>>? HostExecute { get; init; }
}

public sealed record AgentModel
{
    public string? Provider { get; init; }
    public string Name { get; init; } = "gpt-4o-mini";
    public string? BaseUrl { get; init; }
    public string? ApiKey { get; init; }
    public double? Temperature { get; init; }
    public int? RetryAttempts { get; init; }
    public int? MaxOutputTokens { get; init; }
    public string? ReasoningEffort { get; init; }
    public double? Timeout { get; init; }
    public bool? Store { get; init; }
    public JsonElement? ExtraHeaders { get; init; }
    public JsonElement? ExtraBody { get; init; }
    public bool? StreamOptionsIncludeUsage { get; init; }
    public bool? AnthropicPromptCaching { get; init; }
    public double? PromptCostPerMillionTokens { get; init; }
    public double? CompletionCostPerMillionTokens { get; init; }
    public double? CachedPromptCostPerMillionTokens { get; init; }
    public double? CacheWriteCostPerMillionTokens { get; init; }
    public JsonElement? CostRateProvenance { get; init; }
    public JsonElement? Providers { get; init; }
    [JsonExtensionData]
    public IDictionary<string, JsonElement>? AdditionalProperties { get; init; }
}

/// <summary>A Rust-orchestrated tool backed by an operation or a managed delegate.</summary>
public sealed record AgentTool
{
    public required string Name { get; init; }
    public string? Operation { get; init; }
    public string? Description { get; init; }
    public JsonElement? Parameters { get; init; }
    public string? ResultTextField { get; init; }
    public JsonElement? BasePayload { get; init; }
    public bool? RequiresApproval { get; init; }
    public bool? ReadOnly { get; init; }
    public bool? ReturnDirect { get; init; }
    public bool? ExposedToModel { get; init; }
    public string[]? SecretInputs { get; init; }
    public bool? RawHandles { get; init; }
    public bool? ParallelSafe { get; init; }
    public bool? Mutates { get; init; }
    public bool? Unfoldable { get; init; }
    public string? UnfoldStrategy { get; init; }
    /// <summary>Skill that must be active before Rust exposes or executes this tool.</summary>
    public string? RequiresSkill { get; init; }
    /// <summary>Rust skill catalog that owns this tool's activation state.</summary>
    public string? SkillCatalogHandle { get; init; }
    [JsonExtensionData]
    public IDictionary<string, JsonElement>? AdditionalProperties { get; init; }
    [JsonIgnore]
    public Func<JsonElement, CancellationToken, ValueTask<object?>>? Execute { get; init; }
}
