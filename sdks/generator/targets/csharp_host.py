"""C# emitter for the operations dispatched through ish_ffi_call_with_completion_handlers.

Driven by crates/ish-core/schemas/host-callbacks.json (Spec.host_ops): the handler table plumbing, the typed operation
methods that take a handler table, and the McpServer / A2ARouter / ACPServer host classes. No protocol behaviour lives
here: dispatch, handler selection, completion and result encoding are Rust's.
"""

from __future__ import annotations

from targets import callbacks
from spec import BANNER, pascal

HELPERS = '''\
/// <summary>Serves one named host handler of an operation that dispatches to the host (see
/// crates/ish-core/schemas/host-callbacks.json). args is the JSON object Rust passes; any JSON value may be returned
/// (null included). A thrown exception is the handler's failure: Rust decides how it is reported.</summary>
public delegate object? HostHandler(JsonElement args, CancellationToken cancellationToken);

/// <summary>An asynchronous HostHandler: it answers with a task of the JSON value (see HostHandlers.Bridge).</summary>
public delegate ValueTask<object?> AsyncHostHandler(JsonElement args, CancellationToken cancellationToken);

// schema-derived:begin
@@HOST_HANDLERS@@
// schema-derived:end

public sealed partial class IshClient
{
    // Runs operation op through ish_ffi_call_with_completion_handlers. The names in handlers are sent as @@FIELD@@, so
    // Rust never calls the host for a name it cannot serve. Each handler call runs with its request's own token.
    private TResponse CallHostOp<TResponse>(CallWithHandlersRequestOperation op, object req, HostHandlers handlers, CancellationToken cancellationToken) =>
        Decode<TResponse>(CallHostRaw(JsonSerializer.SerializeToElement(op, IshJson.Options), req, handlers, cancellationToken));

    /// <summary>Runs any operation that dispatches to host handlers (ish_ffi_call_with_completion_handlers): payload is the
    /// operation's request, handlers serves the handler names Rust dispatches to (sent as @@FIELD@@). Returns the
    /// response data; Rust validates the operation name and the payload.</summary>
    public JsonElement CallWithHandlers(string operation, object payload, HostHandlers handlers, CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(operation); ArgumentNullException.ThrowIfNull(handlers);
        return Decode<JsonElement>(CallHostRaw(JsonSerializer.SerializeToElement(operation, IshJson.Options), payload, handlers, cancellationToken));
    }

    /// <summary>CallWithHandlers on the thread pool.</summary>
    public Task<JsonElement> CallWithHandlersAsync(string operation, object payload, HostHandlers handlers, CancellationToken cancellationToken = default) =>
        OnPool(() => CallWithHandlers(operation, payload, handlers, cancellationToken));

    private JsonElement CallHostRaw(JsonElement op, object req, HostHandlers handlers, CancellationToken cancellationToken)
    {
        var payload = new Dictionary<string, object?>();
        foreach (var member in JsonSerializer.SerializeToElement(req, IshJson.Options).EnumerateObject()) payload[member.Name] = member.Value;
        payload["@@FIELD@@"] = handlers.Names;
        var request = IshJson.Bytes(new Dictionary<string, object?> { ["operation"] = op, ["payload"] = payload });
        return Complete(Table(handlers), cancellationToken, (user, token) => K.Lib.CallWithCompletionHandlers(request, user, token));
    }
@@METHODS@@}

'''


