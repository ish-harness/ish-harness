// The agent a runner request goes through (port of host/Host.rs `agent_of`, `agent_request`): the JSON request becomes the members of a
// public `Agent`, the handlers become its host values, and the run is `Agent.Run` / `RunAsync` / `Stream`, so Rust layers the request as
// the class does. A request the public class cannot hold (see `Supported`) keeps the raw entry, still layered by Rust.
using System.Reflection;
using System.Runtime.CompilerServices;
using System.Text.Json;
using System.Text.Json.Nodes;
using Ish.Harness;
using Ish.Harness.Errors;
using Ish.Harness.Types;

namespace Ish.Harness.Conformance;

internal static class AgentRun
{
    private static readonly string[] RunMembers = ["trace_id", "history", "approved_actions", "checkpoint_run_id", "resume_checkpoint", "trace_context"];

    private static readonly Dictionary<string, PropertyInfo> Members = typeof(Agent).GetProperties(BindingFlags.Public | BindingFlags.Instance)
        .Where(p => p.CanWrite)
        .ToDictionary(p => Snake(p.Name), p => p);

    private static string Snake(string name)
    {
        var text = new System.Text.StringBuilder();
        foreach (var ch in name)
        {
            if (char.IsUpper(ch) && text.Length > 0) text.Append('_');
            text.Append(char.ToLowerInvariant(ch));
        }
        return text.ToString();
    }

    private static readonly MethodInfo Decoder = typeof(Codec).GetMethod("Decode", BindingFlags.NonPublic | BindingFlags.Static)!;

    /// <summary>The value of a JSON member as the SDK's own decode reads it into `type` (a value it cannot hold is its decode_failed).</summary>
    public static object? Read(JsonNode? value, Type type)
    {
        var target = Nullable.GetUnderlyingType(type) ?? type;
        try
        {
            return Decoder.MakeGenericMethod(target).Invoke(null, [Js.El(value)]);
        }
        catch (TargetInvocationException error) when (error.InnerException is not null)
        {
            System.Runtime.ExceptionServices.ExceptionDispatchInfo.Capture(error.InnerException).Throw();
            throw;
        }
    }

    // An unknown key is dropped by the typed object, or moved into its `extra`: the typed request cannot hold it (decode_failed).
    // A value the request leaves unset (null, false, zero, empty) is no loss.
    private static void Kept(JsonNode? given, JsonNode? sent)
    {
        if (given is JsonObject members)
            foreach (var (key, value) in members) Kept(value, (sent as JsonObject)?[key]);
        else if (given is JsonArray entries)
            for (var index = 0; index < entries.Count; index++) Kept(entries[index], sent is JsonArray list && index < list.Count ? list[index] : null);
        else if (sent is null && given is not null && given.ToJsonString() is not ("false" or "0" or "\"\""))
            throw new InvokeError("the typed request does not hold a member of the payload", "decode_failed");
    }

    // A handle is text: the typed request cannot hold anything else (decode_failed).
    private static string? Handle(JsonObject body, string key) => (string?)Read(body[key], typeof(string));

    /// <summary>Whether the public Agent class serves the run: a descriptor left in the request (an operation tool, a workflow) has no
    /// function, so it goes to Rust as written, as in every other runner; a handler the runner did not build from a delegate has no
    /// function either.</summary>
    public static bool Supported(JsonNode? request, AgentHandlers handlers)
    {
        if (request is not JsonObject body) return false;
        if (body["host_subagents"] is JsonArray { Count: > 0 }) return false;
        if (body["tools"] is JsonArray { Count: > 0 } || body["workflows"] is JsonArray { Count: > 0 }) return false;
        if (handlers.Model is not null && !Host.Fns.TryGetValue(handlers.Model, out _)) return false;
        if (handlers.Lifecycle is not null && !Host.Fns.TryGetValue(handlers.Lifecycle, out _)) return false;
        if (handlers.PolicyDecision is not null && !Host.Fns.TryGetValue(handlers.PolicyDecision, out _)) return false;
        if (handlers.Stream is not null && !Host.Fns.TryGetValue(handlers.Stream, out _)) return false;
        // A host tool without a name has no public Tool (its name is required): Rust sees the descriptor as it is, through the raw entry points.
        if (handlers.Tools.Any(tool => Js.Str(Js.At(tool.Descriptor, "name")) is null)) return false;
        foreach (var (key, value) in body)
        {
            if (value is null || key == "user_prompt" || key == "model" || RunMembers.Contains(key)) continue;
            if (key.EndsWith("_handle", StringComparison.Ordinal) || key is "mcp_client_handles" or "subagents" or "tools" or "workflows") continue;
            if (!Members.ContainsKey(key)) return false;
        }
        return true;
    }

