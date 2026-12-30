// The case kinds of the 0.2.0 simple API: each runs its scenario through the SDK's public classes (no request objects, no client).
using System.Reflection;
using System.Text.Json.Nodes;
using Ish.Harness;
using Ish.Harness.Errors;
using Ish.Harness.Types;

namespace Ish.Harness.Conformance;

internal static class NewKinds
{
    private static string StorageDir() => Environment.GetEnvironmentVariable("ISH_CONFORMANCE_STORAGE_DIR") is { Length: > 0 } dir ? dir : Directory.CreateTempSubdirectory("ish-conformance-").FullName;

    private static string ErrorType(IshException error) => error.GetType().Name.EndsWith("Error", StringComparison.Ordinal) ? error.GetType().Name[..^5] : error.GetType().Name;

    private static JsonNode? Payload(string? text) => text is null ? null : JsonNode.Parse(text);

    /// <summary>The case kinds of this file and the key of their result object.</summary>
    public static JsonNode? Run(string kind, JsonNode? testCase) => kind switch
    {
        "no_client" => NoClient(testCase),
        "facade_required_positional" => RequiredPositional(),
        "facade_bare_result" => BareResult(),
        "mailbox_path" => MailboxPath(),
        "store_warnings" => StoreWarnings(),
        "public_surface" => PublicSurface.Run(testCase),
        "public_runs" => PublicRuns.Run(testCase),
        "side_effect_idempotency" => SideEffectIdempotency(),
        "workflow_run_graph" => WorkflowRunGraph(),
        "first_use_error" => FirstUseError(),
        "filled_members" => FilledMembers(),
        _ => Definition.Run(kind, testCase),
    };

    public static string? ResultKey(string kind) => kind switch
    {
        "no_client" => "no_client_results",
        "facade_required_positional" => "facade_required_positional_results",
        "facade_bare_result" => "facade_bare_result_results",
        "mailbox_path" => "mailbox_path_results",
        "store_warnings" => "store_warnings_results",
        "public_surface" => "public_surface_results",
        "public_runs" => "public_runs_results",
        "side_effect_idempotency" => "side_effect_idempotency_results",
        "workflow_run_graph" => "workflow_run_graph_results",
        "first_use_error" => "first_use_error_results",
        "filled_members" => "filled_members_results",
        _ => null,
    };

    /// <summary>"A filled member is never shown": every case of filled_members.json (the only input; nothing per type here). The sample is decoded as the
    /// type through the SDK's codec (the wire path, which does carry the member), then every printed or serialised form a caller makes (ToString,
    /// default System.Text.Json options) and every member listing is produced; none may hold a sentinel and no member listing may
    /// name a filled key.</summary>
    private static JsonNode FilledMembers()
    {
        var path = Environment.GetEnvironmentVariable("ISH_CONFORMANCE_FILLED_MEMBERS") ?? throw new InvalidOperationException("ISH_CONFORMANCE_FILLED_MEMBERS names the filled_members.json data file");
        var cases = JsonNode.Parse(File.ReadAllText(path))!["cases"]!.AsArray();
        var failures = new JsonArray();
        foreach (var entry in cases)
        {
            var name = entry!["type"]!.GetValue<string>();
            var type = typeof(A2aCreateResponse).Assembly.GetType($"Ish.Harness.Types.{name}") ?? throw new InvalidOperationException($"no type {name}");
            var decoded = System.Text.Json.JsonSerializer.Deserialize(entry["sample"]!.ToJsonString(), type, Codec.Options)!;
            var forms = new Dictionary<string, string>
            {
                ["ToString()"] = decoded.ToString() ?? "",
                ["JsonSerializer.Serialize"] = System.Text.Json.JsonSerializer.Serialize(decoded, type),
            };
            const BindingFlags all = BindingFlags.Public | BindingFlags.NonPublic | BindingFlags.Instance;
            var listed = new Dictionary<string, List<string>>
            {
                ["public members"] = type.GetMembers(BindingFlags.Public | BindingFlags.Instance).Select(m => m.Name).ToList(),
                ["json names"] = type.GetProperties(all).Select(p => p.GetCustomAttribute<System.Text.Json.Serialization.JsonPropertyNameAttribute>()?.Name ?? p.Name)
                    .Where(n => type.GetProperties(all).Any(p => (p.GetCustomAttribute<System.Text.Json.Serialization.JsonPropertyNameAttribute>()?.Name ?? p.Name) == n && p.GetMethod?.IsPublic == true)).ToList(),
            };
            var filled = entry["filled"]!.AsArray();
            for (var index = 0; index < filled.Count; index++)
            {
                var key = filled[index]!.GetValue<string>();
                var sentinel = entry["sentinels"]![index]!.GetValue<string>();
                foreach (var (form, text) in forms)
                    if (text.Contains(sentinel, StringComparison.Ordinal) || text.Contains($"\"{key}\"", StringComparison.Ordinal)) failures.Add($"{name}.{key} is shown in {form}");
                foreach (var (form, members) in listed)
                    if (members.Contains(key) || members.Contains(string.Concat(key.Split('_').Select(p => char.ToUpperInvariant(p[0]) + p[1..])))) failures.Add($"{name}.{key} is shown in {form}");
            }
        }
        return new JsonObject { ["cases_run"] = cases.Count, ["failures"] = failures };
    }