TABLE = '''\
    // The asynchronous form of a call that serves host handlers: body runs on the thread pool, and the handler table it
    // builds first (Table) awaits asynchronous handlers instead of refusing a pending one.
    private static readonly AsyncLocal<bool> asynchronous = new();

    internal static Task<T> OnPool<T>(Func<T> body) => Task.Run(() => { asynchronous.Value = true; return body(); }, CancellationToken.None);

    // Serves the completion requests of a HostHandlers table: a handler is chosen by name. A blocking call (one not
    // started by OnPool) refuses an asynchronous handler whose task is still pending (Rust: async_handler_in_sync_call).
    private static CompletionHandler Table(HostHandlers handlers)
    {
        var blocking = !asynchronous.Value;
        asynchronous.Value = false;  // a call made by a handler is its own
        return (name, args, token) =>
        {
            var handler = handlers.Table.TryGetValue(name, out var found) ? found : throw new InvalidOperationException($"no callback registered for tool '{name}'");
            return handler.Target is HostHandlers.Asynchronous pending ? Answer(AgentCompletion.Settled(pending.Handler(IshJson.Parse(args), token), blocking))
                : Task.FromResult<string?>(IshJson.Text(handler(IshJson.Parse(args), token)));
        };
    }

    private static async Task<string?> Answer(ValueTask<object?> task) => IshJson.Text(await task.ConfigureAwait(false));

'''


# MCP handler kinds whose byte[] result is binary content (Rust applies the descriptor's mimeType).
MCP_BINARY_KINDS = {"resource", "template"}


def host_methods(op, rq, rs):
    pn = pascal(op)
    return [f"    /// <summary>Calls Rust operation {op!r}; handlers serves the host handlers Rust dispatches to (ish_ffi_call_with_completion_handlers).</summary>",
            f"    public {rs} {pn}({rq} request, HostHandlers handlers, CancellationToken cancellationToken = default) =>",
            f"        CallHostOp<{rs}>(CallWithHandlersRequestOperation.{pn}, request, handlers, cancellationToken);", "",
            f"    /// <summary>{pn} on the thread pool.</summary>",
            f"    public Task<{rs}> {pn}Async({rq} request, HostHandlers handlers, CancellationToken cancellationToken = default) =>",
            f"        OnPool(() => {pn}(request, handlers, cancellationToken));", ""]


def host_taker(op, meth, rq, rs, with_handle):
    pn = pascal(op)
    return ["", f"    /// <summary>Calls {op!r} with this handle; handlers serves the host handlers Rust dispatches to.</summary>",
            f"    public {rs} {meth}({rq} req, HostHandlers handlers, CancellationToken cancellationToken = default) => client.{pn}(req {with_handle}, handlers, cancellationToken);"]


def _summary(text, indent=''):
    return f"{indent}/// <summary>{text}</summary>"


def render_entries(T, hc):
    """ish/HostEntries.g.cs: the completion entry points taking a HostHandlers table."""
    return "\n".join([BANNER, "#nullable enable", "", "using System.Text.Json;", "using Ish.Harness.Kernel;", "", "namespace Ish.Harness;", "",
                      "public sealed partial class IshClient", "{"] + host_table_entries(T, hc)[:-1] + ["    " + _summary("WorkflowSequenceRunHandlers with synchronous handlers, on the thread pool."),
        "    public Task<JsonElement> WorkflowSequenceRunHandlersAsync(object req, IReadOnlyDictionary<string, StepHandler>? handlers, StepHandler? fallback = null, CancellationToken cancellationToken = default) =>",
        "        Task.Run(() => WorkflowSequenceRunHandlers(req, handlers, fallback, cancellationToken), CancellationToken.None);", "}"]) + "\n"


