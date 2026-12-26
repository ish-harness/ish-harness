#nullable enable

using System.Text.Json;
using System.Text.Json.Nodes;
using System.Text.Json.Serialization;

namespace Ish.Harness;

/// <summary>One host primitive an agent serves: a tool, a workflow or a host subagent, with the descriptor Rust sees and the handler that runs it.</summary>
internal sealed record Primitive(string Kind, string? Name, object? Descriptor, ToolHandler? Handler);

/// <summary>One host member a layer carries: the facts Rust is told of it, and what serves it (the handlers of its primitives, its persistence hooks, or its one route).</summary>
internal sealed class CarriedMember
{
    internal CarriedMember(string name, string? callback)
    {
        Name = name;
        Callback = callback;
        Facts = new Dictionary<string, object?> { ["member"] = name };
    }

    internal string Name { get; }

    /// <summary>The reserved callback that serves the member (a tool or workflow is served under its own name: none).</summary>
    internal string? Callback { get; }

    internal Dictionary<string, object?> Facts { get; }

    internal List<ToolHandler?> Handlers { get; set; } = new();

    internal Route? Route { get; set; }
}

/// <summary>The host members one layer of a run carries (the agent's own, or the run's own): a member the layer does not set is not in it. Rust chooses the layer that serves each member.</summary>
internal sealed class AgentHosts
{
    internal List<CarriedMember> Members { get; } = new();

    /// <summary>Carries a list of primitives (tools, workflows or host subagents); a host subagent list names the reserved callback that selects it by name.</summary>
    internal void AddPrimitives(string member, string? callback, IEnumerable<Primitive> items)
    {
        var carried = new CarriedMember(member, callback);
        var list = items.ToList();
        carried.Facts["primitives"] = list.Select(p => (object)Core.Present(("kind", p.Kind), ("name", p.Name), ("has_executor", p.Handler is not null), ("descriptor", p.Descriptor))).ToList();
        carried.Handlers = list.Select(p => p.Handler).ToList();
        Members.Add(carried);
    }

    /// <summary>Carries the persistence hooks (by hook name): one reserved callback serves them, picking the hook by the name Rust sends.</summary>
    internal void AddHooks(string member, string callback, string fact, Dictionary<string, ToolHandler> hooks)
    {
        var carried = new CarriedMember(member, callback) { Route = ToolHandler.Selected(hooks, "hook", "host_persistence") };
        carried.Facts[fact] = hooks.Keys.ToList();
        Members.Add(carried);
    }

    /// <summary>Carries one host function (served by its route); a model function supplies a host model.</summary>
    internal void AddFunction(string member, string callback, Route route, bool model)
    {
        var carried = new CarriedMember(member, callback) { Route = route };
        if (model) carried.Facts["host_model"] = true;
        Members.Add(carried);
    }
}

internal static partial class Core
{
    private sealed record ComposeChosenMember
    {
        [JsonPropertyName("member")]
        public string? Member { get; set; }

        [JsonPropertyName("layer")]
        public int Layer { get; set; }
    }

    private sealed record ComposeChosenPrimitive
    {
        [JsonPropertyName("name")]
        public string? Name { get; set; }

        [JsonPropertyName("member")]
        public string? Member { get; set; }

        [JsonPropertyName("layer")]
        public int Layer { get; set; }

        [JsonPropertyName("index")]
        public int Index { get; set; }
    }

    private sealed record SubagentRoute
    {
        [JsonPropertyName("callback")] public string Callback { get; set; } = "";
        [JsonPropertyName("selector")] public string Selector { get; set; } = "";
        [JsonPropertyName("subject")] public string Subject { get; set; } = "";
    }

    private sealed record ComposeReply
    {
        [JsonPropertyName("host_members")]
        public List<ComposeChosenMember>? HostMembers { get; set; }

        [JsonPropertyName("host_primitives")]
        public List<ComposeChosenPrimitive>? HostPrimitives { get; set; }

        [JsonPropertyName("host_subagent_route")]
        public SubagentRoute? Subagent { get; set; }

        [JsonPropertyName("handler_mask")]
        public uint HandlerMask { get; set; }

        [JsonPropertyName("request")]
        public JsonElement? Request { get; set; }
    }

    /// <summary>Reports the host members of the layers (the agent's own, then for a run the run's own) to `agent.request.compose` and builds the table of handlers of the members Rust chose.</summary>
    internal static (string Request, Dictionary<string, Route> Routes, uint Mask) ComposeAgent(JsonElement request, IReadOnlyList<AgentHosts> layers, Cancellation? cancel)
    {
        var host = new Dictionary<string, object?> { ["layers"] = layers.Select(layer => (object)new Dictionary<string, object?> { ["members"] = layer.Members.Select(member => (object)member.Facts).ToList() }).ToList() };
        var facts = new Dictionary<string, object?> { ["request"] = request, ["host"] = host };
        var composed = Codec.Decode<ComposeReply>(Runtime.NativeCall("agent.request.compose", Codec.Encode(facts), cancel));
        var primitives = composed.HostPrimitives!.Select(chosen => (Chosen: chosen, Member: MemberOf(layers, chosen.Layer, chosen.Member), Handler: MemberOf(layers, chosen.Layer, chosen.Member).Handlers[chosen.Index])).Where(served => served.Handler is not null).ToList(); // no callback registered: Rust answers its not-registered error when it is called
        var routes = primitives.Where(served => served.Member.Callback is null).ToDictionary(served => served.Chosen.Name!, served => served.Handler!.AsRoute());
        var hosted = primitives.Where(served => served.Member.Callback is not null).ToDictionary(served => served.Chosen.Name!, served => served.Handler!);
        var members = composed.HostMembers!.Select(chosen => MemberOf(layers, chosen.Layer, chosen.Member)).Where(member => member.Route is not null).ToList();
        foreach (var member in members) routes[member.Callback!] = member.Route!;
        var subagent = composed.Subagent!;
        routes[subagent.Callback] = ToolHandler.Selected(hosted, subagent.Selector, subagent.Subject);
        return (Codec.Encode(composed.Request), routes, composed.HandlerMask);
    }

    private static CarriedMember MemberOf(IReadOnlyList<AgentHosts> layers, int layer, string? name) => layers[layer].Members.First(candidate => candidate.Name == name);

    /// <summary>The members that are given: an unset member is absent on the wire, never null.</summary>
    internal static Dictionary<string, object?> Present(params (string Key, object? Value)[] members) =>
        members.Where(m => Codec.IsSet(m.Value)).ToDictionary(m => m.Key, m => m.Value);
}