    /// <summary>The agent of a request, the prompt and the per-run members.</summary>
    private static (Agent Agent, string Prompt, Dictionary<string, object?> Run) Build(JsonNode? request, AgentHandlers handlers)
    {
        var body = (JsonObject)Js.Clone(Bridge.WireModelOf(request))!;
        var agent = new Agent();
        var run = new Dictionary<string, object?>();
        var prompt = "";
        foreach (var (key, value) in body)
        {
            if (value is null) continue;
            switch (key)
            {
                case "user_prompt": prompt = Js.Str(value) ?? ""; break;
                case "tools":
                case "workflows":
                    break;
                case "subagents": agent.SubagentDefinitions = (IReadOnlyList<SubagentDefinition>)Read(value, typeof(List<SubagentDefinition>))!; break;
                case "blob_table_handle": agent.BlobTable = Keep(BlobTable.Adopt(Handle(body, key)!)); break;
                case "object_table_handle": agent.ObjectTable = Keep(ObjectTable.Adopt(Handle(body, key)!)); break;
                case "persistence_handle": agent.Persistence = Keep(Persistence.Adopt(Handle(body, key)!)); break;
                case "data_policy_handle": agent.DataPolicy = Keep(DataPolicy.Adopt(Handle(body, key)!)); break;
                case "secret_masker_handle": agent.SecretMasker = Keep(SecretMasker.Adopt(Handle(body, key)!)); break;
                case "skill_catalog_handle": agent.Skills = Keep(Skills.Adopt(Handle(body, key)!)); break;
                case "context_handle": agent.Context = Keep(Context.Adopt(Handle(body, key)!)); break;
                case "memory_handle": agent.Memory = Keep(Memory.Adopt(Handle(body, key)!)); break;
                case "sandbox_handle": agent.Sandbox = Keep(Sandbox.Adopt(Handle(body, key)!)); break;
                case "plan_handle": agent.Plan = Keep(Plan.Adopt(Handle(body, key)!)); break;
                case "event_bus_handle": agent.EventBus = Keep(EventBus.Adopt(Handle(body, key)!)); break;
                case "mcp_client_handles":
                    agent.McpClients = (value as JsonArray ?? new JsonArray()).Select(h => Keep(McpClient.Adopt(Js.Str(h)!))).ToList();
                    break;
                default:
                    if (RunMembers.Contains(key)) run[key] = value;
                    else
                    {
                        var member = Members[key];
                        var held = Read(value, member.PropertyType);
                        Kept(value, Host.ToJson(held));
                        member.SetValue(agent, held);
                    }
                    break;
            }
        }
        var tools = new List<Tool>();
        foreach (var host in handlers.Tools) tools.Add(ToolOf(host));
        if (tools.Count > 0) run["tools"] = tools;
        var workflows = new List<Tool>();
        foreach (var host in handlers.Workflows) workflows.Add(ToolOf(host));
        if (workflows.Count > 0) run["workflows"] = workflows;
        var subagents = new List<Subagent>();
        foreach (var host in handlers.HostSubagents) subagents.Add(SubagentOf(host));
        if (subagents.Count > 0) run["subagents"] = subagents;
        if (handlers.Stream is { } stream) agent.OnEvent = (Action<StreamEvent>)Fn(stream);
        if (handlers.Lifecycle is { } lifecycle) agent.OnLifecycle = (Func<LifecycleRequest, object>)Fn(lifecycle);
        if (handlers.Model is { } model) agent.ModelHandler = (Func<HostModelRequest, ModelChunks, ModelResponse>)Fn(model);
        if (handlers.PolicyDecision is { } policy) agent.PolicyHandler = (Func<object?, object>)Fn(policy);
        return (agent, prompt, run);
    }

    /// <summary>An object over a handle the runner owns: it is never released by the agent that holds it (as Rust's `keep`).</summary>
    private static T Keep<T>(T adopted) where T : class
    {
        var cell = adopted.GetType().GetMethod("Cell", BindingFlags.NonPublic | BindingFlags.Instance)!.Invoke(adopted, null)!;
        GC.SuppressFinalize(cell);
        return adopted;
    }

    private static Delegate Fn(object handler) => Host.Fns.TryGetValue(handler, out var fn) ? fn : throw new InvalidOperationException("handler without function");

    public static Tool ToolOf(HostTool host)
    {
        var d = host.Descriptor;
        var name = Js.Str(Js.At(d, "name")) ?? "";
        var handler = host.Handler;
        var tool = new Tool(name, "", "", handler!, (_, _) => throw new InvalidOperationException("served by the handler"), handler?._isAsync ?? false);
        if (d is JsonObject members)
        {
            foreach (var (key, value) in members)
            {
                if (value is null) continue;
                if (key == "parameters" && value is not JsonValue)
                {
                    // The parameters of a tool as a schema object are its `schema` (the SDK's ToolParameters form).
                    tool.Schema = Read(value, typeof(object));
                    continue;
                }
                var property = typeof(Tool).GetProperty(Pascal(key));
                if (property is { CanWrite: true }) property.SetValue(tool, Read(value, property.PropertyType));
            }
        }
        return tool;
    }

