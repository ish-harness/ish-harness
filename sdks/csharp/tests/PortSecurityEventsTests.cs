using System.Text.Json;
using static Ish.Harness.Tests.PortSupport;

namespace Ish.Harness.Tests;

/// <summary>Ports of the event bus, mailbox, cycle detector, telemetry, security and utility assertions of
/// sdks/csharp/tests (Program.cs, OpsCoverageChecks.cs, OpsMutationChecks.cs). See sdks/generator/TEST_PORT_LEDGER.md.</summary>
public static class PortSecurityEventsTests
{
    // Program.cs:226
    [Test]
    public static void PortCycleDetectorDefaultsAndExplicitRepeatThreshold()
    {
        using var client = new IshClient();
        using var first = client.CycleDetectorCreateHandle();
        using var second = client.CycleDetectorCreateHandle();
        using var faster = client.CycleDetectorCreateHandle(new CycleDetectorCreateRequest { MaxRepeatedCalls = 2 });
        var payload = new Dictionary<string, object?> { ["value"] = "same" };
        for (var i = 0; i < 4; i++)
        {
            var left = El(first.BeforeTool(new CycleDetectorBeforeToolRequest { ToolName = "lookup", Payload = payload }));
            var right = El(second.BeforeTool(new CycleDetectorBeforeToolRequest { ToolName = "lookup", Payload = payload }));
            Check.That(left.GetProperty("cycle").GetBoolean() == right.GetProperty("cycle").GetBoolean()
                && left.GetProperty("message").GetString() == right.GetProperty("message").GetString(), "omitted options did not give Rust's defaults on both detectors");
            if (i < 2)
            {
                var quick = El(faster.BeforeTool(new CycleDetectorBeforeToolRequest { ToolName = "lookup", Payload = payload, Action = "warn" }));
                Check.Equal(i == 1, quick.GetProperty("cycle").GetBoolean(), "explicit repeat threshold");
                Check.That(quick.GetProperty("message").GetString()!.StartsWith("Warning:", StringComparison.Ordinal), $"explicit warning action: {quick}");
            }
        }
    }

    // Program.cs:274
    [Test]
    public static void PortEventBusRejectsZeroDiagnosticCapacity()
    {
        using var client = new IshClient();
        ExpectIshError(() => client.EventsCreateHandle(new EventsCreateRequest { DiagnosticCapacity = 0 }), "diagnostic_capacity must be at least 1", "diagnostic capacity 0");
    }

    // Program.cs:284
    [Test]
    public static void PortEventBusPayloadProjectionIsRustOwned()
    {
        using var client = new IshClient();
        using var bus = client.EventsCreateHandle(new EventsCreateRequest { DiagnosticCapacity = 2 });
        var published = bus.Publish(new EventsPublishRequest { Topic = "payload.string", Payload = "123" });
        Check.Equal("\"123\"", published.Event.Payload, "Rust's payload projection of a JSON string");
    }

    // Program.cs:671
    [Test]
    public static void PortOtelLangfuseExporterIsResolvedByRust()
    {
        using var client = new IshClient();
        var config = client.Internal<OtelResolveExporterResponse>(Ops.OtelResolveExporter, new OtelResolveExporterRequest
        {
            Preset = "langfuse", LangfuseHost = "https://traces.example///", ApiKey = "public", SecretKey = "secret",
            Headers = new Dictionary<string, string> { ["x-custom"] = "kept" },
        });
        Check.Equal("https://traces.example/api/public/otel/v1/traces", config.Endpoint, "normalized endpoint");
        Check.Equal("Basic cHVibGljOnNlY3JldA==", config.Headers["Authorization"], "Langfuse credentials");
        Check.Equal("kept", config.Headers["x-custom"], "custom header");
    }