def host_table_entries(T, hc):
    """The completion entry points taking the HostHandlers table (handlers by handler name), the same shape in every SDK."""
    graph = hc["ish_ffi_workflow_graph_run"]
    field = T.fields[graph["req"]][graph["dispatch"]["registered_field"]][0]
    effect = hc["ish_ffi_transactional_side_effect_run"]
    step = hc["ish_ffi_workflow_callback_step_run"]
    L = TABLE.splitlines()
    rows = [(graph, "WorkflowGraphRun", f"req = req.{field} is null ? req with {{ {field} = handlers.Names }} : req;\n        "),
            (step, "WorkflowCallbackStepRun", ""), (effect, "TransactionalSideEffectRun", ""),
            (None, "WorkflowSequenceRun", "")]
    for info, name, pre in rows:
        req, resp = (info["req"], info["resp"]) if info else ("object", "JsonElement")
        run = f"K.Lib.{name}Completion(payload, user, token, 0)"
        dec = (lambda e: f"Decode<{resp}>({e})") if info else (lambda e: e)
        L += [_summary(f"Runs {name} (the completion entry point) and serves its requests from handlers by handler name; cancelling cancellationToken cancels the call in Rust.", "    "),
              f"    public {resp} {name}({req} req, HostHandlers handlers, CancellationToken cancellationToken = default)", "    {",
              "        ArgumentNullException.ThrowIfNull(handlers);",
              *([f"        {pre.strip()}"] if pre else []),
              "        var payload = IshJson.Bytes(req);",
              f"        return {dec(f'Complete(Table(handlers), cancellationToken, (user, token) => {run})')};", "    }", "",
              _summary(f"{name} on the thread pool.", "    "),
              f"    public Task<{resp}> {name}Async({req} req, HostHandlers handlers, CancellationToken cancellationToken = default) =>",
              f"        OnPool(() => {name}(req, handlers, cancellationToken));", ""]
    return L


