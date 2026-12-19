#nullable enable

using System.Text.Json;
using System.Text.Json.Nodes;
using System.Text.Json.Serialization;

namespace Ish.Harness;

/// <summary>One host primitive an agent serves: a tool, a workflow or a host subagent, with the descriptor Rust sees and the handler that runs it.</summary>
internal sealed record Primitive(string Kind, string? Name, object? Descriptor, ToolHandler? Handler);

/// <summary>The host members an agent run serves: its primitives, its persistence hooks and its callbacks (each with the bit that names it to Rust).</summary>
internal sealed class AgentHosts
{
    internal List<Primitive> Primitives { get; } = new();

    internal Dictionary<string, ToolHandler> Persistence { get; set; } = new();

    internal List<(uint Mask, string Callback, Route? Route)> Callbacks { get; } = new();

    internal List<string> ModelFields { get; } = new();
}

internal static partial class Core
{
    private sealed record ComposeReply
    {
        [JsonPropertyName("primitive_order")]
        public List<string>? PrimitiveOrder { get; set; }

        [JsonPropertyName("host_subagent_names")]
        public List<string>? HostSubagentNames { get; set; }

        [JsonPropertyName("request")]
        public JsonElement? Request { get; set; }
    }

    /// <summary>Reports the host's facts to `agent.request.compose` and builds the table of handlers Rust's answer names.</summary>
    internal static (string Request, Dictionary<string, Route> Routes, uint Mask) ComposeAgent(JsonElement request, AgentHosts hosts, Cancellation? cancel)
    {
        var facts = new Dictionary<string, object?> { ["request"] = request, ["host"] = HostFacts(request, hosts) };
        var composed = Codec.Decode<ComposeReply>(Runtime.NativeCall("agent.request.compose", Codec.Encode(facts), cancel));
        var routes = PrimitiveRoutes(hosts, composed);
        var mask = AddHandlerRoutes(hosts, routes);
        return (Codec.Encode(composed.Request), routes, mask);
    }

    /// <summary>The facts the host reports; Rust decides from them (the order of the hooks, the model options, what is served).</summary>
    private static Dictionary<string, object?> HostFacts(JsonElement request, AgentHosts hosts)
    {
        var facts = new Dictionary<string, object?>
        {
            ["primitives"] = hosts.Primitives.Select(p => Present(("kind", p.Kind), ("name", p.Name), ("has_executor", p.Handler is not null), ("descriptor", p.Descriptor))).ToList(),
            ["persistence_hooks"] = hosts.Persistence.Keys.ToList(),
            ["model_arguments"] = hosts.ModelFields.Select(field => (object)new Dictionary<string, object?> { ["field"] = field, ["host_provider"] = true }).ToList(),
        };
        var config = Codec.ParseMember(request, "model_config");
        if (config is not null) facts["model_provider_options"] = config;
        return facts;
    }

    /// <summary>The members that are given: an unset member is absent on the wire, never null.</summary>
    private static Dictionary<string, object?> Present(params (string Key, object? Value)[] members) =>
        members.Where(m => m.Value is not null).ToDictionary(m => m.Key, m => m.Value);

    /// <summary>The routes of the primitives Rust's answer names (its order is the order of the host's table): host subagents are served
    /// by one reserved callback that picks the handler by name, every other primitive by its own name.</summary>
    private static Dictionary<string, Route> PrimitiveRoutes(AgentHosts hosts, ComposeReply reply)
    {
        var routes = new Dictionary<string, Route>();
        var subagents = new Dictionary<string, ToolHandler>();
        for (var index = 0; index < reply.PrimitiveOrder!.Count; index++)
        {
            var (name, handler) = (reply.PrimitiveOrder[index], hosts.Primitives[index].Handler);
            if (handler is null) continue; // no callback registered: Rust answers its not-registered error when it is called
            if (reply.HostSubagentNames!.Contains(name)) subagents[name] = handler;
            else routes[name] = handler.AsRoute();
        }
        routes["__ish_host_subagent"] = ToolHandler.Selected(subagents, "subagent_name", "subagent");
        routes["__ish_host_persistence"] = ToolHandler.Selected(hosts.Persistence, "hook", "host_persistence");
        return routes;
    }

    /// <summary>Adds the route of every callback given to the table of routes; the mask names them to Rust.</summary>
    private static uint AddHandlerRoutes(AgentHosts hosts, Dictionary<string, Route> routes)
    {
        foreach (var (_, callback, route) in hosts.Callbacks.Where(s => s.Route is not null)) routes[callback] = route!;
        return hosts.Callbacks.Where(s => s.Route is not null).Aggregate(0u, (mask, s) => mask | s.Mask);
    }
}