    // Program.cs:686
    [Test]
    public static void PortOtelExporterRecordsSpansAndRefusesAClosedHandle()
    {
        using var client = new IshClient();
        var exporter = client.OtelExporterCreateHandle(new OtelExporterCreateRequest { ExportToMemory = true, Preset = "langfuse", ApiKey = "public", SecretKey = "secret", ServiceName = "port-test" });
        var request = new Dictionary<string, object?>
        {
            ["event"] = "after_model",
            ["context"] = new Dictionary<string, object?> { ["trace_id"] = "0123456789abcdef0123456789abcdef", ["span_id"] = "0123456789abcdef", ["entity_type"] = "model", ["entity_name"] = "model-x" },
        };
        exporter.OnLifecycle(new OtelExporterOnLifecycleRequest { Request = request });
        Check.Equal(1, exporter.Spans().Spans?.Count, "spans Rust built and retained");
        exporter.Dispose();
        exporter.Dispose();
        ExpectIshError(() => exporter.OnLifecycle(new OtelExporterOnLifecycleRequest { Request = request }), "Invalid OTel exporter handle", "closed exporter");
    }

    // Program.cs:898
    [Test]
    public static void PortOtelExporterOptionsOmitUnsetMembersForRust()
    {
        var members = JsonDocument.Parse(Raw(new OtelExporterCreateRequest())).RootElement.EnumerateObject().Select(member => member.Name).ToArray();
        // Every member is optional (Rust defaults service_name to ish-agent), so nothing is sent.
        Check.That(members.Length == 0, $"unset exporter options must be omitted: {string.Join(",", members)}");
        using var client = new IshClient();
        using var exporter = client.OtelExporterCreateHandle(new OtelExporterCreateRequest { ExportToMemory = true });
        Check.Equal(0, exporter.Spans().Spans?.Count ?? 0, "a new exporter holds no spans");
    }

    // OpsCoverageChecks.cs:265
    [Test]
    public static void PortOpsEventBusToolActionHistoryAndDurableMailbox()
    {
        using var client = new IshClient();
        using var dir = Check.Temp();
        using (var bus = client.EventsCreateHandle())
        {
            Check.Equal(0, bus.Failures().Failures.Count, "failures of a fresh bus");
            Check.Equal("Published to a.b", bus.ToolAction(new EventsToolActionRequest { Name = "publish_event", Arguments = new Dictionary<string, object?> { ["topic"] = "a.b", ["payload"] = new { } } }).Text, "publish tool text");
            Check.Equal(1, bus.History().Events.Count, "recorded events");
            bus.ClearHistory();
            Check.Equal(0, bus.History().Events.Count, "history after clear");
            bus.ClearFailures();
            Check.Equal(0, bus.Failures().Failures.Count, "failures after clear");
        }

        using var mailbox = client.EventsDurableMailboxOpenHandle(new EventsDurableMailboxOpenRequest { Path = Path.Combine(dir.Path, "mailbox.db") });
        var sequence = mailbox.Send(new EventsDurableMailboxSendRequest { Topic = "jobs", Payload = new { a = 1 } }).Sequence;
        Check.Equal(1L, mailbox.Stats().Len, "queued messages");
        var claim = El(mailbox.Claim(new EventsDurableMailboxClaimRequest { LeaseSeconds = 30 }).Claim);
        Check.Equal(sequence, claim.GetProperty("message").GetProperty("seq").GetInt64(), "claimed message");
        Check.That(!mailbox.Ack(new EventsDurableMailboxAckRequest { Seq = sequence, LeaseToken = "wrong-token" }).Acknowledged, "Rust acknowledged with the wrong lease token");
        Check.That(mailbox.Ack(new EventsDurableMailboxAckRequest { Seq = sequence, LeaseToken = claim.GetProperty("lease_token").GetString()! }).Acknowledged, "Rust did not acknowledge the claimed message");
        mailbox.Send(new EventsDurableMailboxSendRequest { Topic = "jobs", Payload = new { b = 2 } });
        Check.Equal("jobs", El(mailbox.Pop().Message).GetProperty("topic").GetString(), "popped topic");
        Check.That(mailbox.Pop().Message is null, "Rust popped a message twice");
    }

