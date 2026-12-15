    /// <summary>Reports the handlers' facts to `agent.request.compose` and builds the table of handlers Rust's answer names.</summary>
    private (string Request, Dictionary<string, Route> Routes, uint Mask) ComposeAgent(AgentRunRequest request, AgentHandlers handlers, CancellationToken cancel)
    {
        RequireOpen();
        var served = Served(handlers);
        var facts = new Dictionary<string, object?> { ["request"] = request, ["host"] = HostFacts(request, handlers, served) };
        var composed = Runtime.NativeCall("agent.request.compose", Codec.Encode(facts), cancel);
        var routes = PrimitiveRoutes(handlers, PrimitiveNames(composed, served.Count), served.Count(s => s.Kind != "host_subagent"));
        var mask = AddHandlerRoutes(handlers, routes);
        return (Codec.Member(composed, "request") is { } composedRequest ? composedRequest.GetRawText() : "null", routes, mask);
    }

    private sealed record Primitive(string Kind, string? Name, object Descriptor, ToolHandler Handler);

    /// <summary>The host primitives in the order they are reported: tools, workflows, host subagents.</summary>
    private static List<Primitive> Served(AgentHandlers handlers) =>
        handlers.Tools.Select(t => new Primitive("tool", t.Descriptor.Name, t.Descriptor, t.Handler))
            .Concat(handlers.Workflows.Select(w => new Primitive("workflow", w.Descriptor.Name, w.Descriptor, w.Handler)))
            .Concat(handlers.HostSubagents.Select(s => new Primitive("host_subagent", s.Descriptor.Name, s.Descriptor, s.Handler)))
            .ToList();

    private static Dictionary<string, object?> HostFacts(AgentRunRequest request, AgentHandlers handlers, List<Primitive> served)
    {
        var primitives = served.Select(s => (object)new Dictionary<string, object?> { ["kind"] = s.Kind, ["name"] = s.Name, ["has_executor"] = true, ["descriptor"] = s.Descriptor }).ToList();
        var models = ModelArguments(request, handlers);
        var host = new Dictionary<string, object?> { ["primitives"] = primitives };
        var optional = new (string Key, object? Value, bool Present)[]
        {
            ("persistence_hooks", handlers.HostPersistence.Keys.OrderBy(k => k, StringComparer.Ordinal).ToList(), handlers.HostPersistence.Count > 0),
            ("model_arguments", models, models.Count > 0),
            ("model_provider_options", request.Model, models.Count > 0),
        };
        foreach (var (key, value, present) in optional)
        {
            if (present) host[key] = value;
        }
        return host;
    }

    private static List<object> ModelArguments(AgentRunRequest request, AgentHandlers handlers) =>
        new[] { ("model_provider", (object?)handlers.Model), ("draft_model_provider", (object?)handlers.DraftModel) }
            .Where(m => m.Item2 is not null)
            .Select(m => (object)new Dictionary<string, object?> { ["field"] = m.Item1, ["host_provider"] = true, ["config"] = request.Model is not null })
            .ToList();

    /// <summary>The names of Rust's primitive order (as many as there are primitives served).</summary>
    private static List<string> PrimitiveNames(JsonElement composed, int served) =>
        (Codec.Member(composed, "primitive_order", JsonValueKind.Array)?.EnumerateArray().Where(i => i.ValueKind == JsonValueKind.String).Select(i => i.GetString()!).ToList() ?? [])
            .Take(served).ToList();

    private static Dictionary<string, ToolHandler> Named(IEnumerable<(string Name, ToolHandler Handler)> items)
    {
        var table = new Dictionary<string, ToolHandler>();
        foreach (var (name, handler) in items) table[name] = handler;
        return table;
    }

    /// <summary>The routes of the primitives Rust's answer names: the first `tools` are tools or workflows served by name, the rest host subagents.</summary>
    private static Dictionary<string, Route> PrimitiveRoutes(AgentHandlers handlers, List<string> order, int tools)
    {
        var table = handlers.Tools.Select(t => t.Handler).Concat(handlers.Workflows.Select(w => w.Handler)).Concat(handlers.HostSubagents.Select(s => s.Handler));
        var named = order.Zip(table, (name, handler) => (name, handler)).Select((pair, index) => (pair.name, pair.handler, index)).ToList();
        var routes = Named(named.Where(p => p.index < tools).Select(p => (p.name, p.handler))).ToDictionary(p => p.Key, p => p.Value.AsRoute());
        AddSelected(routes, "__ish_host_subagent", Named(named.Where(p => p.index >= tools).Select(p => (p.name, p.handler))), "subagent_name", "subagent");
        AddSelected(routes, "__ish_host_persistence", handlers.HostPersistence, "hook", "host_persistence");
        return routes;
    }

    private static void AddSelected(Dictionary<string, Route> routes, string callback, IReadOnlyDictionary<string, ToolHandler> table, string field, string subject)
    {
        if (table.Count > 0) routes[callback] = ToolHandler.Selected(table, field, subject);
    }

    /// <summary>Adds the route of every handler given to the table of routes; the mask names them to Rust.</summary>
    private static uint AddHandlerRoutes(AgentHandlers handlers, Dictionary<string, Route> routes)
    {
        var served = new (uint Mask, string Callback, Route? Route)[]
        {
%%mask_table%%        };
        foreach (var (_, callback, route) in served.Where(s => s.Route is not null)) routes[callback] = route!;
        return served.Where(s => s.Route is not null).Aggregate(0u, (mask, s) => mask | s.Mask);
    }
