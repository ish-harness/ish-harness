using System.Text.Json;
// Port of the http_server_socket section of sdks/conformance/rust/src/main.rs (line 8000 to the end).
using System.Diagnostics;
using System.Net.Sockets;
using System.Text;
using System.Text.Json.Nodes;
using Ish.Harness.Errors;
using Ish.Harness.Types;

namespace Ish.Harness.Conformance;

// ---- http_server_socket: the agent HTTP server over a real socket ----

/// <summary>The adapter of the socket case: run echoes the prompt ("approve" asks for approval without a
/// snapshot, "fail" fails, "slow" waits for its cancellation), and the stream producer yields one
/// item then fails. Every `__ish_cancel` request id is recorded.</summary>
internal sealed class SocketHost
{
    public readonly object Gate = new();
    public SortedSet<string> Cancelled = new(StringComparer.Ordinal);
    public Dictionary<string, uint> Pulls = new();
}

internal static partial class Runner
{
    private static readonly Lazy<SocketHost> SocketHostInstance = new(() => new SocketHost());

    public static SocketHost SocketHost() => SocketHostInstance.Value;

    /// <summary>The host handlers of the socket case: `run` echoes (a client that leaves cancels the running handler's token,
    /// which `slow` records), `stream` starts a producer that yields one item and then fails.</summary>
    public static SortedDictionary<string, ToolHandler> SocketHandlers()
    {
        var handlers = new SortedDictionary<string, ToolHandler>(StringComparer.Ordinal);
        handlers["run"] = ToolHandler.Blocking((_name, argsElement, cancel) =>
        {
            var args = Js.FromEl(argsElement);
            var host = SocketHost();
            switch (Js.Str(Js.At(args, "prompt")) ?? "")
            {
                case "approve":
                    return Js.El(
                        Js.Obj(("approval_required", Js.Obj(("reason", "needs review"), ("action", Js.Obj(("tool", "t")))))));
                case "fail":
                    throw new IshException("run failed", null, new Dictionary<string, JsonElement>(), null);
                case "slow":
                    {
                        var deadline = Stopwatch.StartNew();
                        while (deadline.Elapsed < TimeSpan.FromSeconds(10) && !cancel.IsCancelled())
                        {
                            Thread.Sleep(TimeSpan.FromMilliseconds(5));
                        }
                        if (cancel.IsCancelled())
                        {
                            lock (host.Gate) host.Cancelled.Add(Js.Str(Js.At(args, "request_id")) ?? "");
                        }
                        throw new IshException("cancelled", null, new Dictionary<string, JsonElement>(), null);
                    }
                case var prompt:
                    return Js.El(Js.Obj(("echo", prompt)));
            }
        });
        handlers["stream"] = Host.ToolHandlerOf((_name, args) =>
        {
            var host = SocketHost();
            lock (host.Gate) host.Pulls[Js.Str(Js.At(args, "request_id")) ?? ""] = 0;
            return null;
        });
        handlers["stream_next"] = Host.ToolHandlerOf((_name, args) =>
        {
            var host = SocketHost();
            lock (host.Gate)
            {
                var key = Js.Str(Js.At(args, "request_id")) ?? "";
                var count = host.Pulls.TryGetValue(key, out var existing) ? existing : 0u;
                count += 1;
                host.Pulls[key] = count;
                if (count == 1)
                {
                    return Js.Obj(("events", Js.Arr(Js.Obj(("n", 1)))), ("done", false));
                }
                throw new IshException("producer failed", null, new Dictionary<string, JsonElement>(), null);
            }
        });
        handlers["stream_close"] = Host.ToolHandlerOf((_name, args) =>
        {
            var host = SocketHost();
            lock (host.Gate) host.Pulls.Remove(Js.Str(Js.At(args, "request_id")) ?? "");
            return null;
        });
        return handlers;
    }

    /// <summary>An SDK call of a `Result&lt;_, InvokeError&gt;` function: its `ish_harness::Error` becomes the InvokeError (`?` / `map_err(InvokeError::from)`).</summary>
    private static T SocketSdk<T>(Func<T> call)
    {
        try
        {
            return call();
        }
        catch (IshException error)
        {
            throw InvokeError.From(error);
        }
    }