    // OpsCoverageChecks.cs:291
    [Test]
    public static void PortOpsUtilitiesCycleHistoryBlobIdsAndTraceContext()
    {
        using var client = new IshClient();
        using var dir = Check.Temp();
        using (var detector = client.CycleDetectorCreateHandle(new CycleDetectorCreateRequest { MaxRepeatedCalls = 2, WindowSize = 5 }))
        {
            Check.That(!detector.Record(new CycleDetectorRecordRequest { ToolName = "tool", PayloadHash = "hash" }).Cycle, "Rust flagged a first call as a cycle");
            Check.That(detector.Record(new CycleDetectorRecordRequest { ToolName = "tool", PayloadHash = "hash" }).Cycle, "Rust missed a repeated call");
            Check.That(!detector.RecordEvent(new CycleDetectorRecordEventRequest { ToolName = "other", PayloadJson = """{"a":1}""" }).Cycle, "Rust flagged a first event");
            detector.BeforeTool(new CycleDetectorBeforeToolRequest { ToolName = "other", Payload = new Dictionary<string, object?> { ["a"] = 1 } });
            var history = detector.History().Cycles;
            Check.That(history.Count == 1 && El(history[0]).GetProperty("tool_name").GetString() == "other", $"cycle history: {Raw(history)}");
        }
        using (var blobs = client.DataBlobCreateHandle(new DataBlobCreateRequest { Directory = Path.Combine(dir.Path, "blobs") }))
        {
            var reference = blobs.Store(new DataBlobStoreRequest { Text = "payload" }).Reference;
            Check.That(blobs.Delete(new DataBlobDeleteRequest { Reference = reference }).Deleted, "Rust did not delete the stored blob");
            Check.That(!blobs.Delete(new DataBlobDeleteRequest { Reference = reference }).Deleted, "Rust deleted the blob twice");
        }
        Check.That(client.CryptoInfo().Backend.Length > 0, "Rust did not report a crypto backend");
        var id = client.IdGenerate(new IdGenerateRequest { Prefix = "run", HexChars = 8 }).Id;
        Check.That(id.StartsWith("run", StringComparison.Ordinal) && id.Length == 11 && id != client.IdGenerate(new IdGenerateRequest { Prefix = "run", HexChars = 8 }).Id, $"generated id {id}");
        Check.That(client.ModelSupportsTemperature(new ModelSupportsTemperatureRequest { Model = "gpt-4o" }).Supported, "Rust denied temperature for gpt-4o");
        Check.That(client.ToolAcceptsSecretPath(new ToolAcceptsSecretPathRequest { SecretInputPaths = ["api_key"], Path = "api_key" }).Accepted
            && !client.ToolAcceptsSecretPath(new ToolAcceptsSecretPathRequest { SecretInputPaths = ["api_key"], Path = "other" }).Accepted, "secret input path rule");
        const string parent = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";
        var parsed = client.TraceContextParse(new TraceContextParseRequest { Traceparent = parent }).Traceparent;
        Check.That(parsed.TraceId == "0af7651916cd43dd8448eb211c80319c" && parsed.ParentId == "b7ad6b7169203331", "parsed traceparent");
        var child = client.TraceContextChild(new TraceContextChildRequest { Traceparent = parent, ChildSpanId = "00f067aa0ba902b7" }).Traceparent;
        Check.That(child.TraceId == "0af7651916cd43dd8448eb211c80319c" && child.ParentId == "00f067aa0ba902b7", "child span context");
        Check.Equal("b", El(client.OtelProject(new OtelProjectRequest { Value = J("""{"a":"b"}"""), Mode = "full" }).Projected).GetProperty("a").GetString(), "projected OTel value");
        var span = client.OtelBuildSpan(new OtelBuildSpanRequest { TraceId = "0af7651916cd43dd8448eb211c80319c", SpanId = "b7ad6b7169203331", NowNs = 1000 });
        Check.That(span.TraceId == "0af7651916cd43dd8448eb211c80319c" && span.EndTimeUnixNano == "1000", "OTLP span");
    }

