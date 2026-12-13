// Shim.Handles.cs is TEST-HARNESS GLUE, not SDK code (see Shim.cs). The runner was written against typed handle wrappers;
// the SDK exposes a Rust handle as its id and the IshClient operation methods. RawHandle is that id plus the client:
// Call(member, req) runs the client's `<prefix><member>` operation with the request's Handle set to the id, where
// <prefix> is the creator operation's leading words (McpTransportStartHttp -> McpTransport + CallTool).

using System.Reflection;
using System.Text.RegularExpressions;
using Ish.Harness;

namespace Ish.Conformance.Glue;

public sealed class RawHandle : IDisposable
{
    private readonly Ish.Harness.IshClient _client;
    private readonly string _creator;
    private int _disposed;

    private RawHandle(Ish.Harness.IshClient client, string creator, string id) => (_client, _creator, Id) = (client, creator, id);

    /// <summary>The Rust handle id.</summary>
    public string Id { get; }

    /// <summary>Runs the creator operation (e.g. "EventsCreate") and keeps the handle of its response.</summary>
    public static RawHandle Open(Ish.Harness.IshClient client, string creator, object? request = null)
    {
        var method = Single(creator);
        object response;
        try { response = method.Invoke(client, [request ?? Activator.CreateInstance(method.GetParameters()[0].ParameterType)])!; }
        catch (TargetInvocationException error) when (error.InnerException is not null)
        {
            System.Runtime.ExceptionServices.ExceptionDispatchInfo.Capture(error.InnerException).Throw();
            throw;
        }
        var id = (string)response.GetType().GetProperty("Handle")!.GetValue(response)!;
        return new RawHandle(client, creator, id);
    }

    /// <summary>The client's `<prefix><member>` operation with this handle (a null request is an empty one).</summary>
    public dynamic Call(string member, object? request = null)
    {
        var words = Regex.Matches(_creator, "[A-Z][a-z0-9]*").Select(m => m.Value).ToArray();
        for (var n = words.Length - 1; n > 0; n--)
        {
            var name = string.Concat(words.Take(n)) + member;
            if (typeof(Ish.Harness.IshClient).GetMethods().Any(m => m.Name == name))
            {
                var method = Single(name);
                var type = method.GetParameters()[0].ParameterType;
                var req = request ?? Activator.CreateInstance(type)!;
                var clone = (object)type.GetMethod("<Clone>$")!.Invoke(req, null)!;
                var handle = type.GetProperty("Handle")!;
                handle.SetValue(clone, handle.PropertyType == typeof(string) ? Id : (object?)Id);
                try { return method.Invoke(_client, [clone])!; }
                catch (TargetInvocationException error) when (error.InnerException is not null)
                {
                    System.Runtime.ExceptionServices.ExceptionDispatchInfo.Capture(error.InnerException).Throw();
                    throw;
                }
            }
        }
        throw new MissingMethodException($"no Ish.Harness.IshClient operation for {_creator} / {member}");
    }

    private static MethodInfo Single(string name) =>
        typeof(Ish.Harness.IshClient).GetMethods().Single(m => m.Name == name && m.GetParameters().Length == 1);

    public void Dispose()
    {
        if (Interlocked.Exchange(ref _disposed, 1) == 0) _client.HandleClose(new HandleCloseRequest { Handle = Id });
    }
}