    /// <summary>The HttpServer class over the socket case's host tools (the ones `handlers` names); `options` set its members.</summary>
    public static HttpServer OpenSocketServer(string[] handlers, JsonNode? options)
    {
        var tools = SocketHandlers()
            .Where(entry => handlers.Contains(entry.Key))
            .Select(entry => AgentRun.ToolOf(new HostTool { Descriptor = Js.Obj(("name", entry.Key)), Handler = entry.Value }))
            .ToList();
        // The server's handle is made by its constructor (handles are created eagerly), so the options go to the constructor.
        var constructor = typeof(HttpServer).GetConstructors().Single();
        var members = options as JsonObject;
        var arguments = constructor.GetParameters().Select(parameter =>
        {
            if (parameter.Name == "tools") return (object?)tools;
            var key = members?.Select(entry => entry.Key).FirstOrDefault(name => AgentRun.Pascal(name).Equals(parameter.Name, StringComparison.OrdinalIgnoreCase));
            var value = key is null ? null : members![key];
            return value is null ? null : AgentRun.Read(value, Nullable.GetUnderlyingType(parameter.ParameterType) ?? parameter.ParameterType);
        }).ToArray();
        var server = SocketSdk(() =>
        {
            try { return (HttpServer)constructor.Invoke(arguments); }
            catch (System.Reflection.TargetInvocationException error) when (error.InnerException is IshException inner) { throw inner; }
        });
        return server;
    }

    /// <summary>The case's raw requests are strings of code points below 256, one byte each.</summary>
    public static byte[] Latin1(string text) => text.EnumerateRunes().Select(r => (byte)(uint)r.Value).ToArray();

    /// <summary>Send raw bytes and read until the server closes the connection (5 s at most).</summary>
    /// <summary>A string, or a list of strings put together (so that one can name an earlier answer).</summary>
    public static string Joined(JsonNode? value) =>
        value is JsonArray parts ? string.Concat(parts.Select(part => Js.Str(part) ?? "")) : Js.Str(value) ?? "";

    public static string SocketExchange(ulong port, byte[] raw)
    {
        using var socket = new TcpClient();
        socket.Connect("127.0.0.1", (ushort)port);
        socket.ReceiveTimeout = (int)TimeSpan.FromSeconds(5).TotalMilliseconds;
        var stream = socket.GetStream();
        stream.Write(raw, 0, raw.Length);
        var output = new MemoryStream();
        var buffer = new byte[8192];
        try
        {
            while (true)
            {
                var read = stream.Read(buffer, 0, buffer.Length);
                if (read == 0) break;
                output.Write(buffer, 0, read);
            }
        }
        catch (IOException)
        {
        }
        catch (SocketException)
        {
        }
        return Encoding.UTF8.GetString(output.ToArray());
    }

    /// <summary>`held_connections`: that many connections opened and kept idle (sending nothing) while the requests are sent, then closed; 200 ms
    /// after they open, so the server has accepted them.</summary>
    public static List<TcpClient> HeldConnections(ulong port, JsonNode? count)
    {
        var held = new List<TcpClient>();
        var wanted = count is JsonValue value && value.TryGetValue<long>(out var n) ? n : 0;
        for (long i = 0; i < wanted; i++)
        {
            var connection = new TcpClient();
            connection.Connect("127.0.0.1", (ushort)port);
            held.Add(connection);
        }
        if (held.Count > 0) Thread.Sleep(TimeSpan.FromMilliseconds(200));
        return held;
    }

    /// <summary>`refused_options`: an HttpServer opened with these options must be refused; Rust's error code and message.</summary>
    private static JsonNode? RefusedServer(JsonNode? spec)
    {
        var options = Js.At(spec, "refused_options");
        if (options is null) return null;
        try
        {
            using var server = OpenSocketServer(Js.At(spec, "handlers") is JsonArray given ? given.Select(Js.Str).Select(name => name ?? "").ToArray() : new[] { "run", "stream", "stream_next", "stream_close" }, Js.Clone(options));
        }
        catch (InvokeError error)
        {
            return Js.Obj(("code", error.Code), ("error", error.Message));
        }
        return Js.Obj(("code", null), ("error", null));
    }