    // OpsCoverageChecks.cs:332
    [Test]
    public static void PortOpsSecurityGuardrailsPermissionsSanitizeAndMasker()
    {
        using var client = new IshClient();
        using var dir = Check.Temp();
        using (var guard = client.GuardrailCreateHandle(new GuardrailCreateRequest { DeniedCommands = ["rm"], BlockedKeywords = ["forbidden"] }))
        {
            Check.Equal("PermissionError", El(guard.Check(new GuardrailCheckRequest { Payload = "rm -rf /" }).Violation).GetProperty("type").GetString(), "denied command");
            Check.Equal("ValueError", El(guard.Check(new GuardrailCheckRequest { Payload = "a forbidden word" }).Violation).GetProperty("type").GetString(), "blocked keyword");
            Check.That(guard.Check(new GuardrailCheckRequest { Payload = "a fine sentence" }).Violation is null, "Rust blocked a fine sentence");
        }
        var scope = dir.Path.Replace('\\', '/') + "/**";
        using (var permissions = new PermissionsManager(client, new PermissionsCreateRequest
        {
            DefaultMode = "deny", Rules = [new PermissionsCreateRequestRulesItem { Paths = [scope], Operations = ["read"], Mode = "allow" }],
        }))
        {
            Check.That(El(permissions.CheckToolCall(new PermissionsCheckToolCallRequest { ToolName = "read_file", InputPayload = new Dictionary<string, object?> { ["path"] = dir.Path + "/a.txt" } }).Extra).GetProperty("allowed").GetBoolean(), "Rust denied a read inside the permitted scope");
            Check.That(!El(permissions.CheckToolCall(new PermissionsCheckToolCallRequest { ToolName = "read_file", InputPayload = new Dictionary<string, object?> { ["path"] = "/etc/hosts" } }).Extra).GetProperty("allowed").GetBoolean(), "Rust allowed a read outside the permitted scope");
        }
        using (var sandbox = new Sandbox(client))
        {
            var assessment = sandbox.AssessProfile(new SandboxAssessRequest { Profile = new Dictionary<string, object?>(), Capabilities = new Dictionary<string, object?>() });
            Check.Equal("deny", El(assessment.Profile).GetProperty("network").GetString(), "assessed network policy");
        }
        var sanitized = client.SecuritySanitize(new SecuritySanitizeRequest { Payload = "mail a@b.com key sk-abcdefghijklmnopqrstuvwxyz123456", MaskPii = true, MaskSecrets = true }).Sanitized;
        Check.That(sanitized.Contains("[REDACTED_EMAIL]") && !sanitized.Contains("a@b.com"), $"sanitized payload: {sanitized}");

        using var masker = client.SecurityMaskerCreateHandle();
        var reference = masker.Register(new SecurityMaskerRegisterRequest { Secret = "s3cret-value" }).Reference;
        Check.Equal($"x {reference} y", masker.Mask(new SecurityMaskerMaskRequest { Text = "x s3cret-value y" }).Text, "masked text");
        Check.Equal("v s3cret-value", masker.Unmask(new SecurityMaskerUnmaskRequest { Text = $"v {reference}" }).Text, "unmasked text");
        Check.Equal("s3cret-value", masker.UnmaskNested(new SecurityMaskerUnmaskNestedRequest { Value = J("{\"a\":\"" + reference + "\"}") }).GetProperty("a").GetString(), "unmasked nested value");
        var capability = masker.RegisterCapability(new SecurityMaskerRegisterCapabilityRequest { Secret = "other-secret", Provenance = "prov", CallingPrincipal = "alice", AllowedTargets = ["tool"] }).Reference;
        Check.Equal("v other-secret", masker.Unmask(new SecurityMaskerUnmaskRequest { Text = $"v {capability}", Principal = "alice", TargetTool = "tool" }).Text, "capability grant");
        Check.That(masker.Revoke(new SecurityMaskerRevokeRequest { Token = capability }).Revoked, "Rust did not revoke the capability");
        Check.That(!masker.Valid(new SecurityMaskerValidRequest { Token = capability }).Valid, "Rust still treats the revoked capability as valid");
    }