def render(spec, T, typed, hc):
    ops = spec.host_ops
    field = next(iter(ops.values()))["registered_field"]
    mcp, fixed_acp = ops["mcp.server.handle"], ops["acp.serve_rpc"]["fixed"][0]
    mrq, _ = typed["mcp.server.handle"]
    f = lambda t, p: T.fields[t][p][0]
    methods = []
    for op in ops:
        methods += host_methods(op, *typed[op])
    L = [BANNER, "#nullable enable", "", "using System.Text.Json;", "", "namespace Ish.Harness;", ""]
    L += HELPERS.replace("@@HOST_HANDLERS@@", callbacks.csharp_host_handlers().rstrip("\n")).replace("@@FIELD@@", field).replace("@@METHODS@@", "\n" + "\n".join(methods).rstrip("\n") + "\n").rstrip("\n").splitlines() + [""]

    # ---- McpServer ----
    tmpl = mcp["name_template"]
    descriptors = "IReadOnlyDictionary<string, object?>"
    L += ["/// <summary>Serves MCP over JSON-RPC. Rust parses, dispatches and completes every message; the host supplies the tool,",
          "/// resource, template, prompt and completion handlers it registers here. Rust passes a tool, template or prompt",
          "/// handler its arguments object, a resource handler {uri} and the completion handler {reference, argument, context}.</summary>",
          "public sealed class McpServer",
          "{", "    private readonly IshClient client;", "    private readonly object gate = new();",
          "    private readonly Dictionary<string, HostHandler> handlers = new();", "    private readonly string? name;", "    private readonly string? version;",
          "    private string? instructions;", "    private long? catalogPageSize;"]
    for kind, fld, key in mcp["kinds"]:
        L.append(f"    private readonly List<{descriptors}> {fld} = [];")
    L += ["", "    /// <summary>Creates a server. name and version are reported by initialize; null leaves Rust's defaults.</summary>",
          "    public McpServer(IshClient client, string? name = null, string? version = null)", "    {",
          "        this.client = client ?? throw new ArgumentNullException(nameof(client));", "        this.name = name;", "        this.version = version;", "    }", "",
          "    /// <summary>Sets the instructions text returned by initialize.</summary>",
          "    public void SetInstructions(string text)", "    {", "        lock (gate) instructions = text;", "    }", "",
          "    /// <summary>Sets the items per tools/resources/prompts list page (Rust's default when never set).</summary>",
          "    public void SetCatalogPageSize(long size)", "    {", "        lock (gate) catalogPageSize = size;", "    }", ""]
    for kind, fld, key in mcp["kinds"]:
        m = pascal(kind)
        handler_name = '$"' + tmpl.replace("{kind}", kind).replace("{key}", "{key}") + '"'
        L += [f"    /// <summary>Lists a {kind} descriptor ({key} is required) and serves it with handler. The first descriptor of a {key} wins.</summary>",
              f"    public void Add{m}({descriptors} descriptor, HostHandler handler)", "    {",
              "        ArgumentNullException.ThrowIfNull(descriptor);", "        ArgumentNullException.ThrowIfNull(handler);",
              f'        if (Text(descriptor, "{key}") is not {{ }} key)',
              f'            throw new ArgumentException("{kind} needs a string {key}", nameof(descriptor));',
              "        lock (gate)", "        {", f"            {fld}.Add(descriptor);",
              f"            handlers.TryAdd({handler_name}, " + ('Binary(handler, Text(descriptor, "mimeType"))' if kind in MCP_BINARY_KINDS else "handler") + ");",
              "        }", "    }", "",
              f"    /// <summary>{m} with an asynchronous handler; HandleRequestAsync awaits it (a blocking HandleRequest refuses a pending task: async_handler_in_sync_call); it gets its request's CancellationToken.</summary>",
              f"    public void Add{m}({descriptors} descriptor, Func<JsonElement, CancellationToken, ValueTask<object?>> handler) => Add{m}(descriptor, HostHandlers.Bridge(handler));", ""]
    for fixed in mcp["fixed"]:
        L += [f"    /// <summary>Serves the {fixed} handler.</summary>", f"    public void Set{pascal(fixed)}(HostHandler handler)", "    {",
              "        ArgumentNullException.ThrowIfNull(handler);", f'        lock (gate) handlers["{fixed}"] = handler;', "    }", "",
              f"    /// <summary>Set{pascal(fixed)} with an asynchronous handler (see HostHandlers.Bridge).</summary>",
              f"    public void Set{pascal(fixed)}(Func<JsonElement, CancellationToken, ValueTask<object?>> handler) => Set{pascal(fixed)}(HostHandlers.Bridge(handler));", ""]
    L += ["    private static string? Text(IReadOnlyDictionary<string, object?> descriptor, string key) =>",
          "        descriptor.TryGetValue(key, out var raw) ? (raw is JsonElement { ValueKind: JsonValueKind.String } element ? element.GetString() : raw as string) : null;", "",

          "    // A byte[] result of a resource or template handler is binary content with the descriptor's mimeType.",
          "    private static HostHandler Binary(HostHandler handler, string? mimeType) => (input, token) =>",
          "        handler(input, token) switch { byte[] bytes => BinaryContent(bytes, mimeType), var result => result };", ""]
    L += ["    /// <summary>Wraps bytes as the binary resource result Rust encodes ({base64, mime_type}).</summary>",
          "    public static IReadOnlyDictionary<string, object?> BinaryContent(byte[] data, string? mimeType = null)", "    {",
          '        var content = new Dictionary<string, object?> { ["base64"] = Convert.ToBase64String(data) };',
          '        if (!string.IsNullOrEmpty(mimeType)) content["mime_type"] = mimeType;', "        return content;", "    }", ""]
    sets = ["Instructions = instructions", "ServerName = name", "ServerVersion = version"]
    L += ["    /// <summary>Handles one JSON-RPC message: a request object or a raw JSON line (Rust answers a malformed line with a",
          "    /// parse error). The response is null when the message needs none (a notification).</summary>",
          "    public IReadOnlyDictionary<string, object?>? HandleRequest(object request, CancellationToken cancellationToken = default)", "    {",
          f"        McpServerHandleRequest req;", "        HostHandlers table;", "        lock (gate)", "        {",
          f"            req = new McpServerHandleRequest {{ {f(mrq, 'instructions')} = instructions, {f(mrq, 'server_name')} = name, {f(mrq, 'server_version')} = version, {f(mrq, 'request')} = request,",
          f"                {f(mrq, 'catalog_page_size')} = catalogPageSize,"]
    for kind, fld, key in mcp["kinds"]:
        L.append(f"                {f(mrq, fld)} = {fld}.ToArray(),")
    L += ["            };", "            table = new HostHandlers(handlers);", "        }",
          "        return client.McpServerHandle(req, table, cancellationToken).Response;", "    }", "",
          "    /// <summary>HandleRequest on the thread pool.</summary>",
          "    public Task<IReadOnlyDictionary<string, object?>?> HandleRequestAsync(object request, CancellationToken cancellationToken = default) =>",
          "        IshClient.OnPool(() => HandleRequest(request, cancellationToken));", "",
          *stdio_cs(spec, typed, f, mcp), "}", ""]

    # ---- A2ARouter ----
    cr = typed["a2a.message.create"]
    t = lambda op: typed[op][0]
    h = lambda op: f"{f(t(op), 'handle')} = Handle"
    L += ["/// <summary>An A2A message log whose endpoints are host handlers. Rust creates, routes and records messages; Send routes",
          "/// through Rust and runs the recipient's handler (the handler name is the endpoint).</summary>",
          "public sealed class A2ARouter : IDisposable", "{", "    private readonly IshClient client;", "    private readonly object gate = new();", "    private readonly Dictionary<string, HostHandler> endpoints = new();", "",
          "    /// <summary>Creates the Rust message log; null limits leave Rust's defaults.</summary>",
          "    public A2ARouter(IshClient client, long? maxMessages = null, long? maxBytes = null)", "    {",
          "        this.client = client ?? throw new ArgumentNullException(nameof(client));",
          f"        Handle = client.A2aCreate(new {t('a2a.create')} {{ {f(t('a2a.create'), 'max_messages')} = maxMessages, {f(t('a2a.create'), 'max_bytes')} = maxBytes }}).{f(typed['a2a.create'][1], 'handle')};",
          "    }", "",
          "    /// <summary>The Rust a2a handle id.</summary>", "    public string Handle { get; }", "",
          "    /// <summary>Registers the endpoint in Rust and serves it with handler; args is the message.</summary>",
          "    public void RegisterEndpoint(string name, HostHandler handler)", "    {", "        ArgumentNullException.ThrowIfNull(handler);",
          f"        client.A2aEndpointRegister(new {t('a2a.endpoint.register')} {{ {h('a2a.endpoint.register')}, {f(t('a2a.endpoint.register'), 'name')} = name }});",
          "        lock (gate) endpoints[name] = handler;", "    }", "",
          "    /// <summary>RegisterEndpoint with an asynchronous handler (see HostHandlers.Bridge).</summary>",
          "    public void RegisterEndpoint(string name, Func<JsonElement, CancellationToken, ValueTask<object?>> handler) => RegisterEndpoint(name, HostHandlers.Bridge(handler));", "",
          "    /// <summary>Removes the endpoint in Rust and drops its handler; reports whether Rust knew the endpoint.</summary>",
          "    public bool UnregisterEndpoint(string name)", "    {",
          f"        var removed = client.A2aEndpointUnregister(new {t('a2a.endpoint.unregister')} {{ {h('a2a.endpoint.unregister')}, {f(t('a2a.endpoint.unregister'), 'name')} = name }}).{f(typed['a2a.endpoint.unregister'][1], 'removed')} == true;",
          "        lock (gate) endpoints.Remove(name);", "        return removed;", "    }", "",
          "    /// <summary>Routes message (a message object) through Rust. A dispatched message runs the recipient's handler; unknown_recipient",
          "    /// and history_full come back as the response status.</summary>",
          f"    public {typed['a2a.message.send'][1]} Send(object message, CancellationToken cancellationToken = default)", "    {",
          "        var fields = Fields(message);",
          "        HostHandlers table;", "        lock (gate) table = new HostHandlers(endpoints);",
          f"        return client.A2aMessageSend(new {t('a2a.message.send')} {{ {h('a2a.message.send')}, {f(t('a2a.message.send'), 'message')} = fields }}, table, cancellationToken);", "    }", "",
          "    /// <summary>Send on the thread pool.</summary>",
          f"    public Task<{typed['a2a.message.send'][1]}> SendAsync(object message, CancellationToken cancellationToken = default) =>",
          "        IshClient.OnPool(() => Send(message, cancellationToken));", "",
          "    /// <summary>Creates a message in Rust and sends it.</summary>",
          f"    public {typed['a2a.message.send'][1]} Request(string sender, string recipient, string action, object? payload, CancellationToken cancellationToken = default) =>",
          "        Send(CreateMessage(sender, recipient, action, payload), cancellationToken);", "",
          "    /// <summary>Request on the thread pool.</summary>",
          f"    public Task<{typed['a2a.message.send'][1]}> RequestAsync(string sender, string recipient, string action, object? payload, CancellationToken cancellationToken = default) =>",
          "        IshClient.OnPool(() => Request(sender, recipient, action, payload, cancellationToken));", "",
          "    /// <summary>Records and routes a message in Rust without running a handler; returns Rust's routing answer.</summary>",
          f"    public {typed['a2a.message.route'][1]} Route(object message) => client.A2aMessageRoute(new {t('a2a.message.route')} {{ {h('a2a.message.route')}, {f(t('a2a.message.route'), 'message')} = Fields(message) }});", "",
          "    private static Dictionary<string, object?> Fields(object message) =>",
          "        JsonSerializer.SerializeToElement(message, IshJson.Options).Deserialize<Dictionary<string, object?>>(IshJson.Options)",
          '            ?? throw new ArgumentException("message must be a JSON object", nameof(message));', "",
          "    /// <summary>Rust's message log statistics.</summary>",
          f"    public {typed['a2a.stats'][1]} Stats() => client.A2aStats(new {t('a2a.stats')} {{ {h('a2a.stats')} }});", "",
          "    /// <summary>Asks Rust to build a message (identity and timestamp are Rust's) and returns it for Send.</summary>",
          f"    public IReadOnlyDictionary<string, object?> CreateMessage(string sender, string recipient, string action, object? payload, string? correlationId = null) =>",
          f"        Fields(client.A2aMessageCreate(new {cr[0]} {{ {h('a2a.message.create')}, {f(cr[0], 'sender')} = sender, {f(cr[0], 'recipient')} = recipient, {f(cr[0], 'action')} = action, {f(cr[0], 'payload')} = payload, {f(cr[0], 'correlation_id')} = correlationId }}).{f(cr[1], 'message')});", "",
          "    /// <summary>Appends a message to the Rust log; false when Rust refuses it.</summary>",
          f"    public bool AppendMessage(object message) => client.A2aMessageAppend(new {t('a2a.message.append')} {{ {h('a2a.message.append')}, {f(t('a2a.message.append'), 'message')} = Fields(message) }}).{f(typed['a2a.message.append'][1], 'appended')};", "",
          "    /// <summary>The logged messages, optionally of one correlation id and at most limit of them.</summary>",
          f"    public IReadOnlyList<object?> History(string? correlationId = null, long? limit = null) =>",
          f"        client.A2aHistory(new {t('a2a.history')} {{ {h('a2a.history')}, {f(t('a2a.history'), 'correlation_id')} = correlationId, {f(t('a2a.history'), 'limit')} = limit }}).{f(typed['a2a.history'][1], 'messages')};", "",
          f"    /// <summary>Empties the Rust message log.</summary>", f"    public void Clear() => client.A2aClear(new {t('a2a.clear')} {{ {h('a2a.clear')} }});", "",
          "    /// <summary>Releases the Rust handle and drops every endpoint handler.</summary>",
          "    public void Dispose()", "    {", "        client.CloseHandle(Handle);", "        lock (gate) endpoints.Clear();", "    }", "}", ""]

    # ---- ACPServer ----
    ss = typed["acp.session_status"]
    srq, _ = typed["acp.serve_rpc"]
    L += ["/// <summary>Runs the host agent turn Rust asks for (handler '" + fixed_acp + "'). sessionId is empty when Rust names no session.</summary>",
          "public delegate string ACPAgentRunner(string prompt, string sessionId, CancellationToken cancellationToken);", "",
          "/// <summary>Serves ACP JSON-RPC. Rust plans every message and completes prompt turns; the runner (SetRunner) is called only",
          "/// when Rust asks for an agent turn.</summary>",
          "public sealed class ACPServer : IDisposable", "{", "    private readonly IshClient client;", "    private readonly object gate = new();", "    private readonly Dictionary<string, HostHandler> handlers = new();", "",
          "    /// <summary>Creates the Rust ACP manager.</summary>",
          "    public ACPServer(IshClient client)", "    {",
          "        this.client = client ?? throw new ArgumentNullException(nameof(client));",
          f"        Handle = client.AcpCreate(new {typed['acp.create'][0]}()).{f(typed['acp.create'][1], 'handle')};", "    }", "",
          "    /// <summary>The Rust acp handle id.</summary>", "    public string Handle { get; }", "",
          "    /// <summary>Serves the agent turns Rust asks for with runner.</summary>",
          "    public void SetRunner(ACPAgentRunner runner)", "    {", "        ArgumentNullException.ThrowIfNull(runner);",
          "        SetRunner((prompt, session, token) => ValueTask.FromResult(runner(prompt, session, token)));", "    }", "",
          "    /// <summary>SetRunner with an asynchronous runner; the native callback waits for it and the runner gets the call's CancellationToken.</summary>",
          "    public void SetRunner(Func<string, string, CancellationToken, ValueTask<string>> runner)", "    {", "        ArgumentNullException.ThrowIfNull(runner);",
          f'        lock (gate) handlers["{fixed_acp}"] = (args, token) => runner(args.TryGetProperty("prompt", out var prompt) && prompt.ValueKind == JsonValueKind.String ? prompt.GetString()! : "", '
          'args.TryGetProperty("session_id", out var session) && session.ValueKind == JsonValueKind.String ? session.GetString()! : "", token).AsTask().GetAwaiter().GetResult();',
          "    }", "",
          "    /// <summary>Handles one ACP JSON-RPC request line and returns Rust's JSON-RPC response (null when Rust sends none).</summary>",
          "    public JsonElement? HandleRPC(string request, CancellationToken cancellationToken = default)", "    {",
          "        HostHandlers table;", "        lock (gate) table = new HostHandlers(handlers);",
          f"        return client.AcpServeRpc(new {srq} {{ {f(srq, 'handle')} = Handle, {f(srq, 'request')} = request }}, table, cancellationToken).{f(typed['acp.serve_rpc'][1], 'response')} is JsonElement {{ ValueKind: JsonValueKind.Object }} response ? response : null;", "    }", "",
          "    /// <summary>HandleRPC on the thread pool.</summary>",
          "    public Task<JsonElement?> HandleRPCAsync(string request, CancellationToken cancellationToken = default) =>",
          "        IshClient.OnPool(() => HandleRPC(request, cancellationToken));", "",
          "    /// <summary>Returns the status of a session, or null when Rust does not know it.</summary>",
          f"    public string? SessionStatus(string sessionId) => client.AcpSessionStatus(new {ss[0]} {{ {f(ss[0], 'handle')} = Handle, {f(ss[0], 'session_id')} = sessionId }}).{f(ss[1], 'status')};", "",
          "    /// <summary>Releases the Rust handle.</summary>", "    public void Dispose() => client.CloseHandle(Handle);", "}", ""]
    return "\n".join(L)