    private static JsonNode NoClient(JsonNode? testCase)
    {
        var traceparent = Js.Str(Js.At(testCase, "traceparent")) ?? "";
        var parsed = Trace.Parse(traceparent).Traceparent!;
        var formatted = Trace.Format(new TraceParentFields { TraceId = parsed.TraceId, ParentId = parsed.ParentId, TraceFlags = parsed.TraceFlags });
        var sanitized = Security.Sanitize("mail me at ann@example.com", maskPii: true);
        var exported = typeof(Agent).Assembly.GetExportedTypes().Select(type => type.Name)
            .Where(name => name is "IshClient" or "ClientOptions" or "Client").OrderBy(name => name, StringComparer.Ordinal).ToList();
        var closedCode = typeof(Agent).Assembly.GetExportedTypes().Any(type => type.Name.StartsWith("ClientClosed", StringComparison.Ordinal));
        return Js.Obj(
            ("trace_id", parsed.TraceId), ("parent_id", parsed.ParentId),
            ("formatted_equals_input", formatted == traceparent),
            ("email_masked", !sanitized.Contains("ann@example.com", StringComparison.Ordinal)),
            ("client_names_exported", Js.ArrOf(exported.Select(name => (object?)name))),
            ("client_closed_in_error_codes", closedCode));
    }

    private static JsonNode RequiredPositional()
    {
        using var sandbox = new Sandbox(rootDir: StorageDir());
        sandbox.WriteFile("notes.txt", "hello");
        var read = sandbox.ReadFile("notes.txt");
        using var objects = new ObjectTable();
        var reference = objects.Store("large tool output");
        using var masker = new SecretMasker();
        masker.Register("sk-live-123");
        // Each of these is a temporary: released as soon as the call is made.
        using (var mailbox = new Mailbox())
        {
            mailbox.Send("jobs", new { id = 1 });
        }
        JsonNode? check;
        using (var policy = new DataPolicy())
        {
            check = Host.ToJson(policy.Check("fetch_page", "send_email"));
        }
        var stored = objects.Text(reference);
        var mask = masker.Mask("key is sk-live-123");
        return Js.Obj(
            ("write_file_ok", true), ("read_file", read), ("stored_text_round_trips", stored == "large tool output"),
            ("mask_hides_secret", !mask.Contains("sk-live-123", StringComparison.Ordinal)), ("mailbox_send_ok", true), ("data_policy_check", check));
    }

    private static string TypeName(object? value) => value switch { null => "none", string => "string", bool => "boolean", _ => value.GetType().Name };

