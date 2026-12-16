    private sealed record ComposeReply
    {
        [JsonPropertyName("primitive_order")]
        public List<string>? PrimitiveOrder { get; set; }

        [JsonPropertyName("host_subagent_names")]
        public List<string>? HostSubagentNames { get; set; }

        [JsonPropertyName("request")]
        public JsonElement? Request { get; set; }
    }

    /// <summary>Reports the handlers' facts to `agent.request.compose` and builds the table of handlers Rust's answer names.</summary>
    private (string Request, Dictionary<string, Route> Routes, uint Mask) ComposeAgent(AgentRunRequest request, AgentHandlers handlers, Cancellation? cancel)
    {
        RequireOpen();
        var served = Served(handlers);
        var facts = new Dictionary<string, object?> { ["request"] = request, ["host"] = HostFacts(request, handlers, served) };
        var composed = Codec.Decode<ComposeReply>(Runtime.NativeCall("agent.request.compose", Codec.Encode(facts), cancel));
        var routes = PrimitiveRoutes(handlers, served, composed);
        var mask = AddHandlerRoutes(handlers, routes);
        return (Codec.Encode(composed.Request), routes, mask);
    }

    private sealed record Primitive(string Kind, string? Name, object? Descriptor, ToolHandler? Handler);

    /// <summary>The host primitives in the order they are reported: tools, workflows, host subagents.</summary>
    private static List<Primitive> Served(AgentHandlers handlers) =>
        handlers.Tools.Select(t => new Primitive("tool", t.Descriptor?.Name, t.Descriptor, t.Handler))
            .Concat(handlers.Workflows.Select(w => new Primitive("workflow", w.Descriptor?.Name, w.Descriptor, w.Handler)))
            .Concat(handlers.HostSubagents.Select(s => new Primitive("host_subagent", s.Descriptor?.Name, s.Descriptor, s.Handler)))
            .ToList();

    /// <summary>The facts the host reports; Rust decides from them (the order of the hooks, the model options, what is served).</summary>
    private static Dictionary<string, object?> HostFacts(AgentRunRequest request, AgentHandlers handlers, List<Primitive> served) =>
        Present(
            ("primitives", served.Select(s => Present(("kind", s.Kind), ("name", s.Name), ("has_executor", s.Handler is not null), ("descriptor", s.Descriptor))).ToList()),
            ("persistence_hooks", handlers.HostPersistence.Keys.ToList()),
            ("model_arguments", ModelArguments(handlers)),
            ("model_provider_options", request.Model));

    /// <summary>The members that are given: an unset member is absent on the wire, never null.</summary>
    private static Dictionary<string, object?> Present(params (string Key, object? Value)[] members) =>
        members.Where(m => m.Value is not null).ToDictionary(m => m.Key, m => m.Value);

    private static List<object> ModelArguments(AgentHandlers handlers) =>
        new[] { ("model_provider", (object?)handlers.Model), ("draft_model_provider", (object?)handlers.DraftModel) }
            .Where(m => m.Item2 is not null)
            .Select(m => (object)new Dictionary<string, object?> { ["field"] = m.Item1, ["host_provider"] = true })
            .ToList();

    /// <summary>The routes of the primitives Rust's answer names (its order is the order of the host's table): host subagents are served
    /// by one reserved callback that picks the handler by name, every other primitive by its own name.</summary>
    private static Dictionary<string, Route> PrimitiveRoutes(AgentHandlers handlers, List<Primitive> served, ComposeReply reply)
    {
        var routes = new Dictionary<string, Route>();
        var subagents = new Dictionary<string, ToolHandler>();
        for (var index = 0; index < reply.PrimitiveOrder!.Count; index++)
        {
            var (name, handler) = (reply.PrimitiveOrder[index], served[index].Handler);
            if (handler is null) continue; // no callback registered: Rust answers its not-registered error when it is called
            if (reply.HostSubagentNames!.Contains(name)) subagents[name] = handler;
            else routes[name] = handler.AsRoute();
        }
        routes["__ish_host_subagent"] = ToolHandler.Selected(subagents, "subagent_name", "subagent");
        routes["__ish_host_persistence"] = ToolHandler.Selected(handlers.HostPersistence, "hook", "host_persistence");
        return routes;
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