def stdio_cs(spec, typed, f, mcp):
    """McpServer.ServeStdio over Rust's mcp.server.serve_stdio: the host only reads and writes bytes."""
    read, write = spec.host_ops["mcp.server.serve_stdio"]["reserved"]
    srq, srs = typed["mcp.server.serve_stdio"]
    sets = ", ".join([f"{f(srq, fld)} = {fld}.ToArray()" for _, fld, _ in mcp["kinds"]]
                     + [f"{f(srq, 'instructions')} = instructions", f"{f(srq, 'server_name')} = name", f"{f(srq, 'server_version')} = version", f"{f(srq, 'catalog_page_size')} = catalogPageSize"])
    return ["    /// <summary>Serves one JSON-RPC message per line from input, writing each response as one line to output, until input",
            "    /// ends (Rust's mcp.server.serve_stdio: framing, line limit and error responses are Rust's). A null stream is the",
            "    /// process's standard input or output, read and written by Rust. Returns the number of messages handled; cancelling",
            "    /// the token cancels the loop in Rust.</summary>",
            "    public long ServeStdio(Stream? input = null, Stream? output = null, CancellationToken cancellationToken = default) =>",
            "        Serve(input is null ? null : StreamReader(input), output is null ? null : StreamWriter(output), cancellationToken);", "",
            "    /// <summary>ServeStdio over text streams (UTF-8 on the wire).</summary>",
            "    public long ServeStdio(TextReader input, TextWriter output, CancellationToken cancellationToken = default) =>",
            "        Serve(TextReaderHandler(input), TextWriterHandler(output), cancellationToken);", "",
            "    /// <summary>ServeStdio on the thread pool.</summary>",
            "    public Task<long> ServeStdioAsync(Stream? input = null, Stream? output = null, CancellationToken cancellationToken = default) =>",
            "        IshClient.OnPool(() => ServeStdio(input, output, cancellationToken));", "",
            "    /// <summary>ServeStdio over text streams on the thread pool.</summary>",
            "    public Task<long> ServeStdioAsync(TextReader input, TextWriter output, CancellationToken cancellationToken = default) =>",
            "        IshClient.OnPool(() => ServeStdio(input, output, cancellationToken));", "",
            "    private long Serve(HostHandler? read, HostHandler? write, CancellationToken cancellationToken)", "    {",
            f"        {srq} req;", "        HostHandlers table;", "        lock (gate)", "        {",
            f"            req = new {srq} {{ {sets} }};", "            table = new HostHandlers(handlers);", "        }",
            f'        if (read is not null) table.Add("{read}", read);', f'        if (write is not null) table.Add("{write}", write);',
            f"        return client.McpServerServeStdio(req, table, cancellationToken).{f(srs, 'messages')};", "    }", "",
            "    private static HostHandler StreamReader(Stream input) => (args, token) =>",
            "    {",
            '        var buffer = new byte[args.GetProperty("max_bytes").GetInt32()];',
            "        return Convert.ToBase64String(buffer, 0, input.ReadAsync(buffer.AsMemory(), token).AsTask().GetAwaiter().GetResult());",
            "    };", "",
            "    private static HostHandler StreamWriter(Stream output) => (args, token) =>",
            "    {",
            '        output.Write(System.Text.Encoding.UTF8.GetBytes(args.GetProperty("data").GetString() ?? ""));',
            "        output.Flush();", "        return null;", "    };", "",
            "    private static HostHandler TextReaderHandler(TextReader input)", "    {",
            "        var encoder = new System.Text.UTF8Encoding(false).GetEncoder();",
            "        return (args, token) =>", "        {",
            '            var chars = new char[args.GetProperty("max_bytes").GetInt32() / 4 + 1];',
            "            var count = input.ReadAsync(chars.AsMemory(), token).AsTask().GetAwaiter().GetResult();",
            "            var bytes = new byte[encoder.GetByteCount(chars, 0, count, count == 0)];",
            "            encoder.GetBytes(chars, 0, count, bytes, 0, count == 0);",
            "            return count == 0 ? \"\" : Convert.ToBase64String(bytes);", "        };", "    }", "",
            "    private static HostHandler TextWriterHandler(TextWriter output) => (args, token) =>",
            "    {",
            '        output.Write(args.GetProperty("data").GetString());', "        output.Flush();", "        return null;", "    };"]
