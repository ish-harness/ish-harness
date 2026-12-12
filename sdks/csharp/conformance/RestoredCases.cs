// RestoredCases.cs is test-harness glue: the restored-surface conformance cases (u-surface B1) run through the generated
// facades.

using System.Text.Json;
using Gen = Ish.Harness;

namespace Ish.Conformance.Glue;

internal static class RestoredCases
{
    public static readonly string[] Kinds =
    [
        "persistence_write_diagnostics", "snapshot_payload_validation", "persistence_db_path", "tool_openai_tool", "mailbox_stats_fields",
        "approval_resume_session_settle", "skills_bind_tool", "data_policy_engine", "policy_rule_json",
    ];

    private static JsonElement Wire(object? value) => JsonDocument.Parse(JsonSerializer.Serialize(value, Gen.IshJson.Options)).RootElement.Clone();

    private static T Req<T>(string json) => JsonSerializer.Deserialize<T>(json, Gen.IshJson.Options)!;

    private static string? Code(Action action)
    {
        try { action(); return null; }
        catch (Gen.IshException error) { return error.Code; }
    }

    private static Gen.HostHandler Engine(List<JsonElement> seen, Func<JsonElement, object?> answer) => (args, _) =>
    {
        seen.Add(args.Clone());
        return answer(args);
    };

    public static JsonElement Run(IshClient wrapper, string kind)
    {
        var client = wrapper.G;
        return Wire(kind switch
        {
            "persistence_write_diagnostics" => WriteDiagnostics(client),
            "snapshot_payload_validation" => SnapshotPayload(client),
            "persistence_db_path" => DbPath(client),
            "tool_openai_tool" => OpenAiTool(client),
            "mailbox_stats_fields" => Mailbox(client),
            "approval_resume_session_settle" => Settle(client),
            "skills_bind_tool" => BindTool(client),
            "data_policy_engine" => PolicyEngine(client),
            "policy_rule_json" => RuleJson(client),
            _ => throw new InvalidOperationException($"not a restored-surface case kind: {kind}"),
        });
    }

    private static object WriteDiagnostics(Gen.IshClient client)
    {
        using var store = new Gen.PersistenceStore(client);
        var failed = Code(() => store.LogSpan(Req<Gen.PersistenceSpanLogRequest>(
            """{"handle":"","span_id":"s1","trace_id":"t1","name":"n","output":{"a":1},"output_text":"x"}""")));
        var rows = Wire(store.Diagnostics().Extra?["diagnostics"]).EnumerateArray().ToList();
        store.StartTrace(new() { TraceId = "t1" });
        var after = Wire(store.Diagnostics().Extra?["diagnostics"]).GetArrayLength();
        return new Dictionary<string, object?>
        {
            ["failed_write_code"] = failed,
            ["diagnostic_operations"] = rows.Select(r => r.GetProperty("operation")).ToList(),
            ["diagnostic_error_types"] = rows.Select(r => r.GetProperty("error_type")).ToList(),
            ["diagnostic_messages"] = rows.Select(r => r.GetProperty("message")).ToList(),
            ["diagnostics_after_successful_write"] = after,
        };
    }

    private static object SnapshotPayload(Gen.IshClient client)
    {
        using var store = new Gen.PersistenceStore(client);
        var codes = new object[] { "text", new[] { 1 } }.Select(payload => Code(() => store.SaveSnapshot(new() { SnapshotId = "bad", Payload = payload }))).ToList();
        store.SaveSnapshot(new() { SnapshotId = "good", Payload = new Dictionary<string, object?> { ["status"] = "running" } });
        return new Dictionary<string, object?>
        {
            ["string_payload_code"] = codes[0],
            ["array_payload_code"] = codes[1],
            ["object_payload"] = store.GetSnapshot(new() { SnapshotId = "good" })!.Payload,
        };
    }

    private static object DbPath(Gen.IshClient client)
    {
        var directory = Directory.CreateTempSubdirectory("ish-db-path-").FullName;
        try
        {
            var path = Path.Combine(directory, "store.db");
            using var onDisk = new Gen.PersistenceStore(client, new() { Path = path });
            using var inMemory = new Gen.PersistenceStore(client);
            return new Dictionary<string, object?> { ["file_db_path_matches"] = onDisk.DbPath == path, ["memory_db_path"] = inMemory.DbPath };
        }
        finally { Directory.Delete(directory, recursive: true); }
    }