    private static JsonNode BareResult()
    {
        using var sandbox = new Sandbox(rootDir: StorageDir());
        using var masker = new SecretMasker();
        using var mailbox = new Mailbox();
        using var blobs = new BlobTable();
        sandbox.WriteFile("notes.txt", "hello");
        var read = sandbox.ReadFile("notes.txt");
        var mask = masker.Mask("abc");
        var popped = mailbox.Pop();
        var blob = Host.ToJson(blobs.Store("report body")) as JsonObject;
        var members = blob?.Where(p => p.Value is not null).Select(p => p.Key).OrderBy(k => k, StringComparer.Ordinal).ToList() ?? new List<string>();
        return Js.Obj(("read_file", TypeName(read)), ("mask", TypeName(mask)), ("mailbox_pop_empty", TypeName(popped)), ("blob_store_members", Js.ArrOf(members.Select(m => (object?)m))));
    }

    /// <summary>`store_warnings`: the codes Warnings() answers on each class that opens a store file, for a file ish made
    /// private and for one it could not (a link, whose target ish leaves as it is).</summary>
    private static JsonNode StoreWarnings()
    {
        static JsonNode Codes(IReadOnlyList<Ish.Harness.Types.Warning>? warnings) =>
            new JsonArray((warnings ?? []).Select(warning => (JsonNode?)JsonValue.Create(warning.Code)).ToArray());

        using var priv = new Persistence(path: Path.Combine(StorageDir(), "private.db"));
        using var persistence = new Persistence(path: Path.Combine(StorageDir(), "persistence.db"));
        using var mailbox = new Mailbox(path: Path.Combine(StorageDir(), "mailbox.db"));
        using var controlPlane = new ControlPlaneServer(
            port: 0, workspace: StorageDir(), databasePath: "control.sqlite3", adminApiKey: "conformance-admin-key-0123456789abcdef");
        foreach (var read in persistence.Warnings() ?? [])
        {
            read.Code = ""; // what is read is the caller's own: the next read is whole
        }
        return Js.Obj(
            ("persistence_read_again", Codes(persistence.Warnings())),
            ("persistence_private", Codes(priv.Warnings())), ("persistence", Codes(persistence.Warnings())),
            ("mailbox", Codes(mailbox.Warnings())), ("control_plane", Codes(controlPlane.Warnings())));
    }

    private static JsonNode MailboxPath()
    {
        Directory.CreateDirectory(StorageDir());
        var file = Path.Combine(StorageDir(), "mailbox.db");
        long? memory;
        using (var one = new Mailbox())
        {
            one.Send("jobs", new { id = 1 });
        }
        using (var again = new Mailbox())
        {
            memory = again.Pop() is null ? null : 1;
        }
        using (var durable = new Mailbox(path: file))
        {
            durable.Send("jobs", new { id = 2 });
            durable.Send("jobs", new { id = 3 });
        }
        using var reopened = new Mailbox(path: file);
        var first = reopened.Pop();
        var second = reopened.Pop();
        var third = reopened.Pop();
        return Js.Obj(
            ("memory_survives_close", memory is not null),
            ("durable_first_payload", Payload(first?.Payload)), ("durable_second_payload", Payload(second?.Payload)),
            ("durable_third_is_empty", third is null),
            ("operations_without_path", "events.mailbox"), ("operations_with_path", "events.mailbox"));
    }

    private static JsonNode SideEffectIdempotency()
    {
        using var persistence = new Persistence(mode: WalMode.Memory);
        var effect = new SideEffect(persistence);
        var calls = 0;
        object Send(JsonObject args, Cancellation cancel)
        {
            Interlocked.Increment(ref calls);
            return new { sent = true };
        }
        var first = effect.Execute("intent-1", "step-1", "send_email", "stable_idempotency", Send);
        var again = effect.Execute("intent-1", "step-1", "send_email", "stable_idempotency", Send);
        var next = effect.Execute("intent-1", "step-2", "send_email", "stable_idempotency", Send);
        var stored = Host.Invoke("persistence.intent.get", Js.Obj(("handle", persistence.Handle()), ("intent_id", "intent-1")));
        var intent = Js.At(stored, "intent") ?? stored;
        return Js.Obj(
            ("first", Host.ToJson(first)), ("again", Host.ToJson(again)), ("next_step", Host.ToJson(next)),
            ("function_calls", Volatile.Read(ref calls)), ("derived_key", Js.Clone(Js.At(intent, "idempotency_key"))));
    }

