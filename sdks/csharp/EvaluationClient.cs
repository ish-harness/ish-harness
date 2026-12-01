using System.Text.Json;

namespace Ish.Harness;

/// <summary>Typed assertions for a single evaluation input, scored by Rust.</summary>
public sealed record EvalCase
{
    public required string Input { get; init; }
    public string? Id { get; init; }
    public IReadOnlyList<string>? ExpectedTools { get; init; }
    public IReadOnlyList<string>? ForbiddenTools { get; init; }
    public string? ExpectedOutputContains { get; init; }
    public string? ExpectedRegex { get; init; }
    public int? MaxTurns { get; init; }
    public int? MaxTokens { get; init; }
    public JsonElement? ExpectedOutputSchema { get; init; }
    public IReadOnlyList<string>? ExpectedToolSequence { get; init; }
    public IReadOnlyList<JsonElement>? ExpectedToolCalls { get; init; }
}

/// <summary>A captured source case used to build or replay a Rust evaluation artifact.</summary>
public sealed record EvalArtifactCase
{
    public required string Id { get; init; }
    public required JsonElement Observed { get; init; }
    public required JsonElement Expected { get; init; }
    public string? Input { get; init; }
    public IReadOnlyList<string>? Tags { get; init; }
}

/// <summary>Evaluation scoring, artifact, gate, and run-history operations owned by Rust.</summary>
public sealed class EvaluationClient
{
    private readonly IshClient _client;

    public EvaluationClient(IshClient client) => _client = client ?? throw new ArgumentNullException(nameof(client));

    public string CaseId(string input) => _client.Call("eval.case_id", new { input })
        .GetProperty("id").GetString() ?? "";

    public int NormalizeConcurrency(int? concurrency = null)
    {
        object payload = concurrency.HasValue ? new { concurrency } : new { };
        return _client.Call("eval.normalize_concurrency", payload).GetProperty("concurrency").GetInt32();
    }

    public IReadOnlyList<EvalCase> ValidateCases(IReadOnlyList<EvalCase> cases) =>
        JsonSerializer.Deserialize<EvalCase[]>(
            _client.Call("eval.validate_cases", new { cases }).GetProperty("cases").GetRawText(), IshClient.JsonDefaults.Options)
        ?? throw new IshException("Rust returned no normalized evaluation cases.");

    public IReadOnlyList<EvalCase> ParseJsonl(string text) =>
        JsonSerializer.Deserialize<EvalCase[]>(
            _client.Call("eval.parse_jsonl", new { text }).GetProperty("cases").GetRawText(), IshClient.JsonDefaults.Options)
        ?? throw new IshException("Rust returned no evaluation cases.");

    public string FormatScoreboard(JsonElement suite) =>
        _client.Call("eval.format_scoreboard", new { suite }).GetProperty("scoreboard").GetString() ?? "";

    public JsonElement EvaluateCase(JsonElement request) => _client.Call("eval.case", request);
    public JsonElement EvaluateCase(EvalCase request) => _client.Call("eval.case", request);
    public JsonElement AssertCase(JsonElement request) => _client.Call("eval.assert", request);
    public JsonElement Aggregate(IReadOnlyList<JsonElement> results) => _client.Call("eval.aggregate", new { results });
    public JsonElement BuildArtifact(IReadOnlyList<JsonElement> cases) => _client.Call("eval.suite", new { cases });
    public JsonElement BuildArtifact(IReadOnlyList<EvalArtifactCase> cases) => _client.Call("eval.suite", new { cases });

    internal JsonElement FinalizeRun(IReadOnlyList<EvalCase> cases, IReadOnlyList<object> captures,
        bool captureArtifact, bool captureInputs, string? handle, string? runId) =>
        _client.Call("eval.suite", new { cases, captures, capture_artifact = captureArtifact,
            capture_inputs = captureInputs, handle, run_id = runId });

    internal JsonElement PrepareRun(IReadOnlyList<EvalCase> cases, int concurrency,
        bool captureArtifact, bool captureInputs, string? handle, string? runId)
    {
        var request = new Dictionary<string, object?>
        {
            ["cases"] = cases,
            ["concurrency"] = concurrency,
            ["capture_artifact"] = captureArtifact,
            ["capture_inputs"] = captureInputs,
        };
        if (handle is not null || runId is not null)
        {
            request["handle"] = handle;
            request["run_id"] = runId;
        }
        return _client.Call("eval.run.prepare", request);
    }

    internal JsonElement PrepareScheduledRun(IReadOnlyList<EvalCase> cases, int concurrency,
        bool captureArtifact, bool captureInputs, string? handle, string? runId)
    {
        var request = new Dictionary<string, object?>
        {
            ["cases"] = cases, ["concurrency"] = concurrency,
            ["capture_artifact"] = captureArtifact, ["capture_inputs"] = captureInputs,
            ["scheduler"] = true,
        };
        if (handle is not null || runId is not null)
        {
            request["handle"] = handle;
            request["run_id"] = runId;
        }
        return _client.Call("eval.run.prepare", request);
    }