    public static JsonNode? HttpServerSocketResults(JsonNode? @case)
    {
        var results = HttpServerSocketCore(@case);
        if (RefusedServer(Js.At(@case, "socket")) is { } refused) results["refused"] = refused;
        return results;
    }

    private static JsonObject HttpServerSocketCore(JsonNode? @case)
    {
        var spec = Js.At(@case, "socket");
        var defaults = Host.Invoke("server.validate_bind", Js.Obj());
        using var server = OpenSocketServer(Js.At(spec, "handlers") is JsonArray given ? given.Select(Js.Str).Select(name => name ?? "").ToArray() : new[] { "run", "stream", "stream_next", "stream_close" }, Js.Clone(Js.At(spec, "options")));
        JsonNode? handle = JsonValue.Create(SocketSdk(() => server.Handle()));
        var before = Host.Invoke("http_server.address", Js.Obj(("handle", handle)));
        var started = Host.Invoke("http_server.start", Js.Obj(("handle", handle)));
        var port = Js.U64(Js.At(started, "port")) ?? 0UL;
        var held = HeldConnections(port, Js.At(spec, "held_connections"));
        var exchanges = new JsonObject();
        // serde_json's Map iterates its keys in order (BTreeMap).
        foreach (var (name, rawText) in (Js.AsObject(Js.At(spec, "requests"))?.ToList() ?? new())
                     .OrderBy(p => p.Key, StringComparer.Ordinal))
        {
            var raw = Latin1(Js.Str(rawText) ?? "");
            exchanges[name] = JsonValue.Create(SocketExchange(port, raw));
        }
        foreach (var connection in held) connection.Dispose();
        // A client that leaves: its running handler is cancelled (__ish_cancel with its request id).
        int beforeCancel;
        lock (SocketHost().Gate) beforeCancel = SocketHost().Cancelled.Count;
        // Its handler never answers; an answer within 200 ms is a refusal, as while the server still counts the held connections: 5 s at most.
        var admittedBy = Stopwatch.StartNew();
        for (var silent = false; !silent && admittedBy.Elapsed < TimeSpan.FromSeconds(5);)
        {
            var raw = Latin1(Js.Str(Js.At(spec, "disconnect")) ?? "");
            using var socket = new TcpClient();
            socket.Connect("127.0.0.1", (ushort)port);
            socket.ReceiveTimeout = 200;
            try
            {
                socket.GetStream().Write(raw, 0, raw.Length);
                socket.GetStream().ReadByte();
            }
            catch (IOException error)
            {
                silent = error.InnerException is SocketException { SocketErrorCode: SocketError.TimedOut or SocketError.WouldBlock };
            }
        }
        var deadline = Stopwatch.StartNew();
        while (true)
        {
            int count;
            lock (SocketHost().Gate) count = SocketHost().Cancelled.Count;
            if (!(count == beforeCancel && deadline.Elapsed < TimeSpan.FromSeconds(5))) break;
            Thread.Sleep(TimeSpan.FromMilliseconds(10));
        }
        bool disconnectCancelled;
        lock (SocketHost().Gate) disconnectCancelled = SocketHost().Cancelled.Count > beforeCancel;
        var stopped = Host.Invoke("http_server.stop", Js.Obj(("handle", handle)));
        var stoppedAgain = Host.Invoke("http_server.stop", Js.Obj(("handle", handle)));
        return Js.Obj(
            ("default_host", Js.At(defaults, "host")),
            ("default_port", Js.At(defaults, "port")),
            ("default_max_body_bytes", Js.At(defaults, "max_body_bytes")),
            ("listening_before_start", Js.At(before, "listening")),
            ("started_host", Js.At(started, "host")),
            ("started_listening", Js.At(started, "listening")),
            ("exchanges", exchanges),
            ("client_disconnect_cancelled", disconnectCancelled),
            ("stopped", Js.At(stopped, "stopped")),
            ("stopped_again", Js.At(stoppedAgain, "stopped")));
    }
}
