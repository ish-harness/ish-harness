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

    private static string? Handle(JsonObject body, string key) => Js.Str(body[key]);

    /// <summary>Whether the public Agent class serves the run: a descriptor left in the request (an operation tool, a workflow) has no
    /// function, and the class reports every tool as a host callable; a handler the runner did not build from a delegate has no
    /// function either.</summary>
    public static bool Supported(JsonNode? request, AgentHandlers handlers)
    {
        if (request is not JsonObject body) return false;
        if (body["host_subagents"] is JsonArray { Count: > 0 }) return false;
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
                        member.SetValue(agent, Read(value, member.PropertyType));
                    }
                    break;
            }
        }
        // A descriptor the request holds has no function (Rust runs it or refuses it); the handlers' primitives follow.
        var tools = new List<Tool>();
        foreach (var descriptor in body["tools"] as JsonArray ?? new JsonArray()) tools.Add(ToolOf(new HostTool { Descriptor = descriptor }));
        foreach (var host in handlers.Tools) tools.Add(ToolOf(host));
        if (tools.Count > 0) run["tools"] = tools;
        var workflows = new List<Tool>();
        foreach (var descriptor in body["workflows"] as JsonArray ?? new JsonArray()) workflows.Add(ToolOf(new HostTool { Descriptor = descriptor }));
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
        var (agent, prompt, run) = Build(request, handlers);
        var traceId = (string?)RunMember(run, "trace_id", typeof(string));
        var history = (IReadOnlyList<ChatMessage>?)RunMember(run, "history", typeof(List<ChatMessage>));
        var approved = (IReadOnlyList<ToolInvocation>?)RunMember(run, "approved_actions", typeof(List<ToolInvocation>));
        var checkpoint = (string?)RunMember(run, "checkpoint_run_id", typeof(string));
        var resume = (bool?)RunMember(run, "resume_checkpoint", typeof(bool));
        var context = (TraceContext?)RunMember(run, "trace_context", typeof(TraceContext));
        var response = allowAsync
            ? agent.RunAsync(prompt, cancel, tools: RunHosts<List<Tool>>(run, "tools"), workflows: RunHosts<List<Tool>>(run, "workflows"), subagents: RunHosts<List<Subagent>>(run, "subagents"), traceId: traceId, history: history, approvedActions: approved, checkpointRunId: checkpoint, resumeCheckpoint: resume, traceContext: context).GetAwaiter().GetResult()
            : agent.Run(prompt, cancel, tools: RunHosts<List<Tool>>(run, "tools"), workflows: RunHosts<List<Tool>>(run, "workflows"), subagents: RunHosts<List<Subagent>>(run, "subagents"), traceId: traceId, history: history, approvedActions: approved, checkpointRunId: checkpoint, resumeCheckpoint: resume, traceContext: context);
        return Host.ToJson(response);
    }

    public static AgentStream Stream(JsonNode? request, AgentHandlers handlers, Cancellation? cancel)
    {
        var (agent, prompt, run) = Build(request, handlers);
        var traceId = (string?)RunMember(run, "trace_id", typeof(string));
        var history = (IReadOnlyList<ChatMessage>?)RunMember(run, "history", typeof(List<ChatMessage>));
        var approved = (IReadOnlyList<ToolInvocation>?)RunMember(run, "approved_actions", typeof(List<ToolInvocation>));
        var checkpoint = (string?)RunMember(run, "checkpoint_run_id", typeof(string));
        var resume = (bool?)RunMember(run, "resume_checkpoint", typeof(bool));
        var context = (TraceContext?)RunMember(run, "trace_context", typeof(TraceContext));
        return agent.Stream(prompt, cancel, tools: RunHosts<List<Tool>>(run, "tools"), workflows: RunHosts<List<Tool>>(run, "workflows"), subagents: RunHosts<List<Subagent>>(run, "subagents"), traceId: traceId, history: history, approvedActions: approved, checkpointRunId: checkpoint, resumeCheckpoint: resume, traceContext: context);
    }
}