    private static JsonNode WorkflowRunGraph()
    {
        var called = new List<string>();
        object Step(string name) => new { city = "Oslo", days = 3 };
        using var graph = new Graph(entry: "plan");
        graph.AddNode("plan", (args, cancel) => { lock (called) called.Add("plan"); return Step("plan"); });
        graph.AddNode("book", (args, cancel) => { lock (called) called.Add("book"); return Step("book"); });
        graph.AddEdge("plan", "book");
        graph.AddEdge("book", "END");
        var valid = Host.ToJson(graph.Validate());
        using var workflow = new Workflow("trip-1");
        var run = Host.ToJson(workflow.RunGraph(graph, new { city = "Oslo" }));
        using var bad = new Graph(entry: "plan");
        bad.AddNode("plan", (args, cancel) => new { });
        JsonNode? unknownNodeError = null;
        try
        {
            bad.AddEdge("plan", "missing");
            bad.Validate();
        }
        catch (IshException)
        {
        }
        try
        {
            using var second = new Workflow("trip-2");
            second.RunGraph(bad, new { city = "Oslo" });
        }
        catch (IshException error)
        {
            unknownNodeError = Js.Obj(("code", error.Code), ("names_node", error.Message.Contains("missing", StringComparison.Ordinal)));
        }
        var runMethod = typeof(Workflow).GetMethod("RunGraph")!;
        return Js.Obj(
            ("valid", Js.At(valid, "valid")), ("nodes_called", Js.ArrOf(called.Select(n => (object?)n))),
            ("final_state", Js.Clone(Js.At(run, "state"))),
            ("run_graph_parameter_is_graph", runMethod.GetParameters()[0].ParameterType == typeof(Graph)),
            ("validate_graph_on_workflow", typeof(Workflow).GetMethod("ValidateGraph") is not null),
            ("build_is_public", typeof(Graph).GetMethod("Build", BindingFlags.Public | BindingFlags.Instance) is not null),
            ("unknown_node_error", unknownNodeError));
    }

    private static JsonNode Failure(Action act)
    {
        try
        {
            act();
            return Js.Obj(("code", null), ("message", null));
        }
        catch (IshException error)
        {
            return Js.Obj(("code", error.Code), ("message", error.Message));
        }
    }

    private static JsonNode FirstUseError()
    {
        var dir = StorageDir();
        Directory.CreateDirectory(dir);
        var notDirectory = Path.Combine(dir, "not-a-directory");
        File.WriteAllText(notDirectory, "x");
        // A handle runs its creator in its constructor: Rust's refusal of a bad member surfaces at construction.
        var indexError = Failure(() => { using var index = new DocumentIndex(""); });
        var sandboxError = Failure(() => { using var sandbox = new Sandbox(rootDir: notDirectory); });
        var agent = new Agent(model: "openai:gpt-4o", modelConfig: new { provider = "openai_chat", name = "gpt-4o" });
        var validateError = Failure(() => agent.Validate());
        JsonNode Shape(JsonNode error, string member) => Js.Obj(
            ("constructed", Js.At(error, "code") is null), ("code", Js.Clone(Js.At(error, "code"))),
            ("message_names", (Js.Str(Js.At(error, "message")) ?? "").Contains(member, StringComparison.Ordinal) ? member : null));
        return Js.Obj(
            ("document_index", Shape(indexError, "source")),
            ("sandbox", Shape(sandboxError, "root_dir")),
            ("agent_validate", Js.Obj(("code", Js.Clone(Js.At(validateError, "code"))), ("message_names", (Js.Str(Js.At(validateError, "message")) ?? "").Contains("model_config", StringComparison.Ordinal) ? "model_config" : Js.At(validateError, "message")?.DeepClone()))));
    }
}