    private static object OpenAiTool(Gen.IshClient client)
    {
        var definitions = new Gen.ToolDefinitions(client);
        return new Dictionary<string, object?>
        {
            ["tool"] = definitions.ToOpenaiTool(Req<Gen.ToolOpenaiToolRequest>(
                """{"name":"lookup","description":"Find a record","parameters_schema":{"type":"object","properties":{"query":{"type":"string","description":"What to find"}},"required":["query"]}}""")),
            ["name_only_tool"] = definitions.ToOpenaiTool(new() { Name = "ping" }),
            ["empty_name_code"] = Code(() => definitions.ToOpenaiTool(new() { Name = "" })),
        };
    }

    private static object Mailbox(Gen.IshClient client)
    {
        using var mailbox = new Gen.BoundedMailbox(client, Req<Gen.EventsMailboxCreateRequest>("""{"max_queue_messages":2,"overflow_policy":"DropOldest"}"""));
        var empty = (mailbox.Len(), mailbox.IsEmpty(), mailbox.CurrentBytes());
        for (var i = 0; i < 3; i++) mailbox.Send(new() { Topic = "t", Payload = new Dictionary<string, object?> { ["n"] = i } });
        return new Dictionary<string, object?>
        {
            ["empty_len"] = empty.Item1, ["empty_is_empty"] = empty.Item2, ["empty_current_bytes"] = empty.Item3,
            ["len"] = mailbox.Len(), ["is_empty"] = mailbox.IsEmpty(), ["current_bytes"] = mailbox.CurrentBytes(),
            ["quota"] = mailbox.Quota(), ["overflow_policy"] = mailbox.OverflowPolicy(),
        };
    }

    private static object Settle(Gen.IshClient client)
    {
        using var store = new Gen.PersistenceStore(client);
        store.SaveSnapshot(new()
        {
            SnapshotId = "snap_settle",
            Payload = new Dictionary<string, object?>
            {
                ["snapshot_id"] = "snap_settle", ["trace_id"] = "tr_settle", ["status"] = "pending_approval", ["step_index"] = 0,
                ["history_json"] = "[]", ["pending_actions_json"] = "[{\"id\":\"call_1\",\"name\":\"write\",\"arguments\":{}}]",
            },
        });
        var session = new Gen.ApprovalResumeSession(client, new() { SnapshotId = "snap_settle" }, store);
        var inspected = Wire(session.Inspect(new() { VerifyEnvironment = false }));
        var history = session.History(Req<Gen.ApprovalResumeHistoryRequest>(
            """{"history":[{"role":"user","content":"go"}],"actions":[{"id":"call_1","name":"write","arguments":{}}],"action_results":[{"id":"call_1","content":"done"}]}"""));
        var settled = Wire(session.Settle(Req<Gen.ApprovalResumeSessionSettleRequest>("""{"handle":"","outcome":"completed"}""") with { History = history.ToList() }));
        bool secondRefused;
        try { session.Settle(Req<Gen.ApprovalResumeSessionSettleRequest>("""{"handle":"","outcome":"completed"}""")); secondRefused = false; }
        catch (Gen.IshException error) { secondRefused = error.Message.Contains("already finished", StringComparison.Ordinal); }
        var finished = session.State().Finished;
        session.Dispose();
        return new Dictionary<string, object?>
        {
            ["inspect_blocked"] = inspected.GetProperty("blocked"), ["inspect_revision"] = inspected.GetProperty("revision"),
            ["inspect_snapshot_status"] = inspected.GetProperty("snapshot").GetProperty("status"), ["history"] = history,
            ["settled"] = settled.GetProperty("settled"), ["settle_status"] = settled.GetProperty("status"), ["second_settle_refused"] = secondRefused,
            ["claim_status"] = Wire(store.GetResumeClaim(new() { SnapshotId = "snap_settle" })).GetProperty("status"), ["finished"] = finished,
        };
    }

    private static object BindTool(Gen.IshClient client)
    {
        using var catalog = new Gen.SkillCatalog(client);
        catalog.Register(new() { Name = "demo", Description = "Demo", Content = "Body" });
        var bound = Wire(catalog.BindTool(new() { Tool = new Dictionary<string, object?> { ["name"] = "lookup", ["description"] = "Find" }, SkillName = "demo" }));
        return new Dictionary<string, object?>
        {
            ["tool_name"] = bound.GetProperty("name"), ["tool_description"] = bound.GetProperty("description"),
            ["requires_skill"] = bound.GetProperty("requires_skill"),
            ["catalog_handle_matches"] = bound.GetProperty("skill_catalog_handle").GetString() == catalog.Handle,
            ["empty_skill_name_code"] = Code(() => catalog.BindTool(new() { Tool = new Dictionary<string, object?> { ["name"] = "lookup" }, SkillName = "" })),
        };
    }