    // OpsMutationChecks.cs:115
    [Test]
    public static void PortOpsMailboxSequencesAndEventBatchValues()
    {
        using var client = new IshClient();
        using var mailbox = client.EventsMailboxCreateHandle();
        Check.Equal(1L, mailbox.Send(new EventsMailboxSendRequest { Topic = "t.one", Payload = new { n = 1 } }).Sequence, "first mailbox sequence");
        Check.Equal(2L, mailbox.Send(new EventsMailboxSendRequest { Topic = "t.two", Payload = new { n = 2 } }).Sequence, "second mailbox sequence");

        using var bus = client.EventsCreateHandle();
        var batch = bus.PublishBatch(new EventsPublishBatchRequest
        {
            Source = "src",
            Events = [new EventsPublishBatchRequestEventsItem { Topic = "a.b", Payload = new { n = 1 } }, new EventsPublishBatchRequestEventsItem { Topic = "a.c", Payload = new { n = 2 } }],
        }).Events;
        Check.Equal(2, batch.Count, "published batch size");
        Check.Equal("a.b", batch[0].Topic, "first topic");
        Check.Equal("a.c", batch[1].Topic, "second topic");
        Check.Equal("src", batch[0].Source, "batch source");
        Check.Equal("{\"n\":2}", batch[1].Payload, "batch payload");
        Check.Equal("evt_1", batch[0].EventId, "batch event id");
    }

    // OpsMutationChecks.cs:176
    [Test]
    public static void PortOpsPlanScratchpadDomainAgentsMdAndMetrics()
    {
        using var client = new IshClient();
        using var dir = Check.Temp();
        using (var plan = client.PlanCreateHandle())
            Check.That(plan.Update(new PlanUpdateRequest { Steps = [new PlanUpdateRequestStepsItem { Id = "1", Title = "Write code", Status = "in_progress" }] }).Markdown.Contains("Write code"), "plan markdown lacks the step title");

        using (var pad = client.ScratchpadCreateHandle(new ScratchpadCreateRequest { NodeId = "node-a" }))
        using (var other = client.ScratchpadCreateHandle(new ScratchpadCreateRequest { NodeId = "node-b" }))
        {
            pad.Set(new ScratchpadSetRequest { Key = "k", Value = "v", Timestamp = 1.0 });
            Check.Equal("v", El(pad.Get(new ScratchpadGetRequest { Key = "k" }).Value).GetString(), "scratchpad value");
            other.Set(new ScratchpadSetRequest { Key = "m", Value = "x", Timestamp = 5.0 });
            other.Set(new ScratchpadSetRequest { Key = "n", Value = "y", Timestamp = 6.0 });
            var exported = other.Export();
            // The export is the entry map itself (the members Rust names per key).
            Check.Equal(2L, pad.Merge(new ScratchpadMergeRequest { Entries = exported.Extra! }).Merged, "merged scratchpad entries");
            Check.Equal("x", El(pad.Get(new ScratchpadGetRequest { Key = "m" }).Value).GetString(), "merged scratchpad value");
        }

        Check.That(client.SecurityCheckDomain(new SecurityCheckDomainRequest { Url = "https://example.com/x", AllowedDomains = ["example.com"] }).Allowed, "allowed domain was rejected");
        Check.That(!client.SecurityCheckDomain(new SecurityCheckDomainRequest { Url = "https://evil.test/x", AllowedDomains = ["example.com"] }).Allowed, "unlisted domain was allowed");
        using (var memory = new MemoryStore(client)) memory.Clear();

        using (var agents = client.AgentsMdCreateHandle(new AgentsMdCreateRequest { Path = Path.Combine(dir.Path, "AGENTS.md") }))
        {
            agents.Append(new AgentsMdAppendRequest { Content = "first note" });
            agents.AppendPitfall(new AgentsMdAppendPitfallRequest { Pitfall = "a pitfall", Context = "ctx" });
            var text = Raw(agents.Load());
            Check.That(text.Contains("first note") && text.Contains("a pitfall"), $"AGENTS.md content: {text}");
        }

        using var metrics = client.MetricsCreateHandle();
        metrics.RecordCall(new MetricsRecordCallRequest { EntityType = "tool", DurationMs = 5.0 });
        metrics.RecordError();
        metrics.OnLifecycle(new MetricsOnLifecycleRequest { Request = new Dictionary<string, object?> { ["event"] = "tool_start" } });
        var snapshot = metrics.Snapshot();
        Check.Equal(1L, snapshot.Errors, "recorded errors");
        Check.Equal(5.0, snapshot.TotalDurationMs, "recorded duration");
    }
}
