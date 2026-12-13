using System.Text.Json;

namespace Ish.Harness.Tests;

public static class SmokeTests
{
    [Test]
    public static void LoadsLibraryAndChecksAbiMajor()
    {
        using var client = new IshClient();
        Check.Equal(Native.NativeLib.AbiMajor, client.AbiVersion >> 16, "ABI major");
        Check.Throws<DllNotFoundException>(() => new Native.NativeLib("/nonexistent/libish_core.dylib").Dispose(), "missing library");
    }

    [Test]
    public static void TypedHandleRoundTrip()
    {
        using var client = new IshClient();
        var handle = client.ContextCreateHandle();
        Check.That(handle.Id.Length > 0, "context.create returned no handle id");
        handle.Set(new ContextSetRequest { Key = "k", Value = new Dictionary<string, object?> { ["a"] = 1 } });
        var entry = handle.Get(new ContextGetRequest { Key = "k" }).Entry;
        Check.That(entry is not null && ((JsonElement)entry.Value!).GetProperty("a").GetInt32() == 1, "typed handle get did not return the stored value");
        handle.Dispose();
        handle.Dispose(); // idempotent: Rust is asked once
        var error = Check.Throws<IshException>(() => client.ContextGet(new ContextGetRequest { Handle = handle.Id, Key = "k" }), "closed handle");
        Check.That(error.Message.Length > 0, "closed handle error has no message");
    }

    [Test]
    public static void FacadeOwnsAndReleasesItsHandle()
    {
        using var client = new IshClient();
        string id;
        using (var persistence = new PersistenceStore(client))
        using (var context = new ContextStore(client, new ContextCreateRequest { Namespace = "tenant" }, persistence))
        {
            id = context.Handle;
            Check.Equal(1L, context.Set(new ContextSetRequest { Key = "k", Value = "v" }), "first revision");
            Check.That(context.Has(new ContextHasRequest { Key = "k" }), "facade filled the handle member");
        }
        Check.Throws<IshException>(() => client.ContextList(new ContextListRequest { Handle = id }), "disposed facade handle");
    }

    [Test]
    public static void ErrorEnvelopeBecomesIshException()
    {
        using var client = new IshClient();
        var error = Check.Throws<IshException>(() => client.Invoke("no.such.operation"), "unknown operation");
        Check.That(error.Message.Length > 0 && error.ResponseJson is not null, "error has no message or envelope");
        Check.That(Check.Json(error.ResponseJson!).GetProperty("ok").ValueKind == JsonValueKind.False, "ResponseJson is not the error envelope");
        Check.That(error is InvalidArgumentException && error.Code == "invalid_argument", $"an unknown operation is Rust's invalid_argument: {error.Code}");
        // A coded failure: Rust refuses a delegation deeper than its limit and says so in `code` and `details`.
        var refused = Check.Throws<IshException>(() => client.Invoke(Ops.AgentRun, new
        {
            user_prompt = "x", model = new { provider = "openai_chat", name = "m", base_url = "http://127.0.0.1:9", api_key = "k" },
            delegation = new { chain = new[] { "a", "b" }, depth = 9, max_depth = 1 },
        }), "refused delegation");
        Check.That(refused.Code is not null && refused.Details is not null, $"coded failure lost its code or details: {refused.ResponseJson}");
    }