    private static object PolicyEngine(Gen.IshClient client)
    {
        using var policy = new Gen.DataPlanePolicy(client, Req<Gen.DataPolicyCreateRequest>(
            """{"rules":[{"agent_pattern":"worker","source_tool_pattern":"fetch","target_tool_pattern":"summarize","mode":"deny"}],"default_mode":"allow","mask_secrets":true}"""));
        using var masker = client.SecurityMaskerCreateHandle();
        List<JsonElement> seenCheck = [], seenSanitize = [], seenUnmask = [], ignored = [];
        var check = Req<Gen.DataPolicyEngineCheckRequest>("""{"handle":"","agent_name":"worker","source_tool":"fetch","target_tool":"summarize","payload":"hello"}""");
        var without = policy.CheckWithEngine(check);
        var withEngine = policy.CheckWithEngine(check, Engine(seenCheck, _ => new Dictionary<string, object?> { ["allowed"] = true }));
        var plain = policy.SanitizeWithEngine(new() { Payload = "api_key=sk-abcdef1234567890abcdef" });
        var engined = policy.SanitizeWithEngine(new() { Payload = "hello", AgentName = "worker", SourceTool = "db" },
            Engine(seenSanitize, args => new Dictionary<string, object?> { ["allowed"] = true, ["sanitized_payload"] = "engine:" + args.GetProperty("payload").GetString() }));
        (string? Code, string? Message) denial = (null, null);
        try
        {
            policy.SanitizeWithEngine(new() { Payload = "hello" },
                Engine(ignored, _ => new Dictionary<string, object?> { ["allowed"] = false, ["reason"] = "blocked by engine" }));
        }
        catch (Gen.IshException error) { denial = (error.Code, error.Message); }
        var reference = masker.Register(new() { Secret = "hunter2-secret" }).Reference;
        var unmasked = policy.UnmaskWithEngine(new() { MaskerHandle = masker.Id, Value = new Dictionary<string, object?> { ["a"] = reference, ["b"] = new[] { reference } } });
        var unmaskedEngine = policy.UnmaskWithEngine(new() { MaskerHandle = masker.Id, Value = new Dictionary<string, object?> { ["a"] = reference } },
            Engine(seenUnmask, _ => new Dictionary<string, object?> { ["allowed"] = true, ["sanitized_payload"] = "[engine]" }));
        return new Dictionary<string, object?>
        {
            ["check_without_engine"] = without.Allowed, ["check_with_engine"] = withEngine.Allowed, ["engine_check_request"] = seenCheck.FirstOrDefault(),
            ["sanitized_without_engine"] = plain, ["sanitized_with_engine"] = engined, ["engine_sanitize_request"] = seenSanitize.FirstOrDefault(),
            ["engine_denial_code"] = denial.Code, ["engine_denial_message"] = denial.Message,
            ["unmasked_without_engine"] = unmasked, ["unmasked_with_engine"] = unmaskedEngine,
            ["unmask_engine_payloads"] = seenUnmask.Select(args => args.GetProperty("payload")).ToList(),
        };
    }

    private static object RuleJson(Gen.IshClient client)
    {
        using var permissions = new Gen.PermissionsManager(client, Req<Gen.PermissionsCreateRequest>(
            """{"default_mode":"deny","rules":[{"paths":["/vault/**"],"operations":["read"],"mode":"allow"}]}"""));
        using var policy = new Gen.DataPlanePolicy(client, Req<Gen.DataPolicyCreateRequest>(
            """{"rules":[{"agent_pattern":"worker","source_tool_pattern":"fetch","target_tool_pattern":"summarize","mode":"deny"},{"agent_pattern":"*","source_tool_pattern":"db","mode":"allow"}],"default_mode":"allow","mask_secrets":true,"custom_patterns":[["SECRET-[0-9]+","[secret]"]]}"""));
        string Text(object value) => JsonSerializer.Serialize(value, Gen.IshJson.Options);
        var described = Text(permissions.Describe());
        var policyDescribed = Text(policy.Describe());
        using var again = new Gen.PermissionsManager(client, Req<Gen.PermissionsCreateRequest>(described));
        using var policyAgain = new Gen.DataPlanePolicy(client, Req<Gen.DataPolicyCreateRequest>(policyDescribed));
        return new Dictionary<string, object?>
        {
            ["permissions"] = Wire(permissions.Describe()), ["permissions_round_trip"] = Text(again.Describe()) == described,
            ["data_policy"] = Wire(policy.Describe()), ["data_policy_round_trip"] = Text(policyAgain.Describe()) == policyDescribed,
        };
    }
}