    internal string StartRunCaseTimer() =>
        _client.Call("eval.run.record_case", new { start_timer = true })
            .GetProperty("timer_handle").GetString()
        ?? throw new IshException("Rust returned no evaluation timer handle.");

    internal JsonElement RecordRunCase(EvalCase item, JsonElement? agentResult,
        string? executionError, string timerHandle, string? runHandle = null,
        string? assignmentId = null)
    {
        object result = executionError is null
            ? agentResult ?? JsonSerializer.SerializeToElement<object?>(null)
            : new { execution_error = executionError };
        return _client.Call("eval.run.record_case", new
        {
            @case = item,
            agent_result = result,
            timer_handle = timerHandle,
            run_handle = runHandle,
            assignment_id = assignmentId,
        });
    }

    internal JsonElement RecordRunCancelled(EvalCase item, string timerHandle,
        string? runHandle = null, string? assignmentId = null) =>
        _client.Call("eval.run.record_case", new
        {
            @case = item,
            agent_result = new { cancelled = true },
            timer_handle = timerHandle,
            run_handle = runHandle,
            assignment_id = assignmentId,
        });

    internal JsonElement FinishRun(string status, IReadOnlyList<EvalCase>? cases = null,
        IReadOnlyList<JsonElement>? captures = null, bool captureArtifact = false,
        bool captureInputs = true, string? handle = null, string? runId = null,
        string? runHandle = null)
    {
        var request = new Dictionary<string, object?> { ["status"] = status };
        if (runHandle is not null)
        {
            request["run_handle"] = runHandle;
            return _client.Call("eval.run.finish", request);
        }
        if (status == "completed")
        {
            request["cases"] = cases ?? Array.Empty<EvalCase>();
            request["captures"] = captures ?? Array.Empty<JsonElement>();
            request["capture_artifact"] = captureArtifact;
            request["capture_inputs"] = captureInputs;
        }
        if (handle is not null || runId is not null)
        {
            request["handle"] = handle;
            request["run_id"] = runId;
        }
        return _client.Call("eval.run.finish", request);
    }
    public JsonElement ReplayArtifact(JsonElement artifact)
    {
        return _client.Call("eval.replay_artifact", new { artifact }).GetProperty("artifact").Clone();
    }

    internal JsonElement ReplayArtifactForExecution(JsonElement artifact) =>
        _client.Call("eval.replay_artifact", new { artifact });
    public JsonElement AggregateByTag(JsonElement artifact) => _client.Call("eval.aggregate_by_tag", new { artifact });
    public JsonElement QualityGate(JsonElement artifact, JsonElement policy) =>
        _client.Call("eval.quality_gate", new { artifact, policy });

    public JsonElement Diff(JsonElement beforeArtifact, JsonElement afterArtifact)
    {
        return _client.Call("eval.diff", new
        {
            before_artifact_json = beforeArtifact.GetRawText(),
            after_artifact_json = afterArtifact.GetRawText(),
        });
    }

    public JsonElement SaveRun(string persistenceHandle, string runId, JsonElement artifact)
    {
        _client.Call("eval.run.save", new
        {
            handle = persistenceHandle,
            run_id = runId,
            artifact_json = artifact.GetRawText(),
        });
        return artifact.Clone();
    }

    public void ClaimRun(string persistenceHandle, string runId) =>
        _client.Call("eval.run.claim", new { handle = persistenceHandle, run_id = runId });

    public bool ReleaseRunClaim(string persistenceHandle, string runId) =>
        _client.Call("eval.run.release", new { handle = persistenceHandle, run_id = runId })
            .GetProperty("released").GetBoolean();

    public JsonElement SaveClaimedRun(string persistenceHandle, string runId, JsonElement artifact)
    {
        var saved = _client.Call("eval.run.save_claimed", new
        {
            handle = persistenceHandle,
            run_id = runId,
            artifact_json = artifact.GetRawText(),
        });
        using var canonical = JsonDocument.Parse(saved.GetProperty("artifact_json").GetString()!);
        return canonical.RootElement.Clone();
    }

    public JsonElement? GetRun(string persistenceHandle, string runId)
    {
        var encoded = _client.Call("eval.run.get", new { handle = persistenceHandle, run_id = runId })
            .GetProperty("artifact_json");
        if (encoded.ValueKind == JsonValueKind.Null) return null;
        using var document = JsonDocument.Parse(encoded.GetString() ?? "null");
        return document.RootElement.Clone();
    }

    public IReadOnlyList<JsonElement> ListRuns(string persistenceHandle, int limit = 100) =>
        _client.Call("eval.run.list", new { handle = persistenceHandle, limit }).GetProperty("runs")
            .EnumerateArray().Select(item => item.Clone()).ToArray();
}