    public static Subagent SubagentOf(HostTool host)
    {
        var d = host.Descriptor;
        var name = Js.Str(Js.At(d, "name")) ?? "";
        var handler = host.Handler!;
        var subagent = new Subagent(name, "", handler, (_, _) => throw new InvalidOperationException("served by the handler"), handler._isAsync);
        if (Js.Str(Js.At(d, "description")) is { } description) subagent.Description = description;
        if (Js.At(d, "return_direct") is { } rd) subagent.ReturnDirect = rd.GetValue<bool>();
        if (Js.At(d, "requires_approval") is { } ra) subagent.RequiresApproval = ra.GetValue<bool>();
        return subagent;
    }

    public static string Pascal(string snake) => string.Concat(snake.Split('_').Select(p => p.Length == 0 ? p : char.ToUpperInvariant(p[0]) + p[1..]));

    private static object? RunMember(Dictionary<string, object?> run, string key, Type type) =>
        run.TryGetValue(key, out var value) ? Read((JsonNode?)value, type) : null;

    /// <summary>The tools, workflows and subagents of the run (the run's own layer: they are host values, not JSON).</summary>
    private static T? RunHosts<T>(Dictionary<string, object?> run, string key) where T : class => run.TryGetValue(key, out var value) ? (T?)value : null;

    public static JsonNode? Run(JsonNode? request, AgentHandlers handlers, Cancellation? cancel, bool allowAsync)
    {
        var o = Unsent(request, handlers);
        var response = allowAsync
            ? o.Agent.RunAsync(o.Prompt, cancel, tools: o.Tools, workflows: o.Workflows, subagents: o.Subagents, traceId: o.TraceId, history: o.History, approvedActions: o.Approved, checkpointRunId: o.Checkpoint, resumeCheckpoint: o.Resume, traceContext: o.Context).GetAwaiter().GetResult()
            : o.Agent.Run(o.Prompt, cancel, tools: o.Tools, workflows: o.Workflows, subagents: o.Subagents, traceId: o.TraceId, history: o.History, approvedActions: o.Approved, checkpointRunId: o.Checkpoint, resumeCheckpoint: o.Resume, traceContext: o.Context);
        return Host.ToJson(response);
    }

    public static AgentStream Stream(JsonNode? request, AgentHandlers handlers, Cancellation? cancel)
    {
        var o = Unsent(request, handlers);
        return o.Agent.Stream(o.Prompt, cancel, tools: o.Tools, workflows: o.Workflows, subagents: o.Subagents, traceId: o.TraceId, history: o.History, approvedActions: o.Approved, checkpointRunId: o.Checkpoint, resumeCheckpoint: o.Resume, traceContext: o.Context);
    }

    private sealed record Overrides(Agent Agent, string Prompt, List<Tool>? Tools, List<Tool>? Workflows, List<Subagent>? Subagents, string? TraceId,
        IReadOnlyList<ChatMessage>? History, IReadOnlyList<ToolInvocation>? Approved, string? Checkpoint, bool? Resume, TraceContext? Context);

    /// <summary>The agent and the run's own members, built before anything is sent: a payload they cannot hold is unholdable.</summary>
    private static Overrides Unsent(JsonNode? request, AgentHandlers handlers)
    {
        try
        {
            var (agent, prompt, run) = Build(request, handlers);
            return new Overrides(agent, prompt, RunHosts<List<Tool>>(run, "tools"), RunHosts<List<Tool>>(run, "workflows"), RunHosts<List<Subagent>>(run, "subagents"),
                (string?)RunMember(run, "trace_id", typeof(string)),
                (IReadOnlyList<ChatMessage>?)RunMember(run, "history", typeof(List<ChatMessage>)),
                (IReadOnlyList<ToolInvocation>?)RunMember(run, "approved_actions", typeof(List<ToolInvocation>)),
                (string?)RunMember(run, "checkpoint_run_id", typeof(string)),
                (bool?)RunMember(run, "resume_checkpoint", typeof(bool)),
                (TraceContext?)RunMember(run, "trace_context", typeof(TraceContext)));
        }
        catch (IshException error) when (error.Code == "decode_failed" && error is not Unholdable)
        {
            throw new Unholdable(error.Message);
        }
        catch (InvokeError error) when (error.Code == "decode_failed")
        {
            throw new InvokeError(error.Message, error.Code) { Unholdable = true };
        }
    }
}