    [Test]
    public static void EveryOperationIsTyped()
    {
        using var client = new IshClient();
        var catalog = client.AbiSchema();
        Check.That(catalog.Operations is not null, "abi.schema returned no operation list");
        var published = catalog.Operations!.Count;
        // Rust-internal operations have no public method and are excluded from Registry (operation_exposure.json).
        var dir = AppContext.BaseDirectory;
        while (dir is not null && !File.Exists(Path.Combine(dir, "sdks", "conformance", "operation_exposure.json"))) dir = Path.GetDirectoryName(dir);
        Check.That(dir is not null, "sdks/conformance/operation_exposure.json not found above the test binary");
        var internalOps = Check.Json(File.ReadAllText(Path.Combine(dir!, "sdks", "conformance", "operation_exposure.json"))).GetProperty("rust_internal")
            .EnumerateObject().Select(entry => entry.Name).ToHashSet();
        var exposedCount = Ops.All.Count - internalOps.Count;
        Check.Equal(exposedCount, Registry.RequestTypes.Count, "request registry size");
        Check.Equal(exposedCount, Registry.ResponseTypes.Count, "response registry size");
        Check.That(published > 0 && published <= Ops.All.Count, $"library publishes {published} operations, the SDK was generated for {Ops.All.Count}");
        // The operations dispatched through ish_ffi_call_with_handlers take the host handler table (Host.g.cs).
        var hostOps = new[] { Ops.McpServerHandle, Ops.McpServerServeStdio, Ops.A2aMessageSend, Ops.AcpServeRpc, Ops.DataPolicyEngineCheck, Ops.DataPolicyEngineSanitize, Ops.DataPolicyEngineUnmask };
        foreach (var op in Ops.All)
        {
            if (internalOps.Contains(op))
            {
                Check.That(!Registry.RequestTypes.ContainsKey(op), $"{op} is rust_internal but is in RequestTypes");
                Check.That(!Registry.ResponseTypes.ContainsKey(op), $"{op} is rust_internal but is in ResponseTypes");
                Check.That(typeof(IshClient).GetMethods().All(m => m.Name != Pascal(op)), $"{op} is rust_internal but has a public method");
                continue;
            }
            Type[] parameters = hostOps.Contains(op) ? [Registry.RequestTypes[op], typeof(HostHandlers), typeof(CancellationToken)] : [Registry.RequestTypes[op]];
            Check.That(typeof(IshClient).GetMethod(Pascal(op), parameters) is not null, $"no typed method for {op}");
        }
    }

    internal static string Pascal(string name) =>
        string.Concat(name.Split(['.', '_', '-', ' '], StringSplitOptions.RemoveEmptyEntries).Select(part => char.ToUpperInvariant(part[0]) + part[1..]));

    [Test]
    public static void UnsetOptionalsAreNeverSent()
    {
        var json = JsonSerializer.Serialize(new PersistenceCreateRequest { Mode = PersistenceCreateRequestMode.Memory }, IshJson.Options);
        Check.Equal("""{"mode":"Memory"}""", json, "request with one optional set");
        Check.Equal("{}", JsonSerializer.Serialize(new PersistenceCreateRequest(), IshJson.Options), "request with nothing set");
        // A required member is always sent, and an unset required enum is refused instead of sending a wrong member.
        Check.Throws<JsonException>(() => JsonSerializer.Serialize(new PersistenceSnapshotFinishResumeRequest { SnapshotId = "s", ClaimToken = "t" }, IshJson.Options), "unset required enum");
    }

    [Test]
    public static void ClosedSchemasRejectUnknownMembersAndOpenOnesKeepThem()
    {
        Check.Throws<JsonException>(() => JsonSerializer.Deserialize<ContextGetRequest>("""{"handle":"h","key":"k","nope":1}""", IshJson.Options), "closed request");
        var open = JsonSerializer.Deserialize<A2aClearResponse>("""{"cleared":true,"later":"field"}""", IshJson.Options)!;
        Check.That(open.Cleared && open.Extra is not null && open.Extra.ContainsKey("later"), "open response lost an unnamed member");
    }

    [Test]
    public static void AsyncVariantsRunOnTheThreadPool()
    {
        using var client = new IshClient();
        var generated = client.IdGenerateAsync(new IdGenerateRequest()).GetAwaiter().GetResult();
        Check.That(JsonSerializer.Serialize(generated, IshJson.Options).Length > 2, "id.generate returned nothing");
        var raw = client.InvokeAsync(Ops.IdGenerate).GetAwaiter().GetResult();
        Check.Equal(JsonValueKind.Object, raw.ValueKind, "InvokeAsync data");
    }

    [Test]
    public static void DisposedClientRefusesCalls()
    {
        var client = new IshClient();
        client.Dispose();
        Check.Throws<ObjectDisposedException>(() => client.Invoke(Ops.IdGenerate), "call after dispose");
    }
}
